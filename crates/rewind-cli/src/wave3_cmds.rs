//! Wave-3 unified CLI subcommand handlers (`unleash`, `bazel-wrap`, `install-maven`,
//! `install-pytest`, `verify-config-cache`, `verify-ic`, `import-failure`, `classify-diff`).

use crate::pointers::{attach_next_json, print_next_pointers, shell_quote_arg};
use anyhow::{bail, Context, Result};
use clap::{Args, ValueEnum};
use rewind_cli_common::commands::{flush_ignoring_broken_pipe, write_line_ignoring_broken_pipe};
use rewind_core::bazel_wrap::{
    run_bazel_wrap, BazelTargetKind, BazelWrapConfig, BazelWrapReport,
};
use rewind_core::capsule_v2::FlakeAxis;
use rewind_core::classify_diff::{
    classify_failures_batch, parse_unified_diff, DiffClassification, DiffImpactVerdict,
    DiffSummary, TestCoverageProfile,
};
use rewind_core::import_failure::{import_from_file, import_from_log, ImportedFailure};
use rewind_core::maven_runner::{
    install_maven_always_on, maven_install_status, uninstall_maven_always_on, MavenInstallConfig,
    MavenInstallResult, MavenInstallStatus, DEFAULT_MAVEN_EXTENSION_VERSION,
};
use rewind_core::unleash::{
    build_ranked_proof_report, discover_project, prune_pure_tests, BuildSystemKind,
    DiscoveryManifest, FlakeCandidate, ProbeArm, RiskVector, TestRiskProfile,
    ThompsonBanditAllocator, UnleashProofReport,
};
use rewind_core::verify_config_cache::{
    verify_config_cache, ConfigCacheProblemsMode, VerifyConfigCacheConfig, VerifyConfigCacheReport,
};
use rewind_core::verify_ic::{verify_incremental_compilation, VerifyIcConfig, VerifyIcReport};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const PYTEST_BEGIN_MARKER: &str = "# rewind:always-on:begin";
const PYTEST_END_MARKER: &str = "# rewind:always-on:end";

fn ensure_parent_dir(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create directory {}", parent.display()))?;
        }
    }
    Ok(())
}

fn emit_json_with_next(value: Value, next: Vec<String>) -> Result<()> {
    let payload = attach_next_json(value, next);
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    write_line_ignoring_broken_pipe(
        &mut out,
        format_args!("{}", serde_json::to_string_pretty(&payload)?),
    )?;
    flush_ignoring_broken_pipe(&mut out)
}

fn emit_text_with_next(lines: &[String], next: &[String]) -> Result<()> {
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    for line in lines {
        if !write_line_ignoring_broken_pipe(&mut out, format_args!("{line}"))? {
            return flush_ignoring_broken_pipe(&mut out);
        }
    }
    print_next_pointers(&mut out, next)?;
    flush_ignoring_broken_pipe(&mut out)
}

fn push_unique_next(next: &mut Vec<String>, cmd: String) {
    if !cmd.is_empty() && !next.contains(&cmd) {
        next.push(cmd);
    }
}

// ---------------------------------------------------------------------------
// 1. unleash
// ---------------------------------------------------------------------------

/// CLI arguments for `rewind unleash`.
#[derive(Clone, Debug, Args)]
pub struct UnleashArgs {
    /// Repository root directory to discover and hunt flakes in.
    #[arg(long, default_value = ".", value_name = "PATH")]
    pub dir: PathBuf,

    /// Maximum deterministic Thompson-bandit probe budget.
    #[arg(long, default_value_t = 32, value_name = "N")]
    pub budget: usize,

    /// Deterministic PRNG seed for Thompson bandit allocation.
    #[arg(long, default_value_t = 0, value_name = "U64")]
    pub seed: u64,

    /// Optional JSON file of `Vec<TestRiskProfile>` overriding Phase 1 static profiles.
    #[arg(long, value_name = "PATH")]
    pub profiles: Option<PathBuf>,

    /// Optional JSON file of `Vec<FlakeCandidate>` to evaluate through Phase 3 quarantine gates.
    #[arg(long, value_name = "PATH")]
    pub candidates: Option<PathBuf>,

    /// Write the `rewind-proof/v1` ranked report JSON to this path.
    #[arg(long, value_name = "PATH")]
    pub out: Option<PathBuf>,

    /// Emit machine-readable `rewind-proof/v1` JSON including `"next"` pointers.
    #[arg(long)]
    pub json: bool,
}

fn format_build_system(kind: BuildSystemKind) -> &'static str {
    match kind {
        BuildSystemKind::Gradle => "gradle",
        BuildSystemKind::Maven => "maven",
        BuildSystemKind::Bazel => "bazel",
        BuildSystemKind::PythonUv => "python-uv",
        BuildSystemKind::PythonPoetry => "python-poetry",
        BuildSystemKind::PythonPytest => "python-pytest",
        BuildSystemKind::PythonUnittest => "python-unittest",
    }
}

fn format_probe_arm(arm: ProbeArm) -> &'static str {
    match arm {
        ProbeArm::PosSchedule => "pos_schedule",
        ProbeArm::SurgicalSchedule => "surgical_schedule",
        ProbeArm::SyncPRaceWitness => "syncp_race_witness",
        ProbeArm::StaleReadsWeakCas => "stale_reads_weak_cas",
        ProbeArm::NonDexShuffle => "nondex_shuffle",
        ProbeArm::ClockDeadlineMargin => "clock_deadline_margin",
        ProbeArm::TuscanOrder => "tuscan_order",
    }
}

fn build_unleash_next(
    dir: &Path,
    manifest: &DiscoveryManifest,
    proof_report: &UnleashProofReport,
) -> Vec<String> {
    let mut next = Vec::new();
    let has_gradle = manifest
        .build_systems
        .contains(&BuildSystemKind::Gradle);
    if let Some(top) = proof_report.admitted_flakes.first() {
        push_unique_next(
            &mut next,
            format!(
                "rewind check --all-deterministic --seeds 200 -- {}",
                shell_quote_arg(&top.test_id)
            ),
        );
        push_unique_next(
            &mut next,
            format!("rewind triage -- {}", shell_quote_arg(&top.test_id)),
        );
    } else if let Some(first_suite) = manifest.suites.first() {
        if first_suite.runtime == "python" {
            push_unique_next(
                &mut next,
                format!(
                    "rewind check --runtime python --all-deterministic --seeds 50 -- {}",
                    shell_quote_arg(&first_suite.task_or_target)
                ),
            );
        } else {
            push_unique_next(
                &mut next,
                format!("rewind scan --dir {}", shell_quote_arg(&dir.to_string_lossy())),
            );
        }
        if has_gradle {
            push_unique_next(
                &mut next,
                format!(
                    "rewind audit-bytecode --project-dir {} --gradle",
                    shell_quote_arg(&dir.to_string_lossy())
                ),
            );
        }
    } else {
        if has_gradle {
            push_unique_next(
                &mut next,
                format!(
                    "rewind audit-bytecode --project-dir {} --gradle",
                    shell_quote_arg(&dir.to_string_lossy())
                ),
            );
        }
        push_unique_next(
            &mut next,
            format!("rewind scan --dir {}", shell_quote_arg(&dir.to_string_lossy())),
        );
    }
    next
}

