//! Task input-allowlist verifier, fingerprint diffing, and annotation advisor.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::build_snapshot::{
    build_vm_offline_plan_for_host, build_vm_verify_inputs_plan_for_host,
    execute_offline_build_with,
};
use crate::gradle::apply_snapshot_command_spec;
use crate::jdk_toolchain::{default_toolchains_root, JdkArch};
use crate::snapshot::{
    CapabilityProber, HostCapabilityProber, SnapshotCommandSpec, DEFAULT_VM_WORKSPACE,
};
use crate::verify_cache::{
    resolve_gradlew, GradleInvocation, GradleInvocationOutput, TempDirGuard,
};

/// Isolation mechanism used to enforce declared task inputs.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SandboxMode {
    /// Automatically pick the strongest usable sandbox on the host, falling back to `symlink`.
    #[default]
    Auto,
    /// Populate an isolated temporary directory with symlinks only to scaffolding and declared inputs.
    Symlink,
    /// Use macOS `sandbox-exec` (Seatbelt) denying reads outside the allowlist in `project_dir`.
    SandboxExec,
    /// Use Linux `bwrap` (bubblewrap) hiding `project_dir` behind the allowlisted workspace.
    Bwrap,
}

/// Configuration for [`verify_task_inputs`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifyInputsConfig {
    pub project_dir: PathBuf,
    pub task: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprints_path: Option<PathBuf>,
    #[serde(default)]
    pub sandbox_mode: SandboxMode,
    #[serde(default)]
    pub gradle_args: Vec<String>,
    #[serde(default)]
    pub extra_allowed_paths: Vec<PathBuf>,
    #[serde(default)]
    pub use_vm: bool,
    #[serde(default)]
    pub vm_offline: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub criu_vm: Option<String>,
}

impl Default for VerifyInputsConfig {
    fn default() -> Self {
        Self {
            project_dir: PathBuf::from("."),
            task: String::new(),
            fingerprints_path: None,
            sandbox_mode: SandboxMode::Auto,
            gradle_args: Vec::new(),
            extra_allowed_paths: Vec::new(),
            use_vm: false,
            vm_offline: false,
            criu_vm: None,
        }
    }
}

/// Missing undeclared input detected during sandboxed task execution.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MissingInputFinding {
    pub missing_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_project_path: Option<String>,
    pub exists_in_project: bool,
    pub suggested_fix: String,
}

/// Result of verifying a task's declared inputs in an isolated allowlist workspace.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifyInputsReport {
    pub task: String,
    pub sandbox_mode_requested: SandboxMode,
    pub sandbox_mode_used: SandboxMode,
    pub manifest_source: String,
    pub declared_inputs: Vec<String>,
    pub symlinked_inputs: Vec<String>,
    pub symlinked_scaffolding: Vec<String>,
    pub passed: bool,
    pub exit_code: i32,
    pub missing_inputs: Vec<MissingInputFinding>,
    pub suggested_fixes: Vec<String>,
    pub stdout_excerpt: String,
    pub stderr_excerpt: String,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vm_isolation_note: Option<String>,
}

/// Per-file change in task inputs between two fingerprint snapshots.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InputFileDiff {
    pub path: String,
    pub change_kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_sha256: Option<String>,
}

/// Per-property change in task input properties between two fingerprint snapshots.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InputPropertyDiff {
    pub key: String,
    pub change_kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_value: Option<String>,
}

/// Per-dependency hash change between two fingerprint snapshots.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DependencyHashDiff {
    pub coordinate: String,
    pub change_kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_sha256: Option<String>,
}

/// Absolute host-path leak recorded on a task input property.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AbsolutePathLeakInfo {
    pub property_key: String,
    pub matched_kind: String,
    pub value: String,
}

/// Aggregated input differences for a single Gradle task.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskInputDiff {
    pub task_path: String,
    pub status: String,
    pub outcome: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub explain_miss_kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub explain_summary: Option<String>,
    pub changed_input_files: Vec<InputFileDiff>,
    pub changed_input_properties: Vec<InputPropertyDiff>,
    pub changed_dependencies: Vec<DependencyHashDiff>,
    pub absolute_path_leaks: Vec<AbsolutePathLeakInfo>,
}

/// Report produced by [`diff_build_inputs`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffBuildInputsReport {
    pub baseline_path: String,
    pub current_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub explain_path: Option<String>,
    pub total_tasks: usize,
    pub tasks_with_changes: usize,
    pub changed_input_files_count: usize,
    pub changed_input_properties_count: usize,
    pub changed_dependencies_count: usize,
    pub absolute_path_leaks_count: usize,
    pub task_diffs: Vec<TaskInputDiff>,
    pub summary: String,
}

/// Actionable Gradle annotation or DSL suggestion for a task.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AnnotationSuggestion {
    pub task_path: String,
    pub finding_kind: String,
    pub annotation: String,
    pub reason: String,
    pub kotlin_snippet: String,
    pub groovy_snippet: String,
}

/// Report produced by [`suggest_task_annotations`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SuggestAnnotationsReport {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hermeticity_report_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fingerprints_path: Option<String>,
    pub total_suggestions: usize,
    pub suggestions: Vec<AnnotationSuggestion>,
    pub summary: String,
}

#[derive(Clone, Debug, Default)]
struct ParsedInputFile {
    size: u64,
    mtime_millis: u64,
    sha256: Option<String>,
}

#[derive(Clone, Debug, Default)]
struct ParsedTaskFingerprint {
    has_actions: bool,
    outcome: String,
    input_properties: BTreeMap<String, String>,
    input_files: BTreeMap<String, ParsedInputFile>,
    dependency_hashes: BTreeMap<String, String>,
    absolute_path_leaks: Vec<AbsolutePathLeakInfo>,
}

fn normalize_slash_path(raw: &str) -> String {
    raw.trim()
        .replace('\\', "/")
        .trim_start_matches("./")
        .to_string()
}

fn task_matches(candidate: &str, requested: &str) -> bool {
    if candidate == requested {
        return true;
    }
    let norm_cand = candidate.trim_start_matches(':');
    let norm_req = requested.trim_start_matches(':');
    norm_cand == norm_req
}

fn resolve_manifest_path(project_dir: &Path, explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(p) = explicit {
        if !p.is_file() {
            bail!("manifest file not found: '{}'", p.display());
        }
        return Ok(p.to_path_buf());
    }

    let candidates = [
        project_dir.join("build/reports/rewind/cache-fingerprints.json"),
        project_dir.join("build/reports/rewind/task-io-manifest.json"),
        project_dir.join(".rewind/task-io-manifest.json"),
    ];
    for c in candidates {
        if c.is_file() {
            return Ok(c);
        }
    }
    bail!(
        "no cache-fingerprints.json or task-io-manifest.json found in '{}'",
        project_dir.display()
    )
}

fn parse_input_files_value(val: Option<&Value>) -> BTreeMap<String, ParsedInputFile> {
    let mut map = BTreeMap::new();
    let Some(val) = val else {
        return map;
    };
    match val {
        Value::Array(items) => {
            for item in items {
                match item {
                    Value::String(s) => {
                        let p = normalize_slash_path(s);
                        map.insert(p, ParsedInputFile::default());
                    }
                    Value::Object(obj) => {
                        if let Some(raw_path) = obj.get("path").and_then(|v| v.as_str()) {
                            let p = normalize_slash_path(raw_path);
                            map.insert(
                                p,
                                ParsedInputFile {
                                    size: obj.get("size").and_then(|v| v.as_u64()).unwrap_or(0),
                                    mtime_millis: obj
                                        .get("mtimeMillis")
                                        .and_then(|v| v.as_u64())
                                        .unwrap_or(0),
                                    sha256: obj
                                        .get("sha256")
                                        .and_then(|v| v.as_str())
                                        .map(ToString::to_string),
                                },
                            );
                        }
                    }
                    _ => {}
                }
            }
        }
        Value::Object(obj) => {
            for (k, v) in obj {
                let p = normalize_slash_path(k);
                match v {
                    Value::String(sha) => {
                        map.insert(
                            p,
                            ParsedInputFile {
                                sha256: Some(sha.clone()),
                                ..Default::default()
                            },
                        );
                    }
                    Value::Object(fobj) => {
                        map.insert(
                            p,
                            ParsedInputFile {
                                size: fobj.get("size").and_then(|x| x.as_u64()).unwrap_or(0),
                                mtime_millis: fobj
                                    .get("mtimeMillis")
                                    .and_then(|x| x.as_u64())
                                    .unwrap_or(0),
                                sha256: fobj
                                    .get("sha256")
                                    .and_then(|x| x.as_str())
                                    .map(ToString::to_string),
                            },
                        );
                    }
                    _ => {
                        map.insert(p, ParsedInputFile::default());
                    }
                }
            }
        }
        _ => {}
    }
    map
}

fn parse_string_map(val: Option<&Value>) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let Some(obj) = val.and_then(|v| v.as_object()) else {
        return map;
    };
    for (k, v) in obj {
        let s = match v {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        map.insert(k.clone(), s);
    }
    map
}

fn parse_leaks(val: Option<&Value>) -> Vec<AbsolutePathLeakInfo> {
    let Some(arr) = val.and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|item| {
            let obj = item.as_object()?;
            let property_key = obj.get("propertyKey")?.as_str()?.to_string();
            let matched_kind = obj
                .get("matchedKind")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let value = obj
                .get("value")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            Some(AbsolutePathLeakInfo {
                property_key,
                matched_kind,
                value,
            })
        })
        .collect()
}

fn parse_fingerprints_or_manifest(path: &Path) -> Result<BTreeMap<String, ParsedTaskFingerprint>> {
    let raw = fs::read_to_string(path)
        .with_context(|| format!("failed to read '{}'", path.display()))?;
    let root: Value = serde_json::from_str(&raw)
        .with_context(|| format!("failed to parse JSON '{}'", path.display()))?;
    let tasks_arr = root
        .get("tasks")
        .and_then(|v| v.as_array())
        .with_context(|| format!("missing 'tasks' array in '{}'", path.display()))?;

    let shared_hashes = parse_string_map(root.get("dependencyHashes"));
    let mut by_task = BTreeMap::new();
    for item in tasks_arr {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(task_path) = obj.get("taskPath").and_then(|v| v.as_str()) else {
            continue;
        };
        let parsed = ParsedTaskFingerprint {
            has_actions: obj
                .get("hasActions")
                .and_then(|v| v.as_bool())
                .unwrap_or(true),
            outcome: obj
                .get("outcome")
                .and_then(|v| v.as_str())
                .unwrap_or("UNKNOWN")
                .to_string(),
            input_properties: parse_string_map(obj.get("inputProperties")),
            input_files: parse_input_files_value(obj.get("inputFiles")),
            dependency_hashes: {
                let mut hashes = shared_hashes.clone();
                hashes.extend(parse_string_map(obj.get("dependencyHashes")));
                hashes
            },
            absolute_path_leaks: parse_leaks(obj.get("absolutePathLeaks")),
        };
        by_task.insert(task_path.to_string(), parsed);
    }
    Ok(by_task)
}

