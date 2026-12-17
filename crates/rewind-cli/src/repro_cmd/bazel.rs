//! `rewind repro` on a `rewind-bazel-capsule.json` (F-TRUST-05): replay the failure through Bazel.
//!
//! The capsule is evidence, never a launch plan. From it only the test label (validated against
//! a strict grammar), the seed, the strategy (from the known set), the recorded exit code and the
//! excerpts/refusal are used. Its `program`, `args`, `injectedArgs`, env and `reproduceCommand`
//! are never executed. Everything else comes from this machine: the workspace (`--dir`), the
//! `bazel` executable (`--bazel`, else `bazel`/`bazelisk` on PATH), the wrapper (this rewind
//! binary) and the agent jar.
//!
//! Each run is `bazel test --run_under=<this rewind> bazel-wrap ... -- <label>` with cached test
//! results disabled. Evidence per run: Bazel's exit code (0 pass, 3 test failure, anything else a
//! build/infrastructure error) plus the fresh capsule the wrapper writes under `bazel-testlogs/`
//! (stale ones are deleted before every run). Stage A reruns the recorded seed 3 times; stage B
//! sweeps up to 8 other seeds, only when stage A's capsules confirm the scheduler was active.
//! Verdicts never claim a proof: there is no run store inside Bazel's sandbox.

use super::{emit_repro_output_with_trust, ReproArgs, REPRO_EXIT_UNTRUSTED_CAPSULE};
use crate::pointers::shell_quote_arg;
use anyhow::{Context, Result};
use clap::Args;
use rewind_core::bazel_wrap::{
    derive_bazel_testlogs_capsule_path, BazelCapsuleV1, BazelTargetKind, BazelTestEnv,
    SecretScrubber, BAZEL_CAPSULE_FILENAME, BAZEL_CAPSULE_SCHEMA_VERSION,
};
use rewind_core::capsule::trust::{
    CapsuleTrustReport, TrustAction, TrustDecision, TRUST_MODE_DEFAULT,
};
use rewind_core::repro::{ReproReport, ReproStageRecord, ReproVerdict, REPRO_SCHEMA_VERSION};
use rewind_core::runner::{ChildKillGuard, WaitOutcome};
use rewind_core::schema::{ExpectedSignature, StrategyKind};
use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

/// Stage A: reruns at the recorded seed.
const RECORDED_SEED_RUNS: usize = 3;
/// Stage B: at most this many other seeds (`min(--seeds, 8)`).
const MAX_SWEEP_SEEDS: u64 = 8;
const DEFAULT_BAZEL_TIMEOUT_SECS: u64 = 600;
/// Upper bound (30 days) for `--bazel-timeout-secs` so `Instant::now() + timeout` cannot overflow.
pub(crate) const MAX_BAZEL_TIMEOUT_SECS: u64 = 86_400 * 30;
const DEFAULT_STRATEGY: &str = "pct";
const WORKSPACE_MARKERS: &[&str] = &["MODULE.bazel", "WORKSPACE", "WORKSPACE.bazel"];
const STDERR_TAIL_LINES: usize = 15;
const STDERR_TAIL_BYTES: usize = 64 * 1024;
const LABEL_MAX_BYTES: usize = 1024;

/// `rewind repro` flags that only apply to `rewind-bazel-capsule.json` capsules.
#[derive(Clone, Debug, Args)]
pub struct BazelReplayArgs {
    /// `bazel` executable used to replay a `rewind-bazel-capsule.json` (default: `bazel`, then
    /// `bazelisk`, found on PATH). Never taken from the capsule.
    #[arg(long = "bazel", value_name = "PATH")]
    pub bazel: Option<PathBuf>,

    /// Wall-clock limit in seconds for each `bazel test` run when replaying a Bazel capsule; on
    /// expiry the run's process group is killed and the verdict is inconclusive (`bazel_timeout`).
    #[arg(
        long = "bazel-timeout-secs",
        default_value_t = DEFAULT_BAZEL_TIMEOUT_SECS,
        value_name = "SECS",
        value_parser = clap::value_parser!(u64).range(1..=MAX_BAZEL_TIMEOUT_SECS)
    )]
    pub bazel_timeout_secs: u64,
}

impl Default for BazelReplayArgs {
    fn default() -> Self {
        Self {
            bazel: None,
            bazel_timeout_secs: DEFAULT_BAZEL_TIMEOUT_SECS,
        }
    }
}

/// Validate a Bazel label against a deliberately narrow grammar: optional `@repo` / `@@repo`,
/// `//`, package segments of `[A-Za-z0-9._+=@~-]`, `:`, and a target name of `[A-Za-z0-9/._+=@~-]`
/// without empty, `.` or `..` segments. The error names the rejected character class.
pub(crate) fn validate_bazel_label(label: &str) -> std::result::Result<(), String> {
    if label.is_empty() {
        return Err("empty label".to_string());
    }
    if label.len() > LABEL_MAX_BYTES {
        return Err(format!("label longer than {LABEL_MAX_BYTES} bytes"));
    }
    if let Some(c) = label.chars().find(|c| c.is_control()) {
        return Err(format!("control character {c:?}"));
    }
    if label.chars().any(char::is_whitespace) {
        return Err("whitespace".to_string());
    }
    if let Some(c) = label.chars().find(|c| matches!(c, '\'' | '"' | '`')) {
        return Err(format!("quote character {c}"));
    }
    if let Some(c) = label.chars().find(|c| {
        matches!(
            c,
            ';' | '&' | '|' | '$' | '<' | '>' | '(' | ')' | '{' | '}' | '[' | ']' | '*' | '?' | '!'
                | '\\' | '#' | '%' | ','
        )
    }) {
        return Err(format!("shell metacharacter {c}"));
    }
    if label.starts_with('-') {
        return Err("leading '-' (would be read as a flag)".to_string());
    }
    let rest = if let Some(after_at) = label.strip_prefix("@@").or_else(|| label.strip_prefix('@')) {
        let (repo, rest) = after_at
            .split_once("//")
            .ok_or_else(|| "repository name without '//'".to_string())?;
        if let Some(c) = repo
            .chars()
            .find(|c| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '+' | '~' | '-')))
        {
            return Err(format!(
                "character {c:?} outside [A-Za-z0-9._+~-] in the repository name"
            ));
        }
        rest
    } else {
        label
            .strip_prefix("//")
            .ok_or_else(|| "label does not start with '//' or '@repo//'".to_string())?
    };
    let (pkg, name) = rest
        .split_once(':')
        .ok_or_else(|| "no ':' before the target name".to_string())?;
    if !pkg.is_empty() {
        for seg in pkg.split('/') {
            check_label_segment(seg, "package")?;
        }
    }
    if name.is_empty() {
        return Err("empty target name".to_string());
    }
    for seg in name.split('/') {
        check_label_segment(seg, "target name")?;
    }
    Ok(())
}

fn check_label_segment(seg: &str, what: &str) -> std::result::Result<(), String> {
    if seg.is_empty() {
        return Err(format!("empty {what} segment (leading, trailing or doubled '/')"));
    }
    if seg == "." || seg == ".." {
        return Err(format!("'{seg}' segment in the {what}"));
    }
    if let Some(c) = seg
        .chars()
        .find(|c| !(c.is_ascii_alphanumeric() || "._+=@~-".contains(*c)))
    {
        return Err(format!("character {c:?} outside [A-Za-z0-9._+=@~-] in the {what}"));
    }
    Ok(())
}

/// Canonical name of a strategy the JVM agent's `-Drewind.strategy` understands, from the
/// `StrategyKind` set (`replay`/`fork` are run modes, not agent strategies). `bazel-wrap` itself
/// accepts any string, so this is the only gate.
pub(crate) fn known_strategy(raw: &str) -> Option<String> {
    let kind: StrategyKind =
        serde_json::from_value(serde_json::Value::String(raw.to_string())).ok()?;
    match kind {
        StrategyKind::Replay | StrategyKind::Fork => None,
        k => Some(k.to_string()),
    }
}

fn runtime_name(kind: BazelTargetKind) -> &'static str {
    match kind {
        BazelTargetKind::Jvm => "jvm",
        BazelTargetKind::Python => "python",
        BazelTargetKind::Unknown => "unknown",
    }
}

/// Capsule text shown to a person: control characters replaced, bounded length.
fn printable(s: &str) -> String {
    let mut out: String = s
        .chars()
        .take(200)
        .map(|c| if c.is_control() { '?' } else { c })
        .collect();
    if s.chars().count() > 200 {
        out.push_str("...");
    }
    out
}

/// First exception-like type named in an excerpt (`pkg.FooError: ...`, pytest `E   FooError`).
pub(crate) fn excerpt_exception_type(text: &str) -> Option<String> {
    for line in text.lines() {
        let mut l = line.trim();
        if let Some(rest) = l.strip_prefix("Exception in thread ") {
            l = rest.split_once("\" ").map(|(_, r)| r).unwrap_or(rest);
        }
        for prefix in ["Caused by: ", "E "] {
            if let Some(rest) = l.strip_prefix(prefix) {
                l = rest.trim_start();
            }
        }
        let head = l
            .split(|c: char| c == ':' || c.is_whitespace())
            .next()
            .unwrap_or("");
        let last = head.rsplit('.').next().unwrap_or("");
        let looks_like_type = head
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && head
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '$' | '.'))
            && ["Exception", "Error", "Failure"]
                .iter()
                .any(|s| last.ends_with(s));
        if looks_like_type {
            return Some(head.to_string());
        }
    }
    None
}

fn capsule_exception_type(cap: &BazelCapsuleV1) -> Option<String> {
    excerpt_exception_type(&cap.stderr_excerpt).or_else(|| excerpt_exception_type(&cap.stdout_excerpt))
}

/// Everything the replay takes from this machine (never from the capsule).
#[derive(Clone, Debug)]
pub(crate) struct LocalInputs {
    /// `--dir`, canonicalized.
    pub workspace: PathBuf,
    /// Bazel executable and where it came from.
    pub bazel: std::result::Result<(PathBuf, String), String>,
    /// This rewind binary (absolute).
    pub wrapper: std::result::Result<PathBuf, String>,
    /// Agent jar for JVM (and, when resolvable, unknown-runtime) capsules.
    pub agent_jar: std::result::Result<Option<PathBuf>, String>,
}

fn is_executable_file(p: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(p)
            .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        p.is_file()
    }
}

fn resolve_bazel(explicit: Option<&Path>) -> std::result::Result<(PathBuf, String), String> {
    if let Some(p) = explicit {
        if !p.is_file() {
            return Err(format!("--bazel {} is not a file", p.display()));
        }
        let abs = p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
        return Ok((abs, "--bazel".to_string()));
    }
    let path = env::var_os("PATH").unwrap_or_default();
    for name in ["bazel", "bazelisk"] {
        // Relative PATH entries are skipped: they would resolve against the workspace.
        for dir in env::split_paths(&path).filter(|d| d.is_absolute()) {
            let candidate = dir.join(name);
            if is_executable_file(&candidate) {
                return Ok((candidate, format!("`{name}` found on PATH")));
            }
        }
    }
    Err("neither `bazel` nor `bazelisk` is on PATH".to_string())
}

fn resolve_local(args: &ReproArgs, runtime: BazelTargetKind) -> LocalInputs {
    let workspace = args.dir.canonicalize().unwrap_or_else(|_| args.dir.clone());
    let wrapper = env::current_exe()
        .and_then(|p| p.canonicalize())
        .map_err(|e| format!("cannot locate this rewind binary: {e}"));
    let find_jar = || {
        rewindjvm_cli::agent::find_agent_jar(args.agent_jar.as_deref(), &workspace)
            .map_err(|e| format!("{e:#}"))
    };
    let agent_jar = match runtime {
        BazelTargetKind::Python => Ok(None),
        BazelTargetKind::Jvm => find_jar().map(Some),
        BazelTargetKind::Unknown => Ok(find_jar().ok()),
    };
    LocalInputs {
        workspace,
        bazel: resolve_bazel(args.bazel_replay.bazel.as_deref()),
        wrapper,
        agent_jar,
    }
}

/// Why a Bazel capsule cannot be replayed here (diagnosis-only report).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Missing {
    Target(String),
    RecordedPass,
    RecordedRefusal(String),
    Workspace(PathBuf),
    Bazel(String),
    AgentJar(String),
    Unquotable(String),
}

impl Missing {
    fn reason(&self) -> String {
        match self {
            Missing::Target(why) => format!("diagnosis_only: missing target: {why}"),
            Missing::RecordedPass => "diagnosis_only: nothing to reproduce: the capsule records a passing run (exitCode 0)".to_string(),
            Missing::RecordedRefusal(r) => format!(
                "diagnosis_only: nothing to reproduce: the capsule records a run bazel-wrap refused (the test ran outside the Rewind scheduler), not a test failure: {r}"
            ),
            Missing::Workspace(dir) => format!(
                "diagnosis_only: missing workspace: --dir {} is not a Bazel workspace root (no MODULE.bazel, WORKSPACE or WORKSPACE.bazel)",
                dir.display()
            ),
            Missing::Bazel(why) => format!("diagnosis_only: missing bazel: {why}; pass --bazel <PATH>"),
            Missing::AgentJar(why) => format!(
                "diagnosis_only: missing agent jar: no rewind-agent-all.jar for this JVM target ({why}); pass --agent-jar <PATH>"
            ),
            Missing::Unquotable(why) => format!("diagnosis_only: unquotable path: {why}"),
        }
    }
}

