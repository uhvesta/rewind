//! End-to-end failure capsule reproduction (`rewind repro`) CLI handler and JVM executor.

use crate::pointers::{attach_next_json, print_next_pointers};
use anyhow::{bail, Context, Result};
use clap::Args;
use rewind_cli_common::commands::{flush_ignoring_broken_pipe, write_line_ignoring_broken_pipe};
use rewind_core::capsule::{find_latest_capsule, CapsuleV1, SyncSketchV1};
use rewind_core::guided::{execute_guided_check_with_config, GuidedConfig};
use rewind_core::hash::hash_jvm_inputs_with_config;
use rewind_core::prove::{prove_auto, CausalProof, ProveConfig};
use rewind_core::repro::{
    execute_repro, FlakeKind, GuidedCheckOutcome, OrderProbeResult, ReproConfig, ReproExecutor,
    ReproLaunchPlan, ReproReport, ReproVerdict, UninstrumentedRunResult,
};
use rewind_core::runner::{wall_timeout_ms_from_env, RunMode, RunRequest};
use rewind_core::schema::{
    CanonicalEvent, PerturbationConfig, RuntimeKind, StrategyKind, DEFAULT_LOCALE,
    DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS,
};
use rewind_core::store::{resolve_store_with_workdir, RunStore};
use rewind_core::triage::{run_triage, TriageRequest};
use rewindjvm_cli::agent::{
    find_agent_jar, find_java_executable, query_java_version, resolve_classpath,
};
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

    /// Number of sketch-guided schedule exploration seeds (default: 200).
    #[arg(long, default_value_t = 200, value_name = "N")]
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

    /// Path to a `capsule-v1.json` file (optional when `--last` is specified).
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
            "no capsule-v1.json found under '{}' (run Gradle with rewind-profile-init.gradle.kts first)",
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
        if let Some(ref exe) = plan.executable {
            let p = PathBuf::from(exe);
            if p.is_file() {
                return Ok(p);
            }
        }
        if let Some(ref home) = plan.jdk_home {
            let java_bin = if cfg!(windows) { "java.exe" } else { "java" };
            let candidate = PathBuf::from(home).join("bin").join(java_bin);
            if candidate.is_file() {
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
        if let Some(ver) = plan
            .jdk_version
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return ver.to_string();
        }
        if let Some(home) = plan.jdk_home.as_deref().filter(|s| !s.trim().is_empty()) {
            if let Some(ver) = read_jdk_version_from_release(Path::new(home)) {
                return ver;
            }
        }
        if let Some(ver) = java_exe
            .parent()
            .and_then(Path::parent)
            .and_then(read_jdk_version_from_release)
        {
            return ver;
        }
        if let Ok(canon) = java_exe.canonicalize() {
            if let Some(ver) = canon
                .parent()
                .and_then(Path::parent)
                .and_then(read_jdk_version_from_release)
            {
                return ver;
            }
        }
        query_java_version(java_exe).unwrap_or_else(|_| "17".to_string())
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
        .unwrap_or_else(|_| "sha256:capsule".to_string());

        let worker = JvmWorker {
            java_exe,
            agent_jar,
            classpath: classpath_string,
            jvm_args,
            environment: Vec::new(),
            junit_mode: true,
            work_dir,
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
        let mut cmd = Command::new(self.resolve_java_exe(plan)?);
        cmd.current_dir(work_dir)
            .env_remove("REWIND_CONFIG")
            .args(Self::safe_jvm_args_and_props(plan))
            .args(rewindjvm_cli::worker::classpath_args(
                &classpath,
                &argfile_dir,
            )?)
            .args([
                "dev.rewind.agent.RewindRunner",
                "--uninstrumented",
                "--junit",
                &target,
            ]);

        let start = Instant::now();
        let output = cmd
            .output()
            .context("failed to execute uninstrumented test command")?;
        let duration_ms = start.elapsed().as_millis() as u64;

        Ok(UninstrumentedRunResult {
            passed: output.status.success(),
            exit_code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            duration_ms,
        })
    }

    fn run_order_probes(
        &self,
        plan: &ReproLaunchPlan,
        order_seeds: u64,
    ) -> Result<OrderProbeResult> {
        let store = RunStore::new(self.store_dir.clone());
        let (triage_target, suite_target, suite_tests) = if plan.test_order.len() > 1 {
            (
                plan.target.clone(),
                Some(plan.test_order.join(" ")),
                plan.test_order.clone(),
            )
        } else {
            let class_or_target = plan
                .failing_class
                .clone()
                .unwrap_or_else(|| plan.target.clone());
            (class_or_target, None, Vec::new())
        };

        let (worker, base_req) =
            self.build_worker_and_request(plan, StrategyKind::Pct, &triage_target)?;
        let req = TriageRequest {
            base_req,
            suite_target,
            suite_tests,
            order_seeds,
            extra_log_path: None,
            existing_run_id: None,
            project_dir: self.project_dir.clone(),
        };

        let report = run_triage(&store, &worker, &req)?;
        let isolated_passed = report.isolated_status.map(|s| s.is_pass());
        let shuffled_failures = usize::from(report.order_dependent);
        let shuffled_passes = report
            .runs_executed
            .saturating_sub(1 + shuffled_failures);
        let polluter = if report.order_dependent {
            plan.test_order
                .iter()
                .find(|t| *t != &plan.target)
                .cloned()
        } else {
            None
        };

        Ok(OrderProbeResult {
            order_dependent: report.order_dependent,
            isolated_passed,
            shuffled_failures,
            shuffled_passes,
            polluter,
            detail: report.summary,
        })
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
    if json_mode {
        let val = attach_next_json(
            serde_json::to_value(report)?,
            report.next_commands.clone(),
        );
        write_line_ignoring_broken_pipe(
            out,
            format_args!("{}", serde_json::to_string_pretty(&val)?),
        )?;
        return flush_ignoring_broken_pipe(out);
    }

    let rendered = render_repro_human(report);
    for line in rendered.lines() {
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
    let capsule = CapsuleV1::read_from_file(&capsule_path)?;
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
    };

    let report = execute_repro(&capsule, &cfg, &executor)?;
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    emit_repro_output(&report, args.json, &mut out)?;
    Ok(0)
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
        assert!(err_none.to_string().contains("no capsule-v1.json found"));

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
                "rewind where --run fail1234 --step 3".to_string(),
                "rewind prove --run fail1234".to_string(),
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
            "next: rewind where --run fail1234 --step 3",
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
        assert_eq!(val["next"][0], "rewind where --run fail1234 --step 3");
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
            };
            let out = executor.run_uninstrumented(&plan).unwrap();
            assert!(out.passed);
            assert!(out.stdout.contains("dev.rewind.agent.RewindRunner\n--uninstrumented\n--junit\ncom.example.T#m"));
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
        let rendered = render_repro_human(&report);
        assert!(
            rendered.contains("signature: matched=2 unmatched_failures=1"),
            "rendered={rendered}"
        );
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

        assert_eq!(executor.resolve_runtime_version(&plan, &stub_java_17), "23.0.1");

        plan.jdk_version = None;
        assert_eq!(executor.resolve_runtime_version(&plan, &stub_java_17), "21.0.3");

        plan.jdk_home = None;
        assert_eq!(
            executor.resolve_runtime_version(&plan, &stub_java_17),
            "Temurin-17.0.9+9"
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
            "dev.rewind.agent.RewindRunner\n--uninstrumented\n--junit\ncom.example.T#m"
        ));
        assert!(!out.stdout.contains("gradlew"));
    }
}