fn load_declared_inputs_for_task(
    project_dir: &Path,
    task: &str,
    explicit_manifest: Option<&Path>,
) -> Result<(PathBuf, Vec<String>)> {
    let manifest_path = resolve_manifest_path(project_dir, explicit_manifest)?;
    let tasks = parse_fingerprints_or_manifest(&manifest_path)?;
    let matched = tasks
        .iter()
        .find(|(k, _)| task_matches(k, task))
        .map(|(_, v)| v);
    let Some(task_fp) = matched else {
        bail!(
            "task '{}' not found in manifest '{}'",
            task,
            manifest_path.display()
        );
    };

    let inputs: Vec<String> = task_fp.input_files.keys().cloned().collect();
    Ok((manifest_path, inputs))
}

fn create_symlink_or_copy(src: &Path, dst: &Path) -> Result<()> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create parent '{}'", parent.display()))?;
    }
    if dst.exists() || fs::symlink_metadata(dst).is_ok() {
        return Ok(());
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(src, dst).with_context(|| {
            format!(
                "failed to symlink '{}' -> '{}'",
                dst.display(),
                src.display()
            )
        })?;
    }
    #[cfg(not(unix))]
    {
        if src.is_dir() {
            fs::create_dir_all(dst)?;
        } else if src.is_file() {
            fs::copy(src, dst)?;
        }
    }
    Ok(())
}

fn is_scaffolding_filename(name: &str) -> bool {
    matches!(
        name,
        "settings.gradle"
            | "settings.gradle.kts"
            | "build.gradle"
            | "build.gradle.kts"
            | "gradle.properties"
            | "gradlew"
            | "gradlew.bat"
    )
}

fn populate_scaffolding_symlinks(
    project_dir: &Path,
    sandbox_dir: &Path,
    recorded: &mut BTreeSet<String>,
    allowlisted_real_paths: &mut BTreeSet<PathBuf>,
) -> Result<()> {
    let walker = walkdir::WalkDir::new(project_dir)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            if e.depth() == 0 {
                return true;
            }
            !crate::verify_cache::should_skip_copy_entry(
                project_dir,
                e.path(),
                e.file_type().is_dir(),
            )
        });

    for entry in walker {
        let entry = entry?;
        if !entry.file_type().is_file() {
            continue;
        }
        let Ok(rel) = entry.path().strip_prefix(project_dir) else {
            continue;
        };
        let rel_norm = normalize_slash_path(&rel.to_string_lossy());
        let file_name = entry.file_name().to_string_lossy();

        let in_gradle_dir = rel_norm.starts_with("gradle/");
        let in_build_src = rel_norm.starts_with("buildSrc/");
        if is_scaffolding_filename(&file_name) || in_gradle_dir || in_build_src {
            let canonical_src = fs::canonicalize(entry.path())
                .unwrap_or_else(|_| entry.path().to_path_buf());
            create_symlink_or_copy(&canonical_src, &sandbox_dir.join(rel))?;
            recorded.insert(rel_norm);
            allowlisted_real_paths.insert(canonical_src);
        }
    }
    Ok(())
}

fn to_project_relative(project_dir: &Path, canonical_project: &Path, raw: &str) -> Option<PathBuf> {
    let candidate = Path::new(raw);
    if candidate.is_relative() {
        return Some(candidate.to_path_buf());
    }
    if let Ok(rel) = candidate.strip_prefix(project_dir) {
        return Some(rel.to_path_buf());
    }
    if let Ok(rel) = candidate.strip_prefix(canonical_project) {
        return Some(rel.to_path_buf());
    }
    if let Ok(canon_cand) = fs::canonicalize(candidate) {
        if let Ok(rel) = canon_cand.strip_prefix(canonical_project) {
            return Some(rel.to_path_buf());
        }
    }
    None
}

fn populate_declared_input_symlinks(
    project_dir: &Path,
    canonical_project: &Path,
    sandbox_dir: &Path,
    declared_inputs: &[String],
    extra_allowed: &[PathBuf],
    recorded: &mut BTreeSet<String>,
    allowlisted_real_paths: &mut BTreeSet<PathBuf>,
) -> Result<()> {
    for raw in declared_inputs {
        if let Some(rel) = to_project_relative(project_dir, canonical_project, raw) {
            let src = canonical_project.join(&rel);
            if src.exists() {
                let real_src = fs::canonicalize(&src).unwrap_or(src);
                create_symlink_or_copy(&real_src, &sandbox_dir.join(&rel))?;
                recorded.insert(normalize_slash_path(&rel.to_string_lossy()));
                allowlisted_real_paths.insert(real_src);
            }
        } else {
            let p = PathBuf::from(raw);
            if p.exists() {
                let real_src = fs::canonicalize(&p).unwrap_or(p);
                allowlisted_real_paths.insert(real_src);
            }
        }
    }

    for extra in extra_allowed {
        let extra_str = extra.to_string_lossy();
        if let Some(rel) = to_project_relative(project_dir, canonical_project, &extra_str) {
            let src = canonical_project.join(&rel);
            if src.exists() {
                let real_src = fs::canonicalize(&src).unwrap_or(src);
                create_symlink_or_copy(&real_src, &sandbox_dir.join(&rel))?;
                recorded.insert(normalize_slash_path(&rel.to_string_lossy()));
                allowlisted_real_paths.insert(real_src);
            }
        } else if extra.exists() {
            let real_src = fs::canonicalize(extra).unwrap_or_else(|_| extra.clone());
            allowlisted_real_paths.insert(real_src);
        }
    }

    Ok(())
}

fn can_run_bwrap() -> bool {
    cfg!(target_os = "linux")
        && Command::new("bwrap")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
}

fn can_run_sandbox_exec() -> bool {
    cfg!(target_os = "macos")
        && Command::new("sandbox-exec")
            .args(["-p", "(version 1)(allow default)", "/usr/bin/true"])
            .output()
            .is_ok_and(|o| o.status.success())
}

fn resolve_sandbox_mode(requested: SandboxMode) -> Result<SandboxMode> {
    match requested {
        SandboxMode::Symlink => Ok(SandboxMode::Symlink),
        SandboxMode::SandboxExec => {
            if !cfg!(target_os = "macos") {
                bail!("SandboxMode::SandboxExec is only supported on macOS");
            }
            if !can_run_sandbox_exec() {
                bail!("sandbox-exec is unavailable or cannot be nested in this environment");
            }
            Ok(SandboxMode::SandboxExec)
        }
        SandboxMode::Bwrap => {
            if !cfg!(target_os = "linux") {
                bail!("SandboxMode::Bwrap is only supported on Linux");
            }
            if !can_run_bwrap() {
                bail!("bwrap (bubblewrap) is not installed or unavailable");
            }
            Ok(SandboxMode::Bwrap)
        }
        SandboxMode::Auto => {
            if can_run_bwrap() {
                Ok(SandboxMode::Bwrap)
            } else if can_run_sandbox_exec() {
                Ok(SandboxMode::SandboxExec)
            } else {
                Ok(SandboxMode::Symlink)
            }
        }
    }
}

fn escape_seatbelt_path(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
}

fn build_seatbelt_profile(
    canonical_project: &Path,
    sandbox_dir: &Path,
    allowlisted_real_paths: &BTreeSet<PathBuf>,
) -> String {
    let mut profile = String::from("(version 1)\n(allow default)\n");
    profile.push_str(&format!(
        "(deny file-read* (subpath \"{}\"))\n",
        escape_seatbelt_path(canonical_project)
    ));
    profile.push_str(&format!(
        "(allow file-read* (subpath \"{}\"))\n",
        escape_seatbelt_path(sandbox_dir)
    ));
    let mut ancestors = BTreeSet::new();
    for p in allowlisted_real_paths {
        let filter = if p.is_dir() { "subpath" } else { "literal" };
        profile.push_str(&format!(
            "(allow file-read* ({filter} \"{}\"))\n",
            escape_seatbelt_path(p)
        ));
        ancestors.extend(p.ancestors().skip(1));
    }
    ancestors.extend(sandbox_dir.ancestors().skip(1));
    for dir in ancestors {
        profile.push_str(&format!(
            "(allow file-read-metadata (literal \"{}\"))\n",
            escape_seatbelt_path(dir)
        ));
    }
    profile
}

fn bwrap_command(
    project: &Path,
    work: &Path,
    gradle_home: &Path,
    inputs: &BTreeSet<PathBuf>,
) -> Command {
    let mut cmd = Command::new("bwrap");
    cmd.args(["--ro-bind", "/", "/", "--dev", "/dev", "--proc", "/proc"]);
    // Mask the checkout after mounting /tmp, including checkouts under /tmp.
    cmd.args(["--bind", "/tmp", "/tmp"]);
    cmd.arg("--tmpfs").arg(project);
    // The writable sandbox contains all root and subproject build directories.
    for dir in [work, gradle_home] {
        cmd.arg("--bind").arg(dir).arg(dir);
    }
    for path in inputs {
        if path.starts_with(project) && (path.is_file() || path.is_dir()) {
            cmd.arg("--ro-bind").arg(path).arg(path);
        }
    }
    cmd
}