/// The replay command, built only from validated capsule values and local inputs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BazelReplayPlan {
    pub workspace: PathBuf,
    pub label: String,
    pub seed: u64,
    pub strategy: String,
    pub runtime: BazelTargetKind,
    pub bazel: PathBuf,
    pub wrapper: PathBuf,
    pub agent_jar: Option<PathBuf>,
    pub recorded_exit_code: i32,
    /// Exception type in the recorded excerpts (`None`: only exit codes are compared).
    pub recorded_signature: Option<String>,
    /// Effective failure signature (CLI override when provided, else synthesized from capsule).
    pub expected_signature: Option<ExpectedSignature>,
    wrapper_quoted: String,
    agent_jar_quoted: Option<String>,
}

/// Quote one `--run_under` component; Bazel splits that flag's value with shell-like rules.
fn quote_run_under_path(p: &Path, what: &str) -> std::result::Result<String, String> {
    let s = p
        .to_str()
        .ok_or_else(|| format!("the {what} path {} is not valid UTF-8", p.display()))?;
    if s.contains('\'') || s.chars().any(char::is_control) {
        return Err(format!(
            "the {what} path {} contains a single quote or a control character, which cannot be quoted safely inside --run_under",
            printable(s)
        ));
    }
    Ok(shell_quote_arg(s))
}

impl BazelReplayPlan {
    /// Value of `--run_under` (one Bazel flag value, tokenized by Bazel).
    pub fn run_under(&self, seed: u64) -> String {
        let mut words = vec![
            self.wrapper_quoted.clone(),
            "bazel-wrap".to_string(),
            "--seed".to_string(),
            seed.to_string(),
            "--strategy".to_string(),
            self.strategy.clone(),
        ];
        match self.runtime {
            BazelTargetKind::Jvm | BazelTargetKind::Python => {
                words.push("--runtime".to_string());
                words.push(runtime_name(self.runtime).to_string());
            }
            BazelTargetKind::Unknown => {}
        }
        if let Some(ref jar) = self.agent_jar_quoted {
            words.push("--agent-jar".to_string());
            words.push(jar.clone());
        }
        words.extend(
            ["--always-emit-report", "--capture-output", "--"]
                .iter()
                .map(|s| s.to_string()),
        );
        words.join(" ")
    }

    /// Bazel argv (without the executable). The label comes last, after `--`.
    pub fn bazel_args(&self, seed: u64, extra: &[&str]) -> Vec<String> {
        let mut args = vec![
            "test".to_string(),
            format!("--run_under={}", self.run_under(seed)),
            "--nocache_test_results".to_string(),
            "--nozip_undeclared_test_outputs".to_string(),
            "--test_output=errors".to_string(),
        ];
        args.extend(extra.iter().map(|s| s.to_string()));
        args.push("--".to_string());
        args.push(self.label.clone());
        args
    }

    /// The same command for a person's shell (run from the workspace root).
    pub fn shell_command(&self, seed: u64, extra: &[&str]) -> String {
        let mut words = vec![shell_quote_arg(&self.bazel.to_string_lossy())];
        words.extend(self.bazel_args(seed, extra).iter().map(|a| shell_quote_arg(a)));
        let cmd = words.join(" ");
        let here = env::current_dir().ok().and_then(|d| d.canonicalize().ok());
        if here.as_deref() == Some(self.workspace.as_path()) {
            cmd
        } else {
            format!("cd {} && {cmd}", shell_quote_arg(&self.workspace.to_string_lossy()))
        }
    }

    fn signature_note(&self) -> String {
        match (&self.expected_signature, &self.recorded_signature) {
            (Some(sig), Some(rec))
                if sig.exception_type.as_deref() == Some(rec.as_str())
                    && sig.stack_contains.is_empty()
                    && sig.assertion_contains.is_empty()
                    && sig.rpc_status.is_none()
                    && sig.rpc_method.is_none() =>
            {
                format!(
                    "failure signature compared: exception type {rec} plus exit code {}",
                    self.recorded_exit_code
                )
            }
            (Some(sig), _) => format!(
                "failure signature compared: {} plus exit code {}",
                sig.describe(),
                self.recorded_exit_code
            ),
            (None, Some(rec)) => format!(
                "failure signature compared: exception type {rec} plus exit code {}",
                self.recorded_exit_code
            ),
            (None, None) => format!(
                "the recorded capsule has no failure excerpt with an exception type (bazel-wrap --capture-output was off or the output named none): only exit codes were compared (recorded exit {})",
                self.recorded_exit_code
            ),
        }
    }
}

fn decide(
    trust: &mut CapsuleTrustReport,
    field: &str,
    value: String,
    action: TrustAction,
    replacement: Option<String>,
    reason: &str,
) {
    trust.decisions.push(TrustDecision {
        field: field.to_string(),
        value,
        action,
        replacement,
        reason: reason.to_string(),
    });
}

/// Build the replay plan from validated capsule values and local inputs (no process, no I/O
/// besides checking the workspace marker files). Every element is recorded in the trust report.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn build_plan(
    cap: &BazelCapsuleV1,
    local: &LocalInputs,
    trust_capsule_flag: bool,
) -> (std::result::Result<BazelReplayPlan, Missing>, CapsuleTrustReport) {
    build_plan_with_signature(cap, local, trust_capsule_flag, None)
}

pub(crate) fn build_plan_with_signature(
    cap: &BazelCapsuleV1,
    local: &LocalInputs,
    trust_capsule_flag: bool,
    cli_expected_sig: Option<&ExpectedSignature>,
) -> (std::result::Result<BazelReplayPlan, Missing>, CapsuleTrustReport) {
    let mut trust = CapsuleTrustReport {
        mode: TRUST_MODE_DEFAULT.to_string(),
        workspace_root: local.workspace.display().to_string(),
        ..Default::default()
    };
    let t = &mut trust;

    // Capsule values: only label, seed, strategy and runtime shape the command.
    let label = match cap.test_target.as_deref() {
        None => {
            decide(t, "testTarget", "(not recorded)".into(), TrustAction::Dropped, None, "the capsule records no test label");
            Err(Missing::Target("the capsule records no testTarget".to_string()))
        }
        Some(raw) => match validate_bazel_label(raw) {
            Ok(()) => {
                decide(t, "testTarget", raw.to_string(), TrustAction::Accepted, None,
                    "validated against the strict label grammar; passed to bazel after `--`");
                Ok(raw.to_string())
            }
            Err(why) => {
                decide(t, "testTarget", printable(raw), TrustAction::Blocked, None, &format!("rejected label: {why}"));
                t.blocked.push(format!("testTarget rejected: {why}"));
                Err(Missing::Target(format!(
                    "capsule testTarget {} rejected: {why}",
                    printable(raw)
                )))
            }
        },
    };
    decide(t, "seed", cap.seed.to_string(), TrustAction::Accepted, None, "u64 seed passed to bazel-wrap --seed");
    let strategy = match known_strategy(&cap.strategy) {
        Some(s) if s == cap.strategy => {
            decide(t, "strategy", s.clone(), TrustAction::Accepted, None, "known strategy passed to bazel-wrap --strategy");
            s
        }
        Some(s) => {
            decide(t, "strategy", printable(&cap.strategy), TrustAction::Replaced, Some(s.clone()), "normalized to the canonical strategy name");
            s
        }
        None => {
            decide(t, "strategy", printable(&cap.strategy), TrustAction::Replaced, Some(DEFAULT_STRATEGY.to_string()),
                "not a known scheduling strategy; replaced by the default");
            DEFAULT_STRATEGY.to_string()
        }
    };
    decide(t, "runtime", runtime_name(cap.runtime).to_string(), TrustAction::Accepted, None, "selects bazel-wrap --runtime (unknown: auto-detect)");
    decide(t, "exitCode", cap.exit_code.to_string(), TrustAction::Accepted, None, "evidence only: compared with each replayed run");
    decide(t, "stdoutExcerpt/stderrExcerpt", "(not shown)".into(), TrustAction::Accepted, None, "evidence only: failure signature");
    let never_run = "never executed: the replay builds its own bazel command";
    decide(t, "program", "(not shown)".into(), TrustAction::Dropped, None, never_run);
    decide(t, "args", format!("({} recorded, not shown)", cap.args.len()), TrustAction::Dropped, None, never_run);
    decide(t, "injectedArgs", format!("({} recorded, not shown)", cap.injected_args.len()), TrustAction::Dropped, None, never_run);
    decide(t, "env", format!("({} recorded keys, not shown)", cap.env_keys.len().max(cap.redacted_env.len())), TrustAction::Dropped, None, never_run);
    decide(t, "reproduceCommand", "(not shown)".into(), TrustAction::Dropped, None, never_run);
    if trust_capsule_flag {
        decide(t, "trustCapsule", "--trust-capsule".into(), TrustAction::Dropped, None,
            "no effect on Bazel capsules: nothing recorded in them is ever executed");
    }

    let label = match label {
        Ok(l) => l,
        Err(m) => return (Err(m), trust),
    };
    if let Some(ref refusal) = cap.refusal {
        return (Err(Missing::RecordedRefusal(printable(refusal))), trust);
    }
    if cap.exit_code == 0 {
        return (Err(Missing::RecordedPass), trust);
    }

    // Local values.
    let ws = &local.workspace;
    decide(t, "local.workspace", ws.display().to_string(), TrustAction::Accepted, None, "from this machine: --dir");
    if !WORKSPACE_MARKERS.iter().any(|m| ws.join(m).is_file()) {
        return (Err(Missing::Workspace(ws.clone())), trust);
    }
    let bazel = match local.bazel {
        Ok((ref p, ref how)) => {
            decide(t, "local.bazel", p.display().to_string(), TrustAction::Accepted, None, &format!("from this machine: {how}"));
            p.clone()
        }
        Err(ref why) => return (Err(Missing::Bazel(why.clone())), trust),
    };
    let wrapper = match local.wrapper {
        Ok(ref p) => p.clone(),
        Err(ref why) => return (Err(Missing::Unquotable(why.clone())), trust),
    };
    let wrapper_quoted = match quote_run_under_path(&wrapper, "rewind wrapper") {
        Ok(q) => q,
        Err(why) => return (Err(Missing::Unquotable(why)), trust),
    };
    decide(t, "local.wrapper", wrapper.display().to_string(), TrustAction::Accepted, None,
        "from this machine: this rewind binary, run by bazel as --run_under");
    let agent_jar = match (&local.agent_jar, cap.runtime) {
        (Ok(Some(jar)), BazelTargetKind::Jvm | BazelTargetKind::Unknown) => Some(jar.clone()),
        (Err(why), BazelTargetKind::Jvm) => return (Err(Missing::AgentJar(why.clone())), trust),
        _ => None,
    };
    let agent_jar_quoted = match agent_jar {
        Some(ref jar) => match quote_run_under_path(jar, "agent jar") {
            Ok(q) => {
                decide(t, "local.agentJar", jar.display().to_string(), TrustAction::Accepted, None,
                    "from this machine: passed as bazel-wrap --agent-jar (the sandbox cannot rely on extracting the embedded jar)");
                Some(q)
            }
            Err(why) => return (Err(Missing::Unquotable(why)), trust),
        },
        None => None,
    };

    let cli_sig = cli_expected_sig.filter(|s| !s.is_empty()).cloned();
    let capsule_exc = capsule_exception_type(cap);
    let recorded_signature = match cli_sig {
        Some(ref sig) => sig
            .exception_type
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        None => capsule_exc.clone(),
    };
    let expected_signature = cli_sig.or_else(|| {
        capsule_exc.map(|t| ExpectedSignature {
            exception_type: Some(t),
            ..Default::default()
        })
    });
    let plan = BazelReplayPlan {
        workspace: ws.clone(),
        label,
        seed: cap.seed,
        strategy,
        runtime: cap.runtime,
        bazel,
        wrapper,
        agent_jar,
        recorded_exit_code: cap.exit_code,
        recorded_signature,
        expected_signature,
        wrapper_quoted,
        agent_jar_quoted,
    };
    (Ok(plan), trust)
}

/// How one `bazel test` invocation ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BazelExit {
    Code(i32),
    Signal,
    TimedOut,
    SpawnFailed(String),
}

impl BazelExit {
    fn describe(&self) -> String {
        match self {
            BazelExit::Code(c) => format!("exit {c}"),
            BazelExit::Signal => "killed by a signal".to_string(),
            BazelExit::TimedOut => "timed out".to_string(),
            BazelExit::SpawnFailed(e) => format!("not started: {e}"),
        }
    }
}

