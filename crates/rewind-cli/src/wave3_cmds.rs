//! Wave-3 unified CLI subcommand handlers (`hunt`, `bazel-wrap`,
//! `setup pytest`, `build verify config-cache`, `build verify ic`, `repro import`, `triage diff`).

use crate::pointers::{attach_next_json, print_next_pointers, shell_quote_arg};
use anyhow::{bail, Context, Result};
use clap::{Args, ValueEnum};
use rewind_cli_common::commands::{flush_ignoring_broken_pipe, write_line_ignoring_broken_pipe};
use rewind_core::bazel_wrap::{
    BazelTargetKind, BazelWrapConfig, BazelWrapReport,
};
use rewind_core::capsule_v2::FlakeAxis;
use rewind_core::classify_diff::{
    classify_failures_batch, parse_unified_diff, DiffClassification, DiffImpactVerdict,
    DiffSummary, TestCoverageProfile,
};
use rewind_core::import_failure::{
    detect_ci_log_format, import_from_file, import_from_junit_xml, import_from_log, CiLogFormat,
    ImportedFailure,
};
use rewind_core::verify_config_cache::{
    verify_config_cache, ConfigCacheProblemsMode, VerifyConfigCacheConfig, VerifyConfigCacheReport,
};
use rewind_core::verify_ic::{
    verify_incremental_compilation, IcVerdict, VerifyIcConfig, VerifyIcReport,
};
use rewindjvm_cli::JvmCliExtra;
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

static NEXT_ATOMIC_TMP_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn atomic_write_bytes(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    ensure_parent_dir(path)?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("output");
    let pid = std::process::id();
    let (mut file, tmp_path) = loop {
        let seq = NEXT_ATOMIC_TMP_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let candidate = parent.join(format!(".{file_name}.tmp.{pid}.{seq}"));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(f) => break (f, candidate),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(err).with_context(|| {
                    format!("failed to create temporary file '{}'", candidate.display())
                });
            }
        }
    };

    let write_res = (|| -> std::io::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        drop(file);
        let _ = fs::remove_file(&tmp_path);
        return Err(err).with_context(|| {
            format!("failed to write temporary file '{}'", tmp_path.display())
        });
    }
    drop(file);

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err).with_context(|| {
            format!(
                "failed to atomically replace '{}' from '{}'",
                path.display(),
                tmp_path.display()
            )
        });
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

    /// Compiled test-class directory to hunt in (repeatable). Default: each Gradle/Maven
    /// module's `build/classes/*/test` or `target/test-classes`; nothing is compiled for you.
    #[arg(long = "test-classes", value_name = "DIR")]
    pub test_classes: Vec<PathBuf>,

    /// Maximum probe executions (baselines, replays and twins are not counted); 0 = auto
    /// (sized from the planned probes and capped by `--time-budget`).
    #[arg(long, default_value_t = 0, value_name = "N")]
    pub budget: usize,

    /// Wall-clock budget for the hunt (e.g. `15m`, `90s`); stops starting new probes after it.
    #[arg(long = "time-budget", default_value = "15m", value_name = "DURATION")]
    pub time_budget: String,

    /// Seeds tried per probe (order arms use at least 4).
    #[arg(long = "seeds-per-probe", default_value_t = 3, value_name = "N")]
    pub seeds_per_probe: usize,

    /// Concurrent probe JVMs.
    #[arg(long, default_value_t = 2, value_name = "N")]
    pub jobs: usize,

    /// Only hunt test classes matching this glob (`*` and `?`, repeatable).
    #[arg(long, value_name = "GLOB")]
    pub include: Vec<String>,

    /// Skip test classes matching this glob (repeatable).
    #[arg(long, value_name = "GLOB")]
    pub exclude: Vec<String>,

    /// Restrict the bandit to these arms (comma-separated): nondex_shuffle, tuscan_order,
    /// clock_deadline_margin, pos_schedule, syncp_race_witness, stale_reads_weak_cas.
    #[arg(long, value_delimiter = ',', value_name = "ARM")]
    pub arms: Vec<String>,

    /// Enumerate and profile test classes and print the probe plan without running any JVM.
    #[arg(long = "plan-only")]
    pub plan_only: bool,

    /// Deterministic PRNG seed for Thompson bandit allocation.
    #[arg(long, default_value_t = 0, value_name = "U64")]
    pub seed: u64,

    /// Optional JSON file of `Vec<TestRiskProfile>` overriding Phase 1 static profiles.
    #[arg(long, value_name = "PATH")]
    pub profiles: Option<PathBuf>,

    /// Optional JSON file of `Vec<FlakeCandidate>` to evaluate through Phase 3 quarantine gates.
    /// Every candidate's `failTwinRunId` / `passTwinRunId` / `replayRunId` must exist in `--store`
    /// with the claimed outcome and `eventHash`; otherwise it is rejected as `no_run_evidence`.
    #[arg(long, value_name = "PATH")]
    pub candidates: Option<PathBuf>,

    /// Run store holding the evidence runs (default: `REWIND_STORE` or `.rewind-rt/runs`).
    #[arg(long, value_name = "PATH")]
    pub store: Option<PathBuf>,

    /// Write the full report JSON (verdict, flakes with repro commands, the `rewind-proof/v1`
    /// ranked proof report) to this path.
    #[arg(long, value_name = "PATH")]
    pub out: Option<PathBuf>,

    /// Emit the machine-readable report JSON including `"next"` pointers.
    #[arg(long)]
    pub json: bool,

    /// Maximum scheduler steps per probe execution.
    #[arg(long = "max-steps", default_value_t = 100_000, value_name = "U64")]
    pub max_steps: u64,

    #[command(flatten, next_help_heading = "JVM Options")]
    pub jvm: JvmCliExtra,
}

#[path = "unleash_exec.rs"]
mod unleash_exec;

/// CLI handler for `rewind unleash` (execution lives in `unleash_exec`).
pub fn handle_unleash(args: &UnleashArgs) -> Result<i32> {
    unleash_exec::run_unleash(args)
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

    /// Explicit path to `rewind-agent-all.jar` for JVM Bazel targets (default: `REWIND_AGENT_JAR`,
    /// else the agent embedded in this binary). JVM targets are refused when no readable agent is found.
    #[arg(long, value_name = "PATH")]
    pub agent_jar: Option<PathBuf>,

    /// Explicit path to `rewindpy` package root for Python Bazel targets.
    #[arg(long, value_name = "PATH")]
    pub rewindpy_path: Option<PathBuf>,

    /// Override Bazel target runtime detection (`auto`, `jvm`, `python`).
    #[arg(long, value_enum, default_value_t = CliBazelRuntime::Auto, value_name = "RUNTIME")]
    pub runtime: CliBazelRuntime,

    /// Extra JVM option forwarded to wrapped JVM targets (repeatable).
    #[arg(long = "jvm-arg", value_name = "ARG", allow_hyphen_values = true)]
    pub extra_jvm_args: Vec<String>,

    /// Extra environment variable `KEY=VALUE` forwarded to the wrapped test (repeatable).
    #[arg(long = "env", value_name = "KEY=VALUE")]
    pub extra_env: Vec<String>,

    /// Emit `rewind-bazel-capsule.json` even when the wrapped test passes.
    #[arg(long)]
    pub always_emit_report: bool,

    /// Also store the tail of the test's stdout/stderr in the capsule (bounded, with known
    /// secrets and secret-looking patterns redacted). Off by default: the full output is
    /// already in Bazel's test.log, and the wrapper cannot recognise secrets it was not told about.
    #[arg(long)]
    pub capture_output: bool,

    /// Write the capsule to PATH when `TEST_UNDECLARED_OUTPUTS_DIR` is not set (running
    /// outside `bazel test`). Same emission rule: on failure, or always with
    /// `--always-emit-report`. Ignored under Bazel, where the capsule goes to the undeclared outputs.
    #[arg(long, value_name = "PATH")]
    pub capsule_out: Option<PathBuf>,

    /// Emit one machine-readable JSON report (with `"next"` pointers) on stdout. The wrapped
    /// test's own stdout is forwarded to stderr instead, so stdout stays a single JSON document
    /// (under `bazel test` both streams end up in test.log).
    #[arg(long)]
    pub json: bool,

    /// Wrapped Bazel test binary and arguments (passed after `--`).
    #[arg(trailing_var_arg = true, allow_hyphen_values = true, value_name = "COMMAND")]
    pub command: Vec<String>,
}

