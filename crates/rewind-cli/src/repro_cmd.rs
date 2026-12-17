//! End-to-end failure capsule reproduction (`rewind repro`) CLI handler and JVM executor.

pub(crate) mod bazel;
pub(crate) mod v2;

use crate::pointers::{attach_next_json, print_next_pointers};
use anyhow::{bail, Context, Result};
use clap::Args;
use rewind_cli_common::commands::{flush_ignoring_broken_pipe, write_line_ignoring_broken_pipe};
use rewind_core::capsule::{find_latest_capsule, CapsuleV1, SyncSketchV1};
use rewind_core::capsule::trust::{
    sanitize_capsule, CapsuleTrustPolicy, CapsuleTrustReport, TrustAction, TrustOptions,
    TRUST_MODE_TRUST_CAPSULE,
};
use rewind_core::guided::{execute_guided_check_with_config, GuidedConfig};
use rewind_core::hash::hash_jvm_inputs_with_config;
use rewind_core::prove::{prove_auto, CausalProof, ProveConfig};
use rewind_core::repro::{
    execute_repro, FlakeKind, GuidedCheckOutcome, ReproConfig, ReproExecutor,
    ReproLaunchPlan, ReproReport, ReproStageRecord, ReproVerdict, UninstrumentedRunResult,
};
use rewind_core::runner::{wall_timeout_ms_from_env, RunMode, RunRequest};
use rewind_core::schema::{
    CanonicalEvent, PerturbationConfig, RuntimeKind, StrategyKind, DEFAULT_LOCALE,
    DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS,
};
use rewind_core::store::{resolve_store_with_workdir, RunStore};
use rewindjvm_cli::agent::{find_agent_jar, find_java_executable, resolve_classpath};
use rewindjvm_cli::worker::JvmWorker;
use std::env;
#[cfg(test)]
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

static NEXT_UNINSTRUMENTED_ARGFILE_ID: AtomicU64 = AtomicU64::new(0);

struct ArgfileDirCleanup(PathBuf);

impl Drop for ArgfileDirCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Read `JAVA_VERSION` or `IMPLEMENTOR_VERSION` directly from `<jdk_home>/release`
/// without spawning a `java -version` subprocess.
pub fn read_jdk_version_from_release(jdk_home: &Path) -> Option<String> {
    rewind_core::capsule::release_version(jdk_home)
}

/// Infer the deciding step from a trace given an optional failure step, supporting both
/// `STEP`-instrumented traces and `sync`-only / Lipton-reduced traces.
pub fn infer_deciding_step_from_events(
    events: &[CanonicalEvent],
    failure_step: Option<u64>,
) -> Option<u64> {
    let end = failure_step?;
    if let Some(ev) = events
        .iter()
        .rev()
        .find(|e| e.step <= end && e.kind == rewind_core::schema::EventKind::Step)
    {
        return Some(ev.step);
    }
    if let Some(ev) = events.iter().rev().find(|e| {
        e.step <= end
            && e.step > 0
            && !matches!(
                e.kind,
                rewind_core::schema::EventKind::RunStart | rewind_core::schema::EventKind::RunEnd
            )
    }) {
        return Some(ev.step);
    }
    (end > 0).then_some(end)
}

const DEFAULT_MAX_STEPS: u64 = 100_000;
const DEFAULT_TIMEOUT_VIRTUAL_NS: u64 = 30_000_000_000;

/// CLI arguments for `rewind repro`.
#[derive(Clone, Debug, Args)]
pub struct ReproArgs {
    /// Automatically discover and reproduce the latest `build/reports/rewind/capsule-v1.json`.
    #[arg(long)]
    pub last: bool,

    /// Project directory to search for capsules (with `--last`) and resolve relative paths.
    #[arg(long, default_value = ".", value_name = "PATH")]
    pub dir: PathBuf,

    /// Number of sketch-guided schedule exploration seeds (default: 200, must be >= 1).
    #[arg(long, default_value_t = 200, value_name = "N", value_parser = clap::value_parser!(u64).range(1..))]
    pub seeds: u64,

    /// Parallel worker job count.
    #[arg(long, value_name = "K")]
    pub jobs: Option<usize>,

    /// Emit machine-readable JSON (`rewind-repro/v1`) including `"next"` pointers.
    #[arg(long)]
    pub json: bool,

    /// Override Rewind run store directory.
    #[arg(long, value_name = "PATH")]
    pub store: Option<PathBuf>,

    /// Explicit path to `rewind-agent-all.jar`.
    #[arg(long, value_name = "PATH")]
    pub agent_jar: Option<PathBuf>,

    /// Explicit JVM classpath overriding the capsule launch classpath.
    #[arg(long, value_name = "CLASSPATH")]
    pub cp: Option<String>,

    /// Expected failure signature expression(s) (`stack:...`, `assert:...`, `exception:...`, `rpc_status:...`, `rpc_method:...`).
    #[arg(long = "expected-signature", value_name = "EXPR")]
    pub expected_signature: Vec<String>,

    /// Path to an expected failure signature file (JSON or line-separated expressions).
    #[arg(long = "signature-file", value_name = "PATH")]
    pub signature_file: Option<PathBuf>,

    /// Trust an extra directory for capsule paths (working dir, classpath entries) and JDKs,
    /// besides `--dir`, the local JDK installs, and the Gradle/Maven caches (repeatable).
    #[arg(long = "trust-root", value_name = "DIR")]
    pub trust_root: Vec<PathBuf>,

    /// Keep a capsule JVM argument that the default allowlist drops: an exact argument, or a
    /// prefix ending in `*` such as `-Djava.library.path=*` (repeatable).
    #[arg(long = "allow-jvm-arg", value_name = "ARG", allow_hyphen_values = true)]
    pub allow_jvm_arg: Vec<String>,

    /// Run every launch on this local JDK home instead of resolving one locally.
    #[arg(long = "java-home", value_name = "DIR")]
    pub java_home: Option<PathBuf>,

    /// Run the capsule's recorded launch verbatim (its executable, working dir, classpath, JVM
    /// args, and test selectors). Only for capsules you produced yourself; prints a warning
    /// listing everything trusted beyond the default policy.
    #[arg(long = "trust-capsule")]
    pub trust_capsule: bool,

    /// Test to reproduce from an imported `capsule-v2.bin` (`rewind repro import`), e.g.
    /// `com.acme.FooTest#bar`; overrides the anchor's target. Rejected for capsules that record their own test.
    #[arg(long, value_name = "TEST")]
    pub target: Option<String>,

    #[command(flatten)]
    pub bazel_replay: bazel::BazelReplayArgs,

    /// Capsule file: `capsule-v1.json`, `rewind-bazel-capsule.json`, or `capsule-v2.bin` from
    /// `rewind repro import` (optional when `--last` is specified).
    #[arg(value_name = "CAPSULE_PATH")]
    pub capsule_path: Option<PathBuf>,
}

/// Resolve the target `capsule-v1.json` path from explicit `<CAPSULE_PATH>` or `--last`.
pub fn resolve_capsule_path(args: &ReproArgs) -> Result<PathBuf> {
    if let Some(ref explicit) = args.capsule_path {
        if explicit.is_absolute() || explicit.exists() || args.dir == Path::new(".") {
            return Ok(explicit.clone());
        }
        let under_dir = args.dir.join(explicit);
        if under_dir.exists() {
            return Ok(under_dir);
        }
        return Ok(explicit.clone());
    }

    if args.last {
        if let Some(found) = find_latest_capsule(&args.dir)? {
            return Ok(found);
        }
        bail!(
            "no failure capsule found under '{}' (expected build/reports/rewind/capsule-v1.json from Gradle or .rewind/capsules/**/capsule-v2.bin / $REWIND_CAPSULE_DIR from pytest)",
            args.dir.display()
        );
    }

    bail!("rewind repro requires <CAPSULE_PATH> or --last")
}

/// Live JVM runtime adapter backing the 6-stage `rewind repro` pipeline.
pub struct JvmReproExecutor {
    pub jobs: Option<usize>,
    pub expected_signature: Option<rewind_core::schema::ExpectedSignature>,
    pub project_dir: PathBuf,
    pub store_dir: PathBuf,
    pub agent_jar_override: Option<PathBuf>,
    pub cp_override: Option<String>,
    /// Capsule trust policy used to re-validate the plan's java path (defense in depth);
    /// `None` only for executor unit tests.
    pub trust_policy: Option<CapsuleTrustPolicy>,
    /// `--java-home`: explicit local JDK for every launch.
    pub java_home_override: Option<PathBuf>,
}

impl JvmReproExecutor {
    fn resolve_working_dir(&self, plan: &ReproLaunchPlan) -> PathBuf {
        plan.working_dir
            .as_deref()
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
            .unwrap_or_else(|| self.project_dir.clone())
    }

    fn resolve_java_exe(&self, plan: &ReproLaunchPlan) -> Result<PathBuf> {
        let java_bin = if cfg!(windows) { "java.exe" } else { "java" };
        if let Some(ref home) = self.java_home_override {
            let candidate = home.join("bin").join(java_bin);
            if candidate.is_file() {
                return Ok(candidate);
            }
            bail!("--java-home '{}' has no bin/{java_bin}", home.display());
        }
        // A plan path is only executed when it is a JDK under a trusted local location.
        let trusted = |p: &Path| {
            self.trust_policy.as_ref().map_or(true, |policy| {
                policy.trust_capsule_launch || policy.is_trusted_java_executable(p)
            })
        };
        if let Some(ref exe) = plan.executable {
            let p = PathBuf::from(exe);
            if p.is_file() && trusted(&p) {
                return Ok(p);
            }
        }
        if let Some(ref home) = plan.jdk_home {
            let candidate = PathBuf::from(home).join("bin").join(java_bin);
            if candidate.is_file() && trusted(&candidate) {
                return Ok(candidate);
            }
        }
        find_java_executable()
    }