/// What one replayed run says about the recorded failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RunOutcome {
    /// Failed with the recorded exit code (and signature, when both sides have one).
    Fail,
    FailedDifferently(String),
    Pass,
    /// bazel-wrap refused a passing run: the test ran outside the Rewind scheduler.
    Refused(String),
    BazelError { summary: String, tail: String },
    MissingEvidence(String),
    Timeout,
}

impl RunOutcome {
    /// Outcomes that end the replay: no later run can make the evidence trustworthy.
    fn stops_replay(&self) -> bool {
        matches!(
            self,
            RunOutcome::Refused(_)
                | RunOutcome::BazelError { .. }
                | RunOutcome::MissingEvidence(_)
                | RunOutcome::Timeout
        )
    }

    fn describe(&self, recorded_exit: i32) -> String {
        match self {
            RunOutcome::Fail => format!("failed as recorded (exit {recorded_exit})"),
            RunOutcome::FailedDifferently(why) => format!("failed differently ({why})"),
            RunOutcome::Pass => "passed".to_string(),
            RunOutcome::Refused(why) => format!("refused by bazel-wrap ({why})"),
            RunOutcome::BazelError { summary, tail } => {
                if tail.is_empty() {
                    format!("bazel error ({summary})")
                } else {
                    format!("bazel error ({summary}); bazel stderr tail: {tail}")
                }
            }
            RunOutcome::MissingEvidence(why) => format!("no usable evidence ({why})"),
            RunOutcome::Timeout => "timed out".to_string(),
        }
    }
}

/// A capsule the wrapper wrote during this run.
#[derive(Clone, Debug)]
pub(crate) struct FreshCapsule {
    pub path: PathBuf,
    pub cap: BazelCapsuleV1,
    /// `instrumentation.schedulerActivation` when the wrapper records it.
    pub activation: Option<String>,
}

fn read_fresh_capsule(path: &Path) -> std::result::Result<FreshCapsule, String> {
    let raw = fs::read_to_string(path).map_err(|e| e.to_string())?;
    let val: serde_json::Value = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
    if val.get("schemaVersion").and_then(|v| v.as_str()) != Some(BAZEL_CAPSULE_SCHEMA_VERSION) {
        return Err(format!("not a {BAZEL_CAPSULE_SCHEMA_VERSION} document"));
    }
    let activation = val
        .pointer("/instrumentation/schedulerActivation")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let cap: BazelCapsuleV1 = serde_json::from_value(val).map_err(|e| e.to_string())?;
    Ok(FreshCapsule {
        path: path.to_path_buf(),
        cap,
        activation,
    })
}

fn bazel_exception_matches(got: &str, want: &str) -> bool {
    if got == want || got.eq_ignore_ascii_case(want) {
        return true;
    }
    if !want.contains('.') {
        return got
            .rsplit('.')
            .next()
            .is_some_and(|seg| seg.eq_ignore_ascii_case(want));
    }
    false
}

fn bazel_signature_mismatch(plan: &BazelReplayPlan, cap: &BazelCapsuleV1) -> Option<String> {
    let want_exc = plan
        .expected_signature
        .as_ref()
        .and_then(|s| s.exception_type.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(plan.recorded_signature.as_deref());

    if let Some(want) = want_exc {
        match capsule_exception_type(cap) {
            Some(got) if bazel_exception_matches(&got, want) => {}
            Some(got) => {
                return Some(format!("{got} instead of the recorded {want}"));
            }
            None => {
                return Some(format!(
                    "no identifiable exception in failure excerpts (expected {want})"
                ));
            }
        }
    }

    if let Some(sig) = plan.expected_signature.as_ref().filter(|s| !s.is_empty()) {
        let lower_excerpts = format!("{}\n{}", cap.stdout_excerpt, cap.stderr_excerpt).to_ascii_lowercase();
        for item in &sig.stack_contains {
            let needle = item.trim().to_ascii_lowercase();
            if !needle.is_empty() && !lower_excerpts.contains(&needle) {
                return Some(format!("failure excerpts missing stack signature '{item}'"));
            }
        }
        for item in &sig.assertion_contains {
            let needle = item.trim().to_ascii_lowercase();
            if !needle.is_empty() && !lower_excerpts.contains(&needle) {
                return Some(format!(
                    "failure excerpts missing assertion signature '{item}'"
                ));
            }
        }
        if let Some(st) = sig
            .rpc_status
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if !lower_excerpts.contains(&st.to_ascii_lowercase()) {
                return Some(format!("failure excerpts missing rpc_status '{st}'"));
            }
        }
        if let Some(m) = sig
            .rpc_method
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if !lower_excerpts.contains(&m.to_ascii_lowercase()) {
                return Some(format!("failure excerpts missing rpc_method '{m}'"));
            }
        }
    }

    None
}

/// Classify one run from Bazel's exit and the fresh capsules (pure).
pub(crate) fn classify_run(
    plan: &BazelReplayPlan,
    seed: u64,
    exit: &BazelExit,
    capsules: &[FreshCapsule],
    stderr_tail: &str,
    testlogs_dir: &str,
) -> RunOutcome {
    let code = match exit {
        BazelExit::TimedOut => return RunOutcome::Timeout,
        BazelExit::Signal => {
            return RunOutcome::BazelError {
                summary: format!("bazel was killed by a signal at seed {seed}"),
                tail: stderr_tail.to_string(),
            }
        }
        BazelExit::SpawnFailed(e) => {
            return RunOutcome::BazelError {
                summary: format!("bazel could not be started: {e}"),
                tail: String::new(),
            }
        }
        BazelExit::Code(c) if *c != 0 && *c != 3 => {
            return RunOutcome::BazelError {
                summary: format!(
                    "exit {c} at seed {seed} (a build or infrastructure failure, not a test result)"
                ),
                tail: stderr_tail.to_string(),
            }
        }
        BazelExit::Code(c) => *c,
    };
    if capsules.is_empty() {
        return RunOutcome::MissingEvidence(format!(
            "bazel exited {code} but no fresh {BAZEL_CAPSULE_FILENAME} was found under {testlogs_dir}: the wrapper did not run, or bazel put its outputs elsewhere"
        ));
    }
    if let Some(f) = capsules.iter().find(|f| f.cap.seed != seed) {
        return RunOutcome::MissingEvidence(format!(
            "{} records seed {} but this run used seed {seed}",
            f.path.display(),
            f.cap.seed
        ));
    }
    let failing: Vec<&FreshCapsule> = capsules
        .iter()
        .filter(|f| f.cap.exit_code != 0 && f.cap.refusal.is_none())
        .collect();
    let refusal = capsules.iter().find_map(|f| f.cap.refusal.as_deref());
    if code == 0 {
        if failing.is_empty() && refusal.is_none() {
            return RunOutcome::Pass;
        }
        return RunOutcome::MissingEvidence(
            "bazel reported success but a fresh capsule records a failing or refused run".to_string(),
        );
    }
    if failing.is_empty() {
        return match refusal {
            Some(r) => RunOutcome::Refused(printable(r)),
            None => RunOutcome::MissingEvidence(
                "bazel reported a test failure but every fresh capsule records exit 0".to_string(),
            ),
        };
    }
    let mut first_difference = None;
    for f in &failing {
        let difference = if f.cap.exit_code != plan.recorded_exit_code {
            Some(format!(
                "exit {} instead of the recorded {}",
                f.cap.exit_code, plan.recorded_exit_code
            ))
        } else {
            bazel_signature_mismatch(plan, &f.cap)
        };
        match difference {
            None => return RunOutcome::Fail,
            Some(d) => {
                first_difference.get_or_insert(d);
            }
        }
    }
    RunOutcome::FailedDifferently(first_difference.unwrap_or_default())
}

/// One replayed run with its evidence.
#[derive(Clone, Debug)]
pub(crate) struct RunEvidence {
    pub seed: u64,
    pub exit: BazelExit,
    pub outcome: RunOutcome,
    pub activation_confirmed: bool,
    pub activation_state: Option<String>,
    pub evidence: Vec<PathBuf>,
}

impl RunEvidence {
    fn describe_unconfirmed_activation(&self) -> String {
        match self.activation_state.as_deref() {
            Some("missing") | None => "missing instrumentation.schedulerActivation".to_string(),
            Some(other) => format!("instrumentation.schedulerActivation={other}"),
        }
    }

    fn describe(&self, recorded_exit: i32) -> String {
        let evidence = if self.evidence.is_empty() {
            String::new()
        } else {
            format!(
                ", evidence {}",
                self.evidence
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        format!(
            "seed {}: {} [bazel {}{evidence}]",
            self.seed,
            self.outcome.describe(recorded_exit),
            self.exit.describe()
        )
    }
}

fn testlogs_target_dir(workspace: &Path, label: &str) -> Option<PathBuf> {
    let rel = derive_bazel_testlogs_capsule_path(Some(label))?;
    Some(workspace.join(rel).parent()?.parent()?.to_path_buf())
}

/// `<target dir>/test.outputs/<capsule>` plus the same under `shard_*` / `run_*` directories
/// (two levels; symlinked directories are not followed).
fn capsule_candidates(target_dir: &Path) -> Vec<PathBuf> {
    fn collect(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
        let candidate = dir.join("test.outputs").join(BAZEL_CAPSULE_FILENAME);
        if candidate.is_file() {
            out.push(candidate);
        }
        if depth >= 2 {
            return;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        let mut subdirs: Vec<PathBuf> = entries
            .flatten()
            .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
            .filter(|e| {
                let name = e.file_name();
                let name = name.to_string_lossy();
                name.starts_with("shard_") || name.starts_with("run_")
            })
            .map(|e| e.path())
            .collect();
        subdirs.sort();
        for sub in subdirs {
            collect(&sub, depth + 1, out);
        }
    }
    let mut out = Vec::new();
    collect(target_dir, 0, &mut out);
    out
}

fn ambient_scrubber() -> SecretScrubber {
    let env = BazelTestEnv::from_env();
    SecretScrubber::new(
        env.sensitive_env
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str())),
    )
}

/// Last lines of Bazel's stderr, scrubbed, on one line.
fn stderr_tail(path: &Path, scrubber: &SecretScrubber) -> String {
    let Ok(bytes) = fs::read(path) else {
        return String::new();
    };
    let start = bytes.len().saturating_sub(STDERR_TAIL_BYTES);
    let text = String::from_utf8_lossy(&bytes[start..]);
    let text = scrubber.scrub_excerpt(&text);
    let lines: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let tail = &lines[lines.len().saturating_sub(STDERR_TAIL_LINES)..];
    printable_tail(&tail.join(" | "))
}

fn printable_tail(s: &str) -> String {
    s.chars().map(|c| if c.is_control() { '?' } else { c }).collect()
}

/// Private scratch directory for Bazel's stdout/stderr, removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn create() -> Result<Self> {
        let base = env::temp_dir();
        for attempt in 0..16u32 {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default();
            let dir = base.join(format!(
                "rewind-bazel-repro-{}-{nanos}-{attempt}",
                std::process::id()
            ));
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            match builder.create(&dir) {
                Ok(()) => return Ok(Self(dir)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(e).with_context(|| format!("failed to create {}", dir.display()))
                }
            }
        }
        anyhow::bail!("failed to create a private scratch directory under {}", base.display())
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn spawn_and_wait(
    plan: &BazelReplayPlan,
    seed: u64,
    timeout: Duration,
    stdout_path: &Path,
    stderr_path: &Path,
) -> BazelExit {
    let files = fs::File::create(stdout_path).and_then(|o| Ok((o, fs::File::create(stderr_path)?)));
    let (out, err) = match files {
        Ok(f) => f,
        Err(e) => return BazelExit::SpawnFailed(format!("cannot create bazel log files: {e}")),
    };
    let mut cmd = Command::new(&plan.bazel);
    cmd.args(plan.bazel_args(seed, &[]))
        .current_dir(&plan.workspace)
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err);
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return BazelExit::SpawnFailed(e.to_string()),
    };
    // On expiry the whole process group is killed (the Bazel client and anything it started).
    let mut guard = ChildKillGuard::from_group_leader(child);
    let wait = guard.wait_with_timeout(timeout);
    drop(guard);
    match wait {
        Ok(WaitOutcome::Exited(status)) => status.code().map(BazelExit::Code).unwrap_or(BazelExit::Signal),
        Ok(WaitOutcome::TimedOut) => BazelExit::TimedOut,
        Err(e) => BazelExit::SpawnFailed(format!("{e:#}")),
    }
}