/// Parse `--env KEY=VALUE` pairs. Errors never echo the entry: it may hold a secret.
fn parse_env_pairs(raw_pairs: &[String]) -> Result<BTreeMap<String, String>> {
    let mut map = BTreeMap::new();
    for (idx, entry) in raw_pairs.iter().enumerate() {
        let n = idx + 1;
        let Some((key, val)) = entry.split_once('=') else {
            bail!("invalid --env entry #{n} (value not shown): expected KEY=VALUE");
        };
        if key.trim().is_empty() {
            bail!("invalid --env entry #{n} (value not shown): empty variable name");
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
    let _sig_guard = rewind_core::runner::SignalCancelGuard::install();
    let extra_env = parse_env_pairs(&args.extra_env)?;
    let runtime_override = match args.runtime {
        CliBazelRuntime::Auto => None,
        CliBazelRuntime::Jvm => Some(BazelTargetKind::Jvm),
        CliBazelRuntime::Python => Some(BazelTargetKind::Python),
    };

    let cfg = BazelWrapConfig {
        seed: args.seed,
        strategy: args.strategy.clone(),
        agent_jar: args.agent_jar.clone().or_else(|| {
            // JVM targets default to the agent embedded in this binary (after REWIND_AGENT_JAR).
            let jvm = rewind_core::bazel_wrap::detect_bazel_target_kind(&args.command, runtime_override)
                == BazelTargetKind::Jvm;
            jvm.then(|| rewindjvm_cli::agent::find_agent_jar(None, Path::new(".")).ok())
                .flatten()
        }),
        rewindpy_path: args.rewindpy_path.clone(),
        runtime_override,
        extra_jvm_args: args.extra_jvm_args.clone(),
        extra_env,
        always_emit_report: args.always_emit_report,
        test_command: args.command.clone(),
    };
    let opts = rewind_core::bazel_wrap::BazelWrapOptions {
        output_excerpts: args.capture_output,
        child_stdout_to_stderr: args.json,
        capsule_out: args.capsule_out.clone(),
    };

    let report = rewind_core::bazel_wrap::run_bazel_wrap_with_opts(&cfg, &opts)?;
    let next = build_bazel_wrap_next(&report);

    if args.json {
        emit_json_with_next(serde_json::to_value(&report)?, next)?;
    } else {
        emit_text_with_next(&render_bazel_wrap_lines(&report), &next)?;
    }

    if let Some(sig) = rewind_core::runner::SignalCancelGuard::triggered_signal() {
        return Ok(128 + sig);
    }
    Ok(report.exit_code)
}

/// Human-mode lines. Built only from the report's public (scrubbed) fields.
fn render_bazel_wrap_lines(report: &BazelWrapReport) -> Vec<String> {
    let mut lines = vec![format!(
        "bazel-wrap: runtime={:?} exit_code={} passed={} program={}",
        report.target_kind, report.exit_code, report.passed, report.invocation.program
    )];
    if let Some(ref cap) = report.capsule_path {
        lines.push(format!("capsule: {}", cap.display()));
    }
    if let Some(sig) = report.termination_signal {
        lines.push(format!("terminated_by_signal: {sig}"));
    }
    if let Some(ref durable_cap) = report.testlogs_capsule_path {
        lines.push(format!("testlogs_capsule (inferred): {}", durable_cap.display()));
    }
    let inst = &report.instrumentation;
    lines.push(format!(
        "scheduler: {} ({})",
        inst.scheduler_activation, inst.reason
    ));
    lines.push(format!(
        "cache_polluted: {} ({})",
        report
            .cache_polluted
            .map_or("unknown".to_string(), |b| b.to_string()),
        report.cache_polluted_reason
    ));
    if let Some(ref note) = report.reproduce_note {
        lines.push(format!("reproduce_note: {note}"));
    }
    lines
}

// ---------------------------------------------------------------------------
// 3. setup pytest
// ---------------------------------------------------------------------------

/// Rejects more than one of `--always-on`, `--uninstall`, `--status` (clap enforces this on the
/// command line; this guards direct callers).
fn ensure_single_installer_op(always_on: bool, uninstall: bool, status: bool) -> Result<()> {
    if [always_on, uninstall, status].iter().filter(|set| **set).count() > 1 {
        bail!("--always-on, --uninstall and --status are mutually exclusive; pass one operation per invocation");
    }
    Ok(())
}

/// CLI arguments for `rewind setup pytest`.
#[derive(Clone, Debug, Args)]
pub struct InstallPytestArgs {
    /// Python project root directory.
    #[arg(long, default_value = ".", value_name = "PATH")]
    pub dir: PathBuf,

    /// Install idempotent always-on failure-only pytest hook in `conftest.py` and `.rewind/pytest_always_on.json`
    /// (also the default when no operation flag is given). Mutually exclusive with `--uninstall` and `--status`.
    #[arg(long)]
    pub always_on: bool,

    /// Remove Rewind's managed always-on block from `conftest.py` and delete `.rewind/pytest_always_on.json`.
    /// Mutually exclusive with `--always-on` and `--status`.
    #[arg(long, conflicts_with = "always_on")]
    pub uninstall: bool,

    /// Read-only: report current always-on pytest installation status; always exits 0.
    /// Mutually exclusive with `--always-on` and `--uninstall`.
    #[arg(long, conflicts_with_all = ["always_on", "uninstall"])]
    pub status: bool,

    /// Profiling tier (`tier0`, `tier1`, `tier2`); install only.
    #[arg(long, default_value = "tier0", value_name = "TIER", value_parser = PYTEST_PROFILE_TIERS, conflicts_with_all = ["uninstall", "status"])]
    pub profile_tier: String,

    /// Emit machine-readable JSON including `"next"` pointers.
    #[arg(long)]
    pub json: bool,
}

const PYTEST_PROFILE_TIERS: [&str; 3] = ["tier0", "tier1", "tier2"];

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

fn find_pytest_marker_bounds(content: &str) -> Result<Option<(usize, usize)>> {
    let mut offset = 0usize;
    let mut begin_lines: Vec<(usize, usize)> = Vec::new();
    let mut end_lines: Vec<(usize, usize)> = Vec::new();

    for segment in content.split_inclusive('\n') {
        let seg_start = offset;
        let seg_end = offset + segment.len();
        offset = seg_end;
        let trimmed = segment.trim_end_matches(['\r', '\n']).trim();
        if trimmed == PYTEST_BEGIN_MARKER {
            begin_lines.push((seg_start, seg_end));
        } else if trimmed == PYTEST_END_MARKER {
            end_lines.push((seg_start, seg_end));
        }
    }

    if begin_lines.is_empty() && end_lines.is_empty() {
        return Ok(None);
    }
    if begin_lines.len() != 1 || end_lines.len() != 1 {
        bail!(
            "invalid Rewind conftest markers in conftest.py: found {} begin marker line(s) and {} end marker line(s); expected a single matched '{PYTEST_BEGIN_MARKER}' / '{PYTEST_END_MARKER}' pair",
            begin_lines.len(),
            end_lines.len()
        );
    }
    let (begin_start, begin_end) = begin_lines[0];
    let (end_start, end_end) = end_lines[0];
    if end_start < begin_end {
        bail!(
            "invalid Rewind conftest markers in conftest.py: '{PYTEST_END_MARKER}' appears before '{PYTEST_BEGIN_MARKER}'"
        );
    }
    Ok(Some((begin_start, end_end)))
}

fn render_pytest_always_on_block(profile_tier: &str) -> String {
    let safe_tier = profile_tier.replace('\\', "\\\\").replace('"', "\\\"");
    format!(
        r#"{PYTEST_BEGIN_MARKER}
import importlib.util as _rewind_importlib_util
import os as _rewind_os
import sys as _rewind_sys

if _rewind_os.environ.get("REWIND_PROFILE") != "off":
    _rewind_os.environ.setdefault("REWIND_ALWAYS_ON", "1")
    _rewind_os.environ.setdefault("REWIND_PROFILE_TIER", "{safe_tier}")
    _rewind_plugin_mod = "rewindpy.pytest_plugin"
    # Avoid double-registering if pytest11 entry point `rewindpy` already loaded the plugin.
    if _rewind_plugin_mod not in _rewind_sys.modules:
        try:
            _rewind_spec = _rewind_importlib_util.find_spec(_rewind_plugin_mod)
        except (ImportError, ValueError):
            _rewind_spec = None
        if _rewind_spec is not None:
            if "pytest_plugins" not in globals():
                pytest_plugins = [_rewind_plugin_mod]
            elif isinstance(pytest_plugins, str):
                if pytest_plugins != _rewind_plugin_mod:
                    pytest_plugins = [pytest_plugins, _rewind_plugin_mod]
            else:
                _rewind_plugins = list(pytest_plugins)
                if _rewind_plugin_mod not in _rewind_plugins:
                    _rewind_plugins.append(_rewind_plugin_mod)
                pytest_plugins = _rewind_plugins
                del _rewind_plugins
        del _rewind_spec
    del _rewind_plugin_mod

del _rewind_importlib_util, _rewind_os, _rewind_sys
{PYTEST_END_MARKER}
"#
    )
}

fn upsert_pytest_conftest(existing: Option<&str>, profile_tier: &str) -> Result<String> {
    let block = render_pytest_always_on_block(profile_tier);
    match existing {
        None => Ok(block),
        Some(raw) if raw.trim().is_empty() => Ok(block),
        Some(raw) => {
            if let Some((begin, end)) = find_pytest_marker_bounds(raw)? {
                let mut out = String::with_capacity(raw.len() + block.len());
                out.push_str(&raw[..begin]);
                out.push_str(&block);
                out.push_str(&raw[end..]);
                Ok(out)
            } else {
                let trimmed_end = raw.trim_end_matches(['\r', '\n']);
                Ok(format!("{trimmed_end}\n\n{block}"))
            }
        }
    }
}

fn strip_pytest_conftest_block(raw: &str) -> Result<String> {
    let Some((begin, end)) = find_pytest_marker_bounds(raw)? else {
        return Ok(raw.to_string());
    };
    let before = raw[..begin].trim_end_matches(['\r', '\n']);
    let after = raw[end..].trim_start_matches(['\r', '\n']);
    Ok(match (before.is_empty(), after.is_empty()) {
        (true, true) => String::new(),
        (false, true) => format!("{before}\n"),
        (true, false) => format!("{}\n", after.trim_end_matches(['\r', '\n'])),
        (false, false) => format!("{before}\n\n{}\n", after.trim_end_matches(['\r', '\n'])),
    })
}

pub fn pytest_install_status(project_dir: &Path) -> Result<PytestInstallStatus> {
    let conftest_path = project_dir.join("conftest.py");
    let metadata_path = project_dir.join(".rewind").join("pytest_always_on.json");

    let conftest_configured = if conftest_path.is_file() {
        let raw = fs::read_to_string(&conftest_path)
            .with_context(|| format!("failed to read {}", conftest_path.display()))?;
        matches!(find_pytest_marker_bounds(&raw), Ok(Some(_)))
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
    if !PYTEST_PROFILE_TIERS.contains(&profile_tier) {
        bail!("invalid profile tier {profile_tier:?}; expected one of tier0, tier1, tier2");
    }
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
    let next_conftest = upsert_pytest_conftest(existing_conftest.as_deref(), profile_tier)?;
    if existing_conftest.as_deref() != Some(next_conftest.as_str()) {
        atomic_write_bytes(&conftest_path, next_conftest.as_bytes())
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
        atomic_write_bytes(&metadata_path, next_meta.as_bytes())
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
        let stripped = strip_pytest_conftest_block(&existing)?;
        if stripped != existing {
            if stripped.trim().is_empty() {
                fs::remove_file(&conftest_path)
                    .with_context(|| format!("failed to remove {}", conftest_path.display()))?;
            } else {
                atomic_write_bytes(&conftest_path, stripped.as_bytes())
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
        "install-pytest: action={} installed={} tier={} modified_files={}",
        res.action,
        res.status.installed,
        res.status.profile_tier.as_deref().unwrap_or("none"),
        res.modified_files.len()
    )];
    lines.extend(format_pytest_status_lines(&res.status).into_iter().skip(1));
    for path in &res.modified_files {
        lines.push(format!("  modified: {}", path.display()));
    }
    lines
}

/// CLI handler for `rewind setup pytest`.
pub fn handle_install_pytest(args: &InstallPytestArgs) -> Result<i32> {
    ensure_single_installer_op(args.always_on, args.uninstall, args.status)?;

    let dir_arg = shell_quote_arg(&args.dir.to_string_lossy());
    let status_cmd = format!("rewind setup pytest --dir {dir_arg} --status");
    let check_cmd = "rewind check --runtime python -- <TEST_TARGET>".to_string();
    let uninstall_cmd = format!("rewind setup pytest --dir {dir_arg} --uninstall");
    let next = if args.uninstall {
        vec![status_cmd]
    } else {
        vec![status_cmd, check_cmd.clone(), uninstall_cmd.clone()]
    };

    if args.status {
        let status = pytest_install_status(&args.dir)?;
        let next = if status.installed {
            vec![check_cmd, uninstall_cmd]
        } else {
            vec![format!("rewind setup pytest --dir {dir_arg} --always-on")]
        };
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

    /// Append `--rerun-tasks` to the cold run only, so UP-TO-DATE / FROM-CACHE tasks execute
    /// and their execution-time configuration cache problems are checked. The warm run stays
    /// without it and still proves reuse (if the flag changes the cache key, an extra
    /// store/reuse pair is run and reported as `rerunChangedCacheKey`).
    #[arg(long)]
    pub rerun_tasks: bool,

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
        format!(
            "  cold_run tasks: executed={} skipped={} execution_coverage={}",
            report.executed_tasks.map_or("?".to_string(), |n| n.to_string()),
            report.skipped_tasks.map_or("?".to_string(), |n| n.to_string()),
            serde_json::to_value(report.execution_coverage)
                .ok()
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_default()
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
        if let Some(ref frame) = f.culprit_frame {
            lines.push(format!("    culprit_frame: {frame}"));
        }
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
        rerun_tasks: args.rerun_tasks,
    };
    let report = verify_config_cache(&cfg)?;

    let dir_arg = shell_quote_arg(&args.dir.to_string_lossy());
    let mut next = vec![format!("rewind hunt bytecode --project-dir {dir_arg} --gradle")];
    if !args.rerun_tasks && report.skipped_tasks.is_some_and(|s| s > 0) {
        // Skipped tasks never ran their actions: check their execution-time problems too.
        let mut rerun = format!("rewind build verify config-cache --dir {dir_arg} --rerun-tasks");
        for ga in &args.gradle_args {
            rerun.push_str(&format!(" --gradle-arg={}", shell_quote_arg(ga)));
        }
        rerun.push_str(" -- ");
        rerun.push_str(
            &cfg.tasks
                .iter()
                .map(|t| shell_quote_arg(t))
                .collect::<Vec<_>>()
                .join(" "),
        );
        next.insert(0, rerun);
    }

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

    /// Explicit compiled class output directories to compare (auto-discovered if omitted). Must
    /// lie inside `--dir`; absolute paths are converted to project-relative ones.
    #[arg(long = "class-dir", value_name = "PATH")]
    pub class_dirs: Vec<PathBuf>,

    /// Extra argument forwarded to `./gradlew` (repeatable).
    #[arg(long = "gradle-arg", value_name = "ARG")]
    pub gradle_args: Vec<String>,

    /// Maximum class discrepancies to list (display only: `totalFindings` and the verdict always
    /// count every discrepancy).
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
            "verify-ic: verdict={:?} clean_matches_incremental={} ({})",
            report.verdict, report.clean_matches_incremental, report.summary
        ),
        format!("  reason: {}", report.verdict_reason),
        format!(
            "  incremental_exit={} clean_exit={} classes_compared={} exact_raw_matches={} cp_reordered_identical={}",
            report.incremental_exit_code,
            report.clean_exit_code,
            report.classes_compared,
            report.exact_raw_matches,
            report.cp_reordered_identical_count
        ),
        format!(
            "  class_dirs_inspected={} findings={} total_findings={} truncated={} scan_errors={}",
            report.class_dirs_inspected.len(),
            report.findings.len(),
            report.total_findings,
            report.truncated,
            report.scan_errors.len()
        ),
    ];
    for err in report.scan_errors.iter().take(5) {
        lines.push(format!("  scan_error: {err}"));
    }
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
        format!("rewind build verify cache --dir {dir_arg}"),
        format!("rewind hunt bytecode --project-dir {dir_arg} --gradle"),
    ];

    if args.json {
        emit_json_with_next(serde_json::to_value(&report)?, next)?;
    } else {
        emit_text_with_next(&render_verify_ic_lines(&report), &next)?;
    }

    Ok(verify_ic_exit_code(&report))
}

/// `verify-ic` exit codes: 0 match, 1 diverged, 2 inconclusive (nothing trustworthy compared).
fn verify_ic_exit_code(report: &VerifyIcReport) -> i32 {
    match report.verdict {
        IcVerdict::Match if report.clean_matches_incremental => 0,
        IcVerdict::Diverged => 1,
        _ => 2,
    }
}

// ---------------------------------------------------------------------------
// 7. import-failure
// ---------------------------------------------------------------------------

/// CLI arguments for `rewind import-failure`.
#[derive(Clone, Debug, Args)]
pub struct ImportFailureArgs {
    /// Path to CI console log or JUnit XML file to import (exclusive with `--log`).
    #[arg(long, value_name = "PATH", conflicts_with = "log")]
    pub input: Option<PathBuf>,

    /// Inline CI log, traceback, or JUnit XML text (exclusive with `--input`).
    #[arg(long, value_name = "TEXT")]
    pub log: Option<String>,

    /// Which failure to export when the input holds several (JUnit XML): 0-based index or exact
    /// test id (`pkg.Class#method`). Default: the first one, with a notice giving the count.
    #[arg(long, value_name = "N|TEST_ID")]
    pub select: Option<String>,

    /// Write synthesized binary `capsule-v2.bin` (failure anchor only; no launch inputs) to this path.
    #[arg(long, value_name = "PATH")]
    pub out_capsule: Option<PathBuf>,

    /// Write synthesized `ExpectedSignature` JSON to this path.
    #[arg(long, value_name = "PATH")]
    pub out_signature: Option<PathBuf>,

    /// Write synthesized `FaultSpecV1` JSON to this path when one is inferred; otherwise the
    /// output reports that none was inferred and a file left at this path by an earlier run is removed.
    #[arg(long, value_name = "PATH")]
    pub out_fault_spec: Option<PathBuf>,

    /// Emit machine-readable JSON including `"next"` pointers.
    #[arg(long)]
    pub json: bool,
}

pub(crate) fn format_flake_axis_display(axis: Option<FlakeAxis>) -> &'static str {
    match axis {
        None => "none",
        Some(FlakeAxis::TestOrderPollution) => "test_order_pollution",
        Some(FlakeAxis::BrittleTest) => "brittle_test",
        Some(FlakeAxis::CollectionHashOrder) => "collection_hash_order",
        Some(FlakeAxis::UnseededRandomness) => "unseeded_randomness",
        Some(FlakeAxis::StatisticalHypothesis) => "statistical_hypothesis",
        Some(FlakeAxis::TimeOrDeadlineMargin) => "time_or_deadline_margin",
        Some(FlakeAxis::ThreadOrAsyncScheduleRace) => "thread_or_async_schedule_race",
        Some(FlakeAxis::JmmMemoryVisibility) => "jmm_memory_visibility",
        Some(FlakeAxis::ExternalIoOrNetworkFault) => "external_io_or_network_fault",
    }
}

fn is_import_framework_frame(cls: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "org.junit.",
        "junit.",
        "org.opentest4j.",
        "java.",
        "javax.",
        "jdk.",
        "sun.",
        "org.gradle.",
        "worker.org.gradle.",
        "org.assertj.",
        "org.hamcrest.",
        "org.mockito.",
    ];
    PREFIXES.iter().any(|p| cls.starts_with(p))
}