fn run_sandboxed_gradlew(
    inv: &GradleInvocation,
    mode: SandboxMode,
    canonical_project: &Path,
    allowlisted_real_paths: &BTreeSet<PathBuf>,
) -> Result<GradleInvocationOutput> {
    let gradlew = resolve_gradlew(&inv.work_dir)?;
    let output = match mode {
        SandboxMode::Symlink | SandboxMode::Auto => Command::new(&gradlew)
            .current_dir(&inv.work_dir)
            .args(&inv.args)
            .output()
            .with_context(|| format!("failed to execute '{}'", gradlew.display()))?,
        SandboxMode::SandboxExec => {
            let profile =
                build_seatbelt_profile(canonical_project, &inv.work_dir, allowlisted_real_paths);
            Command::new("sandbox-exec")
                .arg("-p")
                .arg(profile)
                .arg(&gradlew)
                .args(&inv.args)
                .current_dir(&inv.work_dir)
                .output()
                .context("failed to execute gradlew under sandbox-exec")?
        }
        SandboxMode::Bwrap => {
            let home = std::env::var_os("GRADLE_USER_HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .or_else(|| std::env::var_os("HOME").map(|v| PathBuf::from(v).join(".gradle")))
                .context("bwrap needs GRADLE_USER_HOME or HOME")?;
            let home = inv.work_dir.join(home);
            fs::create_dir_all(&home)?;
            let mut cmd = bwrap_command(
                canonical_project,
                &inv.work_dir,
                &home.canonicalize()?,
                allowlisted_real_paths,
            );
            cmd.arg(&gradlew).args(&inv.args).current_dir(&inv.work_dir);
            cmd.output().context("failed to execute gradlew under bwrap")?
        }
    };

    Ok(GradleInvocationOutput {
        exit_code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

fn strip_path_delimiters(token: &str) -> &str {
    token.trim_matches(|c: char| {
        matches!(
            c,
            '\'' | '"' | ',' | ';' | ')' | ']' | '}' | '(' | '[' | '{' | '`'
        )
    })
}

fn normalize_missing_candidate(
    raw_token: &str,
    sandbox_dir: &Path,
    canonical_sandbox: &Path,
    project_dir: &Path,
    canonical_project: &Path,
) -> Option<String> {
    let cleaned = strip_path_delimiters(raw_token).trim();
    if cleaned.is_empty() {
        return None;
    }

    let sandbox_str = sandbox_dir.to_string_lossy();
    let canon_sandbox_str = canonical_sandbox.to_string_lossy();
    let proj_str = project_dir.to_string_lossy();
    let canon_proj_str = canonical_project.to_string_lossy();

    let stripped = if let Some(rest) = cleaned.strip_prefix(canon_sandbox_str.as_ref()) {
        rest
    } else if let Some(rest) = cleaned.strip_prefix(sandbox_str.as_ref()) {
        rest
    } else if let Some(rest) = cleaned.strip_prefix(canon_proj_str.as_ref()) {
        rest
    } else if let Some(rest) = cleaned.strip_prefix(proj_str.as_ref()) {
        rest
    } else {
        cleaned
    };

    let rel = normalize_slash_path(stripped.trim_start_matches(['/', '\\']));
    if rel.is_empty() || rel.starts_with('/') {
        return None;
    }
    Some(rel)
}

fn extract_missing_file_candidates(
    stdout: &str,
    stderr: &str,
    sandbox_dir: &Path,
    canonical_sandbox: &Path,
    project_dir: &Path,
    canonical_project: &Path,
) -> Vec<String> {
    let mut found = BTreeSet::new();
    let combined = format!("{stdout}\n{stderr}");

    let markers = [
        "NoSuchFileException:",
        "FileNotFoundException:",
        "does not exist:",
        "not found:",
        "Could not read",
        "Failed to read",
        "cannot find",
        "missing file:",
        "ENOENT",
    ];

    for line in combined.lines() {
        // 1. Extract explicit quoted substrings on lines mentioning missing/read errors.
        let line_mentions_missing = markers.iter().any(|m| line.contains(m))
            || line.contains("does not exist")
            || line.contains("No such file");

        if line_mentions_missing {
            for quote in ['\'', '"'] {
                let mut rest = line;
                while let Some(start) = rest.find(quote) {
                    let after_start = &rest[start + 1..];
                    let Some(end) = after_start.find(quote) else {
                        break;
                    };
                    let inner = &after_start[..end];
                    if let Some(rel) = normalize_missing_candidate(
                        inner,
                        sandbox_dir,
                        canonical_sandbox,
                        project_dir,
                        canonical_project,
                    ) {
                        if rel.contains('/') || rel.contains('.') {
                            found.insert(rel);
                        }
                    }
                    rest = &after_start[end + 1..];
                }
            }
        }

        // 2. Extract whitespace-delimited tokens that reference sandbox_dir, project_dir, or appear after a marker.
        for tok in line.split_whitespace() {
            let trimmed = strip_path_delimiters(tok);
            let touches_workspace = trimmed.contains(sandbox_dir.to_string_lossy().as_ref())
                || trimmed.contains(canonical_sandbox.to_string_lossy().as_ref())
                || trimmed.contains(project_dir.to_string_lossy().as_ref())
                || trimmed.contains(canonical_project.to_string_lossy().as_ref());
            let looks_like_rel_path =
                line_mentions_missing && (trimmed.contains('/') || trimmed.contains('\\'));
            if touches_workspace || looks_like_rel_path {
                if let Some(rel) = normalize_missing_candidate(
                    trimmed,
                    sandbox_dir,
                    canonical_sandbox,
                    project_dir,
                    canonical_project,
                ) {
                    if !rel.is_empty() && rel != "." && rel != ".." {
                        found.insert(rel);
                    }
                }
            }
        }
    }

    found.into_iter().collect()
}

fn task_short_name(task: &str) -> &str {
    task.rsplit(':').next().unwrap_or(task)
}

fn map_missing_inputs(
    project_dir: &Path,
    canonical_project: &Path,
    sandbox_dir: &Path,
    canonical_sandbox: &Path,
    task: &str,
    stdout: &str,
    stderr: &str,
) -> Vec<MissingInputFinding> {
    let candidates = extract_missing_file_candidates(
        stdout,
        stderr,
        sandbox_dir,
        canonical_sandbox,
        project_dir,
        canonical_project,
    );
    let task_name = task_short_name(task);

    candidates
        .into_iter()
        .map(|rel| {
            let candidate_in_proj = project_dir.join(&rel);
            let exists = candidate_in_proj.exists();
            let resolved_project_path = if exists {
                Some(normalize_slash_path(&candidate_in_proj.to_string_lossy()))
            } else {
                None
            };
            let suggested_fix = format!(
                "tasks.named(\"{task_name}\") {{ inputs.files(\"{rel}\").withPathSensitivity(PathSensitivity.RELATIVE) }}"
            );
            MissingInputFinding {
                missing_path: rel,
                resolved_project_path,
                exists_in_project: exists,
                suggested_fix,
            }
        })
        .collect()
}

fn run_snapshot_spec_output(spec: &SnapshotCommandSpec) -> Result<GradleInvocationOutput> {
    let mut cmd = Command::new(&spec.program);
    apply_snapshot_command_spec(&mut cmd, spec);
    let output = cmd.output().with_context(|| {
        format!(
            "failed to execute '{}' with args {:?}",
            spec.program, spec.args
        )
    })?;
    Ok(GradleInvocationOutput {
        exit_code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

#[allow(clippy::too_many_arguments)]
fn build_verify_inputs_report(
    cfg: &VerifyInputsConfig,
    canonical_project: &Path,
    sandbox_dir: &Path,
    canonical_sandbox: &Path,
    mode_used: SandboxMode,
    manifest_path: &Path,
    declared_inputs: Vec<String>,
    symlinked_inputs: Vec<String>,
    symlinked_scaffolding: Vec<String>,
    out: GradleInvocationOutput,
    vm_isolation_note: Option<String>,
) -> VerifyInputsReport {
    let passed = out.exit_code == 0;
    let missing_inputs = if passed {
        Vec::new()
    } else {
        map_missing_inputs(
            &cfg.project_dir,
            canonical_project,
            sandbox_dir,
            canonical_sandbox,
            &cfg.task,
            &out.stdout,
            &out.stderr,
        )
    };
    let suggested_fixes: Vec<String> = missing_inputs
        .iter()
        .map(|m| m.suggested_fix.clone())
        .collect();

    let summary = if passed {
        format!(
            "Task '{}' succeeded in isolated {:?} allowlist sandbox ({} declared input(s) linked).",
            cfg.task,
            mode_used,
            symlinked_inputs.len()
        )
    } else if missing_inputs.is_empty() {
        format!(
            "Task '{}' failed in isolated {:?} allowlist sandbox (exit code {}), no specific missing path matched.",
            cfg.task, mode_used, out.exit_code
        )
    } else {
        format!(
            "Task '{}' failed due to {} undeclared missing input(s) in isolated {:?} sandbox.",
            cfg.task,
            missing_inputs.len(),
            mode_used
        )
    };

    VerifyInputsReport {
        task: cfg.task.clone(),
        sandbox_mode_requested: cfg.sandbox_mode,
        sandbox_mode_used: mode_used,
        manifest_source: manifest_path.to_string_lossy().into_owned(),
        declared_inputs,
        symlinked_inputs,
        symlinked_scaffolding,
        passed,
        exit_code: out.exit_code,
        missing_inputs,
        suggested_fixes,
        stdout_excerpt: tail_excerpt(&out.stdout),
        stderr_excerpt: tail_excerpt(&out.stderr),
        summary,
        vm_isolation_note,
    }
}

/// Verify a task's declared inputs in an isolated allowlist sandbox using `gradlew`.
pub fn verify_task_inputs(cfg: &VerifyInputsConfig) -> Result<VerifyInputsReport> {
    if !cfg.use_vm && !cfg.vm_offline {
        let canonical_project = fs::canonicalize(&cfg.project_dir)
            .unwrap_or_else(|_| cfg.project_dir.clone());
        let mode_used = resolve_sandbox_mode(cfg.sandbox_mode)?;

        return verify_task_inputs_inner(cfg, mode_used, |inv, allowlisted_real_paths| {
            run_sandboxed_gradlew(inv, mode_used, &canonical_project, allowlisted_real_paths)
        });
    }

    let toolchains_root = default_toolchains_root();
    let host_os = if cfg!(target_os = "macos") {
        "macos"
    } else {
        std::env::consts::OS
    };
    verify_task_inputs_vm_with(
        cfg,
        &HostCapabilityProber,
        &toolchains_root,
        host_os,
        JdkArch::host_default(),
        run_snapshot_spec_output,
    )
}

#[allow(clippy::too_many_arguments)]
fn verify_task_inputs_vm_with<F>(
    cfg: &VerifyInputsConfig,
    prober: &dyn CapabilityProber,
    toolchains_root: &Path,
    host_os: &str,
    host_arch: JdkArch,
    mut spec_runner: F,
) -> Result<VerifyInputsReport>
where
    F: FnMut(&SnapshotCommandSpec) -> Result<GradleInvocationOutput>,
{
    if cfg.task.trim().is_empty() {
        bail!("verify_task_inputs requires a non-empty task name");
    }
    if !cfg.project_dir.is_dir() {
        bail!(
            "project_dir '{}' is not a directory",
            cfg.project_dir.display()
        );
    }

    let canonical_project =
        fs::canonicalize(&cfg.project_dir).unwrap_or_else(|_| cfg.project_dir.clone());
    let (manifest_path, declared_inputs) = load_declared_inputs_for_task(
        &cfg.project_dir,
        &cfg.task,
        cfg.fingerprints_path.as_deref(),
    )?;

    if cfg.use_vm && !cfg.vm_offline {
        let mut gradle_args = vec!["--no-build-cache".to_string()];
        gradle_args.extend(cfg.gradle_args.iter().cloned());
        let plan = build_vm_verify_inputs_plan_for_host(
            &canonical_project,
            &cfg.task,
            &declared_inputs,
            &gradle_args,
            cfg.criu_vm.as_deref(),
            prober,
            toolchains_root,
            host_os,
            host_arch,
        )?;
        let out = spec_runner(&plan.command)?;
        let vm_sandbox = Path::new(DEFAULT_VM_WORKSPACE);
        let mode_used = if plan.vm_runtime.is_some() {
            SandboxMode::Bwrap
        } else {
            resolve_sandbox_mode(cfg.sandbox_mode).unwrap_or(SandboxMode::Symlink)
        };
        return Ok(build_verify_inputs_report(
            cfg,
            &canonical_project,
            vm_sandbox,
            &canonical_project,
            mode_used,
            &manifest_path,
            declared_inputs.clone(),
            declared_inputs,
            Vec::new(),
            out,
            Some("Executed inside VM allowlist isolation (scaffold + declared inputs read-only, build/ read-write).".to_string()),
        ));
    }

    if cfg.use_vm && cfg.vm_offline {
        let mut offline_args = vec![cfg.task.clone(), "--no-build-cache".to_string()];
        offline_args.extend(cfg.gradle_args.iter().cloned());
        let (warmup, offline) = build_vm_offline_plan_for_host(
            &canonical_project,
            "gradlew",
            &offline_args,
            true,
            cfg.criu_vm.as_deref(),
            prober,
            toolchains_root,
            host_os,
            host_arch,
        )?;
        let out = execute_offline_build_with(&warmup, &offline, |phase| {
            spec_runner(&phase.command)
        })?;
        let vm_sandbox = Path::new(DEFAULT_VM_WORKSPACE);
        return Ok(build_verify_inputs_report(
            cfg,
            &canonical_project,
            vm_sandbox,
            &canonical_project,
            SandboxMode::Bwrap,
            &manifest_path,
            declared_inputs.clone(),
            declared_inputs,
            Vec::new(),
            out,
            Some("Executed inside VM allowlist/network-isolated offline namespace (warmup + unshare -rn --offline).".to_string()),
        ));
    }

    // cfg.vm_offline == true && cfg.use_vm == false
    let mode_used = resolve_sandbox_mode(cfg.sandbox_mode)?;
    verify_task_inputs_inner(cfg, mode_used, |inv, _| {
        let mut offline_args = inv.args.clone();
        if !offline_args.iter().any(|a| a == "--no-build-cache") {
            offline_args.push("--no-build-cache".to_string());
        }
        let (warmup, offline) = build_vm_offline_plan_for_host(
            &inv.work_dir,
            "gradlew",
            &offline_args,
            false,
            cfg.criu_vm.as_deref(),
            prober,
            toolchains_root,
            host_os,
            host_arch,
        )?;
        execute_offline_build_with(&warmup, &offline, |phase| spec_runner(&phase.command))
    })
    .map(|mut report| {
        report.vm_isolation_note = Some(
            "Executed in two-phase network-isolated offline mode (warmup + unshare -rn --offline)."
                .to_string(),
        );
        report
    })
}

/// Verify a task's declared inputs in an isolated allowlist sandbox using a custom/mock runner.
pub fn verify_task_inputs_with_runner<F>(
    cfg: &VerifyInputsConfig,
    mut runner: F,
) -> Result<VerifyInputsReport>
where
    F: FnMut(&GradleInvocation) -> Result<GradleInvocationOutput>,
{
    if cfg.use_vm || cfg.vm_offline {
        let toolchains_root = default_toolchains_root();
        let host_os = if cfg!(target_os = "macos") {
            "macos"
        } else {
            std::env::consts::OS
        };
        return verify_task_inputs_vm_with(
            cfg,
            &HostCapabilityProber,
            &toolchains_root,
            host_os,
            JdkArch::host_default(),
            |cmd| {
                runner(&GradleInvocation {
                    work_dir: cmd
                        .cwd
                        .clone()
                        .unwrap_or_else(|| cfg.project_dir.clone()),
                    args: cmd.args.clone(),
                })
            },
        );
    }

    let mode_used = match cfg.sandbox_mode {
        SandboxMode::Auto => SandboxMode::Symlink,
        other => other,
    };
    verify_task_inputs_inner(cfg, mode_used, |inv, _| runner(inv))
}

fn verify_task_inputs_inner<F>(
    cfg: &VerifyInputsConfig,
    mode_used: SandboxMode,
    mut exec: F,
) -> Result<VerifyInputsReport>
where
    F: FnMut(&GradleInvocation, &BTreeSet<PathBuf>) -> Result<GradleInvocationOutput>,
{
    if cfg.task.trim().is_empty() {
        bail!("verify_task_inputs requires a non-empty task name");
    }
    if !cfg.project_dir.is_dir() {
        bail!(
            "project_dir '{}' is not a directory",
            cfg.project_dir.display()
        );
    }

    let canonical_project =
        fs::canonicalize(&cfg.project_dir).unwrap_or_else(|_| cfg.project_dir.clone());
    let (manifest_path, declared_inputs) = load_declared_inputs_for_task(
        &cfg.project_dir,
        &cfg.task,
        cfg.fingerprints_path.as_deref(),
    )?;

    let sandbox_temp = TempDirGuard::new("verify-inputs")?;
    let sandbox_dir = sandbox_temp.path().to_path_buf();
    let canonical_sandbox =
        fs::canonicalize(&sandbox_dir).unwrap_or_else(|_| sandbox_dir.clone());

    let mut symlinked_scaffolding = BTreeSet::new();
    let mut symlinked_inputs = BTreeSet::new();
    let mut allowlisted_real_paths = BTreeSet::new();

    populate_scaffolding_symlinks(
        &canonical_project,
        &sandbox_dir,
        &mut symlinked_scaffolding,
        &mut allowlisted_real_paths,
    )?;
    populate_declared_input_symlinks(
        &cfg.project_dir,
        &canonical_project,
        &sandbox_dir,
        &declared_inputs,
        &cfg.extra_allowed_paths,
        &mut symlinked_inputs,
        &mut allowlisted_real_paths,
    )?;

    let mut args = vec![
        cfg.task.clone(),
        "--no-daemon".to_string(),
        "--max-workers=2".to_string(),
        "--no-build-cache".to_string(),
    ];
    args.extend(cfg.gradle_args.iter().cloned());

    let out = exec(
        &GradleInvocation {
            work_dir: sandbox_dir.clone(),
            args,
        },
        &allowlisted_real_paths,
    )?;

    Ok(build_verify_inputs_report(
        cfg,
        &canonical_project,
        &sandbox_dir,
        &canonical_sandbox,
        mode_used,
        &manifest_path,
        declared_inputs,
        symlinked_inputs.into_iter().collect(),
        symlinked_scaffolding.into_iter().collect(),
        out,
        None,
    ))
}

fn tail_excerpt(s: &str) -> String {
    let lines: Vec<&str> = s.lines().collect();
    let start = lines.len().saturating_sub(25);
    lines[start..].join("\n")
}

struct ExplainMissData {
    miss_kind: String,
    summary: String,
}

fn load_explain_misses(explain_path: &Path) -> BTreeMap<String, ExplainMissData> {
    let mut map = BTreeMap::new();
    let Ok(raw) = fs::read_to_string(explain_path) else {
        return map;
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return map;
    };
    let Some(arr) = val.get("cacheMisses").and_then(|v| v.as_array()) else {
        return map;
    };
    for item in arr {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(task_path) = obj.get("taskPath").and_then(|v| v.as_str()) else {
            continue;
        };
        let miss_kind = obj
            .get("missKind")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_string();
        let summary = obj
            .get("summary")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        map.insert(
            task_path.to_string(),
            ExplainMissData { miss_kind, summary },
        );
    }
    map
}

fn diff_task_input_files(
    prev: &BTreeMap<String, ParsedInputFile>,
    curr: &BTreeMap<String, ParsedInputFile>,
) -> Vec<InputFileDiff> {
    let all_paths: BTreeSet<&String> = prev.keys().chain(curr.keys()).collect();
    let mut diffs = Vec::new();
    for path in all_paths {
        match (prev.get(path), curr.get(path)) {
            (None, Some(c)) => diffs.push(InputFileDiff {
                path: path.clone(),
                change_kind: "added".to_string(),
                previous_sha256: None,
                current_sha256: c.sha256.clone(),
            }),
            (Some(p), None) => diffs.push(InputFileDiff {
                path: path.clone(),
                change_kind: "removed".to_string(),
                previous_sha256: p.sha256.clone(),
                current_sha256: None,
            }),
            (Some(p), Some(c)) => {
                if p.sha256 != c.sha256 {
                    diffs.push(InputFileDiff {
                        path: path.clone(),
                        change_kind: "content_changed".to_string(),
                        previous_sha256: p.sha256.clone(),
                        current_sha256: c.sha256.clone(),
                    });
                } else if p.size != c.size || p.mtime_millis != c.mtime_millis {
                    diffs.push(InputFileDiff {
                        path: path.clone(),
                        change_kind: "metadata_only_changed".to_string(),
                        previous_sha256: p.sha256.clone(),
                        current_sha256: c.sha256.clone(),
                    });
                }
            }
            (None, None) => unreachable!(),
        }
    }
    diffs
}

fn diff_task_properties(
    prev: &BTreeMap<String, String>,
    curr: &BTreeMap<String, String>,
) -> Vec<InputPropertyDiff> {
    let all_keys: BTreeSet<&String> = prev.keys().chain(curr.keys()).collect();
    let mut diffs = Vec::new();
    for key in all_keys {
        match (prev.get(key), curr.get(key)) {
            (None, Some(c)) => diffs.push(InputPropertyDiff {
                key: key.clone(),
                change_kind: "added".to_string(),
                previous_value: None,
                current_value: Some(c.clone()),
            }),
            (Some(p), None) => diffs.push(InputPropertyDiff {
                key: key.clone(),
                change_kind: "removed".to_string(),
                previous_value: Some(p.clone()),
                current_value: None,
            }),
            (Some(p), Some(c)) if p != c => diffs.push(InputPropertyDiff {
                key: key.clone(),
                change_kind: "changed".to_string(),
                previous_value: Some(p.clone()),
                current_value: Some(c.clone()),
            }),
            _ => {}
        }
    }
    diffs
}

fn diff_task_dependencies(
    prev: &BTreeMap<String, String>,
    curr: &BTreeMap<String, String>,
) -> Vec<DependencyHashDiff> {
    let all_coords: BTreeSet<&String> = prev.keys().chain(curr.keys()).collect();
    let mut diffs = Vec::new();
    for coord in all_coords {
        match (prev.get(coord), curr.get(coord)) {
            (None, Some(c)) => diffs.push(DependencyHashDiff {
                coordinate: coord.clone(),
                change_kind: "added".to_string(),
                previous_sha256: None,
                current_sha256: Some(c.clone()),
            }),
            (Some(p), None) => diffs.push(DependencyHashDiff {
                coordinate: coord.clone(),
                change_kind: "removed".to_string(),
                previous_sha256: Some(p.clone()),
                current_sha256: None,
            }),
            (Some(p), Some(c)) if p != c => diffs.push(DependencyHashDiff {
                coordinate: coord.clone(),
                change_kind: "changed".to_string(),
                previous_sha256: Some(p.clone()),
                current_sha256: Some(c.clone()),
            }),
            _ => {}
        }
    }
    diffs
}

/// Compare `cache-fingerprints.prev.json` vs `cache-fingerprints.json` (plus optional `cache-explain.json`).
pub fn diff_build_inputs(
    project_dir: &Path,
    baseline: Option<&Path>,
    current: Option<&Path>,
) -> Result<DiffBuildInputsReport> {
    let baseline_path = baseline
        .map(PathBuf::from)
        .unwrap_or_else(|| project_dir.join("build/reports/rewind/cache-fingerprints.prev.json"));
    let current_path = current
        .map(PathBuf::from)
        .unwrap_or_else(|| project_dir.join("build/reports/rewind/cache-fingerprints.json"));

    if !baseline_path.is_file() {
        bail!(
            "baseline fingerprint file not found: '{}'",
            baseline_path.display()
        );
    }
    if !current_path.is_file() {
        bail!(
            "current fingerprint file not found: '{}'",
            current_path.display()
        );
    }

    let explain_candidate = current_path
        .parent()
        .map(|p| p.join("cache-explain.json"))
        .filter(|p| p.is_file())
        .or_else(|| {
            let p = project_dir.join("build/reports/rewind/cache-explain.json");
            p.is_file().then_some(p)
        });
    let explain_misses = explain_candidate
        .as_deref()
        .map(load_explain_misses)
        .unwrap_or_default();

    let prev_tasks = parse_fingerprints_or_manifest(&baseline_path)?;
    let curr_tasks = parse_fingerprints_or_manifest(&current_path)?;
    let all_task_paths: BTreeSet<String> =
        prev_tasks.keys().chain(curr_tasks.keys()).cloned().collect();

    let mut task_diffs = Vec::new();
    let mut tasks_with_changes = 0usize;
    let mut changed_input_files_count = 0usize;
    let mut changed_input_properties_count = 0usize;
    let mut changed_dependencies_count = 0usize;
    let mut absolute_path_leaks_count = 0usize;

    for task_path in &all_task_paths {
        let prev = prev_tasks.get(task_path);
        let curr = curr_tasks.get(task_path);

        let (status, outcome, changed_files, changed_props, changed_deps, leaks) =
            match (prev, curr) {
                (None, Some(c)) => {
                    let added_files: Vec<InputFileDiff> = c
                        .input_files
                        .iter()
                        .map(|(p, f)| InputFileDiff {
                            path: p.clone(),
                            change_kind: "added".to_string(),
                            previous_sha256: None,
                            current_sha256: f.sha256.clone(),
                        })
                        .collect();
                    (
                        "added_task".to_string(),
                        c.outcome.clone(),
                        added_files,
                        Vec::new(),
                        Vec::new(),
                        c.absolute_path_leaks.clone(),
                    )
                }
                (Some(p), None) => (
                    "removed_task".to_string(),
                    p.outcome.clone(),
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                ),
                (Some(p), Some(c)) => {
                    let files = diff_task_input_files(&p.input_files, &c.input_files);
                    let props = diff_task_properties(&p.input_properties, &c.input_properties);
                    let deps = diff_task_dependencies(&p.dependency_hashes, &c.dependency_hashes);
                    let has_diff = !files.is_empty()
                        || !props.is_empty()
                        || !deps.is_empty()
                        || !c.absolute_path_leaks.is_empty();
                    let status = if has_diff {
                        "changed".to_string()
                    } else {
                        "unchanged".to_string()
                    };
                    (
                        status,
                        c.outcome.clone(),
                        files,
                        props,
                        deps,
                        c.absolute_path_leaks.clone(),
                    )
                }
                (None, None) => unreachable!(),
            };

        let explain = explain_misses.get(task_path);
        let has_changes = status != "unchanged" || explain.is_some();
        if has_changes {
            tasks_with_changes += 1;
        }
        changed_input_files_count += changed_files.len();
        changed_input_properties_count += changed_props.len();
        changed_dependencies_count += changed_deps.len();
        absolute_path_leaks_count += leaks.len();

        if has_changes {
            task_diffs.push(TaskInputDiff {
                task_path: task_path.clone(),
                status,
                outcome,
                explain_miss_kind: explain.map(|e| e.miss_kind.clone()),
                explain_summary: explain.map(|e| e.summary.clone()),
                changed_input_files: changed_files,
                changed_input_properties: changed_props,
                changed_dependencies: changed_deps,
                absolute_path_leaks: leaks,
            });
        }
    }

    let summary = format!(
        "Compared {} task(s): {} task(s) with changes ({} file diff(s), {} property diff(s), {} dependency diff(s), {} absolute path leak(s)).",
        all_task_paths.len(),
        tasks_with_changes,
        changed_input_files_count,
        changed_input_properties_count,
        changed_dependencies_count,
        absolute_path_leaks_count
    );

    Ok(DiffBuildInputsReport {
        baseline_path: baseline_path.to_string_lossy().into_owned(),
        current_path: current_path.to_string_lossy().into_owned(),
        explain_path: explain_candidate.map(|p| p.to_string_lossy().into_owned()),
        total_tasks: all_task_paths.len(),
        tasks_with_changes,
        changed_input_files_count,
        changed_input_properties_count,
        changed_dependencies_count,
        absolute_path_leaks_count,
        task_diffs,
        summary,
    })
}

/// Sanitize a Gradle task path or property key into `(lowerCamelCase, UpperCamelCase)` identifiers.
/// Falls back to `("inputFiles", "InputFiles")` if empty or digit-prefixed.
fn sanitize_property_identifier(raw: &str) -> (String, String) {
    let mut lower = String::new();
    let mut upper = String::new();
    let mut word_idx = 0usize;

    for word in raw.split(|c: char| !c.is_ascii_alphanumeric()) {
        if word.is_empty() {
            continue;
        }
        let mut chars = word.chars();
        if let Some(first) = chars.next() {
            let rest = chars.as_str();
            if word_idx == 0 {
                lower.extend(first.to_lowercase());
            } else {
                lower.extend(first.to_uppercase());
            }
            lower.push_str(rest);
            upper.extend(first.to_uppercase());
            upper.push_str(rest);
            word_idx += 1;
        }
    }

    if lower.is_empty() || lower.starts_with(|c: char| c.is_ascii_digit()) {
        return ("inputFiles".to_string(), "InputFiles".to_string());
    }

    (lower, upper)
}

/// Analyze `hermeticity-report.json` and `cache-fingerprints.json` and emit Kotlin/Groovy annotation fixes.
pub fn suggest_task_annotations(
    project_dir: &Path,
    hermeticity_path: Option<&Path>,
    fingerprints_path: Option<&Path>,
) -> Result<SuggestAnnotationsReport> {
    let herm_path = hermeticity_path
        .map(PathBuf::from)
        .unwrap_or_else(|| project_dir.join("build/reports/rewind/hermeticity-report.json"));
    let fp_path = fingerprints_path
        .map(PathBuf::from)
        .unwrap_or_else(|| project_dir.join("build/reports/rewind/cache-fingerprints.json"));

    let has_herm = herm_path.is_file();
    let has_fp = fp_path.is_file();
    if !has_herm && !has_fp {
        bail!(
            "neither '{}' nor '{}' exists",
            herm_path.display(),
            fp_path.display()
        );
    }

    let mut suggestions = Vec::new();
    let mut seen = BTreeSet::new();

    if has_fp {
        let tasks = parse_fingerprints_or_manifest(&fp_path)?;
        for (task_path, fp) in tasks {
            for leak in &fp.absolute_path_leaks {
                let key = (
                    task_path.clone(),
                    "absolute_path_leak".to_string(),
                    "@PathSensitive(PathSensitivity.RELATIVE)".to_string(),
                    leak.property_key.clone(),
                );
                if seen.insert(key) {
                    let short = task_short_name(&task_path);
                    let prop = &leak.property_key;
                    let (prop_ident, prop_getter) = sanitize_property_identifier(prop);
                    suggestions.push(AnnotationSuggestion {
                        task_path: task_path.clone(),
                        finding_kind: "absolute_path_leak".to_string(),
                        annotation: "@PathSensitive(PathSensitivity.RELATIVE)".to_string(),
                        reason: format!(
                            "Property '{prop}' leaked host-specific path ({})",
                            leak.matched_kind
                        ),
                        kotlin_snippet: format!(
                            "@get:InputFiles\n@get:PathSensitive(PathSensitivity.RELATIVE)\nabstract val {prop_ident}: ConfigurableFileCollection\n// Or DSL: tasks.named(\"{short}\") {{ inputs.files(...).withPropertyName(\"{prop}\").withPathSensitivity(PathSensitivity.RELATIVE) }}"
                        ),
                        groovy_snippet: format!(
                            "@InputFiles\n@PathSensitive(PathSensitivity.RELATIVE)\nConfigurableFileCollection get{prop_getter}()\n// Or DSL: tasks.named('{short}') {{ inputs.files(...).withPropertyName('{prop}').withPathSensitivity(PathSensitivity.RELATIVE) }}"
                        ),
                    });
                }
            }

            if fp.has_actions && fp.outcome == "EXECUTED" && fp.input_files.is_empty() && fp.input_properties.is_empty() {
                let key = (
                    task_path.clone(),
                    "missing_cacheable_or_inputs".to_string(),
                    "@CacheableTask".to_string(),
                    String::new(),
                );
                if seen.insert(key) {
                    let short = task_short_name(&task_path);
                    suggestions.push(AnnotationSuggestion {
                        task_path: task_path.clone(),
                        finding_kind: "missing_cacheable_or_inputs".to_string(),
                        annotation: "@CacheableTask".to_string(),
                        reason: "Task executed with zero declared input files or properties; declare inputs and enable @CacheableTask.".to_string(),
                        kotlin_snippet: format!(
                            "@CacheableTask\nabstract class CustomTask : DefaultTask() {{\n    @get:InputFiles\n    @get:PathSensitive(PathSensitivity.RELATIVE)\n    abstract val inputFiles: ConfigurableFileCollection\n}}\n// tasks.named(\"{short}\") {{ outputs.cacheIf {{ true }} }}"
                        ),
                        groovy_snippet: format!(
                            "@CacheableTask\nabstract class CustomTask extends DefaultTask {{\n    @InputFiles\n    @PathSensitive(PathSensitivity.RELATIVE)\n    abstract ConfigurableFileCollection getInputFiles()\n}}\n// tasks.named('{short}') {{ outputs.cacheIf {{ true }} }}"
                        ),
                    });
                }
            }
        }
    }

    if has_herm {
        collect_hermeticity_suggestions(&herm_path, &mut seen, &mut suggestions)?;
    }

    suggestions.sort_by(|a, b| {
        a.task_path
            .cmp(&b.task_path)
            .then_with(|| a.finding_kind.cmp(&b.finding_kind))
            .then_with(|| a.annotation.cmp(&b.annotation))
    });

    let total_suggestions = suggestions.len();
    let summary = if total_suggestions == 0 {
        "No missing annotations or hermeticity remediation snippets required.".to_string()
    } else {
        format!("Generated {total_suggestions} concrete annotation/DSL suggestion(s).")
    };

    Ok(SuggestAnnotationsReport {
        hermeticity_report_path: has_herm.then(|| herm_path.to_string_lossy().into_owned()),
        fingerprints_path: has_fp.then(|| fp_path.to_string_lossy().into_owned()),
        total_suggestions,
        suggestions,
        summary,
    })
}

fn is_dependency_finding(obj: &serde_json::Map<String, Value>) -> bool {
    obj.values().filter_map(Value::as_str).any(|value| {
        matches!(
            value,
            "dynamic_dependency_version" | "maven_local_repository" | "maven_local"
        ) || value.contains("mavenLocal()")
    })
}

fn collect_hermeticity_suggestions(
    herm_path: &Path,
    seen: &mut BTreeSet<(String, String, String, String)>,
    suggestions: &mut Vec<AnnotationSuggestion>,
) -> Result<()> {
    let raw = fs::read_to_string(herm_path)
        .with_context(|| format!("failed to read '{}'", herm_path.display()))?;
    let val: Value = serde_json::from_str(&raw)
        .with_context(|| format!("failed to parse JSON '{}'", herm_path.display()))?;

    // 1. Undeclared inputs -> @InputFiles / @PathSensitive(RELATIVE)
    if let Some(arr) = val.get("undeclaredInputs").and_then(|v| v.as_array()) {
        for item in arr {
            let Some(obj) = item.as_object() else {
                continue;
            };
            if is_dependency_finding(obj) {
                continue;
            }
            let task_path = obj
                .get("taskPath")
                .and_then(|v| v.as_str())
                .unwrap_or(":unknown")
                .to_string();
            let input_path = obj
                .get("inputPath")
                .and_then(|v| v.as_str())
                .unwrap_or("src/main/resources")
                .to_string();
            let short = task_short_name(&task_path);
            let key = (
                task_path.clone(),
                "undeclared_input".to_string(),
                "@InputFiles".to_string(),
                input_path.clone(),
            );
            if seen.insert(key) {
                suggestions.push(AnnotationSuggestion {
                    task_path: task_path.clone(),
                    finding_kind: "undeclared_input".to_string(),
                    annotation: "@InputFiles".to_string(),
                    reason: format!("Task reads undeclared input '{input_path}'."),
                    kotlin_snippet: format!(
                        "@get:InputFiles\n@get:PathSensitive(PathSensitivity.RELATIVE)\nabstract val extraInputs: ConfigurableFileCollection\n// tasks.named(\"{short}\") {{ inputs.files(\"{input_path}\").withPathSensitivity(PathSensitivity.RELATIVE) }}"
                    ),
                    groovy_snippet: format!(
                        "@InputFiles\n@PathSensitive(PathSensitivity.RELATIVE)\nConfigurableFileCollection getExtraInputs()\n// tasks.named('{short}') {{ inputs.files('{input_path}').withPathSensitivity(PathSensitivity.RELATIVE) }}"
                    ),
                });
            }
        }
    }

    // 2. Undeclared outputs -> @OutputDirectory
    if let Some(arr) = val.get("undeclaredOutputs").and_then(|v| v.as_array()) {
        for item in arr {
            let Some(obj) = item.as_object() else { continue };
            let task_path = obj
                .get("taskPath")
                .and_then(|v| v.as_str())
                .unwrap_or(":unknown")
                .to_string();
            let file_path = obj
                .get("filePath")
                .and_then(|v| v.as_str())
                .unwrap_or("build/generated")
                .to_string();
            let short = task_short_name(&task_path);
            let out_dir = Path::new(&file_path)
                .parent()
                .map(|p| normalize_slash_path(&p.to_string_lossy()))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("build/outputs/{short}"));
            let key = (
                task_path.clone(),
                "undeclared_output".to_string(),
                "@OutputDirectory".to_string(),
                out_dir.clone(),
            );
            if seen.insert(key) {
                suggestions.push(AnnotationSuggestion {
                    task_path: task_path.clone(),
                    finding_kind: "undeclared_output".to_string(),
                    annotation: "@OutputDirectory".to_string(),
                    reason: format!("Task wrote undeclared output '{file_path}'."),
                    kotlin_snippet: format!(
                        "@get:OutputDirectory\nabstract val outputDir: DirectoryProperty\n// tasks.named(\"{short}\") {{ outputs.dir(layout.buildDirectory.dir(\"{out_dir}\")) }}"
                    ),
                    groovy_snippet: format!(
                        "@OutputDirectory\nabstract DirectoryProperty getOutputDir()\n// tasks.named('{short}') {{ outputs.dir(layout.buildDirectory.dir('{out_dir}')) }}"
                    ),
                });
            }
        }
    }

    // 3. Task overlaps / cache poisoning -> @OutputDirectory + mustRunAfter
    if let Some(arr) = val.get("taskOverlaps").and_then(|v| v.as_array()) {
        for item in arr {
            let Some(obj) = item.as_object() else { continue };
            let task_a = obj
                .get("taskA")
                .and_then(|v| v.as_str())
                .unwrap_or(":taskA")
                .to_string();
            let task_b = obj
                .get("taskB")
                .and_then(|v| v.as_str())
                .unwrap_or(":taskB")
                .to_string();
            if task_a.trim_start_matches(':') == task_b.trim_start_matches(':') {
                continue;
            }
            let short_b = task_short_name(&task_b);
            let key = (
                task_b.clone(),
                "task_overlap".to_string(),
                "mustRunAfter".to_string(),
                task_a.clone(),
            );
            if seen.insert(key) {
                suggestions.push(AnnotationSuggestion {
                    task_path: task_b.clone(),
                    finding_kind: "task_overlap".to_string(),
                    annotation: "mustRunAfter".to_string(),
                    reason: format!("Tasks '{task_a}' and '{task_b}' share an overlapping output directory."),
                    kotlin_snippet: format!(
                        "tasks.named(\"{short_b}\") {{\n    mustRunAfter(\"{task_a}\")\n    outputs.dir(layout.buildDirectory.dir(\"outputs/{short_b}\"))\n}}"
                    ),
                    groovy_snippet: format!(
                        "tasks.named('{short_b}') {{\n    mustRunAfter '{task_a}'\n    outputs.dir(layout.buildDirectory.dir('outputs/{short_b}'))\n}}"
                    ),
                });
            }
        }
    }

    // 4. Order-dependent conflicting task pairs -> mustRunAfter
    if let Some(arr) = val
        .get("orderDependentFailures")
        .and_then(|v| v.get("conflictingTaskPairs"))
        .and_then(|v| v.as_array())
    {
        for item in arr {
            let Some(obj) = item.as_object() else { continue };
            let earlier = obj
                .get("earlierInPass")
                .and_then(|v| v.as_str())
                .unwrap_or(":first")
                .to_string();
            let later = obj
                .get("laterInPass")
                .and_then(|v| v.as_str())
                .unwrap_or(":second")
                .to_string();
            if earlier.trim_start_matches(':') == later.trim_start_matches(':') {
                continue;
            }
            let short_later = task_short_name(&later);
            let key = (
                later.clone(),
                "order_dependent_pair".to_string(),
                "mustRunAfter".to_string(),
                earlier.clone(),
            );
            if seen.insert(key) {
                suggestions.push(AnnotationSuggestion {
                    task_path: later.clone(),
                    finding_kind: "order_dependent_pair".to_string(),
                    annotation: "mustRunAfter".to_string(),
                    reason: format!(
                        "Passing runs executed '{earlier}' before '{later}'; enforce ordering."
                    ),
                    kotlin_snippet: format!(
                        "tasks.named(\"{short_later}\") {{ mustRunAfter(\"{earlier}\") }}"
                    ),
                    groovy_snippet: format!(
                        "tasks.named('{short_later}') {{ mustRunAfter '{earlier}' }}"
                    ),
                });
            }
        }
    }

    // 5. Cache audit notUpToDateOnRerun -> @CacheableTask + @PathSensitive
    if let Some(arr) = val
        .get("cacheAudit")
        .and_then(|v| v.get("notUpToDateOnRerun"))
        .and_then(|v| v.as_array())
    {
        for item in arr {
            let Some(obj) = item.as_object() else { continue };
            let task_path = obj
                .get("taskPath")
                .and_then(|v| v.as_str())
                .unwrap_or(":unknown")
                .to_string();
            let short = task_short_name(&task_path);
            let key = (
                task_path.clone(),
                "not_up_to_date_on_rerun".to_string(),
                "@CacheableTask".to_string(),
                String::new(),
            );
            if seen.insert(key) {
                suggestions.push(AnnotationSuggestion {
                    task_path: task_path.clone(),
                    finding_kind: "not_up_to_date_on_rerun".to_string(),
                    annotation: "@CacheableTask".to_string(),
                    reason: "Task re-executed on immediate rerun; stabilize inputs with @PathSensitive(PathSensitivity.RELATIVE) and @CacheableTask.".to_string(),
                    kotlin_snippet: format!(
                        "@CacheableTask\n// Ensure relative path sensitivity on inputs of '{short}':\n@get:PathSensitive(PathSensitivity.RELATIVE)"
                    ),
                    groovy_snippet: format!(
                        "@CacheableTask\n// Ensure relative path sensitivity on inputs of '{short}':\n@PathSensitive(PathSensitivity.RELATIVE)"
                    ),
                });
            }
        }
    }

    // 6. Config leaks / config I/O -> @PathSensitive(PathSensitivity.RELATIVE)
    for field in ["configLeaks", "configIoFindings"] {
        if let Some(arr) = val.get(field).and_then(|v| v.as_array()) {
            for item in arr {
                let Some(obj) = item.as_object() else {
                    continue;
                };
                if is_dependency_finding(obj) {
                    continue;
                }
                let task_path = obj
                    .get("taskPath")
                    .and_then(|v| v.as_str())
                    .unwrap_or(":project")
                    .to_string();
                let prop = obj
                    .get("propertyKey")
                    .and_then(|v| v.as_str())
                    .unwrap_or("inputDir")
                    .to_string();
                let key = (
                    task_path.clone(),
                    field.to_string(),
                    "@PathSensitive(PathSensitivity.RELATIVE)".to_string(),
                    prop.clone(),
                );
                if seen.insert(key) {
                    let (prop_ident, prop_getter) = sanitize_property_identifier(&prop);
                    suggestions.push(AnnotationSuggestion {
                        task_path,
                        finding_kind: field.to_string(),
                        annotation: "@PathSensitive(PathSensitivity.RELATIVE)".to_string(),
                        reason: format!("Configuration-time leak on '{prop}'."),
                        kotlin_snippet: format!(
                            "@get:InputFiles\n@get:PathSensitive(PathSensitivity.RELATIVE)\nabstract val {prop_ident}: ConfigurableFileCollection"
                        ),
                        groovy_snippet: format!(
                            "@InputFiles\n@PathSensitive(PathSensitivity.RELATIVE)\nConfigurableFileCollection get{prop_getter}()"
                        ),
                    });
                }
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_test_project(root: &Path) {
        fs::create_dir_all(root.join("src/main/resources")).unwrap();
        fs::create_dir_all(root.join("gradle/wrapper")).unwrap();
        fs::create_dir_all(root.join("buildSrc/src/main/kotlin")).unwrap();
        fs::create_dir_all(root.join("build/reports/rewind")).unwrap();

        fs::write(root.join("settings.gradle"), "rootProject.name = 'app'\n").unwrap();
        fs::write(root.join("build.gradle"), "// root\n").unwrap();
        fs::write(root.join("gradle.properties"), "org.gradle.caching=true\n").unwrap();
        fs::write(root.join("gradlew"), "#!/bin/sh\nexit 0\n").unwrap();
        fs::write(
            root.join("gradle/wrapper/gradle-wrapper.properties"),
            "distributionUrl=https\\://example.com/gradle.zip\n",
        )
        .unwrap();
        fs::write(
            root.join("buildSrc/src/main/kotlin/Helper.kt"),
            "object Helper {}\n",
        )
        .unwrap();
        fs::write(root.join("src/main/resources/declared.txt"), "ok\n").unwrap();
        fs::write(root.join("src/main/resources/undeclared.txt"), "secret\n").unwrap();

        let fingerprints = serde_json::json!({
            "schemaVersion": "rewind-cache-fingerprints/v1",
            "tasks": [
                {
                    "taskPath": ":processCustom",
                    "hasActions": true,
                    "outcome": "EXECUTED",
                    "inputProperties": {},
                    "inputFiles": [
                        {
                            "path": "src/main/resources/declared.txt",
                            "size": 3,
                            "mtimeMillis": 1000,
                            "sha256": "abc"
                        }
                    ],
                    "absolutePathLeaks": []
                }
            ]
        });
        fs::write(
            root.join("build/reports/rewind/cache-fingerprints.json"),
            serde_json::to_string_pretty(&fingerprints).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn verify_task_inputs_links_only_declared_inputs_and_detects_missing_file() {
        let proj = tempfile::tempdir().unwrap();
        write_test_project(proj.path());

        let cfg = VerifyInputsConfig {
            project_dir: proj.path().to_path_buf(),
            task: ":processCustom".to_string(),
            fingerprints_path: None,
            sandbox_mode: SandboxMode::Symlink,
            gradle_args: Vec::new(),
            extra_allowed_paths: Vec::new(),
            ..Default::default()
        };

        let report = verify_task_inputs_with_runner(&cfg, |inv| {
            // Scaffolding must exist in sandbox.
            assert!(inv.work_dir.join("settings.gradle").exists());
            assert!(inv.work_dir.join("build.gradle").exists());
            assert!(inv.work_dir.join("gradle.properties").exists());
            assert!(inv
                .work_dir
                .join("gradle/wrapper/gradle-wrapper.properties")
                .exists());
            assert!(inv
                .work_dir
                .join("buildSrc/src/main/kotlin/Helper.kt")
                .exists());

            // Declared input must exist, undeclared input MUST NOT exist!
            assert!(inv.work_dir.join("src/main/resources/declared.txt").exists());
            assert!(!inv
                .work_dir
                .join("src/main/resources/undeclared.txt")
                .exists());

            assert!(inv.args.contains(&"--no-daemon".to_string()));
            assert!(inv.args.contains(&"--max-workers=2".to_string()));
            assert!(inv.args.contains(&"--no-build-cache".to_string()));

            let missing_abs = inv.work_dir.join("src/main/resources/undeclared.txt");
            Ok(GradleInvocationOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: format!(
                    "Execution failed for task ':processCustom'.\n> java.nio.file.NoSuchFileException: {}",
                    missing_abs.display()
                ),
            })
        })
        .unwrap();

        assert!(!report.passed);
        assert_eq!(report.sandbox_mode_used, SandboxMode::Symlink);
        assert_eq!(
            report.declared_inputs,
            vec!["src/main/resources/declared.txt".to_string()]
        );
        assert_eq!(report.missing_inputs.len(), 1);
        assert_eq!(
            report.missing_inputs[0].missing_path,
            "src/main/resources/undeclared.txt"
        );
        assert!(report.missing_inputs[0].exists_in_project);
        assert!(report.missing_inputs[0]
            .suggested_fix
            .contains("inputs.files(\"src/main/resources/undeclared.txt\")"));
    }

    #[test]
    fn verify_task_inputs_passes_when_task_reads_only_declared_inputs_from_io_manifest() {
        let proj = tempfile::tempdir().unwrap();
        fs::create_dir_all(proj.path().join("src/main/java")).unwrap();
        fs::create_dir_all(proj.path().join(".rewind")).unwrap();
        fs::write(proj.path().join("settings.gradle"), "rootProject.name = 'x'\n").unwrap();
        fs::write(proj.path().join("src/main/java/Main.java"), "class Main {}\n").unwrap();
        let manifest = serde_json::json!({
            "tasks": [
                {
                    "taskPath": ":compileJava",
                    "inputFiles": {
                        "src/main/java/Main.java": "sha256:111"
                    }
                }
            ]
        });
        fs::write(
            proj.path().join(".rewind/task-io-manifest.json"),
            serde_json::to_string(&manifest).unwrap(),
        )
        .unwrap();

        let cfg = VerifyInputsConfig {
            project_dir: proj.path().to_path_buf(),
            task: ":compileJava".to_string(),
            fingerprints_path: None,
            sandbox_mode: SandboxMode::Auto,
            gradle_args: Vec::new(),
            extra_allowed_paths: Vec::new(),
            ..Default::default()
        };

        let report = verify_task_inputs_with_runner(&cfg, |inv| {
            assert!(inv.work_dir.join("src/main/java/Main.java").exists());
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "BUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();

        assert!(report.passed);
        assert!(report.missing_inputs.is_empty());
        assert_eq!(report.symlinked_inputs, vec!["src/main/java/Main.java"]);
    }

    #[test]
    fn diff_build_inputs_summarizes_files_props_deps_leaks_and_explain() {
        let proj = tempfile::tempdir().unwrap();
        let reports = proj.path().join("build/reports/rewind");
        fs::create_dir_all(&reports).unwrap();

        let prev = serde_json::json!({
            "schemaVersion": "rewind-cache-fingerprints/v1",
            "tasks": [
                {
                    "taskPath": ":compileJava",
                    "outcome": "EXECUTED",
                    "inputProperties": { "sourceCompatibility": "17" },
                    "inputFiles": [
                        { "path": "src/A.java", "size": 10, "mtimeMillis": 100, "sha256": "aaa" }
                    ],
                    "dependencyHashes": { "com.example:lib:1.0": "dep1" },
                    "absolutePathLeaks": []
                }
            ]
        });
        let curr = serde_json::json!({
            "schemaVersion": "rewind-cache-fingerprints/v1",
            "tasks": [
                {
                    "taskPath": ":compileJava",
                    "outcome": "EXECUTED",
                    "inputProperties": { "sourceCompatibility": "21" },
                    "inputFiles": [
                        { "path": "src/A.java", "size": 12, "mtimeMillis": 200, "sha256": "bbb" },
                        { "path": "src/B.java", "size": 5, "mtimeMillis": 200, "sha256": "ccc" }
                    ],
                    "dependencyHashes": { "com.example:lib:1.0": "dep2" },
                    "absolutePathLeaks": [
                        { "propertyKey": "genDir", "matchedKind": "project_dir", "value": "/Users/dev/proj/gen" }
                    ]
                }
            ]
        });
        let explain = serde_json::json!({
            "schemaVersion": "rewind-cache-explain/v1",
            "cacheMisses": [
                {
                    "taskPath": ":compileJava",
                    "missKind": "input_changed",
                    "summary": "2 changed input file(s); 1 changed property"
                }
            ]
        });

        fs::write(
            reports.join("cache-fingerprints.prev.json"),
            serde_json::to_string(&prev).unwrap(),
        )
        .unwrap();
        fs::write(
            reports.join("cache-fingerprints.json"),
            serde_json::to_string(&curr).unwrap(),
        )
        .unwrap();
        fs::write(
            reports.join("cache-explain.json"),
            serde_json::to_string(&explain).unwrap(),
        )
        .unwrap();

        let report = diff_build_inputs(proj.path(), None, None).unwrap();
        assert_eq!(report.total_tasks, 1);
        assert_eq!(report.tasks_with_changes, 1);
        assert_eq!(report.changed_input_files_count, 2);
        assert_eq!(report.changed_input_properties_count, 1);
        assert_eq!(report.changed_dependencies_count, 1);
        assert_eq!(report.absolute_path_leaks_count, 1);
        assert_eq!(
            report.task_diffs[0].explain_miss_kind.as_deref(),
            Some("input_changed")
        );
    }

    #[test]
    fn suggest_task_annotations_emits_concrete_kotlin_and_groovy_snippets() {
        let proj = tempfile::tempdir().unwrap();
        let reports = proj.path().join("build/reports/rewind");
        fs::create_dir_all(&reports).unwrap();

        let herm = serde_json::json!({
            "undeclaredInputs": [
                { "taskPath": ":gen", "inputPath": "config/schema.json" }
            ],
            "undeclaredOutputs": [
                { "taskPath": ":gen", "filePath": "build/generated/out.txt" }
            ],
            "taskOverlaps": [
                { "taskA": ":genA", "taskB": ":genB" }
            ],
            "cacheAudit": {
                "notUpToDateOnRerun": [
                    { "taskPath": ":custom" }
                ]
            }
        });
        let fp = serde_json::json!({
            "tasks": [
                {
                    "taskPath": ":custom",
                    "hasActions": true,
                    "outcome": "EXECUTED",
                    "inputProperties": {},
                    "inputFiles": [],
                    "absolutePathLeaks": [
                        { "propertyKey": "srcDir", "matchedKind": "project_dir", "value": "/abs/path" }
                    ]
                }
            ]
        });

        fs::write(
            reports.join("hermeticity-report.json"),
            serde_json::to_string(&herm).unwrap(),
        )
        .unwrap();
        fs::write(
            reports.join("cache-fingerprints.json"),
            serde_json::to_string(&fp).unwrap(),
        )
        .unwrap();

        let report = suggest_task_annotations(proj.path(), None, None).unwrap();
        let annotations: Vec<&str> = report
            .suggestions
            .iter()
            .map(|s| s.annotation.as_str())
            .collect();
        assert!(annotations.contains(&"@PathSensitive(PathSensitivity.RELATIVE)"));
        assert!(annotations.contains(&"@InputFiles"));
        assert!(annotations.contains(&"@OutputDirectory"));
        assert!(annotations.contains(&"mustRunAfter"));
        assert!(annotations.contains(&"@CacheableTask"));
    }

    #[test]
    fn suggest_task_annotations_sanitizes_task_path_and_dotted_property_keys() {
        assert_eq!(
            sanitize_property_identifier(":subproject:test"),
            ("subprojectTest".to_string(), "SubprojectTest".to_string())
        );
        assert_eq!(
            sanitize_property_identifier("foo.bar-baz"),
            ("fooBarBaz".to_string(), "FooBarBaz".to_string())
        );
        assert_eq!(
            sanitize_property_identifier("9numeric"),
            ("inputFiles".to_string(), "InputFiles".to_string())
        );
        assert_eq!(
            sanitize_property_identifier(":::"),
            ("inputFiles".to_string(), "InputFiles".to_string())
        );

        let proj = tempfile::tempdir().unwrap();
        let reports = proj.path().join("build/reports/rewind");
        fs::create_dir_all(&reports).unwrap();

        let herm = serde_json::json!({
            "configLeaks": [
                { "taskPath": ":subproject:test", "propertyKey": ":subproject:test" }
            ]
        });
        let fp = serde_json::json!({
            "tasks": [
                {
                    "taskPath": ":subproject:test",
                    "hasActions": true,
                    "outcome": "EXECUTED",
                    "inputProperties": {},
                    "inputFiles": [],
                    "absolutePathLeaks": [
                        { "propertyKey": ":subproject:test", "matchedKind": "project_dir", "value": "/abs/path" }
                    ]
                }
            ]
        });

        fs::write(
            reports.join("hermeticity-report.json"),
            serde_json::to_string(&herm).unwrap(),
        )
        .unwrap();
        fs::write(
            reports.join("cache-fingerprints.json"),
            serde_json::to_string(&fp).unwrap(),
        )
        .unwrap();

        let report = suggest_task_annotations(proj.path(), None, None).unwrap();
        let leak_suggestions: Vec<&AnnotationSuggestion> = report
            .suggestions
            .iter()
            .filter(|s| s.finding_kind == "absolute_path_leak" || s.finding_kind == "configLeaks")
            .collect();
        assert_eq!(leak_suggestions.len(), 2);

        for s in leak_suggestions {
            assert!(
                s.kotlin_snippet.contains("abstract val subprojectTest: ConfigurableFileCollection"),
                "kotlin snippet: {}",
                s.kotlin_snippet
            );
            assert!(
                s.groovy_snippet.contains("getSubprojectTest()"),
                "groovy snippet: {}",
                s.groovy_snippet
            );
            assert!(
                !s.groovy_snippet.contains("get:subproject:test()"),
                "invalid getter in groovy snippet: {}",
                s.groovy_snippet
            );
        }

        let fp_sugg = report
            .suggestions
            .iter()
            .find(|s| s.finding_kind == "absolute_path_leak")
            .unwrap();
        assert!(fp_sugg.kotlin_snippet.contains(".withPropertyName(\":subproject:test\")"));
        assert!(fp_sugg.groovy_snippet.contains(".withPropertyName(':subproject:test')"));
    }

    #[test]
    fn verify_inputs_config_vm_and_offline_defaults_and_missing_runtime_errors() {
        use crate::snapshot::{CapabilityProber, ToolProbeStatus};

        struct EmptyProber;
        impl CapabilityProber for EmptyProber {
            fn probe_tool(&self, tool: &str) -> ToolProbeStatus {
                ToolProbeStatus {
                    name: tool.to_string(),
                    available: false,
                    version: None,
                    path: None,
                    license: None,
                    note: None,
                }
            }

            fn list_lima_instances(&self) -> Vec<String> {
                Vec::new()
            }

            fn probe_cow_fs(&self, _path: &Path) -> bool {
                false
            }
        }

        // 1. Legacy JSON deserializes with use_vm = false, vm_offline = false, criu_vm = None.
        let legacy_json = r#"{"projectDir": "/tmp/proj", "task": ":compileJava"}"#;
        let legacy: VerifyInputsConfig = serde_json::from_str(legacy_json).unwrap();
        assert!(!legacy.use_vm);
        assert!(!legacy.vm_offline);
        assert_eq!(legacy.criu_vm, None);

        // 2. Explicit VM/offline flags deserialize properly.
        let vm_json = r#"{
            "projectDir": "/tmp/proj",
            "task": ":compileJava",
            "useVm": true,
            "vmOffline": true,
            "criuVm": "rewind-vm"
        }"#;
        let vm_cfg: VerifyInputsConfig = serde_json::from_str(vm_json).unwrap();
        assert!(vm_cfg.use_vm);
        assert!(vm_cfg.vm_offline);
        assert_eq!(vm_cfg.criu_vm.as_deref(), Some("rewind-vm"));

        // 3. Missing VM runtime on macOS fails explicitly when use_vm = true.
        let proj = tempfile::tempdir().unwrap();
        write_test_project(proj.path());
        let tc_root = tempfile::tempdir().unwrap();

        let use_vm_cfg = VerifyInputsConfig {
            project_dir: proj.path().to_path_buf(),
            task: ":processCustom".to_string(),
            use_vm: true,
            ..Default::default()
        };
        let vm_err = verify_task_inputs_vm_with(
            &use_vm_cfg,
            &EmptyProber,
            tc_root.path(),
            "macos",
            JdkArch::Arm64,
            |_| unreachable!(),
        )
        .unwrap_err()
        .to_string();
        assert!(
            vm_err.contains("Lima") || vm_err.contains("VM runtime"),
            "unexpected missing VM runtime error: {vm_err}"
        );

        // 4. vm_offline = true without use_vm on macOS fails explicitly when unshare is absent.
        let offline_cfg = VerifyInputsConfig {
            project_dir: proj.path().to_path_buf(),
            task: ":processCustom".to_string(),
            vm_offline: true,
            ..Default::default()
        };
        let off_err = verify_task_inputs_vm_with(
            &offline_cfg,
            &EmptyProber,
            tc_root.path(),
            "macos",
            JdkArch::Arm64,
            |_| unreachable!(),
        )
        .unwrap_err()
        .to_string();
        assert!(
            off_err.contains("--vm") || off_err.contains("unshare"),
            "unexpected offline error: {off_err}"
        );

        // 5. On Linux with empty prober (bwrap absent), use_vm = true falls back to gradlew and maps missing inputs.
        let report = verify_task_inputs_vm_with(
            &use_vm_cfg,
            &EmptyProber,
            tc_root.path(),
            "linux",
            JdkArch::X64,
            |cmd| {
                assert!(cmd.args.contains(&":processCustom".to_string()));
                Ok(GradleInvocationOutput {
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: "NoSuchFileException: /workspace/src/main/resources/undeclared.txt"
                        .to_string(),
                })
            },
        )
        .unwrap();
        assert!(!report.passed);
        assert!(report.vm_isolation_note.is_some());
        assert_eq!(report.missing_inputs.len(), 1);
        assert_eq!(
            report.missing_inputs[0].missing_path,
            "src/main/resources/undeclared.txt"
        );
    }

    #[test]
    fn sandbox_rules_allow_directories_and_writable_gradle_state() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write_test_project(root);
        let dir = root.join("src/main/resources");
        let file = root.join("build.gradle");
        let inputs = BTreeSet::from([dir.clone(), file.clone()]);
        let work = Path::new("/sandbox");
        let profile = build_seatbelt_profile(root, work, &inputs);
        assert!(profile.contains(&format!(
            "(allow file-read* (subpath \"{}\"))",
            dir.display()
        )));
        assert!(profile.contains(&format!(
            "(allow file-read* (literal \"{}\"))",
            file.display()
        )));
        for ancestor in dir.ancestors().skip(1) {
            assert!(profile.contains(&format!(
                "(allow file-read-metadata (literal \"{}\"))",
                ancestor.display()
            )));
        }
        let cmd = bwrap_command(root, work, Path::new("/cache"), &inputs);
        let args: Vec<_> = cmd.get_args().map(|s| s.to_str().unwrap()).collect();
        assert_eq!(&args[..3], ["--ro-bind", "/", "/"]);
        for path in ["/tmp", "/sandbox", "/cache"] {
            assert!(args.windows(3).any(|a| a == ["--bind", path, path]));
        }
        for path in &inputs {
            let p = path.to_str().unwrap();
            assert!(args.windows(3).any(|a| a == ["--ro-bind", p, p]));
        }
    }

    #[test]
    fn scaffolding_keeps_buildsrc_packages() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        for file in [
            "buildSrc/src/main/java/com/acme/build/Foo.java",
            "buildSrc/src/main/kotlin/com/acme/target/Foo.kt",
            "buildSrc/build.gradle",
            "buildSrc/build/stale",
        ] {
            let path = tmp.path().join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "").unwrap();
        }
        let mut paths = BTreeSet::new();
        populate_scaffolding_symlinks(tmp.path(), out.path(), &mut paths, &mut BTreeSet::new())
            .unwrap();
        assert_eq!(paths.len(), 3);
        assert!(!paths.contains("buildSrc/build/stale"));
    }

    #[test]
    fn merges_shared_hashes_and_skips_invalid_advice() {
        let tmp = tempfile::tempdir().unwrap();
        let fp = tmp.path().join("fp.json");
        fs::write(&fp, r#"{"dependencyHashes":{"a":"1"},"tasks":[{"taskPath":":x","dependencyHashes":{"b":"2"}}]}"#).unwrap();
        let tasks = parse_fingerprints_or_manifest(&fp).unwrap();
        assert_eq!(tasks[":x"].dependency_hashes["a"], "1");
        assert_eq!(tasks[":x"].dependency_hashes["b"], "2");
        let herm = tmp.path().join("herm.json");
        fs::write(&herm, r#"{
            "taskOverlaps":[{"taskA":":x","taskB":"x"},{"taskA":":a:x","taskB":":b:x"}],
            "orderDependentFailures":{"conflictingTaskPairs":[{"earlierInPass":":x","laterInPass":":x"}]},
            "undeclaredInputs":[{"inputPath":"mavenLocal()"}],
            "configLeaks":[{"kind":"maven_local_repository"},{"kind":"dynamic_dependency_version"}]
        }"#).unwrap();
        let report = suggest_task_annotations(tmp.path(), Some(&herm), Some(&fp)).unwrap();
        assert_eq!(report.suggestions.len(), 1);
        assert!(report.suggestions[0]
            .kotlin_snippet
            .contains("mustRunAfter(\":a:x\")"));
        assert!(report.suggestions[0]
            .groovy_snippet
            .contains("mustRunAfter ':a:x'"));
    }
}