/// Run `bazel test` once at `seed` and collect its evidence.
fn run_once(
    plan: &BazelReplayPlan,
    seed: u64,
    timeout: Duration,
    scratch: &Path,
    scrubber: &SecretScrubber,
) -> Result<RunEvidence> {
    let target_dir = testlogs_target_dir(&plan.workspace, &plan.label);
    // A capsule left by an earlier run must never vouch for this one.
    if let Some(ref dir) = target_dir {
        for stale in capsule_candidates(dir) {
            fs::remove_file(&stale)
                .with_context(|| format!("failed to remove stale capsule {}", stale.display()))?;
        }
    }
    let stdout_path = scratch.join("bazel.stdout");
    let stderr_path = scratch.join("bazel.stderr");
    let exit = spawn_and_wait(plan, seed, timeout, &stdout_path, &stderr_path);
    let tail = stderr_tail(&stderr_path, scrubber);
    let mut capsules = Vec::new();
    let mut unreadable = Vec::new();
    if let Some(ref dir) = target_dir {
        for path in capsule_candidates(dir) {
            match read_fresh_capsule(&path) {
                Ok(f) => capsules.push(f),
                Err(e) => unreadable.push(format!("{}: {e}", path.display())),
            }
        }
    }
    let testlogs = target_dir
        .as_deref()
        .map(|d| d.display().to_string())
        .unwrap_or_else(|| "bazel-testlogs".to_string());
    let outcome = if !unreadable.is_empty() && matches!(exit, BazelExit::Code(0) | BazelExit::Code(3)) {
        RunOutcome::MissingEvidence(format!("unreadable capsule(s): {}", unreadable.join("; ")))
    } else {
        classify_run(plan, seed, &exit, &capsules, &tail, &testlogs)
    };
    let activation_confirmed = !capsules.is_empty()
        && capsules
            .iter()
            .all(|f| f.activation.as_deref() == Some("confirmed"));
    let activation_state = if activation_confirmed {
        Some("confirmed".to_string())
    } else if capsules.is_empty() {
        None
    } else {
        Some(
            capsules
                .iter()
                .find_map(|f| {
                    (f.activation.as_deref() != Some("confirmed"))
                        .then(|| f.activation.clone().unwrap_or_else(|| "missing".to_string()))
                })
                .unwrap_or_else(|| "missing".to_string()),
        )
    };
    Ok(RunEvidence {
        seed,
        exit,
        activation_confirmed,
        activation_state,
        evidence: capsules.into_iter().map(|f| f.path).collect(),
        outcome,
    })
}

/// Verdict, stages and pointers of a replay.
#[derive(Clone, Debug)]
pub(crate) struct ReplayResult {
    pub verdict: ReproVerdict,
    pub stages: Vec<ReproStageRecord>,
    pub next: Vec<String>,
    pub matched: usize,
    pub unmatched: usize,
}

fn stage(stage: u8, name: &str, status: &str, detail: String) -> ReproStageRecord {
    ReproStageRecord {
        stage,
        name: name.to_string(),
        status: status.to_string(),
        detail,
    }
}