fn render_unleash_lines(
    manifest: &DiscoveryManifest,
    probe_plan: &[ProbeArm],
    proof_report: &UnleashProofReport,
    out_path: Option<&Path>,
) -> Vec<String> {
    let systems = if manifest.build_systems.is_empty() {
        "none".to_string()
    } else {
        manifest
            .build_systems
            .iter()
            .copied()
            .map(format_build_system)
            .collect::<Vec<_>>()
            .join(", ")
    };

    let mut arm_counts: BTreeMap<&'static str, usize> = BTreeMap::new();
    for arm in probe_plan {
        *arm_counts.entry(format_probe_arm(*arm)).or_default() += 1;
    }
    let arm_summary = if arm_counts.is_empty() {
        "none".to_string()
    } else {
        arm_counts
            .into_iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(", ")
    };

    let prune = &proof_report.prune_report;
    let mut lines = vec![
        format!(
            "unleash ({}): root={} build_systems=[{}] suites={}",
            proof_report.schema_version,
            manifest.repo_root,
            systems,
            manifest.suites.len()
        ),
        format!(
            "phase-1 prune: total={} pruned_pure={} retained_concurrency={} retained_order_pollution={} edges={}",
            prune.total_tests,
            prune.pruned_pure_tests.len(),
            prune.retained_for_concurrency.len(),
            prune.retained_for_order_pollution.len(),
            prune.pollution_edges.len()
        ),
        format!(
            "phase-2 bandit: budget={} allocations=[{}]",
            probe_plan.len(),
            arm_summary
        ),
        format!(
            "phase-3 quarantine: admitted={} rejected={}",
            proof_report.admitted_flakes.len(),
            proof_report.rejected_candidates.len()
        ),
    ];

    for (idx, flake) in proof_report.admitted_flakes.iter().take(5).enumerate() {
        lines.push(format!(
            "  #{}: {} (severity={:.2}, arm={}, axis={:?}, culprit={})",
            idx + 1,
            flake.test_id,
            flake.severity_score,
            format_probe_arm(flake.arm),
            flake.axis,
            flake.culprit_loc.as_deref().unwrap_or("unknown")
        ));
    }

    if let Some(path) = out_path {
        lines.push(format!("wrote proof report: {}", path.display()));
    }

    lines
}

/// CLI handler for `rewind unleash`.
pub fn handle_unleash(args: &UnleashArgs) -> Result<i32> {
    let manifest = discover_project(&args.dir)?;

    let profiles: Vec<TestRiskProfile> = if let Some(ref profiles_path) = args.profiles {
        let raw = fs::read_to_string(profiles_path).with_context(|| {
            format!("failed to read profiles JSON '{}'", profiles_path.display())
        })?;
        serde_json::from_str(&raw).with_context(|| {
            format!("failed to parse profiles JSON '{}'", profiles_path.display())
        })?
    } else {
        manifest
            .suites
            .iter()
            .map(|suite| TestRiskProfile {
                test_id: suite.id.clone(),
                risk: RiskVector {
                    threads: 1,
                    ..RiskVector::default()
                },
                avg_cost_ms: 100.0,
                ..TestRiskProfile::default()
            })
            .collect()
    };
    let prune_report = prune_pure_tests(&profiles);

    let mut bandit = ThompsonBanditAllocator::new(args.seed);
    let probe_plan = bandit.allocate_budget(args.budget, &ProbeArm::ALL);

    let candidates: Vec<FlakeCandidate> = if let Some(ref candidates_path) = args.candidates {
        let raw = fs::read_to_string(candidates_path).with_context(|| {
            format!(
                "failed to read candidates JSON '{}'",
                candidates_path.display()
            )
        })?;
        serde_json::from_str(&raw).with_context(|| {
            format!(
                "failed to parse candidates JSON '{}'",
                candidates_path.display()
            )
        })?
    } else {
        Vec::new()
    };
    let proof_report = build_ranked_proof_report(candidates, prune_report);

    if let Some(ref out_path) = args.out {
        ensure_parent_dir(out_path)?;
        let serialized = format!("{}\n", serde_json::to_string_pretty(&proof_report)?);
        fs::write(out_path, serialized).with_context(|| {
            format!(
                "failed to write rewind-proof/v1 report to '{}'",
                out_path.display()
            )
        })?;
    }

    let next = build_unleash_next(&args.dir, &manifest, &proof_report);
    let exit_code = if proof_report.admitted_flakes.is_empty() {
        0
    } else {
        1
    };

    if args.json {
        let value = json!({
            "schemaVersion": proof_report.schema_version,
            "discovery": manifest,
            "probePlan": probe_plan,
            "proofReport": proof_report,
        });
        emit_json_with_next(value, next)?;
    } else {
        let lines = render_unleash_lines(
            &manifest,
            &probe_plan,
            &proof_report,
            args.out.as_deref(),
        );
        emit_text_with_next(&lines, &next)?;
    }

    Ok(exit_code)
}

// ---------------------------------------------------------------------------
// 2. bazel-wrap
// ---------------------------------------------------------------------------

/// Runtime override for `rewind bazel-wrap`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum)]
pub enum CliBazelRuntime {
    #[default]
    Auto,
    Jvm,
    Python,
}

/// CLI arguments for `rewind bazel-wrap`.
#[derive(Clone, Debug, Args)]
pub struct BazelWrapArgs {
    /// Deterministic scheduler seed injected into the wrapped Bazel test.
    #[arg(long, default_value_t = 0, value_name = "U64")]
    pub seed: u64,

    /// Scheduling strategy injected into the wrapped Bazel test.
    #[arg(long, default_value = "pct", value_name = "STRATEGY")]
    pub strategy: String,

    /// Explicit path to `rewind-agent-all.jar` for JVM Bazel targets.
    #[arg(long, value_name = "PATH")]
    pub agent_jar: Option<PathBuf>,

    /// Explicit path to `rewindpy` package root for Python Bazel targets.
    #[arg(long, value_name = "PATH")]
    pub rewindpy_path: Option<PathBuf>,

    /// Override Bazel target runtime detection (`auto`, `jvm`, `python`).
    #[arg(long, value_enum, default_value_t = CliBazelRuntime::Auto, value_name = "RUNTIME")]
    pub runtime: CliBazelRuntime,

    /// Extra JVM option forwarded to wrapped JVM targets (repeatable).
    #[arg(long = "jvm-arg", value_name = "ARG")]
    pub extra_jvm_args: Vec<String>,

    /// Extra environment variable `KEY=VALUE` forwarded to the wrapped test (repeatable).
    #[arg(long = "env", value_name = "KEY=VALUE")]
    pub extra_env: Vec<String>,

    /// Emit `rewind-bazel-capsule.json` even when the wrapped test passes.
    #[arg(long)]
    pub always_emit_report: bool,

    /// Emit machine-readable JSON including `"next"` pointers.
    #[arg(long)]
    pub json: bool,

    /// Wrapped Bazel test binary and arguments (passed after `--`).
    #[arg(trailing_var_arg = true, allow_hyphen_values = true, value_name = "COMMAND")]
    pub command: Vec<String>,
}

fn parse_env_pairs(raw_pairs: &[String]) -> Result<BTreeMap<String, String>> {
    let mut map = BTreeMap::new();
    for entry in raw_pairs {
        let Some((key, val)) = entry.split_once('=') else {
            bail!("invalid --env entry '{entry}': expected KEY=VALUE");
        };
        if key.trim().is_empty() {
            bail!("invalid --env entry '{entry}': empty variable name");
        }
        map.insert(key.to_string(), val.to_string());
    }
    Ok(map)
}

fn build_bazel_wrap_next(report: &BazelWrapReport) -> Vec<String> {
    let mut next = Vec::new();
    if !report.reproduce_command.trim().is_empty() {
        push_unique_next(&mut next, report.reproduce_command.clone());
    }
    if let Some(ref durable_cap) = report.testlogs_capsule_path {
        push_unique_next(
            &mut next,
            format!(
                "rewind repro {}",
                shell_quote_arg(&durable_cap.to_string_lossy())
            ),
        );
    } else if let Some(ref cap) = report.capsule_path {
        push_unique_next(
            &mut next,
            format!("rewind repro {}", shell_quote_arg(&cap.to_string_lossy())),
        );
    }
    next
}