fn recover_fqcn_target_from_frames(target_id: &str, stack_frames: &[String]) -> Option<String> {
    let (cls, method) = target_id.split_once('#')?;
    if cls.is_empty() || method.is_empty() || cls.starts_with(':') || cls.contains('.') {
        return None;
    }
    let dot_suffix = format!(".{cls}");
    let dollar_suffix = format!("${cls}");
    for frame in stack_frames {
        let frame = frame.trim();
        let frame = frame
            .strip_prefix("at ")
            .map(str::trim_start)
            .unwrap_or(frame);
        let before_paren = frame.split('(').next().unwrap_or(frame).trim();
        let clean = before_paren
            .split_once("//")
            .or_else(|| before_paren.split_once('/'))
            .map(|(_, after)| after)
            .unwrap_or(before_paren);
        let Some((frame_cls, _frame_method)) = clean.rsplit_once('.') else {
            continue;
        };
        if is_import_framework_frame(frame_cls) {
            continue;
        }
        if frame_cls.ends_with(&dot_suffix) || frame_cls.ends_with(&dollar_suffix) {
            return Some(format!("{frame_cls}#{method}"));
        }
    }
    None
}

fn normalize_volatile_assertion_text(s: &str) -> Option<String> {
    let lower = s.to_ascii_lowercase();
    let has_expected_was = (lower.contains("expected:") && lower.contains("but was:"))
        || (lower.contains("expected ") && lower.contains("but was "))
        || (lower.contains("expected ") && lower.contains("actual "));
    if has_expected_was {
        if let Some(idx) = lower.find("expected") {
            let tail = &s[idx..];
            if tail.bytes().any(|b| b.is_ascii_digit()) {
                let prefix = s[..idx]
                    .trim()
                    .trim_end_matches(|c: char| c == ':' || c == '-' || c.is_whitespace());
                if prefix.is_empty() {
                    return None;
                }
                return Some(prefix.to_string());
            }
        }
    }
    Some(s.to_string())
}