    fn resolve_cp_entries(&self, plan: &ReproLaunchPlan) -> Vec<PathBuf> {
        if let Some(ref cp) = self.cp_override {
            env::split_paths(cp)
                .filter(|p| !p.as_os_str().is_empty())
                .collect()
        } else {
            plan.classpath.iter().map(PathBuf::from).collect()
        }
    }

    fn safe_jvm_args_and_props(plan: &ReproLaunchPlan) -> Vec<String> {
        let mut args = Vec::new();
        let mut skip_next_cp = false;
        for arg in &plan.jvm_args {
            if skip_next_cp {
                skip_next_cp = false;
                continue;
            }
            if arg == "-cp" || arg == "-classpath" {
                skip_next_cp = true;
                continue;
            }
            if arg.starts_with("-javaagent:") {
                continue;
            }
            args.push(arg.clone());
        }

        for (k, v) in &plan.system_properties {
            let prefix = format!("-D{k}=");
            if !args.iter().any(|a| a.starts_with(&prefix)) {
                args.push(format!("{prefix}{v}"));
            }
        }
        args
    }

    fn resolve_runtime_version(&self, plan: &ReproLaunchPlan, java_exe: &Path) -> String {
        if let Some(ver) = probe_java_exe_version(java_exe) {
            return ver;
        }
        if let Some(home) = plan.jdk_home.as_deref().filter(|s| !s.trim().is_empty()) {
            if let Some(ver) = read_jdk_version_from_release(Path::new(home)) {
                return ver;
            }
        }
        if let Some(ver) = plan
            .jdk_version
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return ver.to_string();
        }
        "17".to_string()
    }

    fn build_worker_and_request(
        &self,
        plan: &ReproLaunchPlan,
        strategy: StrategyKind,
        target: &str,
    ) -> Result<(JvmWorker, RunRequest)> {
        let work_dir = self.resolve_working_dir(plan);
        let java_exe = self.resolve_java_exe(plan)?;
        let runtime_version = self.resolve_runtime_version(plan, &java_exe);
        let agent_jar = find_agent_jar(self.agent_jar_override.as_deref(), &work_dir)?;

        let joined_plan_cp = if self.cp_override.is_none() && !plan.classpath.is_empty() {
            Some(
                env::join_paths(&plan.classpath)
                    .map(|os| os.to_string_lossy().into_owned())
                    .unwrap_or_else(|_| plan.classpath.join(":")),
            )
        } else {
            None
        };
        let cp_arg = self.cp_override.as_deref().or(joined_plan_cp.as_deref());
        let (classpath_entries, classpath_string) =
            resolve_classpath(cp_arg, &agent_jar, &work_dir);

        let jvm_args = Self::safe_jvm_args_and_props(plan);
        let perturbations = PerturbationConfig::default();
        let inputs_hash = hash_jvm_inputs_with_config(
            &agent_jar,
            &classpath_entries,
            &runtime_version,
            target,
            DEFAULT_MAX_STEPS,
            DEFAULT_TIMEOUT_VIRTUAL_NS,
            &jvm_args,
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &perturbations,
        )
        .unwrap_or_else(|_| {
            let fallback = format!(
                "{runtime_version}\0{target}\0{}\0{classpath_string}",
                jvm_args.join("\0")
            );
            format!(
                "sha256:{}",
                rewind_core::hash::sha256_hex(fallback.as_bytes())
            )
        });

        let worker = JvmWorker {
            java_exe,
            agent_jar,
            classpath: classpath_string,
            jvm_args,
            environment: Vec::new(),
            junit_mode: true,
            work_dir,
            classpath_already_shuffled: false,
        };

        let req = RunRequest {
            runtime: RuntimeKind::Jvm,
            target: target.to_string(),
            mode: RunMode::Check,
            strategy,
            seed: 0,
            depth: 3,
            max_steps: DEFAULT_MAX_STEPS,
            timeout_virtual_ns: DEFAULT_TIMEOUT_VIRTUAL_NS,
            debug: false,
            inputs_hash,
            runtime_version,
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
            perturbations,
            pct_horizon: None,
            conflict_sites: Vec::new(),
            first_concurrent_step: None,
            last_concurrent_step: None,
            pass_fast: false,
            no_cache: true,
            wall_timeout_ms: wall_timeout_ms_from_env(),
            forced_step: None,
            forced_tid: None,
            record_branch_points: false,
            port_isolation: false,
            port_range_base: None,
            port_range_size: None,
            netns: false,
            snapshot: rewind_core::snapshot::SnapshotRunConfig::default(),
            no_warm_pool: false,
        };

        Ok((worker, req))
    }
}

