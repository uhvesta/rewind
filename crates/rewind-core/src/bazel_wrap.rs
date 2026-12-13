//! Bazel `--run_under` wrapper (`rewind bazel-wrap`).
//!
//! Detects whether a Bazel test binary is a JVM target (`.jar`, `java`, or a
//! `rules_java` / `rules_kotlin` / `rules_scala` wrapper stub) or a Python
//! target (`rules_python` stub, `.py`/`.pyz`, or `python` binary), injects the
//! appropriate Rewind instrumentation flags and environment variables, executes
//! the wrapped test command, and upholds Bazel's zero-pollution guarantee by
//! writing `rewind-bazel-capsule.json` into `TEST_UNDECLARED_OUTPUTS_DIR` only
//! when the run fails (or `always_emit_report` is enabled).

use anyhow::{bail, Context, Result};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const BAZEL_CAPSULE_SCHEMA_VERSION: &str = "rewind-bazel-capsule/v1";
pub const BAZEL_CAPSULE_FILENAME: &str = "rewind-bazel-capsule.json";

const STUB_SNIFF_BYTES: usize = 8192;
const EXCERPT_MAX_CHARS: usize = 8192;
const SECRET_KEY_PATTERNS: &[&str] = &[
    "password",
    "secret",
    "token",
    "key",
    "auth",
    "credential",
    "cookie",
];

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BazelTargetKind {
    Jvm,
    Python,
    #[default]
    Unknown,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BazelTestEnv {
    pub test_undeclared_outputs_dir: Option<PathBuf>,
    pub test_target: Option<String>,
    pub test_workspace: Option<String>,
    pub test_tmpdir: Option<PathBuf>,
    pub test_srcdir: Option<PathBuf>,
    pub test_shard_index: Option<u32>,
    pub test_total_shards: Option<u32>,
    pub test_bridge_test_only: Option<String>,
    pub existing_pythonpath: Option<String>,
    pub existing_java_tool_options: Option<String>,
    pub existing_pythonhashseed: Option<String>,
}

impl BazelTestEnv {
    /// Capture Bazel test environment variables from the current process.
    pub fn from_env() -> Self {
        let env: BTreeMap<String, String> = std::env::vars().collect();
        Self::from_map(&env)
    }

    /// Construct a `BazelTestEnv` from an explicit environment variable map.
    pub fn from_map(env: &BTreeMap<String, String>) -> Self {
        Self {
            test_undeclared_outputs_dir: non_empty_str(env, "TEST_UNDECLARED_OUTPUTS_DIR")
                .map(PathBuf::from),
            test_target: non_empty_str(env, "TEST_TARGET"),
            test_workspace: non_empty_str(env, "TEST_WORKSPACE"),
            test_tmpdir: non_empty_str(env, "TEST_TMPDIR").map(PathBuf::from),
            test_srcdir: non_empty_str(env, "TEST_SRCDIR").map(PathBuf::from),
            test_shard_index: non_empty_str(env, "TEST_SHARD_INDEX")
                .and_then(|s| s.parse::<u32>().ok()),
            test_total_shards: non_empty_str(env, "TEST_TOTAL_SHARDS")
                .and_then(|s| s.parse::<u32>().ok()),
            test_bridge_test_only: non_empty_str(env, "TEST_BRIDGE_TEST_ONLY"),
            existing_pythonpath: non_empty_str(env, "PYTHONPATH"),
            existing_java_tool_options: non_empty_str(env, "JAVA_TOOL_OPTIONS"),
            existing_pythonhashseed: non_empty_str(env, "PYTHONHASHSEED"),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BazelWrapConfig {
    pub seed: u64,
    pub strategy: String,
    pub agent_jar: Option<PathBuf>,
    pub rewindpy_path: Option<PathBuf>,
    pub runtime_override: Option<BazelTargetKind>,
    pub extra_jvm_args: Vec<String>,
    pub extra_env: BTreeMap<String, String>,
    pub always_emit_report: bool,
    pub test_command: Vec<String>,
}

impl Default for BazelWrapConfig {
    fn default() -> Self {
        Self {
            seed: 0,
            strategy: "pct".to_string(),
            agent_jar: None,
            rewindpy_path: None,
            runtime_override: None,
            extra_jvm_args: Vec::new(),
            extra_env: BTreeMap::new(),
            always_emit_report: false,
            test_command: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BazelWrappedInvocation {
    pub target_kind: BazelTargetKind,
    pub program: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub injected_args: Vec<String>,
    pub reproduce_command: String,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BazelProcessOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BazelCapsuleV1 {
    pub schema_version: String,
    pub timestamp_utc: String,
    pub test_target: Option<String>,
    pub test_workspace: Option<String>,
    pub runtime: BazelTargetKind,
    pub seed: u64,
    pub strategy: String,
    pub exit_code: i32,
    pub program: String,
    pub args: Vec<String>,
    pub injected_args: Vec<String>,
    pub env_keys: Vec<String>,
    pub redacted_env: BTreeMap<String, String>,
    pub stdout_excerpt: String,
    pub stderr_excerpt: String,
    pub reproduce_command: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BazelWrapReport {
    pub target_kind: BazelTargetKind,
    pub exit_code: i32,
    pub passed: bool,
    pub capsule_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub testlogs_capsule_path: Option<PathBuf>,
    pub cache_polluted: bool,
    pub reproduce_command: String,
    pub invocation: BazelWrappedInvocation,
}

/// Derive the durable `bazel-testlogs/.../test.outputs/rewind-bazel-capsule.json` path
/// corresponding to a Bazel `TEST_TARGET` label (e.g. `//pkg/sub:target`).
pub fn derive_bazel_testlogs_capsule_path(test_target: Option<&str>) -> Option<PathBuf> {
    let raw = test_target?.trim();
    let stripped = raw.strip_prefix("//").or_else(|| raw.split_once("//").map(|(_, r)| r))?;
    let (pkg, name) = match stripped.split_once(':') {
        Some((p, n)) if !n.trim().is_empty() => (p.trim(), n.trim()),
        _ => return None,
    };
    let mut path = PathBuf::from("bazel-testlogs");
    if !pkg.is_empty() {
        path.push(pkg);
    }
    path.push(name);
    path.push("test.outputs");
    path.push(BAZEL_CAPSULE_FILENAME);
    Some(path)
}

/// Detect whether a Bazel test command runs on the JVM, Python, or an unknown runtime.
pub fn detect_bazel_target_kind(
    test_command: &[String],
    override_kind: Option<BazelTargetKind>,
) -> BazelTargetKind {
    if let Some(kind) = override_kind {
        if kind != BazelTargetKind::Unknown {
            return kind;
        }
    }

    let Some(program) = test_command.first() else {
        return BazelTargetKind::Unknown;
    };
    if program.trim().is_empty() {
        return BazelTargetKind::Unknown;
    }

    let prog_path = Path::new(program);
    let file_name = prog_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    if file_name.ends_with(".jar")
        || file_name.ends_with("_deploy.jar")
        || file_name == "java"
        || file_name == "java.exe"
    {
        return BazelTargetKind::Jvm;
    }

    if file_name.ends_with(".py")
        || file_name.ends_with(".pyz")
        || file_name.starts_with("python")
    {
        return BazelTargetKind::Python;
    }

    if let Some(kind) = sniff_executable_file(prog_path) {
        return kind;
    }

    let sibling_jar = PathBuf::from(format!("{program}.jar"));
    let sibling_deploy_jar = PathBuf::from(format!("{program}_deploy.jar"));
    if sibling_jar.is_file() || sibling_deploy_jar.is_file() {
        return BazelTargetKind::Jvm;
    }

    for arg in &test_command[1..] {
        let lower = arg.to_ascii_lowercase();
        if arg == "-jar"
            || arg == "-cp"
            || arg == "-classpath"
            || lower.ends_with(".jar")
        {
            return BazelTargetKind::Jvm;
        }
        if lower.ends_with(".py") || lower.ends_with(".pyz") {
            return BazelTargetKind::Python;
        }
    }

    BazelTargetKind::Unknown
}

/// Build the wrapped command, injected arguments, and environment for a Bazel test invocation.
pub fn build_bazel_wrap_invocation(
    cfg: &BazelWrapConfig,
    bazel_env: &BazelTestEnv,
) -> Result<BazelWrappedInvocation> {
    if cfg.test_command.is_empty() || cfg.test_command[0].trim().is_empty() {
        bail!("bazel-wrap requires a non-empty test command");
    }

    let target_kind = detect_bazel_target_kind(&cfg.test_command, cfg.runtime_override);
    let target_label = bazel_env.test_target.as_deref().unwrap_or("//...");
    let agent_flag = cfg
        .agent_jar
        .as_ref()
        .map(|p| format!(" --agent-jar {}", p.display()))
        .unwrap_or_default();
    let reproduce_command = format!(
        "bazel test {target_label} --run_under=\"rewind bazel-wrap{agent_flag} --seed {} --strategy {} --\"",
        cfg.seed, cfg.strategy
    );

    let original_program = cfg.test_command[0].clone();
    let original_args = cfg.test_command[1..].to_vec();
    let mut program = original_program.clone();
    let mut args = original_args.clone();
    let mut env = BTreeMap::new();
    let mut injected_args = Vec::new();

    match target_kind {
        BazelTargetKind::Jvm => {
            let resolved_agent = resolve_agent_jar(cfg);
            let mut jvm_flags = Vec::new();
            if let Some(ref jar) = resolved_agent {
                jvm_flags.push(format!("-javaagent:{}", jar.display()));
            }
            jvm_flags.push("-Drewind.active=true".to_string());
            jvm_flags.push(format!("-Drewind.seed={}", cfg.seed));
            jvm_flags.push(format!("-Drewind.strategy={}", cfg.strategy));
            jvm_flags.extend(cfg.extra_jvm_args.iter().cloned());

            let prog_name = Path::new(&original_program)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();

            if prog_name.ends_with(".jar") {
                program = "java".to_string();
                let mut wrapped = jvm_flags.clone();
                wrapped.push("-jar".to_string());
                wrapped.push(original_program);
                wrapped.extend(original_args);
                args = wrapped;
                injected_args = jvm_flags;
            } else if prog_name == "java" || prog_name == "java.exe" {
                let mut wrapped = jvm_flags.clone();
                wrapped.extend(original_args);
                args = wrapped;
                injected_args = jvm_flags;
            } else {
                let stub_flags: Vec<String> = jvm_flags
                    .iter()
                    .map(|flag| format!("--jvm_flag={flag}"))
                    .collect();
                let mut wrapped = stub_flags.clone();
                wrapped.extend(original_args);
                args = wrapped;
                injected_args = stub_flags;
                env.insert("REWIND_SEED".to_string(), cfg.seed.to_string());
                env.insert("REWIND_STRATEGY".to_string(), cfg.strategy.clone());
                env.insert("REWIND_ACTIVE".to_string(), "1".to_string());
                if let Some(ref jar) = resolved_agent {
                    env.insert("REWIND_AGENT_JAR".to_string(), jar.display().to_string());
                }
            }
        }
        BazelTargetKind::Python => {
            env.insert("REWINDPY_AUTO_PATCH".to_string(), "1".to_string());
            env.insert("REWIND_SEED".to_string(), cfg.seed.to_string());
            env.insert("REWIND_STRATEGY".to_string(), cfg.strategy.clone());

            if bazel_env.existing_pythonhashseed.is_none() {
                let derived_hash_seed = (cfg.seed % 4_294_967_295).max(1);
                env.insert("PYTHONHASHSEED".to_string(), derived_hash_seed.to_string());
            }

            if let Some(rewindpy_dir) = resolve_rewindpy_path(cfg) {
                let sep = if cfg!(windows) { ";" } else { ":" };
                let pythonpath = match bazel_env.existing_pythonpath.as_deref() {
                    Some(existing) if !existing.trim().is_empty() => {
                        format!("{}{sep}{existing}", rewindpy_dir.display())
                    }
                    _ => rewindpy_dir.display().to_string(),
                };
                env.insert("PYTHONPATH".to_string(), pythonpath);
            }
        }
        BazelTargetKind::Unknown => {}
    }

    for (key, value) in &cfg.extra_env {
        env.insert(key.clone(), value.clone());
    }

    Ok(BazelWrappedInvocation {
        target_kind,
        program,
        args,
        env,
        injected_args,
        reproduce_command,
    })
}

/// Execute a Bazel-wrapped test invocation using a custom process runner.
pub fn run_bazel_wrap_with<F>(
    cfg: &BazelWrapConfig,
    bazel_env: &BazelTestEnv,
    runner: F,
) -> Result<BazelWrapReport>
where
    F: FnOnce(&BazelWrappedInvocation) -> Result<BazelProcessOutput>,
{
    let invocation = build_bazel_wrap_invocation(cfg, bazel_env)?;
    let output = runner(&invocation)?;
    let passed = output.exit_code == 0;
    let mut capsule_path = None;

    if passed && !cfg.always_emit_report {
        if let Some(ref dir) = bazel_env.test_undeclared_outputs_dir {
            let stale_path = dir.join(BAZEL_CAPSULE_FILENAME);
            if stale_path.exists() {
                fs::remove_file(&stale_path).with_context(|| {
                    format!(
                        "failed to remove stale Bazel capsule {}",
                        stale_path.display()
                    )
                })?;
            }
        }
    } else if let Some(ref dir) = bazel_env.test_undeclared_outputs_dir {
        fs::create_dir_all(dir).with_context(|| {
            format!(
                "failed to create TEST_UNDECLARED_OUTPUTS_DIR {}",
                dir.display()
            )
        })?;
        let capsule = build_bazel_capsule_v1(cfg, bazel_env, &invocation, &output);
        let path = dir.join(BAZEL_CAPSULE_FILENAME);
        let json = serde_json::to_string_pretty(&capsule)
            .context("failed to serialize BazelCapsuleV1")?;
        fs::write(&path, format!("{json}\n"))
            .with_context(|| format!("failed to write Bazel capsule {}", path.display()))?;
        capsule_path = Some(path);
    }

    let testlogs_capsule_path = if capsule_path.is_some() {
        derive_bazel_testlogs_capsule_path(bazel_env.test_target.as_deref())
    } else {
        None
    };

    Ok(BazelWrapReport {
        target_kind: invocation.target_kind,
        exit_code: output.exit_code,
        passed,
        capsule_path,
        testlogs_capsule_path,
        cache_polluted: false,
        reproduce_command: invocation.reproduce_command.clone(),
        invocation,
    })
}

/// Execute a Bazel-wrapped test invocation against the real OS process and environment.
pub fn run_bazel_wrap(cfg: &BazelWrapConfig) -> Result<BazelWrapReport> {
    let bazel_env = BazelTestEnv::from_env();
    run_bazel_wrap_with(cfg, &bazel_env, |invocation| {
        let output = Command::new(&invocation.program)
            .args(&invocation.args)
            .envs(&invocation.env)
            .output()
            .with_context(|| format!("failed to spawn Bazel test command {}", invocation.program))?;

        let _ = std::io::Write::write_all(&mut std::io::stdout(), &output.stdout);
        let _ = std::io::Write::write_all(&mut std::io::stderr(), &output.stderr);

        Ok(BazelProcessOutput {
            exit_code: output.status.code().unwrap_or(1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    })
}

fn non_empty_str(env: &BTreeMap<String, String>, key: &str) -> Option<String> {
    env.get(key)
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn sniff_executable_file(path: &Path) -> Option<BazelTargetKind> {
    let file = fs::File::open(path).ok()?;
    let mut buf = Vec::new();
    file.take(STUB_SNIFF_BYTES as u64)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.is_empty() {
        return None;
    }

    let text = String::from_utf8_lossy(&buf);
    let first_line = text.lines().next().unwrap_or("");
    if first_line.starts_with("#!") && first_line.to_ascii_lowercase().contains("python") {
        return Some(BazelTargetKind::Python);
    }

    const PYTHON_MARKERS: &[&str] = &[
        "PYTHON_BINARY",
        "rules_python",
        "PYTHONPATH",
        "py_test",
        "zipimport",
    ];
    if PYTHON_MARKERS.iter().any(|marker| text.contains(marker)) {
        return Some(BazelTargetKind::Python);
    }

    const JVM_MARKERS: &[&str] = &[
        "JAVABIN",
        "java_stub_template",
        "JVM_FLAGS",
        "CLASSPATH",
        "exec \"$JAVABIN\"",
        "exec $JAVABIN",
        "java -cp",
        "-classpath",
        "-jar ",
    ];
    if JVM_MARKERS.iter().any(|marker| text.contains(marker)) {
        return Some(BazelTargetKind::Jvm);
    }

    None
}

fn resolve_agent_jar(cfg: &BazelWrapConfig) -> Option<PathBuf> {
    if let Some(ref jar) = cfg.agent_jar {
        return Some(jar.clone());
    }
    if let Some(env_jar) = std::env::var_os("REWIND_AGENT_JAR").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(env_jar));
    }
    std::env::var_os("REWIND_HOME")
        .filter(|v| !v.is_empty())
        .map(|home| PathBuf::from(home).join("lib").join("rewind-agent-all.jar"))
        .filter(|p| p.is_file())
}

fn resolve_rewindpy_path(cfg: &BazelWrapConfig) -> Option<PathBuf> {
    if let Some(ref path) = cfg.rewindpy_path {
        return Some(path.clone());
    }
    if let Some(env_path) = std::env::var_os("REWINDPY_PATH").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(env_path));
    }
    std::env::var_os("REWIND_HOME")
        .filter(|v| !v.is_empty())
        .map(|home| PathBuf::from(home).join("python").join("src"))
        .filter(|p| p.is_dir())
}

fn build_bazel_capsule_v1(
    cfg: &BazelWrapConfig,
    bazel_env: &BazelTestEnv,
    invocation: &BazelWrappedInvocation,
    output: &BazelProcessOutput,
) -> BazelCapsuleV1 {
    let env_keys: Vec<String> = invocation.env.keys().cloned().collect();
    let mut redacted_env = BTreeMap::new();
    for (key, value) in &invocation.env {
        redacted_env.insert(key.clone(), redact_env_value(key, value));
    }

    BazelCapsuleV1 {
        schema_version: BAZEL_CAPSULE_SCHEMA_VERSION.to_string(),
        timestamp_utc: Utc::now().to_rfc3339(),
        test_target: bazel_env.test_target.clone(),
        test_workspace: bazel_env.test_workspace.clone(),
        runtime: invocation.target_kind,
        seed: cfg.seed,
        strategy: cfg.strategy.clone(),
        exit_code: output.exit_code,
        program: invocation.program.clone(),
        args: invocation.args.clone(),
        injected_args: invocation.injected_args.clone(),
        env_keys,
        redacted_env,
        stdout_excerpt: excerpt_text(&output.stdout, EXCERPT_MAX_CHARS),
        stderr_excerpt: excerpt_text(&output.stderr, EXCERPT_MAX_CHARS),
        reproduce_command: invocation.reproduce_command.clone(),
    }
}

fn is_sensitive_env_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    SECRET_KEY_PATTERNS
        .iter()
        .any(|pattern| lower.contains(pattern))
}

fn redact_env_value(key: &str, value: &str) -> String {
    if is_sensitive_env_key(key) {
        let digest = Sha256::digest(value.as_bytes());
        format!("sha256:{}", hex::encode(digest))
    } else {
        value.to_string()
    }
}

fn excerpt_text(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{collected}\n...[truncated]")
    } else {
        collected
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn detects_jvm_stub_jar_and_java_binary() {
        let dir = TempDir::new().unwrap();

        let stub_path = dir.path().join("MyJavaTest");
        fs::write(
            &stub_path,
            "#!/bin/bash\n# java_stub_template\nJAVABIN=${JAVABIN:-java}\nexec \"$JAVABIN\" $JVM_FLAGS \"$@\"\n",
        )
        .unwrap();
        assert_eq!(
            detect_bazel_target_kind(&[stub_path.display().to_string()], None),
            BazelTargetKind::Jvm
        );

        assert_eq!(
            detect_bazel_target_kind(&["/tmp/foo_deploy.jar".to_string()], None),
            BazelTargetKind::Jvm
        );
        assert_eq!(
            detect_bazel_target_kind(&["/usr/bin/java".to_string(), "-version".to_string()], None),
            BazelTargetKind::Jvm
        );
    }

    #[test]
    fn detects_python_shebang_rules_python_and_unknown() {
        let dir = TempDir::new().unwrap();

        let shebang_py = dir.path().join("shebang_test");
        fs::write(&shebang_py, "#!/usr/bin/env python3\nimport unittest\n").unwrap();
        assert_eq!(
            detect_bazel_target_kind(&[shebang_py.display().to_string()], None),
            BazelTargetKind::Python
        );

        let rules_py = dir.path().join("bazel_py_stub");
        fs::write(
            &rules_py,
            "#!/bin/sh\n# generated by rules_python\nexport PYTHONPATH=/tmp/runfiles\n",
        )
        .unwrap();
        assert_eq!(
            detect_bazel_target_kind(&[rules_py.display().to_string()], None),
            BazelTargetKind::Python
        );

        let native_bin = dir.path().join("cc_test_bin");
        fs::write(&native_bin, b"\x7fELF\x02\x01\x01\x00native").unwrap();
        assert_eq!(
            detect_bazel_target_kind(&[native_bin.display().to_string()], None),
            BazelTargetKind::Unknown
        );
        assert_eq!(
            detect_bazel_target_kind(
                &[native_bin.display().to_string()],
                Some(BazelTargetKind::Jvm),
            ),
            BazelTargetKind::Jvm
        );
    }

    #[test]
    fn builds_jvm_invocations_for_stub_jar_and_java() {
        let dir = TempDir::new().unwrap();
        let stub_path = dir.path().join("ServiceTest");
        fs::write(&stub_path, "#!/bin/bash\nJAVABIN=java\nexec \"$JAVABIN\" \"$@\"\n").unwrap();

        let agent_jar = PathBuf::from("/opt/rewind/rewind-agent-all.jar");
        let bazel_env = BazelTestEnv {
            test_target: Some("//pkg:service_test".to_string()),
            ..Default::default()
        };

        // (c) Bazel wrapper stub
        let stub_cfg = BazelWrapConfig {
            seed: 42,
            strategy: "pct".to_string(),
            agent_jar: Some(agent_jar.clone()),
            extra_jvm_args: vec!["-Xmx512m".to_string()],
            test_command: vec![
                stub_path.display().to_string(),
                "--test_filter=Foo".to_string(),
            ],
            ..Default::default()
        };
        let stub_inv = build_bazel_wrap_invocation(&stub_cfg, &bazel_env).unwrap();
        assert_eq!(stub_inv.target_kind, BazelTargetKind::Jvm);
        assert_eq!(stub_inv.program, stub_path.display().to_string());
        assert_eq!(
            stub_inv.args,
            vec![
                "--jvm_flag=-javaagent:/opt/rewind/rewind-agent-all.jar",
                "--jvm_flag=-Drewind.active=true",
                "--jvm_flag=-Drewind.seed=42",
                "--jvm_flag=-Drewind.strategy=pct",
                "--jvm_flag=-Xmx512m",
                "--test_filter=Foo",
            ]
        );
        assert_eq!(stub_inv.env.get("REWIND_SEED").map(String::as_str), Some("42"));
        assert_eq!(stub_inv.env.get("REWIND_STRATEGY").map(String::as_str), Some("pct"));
        assert_eq!(stub_inv.env.get("REWIND_ACTIVE").map(String::as_str), Some("1"));
        assert_eq!(
            stub_inv.env.get("REWIND_AGENT_JAR").map(String::as_str),
            Some("/opt/rewind/rewind-agent-all.jar")
        );

        // (a) Direct .jar
        let jar_cfg = BazelWrapConfig {
            seed: 7,
            agent_jar: Some(agent_jar.clone()),
            test_command: vec!["/tmp/test_deploy.jar".to_string(), "--fast".to_string()],
            ..Default::default()
        };
        let jar_inv = build_bazel_wrap_invocation(&jar_cfg, &bazel_env).unwrap();
        assert_eq!(jar_inv.program, "java");
        assert_eq!(
            jar_inv.args,
            vec![
                "-javaagent:/opt/rewind/rewind-agent-all.jar",
                "-Drewind.active=true",
                "-Drewind.seed=7",
                "-Drewind.strategy=pct",
                "-jar",
                "/tmp/test_deploy.jar",
                "--fast",
            ]
        );

        // (b) Direct java binary
        let java_cfg = BazelWrapConfig {
            seed: 9,
            agent_jar: Some(agent_jar),
            test_command: vec![
                "/usr/bin/java".to_string(),
                "-cp".to_string(),
                "app.jar".to_string(),
                "Main".to_string(),
            ],
            ..Default::default()
        };
        let java_inv = build_bazel_wrap_invocation(&java_cfg, &bazel_env).unwrap();
        assert_eq!(java_inv.program, "/usr/bin/java");
        assert_eq!(
            java_inv.args,
            vec![
                "-javaagent:/opt/rewind/rewind-agent-all.jar",
                "-Drewind.active=true",
                "-Drewind.seed=9",
                "-Drewind.strategy=pct",
                "-cp",
                "app.jar",
                "Main",
            ]
        );
    }

    #[test]
    fn builds_python_invocation_with_and_without_existing_pythonpath() {
        let sep = if cfg!(windows) { ";" } else { ":" };
        let rewindpy = PathBuf::from("/opt/rewind/python/src");

        let cfg = BazelWrapConfig {
            seed: 0,
            strategy: "pct".to_string(),
            rewindpy_path: Some(rewindpy.clone()),
            test_command: vec!["/tmp/my_test.py".to_string(), "-k".to_string(), "race".to_string()],
            ..Default::default()
        };

        let empty_env = BazelTestEnv::default();
        let inv_empty = build_bazel_wrap_invocation(&cfg, &empty_env).unwrap();
        assert_eq!(inv_empty.target_kind, BazelTargetKind::Python);
        assert_eq!(
            inv_empty.env.get("REWINDPY_AUTO_PATCH").map(String::as_str),
            Some("1")
        );
        assert_eq!(
            inv_empty.env.get("PYTHONPATH").map(String::as_str),
            Some("/opt/rewind/python/src")
        );
        assert_eq!(
            inv_empty.env.get("PYTHONHASHSEED").map(String::as_str),
            Some("1")
        );

        let populated_env = BazelTestEnv {
            existing_pythonpath: Some("/runfiles/dep_a:/runfiles/dep_b".to_string()),
            existing_pythonhashseed: Some("99".to_string()),
            ..Default::default()
        };
        let inv_pop = build_bazel_wrap_invocation(&cfg, &populated_env).unwrap();
        assert_eq!(
            inv_pop.env.get("PYTHONPATH").map(String::as_str),
            Some(format!("/opt/rewind/python/src{sep}/runfiles/dep_a:/runfiles/dep_b").as_str())
        );
        assert!(!inv_pop.env.contains_key("PYTHONHASHSEED"));
    }

    #[test]
    fn pass_run_writes_zero_files_and_removes_stale_capsule() {
        let dir = TempDir::new().unwrap();
        let undeclared_dir = dir.path().join("undeclared");
        fs::create_dir_all(&undeclared_dir).unwrap();
        let stale = undeclared_dir.join(BAZEL_CAPSULE_FILENAME);
        fs::write(&stale, "{}").unwrap();

        let bazel_env = BazelTestEnv {
            test_undeclared_outputs_dir: Some(undeclared_dir.clone()),
            test_target: Some("//pkg:passing_test".to_string()),
            ..Default::default()
        };
        let cfg = BazelWrapConfig {
            seed: 12,
            test_command: vec!["/tmp/passing_test.py".to_string()],
            ..Default::default()
        };

        let report = run_bazel_wrap_with(&cfg, &bazel_env, |_| {
            Ok(BazelProcessOutput {
                exit_code: 0,
                stdout: "OK".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();

        assert!(report.passed);
        assert_eq!(report.exit_code, 0);
        assert!(report.capsule_path.is_none());
        assert!(!report.cache_polluted);
        assert!(!stale.exists());
        assert_eq!(fs::read_dir(&undeclared_dir).unwrap().count(), 0);
    }

    #[test]
    fn fail_run_writes_redacted_capsule_v1_with_reproduce_command() {
        let dir = TempDir::new().unwrap();
        let undeclared_dir = dir.path().join("undeclared");

        let bazel_env = BazelTestEnv {
            test_undeclared_outputs_dir: Some(undeclared_dir.clone()),
            test_target: Some("//pkg:flaky_test".to_string()),
            test_workspace: Some("my_repo".to_string()),
            ..Default::default()
        };

        let mut extra_env = BTreeMap::new();
        extra_env.insert("API_SECRET_TOKEN".to_string(), "super-secret-value".to_string());
        extra_env.insert("PUBLIC_MODE".to_string(), "ci".to_string());

        let cfg = BazelWrapConfig {
            seed: 1337,
            strategy: "pct".to_string(),
            extra_env,
            test_command: vec!["/tmp/flaky_test_deploy.jar".to_string()],
            ..Default::default()
        };

        let report = run_bazel_wrap_with(&cfg, &bazel_env, |_| {
            Ok(BazelProcessOutput {
                exit_code: 1,
                stdout: "running test".to_string(),
                stderr: "AssertionError: race detected".to_string(),
            })
        })
        .unwrap();

        assert!(!report.passed);
        assert_eq!(report.exit_code, 1);
        assert!(!report.cache_polluted);
        let capsule_path = report.capsule_path.expect("capsule should be emitted on failure");
        assert_eq!(capsule_path, undeclared_dir.join(BAZEL_CAPSULE_FILENAME));

        let raw = fs::read_to_string(&capsule_path).unwrap();
        assert!(!raw.contains("super-secret-value"));

        let parsed: BazelCapsuleV1 = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed.schema_version, BAZEL_CAPSULE_SCHEMA_VERSION);
        assert_eq!(parsed.test_target.as_deref(), Some("//pkg:flaky_test"));
        assert_eq!(parsed.test_workspace.as_deref(), Some("my_repo"));
        assert_eq!(parsed.runtime, BazelTargetKind::Jvm);
        assert_eq!(parsed.seed, 1337);
        assert_eq!(parsed.exit_code, 1);
        assert!(parsed.reproduce_command.contains("//pkg:flaky_test"));
        assert!(parsed.reproduce_command.contains("--seed 1337"));
        assert_eq!(
            parsed.redacted_env.get("PUBLIC_MODE").map(String::as_str),
            Some("ci")
        );
        let expected_hash = format!(
            "sha256:{}",
            hex::encode(Sha256::digest(b"super-secret-value"))
        );
        assert_eq!(
            parsed.redacted_env.get("API_SECRET_TOKEN"),
            Some(&expected_hash)
        );
    }
}