fn join_seeds(seeds: &[u64]) -> String {
    seeds
        .iter()
        .map(u64::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

fn stop_reason(ev: &RunEvidence) -> String {
    match ev.outcome {
        RunOutcome::Timeout => format!(
            "bazel_timeout: the bazel run at seed {} did not finish within --bazel-timeout-secs; its process group was killed",
            ev.seed
        ),
        RunOutcome::BazelError { ref summary, .. } => format!("bazel_error: {summary}"),
        RunOutcome::MissingEvidence(ref why) => format!("missing_evidence: at seed {}: {why}", ev.seed),
        RunOutcome::Refused(ref why) => format!(
            "scheduler_refused: bazel-wrap refused the run at seed {} (the test did not run under the Rewind scheduler): {why}",
            ev.seed
        ),
        _ => String::new(),
    }
}

/// Stage A, then (when the scheduler is confirmed active) stage B. `run(seed)` executes one
/// Bazel run; the logic is separate from the process so it can be tested without one.
pub(crate) fn replay_stages(
    plan: &BazelReplayPlan,
    seeds_flag: u64,
    run: &mut dyn FnMut(u64) -> Result<RunEvidence>,
) -> Result<ReplayResult> {
    let recorded = plan.recorded_exit_code;
    let n = RECORDED_SEED_RUNS;
    let mut stages = Vec::new();
    let mut runs_a: Vec<RunEvidence> = Vec::new();
    for _ in 0..n {
        let ev = run(plan.seed)?;
        let stop = ev.outcome.stops_replay();
        runs_a.push(ev);
        if stop {
            break;
        }
    }
    fn count(runs: &[RunEvidence], pred: fn(&RunOutcome) -> bool) -> usize {
        runs.iter().filter(|e| pred(&e.outcome)).count()
    }
    let fails = count(&runs_a, |o| *o == RunOutcome::Fail);
    let passes = count(&runs_a, |o| *o == RunOutcome::Pass);
    let differs = count(&runs_a, |o| matches!(o, RunOutcome::FailedDifferently(_)));
    let mut matched = fails;
    let mut unmatched = differs;
    let stop_a = runs_a.iter().find(|e| e.outcome.stops_replay()).cloned();
    stages.push(stage(
        2,
        "recorded_seed_reruns",
        if stop_a.is_some() {
            "error"
        } else if fails == n {
            "reproduced"
        } else if fails > 0 {
            "mixed"
        } else {
            "not_reproduced"
        },
        format!(
            "{} bazel run(s) at the recorded seed {} under bazel-wrap: {}; {}",
            runs_a.len(),
            plan.seed,
            runs_a
                .iter()
                .map(|e| e.describe(recorded))
                .collect::<Vec<_>>()
                .join("; "),
            plan.signature_note()
        ),
    ));
    let fail_cmd = plan.shell_command(plan.seed, &[]);
    let done = |verdict, stages, next, matched, unmatched| {
        Ok(ReplayResult {
            verdict,
            stages,
            next,
            matched,
            unmatched,
        })
    };

    if let Some(ev) = stop_a {
        let next = vec![plan.shell_command(ev.seed, &[])];
        return done(
            ReproVerdict::Inconclusive {
                reason: stop_reason(&ev),
            },
            stages,
            next,
            matched,
            unmatched,
        );
    }
    if fails < n {
        let differ_part = if differs > 0 {
            format!(", {differs} failed differently")
        } else {
            String::new()
        };
        let (verdict, next) = if fails > 0 {
            (
                ReproVerdict::FlakeSuspected {
                    reason: format!(
                        "nondeterministic_reruns: {fails}/{n} runs at the recorded seed {} failed under bazel-wrap ({passes} passed{differ_part}); the same seed does not decide the outcome",
                        plan.seed
                    ),
                },
                vec![fail_cmd],
            )
        } else if differs > 0 {
            let first = runs_a
                .iter()
                .find_map(|e| match e.outcome {
                    RunOutcome::FailedDifferently(ref d) => Some(d.clone()),
                    _ => None,
                })
                .unwrap_or_default();
            (
                ReproVerdict::Inconclusive {
                    reason: format!(
                        "different_failure: 0/{n} runs at the recorded seed {} reproduced the recorded failure; {differs} failed differently ({first})",
                        plan.seed
                    ),
                },
                vec![fail_cmd],
            )
        } else {
            (
                ReproVerdict::Inconclusive {
                    reason: format!(
                        "not_reproduced: 0/{n} runs at the recorded seed {} failed under bazel-wrap (all passed)",
                        plan.seed
                    ),
                },
                vec![plan.shell_command(plan.seed, &["--runs_per_test=20"])],
            )
        };
        return done(verdict, stages, next, matched, unmatched);
    }

    // Reproduced 3/3 at the recorded seed. Schedule dependence needs a confirmed scheduler.
    let activation = match plan.runtime {
        BazelTargetKind::Jvm if runs_a.iter().all(|e| e.activation_confirmed) => Ok(()),
        BazelTargetKind::Jvm => Err(
            "the fresh capsules do not record instrumentation.schedulerActivation=confirmed (the agent's session handshake)"
                .to_string(),
        ),
        other => Err(format!(
            "bazel-wrap has no scheduler activation receipt for {} targets",
            runtime_name(other)
        )),
    };
    if let Err(why) = activation {
        stages.push(stage(
            3,
            "seed_sweep",
            "skipped",
            format!("scheduler activation unconfirmed: {why}"),
        ));
        return done(
            ReproVerdict::Inconclusive {
                reason: format!(
                    "reproduced_at_recorded_seed: {n}/{n} runs at seed {} failed with exit {recorded}; schedule dependence not examined because scheduler activation unconfirmed ({why})",
                    plan.seed
                ),
            },
            stages,
            vec![fail_cmd],
            matched,
            unmatched,
        );
    }

    let k = seeds_flag.min(MAX_SWEEP_SEEDS);
    let mut sweep: Vec<RunEvidence> = Vec::new();
    for i in 1..=k {
        let ev = run(plan.seed.wrapping_add(i))?;
        let stop = ev.outcome.stops_replay() || !ev.activation_confirmed;
        sweep.push(ev);
        if stop {
            break;
        }
    }
    matched += count(&sweep, |o| *o == RunOutcome::Fail);
    unmatched += count(&sweep, |o| matches!(o, RunOutcome::FailedDifferently(_)));
    let stop_b = sweep.iter().find(|e| e.outcome.stops_replay()).cloned();
    let unconfirmed_b = sweep
        .iter()
        .find(|e| !e.outcome.stops_replay() && !e.activation_confirmed)
        .cloned();
    let mut fail_seeds = vec![plan.seed];
    fail_seeds.extend(
        sweep
            .iter()
            .filter(|e| e.activation_confirmed && e.outcome == RunOutcome::Fail)
            .map(|e| e.seed),
    );
    let pass_seeds: Vec<u64> = sweep
        .iter()
        .filter(|e| e.activation_confirmed && e.outcome == RunOutcome::Pass)
        .map(|e| e.seed)
        .collect();
    let other_seeds: Vec<u64> = sweep
        .iter()
        .filter(|e| !matches!(e.outcome, RunOutcome::Fail | RunOutcome::Pass))
        .map(|e| e.seed)
        .collect();
    stages.push(stage(
        3,
        "seed_sweep",
        if stop_b.is_some() || unconfirmed_b.is_some() {
            "error"
        } else {
            "ok"
        },
        format!(
            "{} other seed(s) (min(--seeds, {MAX_SWEEP_SEEDS}) = {k}), one bazel run each: {}",
            sweep.len(),
            sweep
                .iter()
                .map(|e| e.describe(recorded))
                .collect::<Vec<_>>()
                .join("; ")
        ),
    ));
    if let Some(ev) = stop_b {
        return done(
            ReproVerdict::Inconclusive {
                reason: format!(
                    "{}; stage A had reproduced the failure {n}/{n} at seed {}",
                    stop_reason(&ev),
                    plan.seed
                ),
            },
            stages,
            vec![fail_cmd, plan.shell_command(ev.seed, &[])],
            matched,
            unmatched,
        );
    }
    if let Some(ev) = unconfirmed_b {
        return done(
            ReproVerdict::Inconclusive {
                reason: format!(
                    "scheduler_activation_unconfirmed: sweep run at seed {} did not confirm scheduler activation ({}); stage A had reproduced the failure {n}/{n} at seed {}",
                    ev.seed,
                    ev.describe_unconfirmed_activation(),
                    plan.seed
                ),
            },
            stages,
            vec![fail_cmd, plan.shell_command(ev.seed, &[])],
            matched,
            unmatched,
        );
    }
    if !pass_seeds.is_empty() {
        return done(
            ReproVerdict::FlakeSuspected {
                reason: format!(
                    "schedule_dependent_under_bazel_wrap: fails at seed(s) {}, passes at seed(s) {}",
                    join_seeds(&fail_seeds),
                    join_seeds(&pass_seeds)
                ),
            },
            stages,
            vec![fail_cmd, plan.shell_command(pass_seeds[0], &[])],
            matched,
            unmatched,
        );
    }
    if !sweep.is_empty() && other_seeds.is_empty() {
        return done(
            ReproVerdict::DeterministicFailure,
            stages,
            vec![fail_cmd],
            matched,
            unmatched,
        );
    }
    if sweep.is_empty() {
        return done(
            ReproVerdict::Inconclusive {
                reason: format!(
                    "reproduced_at_recorded_seed: {n}/{n} at seed {}; no sweep seeds were executed",
                    plan.seed
                ),
            },
            stages,
            vec![fail_cmd],
            matched,
            unmatched,
        );
    }
    done(
        ReproVerdict::Inconclusive {
            reason: format!(
                "reproduced_at_recorded_seed: {n}/{n}; seed sweep incomplete: fails as recorded at seed(s) {}, other outcomes at seed(s) {}",
                join_seeds(&fail_seeds),
                join_seeds(&other_seeds)
            ),
        },
        stages,
        vec![fail_cmd],
        matched,
        unmatched,
    )
}

fn trust_stage(trust: &CapsuleTrustReport) -> ReproStageRecord {
    let status = if trust.is_blocked() { "blocked" } else { "sanitized" };
    let shown: Vec<String> = trust
        .decisions
        .iter()
        .filter(|d| d.action != TrustAction::Dropped)
        .map(|d| {
            let value = d.replacement.as_deref().unwrap_or(&d.value);
            let source = if d.field.starts_with("local.") { "local" } else { "capsule" };
            format!("{}={value} ({source}, {})", d.field, d.action.as_str())
        })
        .collect();
    let dropped: Vec<&str> = trust
        .decisions
        .iter()
        .filter(|d| d.action == TrustAction::Dropped)
        .map(|d| d.field.as_str())
        .collect();
    stage(
        0,
        "capsule_trust",
        status,
        format!(
            "rewind-bazel-capsule/v1: {}; dropped (never executed): {}{}",
            shown.join("; "),
            dropped.join(", "),
            if trust.is_blocked() {
                format!("; blocked: {}", trust.blocked.join("; "))
            } else {
                String::new()
            }
        ),
    )
}

fn report(
    capsule_path: &Path,
    target: String,
    verdict: ReproVerdict,
    stages: Vec<ReproStageRecord>,
    next: Vec<String>,
    expected_signature: Option<ExpectedSignature>,
    matched: usize,
    unmatched: usize,
) -> ReproReport {
    ReproReport {
        schema_version: REPRO_SCHEMA_VERSION.to_string(),
        verdict,
        target,
        capsule_path: capsule_path.to_path_buf(),
        env_mismatches: Vec::new(),
        signatures: Vec::new(),
        launch_plan: None,
        stages,
        uninstrumented_runs: Vec::new(),
        order_probe: None,
        guided_outcome: None,
        proof: None,
        failing_run_id: None,
        culprit_ranges: Vec::new(),
        next_commands: next,
        expected_signature,
        signature_matched_runs: matched,
        unmatched_failures: unmatched,
    }
}

fn diagnosis_next(args: &ReproArgs, capsule_path: &Path, missing: &Missing) -> Vec<String> {
    let cap = shell_quote_arg(&capsule_path.to_string_lossy());
    let dir = shell_quote_arg(&args.dir.to_string_lossy());
    match missing {
        Missing::Workspace(_) => vec![format!(
            "rewind repro {cap} --dir {}",
            shell_quote_arg("<BAZEL_WORKSPACE_ROOT>")
        )],
        Missing::Bazel(_) => vec![format!(
            "rewind repro {cap} --dir {dir} --bazel {}",
            shell_quote_arg("<PATH_TO_BAZEL>")
        )],
        Missing::AgentJar(_) => vec![format!(
            "rewind repro {cap} --dir {dir} --agent-jar {}",
            shell_quote_arg("<PATH_TO_rewind-agent-all.jar>")
        )],
        Missing::Target(_)
        | Missing::RecordedPass
        | Missing::RecordedRefusal(_)
        | Missing::Unquotable(_) => Vec::new(),
    }
}

fn plan_stage(plan: &BazelReplayPlan, preserved: Option<(&Path, &Path)>) -> ReproStageRecord {
    let note = preserved
        .map(|(from, to)| {
            format!(
                "; the recorded capsule {} lies in the testlogs dir every run clears, so it was copied to {} first (reported as capsulePath)",
                from.display(),
                to.display()
            )
        })
        .unwrap_or_default();
    stage(
        1,
        "bazel_plan",
        "ok",
        format!(
            "workspace {}; per run: {}{note}",
            plan.workspace.display(),
            plan.shell_command(plan.seed, &[])
        ),
    )
}

/// The capsule passed to `rewind repro` is usually the very file each run deletes and rewrites
/// (`bazel-testlogs/<pkg>/<name>/...`). Copy it out first so the recorded evidence survives;
/// returns the preserved path. Fails (before anything is deleted) when the copy fails.
fn preserve_recorded_capsule(plan: &BazelReplayPlan, capsule_path: &Path) -> Result<Option<PathBuf>> {
    let Some(target_dir) = testlogs_target_dir(&plan.workspace, &plan.label) else {
        return Ok(None);
    };
    let (Ok(cap), Ok(dir)) = (capsule_path.canonicalize(), target_dir.canonicalize()) else {
        return Ok(None);
    };
    let candidates: Vec<PathBuf> = capsule_candidates(&target_dir)
        .iter()
        .filter_map(|p| p.canonicalize().ok())
        .collect();
    if !cap.starts_with(&dir) && !candidates.contains(&cap) {
        return Ok(None);
    }
    let out_dir = plan.workspace.join(".rewind-rt").join("bazel-capsules");
    fs::create_dir_all(&out_dir).with_context(|| {
        format!("refusing to replay: cannot create {} to preserve the recorded capsule", out_dir.display())
    })?;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let dest = out_dir.join(format!("recorded-seed{}-{nanos}.json", plan.seed));
    fs::copy(&cap, &dest).with_context(|| {
        format!(
            "refusing to replay: cannot preserve the recorded capsule {} at {} (the replay would delete it)",
            cap.display(),
            dest.display()
        )
    })?;
    Ok(Some(dest))
}

/// Replay a Bazel capsule and write the `rewind-repro/v1` report to `out`.
pub(crate) fn replay_to(
    args: &ReproArgs,
    capsule_path: &Path,
    cap: &BazelCapsuleV1,
    cli_expected_sig: Option<ExpectedSignature>,
    out: &mut impl Write,
) -> Result<i32> {
    if !(1..=MAX_BAZEL_TIMEOUT_SECS).contains(&args.bazel_replay.bazel_timeout_secs) {
        anyhow::bail!(
            "--bazel-timeout-secs must be between 1 and {MAX_BAZEL_TIMEOUT_SECS} seconds (got {})",
            args.bazel_replay.bazel_timeout_secs
        );
    }
    let local = resolve_local(args, cap.runtime);
    let (plan, trust) =
        build_plan_with_signature(cap, &local, args.trust_capsule, cli_expected_sig.as_ref());
    let plan = match plan {
        Ok(plan) => plan,
        Err(missing) => {
            let target = match missing {
                Missing::Target(_) => "<not usable>".to_string(),
                _ => cap.test_target.clone().unwrap_or_default(),
            };
            let reason = missing.reason();
            let stages = vec![
                trust_stage(&trust),
                stage(1, "bazel_plan", "missing", reason.trim_start_matches("diagnosis_only: ").to_string()),
            ];
            let rep = report(
                capsule_path,
                target,
                ReproVerdict::Inconclusive { reason },
                stages,
                diagnosis_next(args, capsule_path, &missing),
                cli_expected_sig.filter(|s| !s.is_empty()),
                0,
                0,
            );
            emit_repro_output_with_trust(&rep, Some(&trust), args.json, out)?;
            return Ok(if trust.is_blocked() {
                REPRO_EXIT_UNTRUSTED_CAPSULE
            } else {
                super::repro_verdict_exit_code(&rep.verdict)
            });
        }
    };

    // Before the first run deletes anything under bazel-testlogs.
    let preserved = preserve_recorded_capsule(&plan, capsule_path)?;
    let scratch = Scratch::create()?;
    let timeout = Duration::from_secs(args.bazel_replay.bazel_timeout_secs);
    let scrubber = ambient_scrubber();
    let mut runs = 0usize;
    let mut run = |seed: u64| {
        runs += 1;
        eprintln!(
            "repro: bazel run {runs} (seed {seed}): {}",
            plan.shell_command(seed, &[])
        );
        run_once(&plan, seed, timeout, &scratch.0, &scrubber)
    };
    let result = replay_stages(&plan, args.seeds, &mut run)?;
    let mut stages = vec![
        trust_stage(&trust),
        plan_stage(&plan, preserved.as_deref().map(|p| (capsule_path, p))),
    ];
    stages.extend(result.stages);
    let reported_capsule = preserved.as_deref().unwrap_or(capsule_path);
    let expected_signature = plan.expected_signature.clone();
    let rep = report(
        reported_capsule,
        plan.label.clone(),
        result.verdict,
        stages,
        result.next,
        expected_signature,
        result.matched,
        result.unmatched,
    );
    emit_repro_output_with_trust(&rep, Some(&trust), args.json, out)?;
    Ok(if trust.is_blocked() {
        REPRO_EXIT_UNTRUSTED_CAPSULE
    } else {
        super::repro_verdict_exit_code(&rep.verdict)
    })
}

/// `rewind repro <rewind-bazel-capsule.json>`: replay through the local Bazel.
pub(crate) fn run_bazel_replay(
    args: &ReproArgs,
    capsule_path: &Path,
    cap: &BazelCapsuleV1,
    expected_sig: Option<ExpectedSignature>,
) -> Result<i32> {
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    replay_to(args, capsule_path, cap, expected_sig, &mut out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repro_cmd::v2::{assert_next_commands_parse, prepare_repro_capsule, shell_split, PreparedCapsule};
    use serde_json::{json, Value};
    use tempfile::tempdir;

    /// Built from JSON (not a struct literal) so fields bazel-wrap adds later with defaults
    /// do not break these tests.
    fn capsule(label: Option<&str>, runtime: BazelTargetKind, exit_code: i32) -> BazelCapsuleV1 {
        serde_json::from_value(json!({
            "schemaVersion": BAZEL_CAPSULE_SCHEMA_VERSION,
            "timestampUtc": "2026-12-13T00:00:00Z",
            "testTarget": label,
            "testWorkspace": null,
            "runtime": runtime,
            "seed": 7,
            "strategy": "pct",
            "exitCode": exit_code,
            "program": "/bin/sh",
            "args": ["-c", "exit 1"],
            "injectedArgs": [],
            "envKeys": [],
            "redactedEnv": {},
            "stdoutExcerpt": "",
            "stderrExcerpt": "java.lang.AssertionError: boom\n\tat a.B.c(B.java:1)",
            "reproduceCommand": ""
        }))
        .unwrap()
    }

    fn workspace(root: &Path) -> PathBuf {
        let ws = root.join("ws");
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join("MODULE.bazel"), "module(name = \"demo\")\n").unwrap();
        ws.canonicalize().unwrap()
    }

    fn local(ws: &Path, wrapper: &str, jar: Option<&str>) -> LocalInputs {
        LocalInputs {
            workspace: ws.to_path_buf(),
            bazel: Ok((PathBuf::from("/usr/local/bin/bazel"), "--bazel".to_string())),
            wrapper: Ok(PathBuf::from(wrapper)),
            agent_jar: Ok(jar.map(PathBuf::from)),
        }
    }

    fn plan_ok(cap: &BazelCapsuleV1, l: &LocalInputs) -> BazelReplayPlan {
        let (plan, trust) = build_plan(cap, l, false);
        assert!(!trust.is_blocked(), "{trust:?}");
        plan.expect("plan")
    }

    #[test]
    fn repro_bazel_label_grammar_accepts_canonical_and_rejects_hostile_labels() {
        for ok in ["//pkg:t", "//:t", "@repo//pkg/sub:t", "@@rules_x~1.0//a/b:t-1_x.y", "//p+q:a/b=c@d~e"] {
            assert_eq!(validate_bazel_label(ok), Ok(()), "{ok}");
        }
        let cases = [
            ("-x", "leading '-'"),
            ("//pkg:t --run_under=evil", "whitespace"),
            ("//pkg:../t", "'..' segment"),
            ("//pkg/./x:t", "'.' segment"),
            ("//pkg:t\u{7}", "control character"),
            ("", "empty label"),
            ("//pkg:t;rm", "shell metacharacter ;"),
            ("//pkg:'t'", "quote character"),
            ("//pkg//x:t", "empty package segment"),
            ("//pkg/:t", "empty package segment"),
            ("//pkg:", "empty target name"),
            ("//pkg", "no ':'"),
            ("pkg:t", "does not start with '//'"),
            ("@re po//x:t", "whitespace"),
            ("@r/x//p:t", "repository name"),
            ("//pkg:t:u", "outside [A-Za-z0-9._+=@~-]"),
        ];
        for (bad, class) in cases {
            let err = validate_bazel_label(bad).unwrap_err();
            assert!(err.contains(class), "{bad:?}: {err}");
        }
    }

    #[test]
    fn repro_bazel_plan_argv_for_jvm_and_python_capsules() {
        let tmp = tempdir().unwrap();
        let ws = workspace(tmp.path());
        let jvm = plan_ok(
            &capsule(Some("//pkg:t"), BazelTargetKind::Jvm, 1),
            &local(&ws, "/opt/rewind/bin/rewind", Some("/opt/rewind/lib/agent.jar")),
        );
        assert_eq!(
            jvm.bazel_args(7, &[]),
            vec![
                "test",
                "--run_under=/opt/rewind/bin/rewind bazel-wrap --seed 7 --strategy pct --runtime jvm --agent-jar /opt/rewind/lib/agent.jar --always-emit-report --capture-output --",
                "--nocache_test_results",
                "--nozip_undeclared_test_outputs",
                "--test_output=errors",
                "--",
                "//pkg:t",
            ]
        );
        assert_eq!(jvm.recorded_signature.as_deref(), Some("java.lang.AssertionError"));

        let py = plan_ok(
            &capsule(Some("@repo//py:t"), BazelTargetKind::Python, 1),
            &local(&ws, "/opt/rewind/bin/rewind", Some("/ignored.jar")),
        );
        assert_eq!(
            py.run_under(9),
            "/opt/rewind/bin/rewind bazel-wrap --seed 9 --strategy pct --runtime python --always-emit-report --capture-output --"
        );
        assert_eq!(py.bazel_args(9, &[]).last().map(String::as_str), Some("@repo//py:t"));
        assert!(py.agent_jar.is_none());

        // The shell rendering splits back into exactly the argv.
        let cmd = jvm.shell_command(7, &[]);
        let words = shell_split(&cmd);
        let start = words.iter().position(|w| w == "/usr/local/bin/bazel").unwrap();
        assert_eq!(words[start + 1..].to_vec(), jvm.bazel_args(7, &[]));
    }

    #[test]
    fn repro_bazel_run_under_quotes_paths_with_spaces_and_refuses_single_quotes() {
        let tmp = tempdir().unwrap();
        let ws = workspace(tmp.path());
        let cap = capsule(Some("//pkg:t"), BazelTargetKind::Jvm, 1);
        let plan = plan_ok(&cap, &local(&ws, "/opt/my tools/rewind", Some("/opt/my jars/agent.jar")));
        assert_eq!(
            plan.run_under(3),
            "'/opt/my tools/rewind' bazel-wrap --seed 3 --strategy pct --runtime jvm --agent-jar '/opt/my jars/agent.jar' --always-emit-report --capture-output --"
        );
        let words = shell_split(&plan.run_under(3));
        assert_eq!(words[0], "/opt/my tools/rewind");
        assert_eq!(words[9], "/opt/my jars/agent.jar");

        let (res, _) = build_plan(&cap, &local(&ws, "/opt/it's/rewind", None), false);
        assert!(matches!(res, Err(Missing::Unquotable(ref w)) if w.contains("single quote")), "{res:?}");
        let (res, _) = build_plan(&cap, &local(&ws, "/opt/rewind", Some("/tmp/a'b.jar")), false);
        assert!(matches!(res, Err(Missing::Unquotable(_))), "{res:?}");
    }

    #[test]
    fn repro_bazel_strategy_outside_known_set_is_replaced_and_recorded() {
        let tmp = tempdir().unwrap();
        let ws = workspace(tmp.path());
        let mut cap = capsule(Some("//pkg:t"), BazelTargetKind::Unknown, 3);
        cap.strategy = "pct; touch /tmp/pwned".to_string();
        let (plan, trust) = build_plan(&cap, &local(&ws, "/opt/rewind", None), false);
        let plan = plan.unwrap();
        assert_eq!(plan.strategy, "pct");
        let d = trust.decisions.iter().find(|d| d.field == "strategy").unwrap();
        assert_eq!(d.action, TrustAction::Replaced);
        assert_eq!(d.replacement.as_deref(), Some("pct"));
        assert!(!plan.run_under(7).contains("touch"));
        // Unknown runtime: no --runtime flag, bazel-wrap auto-detects.
        assert!(!plan.run_under(7).contains("--runtime"));

        cap.strategy = "pct_sync".to_string();
        assert_eq!(plan_ok(&cap, &local(&ws, "/opt/rewind", None)).strategy, "pct-sync");
        for s in ["replay", "fork", "all", ""] {
            assert_eq!(known_strategy(s), None, "{s}");
        }
    }

    #[test]
    fn repro_bazel_hostile_capsule_fields_never_reach_the_argv() {
        let tmp = tempdir().unwrap();
        let ws = workspace(tmp.path());
        let mut cap = capsule(Some("//pkg:t"), BazelTargetKind::Jvm, 1);
        cap.program = "/tmp/EVIL_PROGRAM".to_string();
        cap.args = vec!["--run_under=EVIL_ARG".into(), "$(EVIL_SUBST)".into()];
        cap.injected_args = vec!["-javaagent:/tmp/EVIL_AGENT.jar".into()];
        cap.env_keys = vec!["EVIL_ENV".into()];
        cap.redacted_env.insert("EVIL_ENV".into(), "EVIL_VALUE".into());
        cap.reproduce_command = "bazel test //evil --run_under=EVIL_REPRO".to_string();
        cap.test_workspace = Some("EVIL_WORKSPACE".to_string());
        let (plan, trust) = build_plan(&cap, &local(&ws, "/opt/rewind", Some("/opt/agent.jar")), false);
        let plan = plan.unwrap();
        let argv = plan.bazel_args(plan.seed, &[]).join("\n") + &plan.shell_command(plan.seed, &[]);
        assert!(!argv.contains("EVIL"), "{argv}");
        let trust_json = serde_json::to_string(&trust).unwrap();
        assert!(!trust_json.contains("EVIL"), "{trust_json}");
        for field in ["program", "args", "injectedArgs", "env", "reproduceCommand"] {
            let d = trust.decisions.iter().find(|d| d.field == field).unwrap();
            assert_eq!(d.action, TrustAction::Dropped, "{field}");
        }
    }

    #[test]
    fn repro_bazel_diagnosis_only_cases() {
        let tmp = tempdir().unwrap();
        let ws = workspace(tmp.path());
        let bare = tmp.path().join("not-a-workspace");
        fs::create_dir_all(&bare).unwrap();
        let cap = capsule(Some("//pkg:t"), BazelTargetKind::Jvm, 1);
        let (res, _) = build_plan(&cap, &local(&bare, "/opt/rewind", Some("/a.jar")), false);
        assert_eq!(res.unwrap_err(), Missing::Workspace(bare.clone()));

        let mut l = local(&ws, "/opt/rewind", None);
        l.bazel = Err("neither".into());
        assert!(matches!(build_plan(&cap, &l, false).0, Err(Missing::Bazel(_))));
        let mut l = local(&ws, "/opt/rewind", None);
        l.agent_jar = Err("no jar".into());
        assert!(matches!(build_plan(&cap, &l, false).0, Err(Missing::AgentJar(_))));
        // Python never needs the jar.
        let py = capsule(Some("//pkg:t"), BazelTargetKind::Python, 1);
        assert!(build_plan(&py, &l, false).0.is_ok());

        let pass = capsule(Some("//pkg:t"), BazelTargetKind::Jvm, 0);
        assert_eq!(build_plan(&pass, &l, false).0.unwrap_err(), Missing::RecordedPass);
        let mut refused = capsule(Some("//pkg:t"), BazelTargetKind::Jvm, 1);
        refused.refusal = Some("refusing to report success".into());
        assert!(matches!(build_plan(&refused, &l, false).0, Err(Missing::RecordedRefusal(_))));

        let (res, trust) = build_plan(&capsule(None, BazelTargetKind::Jvm, 1), &l, false);
        assert!(matches!(res, Err(Missing::Target(_))));
        assert!(!trust.is_blocked());
        let (res, trust) = build_plan(&capsule(Some("//pkg:t --x"), BazelTargetKind::Jvm, 1), &l, false);
        assert!(matches!(res, Err(Missing::Target(ref w)) if w.contains("whitespace")));
        assert!(trust.is_blocked());
    }

    fn ev(seed: u64, outcome: RunOutcome, confirmed: bool) -> RunEvidence {
        RunEvidence {
            seed,
            exit: BazelExit::Code(if outcome == RunOutcome::Pass { 0 } else { 3 }),
            outcome,
            activation_confirmed: confirmed,
            activation_state: confirmed.then(|| "confirmed".to_string()),
            evidence: Vec::new(),
        }
    }

    #[test]
    fn repro_bazel_stages_skip_sweep_without_confirmed_activation() {
        let tmp = tempdir().unwrap();
        let ws = workspace(tmp.path());
        let plan = plan_ok(
            &capsule(Some("//pkg:t"), BazelTargetKind::Jvm, 1),
            &local(&ws, "/opt/rewind", Some("/a.jar")),
        );
        let mut calls = Vec::new();
        let res = replay_stages(&plan, 200, &mut |s| {
            calls.push(s);
            Ok(ev(s, RunOutcome::Fail, false))
        })
        .unwrap();
        assert_eq!(calls, vec![7, 7, 7]);
        match res.verdict {
            ReproVerdict::Inconclusive { ref reason } => {
                assert!(reason.starts_with("reproduced_at_recorded_seed: 3/3"), "{reason}");
                assert!(reason.contains("scheduler activation unconfirmed"), "{reason}");
            }
            ref v => panic!("{v:?}"),
        }
        assert_eq!(res.stages.last().unwrap().status, "skipped");
        // Never deterministic without another schedule tried.
        let mut calls = Vec::new();
        let res = replay_stages(&plan, 200, &mut |s| {
            calls.push(s);
            Ok(ev(s, RunOutcome::Fail, true))
        })
        .unwrap();
        assert_eq!(calls, vec![7, 7, 7, 8, 9, 10, 11, 12, 13, 14, 15]);
        assert_eq!(res.verdict, ReproVerdict::DeterministicFailure);
        assert_eq!(res.matched, 11);
    }

    #[test]
    fn repro_bazel_classify_run_evidence_rules() {
        let tmp = tempdir().unwrap();
        let ws = workspace(tmp.path());
        let plan = plan_ok(
            &capsule(Some("//pkg:t"), BazelTargetKind::Jvm, 1),
            &local(&ws, "/opt/rewind", Some("/a.jar")),
        );
        let fresh = |seed: u64, exit: i32, excerpt: &str, refusal: Option<&str>| {
            let mut c = capsule(Some("//pkg:t"), BazelTargetKind::Jvm, exit);
            c.seed = seed;
            c.stderr_excerpt = excerpt.to_string();
            c.refusal = refusal.map(str::to_string);
            FreshCapsule { path: PathBuf::from("c.json"), cap: c, activation: None }
        };
        let cls = |exit: BazelExit, caps: &[FreshCapsule]| classify_run(&plan, 7, &exit, caps, "tail", "dir");
        assert_eq!(cls(BazelExit::Code(3), &[fresh(7, 1, "java.lang.AssertionError: x", None)]), RunOutcome::Fail);
        // When an expected exception type is required, an empty/unidentifiable excerpt must NOT match.
        assert!(matches!(cls(BazelExit::Code(3), &[fresh(7, 1, "", None)]), RunOutcome::FailedDifferently(_)));
        // When neither the capsule nor the CLI requires an exception type, exit code decides.
        let mut no_sig_cap = capsule(Some("//pkg:t"), BazelTargetKind::Jvm, 1);
        no_sig_cap.stderr_excerpt.clear();
        let no_sig_plan = plan_ok(&no_sig_cap, &local(&ws, "/opt/rewind", Some("/a.jar")));
        assert_eq!(
            classify_run(&no_sig_plan, 7, &BazelExit::Code(3), &[fresh(7, 1, "", None)], "tail", "dir"),
            RunOutcome::Fail
        );
        assert!(matches!(cls(BazelExit::Code(3), &[fresh(7, 1, "java.lang.IllegalStateException: y", None)]), RunOutcome::FailedDifferently(_)));
        assert!(matches!(cls(BazelExit::Code(3), &[fresh(7, 2, "", None)]), RunOutcome::FailedDifferently(_)));
        assert_eq!(cls(BazelExit::Code(0), &[fresh(7, 0, "", None)]), RunOutcome::Pass);
        assert!(matches!(cls(BazelExit::Code(3), &[fresh(7, 1, "", Some("refusing"))]), RunOutcome::Refused(_)));
        assert!(matches!(cls(BazelExit::Code(3), &[fresh(8, 1, "", None)]), RunOutcome::MissingEvidence(_)));
        assert!(matches!(cls(BazelExit::Code(3), &[]), RunOutcome::MissingEvidence(_)));
        assert!(matches!(cls(BazelExit::Code(0), &[fresh(7, 1, "", None)]), RunOutcome::MissingEvidence(_)));
        assert!(matches!(cls(BazelExit::Code(1), &[]), RunOutcome::BazelError { .. }));
        assert!(matches!(cls(BazelExit::Code(4), &[]), RunOutcome::BazelError { .. }));
        assert_eq!(cls(BazelExit::TimedOut, &[]), RunOutcome::Timeout);
        // Sharded: one shard failing as recorded is enough.
        assert_eq!(
            cls(BazelExit::Code(3), &[fresh(7, 0, "", None), fresh(7, 1, "java.lang.AssertionError", None)]),
            RunOutcome::Fail
        );
        assert_eq!(excerpt_exception_type("E   AssertionError: assert 1 == 2"), Some("AssertionError".into()));
        assert_eq!(excerpt_exception_type("arg=--password=x\n"), None);
    }

    // ---- end to end with a fake `bazel` (never the real one) ----

    const FAKE_BAZEL: &str = r#"#!/bin/sh
# Fake bazel for rewind repro tests: logs argv, then follows line N of the plan file.
STATE='__STATE__'
for a in "$@"; do printf '%s\n' "$a"; done >> "$STATE/argv.log"
echo '---' >> "$STATE/argv.log"
n=$(cat "$STATE/count" 2>/dev/null || echo 0)
n=$((n+1))
echo "$n" > "$STATE/count"
outcome=$(sed -n "${n}p" "$STATE/plan")
seed=""
for a in "$@"; do
  case "$a" in
    --run_under=*) seed=$(printf '%s' "$a" | sed -n 's/.* --seed \([0-9]*\) .*/\1/p') ;;
  esac
done
dir="bazel-testlogs/pkg/t/test.outputs"
write() {
  mkdir -p "$dir"
  printf '{"schemaVersion":"rewind-bazel-capsule/v1","timestampUtc":"t","testTarget":"//pkg:t","testWorkspace":null,"runtime":"jvm","seed":%s,"strategy":"pct","exitCode":%s,"program":"p","args":[],"injectedArgs":[],"envKeys":[],"redactedEnv":{},"stdoutExcerpt":"","stderrExcerpt":"%s","reproduceCommand":"","instrumentation":{"schedulerActivation":"confirmed"}}\n' "$seed" "$1" "$2" > "$dir/rewind-bazel-capsule.json"
}
case "$outcome" in
  fail) write 1 "java.lang.AssertionError: boom"; exit 3 ;;
  fail_zero_sessions)
    mkdir -p "$dir"
    printf '{"schemaVersion":"rewind-bazel-capsule/v1","timestampUtc":"t","testTarget":"//pkg:t","testWorkspace":null,"runtime":"jvm","seed":%s,"strategy":"pct","exitCode":1,"program":"p","args":[],"injectedArgs":[],"envKeys":[],"redactedEnv":{},"stdoutExcerpt":"","stderrExcerpt":"java.lang.AssertionError: boom","reproduceCommand":"","instrumentation":{"schedulerActivation":"zero_sessions"}}\n' "$seed" > "$dir/rewind-bazel-capsule.json"
    exit 3
    ;;
  fail_partial)
    mkdir -p "$dir"
    printf '{"schemaVersion":"rewind-bazel-capsule/v1","timestampUtc":"t","testTarget":"//pkg:t","testWorkspace":null,"runtime":"jvm","seed":%s,"strategy":"pct","exitCode":1,"program":"p","args":[],"injectedArgs":[],"envKeys":[],"redactedEnv":{},"stdoutExcerpt":"","stderrExcerpt":"java.lang.AssertionError: boom","reproduceCommand":"","instrumentation":{"schedulerActivation":"partial"}}\n' "$seed" > "$dir/rewind-bazel-capsule.json"
    exit 3
    ;;
  fail_missing_act)
    mkdir -p "$dir"
    printf '{"schemaVersion":"rewind-bazel-capsule/v1","timestampUtc":"t","testTarget":"//pkg:t","testWorkspace":null,"runtime":"jvm","seed":%s,"strategy":"pct","exitCode":1,"program":"p","args":[],"injectedArgs":[],"envKeys":[],"redactedEnv":{},"stdoutExcerpt":"","stderrExcerpt":"java.lang.AssertionError: boom","reproduceCommand":""}\n' "$seed" > "$dir/rewind-bazel-capsule.json"
    exit 3
    ;;
  other) write 1 "java.lang.IllegalStateException: other"; exit 3 ;;
  pass) write 0 ""; exit 0 ;;
  nocap) exit 3 ;;
  error) echo "ERROR: /ws/pkg/BUILD:3:10: Compiling failed" >&2; exit 1 ;;
  hang) sleep 30; exit 0 ;;