impl ReproExecutor for JvmReproExecutor {
    fn run_uninstrumented(&self, plan: &ReproLaunchPlan) -> Result<UninstrumentedRunResult> {
        let work_dir = self.resolve_working_dir(plan);
        let cp_entries = self.resolve_cp_entries(plan);
        let agent = find_agent_jar(self.agent_jar_override.as_deref(), &work_dir)?;
        let cp = env::join_paths(&cp_entries)?.to_string_lossy().into_owned();
        let (_, classpath) = resolve_classpath(Some(&cp), &agent, &work_dir);
        let target = if plan.test_order.is_empty() {
            plan.target.clone()
        } else {
            plan.test_order.join(" ")
        };
        let argfile_dir = env::temp_dir().join(format!(
            "rewind-uninst-{}-{}",
            std::process::id(),
            NEXT_UNINSTRUMENTED_ARGFILE_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let _argfile_cleanup = ArgfileDirCleanup(argfile_dir.clone());
        // Structured evidence: without an agent, RewindRunner still writes `.worker_result.json`
        // and `events.jsonl` (one ASSERTION_ENTRY per finished test) under REWIND_RUN_DIR.
        let run_dir = argfile_dir.join("run");
        std::fs::create_dir_all(&run_dir).context("create uninstrumented run dir")?;
        let stdout_path = argfile_dir.join("stdout.log");
        let stderr_path = argfile_dir.join("stderr.log");
        let java_exe = self.resolve_java_exe(plan)?;
        let runtime_version = self.resolve_runtime_version(plan, &java_exe);
        let jdk_major = rewindjvm_cli::worker::parse_java_major_version(&runtime_version)
            .or_else(|| {
                rewindjvm_cli::worker::read_jdk_release_version_string(&java_exe)
                    .as_deref()
                    .and_then(rewindjvm_cli::worker::parse_java_major_version)
            });
        let mut cmd = Command::new(&java_exe);
        cmd.current_dir(work_dir)
            .env_remove("REWIND_CONFIG")
            .env("REWIND_RUN_DIR", &run_dir)
            .stdin(std::process::Stdio::null())
            .stdout(std::fs::File::create(&stdout_path)?)
            .stderr(std::fs::File::create(&stderr_path)?)
            .args(Self::safe_jvm_args_and_props(plan))
            .args(rewindjvm_cli::worker::classpath_args_for_jdk(
                &classpath,
                &argfile_dir,
                jdk_major,
            )?)
            .args([
                "dev.rewind.agent.RewindRunner",
                "--uninstrumented",
                "--junit",
                "--",
                &target,
            ]);
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);

        // Wall-clock deadline: on expiry the whole process group is killed and the rerun is
        // classified as timed out, never as a test failure.
        let deadline = std::time::Duration::from_millis(wall_timeout_ms_from_env());
        let start = Instant::now();
        let child = cmd
            .spawn()
            .context("failed to execute uninstrumented test command")?;
        let mut guard = rewind_core::runner::ChildKillGuard::from_group_leader(child);
        let wait = guard.wait_with_timeout(deadline)?;
        drop(guard);
        let duration_ms = start.elapsed().as_millis() as u64;
        let (passed, exit_code, timed_out) = match wait {
            rewind_core::runner::WaitOutcome::Exited(status) => {
                (status.success(), status.code(), false)
            }
            rewind_core::runner::WaitOutcome::TimedOut => (false, None, true),
        };
        let read = |p: &Path| {
            std::fs::read(p)
                .map(|b| String::from_utf8_lossy(&b).into_owned())
                .unwrap_or_default()
        };
        let mut result = UninstrumentedRunResult {
            passed,
            exit_code,
            stdout: read(&stdout_path),
            stderr: read(&stderr_path),
            duration_ms,
            timed_out,
            ..Default::default()
        };
        let order = if plan.test_order.is_empty() {
            if plan.target.trim().is_empty() {
                Vec::new()
            } else {
                vec![plan.target.clone()]
            }
        } else {
            plan.test_order.clone()
        };
        rewind_core::repro::apply_uninstrumented_run_dir_evidence(&mut result, &run_dir, &order);
        Ok(result)
    }

    fn run_guided_check(
        &self,
        plan: &ReproLaunchPlan,
        sketch: Option<&SyncSketchV1>,
        seeds: u64,
        jobs: Option<usize>,
    ) -> Result<GuidedCheckOutcome> {
        let store = RunStore::new(self.store_dir.clone());
        let (worker, template_req) =
            self.build_worker_and_request(plan, StrategyKind::Guided, &plan.target)?;
        let config = GuidedConfig {
            sync_sketch: sketch.cloned(),
            sketch_path: None,
            sketch_window: 64,
            jobs: jobs.or(self.jobs),
            expected_signature: self.expected_signature.clone(),
            early_stop_on_match: true,
            no_warm_pool: template_req.no_warm_pool,
        };
        let mut report =
            execute_guided_check_with_config(&store, &worker, &template_req, seeds, 1, &config)?;
        // The repro pipeline proves the first failure. Prefer a matching one.
        if let Some(sig) = &self.expected_signature {
            report.failed_runs.sort_by_key(|r| !sig.matches_run(r));
        }
        Ok(GuidedCheckOutcome {
            total_schedules: report.total_schedules,
            passed: report.passed,
            failed: report.failed,
            failing_run_ids: report
                .failed_runs
                .into_iter()
                .map(|r| r.run_id)
                .collect(),
            outcome_breakdown: report.outcome_breakdown,
            ..Default::default()
        })
    }

    fn run_prove(&self, plan: &ReproLaunchPlan, failing_run_id: &str) -> Result<CausalProof> {
        let store = RunStore::new(self.store_dir.clone());
        let (worker, template_req) =
            self.build_worker_and_request(plan, StrategyKind::Pct, &plan.target)?;
        // Use the last scheduling step before failure as a search hint.
        let failure_step = store
            .read_run_record(failing_run_id)?
            .0
            .failure
            .and_then(|f| f.step);
        let events = self.load_run_events(failing_run_id);
        let deciding_step = infer_deciding_step_from_events(&events, failure_step);
        let cfg = ProveConfig {
            jobs: self.jobs,
            expected_signature: self.expected_signature.clone(),
            deciding_step,
            template_req: Some(template_req),
            ..Default::default()
        };
        prove_auto(&store, &worker, failing_run_id, &cfg)
    }

    fn load_run_events(&self, run_id: &str) -> Vec<CanonicalEvent> {
        let store = RunStore::new(self.store_dir.clone());
        let Ok((_, run_dir)) = store.resolve_run(run_id) else {
            return Vec::new();
        };
        store
            .read_run_events(&run_dir)
            .map(|(events, _)| events)
            .unwrap_or_default()
    }
}

fn format_verdict(verdict: &ReproVerdict) -> String {
    match verdict {
        ReproVerdict::DeterministicFailure => "deterministic_failure".to_string(),
        ReproVerdict::FlakeProven { kind } => {
            let k = match kind {
                FlakeKind::Schedule => "schedule",
                FlakeKind::Order => "order",
                FlakeKind::Environment => "environment",
                FlakeKind::Time => "time",
            };
            format!("flake_proven ({k})")
        }
        ReproVerdict::FlakeSuspected { reason } => format!("flake_suspected ({reason})"),
        ReproVerdict::Infrastructure {
            signature_ids,
            summary,
        } => {
            if signature_ids.is_empty() {
                format!("infrastructure ({summary})")
            } else {
                format!("infrastructure [{}]: {}", signature_ids.join(", "), summary)
            }
        }
        ReproVerdict::Inconclusive { reason } => format!("inconclusive ({reason})"),
    }
}

/// Format a [`ReproReport`] for concise terminal display (excluding trailing `next:` pointers).
pub fn render_repro_human(report: &ReproReport) -> String {
    let mut lines = Vec::new();
    lines.push(format!(
        "repro: verdict={} target={} schema={}",
        format_verdict(&report.verdict),
        report.target,
        report.schema_version
    ));
    lines.push(format!("capsule: {}", report.capsule_path.display()));

    if !report.env_mismatches.is_empty() {
        lines.push(format!("envMismatches ({}):", report.env_mismatches.len()));
        for mismatch in &report.env_mismatches {
            lines.push(format!("  - {mismatch}"));
        }
    }

    if !report.stages.is_empty() {
        lines.push(format!("stages ({}):", report.stages.len()));
        for st in &report.stages {
            lines.push(format!(
                "  - [stage {}] {} ({}): {}",
                st.stage, st.name, st.status, st.detail
            ));
        }
    }

    if let Some(ref rid) = report.failing_run_id {
        lines.push(format!("failingRunId: {rid}"));
    }

    if report.expected_signature.is_some()
        || report.signature_matched_runs > 0
        || report.unmatched_failures > 0
    {
        let sig_desc = report
            .expected_signature
            .as_ref()
            .filter(|s| !s.is_empty())
            .map(|s| format!(" ({})", s.describe()))
            .unwrap_or_default();
        lines.push(format!(
            "signature: matched={} unmatched_failures={}{sig_desc}",
            report.signature_matched_runs, report.unmatched_failures
        ));
    }

    // Evidence actually observed by the uninstrumented reruns (Stage 2).
    if !report.uninstrumented_runs.is_empty() {
        let runs = &report.uninstrumented_runs;
        let finished: usize = runs.iter().filter_map(|r| r.tests_executed).sum();
        let failed: Vec<String> = runs
            .iter()
            .flat_map(|r| r.failed_tests.iter())
            .map(|f| {
                format!(
                    "{} ({})",
                    if f.test_id.trim().is_empty() {
                        "<unattributed>"
                    } else {
                        &f.test_id
                    },
                    f.failure_class.as_deref().unwrap_or("failure")
                )
            })
            .collect();
        let mut line = format!(
            "uninstrumentedRuns ({}): {finished} test(s) finished",
            runs.len()
        );
        if !failed.is_empty() {
            line.push_str(&format!("; failed: {}", failed.join(", ")));
        }
        if let Some(err) = runs.iter().find_map(|r| r.launch_error.as_deref()) {
            line.push_str(&format!("; launch error: {err}"));
        }
        let timeouts = runs.iter().filter(|r| r.timed_out).count();
        if timeouts > 0 {
            line.push_str(&format!("; {timeouts} timed out"));
        }
        lines.push(line);
    }

    if let Some(op) = report.order_probe.as_ref().filter(|op| !op.failing_order.is_empty()) {
        let polluter = match &op.polluter {
            Some(p) => format!("{p} (confirmed)"),
            None => "none (unconfirmed)".to_string(),
        };
        lines.push(format!(
            "orderProbe: order_dependent={} victim failed {}x in [{}], passed alone {}x; polluter: {polluter}",
            op.order_dependent,
            op.shuffled_failures,
            op.failing_order.join(", "),
            op.isolated_passes
        ));
    }

    if let Some(g) = report
        .guided_outcome
        .as_ref()
        .filter(|g| !g.incidental_failing_run_ids.is_empty())
    {
        lines.push(format!(
            "incidentalFailingRuns ({}, not the capsule failure): {}",
            g.incidental_failing_run_ids.len(),
            g.incidental_failing_run_ids.join(", ")
        ));
    }

    if !report.culprit_ranges.is_empty() {
        lines.push(format!("culpritRanges ({}):", report.culprit_ranges.len()));
        for cr in &report.culprit_ranges {
            let tag = if cr.proven {
                "[PROVEN]".to_string()
            } else {
                format!("[candidate #{}]", cr.rank.unwrap_or(0))
            };
            let span = if cr.start_line == cr.end_line {
                format!("{}:{}", cr.file, cr.start_line)
            } else {
                format!("{}:{}-{}", cr.file, cr.start_line, cr.end_line)
            };
            let thread_part = cr
                .thread
                .as_deref()
                .map(|t| format!(" thread={t}"))
                .unwrap_or_default();
            lines.push(format!(
                "  - {tag} {span}{thread_part} ({}): {}",
                cr.role, cr.detail
            ));
        }
    }

    lines.join("\n")
}

fn emit_repro_output(report: &ReproReport, json_mode: bool, out: &mut impl Write) -> Result<()> {
    emit_repro_output_with_trust(report, None, json_mode, out)
}

/// Emit the report; `trust` adds a `"trust"` JSON object and a human `trust:` section listing
/// every capsule value that was not accepted as recorded.
fn emit_repro_output_with_trust(
    report: &ReproReport,
    trust: Option<&CapsuleTrustReport>,
    json_mode: bool,
    out: &mut impl Write,
) -> Result<()> {
    if json_mode {
        let mut val = attach_next_json(
            serde_json::to_value(report)?,
            report.next_commands.clone(),
        );
        if let (Some(trust), Some(obj)) = (trust, val.as_object_mut()) {
            obj.insert("trust".to_string(), serde_json::to_value(trust)?);
        }
        write_line_ignoring_broken_pipe(
            out,
            format_args!("{}", serde_json::to_string_pretty(&val)?),
        )?;
        return flush_ignoring_broken_pipe(out);
    }

    let rendered = render_repro_human(report);
    let trust_lines = trust.map(render_trust_human).unwrap_or_default();
    for line in rendered.lines().map(str::to_string).chain(trust_lines) {
        if !write_line_ignoring_broken_pipe(out, format_args!("{line}"))? {
            return flush_ignoring_broken_pipe(out);
        }
    }
    print_next_pointers(out, &report.next_commands)?;
    flush_ignoring_broken_pipe(out)
}

/// Execute `rewind repro` on a failure capsule (`CAPSULE_PATH` or `--last`).
pub fn handle_repro(args: &ReproArgs) -> Result<i32> {
    if args.seeds == 0 {
        bail!("repro requires --seeds >= 1");
    }
    if let Some(0) = args.jobs {
        bail!("repro requires --jobs >= 1");
    }

    let expected_sig = crate::commands::load_expected_signature(
        &args.expected_signature,
        args.signature_file.as_deref(),
    )?;
    let capsule_path = resolve_capsule_path(args)?;
    // Any capsule format (F-TRUST-04): an imported capsule-v2 anchor becomes a local CapsuleV1
    // that continues down this common path, or a diagnosis-only report when it cannot run.
    let capsule: CapsuleV1 = match v2::prepare_repro_capsule(args, &capsule_path)? {
        v2::PreparedCapsule::Run(capsule) => *capsule,
        v2::PreparedCapsule::DiagnosisOnly(report) => {
            emit_repro_output(&report, args.json, &mut std::io::stdout().lock())?;
            return Ok(repro_verdict_exit_code(&report.verdict));
        }
        // F-TRUST-05: replayed through the local Bazel, never through the JVM pipeline.
        v2::PreparedCapsule::BazelReplay(cap) => {
            return bazel::run_bazel_replay(args, &capsule_path, &cap, expected_sig);
        }
        v2::PreparedCapsule::PythonReplay(plan) => {
            return v2::run_python_v2_repro(args, &capsule_path, &plan, expected_sig);
        }
    };
    // F-TRUST-01: a capsule is data. Sanitize it before anything reads paths from it or runs
    // anything; only the sanitized capsule goes further.
    let policy = build_trust_policy(args, &capsule_path);
    let sanitized = sanitize_capsule(&capsule, &policy);
    let (capsule, trust) = (sanitized.capsule, sanitized.report);
    if policy.trust_capsule_launch {
        warn_trust_capsule(&trust);
    }
    if trust.is_blocked() {
        let report = blocked_trust_report(args, &capsule, &capsule_path, &trust);
        emit_repro_output_with_trust(&report, Some(&trust), args.json, &mut std::io::stdout().lock())?;
        return Ok(REPRO_EXIT_UNTRUSTED_CAPSULE);
    }
    let store_dir = resolve_store_with_workdir(args.store.as_deref(), Some(&args.dir));

    let cfg = ReproConfig {
        seeds: args.seeds,
        jobs: args.jobs,
        store_dir: store_dir.clone(),
        project_dir: args.dir.clone(),
        capsule_path,
        expected_signature: expected_sig,
        ..Default::default()
    };

    let executor = JvmReproExecutor {
        jobs: args.jobs,
        expected_signature: cfg
            .expected_signature
            .clone()
            .or_else(|| rewind_core::repro::extract_expected_signature_from_capsule(&capsule)),
        project_dir: args.dir.clone(),
        store_dir,
        agent_jar_override: args.agent_jar.clone(),
        cp_override: args.cp.clone(),
        java_home_override: policy.java_home_override.clone(),
        trust_policy: Some(policy),
    };

    let mut report = execute_repro(&capsule, &cfg, &executor)?;
    let actual_java_and_version = if let Some(plan) = report.launch_plan.as_ref() {
        executor.resolve_java_exe(plan).ok().map(|java_exe| {
            let ver = executor.resolve_runtime_version(plan, &java_exe);
            (java_exe, ver)
        })
    } else {
        let java_bin = if cfg!(windows) { "java.exe" } else { "java" };
        let java_res = match executor.java_home_override.as_ref() {
            Some(home) => {
                let candidate = home.join("bin").join(java_bin);
                if candidate.is_file() {
                    Ok(candidate)
                } else {
                    find_java_executable()
                }
            }
            None => find_java_executable(),
        };
        java_res
            .ok()
            .and_then(|java_exe| probe_java_exe_version(&java_exe).map(|ver| (java_exe, ver)))
    };
    if let Some((actual_java, actual_version)) = actual_java_and_version {
        if let Some(msg) = detect_actual_jdk_mismatch(
            &capsule,
            report.launch_plan.as_ref(),
            &actual_java,
            &actual_version,
            &report.env_mismatches,
        ) {
            report.env_mismatches.push(msg);
        }
    }
    report.stages.insert(0, trust_stage_record(&trust));
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    emit_repro_output_with_trust(&report, Some(&trust), args.json, &mut out)?;
    Ok(repro_verdict_exit_code(&report.verdict))
}

/// Probe the JDK version directly from the chosen `java_exe` (`<jdk>/release` then fast `-version`).
fn probe_java_exe_version(java_exe: &Path) -> Option<String> {
    if let Some(ver) = java_exe
        .parent()
        .and_then(Path::parent)
        .and_then(read_jdk_version_from_release)
    {
        return Some(ver);
    }
    if let Some(ver) = java_exe
        .canonicalize()
        .ok()
        .and_then(|c| {
            c.parent()
                .and_then(Path::parent)
                .and_then(read_jdk_version_from_release)
        })
    {
        return Some(ver);
    }
    rewindjvm_cli::worker::detect_jdk_version_fast(java_exe)
}

fn detect_actual_jdk_mismatch(
    capsule: &CapsuleV1,
    plan: Option<&ReproLaunchPlan>,
    actual_java: &Path,
    actual_version: &str,
    existing_mismatches: &[String],
) -> Option<String> {
    if existing_mismatches
        .iter()
        .any(|m| m.starts_with("jdkMismatch:"))
    {
        return None;
    }
    fn non_empty(opt: Option<&str>) -> Option<&str> {
        opt.map(str::trim).filter(|s| !s.is_empty())
    }
    let recorded = non_empty(plan.and_then(|p| p.jdk_version.as_deref()))
        .or_else(|| {
            capsule
                .test_launches
                .iter()
                .find_map(|l| non_empty(l.jdk_version.as_deref()))
        })
        .or_else(|| non_empty(capsule.host.jvm_version.as_deref()))?;
    let compatible = match (
        rewindjvm_cli::worker::parse_java_major_version(recorded),
        rewindjvm_cli::worker::parse_java_major_version(actual_version),
    ) {
        (Some(rec_major), Some(act_major)) => rec_major == act_major,
        _ => recorded.trim() == actual_version.trim(),
    };
    if compatible {
        None
    } else {
        Some(format!(
            "jdkMismatch: capsule={recorded}, actual={actual_version} ({})",
            actual_java.display()
        ))
    }
}

/// Exit code of `rewind repro` when the verdict is inconclusive (nothing proven / diagnosis-only / untrusted).
pub const REPRO_EXIT_INCONCLUSIVE: i32 = 2;

/// Exit code of `rewind repro` when the capsule trust policy blocked the launch (nothing ran).
pub const REPRO_EXIT_UNTRUSTED_CAPSULE: i32 = 2;

/// Map a [`ReproVerdict`] to the CLI process exit code:
/// - `1` when a failure or flake was reproduced/classified (`deterministic_failure`, `flake_proven`, `flake_suspected`, `infrastructure`)
/// - `2` when the run was inconclusive (`inconclusive`, diagnosis-only, or blocked by trust policy)
pub fn repro_verdict_exit_code(verdict: &ReproVerdict) -> i32 {
    match verdict {
        ReproVerdict::DeterministicFailure
        | ReproVerdict::FlakeProven { .. }
        | ReproVerdict::FlakeSuspected { .. }
        | ReproVerdict::Infrastructure { .. } => 1,
        ReproVerdict::Inconclusive { .. } => REPRO_EXIT_INCONCLUSIVE,
    }
}

fn build_trust_policy(args: &ReproArgs, capsule_path: &Path) -> CapsuleTrustPolicy {
    CapsuleTrustPolicy::discover(
        &args.dir,
        TrustOptions {
            extra_trusted_roots: args.trust_root.clone(),
            allowed_jvm_args: args.allow_jvm_arg.clone(),
            trust_capsule_launch: args.trust_capsule,
            java_home: args.java_home.clone(),
            capsule_path: Some(capsule_path.to_path_buf()),
            classpath_overridden: args.cp.is_some(),
        },
    )
}

fn trust_stage_record(trust: &CapsuleTrustReport) -> ReproStageRecord {
    let status = if trust.is_blocked() {
        "blocked"
    } else if trust.mode == TRUST_MODE_TRUST_CAPSULE {
        "trusted"
    } else if trust.non_accepted().next().is_some() {
        "sanitized"
    } else {
        "accepted"
    };
    ReproStageRecord {
        stage: 0,
        name: "capsule_trust".to_string(),
        status: status.to_string(),
        detail: trust.summary(),
    }
}

fn render_trust_human(trust: &CapsuleTrustReport) -> Vec<String> {
    let changed: Vec<_> = trust.non_accepted().collect();
    if changed.is_empty() && !trust.is_blocked() {
        return Vec::new();
    }
    let mut lines = vec![format!(
        "trust: mode={} workspace={} ({} value(s) not accepted as recorded)",
        trust.mode,
        trust.workspace_root,
        changed.len()
    )];
    for d in changed {
        let to = d
            .replacement
            .as_deref()
            .map(|r| format!(" -> {r}"))
            .unwrap_or_default();
        lines.push(format!(
            "  - [{}] {}: {}{to} ({})",
            d.action.as_str(),
            d.field,
            d.value,
            d.reason
        ));
    }
    if trust.is_blocked() {
        lines.push("  blocked: nothing from this capsule was executed".to_string());
        if let Some(note) = &trust.human_override {
            lines.push(format!("  note: {note}"));
        }
    }
    lines
}

fn warn_trust_capsule(trust: &CapsuleTrustReport) {
    eprintln!(
        "warning: --trust-capsule: running the capsule's recorded launch verbatim; only do this for capsules you produced yourself."
    );
    let trusted: Vec<_> = trust.non_accepted().collect();
    if trusted.is_empty() {
        eprintln!("warning: --trust-capsule: the default policy would have accepted every value as recorded.");
    }
    for d in trusted {
        eprintln!("warning: --trust-capsule trusts {}: {} ({})", d.field, d.value, d.reason);
    }
}

fn blocked_trust_report(
    args: &ReproArgs,
    capsule: &CapsuleV1,
    capsule_path: &Path,
    trust: &CapsuleTrustReport,
) -> ReproReport {
    let target = rewind_core::repro::build_launch_plan(capsule, capsule_path)
        .map(|p| p.target)
        .unwrap_or_else(|_| ":test".to_string());
    let base = format!(
        "rewind repro {} --dir {}",
        capsule_path.display(),
        args.dir.display()
    );
    let mut next_commands = Vec::new();
    if trust
        .decisions
        .iter()
        .any(|d| d.action == TrustAction::Blocked && d.field.contains(".classpath["))
    {
        next_commands.push(format!("{base} --cp <LOCAL_CLASSPATH>"));
        next_commands.push(format!("{base} --trust-root <DIR_YOU_TRUST>"));
    }
    // `next` is executed mechanically by agents, so it never carries `--trust-capsule`; the
    // verbatim override is prose for a person (`trust.humanOverride`, human `trust:` section).
    let selector_blocked = trust
        .decisions
        .iter()
        .any(|d| d.action == TrustAction::Blocked && !d.field.contains(".classpath["));
    let hint = if selector_blocked {
        " (regenerate the capsule from a trusted build)"
    } else {
        ""
    };
    ReproReport {
        schema_version: rewind_core::repro::REPRO_SCHEMA_VERSION.to_string(),
        verdict: ReproVerdict::Inconclusive {
            reason: format!("untrusted_capsule_launch: {}{hint}", trust.blocked.join("; ")),
        },
        target,
        capsule_path: capsule_path.to_path_buf(),
        env_mismatches: Vec::new(),
        signatures: Vec::new(),
        launch_plan: None,
        stages: vec![trust_stage_record(trust)],
        uninstrumented_runs: Vec::new(),
        order_probe: None,
        guided_outcome: None,
        proof: None,
        failing_run_id: None,
        culprit_ranges: Vec::new(),
        next_commands,
        expected_signature: None,
        signature_matched_runs: 0,
        unmatched_failures: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rewind_core::repro::{CulpritRange, ReproStageRecord, REPRO_SCHEMA_VERSION};
    use serde_json::Value;
    use tempfile::tempdir;

    fn base_args(dir: PathBuf) -> ReproArgs {
        ReproArgs {
            last: false,
            dir,
            seeds: 200,
            jobs: None,
            json: false,
            store: None,
            agent_jar: None,
            cp: None,
            expected_signature: Vec::new(),
            signature_file: None,
            trust_root: Vec::new(),
            allow_jvm_arg: Vec::new(),
            java_home: None,
            trust_capsule: false,
            target: None,
            bazel_replay: Default::default(),
            capsule_path: None,
        }
    }

    #[test]
    fn resolve_capsule_path_handles_explicit_last_and_missing_errors() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();

        // Neither capsule_path nor --last errors cleanly.
        let err_missing = resolve_capsule_path(&base_args(root.to_path_buf())).unwrap_err();
        assert!(err_missing.to_string().contains("--last"));

        // --last when no capsule exists errors cleanly.
        let mut last_args = base_args(root.to_path_buf());
        last_args.last = true;
        let err_none = resolve_capsule_path(&last_args).unwrap_err();
        assert!(err_none.to_string().contains("no failure capsule found"));

        // Explicit relative path under --dir resolves cleanly.
        let cap_file = root.join("build/reports/rewind/capsule-v1.json");
        fs::create_dir_all(cap_file.parent().unwrap()).unwrap();
        fs::write(&cap_file, "{}").unwrap();

        let mut explicit_args = base_args(root.to_path_buf());
        explicit_args.capsule_path = Some(PathBuf::from("build/reports/rewind/capsule-v1.json"));
        assert_eq!(resolve_capsule_path(&explicit_args).unwrap(), cap_file);

        // --last discovers the capsule under --dir.
        let found = resolve_capsule_path(&last_args).unwrap();
        assert_eq!(found, cap_file);
    }

    #[test]
    fn render_and_emit_repro_output_formats_human_and_json_with_proven_and_candidate_ranges() {
        let report = ReproReport {
            schema_version: REPRO_SCHEMA_VERSION.to_string(),
            verdict: ReproVerdict::FlakeProven {
                kind: FlakeKind::Schedule,
            },
            target: "com.example.RaceTest#testRace".to_string(),
            capsule_path: PathBuf::from("build/reports/rewind/capsule-v1.json"),
            env_mismatches: vec!["osMismatch: capsule=linux local=macos".to_string()],
            signatures: Vec::new(),
            launch_plan: None,
            stages: vec![
                ReproStageRecord {
                    stage: 0,
                    name: "environment_compare".to_string(),
                    status: "mismatch".to_string(),
                    detail: "osMismatch".to_string(),
                },
                ReproStageRecord {
                    stage: 4,
                    name: "causal_proof".to_string(),
                    status: "PROVEN_CAUSAL".to_string(),
                    detail: "1-step pivot".to_string(),
                },
            ],
            uninstrumented_runs: Vec::new(),
            order_probe: None,
            guided_outcome: None,
            proof: None,
            failing_run_id: Some("fail1234".to_string()),
            culprit_ranges: vec![
                CulpritRange {
                    file: "Counter.java".to_string(),
                    start_line: 14,
                    end_line: 16,
                    thread: Some("T0".to_string()),
                    role: "pivot_pass".to_string(),
                    resource: Some("count".to_string()),
                    step: Some(3),
                    proven: true,
                    label: "proven".to_string(),
                    rank: None,
                    detail: "Passing twin chose T0 at step 3".to_string(),
                },
                CulpritRange {
                    file: "RaceTest.java".to_string(),
                    start_line: 88,
                    end_line: 88,
                    thread: None,
                    role: "stack_frame".to_string(),
                    resource: None,
                    step: None,
                    proven: false,
                    label: "candidate".to_string(),
                    rank: Some(1),
                    detail: "Capsule test failure stack".to_string(),
                },
            ],
            next_commands: vec![
                "rewind inspect where fail1234 --step 3".to_string(),
                "rewind prove fail1234".to_string(),
            ],
            expected_signature: None,
            signature_matched_runs: 0,
            unmatched_failures: 0,
        };

        let mut human_buf = Vec::new();
        emit_repro_output(&report, false, &mut human_buf).unwrap();
        let human = String::from_utf8(human_buf).unwrap();
        for expected in [
            "repro: verdict=flake_proven (schedule) target=com.example.RaceTest#testRace schema=rewind-repro/v1",
            "envMismatches (1):",
            "osMismatch: capsule=linux local=macos",
            "[stage 0] environment_compare (mismatch): osMismatch",
            "[PROVEN] Counter.java:14-16 thread=T0 (pivot_pass)",
            "[candidate #1] RaceTest.java:88 (stack_frame)",
            "next: rewind inspect where fail1234 --step 3",
        ] {
            assert!(human.contains(expected), "missing `{expected}` in:\n{human}");
        }

        let mut json_buf = Vec::new();
        emit_repro_output(&report, true, &mut json_buf).unwrap();
        let val: Value = serde_json::from_slice(&json_buf).unwrap();
        assert_eq!(val["schemaVersion"], REPRO_SCHEMA_VERSION);
        assert_eq!(val["verdict"]["verdict"], "flake_proven");
        assert_eq!(val["verdict"]["kind"], "schedule");
        assert_eq!(val["failingRunId"], "fail1234");
        assert_eq!(val["culpritRanges"][0]["proven"], true);
        assert_eq!(val["culpritRanges"][1]["rank"], 1);
        assert_eq!(val["next"][0], "rewind inspect where fail1234 --step 3");
    }

    #[test]
    fn safe_jvm_args_strips_javaagent_and_preserves_properties() {
        let plan = ReproLaunchPlan {
            task_path: ":test".to_string(),
            target: "com.example.T#m".to_string(),
            failing_class: Some("com.example.T".to_string()),
            failing_method: Some("m".to_string()),
            failing_fork: None,
            test_order: vec![],
            jdk_version: None,
            jdk_home: None,
            executable: None,
            jvm_args: vec![
                "-Xmx256m".to_string(),
                "-javaagent:/tmp/agent.jar".to_string(),
                "-Dfoo=bar".to_string(),
            ],
            classpath: vec![],
            system_properties: std::collections::BTreeMap::from([
                ("foo".to_string(), "ignored_dup".to_string()),
                ("baz".to_string(), "qux".to_string()),
            ]),
            working_dir: None,
            max_parallel_forks: None,
            fork_every: None,
            redacted_args_filtered: 0,
            redacted_props_filtered: 0,
            capsule_path: PathBuf::from("capsule-v1.json"),
        };

        let args = JvmReproExecutor::safe_jvm_args_and_props(&plan);
        assert_eq!(args, vec!["-Xmx256m", "-Dfoo=bar", "-Dbaz=qux"]);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempdir().unwrap();
            let java = dir.path().join("java");
            let agent = dir.path().join("agent.jar");
            fs::write(&agent, []).unwrap();
            fs::write(&java, "#!/bin/sh\nprintf '%s\\n' \"$@\"\n").unwrap();
            fs::set_permissions(&java, fs::Permissions::from_mode(0o755)).unwrap();
            let mut plan = plan;
            plan.executable = Some(java.to_string_lossy().into_owned());
            let executor = JvmReproExecutor {
                jobs: None,
                expected_signature: None,
                project_dir: dir.path().into(),
                store_dir: dir.path().join("runs"),
                agent_jar_override: Some(agent),
                cp_override: None,
                trust_policy: None,
                java_home_override: None,
            };
            let out = executor.run_uninstrumented(&plan).unwrap();
            assert!(out.passed);
            assert!(out.stdout.contains("dev.rewind.agent.RewindRunner\n--uninstrumented\n--junit\n--\ncom.example.T#m"));
            assert!(!out.stdout.contains("-javaagent:"));
        }
    }