pub(crate) fn sanitize_imported_failure(item: &mut ImportedFailure) {
    if let Some(fqcn) = recover_fqcn_target_from_frames(
        &item.capsule.failure_anchor.target_id,
        &item.capsule.failure_anchor.stack_frames,
    ) {
        item.capsule.failure_anchor.target_id = fqcn;
    }

    for flag in &mut item.recommended_flags {
        if flag == "--queue-delay" {
            *flag = "--queue-delay-max-ms".to_string();
        }
    }

    if item.detected_format == CiLogFormat::JunitXml
        && item.inferred_axis == Some(FlakeAxis::TestOrderPollution)
        && item.recommended_flags == ["--test-order-seed", "1"]
    {
        let summary_lower = item.summary.to_ascii_lowercase();
        let msg_lower = item.capsule.failure_anchor.message.to_ascii_lowercase();
        let mentions_order = summary_lower.contains("order")
            || summary_lower.contains("pollut")
            || summary_lower.contains("leak")
            || msg_lower.contains("order")
            || msg_lower.contains("pollut")
            || msg_lower.contains("leak")
            || item.expected_signature.assertion_contains.iter().any(|a| {
                let al = a.to_ascii_lowercase();
                al.contains("order") || al.contains("pollut") || al.contains("leak")
            });
        if !mentions_order {
            item.inferred_axis = None;
            item.recommended_flags.clear();
        }
    }

    let exc = item.expected_signature.exception_type.as_deref();
    let mut normalized_assertions = Vec::new();
    for entry in std::mem::take(&mut item.expected_signature.assertion_contains) {
        if let Some(norm) = normalize_volatile_assertion_text(&entry) {
            let is_bare_exc = exc.is_some_and(|e| {
                e == norm || e.rsplit('.').next().is_some_and(|short| short == norm)
            });
            if !is_bare_exc && !normalized_assertions.contains(&norm) {
                normalized_assertions.push(norm);
            }
        }
    }
    item.expected_signature.assertion_contains = normalized_assertions;

    let target_trimmed = item.capsule.failure_anchor.target_id.trim();
    if target_trimmed.is_empty() || target_trimmed == "unknown_target" {
        item.recommended_flags.clear();
    }
}

/// Only commands that run as printed: `repro` for a JVM (or unknown with `--out-capsule`,
/// carrying a marked `--target` placeholder) anchor, `check` for a known JVM/pytest test id,
/// or `build diagnose` / `build check` for Gradle task failures.
pub(crate) fn build_import_failure_next(
    selected: Option<&ImportedFailure>,
    input_path: Option<&Path>,
    capsule_path: Option<&Path>,
    signature_path: Option<&Path>,
) -> Vec<String> {
    let mut next = Vec::new();
    let Some(item) = selected else {
        return next;
    };
    let raw_target = item.capsule.failure_anchor.target_id.trim();
    if raw_target.starts_with(':') {
        if let Some(inp) = input_path {
            push_unique_next(
                &mut next,
                format!(
                    "rewind build diagnose --log {}",
                    shell_quote_arg(&inp.to_string_lossy())
                ),
            );
        } else {
            push_unique_next(&mut next, "rewind build diagnose --dir .".to_string());
        }
        let leaf_task = raw_target.rsplit(':').next().unwrap_or(raw_target);
        if !leaf_task.starts_with("compile") {
            push_unique_next(
                &mut next,
                format!("rewind build check --seeds 10 -- {}", shell_quote_arg(raw_target)),
            );
        }
        return next;
    }

    let target = (!raw_target.is_empty()
        && raw_target != "unknown_target"
        && crate::repro_cmd::v2::validate_target(raw_target).is_ok())
    .then_some(raw_target);
    let is_python = target.is_some_and(crate::repro_cmd::v2::is_pytest_target);
    let is_jvm = target.is_some_and(crate::repro_cmd::v2::is_jvm_test_target);
    if let Some(cap) = capsule_path {
        let cap = shell_quote_arg(&cap.to_string_lossy());
        if is_jvm {
            push_unique_next(&mut next, format!("rewind repro {cap}"));
        } else if !is_python {
            push_unique_next(
                &mut next,
                format!("rewind repro {cap} --target {}", shell_quote_arg("<pkg.Class#method>")),
            );
        }
    }
    if let Some(t) = target.filter(|_| is_jvm || is_python) {
        let mut cmd = "rewind check --seeds 200".to_string();
        if item.recommended_flags.is_empty() {
            cmd.push_str(" --all-deterministic");
        }
        for flag in &item.recommended_flags {
            cmd.push(' ');
            cmd.push_str(&shell_quote_arg(flag));
        }
        if let Some(sig) = signature_path {
            cmd.push_str(&format!(" --signature-file {}", shell_quote_arg(&sig.to_string_lossy())));
        }
        push_unique_next(&mut next, format!("{cmd} -- {}", shell_quote_arg(t)));
    }
    next
}