/// CLI handler for `rewind bazel-wrap`.
pub fn handle_bazel_wrap(args: &BazelWrapArgs) -> Result<i32> {
    let extra_env = parse_env_pairs(&args.extra_env)?;
    let runtime_override = match args.runtime {
        CliBazelRuntime::Auto => None,
        CliBazelRuntime::Jvm => Some(BazelTargetKind::Jvm),
        CliBazelRuntime::Python => Some(BazelTargetKind::Python),
    };

    let cfg = BazelWrapConfig {
        seed: args.seed,
        strategy: args.strategy.clone(),
        agent_jar: args.agent_jar.clone(),
        rewindpy_path: args.rewindpy_path.clone(),
        runtime_override,
        extra_jvm_args: args.extra_jvm_args.clone(),
        extra_env,
        always_emit_report: args.always_emit_report,
        test_command: args.command.clone(),
    };

    let report = run_bazel_wrap(&cfg)?;
    let next = build_bazel_wrap_next(&report);

    if args.json {
        emit_json_with_next(serde_json::to_value(&report)?, next)?;
    } else {
        let mut lines = vec![format!(
            "bazel-wrap: runtime={:?} exit_code={} passed={} program={}",
            report.target_kind, report.exit_code, report.passed, report.invocation.program
        )];
        if let Some(ref cap) = report.capsule_path {
            lines.push(format!("capsule: {}", cap.display()));
        }
        if let Some(ref durable_cap) = report.testlogs_capsule_path {
            lines.push(format!("testlogs_capsule: {}", durable_cap.display()));
        }
        emit_text_with_next(&lines, &next)?;
    }

    Ok(report.exit_code)
}

// ---------------------------------------------------------------------------
// 3. install-maven
// ---------------------------------------------------------------------------

/// CLI arguments for `rewind install-maven`.
#[derive(Clone, Debug, Args)]
pub struct InstallMavenArgs {
    /// Maven project root directory containing `pom.xml`.
    #[arg(long, default_value = ".", value_name = "PATH")]
    pub dir: PathBuf,

    /// Install idempotent always-on failure-only profiling into `.mvn/extensions.xml` and `.mvn/jvm.config`.
    #[arg(long)]
    pub always_on: bool,

    /// Remove Rewind's managed entries from `.mvn/extensions.xml` and `.mvn/jvm.config`.
    #[arg(long)]
    pub uninstall: bool,

    /// Inspect whether always-on Maven profiling is installed without modifying files.
    #[arg(long)]
    pub status: bool,

    /// Profiling tier (`tier0`, `tier1`, `tier2`).
    #[arg(long, default_value = "tier0", value_name = "TIER")]
    pub profile_tier: String,

    /// Explicit path to `rewind-agent-all.jar`.
    #[arg(long, value_name = "PATH")]
    pub agent_jar: Option<PathBuf>,

    /// Version of `dev.rewind:rewind-maven-extension` to configure.
    #[arg(long, default_value = DEFAULT_MAVEN_EXTENSION_VERSION, value_name = "VER")]
    pub extension_version: String,

    /// Emit machine-readable JSON including `"next"` pointers.
    #[arg(long)]
    pub json: bool,
}

fn format_maven_status_lines(status: &MavenInstallStatus) -> Vec<String> {
    vec![
        format!(
            "install-maven: installed={} extensions_xml={} jvm_config={} tier={} version={}",
            status.installed,
            status.extensions_xml_configured,
            status.jvm_config_configured,
            status.profile_tier.as_deref().unwrap_or("none"),
            status.extension_version.as_deref().unwrap_or("none")
        ),
        format!("  extensions.xml: {}", status.extensions_xml_path.display()),
        format!("  jvm.config: {}", status.jvm_config_path.display()),
    ]
}

fn format_maven_result_lines(res: &MavenInstallResult) -> Vec<String> {
    let mut lines = vec![format!(
        "install-maven: action={} installed={} modified_files={}",
        res.action,
        res.status.installed,
        res.modified_files.len()
    )];
    lines.extend(format_maven_status_lines(&res.status));
    for path in &res.modified_files {
        lines.push(format!("  modified: {}", path.display()));
    }
    lines
}

/// CLI handler for `rewind install-maven`.
pub fn handle_install_maven(args: &InstallMavenArgs) -> Result<i32> {
    if args.uninstall && (args.always_on || args.status) {
        bail!("--uninstall cannot be combined with --always-on or --status");
    }

    let dir_arg = shell_quote_arg(&args.dir.to_string_lossy());
    let next = vec![
        format!("rewind install-maven --dir {dir_arg} --status"),
        format!("rewind repro --last --dir {dir_arg}"),
    ];

    if args.status {
        let status = maven_install_status(&args.dir)?;
        let status_next = if status.installed {
            vec![
                format!("rewind repro --last --dir {dir_arg}"),
                format!("rewind install-maven --dir {dir_arg} --uninstall"),
            ]
        } else {
            vec![format!("rewind install-maven --dir {dir_arg} --always-on")]
        };
        if args.json {
            emit_json_with_next(serde_json::to_value(&status)?, status_next)?;
        } else {
            emit_text_with_next(&format_maven_status_lines(&status), &status_next)?;
        }
        return Ok(0);
    }

    let result = if args.uninstall {
        uninstall_maven_always_on(&args.dir)?
    } else {
        let cfg = MavenInstallConfig {
            project_dir: args.dir.clone(),
            agent_jar: args.agent_jar.clone(),
            profile_tier: args.profile_tier.clone(),
            extension_version: args.extension_version.clone(),
            always_on: true,
            ..MavenInstallConfig::default()
        };
        install_maven_always_on(&cfg)?
    };

    if args.json {
        emit_json_with_next(serde_json::to_value(&result)?, next)?;
    } else {
        emit_text_with_next(&format_maven_result_lines(&result), &next)?;
    }

    Ok(0)
}

// ---------------------------------------------------------------------------
// 4. install-pytest
// ---------------------------------------------------------------------------

/// CLI arguments for `rewind install-pytest`.
#[derive(Clone, Debug, Args)]
pub struct InstallPytestArgs {
    /// Python project root directory.
    #[arg(long, default_value = ".", value_name = "PATH")]
    pub dir: PathBuf,

    /// Install idempotent always-on failure-only pytest hook in `conftest.py` and `.rewind/pytest_always_on.json`.
    #[arg(long)]
    pub always_on: bool,

    /// Remove Rewind's managed always-on block from `conftest.py` and delete `.rewind/pytest_always_on.json`.
    #[arg(long)]
    pub uninstall: bool,

    /// Report current always-on pytest installation status without modifying files.
    #[arg(long)]
    pub status: bool,

    /// Profiling tier (`tier0`, `tier1`, `tier2`).
    #[arg(long, default_value = "tier0", value_name = "TIER")]
    pub profile_tier: String,