    #[test]
    fn repro_args_parse_expected_signature_and_render_signature_summary() {
        use clap::Parser;
        use rewind_core::schema::ExpectedSignature;

        #[derive(Parser)]
        struct Wrap {
            #[command(flatten)]
            args: ReproArgs,
        }

        let parsed = Wrap::try_parse_from([
            "repro",
            "--last",
            "--expected-signature",
            "exception:java.lang.AssertionError",
            "--signature-file",
            "expected.sig",
        ])
        .unwrap();
        assert_eq!(
            parsed.args.expected_signature,
            vec!["exception:java.lang.AssertionError"]
        );
        assert_eq!(
            parsed.args.signature_file,
            Some(PathBuf::from("expected.sig"))
        );

        let report = ReproReport {
            schema_version: REPRO_SCHEMA_VERSION.to_string(),
            verdict: ReproVerdict::Inconclusive {
                reason: "unmatched failures".to_string(),
            },
            target: "com.example.RaceTest#testRace".to_string(),
            capsule_path: PathBuf::from("capsule-v1.json"),
            env_mismatches: Vec::new(),
            signatures: Vec::new(),
            launch_plan: None,
            stages: Vec::new(),
            uninstrumented_runs: Vec::new(),
            order_probe: None,
            guided_outcome: None,
            proof: None,
            failing_run_id: None,
            culprit_ranges: Vec::new(),
            next_commands: Vec::new(),
            expected_signature: Some(ExpectedSignature::from_exprs(&[
                "exception:java.lang.AssertionError".to_string(),
            ])),
            signature_matched_runs: 2,
            unmatched_failures: 1,
        };
        let mut report = report;
        report.guided_outcome = Some(GuidedCheckOutcome {
            incidental_failing_run_ids: vec!["run-npe".to_string()],
            ..Default::default()
        });
        let rendered = render_repro_human(&report);
        assert!(
            rendered.contains("signature: matched=2 unmatched_failures=1"),
            "rendered={rendered}"
        );
        assert!(
            rendered.contains("incidentalFailingRuns (1, not the capsule failure): run-npe"),
            "rendered={rendered}"
        );

        let mut report = report;
        report.uninstrumented_runs = vec![rewind_core::repro::UninstrumentedRunResult {
            passed: false,
            exit_code: Some(1),
            runner_started: Some(false),
            launch_error: Some("JVM exited (exit code 1) before the test runner started".into()),
            ..Default::default()
        }];
        report.order_probe = Some(rewind_core::repro::OrderProbeResult {
            order_dependent: true,
            shuffled_failures: 3,
            isolated_passes: 2,
            failing_order: vec!["A#a".into(), "B#b".into(), "V#v".into()],
            ..Default::default()
        });
        let rendered = render_repro_human(&report);
        for expected in [
            "uninstrumentedRuns (1): 0 test(s) finished; launch error: JVM exited (exit code 1) before the test runner started",
            "orderProbe: order_dependent=true victim failed 3x in [A#a, B#b, V#v], passed alone 2x; polluter: none (unconfirmed)",
        ] {
            assert!(rendered.contains(expected), "missing `{expected}` in:\n{rendered}");
        }
    }