esac
exit 2
"#;

    struct Fixture {
        _tmp: tempfile::TempDir,
        ws: PathBuf,
        state: PathBuf,
        bazel: PathBuf,
        capsule: PathBuf,
        jar: PathBuf,
    }

    fn fixture(runtime: &str, plan: &[&str]) -> Fixture {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempdir().unwrap();
        let ws = workspace(tmp.path());
        let state = tmp.path().join("state");
        fs::create_dir_all(&state).unwrap();
        fs::write(state.join("plan"), format!("{}\n", plan.join("\n"))).unwrap();
        let bin = tmp.path().join("fake bin");
        fs::create_dir_all(&bin).unwrap();
        let bazel = bin.join("bazel");
        fs::write(&bazel, FAKE_BAZEL.replace("__STATE__", &state.display().to_string())).unwrap();
        fs::set_permissions(&bazel, fs::Permissions::from_mode(0o755)).unwrap();
        let jar = tmp.path().join("rewind-agent-all.jar");
        fs::write(&jar, b"PK").unwrap();
        let capsule = tmp.path().join("rewind-bazel-capsule.json");
        fs::write(
            &capsule,
            format!(
                r#"{{"schemaVersion":"rewind-bazel-capsule/v1","timestampUtc":"t","testTarget":"//pkg:t","testWorkspace":null,"runtime":"{runtime}","seed":7,"strategy":"pct","exitCode":1,"program":"/tmp/HOSTILE_PROGRAM","args":["--run_under=HOSTILE_ARG"],"injectedArgs":["-javaagent:/tmp/HOSTILE.jar"],"envKeys":["HOSTILE_ENV"],"redactedEnv":{{"HOSTILE_ENV":"HOSTILE_VALUE"}},"stdoutExcerpt":"","stderrExcerpt":"java.lang.AssertionError: boom","reproduceCommand":"HOSTILE_REPRO"}}"#
            ),
        )
        .unwrap();
        Fixture { _tmp: tmp, ws, state, bazel, capsule, jar }
    }

    fn run_fixture(f: &Fixture, extra: &[&str]) -> (i32, Value, String) {
        use clap::Parser;
        #[derive(Parser)]
        struct W {
            #[command(flatten)]
            a: ReproArgs,
        }
        let mut argv: Vec<String> = vec![
            "repro".into(),
            f.capsule.display().to_string(),
            "--dir".into(),
            f.ws.display().to_string(),
            "--bazel".into(),
            f.bazel.display().to_string(),
            "--agent-jar".into(),
            f.jar.display().to_string(),
            "--json".into(),
        ];
        argv.extend(extra.iter().map(|s| s.to_string()));
        let args = W::try_parse_from(argv).unwrap().a;
        let cap = match prepare_repro_capsule(&args, &f.capsule).unwrap() {
            PreparedCapsule::BazelReplay(cap) => cap,
            other => panic!("expected a Bazel replay, got {other:?}"),
        };
        let expected_sig = crate::commands::load_expected_signature(
            &args.expected_signature,
            args.signature_file.as_deref(),
        )
        .unwrap();
        let mut buf = Vec::new();
        let code = replay_to(&args, &f.capsule, &cap, expected_sig, &mut buf).unwrap();
        // Exactly one JSON document on stdout.
        let val: Value = serde_json::from_slice(&buf).expect("single valid JSON document");
        let argv_log = fs::read_to_string(f.state.join("argv.log")).unwrap_or_default();
        (code, val, argv_log)
    }

    fn verdict(v: &Value) -> (String, String) {
        (
            v["verdict"]["verdict"].as_str().unwrap_or_default().to_string(),
            v["verdict"]["reason"].as_str().unwrap_or_default().to_string(),
        )
    }

    fn assert_next(v: &Value) {
        let next: Vec<String> = serde_json::from_value(v["next"].clone()).unwrap();
        assert!(!next.is_empty());
        let rewind: Vec<String> = next.iter().filter(|c| c.starts_with("rewind ")).cloned().collect();
        assert_next_commands_parse(&rewind);
        for cmd in &next {
            assert!(!cmd.contains("HOSTILE"), "{cmd}");
        }
    }

    #[test]
    fn repro_bazel_fake_bazel_verdicts_end_to_end() {
        struct Case {
            runtime: &'static str,
            plan: &'static [&'static str],
            seeds: &'static str,
            verdict: &'static str,
            exit_code: i32,
            reason_prefix: &'static str,
            runs: usize,
        }
        let cases = [
            Case { runtime: "jvm", plan: &["fail", "fail", "fail", "pass", "fail"], seeds: "2", verdict: "flake_suspected", exit_code: 1,
                reason_prefix: "schedule_dependent_under_bazel_wrap: fails at seed(s) 7, 9, passes at seed(s) 8", runs: 5 },
            Case { runtime: "jvm", plan: &["fail", "fail", "fail", "fail", "fail"], seeds: "2", verdict: "deterministic_failure", exit_code: 1,
                reason_prefix: "", runs: 5 },
            Case { runtime: "jvm", plan: &["fail", "pass", "fail"], seeds: "2", verdict: "flake_suspected", exit_code: 1,
                reason_prefix: "nondeterministic_reruns: 2/3 runs at the recorded seed 7", runs: 3 },
            Case { runtime: "jvm", plan: &["pass", "pass", "pass"], seeds: "2", verdict: "inconclusive", exit_code: 2,
                reason_prefix: "not_reproduced: 0/3", runs: 3 },
            Case { runtime: "jvm", plan: &["error"], seeds: "2", verdict: "inconclusive", exit_code: 2,
                reason_prefix: "bazel_error: exit 1 at seed 7", runs: 1 },
            Case { runtime: "jvm", plan: &["other", "other", "other"], seeds: "2", verdict: "inconclusive", exit_code: 2,
                reason_prefix: "different_failure: 0/3", runs: 3 },
            Case { runtime: "python", plan: &["fail", "fail", "fail"], seeds: "2", verdict: "inconclusive", exit_code: 2,
                reason_prefix: "reproduced_at_recorded_seed: 3/3", runs: 3 },
        ];
        for case in cases {
            let f = fixture(case.runtime, case.plan);
            let (code, val, argv_log) = run_fixture(&f, &["--seeds", case.seeds]);
            let (v, reason) = verdict(&val);
            assert_eq!(code, case.exit_code, "{:?}", case.plan);
            assert_eq!(v, case.verdict, "{:?}: {reason}", case.plan);
            assert!(reason.starts_with(case.reason_prefix), "{:?}: {reason}", case.plan);
            assert_eq!(argv_log.matches("---\n").count(), case.runs, "{:?}", case.plan);
            assert!(!argv_log.contains("HOSTILE"), "{argv_log}");
            assert!(argv_log.contains("\n--\n//pkg:t\n"), "{argv_log}");
            assert_eq!(val["schemaVersion"], REPRO_SCHEMA_VERSION);
            assert_eq!(val["target"], "//pkg:t");
            assert!(val["launchPlan"].is_null());
            assert_eq!(val["stages"][0]["name"], "capsule_trust");
            assert!(val["trust"]["decisions"].as_array().is_some_and(|d| !d.is_empty()));
            assert_next(&val);
            if case.plan == ["error"] {
                let detail = val["stages"][2]["detail"].as_str().unwrap();
                assert!(detail.contains("Compiling failed"), "{detail}");
            }
        }
    }

    #[test]
    fn repro_bazel_stale_capsule_is_never_evidence() {
        let f = fixture("jvm", &["nocap"]);
        let stale_dir = f.ws.join("bazel-testlogs/pkg/t/test.outputs");
        fs::create_dir_all(&stale_dir).unwrap();
        let stale = stale_dir.join(BAZEL_CAPSULE_FILENAME);
        fs::write(
            &stale,
            r#"{"schemaVersion":"rewind-bazel-capsule/v1","timestampUtc":"t","testTarget":"//pkg:t","testWorkspace":null,"runtime":"jvm","seed":7,"strategy":"pct","exitCode":1,"program":"p","args":[],"injectedArgs":[],"envKeys":[],"redactedEnv":{},"stdoutExcerpt":"","stderrExcerpt":"java.lang.AssertionError: boom","reproduceCommand":""}"#,
        )
        .unwrap();
        let (code, val, _) = run_fixture(&f, &["--seeds", "1"]);
        let (v, reason) = verdict(&val);
        assert_eq!(code, crate::repro_cmd::REPRO_EXIT_INCONCLUSIVE);
        assert_eq!(v, "inconclusive");
        assert!(reason.starts_with("missing_evidence:"), "{reason}");
        assert!(!stale.exists(), "the stale capsule must be deleted before the run");
        assert_eq!(val["signatureMatchedRuns"], Value::Null);
    }

    #[test]
    fn repro_bazel_recorded_capsule_inside_testlogs_is_preserved_before_runs() {
        let mut f = fixture("python", &["fail", "fail", "fail"]);
        let in_testlogs = f.ws.join("bazel-testlogs/pkg/t/test.outputs");
        fs::create_dir_all(&in_testlogs).unwrap();
        let recorded = in_testlogs.join(BAZEL_CAPSULE_FILENAME);
        fs::rename(&f.capsule, &recorded).unwrap();
        let original = fs::read(&recorded).unwrap();
        f.capsule = recorded.clone();
        let (code, val, _) = run_fixture(&f, &["--seeds", "1"]);
        assert_eq!(code, crate::repro_cmd::REPRO_EXIT_INCONCLUSIVE);
        let (_, reason) = verdict(&val);
        assert!(reason.starts_with("reproduced_at_recorded_seed: 3/3"), "{reason}");
        let preserved = PathBuf::from(val["capsulePath"].as_str().unwrap());
        assert!(preserved.starts_with(f.ws.join(".rewind-rt/bazel-capsules")), "{preserved:?}");
        assert_eq!(fs::read(&preserved).unwrap(), original, "preserved copy must be byte-identical");
        // The testlogs file is now the replay's own capsule, not the recorded one.
        assert_ne!(fs::read(&recorded).unwrap(), original);
        let plan_detail = val["stages"][1]["detail"].as_str().unwrap();
        assert!(plan_detail.contains("copied to"), "{plan_detail}");
    }

    #[test]
    fn repro_bazel_timeout_kills_the_run() {
        let f = fixture("jvm", &["hang"]);
        let start = std::time::Instant::now();
        let (code, val, _) = run_fixture(&f, &["--seeds", "1", "--bazel-timeout-secs", "1"]);
        assert!(start.elapsed() < Duration::from_secs(20));
        let (v, reason) = verdict(&val);
        assert_eq!((code, v.as_str()), (crate::repro_cmd::REPRO_EXIT_INCONCLUSIVE, "inconclusive"));
        assert!(reason.starts_with("bazel_timeout:"), "{reason}");
    }

    #[test]
    fn repro_bazel_invalid_label_and_missing_workspace_are_diagnosis_only() {
        let f = fixture("jvm", &["fail"]);
        let raw = fs::read_to_string(&f.capsule).unwrap();
        fs::write(&f.capsule, raw.replace(r#""//pkg:t""#, r#""//pkg:t --run_under=/tmp/x""#)).unwrap();
        let (code, val, argv_log) = run_fixture(&f, &[]);
        assert_eq!(code, REPRO_EXIT_UNTRUSTED_CAPSULE);
        let (v, reason) = verdict(&val);
        assert_eq!(v, "inconclusive");
        assert!(reason.starts_with("diagnosis_only: missing target:") && reason.contains("whitespace"), "{reason}");
        assert!(val["trust"]["blocked"].as_array().is_some_and(|b| !b.is_empty()));
        assert!(argv_log.is_empty(), "bazel must not run");

        let f = fixture("jvm", &["fail"]);
        fs::remove_file(f.ws.join("MODULE.bazel")).unwrap();
        let (code, val, argv_log) = run_fixture(&f, &[]);
        assert_eq!(code, crate::repro_cmd::REPRO_EXIT_INCONCLUSIVE);
        let (_, reason) = verdict(&val);
        assert!(reason.starts_with("diagnosis_only: missing workspace:"), "{reason}");
        assert!(argv_log.is_empty());
        assert_next(&val);
    }

    #[test]
    fn rt09_classify_run_rejects_missing_exception_and_matches_cli_expected_signature() {
        let tmp = tempdir().unwrap();
        let ws = workspace(tmp.path());
        let cap = capsule(Some("//pkg:t"), BazelTargetKind::Jvm, 1);

        let fresh = |seed: u64, exit: i32, stdout: &str, stderr: &str| {
            let mut c = capsule(Some("//pkg:t"), BazelTargetKind::Jvm, exit);
            c.seed = seed;
            c.stdout_excerpt = stdout.to_string();
            c.stderr_excerpt = stderr.to_string();
            FreshCapsule {
                path: PathBuf::from("c.json"),
                cap: c,
                activation: None,
            }
        };

        // 1. CLI expected signature overrides capsule's AssertionError with IllegalStateException.
        let cli_sig = ExpectedSignature {
            exception_type: Some("java.lang.IllegalStateException".into()),
            assertion_contains: vec!["queue empty".into()],
            ..Default::default()
        };
        let (plan_res, _) = build_plan_with_signature(
            &cap,
            &local(&ws, "/opt/rewind", Some("/a.jar")),
            false,
            Some(&cli_sig),
        );
        let plan = plan_res.unwrap();
        assert_eq!(plan.expected_signature.as_ref(), Some(&cli_sig));
        assert_eq!(
            plan.recorded_signature.as_deref(),
            Some("java.lang.IllegalStateException")
        );

        // Capsule's original AssertionError is now rejected.
        assert!(matches!(
            classify_run(
                &plan,
                7,
                &BazelExit::Code(3),
                &[fresh(7, 1, "", "java.lang.AssertionError: queue empty")],
                "tail",
                "dir"
            ),
            RunOutcome::FailedDifferently(_)
        ));
        // Non-exception output (`fatal error` -> None) MUST NOT match when exception_type is required.
        assert!(matches!(
            classify_run(
                &plan,
                7,
                &BazelExit::Code(3),
                &[fresh(7, 1, "", "fatal error: queue empty")],
                "tail",
                "dir"
            ),
            RunOutcome::FailedDifferently(_)
        ));
        // Matching exception without matching assertion_contains is rejected.
        assert!(matches!(
            classify_run(
                &plan,
                7,
                &BazelExit::Code(3),
                &[fresh(7, 1, "", "java.lang.IllegalStateException: other msg")],
                "tail",
                "dir"
            ),
            RunOutcome::FailedDifferently(_)
        ));
        // Exact match across both exception type and assertion clause passes.
        assert_eq!(
            classify_run(
                &plan,
                7,
                &BazelExit::Code(3),
                &[fresh(7, 1, "", "java.lang.IllegalStateException: queue empty")],
                "tail",
                "dir"
            ),
            RunOutcome::Fail
        );
        // Sharded: first shard lacks exception excerpt, second shard matches -> Fail.
        assert_eq!(
            classify_run(
                &plan,
                7,
                &BazelExit::Code(3),
                &[
                    fresh(7, 1, "", ""),
                    fresh(7, 1, "", "java.lang.IllegalStateException: queue empty")
                ],
                "tail",
                "dir"
            ),
            RunOutcome::Fail
        );
    }

    #[test]
    fn rt09_bazel_replay_forwards_cli_expected_signature_end_to_end() {
        // Capsule recorded AssertionError, fake bazel produces AssertionError on `fail`,
        // but CLI overrides with `--expected-signature exception:java.lang.IllegalStateException`.
        let f = fixture("jvm", &["fail", "fail", "fail"]);
        let (code, val, _) = run_fixture(
            &f,
            &[
                "--seeds",
                "2",
                "--expected-signature",
                "exception:java.lang.IllegalStateException",
            ],
        );
        assert_eq!(code, crate::repro_cmd::REPRO_EXIT_INCONCLUSIVE);
        let (v, reason) = verdict(&val);
        assert_eq!(v, "inconclusive", "{val}");
        assert!(reason.starts_with("different_failure:"), "{reason}");
        assert_eq!(
            val["expectedSignature"]["exceptionType"],
            "java.lang.IllegalStateException",
            "{val}"
        );
        assert_eq!(val["signatureMatchedRuns"], Value::Null, "{val}");
        assert_eq!(val["unmatchedFailures"], 3, "{val}");

        // Now fake bazel emits `other` (IllegalStateException): should reproduce and count matches!
        let f2 = fixture("jvm", &["other", "other", "other", "pass"]);
        let (code2, val2, _) = run_fixture(
            &f2,
            &[
                "--seeds",
                "1",
                "--expected-signature",
                "exception:java.lang.IllegalStateException",
            ],
        );
        assert_eq!(code2, 1);
        let (v2, _) = verdict(&val2);
        assert_eq!(v2, "flake_suspected", "{val2}");
        assert_eq!(val2["signatureMatchedRuns"], 3, "{val2}");
    }

    #[test]
    fn ag_rust_02_sweep_requires_confirmed_scheduler_activation_and_reports_affected_seed() {
        for mode in ["fail_zero_sessions", "fail_partial", "fail_missing_act"] {
            let f = fixture("jvm", &["fail", "fail", "fail", "fail", mode]);
            let (code, val, argv_log) = run_fixture(&f, &["--seeds", "2"]);
            let (v, reason) = verdict(&val);
            assert_eq!(code, crate::repro_cmd::REPRO_EXIT_INCONCLUSIVE, "{mode}: {val}");
            assert_eq!(v, "inconclusive", "{mode}: {reason}");
            assert!(
                reason.contains("scheduler_activation_unconfirmed") && reason.contains("seed 9"),
                "{mode}: {reason}"
            );
            assert_eq!(argv_log.matches("---\n").count(), 5, "{mode}");
        }

        // Unconfirmed activation on the first sweep seed stops the sweep early without
        // contributing to deterministic_failure or flake_suspected.
        let tmp = tempdir().unwrap();
        let ws = workspace(tmp.path());
        let plan = plan_ok(
            &capsule(Some("//pkg:t"), BazelTargetKind::Jvm, 1),
            &local(&ws, "/opt/rewind", Some("/a.jar")),
        );
        let mut calls = Vec::new();
        let res = replay_stages(&plan, 5, &mut |s| {
            calls.push(s);
            let confirmed = s == 7;
            Ok(RunEvidence {
                seed: s,
                exit: BazelExit::Code(3),
                outcome: RunOutcome::Fail,
                activation_confirmed: confirmed,
                activation_state: Some(if confirmed {
                    "confirmed".to_string()
                } else {
                    "zero_sessions".to_string()
                }),
                evidence: Vec::new(),
            })
        })
        .unwrap();
        assert_eq!(calls, vec![7, 7, 7, 8]);
        match res.verdict {
            ReproVerdict::Inconclusive { ref reason } => {
                assert!(reason.contains("seed 8") && reason.contains("zero_sessions"), "{reason}");
            }
            ref other => panic!("expected inconclusive, got {other:?}"),
        }
    }

    #[test]
    fn ag_rust_07_bazel_timeout_secs_rejects_huge_bounds_without_panicking() {
        use clap::Parser;
        #[derive(Parser)]
        struct W {
            #[command(flatten)]
            a: ReproArgs,
        }

        assert!(W::try_parse_from(["repro", "c.json", "--bazel-timeout-secs", "0"]).is_err());
        assert!(W::try_parse_from([
            "repro",
            "c.json",
            "--bazel-timeout-secs",
            &u64::MAX.to_string(),
        ])
        .is_err());
        assert!(W::try_parse_from([
            "repro",
            "c.json",
            "--bazel-timeout-secs",
            &(MAX_BAZEL_TIMEOUT_SECS + 1).to_string(),
        ])
        .is_err());

        // Even if constructed directly without clap, `replay_to` validates bounds before spawning.
        let f = fixture("jvm", &["fail"]);
        let mut args = W::try_parse_from([
            "repro",
            &f.capsule.display().to_string(),
            "--dir",
            &f.ws.display().to_string(),
            "--bazel",
            &f.bazel.display().to_string(),
            "--agent-jar",
            &f.jar.display().to_string(),
        ])
        .unwrap()
        .a;
        args.bazel_replay.bazel_timeout_secs = u64::MAX;
        let cap = match prepare_repro_capsule(&args, &f.capsule).unwrap() {
            PreparedCapsule::BazelReplay(cap) => cap,
            other => panic!("expected BazelReplay, got {other:?}"),
        };
        let mut buf = Vec::new();
        let err = replay_to(&args, &f.capsule, &cap, None, &mut buf)
            .expect_err("overflowing timeout must return Err, not panic");
        assert!(err.to_string().contains("--bazel-timeout-secs"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn ag_rust_10_spawn_and_wait_kills_background_descendant_on_fast_exit() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempdir().unwrap();
        let ws = workspace(tmp.path());
        let pid_file = tmp.path().join("bazel_descendant.pid");
        let fake_bazel = tmp.path().join("fast_bazel");
        fs::write(
            &fake_bazel,
            format!(
                "#!/bin/sh\nsleep 30 </dev/null >/dev/null 2>&1 &\necho \"$!\" > \"{}\"\nexit 0\n",
                pid_file.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&fake_bazel, fs::Permissions::from_mode(0o755)).unwrap();
        let mut l = local(&ws, "/opt/rewind", Some("/opt/agent.jar"));
        l.bazel = Ok((fake_bazel, "--bazel".to_string()));
        let plan = plan_ok(&capsule(Some("//pkg:t"), BazelTargetKind::Jvm, 1), &l);
        let exit = spawn_and_wait(
            &plan,
            plan.seed,
            Duration::from_secs(10),
            &tmp.path().join("stdout.log"),
            &tmp.path().join("stderr.log"),
        );
        assert_eq!(exit, BazelExit::Code(0));
        let child_pid: i32 = fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
        let dead = (0..50).any(|_| {
            let ok = Command::new("kill")
                .args(["-0", &child_pid.to_string()])
                .status()
                .unwrap()
                .success();
            if !ok {
                true
            } else {
                std::thread::sleep(Duration::from_millis(20));
                false
            }
        });
        if !dead {
            let _ = Command::new("kill")
                .args(["-9", &child_pid.to_string()])
                .status();
        }
        assert!(dead, "Bazel child group descendant pid {child_pid} survived leader exit");
    }
}