    /// Emit machine-readable JSON including `"next"` pointers.
    #[arg(long)]
    pub json: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PytestInstallStatus {
    pub installed: bool,
    pub conftest_configured: bool,
    pub metadata_configured: bool,
    pub profile_tier: Option<String>,
    pub conftest_path: PathBuf,
    pub metadata_path: PathBuf,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PytestInstallResult {
    pub action: String,
    pub status: PytestInstallStatus,
    pub modified_files: Vec<PathBuf>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PytestAlwaysOnMetadata {
    profile_tier: String,
    always_on: bool,
}

fn find_pytest_marker_bounds(content: &str) -> Option<(usize, usize)> {
    let begin = content.find(PYTEST_BEGIN_MARKER)?;
    let end_marker_start = content[begin..].find(PYTEST_END_MARKER)? + begin;
    let after_end = end_marker_start + PYTEST_END_MARKER.len();
    let end = if content[after_end..].starts_with("\r\n") {
        after_end + 2
    } else if content[after_end..].starts_with('\n') {
        after_end + 1
    } else {
        after_end
    };
    Some((begin, end))
}

fn render_pytest_always_on_block(profile_tier: &str) -> String {
    let safe_tier = profile_tier.replace('\\', "\\\\").replace('"', "\\\"");
    format!(
        r#"{PYTEST_BEGIN_MARKER}
def _rewind_install_always_on():
    import json
    import os
    import pathlib

    if os.environ.get("REWIND_PROFILE") == "off":
        return None

    tier = "{safe_tier}"

    def _record_failure(item, call, rep):
        if not getattr(rep, "failed", False):
            return
        root = pathlib.Path(str(getattr(item.config, "rootpath", ".")))
        out_dir = root / ".rewind"
        out_dir.mkdir(parents=True, exist_ok=True)
        payload = {{
            "nodeid": item.nodeid,
            "when": rep.when,
            "profileTier": tier,
            "longrepr": str(rep.longrepr) if rep.longrepr is not None else None,
        }}
        (out_dir / "pytest-last-failure.json").write_text(
            json.dumps(payload, indent=2) + "\n",
            encoding="utf-8",
        )

    return _record_failure


_rewind_record_failure = _rewind_install_always_on()

try:
    import pytest as _rewind_pytest

    @_rewind_pytest.hookimpl(hookwrapper=True)
    def pytest_runtest_makereport(item, call):
        outcome = yield
        rep = outcome.get_result()
        if _rewind_record_failure is not None and rep.failed:
            _rewind_record_failure(item, call, rep)
except Exception:
    pass
{PYTEST_END_MARKER}
"#
    )
}

fn upsert_pytest_conftest(existing: Option<&str>, profile_tier: &str) -> String {
    let block = render_pytest_always_on_block(profile_tier);
    match existing {
        None => block,
        Some(raw) if raw.trim().is_empty() => block,
        Some(raw) => {
            if let Some((begin, end)) = find_pytest_marker_bounds(raw) {
                let mut out = String::with_capacity(raw.len() + block.len());
                out.push_str(&raw[..begin]);
                out.push_str(&block);
                out.push_str(&raw[end..]);
                out
            } else {
                let trimmed_end = raw.trim_end_matches(['\r', '\n']);
                format!("{trimmed_end}\n\n{block}")
            }
        }
    }
}

fn strip_pytest_conftest_block(raw: &str) -> String {
    let Some((begin, end)) = find_pytest_marker_bounds(raw) else {
        return raw.to_string();
    };
    let before = raw[..begin].trim_end_matches(['\r', '\n']);
    let after = raw[end..].trim_start_matches(['\r', '\n']);
    match (before.is_empty(), after.is_empty()) {
        (true, true) => String::new(),
        (false, true) => format!("{before}\n"),
        (true, false) => format!("{}\n", after.trim_end_matches(['\r', '\n'])),
        (false, false) => format!("{before}\n\n{}\n", after.trim_end_matches(['\r', '\n'])),
    }
}

pub fn pytest_install_status(project_dir: &Path) -> Result<PytestInstallStatus> {
    let conftest_path = project_dir.join("conftest.py");
    let metadata_path = project_dir.join(".rewind").join("pytest_always_on.json");

    let conftest_configured = if conftest_path.is_file() {
        let raw = fs::read_to_string(&conftest_path)
            .with_context(|| format!("failed to read {}", conftest_path.display()))?;
        find_pytest_marker_bounds(&raw).is_some()
    } else {
        false
    };

    let mut metadata_configured = false;
    let mut profile_tier = None;
    if metadata_path.is_file() {
        metadata_configured = true;
        if let Ok(raw) = fs::read_to_string(&metadata_path) {
            if let Ok(meta) = serde_json::from_str::<PytestAlwaysOnMetadata>(&raw) {
                if !meta.profile_tier.trim().is_empty() {
                    profile_tier = Some(meta.profile_tier);
                }
            }
        }
    }

    Ok(PytestInstallStatus {
        installed: conftest_configured && metadata_configured,
        conftest_configured,
        metadata_configured,
        profile_tier,
        conftest_path,
        metadata_path,
    })
}

pub fn install_pytest_always_on(
    project_dir: &Path,
    profile_tier: &str,
) -> Result<PytestInstallResult> {
    let previous = pytest_install_status(project_dir)?;
    let conftest_path = project_dir.join("conftest.py");
    let metadata_path = project_dir.join(".rewind").join("pytest_always_on.json");
    let mut modified_files = Vec::new();

    let existing_conftest = if conftest_path.is_file() {
        Some(
            fs::read_to_string(&conftest_path)
                .with_context(|| format!("failed to read {}", conftest_path.display()))?,
        )
    } else {
        None
    };
    let next_conftest = upsert_pytest_conftest(existing_conftest.as_deref(), profile_tier);
    if existing_conftest.as_deref() != Some(next_conftest.as_str()) {
        ensure_parent_dir(&conftest_path)?;
        fs::write(&conftest_path, &next_conftest)
            .with_context(|| format!("failed to write {}", conftest_path.display()))?;
        modified_files.push(conftest_path);
    }

    let meta = PytestAlwaysOnMetadata {
        profile_tier: profile_tier.to_string(),
        always_on: true,
    };
    let next_meta = format!("{}\n", serde_json::to_string_pretty(&meta)?);
    let existing_meta = if metadata_path.is_file() {
        Some(
            fs::read_to_string(&metadata_path)
                .with_context(|| format!("failed to read {}", metadata_path.display()))?,
        )
    } else {
        None
    };
    if existing_meta.as_deref() != Some(next_meta.as_str()) {
        ensure_parent_dir(&metadata_path)?;
        fs::write(&metadata_path, &next_meta)
            .with_context(|| format!("failed to write {}", metadata_path.display()))?;
        modified_files.push(metadata_path);
    }

    let action = if modified_files.is_empty() {
        "noop"
    } else if previous.conftest_configured || previous.metadata_configured {
        "updated"
    } else {
        "installed"
    };

    let status = pytest_install_status(project_dir)?;
    Ok(PytestInstallResult {
        action: action.to_string(),
        status,
        modified_files,
    })
}

pub fn uninstall_pytest_always_on(project_dir: &Path) -> Result<PytestInstallResult> {
    let conftest_path = project_dir.join("conftest.py");
    let metadata_path = project_dir.join(".rewind").join("pytest_always_on.json");
    let mut modified_files = Vec::new();

    if conftest_path.is_file() {
        let existing = fs::read_to_string(&conftest_path)
            .with_context(|| format!("failed to read {}", conftest_path.display()))?;
        let stripped = strip_pytest_conftest_block(&existing);
        if stripped != existing {
            if stripped.trim().is_empty() {
                fs::remove_file(&conftest_path)
                    .with_context(|| format!("failed to remove {}", conftest_path.display()))?;
            } else {
                fs::write(&conftest_path, &stripped)
                    .with_context(|| format!("failed to write {}", conftest_path.display()))?;
            }
            modified_files.push(conftest_path);
        }
    }

    if metadata_path.is_file() {
        fs::remove_file(&metadata_path)
            .with_context(|| format!("failed to remove {}", metadata_path.display()))?;
        modified_files.push(metadata_path);
    }

    let action = if modified_files.is_empty() {
        "noop"
    } else {
        "uninstalled"
    };
    let status = pytest_install_status(project_dir)?;
    Ok(PytestInstallResult {
        action: action.to_string(),
        status,
        modified_files,
    })
}

fn format_pytest_status_lines(status: &PytestInstallStatus) -> Vec<String> {
    vec![
        format!(
            "install-pytest: installed={} conftest={} metadata={} tier={}",
            status.installed,
            status.conftest_configured,
            status.metadata_configured,
            status.profile_tier.as_deref().unwrap_or("none")
        ),
        format!("  conftest.py: {}", status.conftest_path.display()),
        format!("  metadata: {}", status.metadata_path.display()),
    ]
}

fn format_pytest_result_lines(res: &PytestInstallResult) -> Vec<String> {
    let mut lines = vec![format!(
        "install-pytest: action={} installed={} modified_files={}",
        res.action,
        res.status.installed,
        res.modified_files.len()
    )];
    lines.extend(format_pytest_status_lines(&res.status));
    for path in &res.modified_files {
        lines.push(format!("  modified: {}", path.display()));
    }
    lines
}

/// CLI handler for `rewind install-pytest`.
pub fn handle_install_pytest(args: &InstallPytestArgs) -> Result<i32> {
    if args.uninstall && (args.always_on || args.status) {
        bail!("--uninstall cannot be combined with --always-on or --status");
    }

    let dir_arg = shell_quote_arg(&args.dir.to_string_lossy());
    let next = vec![
        format!("rewind install-pytest --dir {dir_arg} --status"),
        "rewind check --runtime python -- <TEST_TARGET>".to_string(),
    ];

    if args.status {
        let status = pytest_install_status(&args.dir)?;
        if args.json {
            emit_json_with_next(serde_json::to_value(&status)?, next)?;
        } else {
            emit_text_with_next(&format_pytest_status_lines(&status), &next)?;
        }
        return Ok(0);
    }

    let result = if args.uninstall {
        uninstall_pytest_always_on(&args.dir)?
    } else {
        install_pytest_always_on(&args.dir, &args.profile_tier)?
    };

    if args.json {
        emit_json_with_next(serde_json::to_value(&result)?, next)?;
    } else {
        emit_text_with_next(&format_pytest_result_lines(&result), &next)?;
    }

    Ok(0)
}

// ---------------------------------------------------------------------------
// 5. verify-config-cache
// ---------------------------------------------------------------------------

/// Configuration-cache problems mode for `rewind verify-config-cache`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum)]
pub enum CliConfigCacheProblems {
    #[default]
    Fail,
    Warn,
}

/// CLI arguments for `rewind verify-config-cache`.
#[derive(Clone, Debug, Args)]
pub struct VerifyConfigCacheArgs {
    /// Gradle project root directory.
    #[arg(long, default_value = ".", value_name = "PATH")]
    pub dir: PathBuf,

    /// Configuration-cache problems mode (`fail` or `warn`).
    #[arg(long, value_enum, default_value_t = CliConfigCacheProblems::Fail, value_name = "MODE")]
    pub problems: CliConfigCacheProblems,

    /// Extra argument forwarded to `./gradlew` (repeatable).
    #[arg(long = "gradle-arg", value_name = "ARG")]
    pub gradle_args: Vec<String>,

    /// Skip clearing `.gradle/configuration-cache` before the cold run.
    #[arg(long)]
    pub no_clear_cache: bool,

    /// Emit machine-readable JSON including `"next"` pointers.
    #[arg(long)]
    pub json: bool,

    /// Gradle tasks to verify (defaults to `build`).
    #[arg(trailing_var_arg = true, value_name = "TASK")]
    pub tasks: Vec<String>,
}

fn render_verify_config_cache_lines(report: &VerifyConfigCacheReport) -> Vec<String> {
    let mut lines = vec![
        format!("verify-config-cache: passed={} ({})", report.passed, report.summary),
        format!(
            "  cold_run: exit={} stored={} reused={} problems={}",
            report.cold_run.exit_code,
            report.cold_run.cache_stored,
            report.cold_run.cache_reused,
            report.cold_run.reported_problem_count
        ),
        format!(
            "  warm_run: exit={} stored={} reused={} discarded={} miss_reason={}",
            report.warm_run.exit_code,
            report.warm_run.cache_stored,
            report.warm_run.cache_reused,
            report.warm_run.cache_discarded,
            report
                .warm_run
                .cache_miss_reason
                .as_deref()
                .unwrap_or("none")
        ),
        format!("  findings: {}", report.findings.len()),
    ];
    for f in report.findings.iter().take(10) {
        lines.push(format!(
            "  - [{:?}] {}: {}",
            f.kind,
            f.location.as_deref().unwrap_or("global"),
            f.message
        ));
    }
    for rem in report.remediations.iter().take(5) {
        lines.push(format!("  remediation: {rem}"));
    }
    lines
}

/// CLI handler for `rewind verify-config-cache`.
pub fn handle_verify_config_cache(args: &VerifyConfigCacheArgs) -> Result<i32> {
    let tasks = if args.tasks.is_empty() {
        vec!["build".to_string()]
    } else {
        args.tasks.clone()
    };
    let problems_mode = match args.problems {
        CliConfigCacheProblems::Fail => ConfigCacheProblemsMode::Fail,
        CliConfigCacheProblems::Warn => ConfigCacheProblemsMode::Warn,
    };

    let cfg = VerifyConfigCacheConfig {
        project_dir: args.dir.clone(),
        tasks,
        gradle_args: args.gradle_args.clone(),
        problems_mode,
        clear_cache_before_cold_run: !args.no_clear_cache,
    };
    let report = verify_config_cache(&cfg)?;

    let dir_arg = shell_quote_arg(&args.dir.to_string_lossy());
    let next = vec![
        format!("rewind audit-bytecode --project-dir {dir_arg} --gradle"),
        format!("rewind suggest-task-annotations --dir {dir_arg}"),
    ];

    if args.json {
        emit_json_with_next(serde_json::to_value(&report)?, next)?;
    } else {
        emit_text_with_next(&render_verify_config_cache_lines(&report), &next)?;
    }

    Ok(if report.passed { 0 } else { 1 })
}

// ---------------------------------------------------------------------------
// 6. verify-ic
// ---------------------------------------------------------------------------

/// CLI arguments for `rewind verify-ic`.
#[derive(Clone, Debug, Args)]
pub struct VerifyIcArgs {
    /// Gradle project root directory.
    #[arg(long, default_value = ".", value_name = "PATH")]
    pub dir: PathBuf,

    /// Explicit compiled class output directories to compare (auto-discovered if omitted).
    #[arg(long = "class-dir", value_name = "PATH")]
    pub class_dirs: Vec<PathBuf>,

    /// Extra argument forwarded to `./gradlew` (repeatable).
    #[arg(long = "gradle-arg", value_name = "ARG")]
    pub gradle_args: Vec<String>,

    /// Maximum class discrepancies to report.
    #[arg(long, default_value_t = 128, value_name = "N")]
    pub max_findings: usize,

    /// Emit machine-readable JSON including `"next"` pointers.
    #[arg(long)]
    pub json: bool,

    /// Gradle compile tasks to verify (defaults to `classes testClasses`).
    #[arg(trailing_var_arg = true, value_name = "TASK")]
    pub tasks: Vec<String>,
}

fn render_verify_ic_lines(report: &VerifyIcReport) -> Vec<String> {
    let mut lines = vec![
        format!(
            "verify-ic: clean_matches_incremental={} ({})",
            report.clean_matches_incremental, report.summary
        ),
        format!(
            "  incremental_exit={} clean_exit={} classes_compared={} exact_raw_matches={} cp_reordered_identical={}",
            report.incremental_exit_code,
            report.clean_exit_code,
            report.classes_compared,
            report.exact_raw_matches,
            report.cp_reordered_identical_count
        ),
        format!(
            "  class_dirs_inspected={} findings={} truncated={}",
            report.class_dirs_inspected.len(),
            report.findings.len(),
            report.truncated
        ),
    ];
    for f in report.findings.iter().take(10) {
        lines.push(format!(
            "  - [{:?}] {} ({})",
            f.kind,
            f.class_name,
            f.details.join("; ")
        ));
    }
    for rem in report.remediations.iter().take(5) {
        lines.push(format!("  remediation: {rem}"));
    }
    lines
}

/// CLI handler for `rewind verify-ic`.
pub fn handle_verify_ic(args: &VerifyIcArgs) -> Result<i32> {
    let tasks = if args.tasks.is_empty() {
        vec!["classes".to_string(), "testClasses".to_string()]
    } else {
        args.tasks.clone()
    };

    let cfg = VerifyIcConfig {
        project_dir: args.dir.clone(),
        tasks,
        gradle_args: args.gradle_args.clone(),
        class_dirs: args.class_dirs.clone(),
        max_findings: args.max_findings,
    };
    let report = verify_incremental_compilation(&cfg)?;

    let dir_arg = shell_quote_arg(&args.dir.to_string_lossy());
    let next = vec![
        format!("rewind verify-cache --dir {dir_arg}"),
        format!("rewind audit-bytecode --project-dir {dir_arg} --gradle"),
    ];

    if args.json {
        emit_json_with_next(serde_json::to_value(&report)?, next)?;
    } else {
        emit_text_with_next(&render_verify_ic_lines(&report), &next)?;
    }

    Ok(if report.clean_matches_incremental {
        0
    } else {
        1
    })
}

// ---------------------------------------------------------------------------
// 7. import-failure
// ---------------------------------------------------------------------------

/// CLI arguments for `rewind import-failure`.
#[derive(Clone, Debug, Args)]
pub struct ImportFailureArgs {
    /// Path to CI console log or JUnit XML file to import.
    #[arg(long, value_name = "PATH")]
    pub input: Option<PathBuf>,

    /// Inline CI log, traceback, or JUnit XML text.
    #[arg(long, value_name = "TEXT")]
    pub log: Option<String>,

    /// Write synthesized binary `capsule-v2.bin` to this path.
    #[arg(long, value_name = "PATH")]
    pub out_capsule: Option<PathBuf>,

    /// Write synthesized `ExpectedSignature` JSON to this path.
    #[arg(long, value_name = "PATH")]
    pub out_signature: Option<PathBuf>,

    /// Write synthesized `FaultSpecV1` JSON (when inferred) to this path.
    #[arg(long, value_name = "PATH")]
    pub out_fault_spec: Option<PathBuf>,

    /// Emit machine-readable JSON including `"next"` pointers.
    #[arg(long)]
    pub json: bool,
}

fn build_import_failure_next(
    imported: &[ImportedFailure],
    capsule_path: Option<&Path>,
) -> Vec<String> {
    let mut next = Vec::new();
    if let Some(cap) = capsule_path {
        push_unique_next(
            &mut next,
            format!("rewind repro {}", shell_quote_arg(&cap.to_string_lossy())),
        );
    }
    if let Some(first) = imported.first() {
        let target_id = first.capsule.failure_anchor.target_id.trim();
        if !target_id.is_empty() {
            let flags = if first.recommended_flags.is_empty() {
                "--all-deterministic".to_string()
            } else {
                first.recommended_flags.join(" ")
            };
            push_unique_next(
                &mut next,
                format!("rewind check {flags} -- {}", shell_quote_arg(target_id)),
            );
        }
    }
    next
}

fn render_import_failure_lines(
    imported: &[ImportedFailure],
    capsule_path: Option<&Path>,
    signature_path: Option<&Path>,
    fault_spec_path: Option<&Path>,
) -> Vec<String> {
    let mut lines = vec![format!("import-failure: count={}", imported.len())];
    for (idx, item) in imported.iter().enumerate() {
        lines.push(format!(
            "  [{idx}] format={} target={} axis={:?} flags=[{}]",
            item.detected_format,
            if item.capsule.failure_anchor.target_id.is_empty() {
                "unknown"
            } else {
                item.capsule.failure_anchor.target_id.as_str()
            },
            item.inferred_axis,
            item.recommended_flags.join(" ")
        ));
        if !item.summary.is_empty() {
            lines.push(format!("      summary: {}", item.summary));
        }
    }
    if let Some(p) = capsule_path {
        lines.push(format!("wrote capsule-v2: {}", p.display()));
    }
    if let Some(p) = signature_path {
        lines.push(format!("wrote expected-signature: {}", p.display()));
    }
    if let Some(p) = fault_spec_path {
        lines.push(format!("wrote fault-spec: {}", p.display()));
    }
    lines
}

/// CLI handler for `rewind import-failure`.
pub fn handle_import_failure(args: &ImportFailureArgs) -> Result<i32> {
    let imported: Vec<ImportedFailure> = match (&args.input, &args.log) {
        (Some(path), _) => import_from_file(path)?,
        (None, Some(text)) => vec![import_from_log(text)?],
        (None, None) => bail!("import-failure requires either --input <PATH> or --log <TEXT>"),
    };

    let mut capsule_path: Option<PathBuf> = None;
    let mut signature_path: Option<PathBuf> = None;
    let mut fault_spec_path: Option<PathBuf> = None;

    if let Some(first) = imported.first() {
        if let Some(ref out_cap) = args.out_capsule {
            ensure_parent_dir(out_cap)?;
            fs::write(out_cap, first.capsule.encode_binary()).with_context(|| {
                format!("failed to write capsule-v2 binary to '{}'", out_cap.display())
            })?;
            capsule_path = Some(out_cap.clone());
        }

        if let Some(ref out_sig) = args.out_signature {
            ensure_parent_dir(out_sig)?;
            let sig_json = format!("{}\n", serde_json::to_string_pretty(&first.expected_signature)?);
            fs::write(out_sig, sig_json).with_context(|| {
                format!("failed to write signature JSON to '{}'", out_sig.display())
            })?;
            signature_path = Some(out_sig.clone());
        }

        if let Some(ref out_spec) = args.out_fault_spec {
            if let Some(ref spec) = first.fault_spec {
                ensure_parent_dir(out_spec)?;
                let spec_json = format!("{}\n", serde_json::to_string_pretty(spec)?);
                fs::write(out_spec, spec_json).with_context(|| {
                    format!("failed to write fault spec JSON to '{}'", out_spec.display())
                })?;
                fault_spec_path = Some(out_spec.clone());
            }
        }
    }

    let next = build_import_failure_next(&imported, capsule_path.as_deref());

    if args.json {
        let value = json!({
            "count": imported.len(),
            "imported": imported,
            "capsulePath": capsule_path,
            "signaturePath": signature_path,
            "faultSpecPath": fault_spec_path,
        });
        emit_json_with_next(value, next)?;
    } else {
        let lines = render_import_failure_lines(
            &imported,
            capsule_path.as_deref(),
            signature_path.as_deref(),
            fault_spec_path.as_deref(),
        );
        emit_text_with_next(&lines, &next)?;
    }

    Ok(0)
}

// ---------------------------------------------------------------------------
// 8. classify-diff
// ---------------------------------------------------------------------------

/// CLI arguments for `rewind classify-diff`.
#[derive(Clone, Debug, Args)]
pub struct ClassifyDiffArgs {
    /// Path to a unified diff file.
    #[arg(long, value_name = "PATH")]
    pub diff: Option<PathBuf>,

    /// Inline unified diff text.
    #[arg(long, value_name = "TEXT", allow_hyphen_values = true)]
    pub diff_text: Option<String>,

    /// Git commit range (e.g. `HEAD~1..HEAD`) to read via `git diff`.
    #[arg(long, value_name = "RANGE")]
    pub git_range: Option<String>,

    /// Path to JSON file containing a `TestCoverageProfile` or `Vec<TestCoverageProfile>`.
    #[arg(long, value_name = "PATH")]
    pub coverage: Option<PathBuf>,

    /// Failing test identifier when `--coverage` is not provided.
    #[arg(long, value_name = "ID")]
    pub test_id: Option<String>,

    /// Stack frame from the failure trace (repeatable).
    #[arg(long = "stack-frame", value_name = "FRAME")]
    pub stack_frames: Vec<String>,

    /// Optional observed `FlakeAxis` snake_case name (e.g. `thread_or_async_schedule_race`, `test_order_pollution`).
    #[arg(long, value_name = "AXIS")]
    pub flake_axis: Option<String>,

    /// Emit machine-readable JSON including `"next"` pointers.
    #[arg(long)]
    pub json: bool,
}

fn load_diff_text(args: &ClassifyDiffArgs) -> Result<String> {
    if let Some(ref diff_path) = args.diff {
        return fs::read_to_string(diff_path)
            .with_context(|| format!("failed to read diff file '{}'", diff_path.display()));
    }
    if let Some(ref text) = args.diff_text {
        return Ok(text.clone());
    }
    if let Some(ref range) = args.git_range {
        let output = Command::new("git")
            .args(["diff", range])
            .output()
            .with_context(|| format!("failed to run `git diff {range}`"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!("`git diff {range}` failed: {}", stderr.trim());
        }
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    bail!("classify-diff requires --diff <PATH>, --diff-text <TEXT>, or --git-range <RANGE>");
}

fn parse_flake_axis_arg(raw: Option<&str>) -> Result<Option<FlakeAxis>> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let axis: FlakeAxis = serde_json::from_str(&format!("\"{s}\""))
        .with_context(|| format!("invalid --flake-axis '{s}' (expected snake_case FlakeAxis)"))?;
    Ok(Some(axis))
}

fn load_coverage_profiles(args: &ClassifyDiffArgs) -> Result<Vec<TestCoverageProfile>> {
    if let Some(ref cov_path) = args.coverage {
        let raw = fs::read_to_string(cov_path)
            .with_context(|| format!("failed to read coverage JSON '{}'", cov_path.display()))?;
        if let Ok(many) = serde_json::from_str::<Vec<TestCoverageProfile>>(&raw) {
            return Ok(many);
        }
        let single: TestCoverageProfile = serde_json::from_str(&raw).with_context(|| {
            format!(
                "failed to parse coverage JSON '{}' as TestCoverageProfile or Vec<TestCoverageProfile>",
                cov_path.display()
            )
        })?;
        return Ok(vec![single]);
    }

    Ok(vec![TestCoverageProfile {
        test_id: args
            .test_id
            .clone()
            .unwrap_or_else(|| "unknown".to_string()),
        ..TestCoverageProfile::default()
    }])
}

fn build_classify_diff_next(verdicts: &[DiffImpactVerdict]) -> Vec<String> {
    let mut next = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();

    for v in verdicts {
        let target = shell_quote_arg(&v.test_id);
        let cmd = match v.classification {
            DiffClassification::LikelyRegression => {
                if let Some(file) = v.overlapping_files.first() {
                    format!(
                        "rewind check --seeds 5 -- {target} # inspect overlapping change in {}",
                        shell_quote_arg(file)
                    )
                } else {
                    format!("rewind check --seeds 5 -- {target}")
                }
            }
            DiffClassification::PreExistingFlake => {
                format!("rewind check --all-deterministic -- {target}")
            }
            DiffClassification::NeedsVerification => format!("rewind triage -- {target}"),
        };
        if seen.insert(cmd.clone()) {
            next.push(cmd);
        }
    }

    next
}

fn render_classify_diff_lines(
    diff_summary: &DiffSummary,
    verdicts: &[DiffImpactVerdict],
) -> Vec<String> {
    let mut lines = vec![format!(
        "classify-diff: changed_files={} verdicts={}",
        diff_summary.files.len(),
        verdicts.len()
    )];
    for v in verdicts {
        lines.push(format!(
            "  - {} => {:?} (confidence={:.2}, files={}, lines={}, symbols={}, axis={:?})",
            v.test_id,
            v.classification,
            v.confidence,
            v.overlapping_files.len(),
            v.overlapping_lines.len(),
            v.overlapping_symbols.len(),
            v.matched_flake_axis
        ));
        lines.push(format!("    rationale: {}", v.rationale));
    }
    lines
}

/// CLI handler for `rewind classify-diff`.
pub fn handle_classify_diff(args: &ClassifyDiffArgs) -> Result<i32> {
    let raw_diff = load_diff_text(args)?;
    let diff_summary = parse_unified_diff(&raw_diff);
    let flake_axis = parse_flake_axis_arg(args.flake_axis.as_deref())?;
    let profiles = load_coverage_profiles(args)?;

    let batch: Vec<(TestCoverageProfile, Vec<String>, Option<FlakeAxis>)> = profiles
        .into_iter()
        .map(|p| (p, args.stack_frames.clone(), flake_axis))
        .collect();
    let verdicts = classify_failures_batch(&diff_summary, &batch);
    let next = build_classify_diff_next(&verdicts);

    if args.json {
        let value = json!({
            "diffSummary": diff_summary,
            "verdicts": verdicts,
        });
        emit_json_with_next(value, next)?;
    } else {
        let lines = render_classify_diff_lines(&diff_summary, &verdicts);
        emit_text_with_next(&lines, &next)?;
    }

    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rewind_core::capsule_v2::CapsuleV2;
    use tempfile::tempdir;

    #[test]
    fn install_pytest_install_status_reinstall_and_uninstall_preserve_user_conftest() {
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path();
        let conftest = root.join("conftest.py");
        let user_content = "import pytest\n\n@pytest.fixture\ndef user_fixture():\n    return 42\n";
        fs::write(&conftest, user_content).expect("write user conftest");

        // Initial status: not installed.
        let s0 = pytest_install_status(root).expect("initial status");
        assert!(!s0.installed);
        assert!(!s0.conftest_configured);
        assert!(!s0.metadata_configured);

        // Install via CLI handler.
        let install_args = InstallPytestArgs {
            dir: root.to_path_buf(),
            always_on: true,
            uninstall: false,
            status: false,
            profile_tier: "tier1".to_string(),
            json: true,
        };
        assert_eq!(handle_install_pytest(&install_args).expect("install"), 0);

        let s1 = pytest_install_status(root).expect("status after install");
        assert!(s1.installed);
        assert!(s1.conftest_configured);
        assert!(s1.metadata_configured);
        assert_eq!(s1.profile_tier.as_deref(), Some("tier1"));

        let after_install = fs::read_to_string(&conftest).expect("read conftest");
        assert!(after_install.contains("def user_fixture():"));
        assert!(after_install.contains(PYTEST_BEGIN_MARKER));
        assert!(after_install.contains(PYTEST_END_MARKER));

        // Status flag invocation succeeds without modifying files.
        let status_args = InstallPytestArgs {
            dir: root.to_path_buf(),
            always_on: false,
            uninstall: false,
            status: true,
            profile_tier: "tier0".to_string(),
            json: true,
        };
        assert_eq!(handle_install_pytest(&status_args).expect("status cmd"), 0);

        // Idempotent reinstall produces action="noop" and no duplicate markers.
        let reinstall_res = install_pytest_always_on(root, "tier1").expect("reinstall");
        assert_eq!(reinstall_res.action, "noop");
        assert!(reinstall_res.modified_files.is_empty());
        let after_reinstall = fs::read_to_string(&conftest).expect("read conftest");
        assert_eq!(
            after_reinstall.matches(PYTEST_BEGIN_MARKER).count(),
            1,
            "duplicate begin markers"
        );

        // Uninstall removes Rewind block and metadata while preserving user lines.
        let uninstall_args = InstallPytestArgs {
            dir: root.to_path_buf(),
            always_on: false,
            uninstall: true,
            status: false,
            profile_tier: "tier0".to_string(),
            json: false,
        };
        assert_eq!(handle_install_pytest(&uninstall_args).expect("uninstall"), 0);

        let s2 = pytest_install_status(root).expect("status after uninstall");
        assert!(!s2.installed);
        assert!(!s2.conftest_configured);
        assert!(!s2.metadata_configured);

        let after_uninstall = fs::read_to_string(&conftest).expect("user conftest preserved");
        assert!(after_uninstall.contains("def user_fixture():"));
        assert!(!after_uninstall.contains(PYTEST_BEGIN_MARKER));
        assert!(!after_uninstall.contains(PYTEST_END_MARKER));
    }

    #[test]
    fn install_maven_install_status_and_uninstall_on_minimal_pom() {
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path();
        fs::write(
            root.join("pom.xml"),
            "<project><modelVersion>4.0.0</modelVersion><groupId>com.acme</groupId><artifactId>demo</artifactId><version>1.0.0</version></project>\n",
        )
        .expect("write pom.xml");

        let install_args = InstallMavenArgs {
            dir: root.to_path_buf(),
            always_on: true,
            uninstall: false,
            status: false,
            profile_tier: "tier0".to_string(),
            agent_jar: None,
            extension_version: DEFAULT_MAVEN_EXTENSION_VERSION.to_string(),
            json: true,
        };
        assert_eq!(handle_install_maven(&install_args).expect("install maven"), 0);

        let st_installed = maven_install_status(root).expect("maven status");
        assert!(st_installed.installed);
        assert!(st_installed.extensions_xml_configured);
        assert!(st_installed.jvm_config_configured);

        let status_args = InstallMavenArgs {
            dir: root.to_path_buf(),
            always_on: false,
            uninstall: false,
            status: true,
            profile_tier: "tier0".to_string(),
            agent_jar: None,
            extension_version: DEFAULT_MAVEN_EXTENSION_VERSION.to_string(),
            json: false,
        };
        assert_eq!(handle_install_maven(&status_args).expect("status maven"), 0);

        let uninstall_args = InstallMavenArgs {
            dir: root.to_path_buf(),
            always_on: false,
            uninstall: true,
            status: false,
            profile_tier: "tier0".to_string(),
            agent_jar: None,
            extension_version: DEFAULT_MAVEN_EXTENSION_VERSION.to_string(),
            json: true,
        };
        assert_eq!(
            handle_install_maven(&uninstall_args).expect("uninstall maven"),
            0
        );

        let st_uninstalled = maven_install_status(root).expect("maven status after uninstall");
        assert!(!st_uninstalled.installed);
        assert!(!st_uninstalled.extensions_xml_configured);
        assert!(!st_uninstalled.jvm_config_configured);
    }

    #[test]
    fn import_failure_writes_roundtripping_capsule_signature_and_fault_spec() {
        let tmp = tempdir().expect("tempdir");
        let cap_path = tmp.path().join("out").join("capsule-v2.bin");
        let sig_path = tmp.path().join("out").join("expected-signature.json");
        let spec_path = tmp.path().join("out").join("fault-spec.json");

        let log = "\
> Task :payments:test FAILED
com.acme.PaymentGatewayTest > testChargeRetry() FAILED
    okhttp3.internal.http2.StreamResetException: stream was reset: RST_STREAM
        at okhttp3.internal.http2.Http2Stream.takeHeaders(Http2Stream.kt:148)
        at com.acme.PaymentGateway.charge(PaymentGateway.kt:63)
        at com.acme.PaymentGatewayTest.testChargeRetry(PaymentGatewayTest.kt:29)

Publishing build scan...
https://gradle.com/s/abcdef123456";

        let args = ImportFailureArgs {
            input: None,
            log: Some(log.to_string()),
            out_capsule: Some(cap_path.clone()),
            out_signature: Some(sig_path.clone()),
            out_fault_spec: Some(spec_path.clone()),
            json: true,
        };
        assert_eq!(handle_import_failure(&args).expect("import-failure"), 0);

        let bin = fs::read(&cap_path).expect("read capsule-v2.bin");
        let decoded = CapsuleV2::decode_binary(&bin).expect("CapsuleV2 binary round-trip");
        assert_eq!(
            decoded.failure_anchor.target_id,
            "com.acme.PaymentGatewayTest#testChargeRetry"
        );

        let sig_json = fs::read_to_string(&sig_path).expect("read signature JSON");
        let sig_val: Value = serde_json::from_str(&sig_json).expect("valid signature JSON");
        assert!(sig_val.is_object());

        let spec_json = fs::read_to_string(&spec_path).expect("read fault-spec JSON");
        let spec_val: Value = serde_json::from_str(&spec_json).expect("valid fault-spec JSON");
        assert_eq!(
            spec_val.get("schemaVersion").and_then(Value::as_str),
            Some("rewind-fault-spec/v1")
        );
    }

    #[test]
    fn classify_diff_identifies_regression_and_preexisting_flake() {
        let diff_text = "\
diff --git a/src/main/java/com/acme/OrderService.java b/src/main/java/com/acme/OrderService.java
index 1111111..2222222 100644
--- a/src/main/java/com/acme/OrderService.java
+++ b/src/main/java/com/acme/OrderService.java
@@ -40,2 +40,3 @@ public class OrderService {
     public void placeOrder() {
+        validateTotal();
     }
";
        let diff_summary = parse_unified_diff(diff_text);

        // 1. Direct stack-frame overlap -> LikelyRegression
        let regression_profile = TestCoverageProfile {
            test_id: "com.acme.OrderServiceTest#testPlaceOrder".to_string(),
            ..TestCoverageProfile::default()
        };
        let regression_frames =
            vec!["com.acme.OrderService.placeOrder(OrderService.java:41)".to_string()];

        // 2. Untouched test with observed flake axis -> PreExistingFlake
        let flake_profile = TestCoverageProfile {
            test_id: "com.acme.CacheTest#testConcurrentPut".to_string(),
            ..TestCoverageProfile::default()
        };
        let flake_frames = vec!["com.acme.Cache.put(Cache.java:18)".to_string()];

        let verdicts = classify_failures_batch(
            &diff_summary,
            &[
                (regression_profile, regression_frames, None),
                (
                    flake_profile,
                    flake_frames,
                    Some(FlakeAxis::ThreadOrAsyncScheduleRace),
                ),
            ],
        );
        assert_eq!(verdicts.len(), 2);
        assert_eq!(
            verdicts[0].classification,
            DiffClassification::LikelyRegression
        );
        assert_eq!(
            verdicts[1].classification,
            DiffClassification::PreExistingFlake
        );

        // Also exercise handle_classify_diff directly.
        let cli_args = ClassifyDiffArgs {
            diff: None,
            diff_text: Some(diff_text.to_string()),
            git_range: None,
            coverage: None,
            test_id: Some("com.acme.OrderServiceTest#testPlaceOrder".to_string()),
            stack_frames: vec!["com.acme.OrderService.placeOrder(OrderService.java:41)".to_string()],
            flake_axis: None,
            json: true,
        };
        assert_eq!(handle_classify_diff(&cli_args).expect("classify-diff"), 0);
    }

    #[test]
    fn unleash_writes_proof_v1_report_to_out() {
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path();
        fs::write(root.join("build.gradle.kts"), "plugins { java }\n").expect("write build.gradle");
        let out_path = root.join("artifacts").join("unleash-proof.json");

        let args = UnleashArgs {
            dir: root.to_path_buf(),
            budget: 8,
            seed: 42,
            profiles: None,
            candidates: None,
            out: Some(out_path.clone()),
            json: true,
        };
        assert_eq!(handle_unleash(&args).expect("unleash"), 0);

        let raw = fs::read_to_string(&out_path).expect("read unleash-proof.json");
        let parsed: UnleashProofReport =
            serde_json::from_str(&raw).expect("parse UnleashProofReport");
        assert_eq!(parsed.schema_version, "rewind-proof/v1");
        assert!(parsed.admitted_flakes.is_empty());
        assert_eq!(parsed.prune_report.total_tests, 1);
    }
}