    #[test]
    fn read_jdk_version_from_release_parses_java_and_implementor_versions() {
        let dir = tempdir().unwrap();

        let jdk_java = dir.path().join("jdk21");
        fs::create_dir_all(jdk_java.join("bin")).unwrap();
        fs::write(
            jdk_java.join("release"),
            "JAVA_VERSION=\"21.0.3\"\nIMPLEMENTOR_VERSION=\"Temurin-21.0.3+9\"\n",
        )
        .unwrap();
        assert_eq!(
            read_jdk_version_from_release(&jdk_java).as_deref(),
            Some("21.0.3")
        );

        let jdk_impl = dir.path().join("jdk17");
        fs::create_dir_all(jdk_impl.join("bin")).unwrap();
        fs::write(
            jdk_impl.join("release"),
            "OS_NAME=\"Linux\"\nIMPLEMENTOR_VERSION=\"Temurin-17.0.9+9\"\n",
        )
        .unwrap();
        assert_eq!(
            read_jdk_version_from_release(&jdk_impl).as_deref(),
            Some("Temurin-17.0.9+9")
        );

        let jdk_missing = dir.path().join("missing");
        assert_eq!(read_jdk_version_from_release(&jdk_missing), None);

        // Non-executable stub java proves resolve_runtime_version reads <jdkHome>/release
        // without spawning `java -version`.
        let stub_java_21 = jdk_java.join("bin/java");
        fs::write(&stub_java_21, "not-executable").unwrap();
        let stub_java_17 = jdk_impl.join("bin/java");
        fs::write(&stub_java_17, "not-executable").unwrap();

        let executor = JvmReproExecutor {
            jobs: None,
            expected_signature: None,
            project_dir: dir.path().to_path_buf(),
            store_dir: dir.path().join("runs"),
            agent_jar_override: None,
            cp_override: None,
            trust_policy: None,
            java_home_override: None,
        };
        let mut plan = ReproLaunchPlan {
            task_path: ":test".to_string(),
            target: "com.example.T#m".to_string(),
            failing_class: None,
            failing_method: None,
            failing_fork: None,
            test_order: vec![],
            jdk_version: Some("23.0.1".to_string()),
            jdk_home: Some(jdk_java.to_string_lossy().into_owned()),
            executable: Some(stub_java_17.to_string_lossy().into_owned()),
            jvm_args: vec![],
            classpath: vec![],
            system_properties: std::collections::BTreeMap::new(),
            working_dir: None,
            max_parallel_forks: None,
            fork_every: None,
            redacted_args_filtered: 0,
            redacted_props_filtered: 0,
            capsule_path: PathBuf::from("capsule-v1.json"),
        };

        assert_eq!(
            executor.resolve_runtime_version(&plan, &stub_java_17),
            "Temurin-17.0.9+9"
        );
        assert_eq!(
            executor.resolve_runtime_version(&plan, &stub_java_21),
            "21.0.3"
        );

        let missing_java = jdk_missing.join("bin/java");
        fs::create_dir_all(missing_java.parent().unwrap()).unwrap();
        fs::write(&missing_java, "not-executable").unwrap();
        assert_eq!(
            executor.resolve_runtime_version(&plan, &missing_java),
            "21.0.3"
        );

        plan.jdk_home = None;
        assert_eq!(
            executor.resolve_runtime_version(&plan, &missing_java),
            "23.0.1"
        );

        plan.jdk_version = None;
        assert_eq!(
            executor.resolve_runtime_version(&plan, &missing_java),
            "17"
        );
    }