pub(crate) fn render_import_failure_lines(
    imported: &[ImportedFailure],
    capsule_path: Option<&Path>,
    signature_path: Option<&Path>,
    fault_spec_path: Option<&Path>,
) -> Vec<String> {
    let mut lines = vec![format!("import-failure: count={}", imported.len())];
    for (idx, item) in imported.iter().enumerate() {
        lines.push(format!(
            "  [{idx}] format={} target={} axis={} flags=[{}]",
            item.detected_format,
            if item.capsule.failure_anchor.target_id.is_empty() {
                "unknown"
            } else {
                item.capsule.failure_anchor.target_id.as_str()
            },
            format_flake_axis_display(item.inferred_axis),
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

fn apply_lexical_tail(base: PathBuf, tail: &[std::ffi::OsString]) -> PathBuf {
    let mut out = base;
    for seg in tail {
        if seg == "." || seg.is_empty() {
            continue;
        }
        if seg == ".." {
            out.pop();
        } else {
            out.push(seg);
        }
    }
    out
}

#[derive(Clone, Debug)]
struct PathIdentity {
    canonical_path: PathBuf,
    #[cfg(unix)]
    inode: Option<(u64, u64)>,
}

impl PathIdentity {
    fn from_canonical_path(canonical_path: PathBuf) -> Self {
        #[cfg(unix)]
        let inode = {
            use std::os::unix::fs::MetadataExt;
            fs::metadata(&canonical_path)
                .ok()
                .map(|m| (m.dev(), m.ino()))
        };
        Self {
            canonical_path,
            #[cfg(unix)]
            inode,
        }
    }

    fn aliases(&self, other: &Self) -> bool {
        if self.canonical_path == other.canonical_path {
            return true;
        }
        #[cfg(unix)]
        if let (Some(a), Some(b)) = (self.inode, other.inode) {
            if a == b {
                return true;
            }
        }
        false
    }
}

fn resolve_path_identity(path: &Path, depth: usize) -> Result<PathIdentity> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .context("failed to resolve current working directory")?
            .join(path)
    };
    if let Ok(meta) = fs::symlink_metadata(&abs) {
        if meta.file_type().is_symlink() {
            if let Ok(canon) = fs::canonicalize(&abs) {
                return Ok(PathIdentity::from_canonical_path(canon));
            }
            if depth < 16 {
                if let Ok(target) = fs::read_link(&abs) {
                    let joined = if target.is_absolute() {
                        target
                    } else {
                        abs.parent()
                            .map(|p| p.join(target))
                            .unwrap_or_else(|| abs.clone())
                    };
                    return resolve_path_identity(&joined, depth + 1);
                }
            }
        } else if let Ok(canon) = fs::canonicalize(&abs) {
            return Ok(PathIdentity::from_canonical_path(canon));
        }
    }
    let mut cur = abs;
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    while !cur.as_os_str().is_empty() {
        if fs::symlink_metadata(&cur).is_ok() {
            if let Ok(canon) = fs::canonicalize(&cur) {
                tail.reverse();
                return Ok(PathIdentity::from_canonical_path(apply_lexical_tail(
                    canon, &tail,
                )));
            }
        }
        let Some(name) = cur.file_name().map(std::ffi::OsStr::to_os_string) else {
            break;
        };
        tail.push(name);
        if !cur.pop() {
            break;
        }
    }
    tail.reverse();
    Ok(PathIdentity::from_canonical_path(apply_lexical_tail(
        cur, &tail,
    )))
}

fn validate_import_path_identities(args: &ImportFailureArgs) -> Result<()> {
    let mut entries: Vec<(&str, &PathBuf, PathIdentity)> = Vec::new();
    for (flag, opt) in [
        ("--input", &args.input),
        ("--out-capsule", &args.out_capsule),
        ("--out-signature", &args.out_signature),
        ("--out-fault-spec", &args.out_fault_spec),
    ] {
        if let Some(p) = opt {
            let ident = resolve_path_identity(p, 0)?;
            for (prev_flag, prev_raw, prev_ident) in &entries {
                if prev_ident.aliases(&ident) {
                    if prev_ident.canonical_path == ident.canonical_path {
                        bail!(
                            "conflicting path arguments: {prev_flag} '{}' and {flag} '{}' resolve to the same path '{}'",
                            prev_raw.display(),
                            p.display(),
                            ident.canonical_path.display()
                        );
                    } else {
                        bail!(
                            "conflicting path arguments: {prev_flag} '{}' and {flag} '{}' refer to the same underlying file (hard link)",
                            prev_raw.display(),
                            p.display()
                        );
                    }
                }
            }
            entries.push((flag, p, ident));
        }
    }
    Ok(())
}

/// CLI handler for `rewind repro import` (formerly `import-failure`).
pub fn handle_import_failure(args: &ImportFailureArgs) -> Result<i32> {
    if args.input.is_some() && args.log.is_some() {
        bail!("repro import takes --input <PATH> or --log <TEXT>, not both");
    }
    if args.input.is_none() && args.log.is_none() {
        bail!("repro import requires either --input <PATH> or --log <TEXT>");
    }
    validate_import_path_identities(args)?;

    let mut imported: Vec<ImportedFailure> = match (&args.input, &args.log) {
        (Some(_), Some(_)) => bail!("repro import takes --input <PATH> or --log <TEXT>, not both"),
        (Some(path), None) => import_from_file(path)?,
        (None, Some(text)) => {
            if detect_ci_log_format(text) == CiLogFormat::JunitXml {
                import_from_junit_xml(text)?
            } else {
                vec![import_from_log(text)?]
            }
        }
        (None, None) => bail!("repro import requires either --input <PATH> or --log <TEXT>"),
    };

    for item in &mut imported {
        sanitize_imported_failure(item);
    }

    let selected_index = match args.select.as_deref().map(str::trim) {
        None => 0,
        Some(sel) => sel
            .parse::<usize>()
            .ok()
            .filter(|i| *i < imported.len())
            .or_else(|| {
                imported
                    .iter()
                    .position(|f| f.capsule.failure_anchor.target_id.trim() == sel)
            })
            .with_context(|| {
                let ids: Vec<String> = imported
                    .iter()
                    .enumerate()
                    .map(|(i, f)| format!("[{i}] {}", f.capsule.failure_anchor.target_id))
                    .collect();
                format!(
                    "--select '{sel}' matches none of the {} imported failure(s): {}",
                    imported.len(),
                    ids.join(", ")
                )
            })?,
    };
    let selection_note = (imported.len() > 1 && args.select.is_none()).then(|| {
        format!(
            "{} failures imported; outputs hold failure [0] ({}) only. Export another with --select <N|TEST_ID> (N = 0..{})",
            imported.len(),
            imported[0].capsule.failure_anchor.target_id,
            imported.len() - 1
        )
    });

    let mut capsule_path: Option<PathBuf> = None;
    let mut signature_path: Option<PathBuf> = None;
    let mut fault_spec_path: Option<PathBuf> = None;
    let mut stale_fault_spec_removed = false;
    let fault_spec_status = match (&args.out_fault_spec, imported.get(selected_index)) {
        (None, _) => "not_requested",
        (Some(_), Some(item)) if item.fault_spec.is_some() => "written",
        (Some(_), _) => "not_inferred",
    };

    if let Some(first) = imported.get(selected_index) {
        let cap_bytes = args
            .out_capsule
            .as_ref()
            .map(|_| first.capsule.encode_binary());
        let sig_bytes = args
            .out_signature
            .as_ref()
            .map(|_| -> Result<Vec<u8>> {
                Ok(format!("{}\n", serde_json::to_string_pretty(&first.expected_signature)?)
                    .into_bytes())
            })
            .transpose()?;
        let spec_bytes = match (&args.out_fault_spec, &first.fault_spec) {
            (Some(_), Some(spec)) => {
                Some(format!("{}\n", serde_json::to_string_pretty(spec)?).into_bytes())
            }
            _ => None,
        };

        if let (Some(ref out_cap), Some(bytes)) = (&args.out_capsule, cap_bytes.as_deref()) {
            atomic_write_bytes(out_cap, bytes).with_context(|| {
                format!("failed to write capsule-v2 binary to '{}'", out_cap.display())
            })?;
            capsule_path = Some(out_cap.clone());
        }

        if let (Some(ref out_sig), Some(bytes)) = (&args.out_signature, sig_bytes.as_deref()) {
            atomic_write_bytes(out_sig, bytes).with_context(|| {
                format!("failed to write signature JSON to '{}'", out_sig.display())
            })?;
            signature_path = Some(out_sig.clone());
        }

        if let Some(ref out_spec) = args.out_fault_spec {
            if let Some(bytes) = spec_bytes.as_deref() {
                atomic_write_bytes(out_spec, bytes).with_context(|| {
                    format!("failed to write fault spec JSON to '{}'", out_spec.display())
                })?;
                fault_spec_path = Some(out_spec.clone());
            } else if out_spec.is_file() {
                // A spec from an earlier import must not look like this failure's output.
                fs::remove_file(out_spec).with_context(|| {
                    format!("failed to remove stale fault spec '{}'", out_spec.display())
                })?;
                stale_fault_spec_removed = true;
            }
        }
    }

    let next = build_import_failure_next(
        imported.get(selected_index),
        args.input.as_deref(),
        capsule_path.as_deref(),
        signature_path.as_deref(),
    );

    if args.json {
        let value = json!({
            "count": imported.len(),
            "selectedIndex": (!imported.is_empty()).then_some(selected_index),
            "selectionNote": selection_note,
            "imported": imported,
            "capsulePath": capsule_path,
            "signaturePath": signature_path,
            "faultSpecPath": fault_spec_path,
            "faultSpecStatus": fault_spec_status,
            "staleFaultSpecRemoved": stale_fault_spec_removed,
        });
        emit_json_with_next(value, next)?;
    } else {
        let mut lines = render_import_failure_lines(
            &imported,
            capsule_path.as_deref(),
            signature_path.as_deref(),
            fault_spec_path.as_deref(),
        );
        if imported.len() > 1 {
            lines.insert(1, format!("selected: [{selected_index}]"));
        }
        if let Some(ref note) = selection_note {
            lines.insert(1, format!("NOTE: {note}"));
        }
        if fault_spec_status == "not_inferred" {
            lines.push(format!(
                "fault-spec: none inferred for the selected failure; nothing written{}",
                if stale_fault_spec_removed {
                    " (removed a stale file left at that path by an earlier run)"
                } else {
                    ""
                }
            ));
        }
        if imported.is_empty() {
            lines.push("no failing testcases found; nothing written".to_string());
        }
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
    bail!("triage diff requires --diff <PATH>, --diff-text <TEXT>, or --git-range <RANGE>");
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

    const PYTEST_HOOK_CHECK_PY: &str = r#"
import ast, importlib.util, os, sys, types
src = open(sys.argv[1]).read()
ast.parse(src)

fake_pytest = types.ModuleType("pytest")
fake_pytest.hookimpl = lambda **kw: (lambda fn: fn)
sys.modules["pytest"] = fake_pytest

# Case 1: plugin already loaded via pytest11 entry point -> pytest_plugins must NOT be added.
os.environ.pop("REWIND_ALWAYS_ON", None)
os.environ.pop("REWIND_PROFILE_TIER", None)
os.environ.pop("REWIND_PROFILE", None)
sys.modules["rewindpy.pytest_plugin"] = types.ModuleType("rewindpy.pytest_plugin")
ns1 = {"__name__": "conftest"}
exec(compile(src, "conftest.py", "exec"), ns1)
assert ns1["pytest_runtest_makereport"].__name__ == "pytest_runtest_makereport", "user hook shadowed"
assert os.environ.get("REWIND_ALWAYS_ON") == "1"
assert os.environ.get("REWIND_PROFILE_TIER") == "tier1"
assert "pytest_plugins" not in ns1

# Case 2: plugin importable via find_spec and not yet in sys.modules -> pytest_plugins gets it.
sys.modules.pop("rewindpy.pytest_plugin", None)
os.environ.pop("REWIND_ALWAYS_ON", None)
orig_find_spec = importlib.util.find_spec
importlib.util.find_spec = lambda name, *a, **kw: object() if name == "rewindpy.pytest_plugin" else orig_find_spec(name, *a, **kw)
try:
    ns2 = {"__name__": "conftest"}
    exec(compile(src, "conftest.py", "exec"), ns2)
    assert ns2["pytest_plugins"] == ["rewindpy.pytest_plugin"]
finally:
    importlib.util.find_spec = orig_find_spec

# Case 3: REWIND_PROFILE=off -> leaves REWIND_ALWAYS_ON unset.
os.environ.pop("REWIND_ALWAYS_ON", None)
os.environ["REWIND_PROFILE"] = "off"
ns3 = {"__name__": "conftest"}
exec(compile(src, "conftest.py", "exec"), ns3)
assert "REWIND_ALWAYS_ON" not in os.environ
os.environ.pop("REWIND_PROFILE", None)
print("ok")
"#;

    #[test]
    fn install_pytest_always_on_keeps_existing_makereport_hook_and_validates_tier() {
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path();
        let conftest = root.join("conftest.py");
        let user = "import pytest\n\n\n@pytest.hookimpl(hookwrapper=True)\ndef pytest_runtest_makereport(item, call):\n    yield\n";
        fs::write(&conftest, user).expect("write conftest");

        let res = install_pytest_always_on(root, "tier1").expect("install");
        assert_eq!(res.action, "installed");
        let content = fs::read_to_string(&conftest).expect("read conftest");
        assert!(content.starts_with(user), "user code must stay untouched");
        assert_eq!(content.matches("def pytest_runtest_makereport(").count(), 1);
        assert!(content.contains("REWIND_ALWAYS_ON"));
        assert!(content.contains("rewindpy.pytest_plugin"));
        assert!(!content.contains("pytest-last-failure.json"));
        assert_eq!(install_pytest_always_on(root, "tier1").expect("reinstall").action, "noop");

        // The managed block parses, sets REWIND_ALWAYS_ON=1, guards against double-registering
        // when rewindpy.pytest_plugin is already loaded, and leaves the user's hook untouched.
        match Command::new("python3")
            .args(["-I", "-c", PYTEST_HOOK_CHECK_PY])
            .arg(&conftest)
            .output()
        {
            Ok(out) => assert!(
                out.status.success() && String::from_utf8_lossy(&out.stdout).contains("ok"),
                "python check failed: {}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
            Err(err) => eprintln!("python3 not available, skipping execution check: {err}"),
        }

        // Unknown tiers are rejected before anything is written.
        let err = install_pytest_always_on(root, "tier9").unwrap_err();
        assert!(err.to_string().contains("invalid profile tier"));
        assert_eq!(fs::read_to_string(&conftest).expect("read"), content);
        {
            use clap::Parser;
            #[derive(Parser, Debug)]
            struct PytestCli {
                #[command(flatten)]
                args: InstallPytestArgs,
            }
            assert!(PytestCli::try_parse_from(["x", "--always-on", "--profile-tier", "tier9"]).is_err());
            assert!(PytestCli::try_parse_from(["x", "--always-on", "--profile-tier", "tier2"]).is_ok());
        }
    }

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
    fn install_pytest_cli_rejects_conflicting_operations() {
        use clap::Parser;
        #[derive(Parser, Debug)]
        struct PytestCli {
            #[command(flatten)]
            args: InstallPytestArgs,
        }
        let bad: [&[&str]; 4] = [
            &["x", "--uninstall", "--always-on"],
            &["x", "--status", "--always-on"],
            &["x", "--status", "--uninstall"],
            &["x", "--status", "--profile-tier", "tier1"],
        ];
        for argv in bad {
            let err = PytestCli::try_parse_from(argv).unwrap_err();
            assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict, "{argv:?}");
            assert_eq!(err.exit_code(), 2);
        }
        for ok in [
            &["x", "--status", "--json"][..],
            &["x", "--always-on", "--profile-tier", "tier1"],
            &["x", "--uninstall"],
        ] {
            PytestCli::try_parse_from(ok).unwrap_or_else(|e| panic!("pytest {ok:?}: {e}"));
        }

        // Direct callers get the same rule (status no longer silently wins over --always-on).
        let tmp = tempdir().expect("tempdir");
        let err = handle_install_pytest(&InstallPytestArgs {
            dir: tmp.path().to_path_buf(),
            always_on: true,
            uninstall: false,
            status: true,
            profile_tier: "tier0".to_string(),
            json: false,
        })
        .unwrap_err();
        assert!(err.to_string().contains("mutually exclusive"));
        assert!(!tmp.path().join("conftest.py").exists());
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
            select: None,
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
    fn import_failure_next_commands_run_as_printed_and_never_name_unknown_target() {
        let cap = Path::new("/tmp/out dir/v2.bin");
        let sig = Path::new("/tmp/sig.json");
        let next_for = |log: &str| {
            let mut item = import_from_log(log).unwrap();
            sanitize_imported_failure(&mut item);
            let next = build_import_failure_next(Some(&item), None, Some(cap), Some(sig));
            crate::repro_cmd::v2::assert_next_commands_parse(&next);
            next
        };

        let unknown = next_for("AssertionError: boom");
        assert_eq!(
            unknown,
            vec!["rewind repro '/tmp/out dir/v2.bin' --target '<pkg.Class#method>'".to_string()]
        );

        let jvm = next_for(
            "com.acme.RaceTest > testCount() FAILED\n    java.util.ConcurrentModificationException: race condition\n        at com.acme.RaceTest.testCount(RaceTest.java:12)",
        );
        assert_eq!(jvm[0], "rewind repro '/tmp/out dir/v2.bin'");
        assert!(jvm[1].starts_with("rewind check --seeds 200 --strategy pct --detect-races"), "{jvm:?}");
        assert!(jvm[1].ends_with("--signature-file /tmp/sig.json -- com.acme.RaceTest#testCount"));

        let py = next_for("FAILED tests/test_counter.py::test_counter_buggy - assert 1987 == 2000");
        assert_eq!(py.len(), 1, "{py:?}");
        assert!(py[0].ends_with("-- tests/test_counter.py::test_counter_buggy"));

        let net = next_for(
            "com.acme.PaymentGatewayTest > testChargeRetry() FAILED\n    okhttp3.internal.http2.StreamResetException: stream was reset: RST_STREAM\n        at com.acme.PaymentGatewayTest.testChargeRetry(PaymentGatewayTest.kt:29)",
        );
        assert!(net[1].contains("--fault-spec '"), "{net:?}");
    }

    #[test]
    fn import_failure_rejects_input_with_log_selects_among_failures_and_drops_stale_fault_spec() {
        use clap::Parser;
        #[derive(Parser)]
        struct Wrap {
            #[command(flatten)]
            args: ImportFailureArgs,
        }
        let err = Wrap::try_parse_from(["import-failure", "--input", "a.log", "--log", "x"])
            .err()
            .expect("--input with --log must be rejected");
        assert!(err.to_string().contains("cannot be used with"), "{err}");

        let tmp = tempdir().expect("tempdir");
        let xml = r#"<testsuite name="s">
<testcase classname="com.acme.ATest" name="one"><failure type="java.lang.AssertionError" message="a">java.lang.AssertionError: a
    at com.acme.ATest.one(ATest.java:7)</failure></testcase>
<testcase classname="com.acme.BTest" name="two()"><failure type="java.lang.IllegalStateException" message="b"/></testcase>
</testsuite>"#;
        let cap_path = tmp.path().join("cap.bin");
        let spec_path = tmp.path().join("fault.json");
        let run = |select: Option<&str>, input: Option<PathBuf>, log: Option<&str>| {
            handle_import_failure(&ImportFailureArgs {
                input,
                log: log.map(str::to_string),
                select: select.map(str::to_string),
                out_capsule: Some(cap_path.clone()),
                out_signature: None,
                out_fault_spec: Some(spec_path.clone()),
                json: true,
            })
        };
        let anchor = || {
            CapsuleV2::decode_binary(&fs::read(&cap_path).unwrap())
                .unwrap()
                .failure_anchor
                .target_id
        };

        let both = run(None, Some(tmp.path().join("x.log")), Some("boom")).unwrap_err();
        assert!(both.to_string().contains("not both"));

        fs::write(&spec_path, "{\"stale\":true}").unwrap();
        run(None, None, Some(xml)).unwrap();
        assert_eq!(anchor(), "com.acme.ATest#one");
        assert!(!spec_path.exists(), "stale fault spec must not survive an import that inferred none");
        run(Some("1"), None, Some(xml)).unwrap();
        assert_eq!(anchor(), "com.acme.BTest#two");
        run(Some("com.acme.ATest#one"), None, Some(xml)).unwrap();
        assert_eq!(anchor(), "com.acme.ATest#one");
        let err = run(Some("7"), None, Some(xml)).unwrap_err().to_string();
        assert!(err.contains("matches none of the 2") && err.contains("[1] com.acme.BTest#two"), "{err}");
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

        // 2. Test untouched per coverage, with observed flake axis -> PreExistingFlake
        // (a flake axis without coverage data is only NeedsVerification).
        let mut flake_profile = TestCoverageProfile {
            test_id: "com.acme.CacheTest#testConcurrentPut".to_string(),
            ..TestCoverageProfile::default()
        };
        flake_profile.covered_files.insert(
            "src/main/java/com/acme/Cache.java".to_string(),
            vec![rewind_core::classify_diff::LineRange::new(1, 30)],
        );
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
            test_classes: Vec::new(),
            budget: 8,
            time_budget: "15m".to_string(),
            seeds_per_probe: 3,
            jobs: 2,
            include: Vec::new(),
            exclude: Vec::new(),
            arms: Vec::new(),
            plan_only: false,
            seed: 42,
            profiles: None,
            candidates: None,
            store: Some(root.join("store")),
            out: Some(out_path.clone()),
            json: true,
            max_steps: 100_000,
            jvm: JvmCliExtra::default(),
        };
        // Nothing is compiled: unleash must not build the project, it reports inconclusive (2)
        // with the command that compiles the test classes.
        assert_eq!(handle_unleash(&args).expect("unleash"), 2);
        assert!(!root.join("build").exists());

        let raw = fs::read_to_string(&out_path).expect("read unleash report");
        let parsed: Value = serde_json::from_str(&raw).expect("parse unleash report");
        assert_eq!(parsed["schemaVersion"], "rewind-proof/v1");
        assert_eq!(parsed["verdict"], "inconclusive");
        assert!(parsed["flakes"].as_array().unwrap().is_empty());
        let hint = parsed["notCompiled"][0]["buildCommand"].as_str().unwrap();
        assert!(hint.starts_with("./gradlew "), "{hint}");
        assert!(parsed["inconclusiveReason"]
            .as_str()
            .unwrap()
            .contains("no compiled test classes"));
    }

    #[test]
    fn bazel_wrap_sentinels_never_reach_json_human_lines_next_or_capsule() {
        use rewind_core::bazel_wrap::{BazelProcessOutput, BazelTestEnv};
        let tmp = tempdir().expect("tempdir");
        let bazel_env = BazelTestEnv {
            test_undeclared_outputs_dir: Some(tmp.path().join("undecl")),
            test_target: Some("//demo:test".to_string()),
            ..Default::default()
        };
        let extra_env = parse_env_pairs(&[
            "API_TOKEN=SENTINEL_s3cr3t_VALUE".to_string(),
            "DB_URL=postgres://u:SENTINEL_pw@h/db".to_string(),
        ])
        .expect("env pairs");
        for capture_output in [false, true] {
            let cfg = BazelWrapConfig {
                extra_env: extra_env.clone(),
                extra_jvm_args: vec!["-Dapp.secret.key=SENTINEL_jvmarg".to_string()],
                test_command: vec![
                    "/nonexistent/demo_test".to_string(),
                    "--password=SENTINEL_argpw".to_string(),
                ],
                ..Default::default()
            };
            let opts = rewind_core::bazel_wrap::BazelWrapOptions {
                output_excerpts: capture_output,
                ..Default::default()
            };
            let report = rewind_core::bazel_wrap::run_bazel_wrap_with_options(
                &cfg,
                &opts,
                &bazel_env,
                |_| {
                Ok(BazelProcessOutput {
                    exit_code: 3,
                    stdout: "token SENTINEL_s3cr3t_VALUE\n".to_string(),
                    stderr: "arg=--password=SENTINEL_argpw pw=SENTINEL_pw\n".to_string(),
                    termination_signal: None,
                })
            })
            .expect("bazel-wrap");
            let next = build_bazel_wrap_next(&report);
            let json = serde_json::to_string(&attach_next_json(
                serde_json::to_value(&report).unwrap(),
                next.clone(),
            ))
            .unwrap();
            assert!(!json.contains("SENTINEL"), "json leaked: {json}");
            let human = render_bazel_wrap_lines(&report).join("\n");
            assert!(!human.contains("SENTINEL"), "human leaked: {human}");
            let next_text = next.join("\n");
            assert!(!next_text.contains("SENTINEL"), "next leaked: {next_text}");
            let capsule = fs::read(report.capsule_path.as_ref().expect("capsule")).unwrap();
            let capsule = String::from_utf8_lossy(&capsule);
            assert!(!capsule.contains("SENTINEL"), "capsule leaked: {capsule}");
            assert!(json.contains("API_TOKEN"), "env keys are kept: {json}");
        }
        // Error messages never echo the --env entry.
        let err = parse_env_pairs(&["=SENTINEL_x".to_string()]).unwrap_err().to_string();
        assert!(!err.contains("SENTINEL"), "{err}");
        let err = parse_env_pairs(&["SENTINEL_noeq".to_string()]).unwrap_err().to_string();
        assert!(!err.contains("SENTINEL"), "{err}");
    }

    #[test]
    fn ag_rust_09_repro_import_rejects_aliased_input_and_output_paths_before_writes_or_deletes() {
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path();
        let sub = root.join("sub");
        fs::create_dir_all(&sub).unwrap();
        let xml = r#"<testsuite name="s"><testcase classname="com.acme.ATest" name="one"><failure type="java.lang.AssertionError" message="a"/></testcase></testsuite>"#;

        // Pre-existing file must NOT be overwritten or deleted when paths alias.
        let cap_path = root.join("cap.bin");
        fs::write(&cap_path, b"PRESERVED").unwrap();
        let alias_dot = root.join("./cap.bin");
        let alias_parent = sub.join("../cap.bin");

        let err1 = handle_import_failure(&ImportFailureArgs {
            input: None,
            log: Some(xml.to_string()),
            select: None,
            out_capsule: Some(cap_path.clone()),
            out_signature: None,
            out_fault_spec: Some(alias_dot.clone()),
            json: true,
        })
        .unwrap_err()
        .to_string();
        assert!(
            err1.contains("--out-capsule") && err1.contains("--out-fault-spec"),
            "{err1}"
        );
        assert_eq!(fs::read(&cap_path).unwrap(), b"PRESERVED");

        let err2 = handle_import_failure(&ImportFailureArgs {
            input: None,
            log: Some(xml.to_string()),
            select: None,
            out_capsule: Some(cap_path.clone()),
            out_signature: Some(alias_parent),
            out_fault_spec: None,
            json: true,
        })
        .unwrap_err()
        .to_string();
        assert!(
            err2.contains("--out-capsule") && err2.contains("--out-signature"),
            "{err2}"
        );
        assert_eq!(fs::read(&cap_path).unwrap(), b"PRESERVED");

        let log_path = root.join("ci.log");
        fs::write(&log_path, xml).unwrap();
        let err3 = handle_import_failure(&ImportFailureArgs {
            input: Some(log_path.clone()),
            log: None,
            select: None,
            out_capsule: None,
            out_signature: None,
            out_fault_spec: Some(root.join("./ci.log")),
            json: true,
        })
        .unwrap_err()
        .to_string();
        assert!(
            err3.contains("--input") && err3.contains("--out-fault-spec"),
            "{err3}"
        );
        assert_eq!(fs::read_to_string(&log_path).unwrap(), xml);

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let link = root.join("cap-link.bin");
            symlink(&cap_path, &link).unwrap();
            let err4 = handle_import_failure(&ImportFailureArgs {
                input: None,
                log: Some(xml.to_string()),
                select: None,
                out_capsule: Some(cap_path.clone()),
                out_signature: None,
                out_fault_spec: Some(link),
                json: true,
            })
            .unwrap_err()
            .to_string();
            assert!(
                err4.contains("--out-capsule") && err4.contains("--out-fault-spec"),
                "{err4}"
            );
            assert_eq!(fs::read(&cap_path).unwrap(), b"PRESERVED");
        }
    }

    #[cfg(unix)]
    #[test]
    fn ah_rust_07_repro_import_rejects_hard_link_aliasing_and_writes_atomically() {
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path();
        let xml = r#"<testsuite name="s"><testcase classname="com.acme.ATest" name="one"><failure type="java.lang.AssertionError" message="a"/></testcase></testsuite>"#;

        let cap_path = root.join("cap.bin");
        fs::write(&cap_path, b"PRESERVED").unwrap();
        let cap_hardlink = root.join("cap-hardlink.bin");
        fs::hard_link(&cap_path, &cap_hardlink).unwrap();

        // 1. Hard-linked `--out-capsule` vs `--out-signature` must be rejected before writing.
        let err_out = handle_import_failure(&ImportFailureArgs {
            input: None,
            log: Some(xml.to_string()),
            select: None,
            out_capsule: Some(cap_path.clone()),
            out_signature: Some(cap_hardlink.clone()),
            out_fault_spec: None,
            json: true,
        })
        .unwrap_err()
        .to_string();
        assert!(
            err_out.contains("--out-capsule") && err_out.contains("--out-signature"),
            "{err_out}"
        );
        assert_eq!(fs::read(&cap_path).unwrap(), b"PRESERVED");
        assert_eq!(fs::read(&cap_hardlink).unwrap(), b"PRESERVED");

        // 2. Hard-linked `--input` vs `--out-capsule` must also be rejected before reading/writing.
        let ci_log = root.join("ci.log");
        fs::write(&ci_log, xml).unwrap();
        let ci_log_hardlink = root.join("ci-hardlink.log");
        fs::hard_link(&ci_log, &ci_log_hardlink).unwrap();
        let err_in = handle_import_failure(&ImportFailureArgs {
            input: Some(ci_log.clone()),
            log: None,
            select: None,
            out_capsule: Some(ci_log_hardlink.clone()),
            out_signature: None,
            out_fault_spec: None,
            json: true,
        })
        .unwrap_err()
        .to_string();
        assert!(
            err_in.contains("--input") && err_in.contains("--out-capsule"),
            "{err_in}"
        );
        assert_eq!(fs::read_to_string(&ci_log).unwrap(), xml);

        // 3. Atomic write replaces target cleanly via a fresh inode (leaving external hard link untouched)
        //    and leaves no `.tmp.` artifacts behind.
        let existing_out = root.join("fresh-cap.bin");
        fs::write(&existing_out, b"OLD_DATA").unwrap();
        let spectator_hardlink = root.join("spectator.bin");
        fs::hard_link(&existing_out, &spectator_hardlink).unwrap();
        handle_import_failure(&ImportFailureArgs {
            input: Some(ci_log),
            log: None,
            select: None,
            out_capsule: Some(existing_out.clone()),
            out_signature: None,
            out_fault_spec: None,
            json: true,
        })
        .expect("import succeeds to distinct path");
        assert_eq!(fs::read(&spectator_hardlink).unwrap(), b"OLD_DATA");
        assert_ne!(fs::read(&existing_out).unwrap(), b"OLD_DATA");
        let leftovers: Vec<_> = fs::read_dir(root)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");
    }

    #[test]
    fn ah_rust_08_pytest_markers_require_valid_standalone_pair_and_preserve_files_on_error() {
        let tmp = tempdir().expect("tempdir");

        // 1. Substring occurrences inside string literals / inline comments do NOT count as markers
        //    and are preserved verbatim on install and uninstall.
        let root_lit = tmp.path().join("lit");
        fs::create_dir_all(&root_lit).unwrap();
        let lit_conftest = root_lit.join("conftest.py");
        let lit_user = concat!(
            "MARKER_A = \"# rewind:always-on:begin\"\n",
            "MARKER_B = \"# rewind:always-on:end\"\n",
            "# see also # rewind:always-on:begin in docs\n",
            "def user_fixture():\n    return 123\n",
        );
        fs::write(&lit_conftest, lit_user).unwrap();
        install_pytest_always_on(&root_lit, "tier1").expect("install with string literals");
        let after_install = fs::read_to_string(&lit_conftest).unwrap();
        assert!(after_install.contains("def user_fixture():"), "{after_install}");
        assert!(after_install.contains("MARKER_A = \"# rewind:always-on:begin\""), "{after_install}");
        assert!(after_install.contains("REWIND_ALWAYS_ON"), "{after_install}");
        uninstall_pytest_always_on(&root_lit).expect("uninstall keeps string literals");
        let after_uninstall = fs::read_to_string(&lit_conftest).unwrap();
        assert_eq!(after_uninstall, lit_user);

        // 2. Orphaned begin, orphaned end, inverted, or nested markers MUST error and preserve
        //    both `conftest.py` AND `.rewind/pytest_always_on.json`.
        let invalid_cases = [
            (
                "orphan_begin",
                format!("{PYTEST_BEGIN_MARKER}\ndef user_fixture():\n    return 1\n"),
            ),
            (
                "orphan_end",
                format!("def user_fixture():\n    return 1\n{PYTEST_END_MARKER}\n"),
            ),
            (
                "inverted",
                format!("{PYTEST_END_MARKER}\ndef user_fixture(): pass\n{PYTEST_BEGIN_MARKER}\n"),
            ),
            (
                "nested",
                format!("{PYTEST_BEGIN_MARKER}\n{PYTEST_BEGIN_MARKER}\n{PYTEST_END_MARKER}\n{PYTEST_END_MARKER}\n"),
            ),
        ];

        for (label, content) in invalid_cases {
            let dir = tmp.path().join(label);
            fs::create_dir_all(dir.join(".rewind")).unwrap();
            let cf = dir.join("conftest.py");
            let meta = dir.join(".rewind").join("pytest_always_on.json");
            let meta_orig = "{\n  \"profileTier\": \"tier0\",\n  \"alwaysOn\": true\n}\n";
            fs::write(&cf, &content).unwrap();
            fs::write(&meta, meta_orig).unwrap();

            let err_install = install_pytest_always_on(&dir, "tier2").unwrap_err();
            assert!(
                err_install.to_string().contains("conftest markers"),
                "{label}: {err_install}"
            );
            assert_eq!(fs::read_to_string(&cf).unwrap(), content, "{label} install");
            assert_eq!(fs::read_to_string(&meta).unwrap(), meta_orig, "{label} meta");

            let err_uninstall = uninstall_pytest_always_on(&dir).unwrap_err();
            assert!(
                err_uninstall.to_string().contains("conftest markers"),
                "{label}: {err_uninstall}"
            );
            assert_eq!(fs::read_to_string(&cf).unwrap(), content, "{label} uninstall");
            assert_eq!(
                fs::read_to_string(&meta).unwrap(),
                meta_orig,
                "{label} uninstall must preserve metadata on error"
            );
        }
    }
}