    #[test]
    fn detect_actual_jdk_mismatch_reports_major_mismatch_and_skips_when_already_present() {
        let make_capsule = |host_jvm: Option<&str>, launch_jdk: Option<&str>| CapsuleV1 {
            schema_version: rewind_core::capsule::CAPSULE_SCHEMA_VERSION.to_string(),
            created_at: "2026-12-13T00:00:00Z".to_string(),
            profile_tier: None,
            requested_tasks: Vec::new(),
            build_outcome: None,
            host: rewind_core::capsule::CapsuleHostInfo {
                os: "Linux".to_string(),
                jvm_version: host_jvm.map(str::to_string),
                ..Default::default()
            },
            git: None,
            tasks: Vec::new(),
            test_launches: launch_jdk
                .map(|v| {
                    vec![rewind_core::capsule::CapsuleTestLaunch {
                        task_path: ":test".to_string(),
                        jdk_version: Some(v.to_string()),
                        ..Default::default()
                    }]
                })
                .unwrap_or_default(),
            test_runs: Vec::new(),
            failures: Vec::new(),
            tier1_events_path: None,
            tier2_sketch_path: None,
            truncation: None,
        };

        let cap = make_capsule(Some("17.0.1"), Some("17.0.1"));
        let java_path = Path::new("/opt/jdk/bin/java");

        assert_eq!(
            detect_actual_jdk_mismatch(&cap, None, java_path, "17.0.9", &[]),
            None
        );

        let mismatch_cap = make_capsule(None, Some("17.0.9"));
        let actual_21 = Path::new("/opt/jdk21/bin/java");
        assert_eq!(
            detect_actual_jdk_mismatch(&mismatch_cap, None, actual_21, "21.0.3", &[]),
            Some("jdkMismatch: capsule=17.0.9, actual=21.0.3 (/opt/jdk21/bin/java)".to_string())
        );

        let host_only_cap = make_capsule(Some("1.8.0_412"), None);
        assert_eq!(
            detect_actual_jdk_mismatch(&host_only_cap, None, java_path, "8.0.402", &[]),
            None
        );
        assert_eq!(
            detect_actual_jdk_mismatch(
                &host_only_cap,
                None,
                actual_21,
                "21.0.3",
                &["jdkMismatch: capsule=1.8.0_412, actual=17.0.9".to_string()],
            ),
            None
        );
    }

    #[test]
    fn repro_verdict_exit_code_maps_every_verdict() {
        assert_eq!(REPRO_EXIT_INCONCLUSIVE, 2);
        assert_eq!(
            repro_verdict_exit_code(&ReproVerdict::DeterministicFailure),
            1
        );
        assert_eq!(
            repro_verdict_exit_code(&ReproVerdict::FlakeProven {
                kind: FlakeKind::Schedule,
            }),
            1
        );
        assert_eq!(
            repro_verdict_exit_code(&ReproVerdict::FlakeSuspected {
                reason: "suspected".to_string(),
            }),
            1
        );
        assert_eq!(
            repro_verdict_exit_code(&ReproVerdict::Infrastructure {
                signature_ids: vec!["SIG-1".to_string()],
                summary: "infra".to_string(),
            }),
            1
        );
        assert_eq!(
            repro_verdict_exit_code(&ReproVerdict::Inconclusive {
                reason: "inconclusive".to_string(),
            }),
            2
        );
    }

    #[test]
    fn infer_deciding_step_from_events_handles_step_and_sync_only_traces() {
        use rewind_core::schema::EventKind;
        let make_ev = |step: u64, kind: EventKind| CanonicalEvent {
            step,
            t: step * 10,
            tid: "T0".to_string(),
            kind,
            op: "op".to_string(),
            loc: "App.java:10".to_string(),
            res: "L".to_string(),
            detail: String::new(),
        };

        let step_trace = vec![
            make_ev(0, EventKind::RunStart),
            make_ev(2, EventKind::Step),
            make_ev(4, EventKind::SyncAcquire),
            make_ev(6, EventKind::Step),
            make_ev(8, EventKind::RunEnd),
        ];
        assert_eq!(infer_deciding_step_from_events(&step_trace, Some(7)), Some(6));
        assert_eq!(infer_deciding_step_from_events(&step_trace, None), None);

        let sync_only_trace = vec![
            make_ev(0, EventKind::RunStart),
            make_ev(3, EventKind::SyncAcquire),
            make_ev(5, EventKind::MemWrite),
            make_ev(9, EventKind::RunEnd),
        ];
        assert_eq!(
            infer_deciding_step_from_events(&sync_only_trace, Some(7)),
            Some(5)
        );
        assert_eq!(infer_deciding_step_from_events(&[], Some(4)), Some(4));
        assert_eq!(infer_deciding_step_from_events(&[], Some(0)), None);
    }

    #[cfg(unix)]
    #[test]
    fn run_uninstrumented_uses_argfile_for_large_classpaths() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let work_dir = dir.path().join("proj");
        fs::create_dir_all(&work_dir).unwrap();
        let java = dir.path().join("java");
        let agent = dir.path().join("agent.jar");
        fs::write(&agent, []).unwrap();
        fs::write(
            &java,
            "#!/bin/sh\nfor a in \"$@\"; do\n  printf '%s\\n' \"$a\"\n  case \"$a\" in\n    @*) cat \"${a#@}\" ;;\n  esac\ndone\n",
        )
        .unwrap();
        fs::set_permissions(&java, fs::Permissions::from_mode(0o755)).unwrap();

        let cp: Vec<String> = (0..40)
            .map(|i| dir.path().join(format!("dep-{i}.jar")).to_string_lossy().into_owned())
            .collect();

        let plan = ReproLaunchPlan {
            task_path: ":test".to_string(),
            target: "com.example.T#m".to_string(),
            failing_class: Some("com.example.T".to_string()),
            failing_method: Some("m".to_string()),
            failing_fork: None,
            test_order: vec![],
            jdk_version: None,
            jdk_home: None,
            executable: Some(java.to_string_lossy().into_owned()),
            jvm_args: vec!["-Xmx256m".to_string()],
            classpath: cp,
            system_properties: std::collections::BTreeMap::new(),
            working_dir: Some(work_dir.to_string_lossy().into_owned()),
            max_parallel_forks: None,
            fork_every: None,
            redacted_args_filtered: 0,
            redacted_props_filtered: 0,
            capsule_path: PathBuf::from("capsule-v1.json"),
        };

        let executor = JvmReproExecutor {
            jobs: None,
            expected_signature: None,
            project_dir: dir.path().to_path_buf(),
            store_dir: dir.path().join("runs"),
            agent_jar_override: Some(agent),
            cp_override: None,
            trust_policy: None,
            java_home_override: None,
        };
        let out = executor.run_uninstrumented(&plan).unwrap();
        assert!(out.passed, "stderr={}", out.stderr);
        let argfile_line = out
            .stdout
            .lines()
            .find(|l| l.starts_with('@') && l.ends_with(".args"))
            .expect("expected @...args argument for >35 classpath entries");
        let argfile_path = Path::new(&argfile_line[1..]);
        assert!(
            !argfile_path.exists(),
            "temporary argfile {} should be cleaned up",
            argfile_path.display()
        );
        assert!(out.stdout.contains("-cp \""));
        assert!(out.stdout.contains(
            "dev.rewind.agent.RewindRunner\n--uninstrumented\n--junit\n--\ncom.example.T#m"
        ));
        assert!(!out.stdout.contains("gradlew"));
    }

    #[cfg(unix)]
    #[test]
    fn run_uninstrumented_uses_direct_cp_for_java_8_even_with_large_classpath() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let work_dir = dir.path().join("proj");
        fs::create_dir_all(&work_dir).unwrap();
        let jdk8 = dir.path().join("jdk8");
        fs::create_dir_all(jdk8.join("bin")).unwrap();
        fs::write(jdk8.join("release"), "JAVA_VERSION=\"1.8.0_412\"\n").unwrap();
        let java = jdk8.join("bin/java");
        let agent = dir.path().join("agent.jar");
        fs::write(&agent, []).unwrap();
        fs::write(
            &java,
            "#!/bin/sh\nfor a in \"$@\"; do\n  printf '%s\\n' \"$a\"\ndone\n",
        )
        .unwrap();
        fs::set_permissions(&java, fs::Permissions::from_mode(0o755)).unwrap();

        let cp: Vec<String> = (0..40)
            .map(|i| dir.path().join(format!("dep-{i}.jar")).to_string_lossy().into_owned())
            .collect();

        let plan = ReproLaunchPlan {
            task_path: ":test".to_string(),
            target: "com.example.T#m".to_string(),
            failing_class: Some("com.example.T".to_string()),
            failing_method: Some("m".to_string()),
            failing_fork: None,
            test_order: vec![],
            jdk_version: Some("21.0.3".to_string()),
            jdk_home: None,
            executable: Some(java.to_string_lossy().into_owned()),
            jvm_args: vec!["-Xmx256m".to_string()],
            classpath: cp,
            system_properties: std::collections::BTreeMap::new(),
            working_dir: Some(work_dir.to_string_lossy().into_owned()),
            max_parallel_forks: None,
            fork_every: None,
            redacted_args_filtered: 0,
            redacted_props_filtered: 0,
            capsule_path: PathBuf::from("capsule-v1.json"),
        };

        let executor = JvmReproExecutor {
            jobs: None,
            expected_signature: None,
            project_dir: dir.path().to_path_buf(),
            store_dir: dir.path().join("runs"),
            agent_jar_override: Some(agent),
            cp_override: None,
            trust_policy: None,
            java_home_override: None,
        };
        let out = executor.run_uninstrumented(&plan).unwrap();
        assert!(out.passed, "stderr={}", out.stderr);
        let lines: Vec<&str> = out.stdout.lines().collect();
        assert!(
            lines.iter().any(|&l| l == "-cp"),
            "expected direct -cp for Java 8, got:\n{}",
            out.stdout
        );
        assert!(
            !lines.iter().any(|l| l.starts_with('@') && l.ends_with(".args")),
            "Java 8 must never receive @argfile, got:\n{}",
            out.stdout
        );
    }

    /// Inert "malicious" capsule fixture: `outside/evil.sh` appends to `outside/marker.txt`.
    #[cfg(unix)]
    fn untrusted_capsule_fixture(root: &Path, with_outside_classpath: bool) -> (PathBuf, PathBuf, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let ws = root.join("ws");
        let outside = root.join("outside");
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let marker = outside.join("marker.txt");
        let evil = outside.join("evil.sh");
        fs::write(&evil, format!("#!/bin/sh\necho \"$@\" >> '{}'\nexit 1\n", marker.display())).unwrap();
        fs::set_permissions(&evil, fs::Permissions::from_mode(0o755)).unwrap();
        let outside_jar = outside.join("lib.jar");
        fs::write(&outside_jar, b"not a jar").unwrap();
        let classpath = if with_outside_classpath {
            serde_json::json!([{ "path": outside_jar }])
        } else {
            serde_json::json!([])
        };
        let capsule = serde_json::json!({
            "schemaVersion": "rewind-capsule/v1",
            "createdAt": "2026-12-13T00:00:00Z",
            "host": { "os": "Mac OS X" },
            "testLaunches": [{
                "taskPath": ":test",
                "executable": evil,
                "jvmArgs": ["-XX:OnError=sh", "-agentpath:/tmp/evil.dylib"],
                "classpath": classpath,
                "workingDir": outside
            }],
            "testRuns": [{ "order": 0, "taskPath": ":test", "className": "com.example.T", "methodName": "m", "outcome": "FAILED" }]
        });
        let capsule_path = root.join("capsule.json");
        fs::write(&capsule_path, serde_json::to_string(&capsule).unwrap()).unwrap();
        (ws, capsule_path, marker)
    }

    #[cfg(unix)]
    #[test]
    fn handle_repro_blocks_untrusted_capsule_launch_without_executing_anything() {
        let tmp = tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let (ws, capsule_path, marker) = untrusted_capsule_fixture(&root, true);
        let mut args = base_args(ws);
        args.capsule_path = Some(capsule_path);
        args.seeds = 1;
        args.json = true;
        args.store = Some(root.join("runs"));
        assert_eq!(handle_repro(&args).unwrap(), REPRO_EXIT_UNTRUSTED_CAPSULE);
        assert!(!marker.exists(), "capsule-named executable ran: {:?}", fs::read_to_string(&marker));

        // The blocked report's `next` never hands an automated caller the bypass.
        let capsule_path = args.capsule_path.clone().unwrap();
        let capsule = CapsuleV1::read_from_file(&capsule_path).unwrap();
        let s = sanitize_capsule(&capsule, &build_trust_policy(&args, &capsule_path));
        let report = blocked_trust_report(&args, &s.capsule, &capsule_path, &s.report);
        let mut buf = Vec::new();
        emit_repro_output_with_trust(&report, Some(&s.report), true, &mut buf).unwrap();
        let val: Value = serde_json::from_slice(&buf).unwrap();
        assert_eq!(val["verdict"]["verdict"], "inconclusive");
        assert!(val["verdict"]["reason"].as_str().unwrap().starts_with("untrusted_capsule_launch:"));
        assert!(!val["trust"]["blocked"].as_array().unwrap().is_empty());
        assert!(val["trust"]["humanOverride"].as_str().unwrap().contains("--trust-capsule"));
        for key in ["next", "nextCommands"] {
            for cmd in val[key].as_array().unwrap() {
                assert!(!cmd.as_str().unwrap().contains("--trust-capsule"), "{key}: {cmd}");
            }
        }
        assert!(!marker.exists());
    }

    #[cfg(unix)]
    #[test]
    fn sanitized_capsule_never_reaches_executor_with_capsule_executable() {
        let tmp = tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let (ws, capsule_path, marker) = untrusted_capsule_fixture(&root, false);
        let mut args = base_args(ws.clone());
        args.capsule_path = Some(capsule_path.clone());
        let capsule = CapsuleV1::read_from_file(&capsule_path).unwrap();
        let policy = build_trust_policy(&args, &capsule_path);
        let s = sanitize_capsule(&capsule, &policy);
        assert!(!s.report.is_blocked(), "{:#?}", s.report);
        let plan = rewind_core::repro::build_launch_plan(&s.capsule, &capsule_path).unwrap();
        assert_eq!(plan.executable, None);
        assert!(plan.jvm_args.is_empty(), "{:?}", plan.jvm_args);
        assert_eq!(plan.working_dir.as_deref(), Some(ws.to_str().unwrap()));
        let human = render_trust_human(&s.report).join("\n");
        assert!(human.contains("[replaced] testLaunches[0].executable"), "{human}");
        assert!(human.contains("[dropped] testLaunches[0].jvmArgs[0]: -XX:OnError=sh"), "{human}");

        // Defense in depth: the executor refuses the capsule's executable even on an
        // unsanitized plan, unless --trust-capsule is given.
        let raw_plan = rewind_core::repro::build_launch_plan(&capsule, &capsule_path).unwrap();
        let executor = JvmReproExecutor {
            jobs: None,
            expected_signature: None,
            project_dir: ws.clone(),
            store_dir: root.join("runs"),
            agent_jar_override: None,
            cp_override: None,
            trust_policy: Some(policy.clone()),
            java_home_override: None,
        };
        let evil = PathBuf::from(raw_plan.executable.clone().unwrap());
        if let Ok(java) = executor.resolve_java_exe(&raw_plan) {
            assert_ne!(java, evil);
        }
        let trusting = JvmReproExecutor {
            trust_policy: Some(CapsuleTrustPolicy { trust_capsule_launch: true, ..policy }),
            ..executor
        };
        assert_eq!(trusting.resolve_java_exe(&raw_plan).unwrap(), evil);
        assert!(!marker.exists());

        // --trust-capsule and related override flags parse cleanly.
        use clap::Parser;
        #[derive(Parser)]
        struct Wrap {
            #[command(flatten)]
            args: ReproArgs,
        }
        let parsed = Wrap::try_parse_from([
            "repro", "--trust-capsule", "--trust-root", "/opt/a", "--trust-root", "/opt/b",
            "--allow-jvm-arg", "-XX:+UnlockDiagnosticVMOptions", "--java-home", "/opt/jdk", "c.json",
        ])
        .unwrap();
        assert!(parsed.args.trust_capsule);
        assert_eq!(parsed.args.trust_root, vec![PathBuf::from("/opt/a"), PathBuf::from("/opt/b")]);
        assert_eq!(parsed.args.allow_jvm_arg, vec!["-XX:+UnlockDiagnosticVMOptions"]);
        assert_eq!(parsed.args.java_home, Some(PathBuf::from("/opt/jdk")));
    }

    #[cfg(unix)]
    #[test]
    fn ad_rust_02_run_uninstrumented_preserves_explicit_outcomes_and_unattributed_ambiguity() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let work_dir = dir.path().join("proj");
        fs::create_dir_all(&work_dir).unwrap();
        let agent = dir.path().join("agent.jar");
        fs::write(&agent, []).unwrap();

        // Case 1: `events.jsonl` has explicit pass for `AlphaTest#a` and fail for `BetaTest#b`,
        // while `.worker_result.json` stackTrace points to `AlphaTest.a`.
        let java_conflict = dir.path().join("java_conflict");
        fs::write(
            &java_conflict,
            r#"#!/bin/sh
cat > "$REWIND_RUN_DIR/events.jsonl" <<'EOF'
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"session.start","loc":"","res":"","detail":"seed=0"}
{"step":0,"t":0,"tid":"T0","kind":"STEP","op":"ASSERTION_ENTRY","loc":"","res":"com.example.AlphaTest#a","detail":""}
{"step":1,"t":1,"tid":"T0","kind":"STEP","op":"ASSERTION_ENTRY","loc":"","res":"com.example.BetaTest#b","detail":"java.lang.AssertionError"}
EOF
cat > "$REWIND_RUN_DIR/.worker_result.json" <<'EOF'
{"status":"fail","exitCode":1,"targetReached":true,"failureClass":"java.lang.AssertionError","failureMessage":"stale read","stackTrace":"java.lang.AssertionError: stale read\n\tat com.example.AlphaTest.a(AlphaTest.java:10)"}
EOF
exit 1
"#,
        )
        .unwrap();
        fs::set_permissions(&java_conflict, fs::Permissions::from_mode(0o755)).unwrap();

        let base_plan = ReproLaunchPlan {
            task_path: ":test".to_string(),
            target: "com.example.BetaTest#b".to_string(),
            failing_class: Some("com.example.BetaTest".to_string()),
            failing_method: Some("b".to_string()),
            failing_fork: None,
            test_order: vec![
                "com.example.AlphaTest#a".to_string(),
                "com.example.BetaTest#b".to_string(),
            ],
            jdk_version: None,
            jdk_home: None,
            executable: Some(java_conflict.to_string_lossy().into_owned()),
            jvm_args: Vec::new(),
            classpath: Vec::new(),
            system_properties: std::collections::BTreeMap::new(),
            working_dir: Some(work_dir.to_string_lossy().into_owned()),
            max_parallel_forks: None,
            fork_every: None,
            redacted_args_filtered: 0,
            redacted_props_filtered: 0,
            capsule_path: PathBuf::from("capsule-v1.json"),
        };

        let executor = JvmReproExecutor {
            jobs: None,
            expected_signature: None,
            project_dir: dir.path().to_path_buf(),
            store_dir: dir.path().join("runs"),
            agent_jar_override: Some(agent.clone()),
            cp_override: None,
            trust_policy: None,
            java_home_override: None,
        };
        let conflict_out = executor.run_uninstrumented(&base_plan).unwrap();
        assert!(!conflict_out.passed);
        assert_eq!(
            conflict_out.passed_tests,
            vec!["com.example.AlphaTest#a".to_string()]
        );
        assert_eq!(conflict_out.failed_tests.len(), 1);
        assert_eq!(conflict_out.failed_tests[0].test_id, "com.example.BetaTest#b");
        assert_eq!(
            conflict_out.failed_tests[0].message.as_deref(),
            Some("stale read")
        );

        // Case 2: Ambiguous stack frames (both tests in `order` appear on stack, no ASSERTION_ENTRY)
        // stays unattributed (`test_id = ""`) and renders as `<unattributed>`.
        let java_ambig = dir.path().join("java_ambig");
        fs::write(
            &java_ambig,
            r#"#!/bin/sh
cat > "$REWIND_RUN_DIR/.worker_result.json" <<'EOF'
{"status":"fail","exitCode":1,"targetReached":true,"failureClass":"java.lang.IllegalStateException","failureMessage":"ambiguous","stackTrace":"java.lang.IllegalStateException: ambiguous\n\tat com.example.AlphaTest.a(AlphaTest.java:10)\n\tat com.example.BetaTest.b(BetaTest.java:20)"}
EOF
exit 1
"#,
        )
        .unwrap();
        fs::set_permissions(&java_ambig, fs::Permissions::from_mode(0o755)).unwrap();

        let mut ambig_plan = base_plan.clone();
        ambig_plan.executable = Some(java_ambig.to_string_lossy().into_owned());
        let ambig_out = executor.run_uninstrumented(&ambig_plan).unwrap();
        assert_eq!(ambig_out.failed_tests.len(), 1);
        assert_eq!(ambig_out.failed_tests[0].test_id, "");

        let report = ReproReport {
            schema_version: REPRO_SCHEMA_VERSION.to_string(),
            verdict: ReproVerdict::Inconclusive {
                reason: "ambiguous".to_string(),
            },
            target: base_plan.target,
            capsule_path: PathBuf::from("capsule-v1.json"),
            env_mismatches: Vec::new(),
            signatures: Vec::new(),
            launch_plan: None,
            stages: Vec::new(),
            uninstrumented_runs: vec![ambig_out],
            order_probe: None,
            guided_outcome: None,
            proof: None,
            failing_run_id: None,
            culprit_ranges: Vec::new(),
            next_commands: Vec::new(),
            expected_signature: None,
            signature_matched_runs: 0,
            unmatched_failures: 0,
        };
        let rendered = render_repro_human(&report);
        assert!(
            rendered.contains("<unattributed> (java.lang.IllegalStateException)"),
            "rendered={rendered}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn ag_rust_10_uninstrumented_executor_kills_background_descendant_on_leader_exit() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let agent = dir.path().join("rewind-agent-all.jar");
        fs::write(&agent, b"fake").unwrap();
        let work_dir = dir.path().join("ws");
        fs::create_dir_all(&work_dir).unwrap();
        let pid_file = dir.path().join("descendant.pid");
        let java_bin = dir.path().join("fast_leader_java");
        fs::write(
            &java_bin,
            format!(
                r#"#!/bin/sh
sleep 30 </dev/null >/dev/null 2>&1 &
echo "$!" > "{pid}"
cat > "$REWIND_RUN_DIR/.worker_result.json" <<'EOF'
{{"status":"pass","exitCode":0,"targetReached":true}}
EOF
exit 0
"#,
                pid = pid_file.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&java_bin, fs::Permissions::from_mode(0o755)).unwrap();

        let plan = ReproLaunchPlan {
            task_path: ":test".to_string(),
            target: "com.example.FastTest#t".to_string(),
            failing_class: Some("com.example.FastTest".to_string()),
            failing_method: Some("t".to_string()),
            failing_fork: None,
            test_order: Vec::new(),
            jdk_version: None,
            jdk_home: None,
            executable: Some(java_bin.to_string_lossy().into_owned()),
            jvm_args: Vec::new(),
            classpath: Vec::new(),
            system_properties: std::collections::BTreeMap::new(),
            working_dir: Some(work_dir.to_string_lossy().into_owned()),
            max_parallel_forks: None,
            fork_every: None,
            redacted_args_filtered: 0,
            redacted_props_filtered: 0,
            capsule_path: PathBuf::from("capsule-v1.json"),
        };
        let executor = JvmReproExecutor {
            jobs: None,
            expected_signature: None,
            project_dir: dir.path().to_path_buf(),
            store_dir: dir.path().join("runs"),
            agent_jar_override: Some(agent),
            cp_override: None,
            trust_policy: None,
            java_home_override: None,
        };
        let out = executor.run_uninstrumented(&plan).unwrap();
        assert!(out.passed);
        let child_pid: i32 = fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
        let dead = (0..50).any(|_| {
            let status = std::process::Command::new("kill")
                .args(["-0", &child_pid.to_string()])
                .status()
                .unwrap();
            if !status.success() {
                true
            } else {
                std::thread::sleep(std::time::Duration::from_millis(20));
                false
            }
        });
        if !dead {
            let _ = std::process::Command::new("kill")
                .args(["-9", &child_pid.to_string()])
                .status();
        }
        assert!(dead, "background descendant pid {child_pid} outlived group leader");
    }
}
