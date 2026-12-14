//! Task input-allowlist verifier, fingerprint diffing, and annotation advisor.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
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
    /// Use Linux Landlock LSM (kernel >= 5.13) read-allowlist restriction, falling back gracefully.
    Landlock,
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
    #[serde(default)]
    pub inconclusive: bool,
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
    output_files: BTreeMap<String, ParsedInputFile>,
    depends_on: Vec<String>,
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
        project_dir.join("build/reports/rewind/task-fingerprints.json"),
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

fn parse_task_dependencies_value(obj: &serde_json::Map<String, Value>) -> Vec<String> {
    let mut deps = BTreeSet::new();
    for key in [
        "dependsOn",
        "depends_on",
        "taskDependencies",
        "task_dependencies",
        "dependencies",
        "predecessors",
    ] {
        if let Some(arr) = obj.get(key).and_then(|v| v.as_array()) {
            for item in arr {
                let s = item
                    .as_str()
                    .or_else(|| item.get("taskPath").and_then(|v| v.as_str()))
                    .or_else(|| item.get("path").and_then(|v| v.as_str()));
                if let Some(raw) = s {
                    let trimmed = raw.trim();
                    if !trimmed.is_empty() {
                        deps.insert(trimmed.to_string());
                    }
                }
            }
        }
    }
    deps.into_iter().collect()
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
        let Some(task_path) = obj
            .get("taskPath")
            .or_else(|| obj.get("task_path"))
            .and_then(|v| v.as_str())
        else {
            continue;
        };
        let input_files = {
            let mut m = parse_input_files_value(obj.get("inputFiles"));
            if m.is_empty() {
                m = parse_input_files_value(obj.get("input_files"));
            }
            m
        };
        let output_files = {
            let mut m = BTreeMap::new();
            for key in [
                "outputFiles",
                "output_files",
                "outputDirs",
                "output_dirs",
                "outputs",
                "declaredOutputs",
            ] {
                m.extend(parse_input_files_value(obj.get(key)));
            }
            m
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
            input_files,
            output_files,
            depends_on: parse_task_dependencies_value(obj),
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

struct TaskManifestContext {
    manifest_path: PathBuf,
    declared_inputs: Vec<String>,
    upstream_tasks: Vec<String>,
    upstream_output_files: Vec<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PathOverlapKind {
    Exact,
    ParentCoversChild,
    ChildInsideParent,
}

fn classify_path_overlap(upstream_out: &str, consumer_in: &str) -> Option<PathOverlapKind> {
    let out = upstream_out.trim_end_matches('/');
    let inp = consumer_in.trim_end_matches('/');
    if out.is_empty() || inp.is_empty() {
        return None;
    }
    if out == inp {
        return Some(PathOverlapKind::Exact);
    }
    let out_slash = format!("{out}/");
    if inp.starts_with(&out_slash) {
        return Some(PathOverlapKind::ParentCoversChild);
    }
    let in_slash = format!("{inp}/");
    if out.starts_with(&in_slash) {
        return Some(PathOverlapKind::ChildInsideParent);
    }
    None
}

fn normalize_manifest_path_for_overlap(
    project_dir: &Path,
    canonical_project: &Path,
    raw: &str,
) -> String {
    if let Ok(Some(rel)) = to_project_relative(project_dir, canonical_project, raw) {
        normalize_slash_path(&rel.to_string_lossy())
    } else {
        normalize_slash_path(raw)
    }
}

fn load_declared_inputs_for_task(
    project_dir: &Path,
    task: &str,
    explicit_manifest: Option<&Path>,
) -> Result<TaskManifestContext> {
    let manifest_path = resolve_manifest_path(project_dir, explicit_manifest)?;
    let tasks = parse_fingerprints_or_manifest(&manifest_path)?;
    let matched = tasks.iter().find(|(k, _)| task_matches(k, task));
    let Some((matched_task_name, task_fp)) = matched else {
        bail!(
            "task '{}' not found in manifest '{}'",
            task,
            manifest_path.display()
        );
    };

    let canonical_project =
        fs::canonicalize(project_dir).unwrap_or_else(|_| project_dir.to_path_buf());
    let declared_inputs: Vec<String> = task_fp.input_files.keys().cloned().collect();
    let target_inputs_norm: Vec<String> = declared_inputs
        .iter()
        .map(|p| normalize_manifest_path_for_overlap(project_dir, &canonical_project, p))
        .collect();

    // Collect transitive declared dependencies of the target task so upstream tasks
    // without declared outputs (e.g. ad-hoc writers) are also excluded with `-x`.
    let mut upstream_task_set = BTreeSet::new();
    let mut visited_deps = BTreeSet::new();
    let mut queue = std::collections::VecDeque::new();
    queue.push_back(matched_task_name.clone());
    visited_deps.insert(matched_task_name.clone());
    while let Some(curr) = queue.pop_front() {
        let Some(curr_fp) = tasks.get(&curr) else {
            continue;
        };
        for dep in &curr_fp.depends_on {
            if task_matches(dep, matched_task_name) {
                continue;
            }
            if let Some((canonical_dep, _)) = tasks.iter().find(|(k, _)| task_matches(k, dep)) {
                upstream_task_set.insert(canonical_dep.clone());
                if visited_deps.insert(canonical_dep.clone()) {
                    queue.push_back(canonical_dep.clone());
                }
            } else {
                upstream_task_set.insert(dep.clone());
            }
        }
    }

    let mut upstream_output_set = BTreeSet::new();
    for (other_task_name, other_fp) in &tasks {
        if task_matches(other_task_name, matched_task_name) || other_fp.output_files.is_empty() {
            continue;
        }
        // Exclude every producer task in the manifest so it cannot run inside the sandbox and
        // recreate undeclared inputs, while continuing to stage ONLY declared/overlapping inputs.
        upstream_task_set.insert(other_task_name.clone());
        for out_raw in other_fp.output_files.keys() {
            let out_norm =
                normalize_manifest_path_for_overlap(project_dir, &canonical_project, out_raw);
            for (in_raw, in_norm) in declared_inputs.iter().zip(&target_inputs_norm) {
                match classify_path_overlap(&out_norm, in_norm) {
                    Some(PathOverlapKind::Exact) | Some(PathOverlapKind::ChildInsideParent) => {
                        upstream_output_set.insert(out_raw.clone());
                    }
                    Some(PathOverlapKind::ParentCoversChild) => {
                        // Upstream task declares an output directory and consumer declares a child
                        // file inside it: stage ONLY the consumer's declared child file.
                        upstream_output_set.insert(in_raw.clone());
                    }
                    None => {}
                }
            }
        }
    }
    let upstream_tasks: Vec<String> = upstream_task_set.into_iter().collect();

    Ok(TaskManifestContext {
        manifest_path,
        declared_inputs,
        upstream_tasks,
        upstream_output_files: upstream_output_set.into_iter().collect(),
    })
}

fn validate_sandbox_rel_path(rel: &Path) -> Result<PathBuf> {
    if rel.as_os_str().is_empty() {
        bail!("staged destination path must not be empty");
    }
    let mut clean = PathBuf::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(part) => {
                if part.is_empty() {
                    bail!(
                        "staged destination path '{}' contains an empty component",
                        rel.display()
                    );
                }
                clean.push(part);
            }
            Component::CurDir
            | Component::ParentDir
            | Component::RootDir
            | Component::Prefix(_) => {
                bail!(
                    "staged destination relative path '{}' must contain only normal components",
                    rel.display()
                );
            }
        }
    }
    if clean.as_os_str().is_empty() {
        bail!(
            "staged destination path '{}' must not be empty",
            rel.display()
        );
    }
    Ok(clean)
}

fn verify_sandbox_destination_strictly_beneath(
    sandbox_dir: &Path,
    canonical_sandbox: &Path,
    rel: &Path,
) -> Result<(PathBuf, PathBuf)> {
    let clean_rel = validate_sandbox_rel_path(rel)?;
    let dst = canonical_sandbox.join(&clean_rel);
    let parent_rel = clean_rel.parent().unwrap_or_else(|| Path::new(""));

    // Check every existing ancestor directory component (above the leaf) to ensure none
    // is a symlink resolving outside `canonical_sandbox` before creating directories or links.
    let mut cur = canonical_sandbox.to_path_buf();
    for comp in parent_rel.components() {
        let Component::Normal(part) = comp else {
            bail!(
                "staged destination '{}' must contain only normal components",
                rel.display()
            );
        };
        cur.push(part);
        if let Ok(meta) = fs::symlink_metadata(&cur) {
            if meta.file_type().is_symlink() {
                let resolved = fs::canonicalize(&cur).with_context(|| {
                    format!(
                        "failed to resolve existing sandbox symlink '{}'",
                        cur.display()
                    )
                })?;
                if !resolved.starts_with(canonical_sandbox) || resolved == canonical_sandbox {
                    bail!(
                        "staged destination '{}' resolves outside sandbox '{}'",
                        rel.display(),
                        sandbox_dir.display()
                    );
                }
            }
        }
    }

    // Verify the deepest existing parent ancestor resolves within `canonical_sandbox`
    // before creating any parent directories or symlinks/copies.
    let mut anc = cur;
    loop {
        if anc.exists() {
            let resolved_anc = fs::canonicalize(&anc).with_context(|| {
                format!("failed to canonicalize sandbox ancestor '{}'", anc.display())
            })?;
            if !resolved_anc.starts_with(canonical_sandbox) {
                bail!(
                    "staged destination '{}' escapes sandbox '{}'",
                    rel.display(),
                    sandbox_dir.display()
                );
            }
            break;
        }
        if fs::symlink_metadata(&anc).is_ok() {
            bail!(
                "staged destination '{}' traverses a dangling symlink in sandbox '{}'",
                rel.display(),
                sandbox_dir.display()
            );
        }
        if !anc.pop() || anc < *canonical_sandbox {
            bail!(
                "staged destination '{}' escapes sandbox '{}'",
                rel.display(),
                sandbox_dir.display()
            );
        }
    }

    if !dst.starts_with(canonical_sandbox) || dst == canonical_sandbox {
        bail!(
            "staged destination '{}' is not strictly beneath sandbox '{}'",
            rel.display(),
            sandbox_dir.display()
        );
    }
    Ok((clean_rel, dst))
}

fn create_symlink_or_copy(
    src: &Path,
    sandbox_dir: &Path,
    canonical_sandbox: &Path,
    rel: &Path,
) -> Result<()> {
    let (_, dst) = verify_sandbox_destination_strictly_beneath(sandbox_dir, canonical_sandbox, rel)?;
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create parent '{}'", parent.display()))?;
        let canon_parent = fs::canonicalize(parent).with_context(|| {
            format!("failed to canonicalize parent '{}'", parent.display())
        })?;
        if !canon_parent.starts_with(canonical_sandbox) {
            bail!(
                "staged parent '{}' resolves outside sandbox '{}'",
                parent.display(),
                sandbox_dir.display()
            );
        }
    }
    if dst.exists() || fs::symlink_metadata(&dst).is_ok() {
        return Ok(());
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(src, &dst).with_context(|| {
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
            fs::create_dir_all(&dst)?;
        } else if src.is_file() {
            fs::copy(src, &dst)?;
        }
    }
    Ok(())
}

fn is_scaffolding_filename(name: &str) -> bool {
    matches!(
        name,
        "gradle.properties" | "gradlew" | "gradlew.bat" | "libs.versions.toml"
    ) || name.ends_with(".gradle")
        || name.ends_with(".gradle.kts")
}

fn populate_scaffolding_symlinks(
    project_dir: &Path,
    sandbox_dir: &Path,
    recorded: &mut BTreeSet<String>,
    allowlisted_real_paths: &mut BTreeSet<PathBuf>,
) -> Result<()> {
    let canonical_sandbox =
        fs::canonicalize(sandbox_dir).unwrap_or_else(|_| sandbox_dir.to_path_buf());
    let walker = walkdir::WalkDir::new(project_dir)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            if e.depth() == 0 {
                return true;
            }
            if crate::verify_cache::should_skip_copy_entry(
                project_dir,
                e.path(),
                e.file_type().is_dir(),
            ) {
                return false;
            }
            if e.file_type().is_dir() {
                let name = e.file_name().to_string_lossy();
                if matches!(name.as_ref(), "build" | "target") {
                    if let Ok(rel) = e.path().strip_prefix(project_dir) {
                        let rel_norm = normalize_slash_path(&rel.to_string_lossy());
                        let in_src =
                            rel_norm.starts_with("src/") || rel_norm.contains("/src/");
                        if !in_src {
                            return false;
                        }
                    }
                }
            }
            true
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
        let in_build_logic = rel_norm.starts_with("build-logic/");
        let in_mvn_dir = rel_norm.starts_with(".mvn/");
        let in_src_dir = rel_norm.starts_with("src/") || rel_norm.contains("/src/");
        if in_gradle_dir
            || in_build_src
            || in_build_logic
            || in_mvn_dir
            || (!in_src_dir && is_scaffolding_filename(&file_name))
        {
            let canonical_src = fs::canonicalize(entry.path())
                .unwrap_or_else(|_| entry.path().to_path_buf());
            create_symlink_or_copy(&canonical_src, sandbox_dir, &canonical_sandbox, rel)?;
            recorded.insert(rel_norm);
            allowlisted_real_paths.insert(canonical_src);
        }
    }
    Ok(())
}

fn strip_leading_curdir(raw: &str) -> &str {
    let mut s = raw.trim();
    while let Some(rest) = s.strip_prefix("./") {
        if rest.is_empty() {
            return ".";
        }
        s = rest;
    }
    s
}

fn to_project_relative(
    project_dir: &Path,
    canonical_project: &Path,
    raw: &str,
) -> Result<Option<PathBuf>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("staged input path must not be empty");
    }
    let candidate = Path::new(trimmed);
    if candidate.is_relative() {
        let normalized_rel = if !cfg!(windows) && trimmed.contains('\\') {
            trimmed.replace('\\', "/")
        } else {
            trimmed.to_string()
        };
        let stripped = strip_leading_curdir(&normalized_rel);
        let clean = validate_sandbox_rel_path(Path::new(stripped))?;
        return Ok(Some(clean));
    }
    if candidate
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        bail!(
            "staged input path '{}' must not contain '..' traversal",
            raw
        );
    }
    if let Ok(rel) = candidate.strip_prefix(project_dir) {
        let clean = validate_sandbox_rel_path(rel)?;
        return Ok(Some(clean));
    }
    if let Ok(rel) = candidate.strip_prefix(canonical_project) {
        let clean = validate_sandbox_rel_path(rel)?;
        return Ok(Some(clean));
    }
    if let Ok(canon_cand) = fs::canonicalize(candidate) {
        if let Ok(rel) = canon_cand.strip_prefix(canonical_project) {
            let clean = validate_sandbox_rel_path(rel)?;
            return Ok(Some(clean));
        }
    }
    Ok(None)
}

#[allow(clippy::too_many_arguments)]
fn stage_allowed_input_path(
    project_dir: &Path,
    canonical_project: &Path,
    sandbox_dir: &Path,
    canonical_sandbox: &Path,
    raw: &str,
    recorded: &mut BTreeSet<String>,
    allowlisted_real_paths: &mut BTreeSet<PathBuf>,
    staged_dirs: &mut Vec<(PathBuf, PathBuf)>,
) -> Result<()> {
    if let Some(rel) = to_project_relative(project_dir, canonical_project, raw)? {
        let src = canonical_project.join(&rel);
        if src.exists() {
            let real_src = fs::canonicalize(&src).unwrap_or(src);
            let covered_by_staged_dir = staged_dirs.iter().any(|(dir_rel, dir_real)| {
                if let Ok(sub) = rel.strip_prefix(dir_rel) {
                    !sub.as_os_str().is_empty()
                        && fs::canonicalize(dir_real.join(sub)).ok().as_ref() == Some(&real_src)
                } else {
                    false
                }
            });
            if !covered_by_staged_dir {
                create_symlink_or_copy(&real_src, sandbox_dir, canonical_sandbox, &rel)?;
                if real_src.is_dir() {
                    staged_dirs.push((rel.clone(), real_src.clone()));
                }
            }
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
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn populate_declared_input_symlinks(
    project_dir: &Path,
    canonical_project: &Path,
    sandbox_dir: &Path,
    canonical_sandbox: &Path,
    declared_inputs: &[String],
    upstream_outputs: &[String],
    extra_allowed: &[PathBuf],
    recorded: &mut BTreeSet<String>,
    allowlisted_real_paths: &mut BTreeSet<PathBuf>,
) -> Result<()> {
    let mut staged_dirs = Vec::new();
    for raw in declared_inputs {
        stage_allowed_input_path(
            project_dir,
            canonical_project,
            sandbox_dir,
            canonical_sandbox,
            raw,
            recorded,
            allowlisted_real_paths,
            &mut staged_dirs,
        )?;
    }

    for raw in upstream_outputs {
        stage_allowed_input_path(
            project_dir,
            canonical_project,
            sandbox_dir,
            canonical_sandbox,
            raw,
            recorded,
            allowlisted_real_paths,
            &mut staged_dirs,
        )?;
    }

    for extra in extra_allowed {
        let extra_str = extra.to_string_lossy();
        stage_allowed_input_path(
            project_dir,
            canonical_project,
            sandbox_dir,
            canonical_sandbox,
            &extra_str,
            recorded,
            allowlisted_real_paths,
            &mut staged_dirs,
        )?;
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
        SandboxMode::Landlock => Ok(resolve_landlock_or_fallback(
            &probe_landlock_support(),
            can_run_bwrap(),
        )),
        SandboxMode::Auto => {
            if can_run_bwrap() {
                Ok(SandboxMode::Bwrap)
            } else if probe_landlock_support().supported {
                Ok(SandboxMode::Landlock)
            } else if can_run_sandbox_exec() {
                Ok(SandboxMode::SandboxExec)
            } else {
                Ok(SandboxMode::Symlink)
            }
        }
    }
}

fn escape_seatbelt_path(path: &Path) -> String {
    let mut out = String::with_capacity(path.as_os_str().len());
    for ch in path.to_string_lossy().chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' | '\r' | '\0' => {}
            c => out.push(c),
        }
    }
    out
}

fn swap_macos_private_prefix(path: &Path) -> Option<PathBuf> {
    let s = path.to_string_lossy();
    if s == "/var" || s.starts_with("/var/") || s == "/tmp" || s.starts_with("/tmp/") || s == "/etc" || s.starts_with("/etc/") {
        Some(PathBuf::from(format!("/private{s}")))
    } else if s == "/private/var"
        || s.starts_with("/private/var/")
        || s == "/private/tmp"
        || s.starts_with("/private/tmp/")
        || s == "/private/etc"
        || s.starts_with("/private/etc/")
    {
        s.strip_prefix("/private").map(PathBuf::from)
    } else {
        None
    }
}

fn canonicalize_macos_seatbelt_path(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    let mapped = if s == "/var"
        || s.starts_with("/var/")
        || s == "/tmp"
        || s.starts_with("/tmp/")
        || s == "/etc"
        || s.starts_with("/etc/")
    {
        PathBuf::from(format!("/private{s}"))
    } else {
        path.to_path_buf()
    };
    if mapped.exists() {
        fs::canonicalize(&mapped).unwrap_or(mapped)
    } else if path.exists() {
        fs::canonicalize(path).unwrap_or(mapped)
    } else {
        mapped
    }
}

fn macos_seatbelt_path_aliases(path: &Path) -> Vec<PathBuf> {
    let mut aliases = Vec::new();
    let mut seen = BTreeSet::new();
    let mut push_unique = |p: PathBuf| {
        if seen.insert(p.clone()) {
            aliases.push(p);
        }
    };

    // Always preserve the original path as the first entry.
    push_unique(path.to_path_buf());
    if let Some(swapped) = swap_macos_private_prefix(path) {
        push_unique(swapped);
    }
    let canonical = canonicalize_macos_seatbelt_path(path);
    if let Some(swapped_canon) = swap_macos_private_prefix(&canonical) {
        push_unique(swapped_canon);
    }
    push_unique(canonical);
    if path.exists() {
        if let Ok(real) = fs::canonicalize(path) {
            if let Some(swapped_real) = swap_macos_private_prefix(&real) {
                push_unique(swapped_real);
            }
            push_unique(real);
        }
    }
    aliases
}

fn is_path_equal_or_inside_any(candidate: &Path, roots: &[PathBuf]) -> bool {
    let candidate_aliases = macos_seatbelt_path_aliases(candidate);
    for cand in &candidate_aliases {
        for root in roots {
            if cand == root || cand.starts_with(root) {
                return true;
            }
        }
    }
    false
}

fn build_seatbelt_profile(
    canonical_project: &Path,
    sandbox_dir: &Path,
    allowlisted_real_paths: &BTreeSet<PathBuf>,
) -> String {
    let mut profile = String::from("(version 1)\n(allow default)\n");

    let project_aliases = macos_seatbelt_path_aliases(canonical_project);
    let mut denied_projects = BTreeSet::new();
    for alias in &project_aliases {
        denied_projects.insert(alias.clone());
    }
    for alias in &denied_projects {
        profile.push_str(&format!(
            "(deny file-read* (subpath \"{}\"))\n",
            escape_seatbelt_path(alias)
        ));
    }

    // Explicit toolchain dyld shared cache & JDK library read allows.
    let mut toolchain_ro_paths = vec![
        PathBuf::from("/System/Library/dyld"),
        PathBuf::from("/System/Volumes/Preboot/Cryptexes/OS/System/Library/dyld"),
        PathBuf::from("/usr/lib"),
        PathBuf::from("/System/Library/Frameworks"),
        PathBuf::from("/Library/Java/JavaVirtualMachines"),
        default_toolchains_root(),
    ];
    if let Some(java_home) = std::env::var_os("JAVA_HOME").filter(|v| !v.is_empty()) {
        toolchain_ro_paths.push(PathBuf::from(java_home));
    }
    let mut emitted_toolchain_paths = BTreeSet::new();
    for tc_path in toolchain_ro_paths {
        for alias in macos_seatbelt_path_aliases(&tc_path) {
            if !is_path_equal_or_inside_any(&alias, &project_aliases)
                && emitted_toolchain_paths.insert(alias.clone())
            {
                profile.push_str(&format!(
                    "(allow file-read* (subpath \"{}\"))\n",
                    escape_seatbelt_path(&alias)
                ));
            }
        }
    }

    let mut ancestors = BTreeSet::new();
    for sb_alias in macos_seatbelt_path_aliases(sandbox_dir) {
        profile.push_str(&format!(
            "(allow file-read* (subpath \"{}\"))\n",
            escape_seatbelt_path(&sb_alias)
        ));
        ancestors.extend(sb_alias.ancestors().skip(1).map(Path::to_path_buf));
    }

    for p in allowlisted_real_paths {
        let filter = if p.is_dir() { "subpath" } else { "literal" };
        for alias in macos_seatbelt_path_aliases(p) {
            profile.push_str(&format!(
                "(allow file-read* ({filter} \"{}\"))\n",
                escape_seatbelt_path(&alias)
            ));
            ancestors.extend(alias.ancestors().skip(1).map(Path::to_path_buf));
        }
    }

    for dir in ancestors {
        profile.push_str(&format!(
            "(allow file-read-metadata (literal \"{}\"))\n",
            escape_seatbelt_path(&dir)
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
    let overlaps_project = |candidate: &Path| -> bool {
        project.starts_with(candidate) || candidate.starts_with(project)
    };

    let mut mounted_ro_roots: Vec<PathBuf> = Vec::new();
    for sys_dir in ["/usr", "/lib", "/lib64", "/bin", "/sbin", "/etc", "/opt"] {
        let p = Path::new(sys_dir);
        if p.exists() && !overlaps_project(p) {
            cmd.arg("--ro-bind").arg(p).arg(p);
            mounted_ro_roots.push(p.to_path_buf());
            if let Ok(canon) = fs::canonicalize(p) {
                if canon.as_path() != p
                    && canon.exists()
                    && !overlaps_project(&canon)
                    && !mounted_ro_roots.iter().any(|m| canon.starts_with(m))
                {
                    cmd.arg("--ro-bind").arg(&canon).arg(&canon);
                    mounted_ro_roots.push(canon);
                }
            }
        }
    }

    if let Some(java_home) = std::env::var_os("JAVA_HOME").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(java_home);
        if p.exists() && !overlaps_project(&p) {
            if !mounted_ro_roots.iter().any(|m| p.starts_with(m)) {
                cmd.arg("--ro-bind").arg(&p).arg(&p);
                mounted_ro_roots.push(p.clone());
            }
            if let Ok(canon) = fs::canonicalize(&p) {
                if canon != p
                    && canon.exists()
                    && !overlaps_project(&canon)
                    && !mounted_ro_roots.iter().any(|m| canon.starts_with(m))
                {
                    cmd.arg("--ro-bind").arg(&canon).arg(&canon);
                    mounted_ro_roots.push(canon);
                }
            }
        }
    }

    let toolchains_root = default_toolchains_root();
    if toolchains_root.exists()
        && !overlaps_project(&toolchains_root)
        && !mounted_ro_roots.iter().any(|m| toolchains_root.starts_with(m))
    {
        cmd.arg("--ro-bind")
            .arg(&toolchains_root)
            .arg(&toolchains_root);
        mounted_ro_roots.push(toolchains_root);
    }

    cmd.args(["--dev", "/dev", "--proc", "/proc", "--tmpfs", "/tmp"]);
    // Mask the checkout after mounting /tmp, including checkouts under /tmp.
    cmd.arg("--tmpfs").arg(project);
    // The writable sandbox contains all root and subproject build directories.
    for dir in [work, gradle_home] {
        cmd.arg("--bind").arg(dir).arg(dir);
    }
    for path in inputs {
        if !(path.is_file() || path.is_dir()) {
            continue;
        }
        if path.starts_with(work) || path.starts_with(gradle_home) {
            continue;
        }
        if mounted_ro_roots.iter().any(|m| path.starts_with(m)) {
            continue;
        }
        cmd.arg("--ro-bind").arg(path).arg(path);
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
        SandboxMode::Landlock => {
            #[cfg(target_os = "linux")]
            {
                use std::os::unix::process::CommandExt;
                let probe = probe_landlock_support();
                if probe.supported {
                    let home = std::env::var_os("GRADLE_USER_HOME")
                        .filter(|v| !v.is_empty())
                        .map(PathBuf::from)
                        .or_else(|| {
                            std::env::var_os("HOME").map(|v| PathBuf::from(v).join(".gradle"))
                        })
                        .unwrap_or_else(|| inv.work_dir.join(".gradle-home"));
                    let home = inv.work_dir.join(home);
                    fs::create_dir_all(&home)?;
                    let gradle_home = home.canonicalize().unwrap_or(home);
                    let canonical_sandbox = inv
                        .work_dir
                        .canonicalize()
                        .unwrap_or_else(|_| inv.work_dir.clone());
                    let plan = LandlockRulesetBuilder::for_task_input_allowlist(
                        probe.abi_version.unwrap_or(1),
                        canonical_project,
                        &canonical_sandbox,
                        &gradle_home,
                        allowlisted_real_paths,
                        &[],
                    );
                    let mut cmd = Command::new(&gradlew);
                    cmd.current_dir(&inv.work_dir).args(&inv.args);
                    unsafe {
                        cmd.pre_exec(move || {
                            apply_landlock_plan(&plan).map_err(|e| {
                                std::io::Error::new(std::io::ErrorKind::Other, e.to_string())
                            })
                        });
                    }
                    cmd.output()
                        .context("failed to execute gradlew under Landlock")?
                } else {
                    Command::new(&gradlew)
                        .current_dir(&inv.work_dir)
                        .args(&inv.args)
                        .output()
                        .with_context(|| format!("failed to execute '{}'", gradlew.display()))?
                }
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = (canonical_project, allowlisted_real_paths);
                Command::new(&gradlew)
                    .current_dir(&inv.work_dir)
                    .args(&inv.args)
                    .output()
                    .with_context(|| format!("failed to execute '{}'", gradlew.display()))?
            }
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

fn strip_ansi_escapes(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for c in chars.by_ref() {
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
            continue;
        }
        out.push(ch);
    }
    out
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum TargetTaskExecution {
    Executed,
    NotExecuted(String),
    Missing,
}

fn inspect_target_task_execution(
    target_task: &str,
    stdout: &str,
    stderr: &str,
) -> TargetTaskExecution {
    let mut exact_status: Option<TargetTaskExecution> = None;
    let mut short_status: Option<TargetTaskExecution> = None;
    let target_trimmed = target_task.trim();
    let target_is_unqualified = !target_trimmed.contains(':');

    for raw_line in stdout.lines().chain(stderr.lines()) {
        let cleaned = strip_ansi_escapes(raw_line);
        let trimmed = cleaned.trim();
        let Some(rest) = trimmed.strip_prefix("> Task ") else {
            continue;
        };
        let parts: Vec<&str> = rest.split_whitespace().collect();
        let Some(&task_path) = parts.first() else {
            continue;
        };
        let outcome_tokens = &parts[1..];
        let status = if let Some(non_exec) = outcome_tokens.iter().find(|tok| {
            matches!(
                **tok,
                "SKIPPED" | "UP-TO-DATE" | "FROM-CACHE" | "NO-SOURCE" | "FAILED"
            )
        }) {
            TargetTaskExecution::NotExecuted((*non_exec).to_string())
        } else if outcome_tokens.is_empty() {
            TargetTaskExecution::Executed
        } else {
            TargetTaskExecution::NotExecuted(outcome_tokens.join(" "))
        };

        if task_matches(task_path, target_trimmed) {
            exact_status = Some(status);
        } else if target_is_unqualified && task_short_name(task_path) == target_trimmed {
            short_status = Some(match short_status {
                Some(TargetTaskExecution::NotExecuted(prev)) => {
                    TargetTaskExecution::NotExecuted(prev)
                }
                _ => status,
            });
        }
    }

    exact_status
        .or(short_status)
        .unwrap_or(TargetTaskExecution::Missing)
}

fn build_inconclusive_flag_report(
    cfg: &VerifyInputsConfig,
    mode_used: SandboxMode,
    flag: &str,
) -> VerifyInputsReport {
    let manifest_source = cfg
        .fingerprints_path
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    VerifyInputsReport {
        task: cfg.task.clone(),
        sandbox_mode_requested: cfg.sandbox_mode,
        sandbox_mode_used: mode_used,
        manifest_source,
        declared_inputs: Vec::new(),
        symlinked_inputs: Vec::new(),
        symlinked_scaffolding: Vec::new(),
        passed: false,
        inconclusive: true,
        exit_code: -1,
        missing_inputs: Vec::new(),
        suggested_fixes: Vec::new(),
        stdout_excerpt: String::new(),
        stderr_excerpt: String::new(),
        summary: format!(
            "Inconclusive: execution-suppressing Gradle flag '{}' prevents task '{}' from executing its actions; remove it before verifying declared inputs.",
            flag, cfg.task
        ),
        vm_isolation_note: None,
    }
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
    let (passed, inconclusive, execution_status) = if out.exit_code != 0 {
        (false, false, TargetTaskExecution::Missing)
    } else {
        let status = inspect_target_task_execution(&cfg.task, &out.stdout, &out.stderr);
        match status {
            TargetTaskExecution::Executed => (true, false, status),
            TargetTaskExecution::NotExecuted(_) | TargetTaskExecution::Missing => {
                (false, true, status)
            }
        }
    };
    let missing_inputs = if out.exit_code == 0 {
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
    } else if inconclusive {
        match execution_status {
            TargetTaskExecution::NotExecuted(outcome) => format!(
                "Inconclusive: task '{}' exited 0 with outcome '{}' (did not execute its actions); cannot verify declared inputs in isolated {:?} sandbox.",
                cfg.task, outcome, mode_used
            ),
            TargetTaskExecution::Missing => format!(
                "Inconclusive: task '{}' exited 0 without positive execution evidence (`> Task {}`) in Gradle output; cannot verify declared inputs.",
                cfg.task, cfg.task
            ),
            TargetTaskExecution::Executed => unreachable!(),
        }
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
        inconclusive,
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

fn target_task_matches_exclusion(excluded: &str, target_task: &str) -> bool {
    task_matches(excluded, target_task)
        || (!excluded.contains(':') && task_short_name(target_task) == excluded.trim())
}

fn find_suppressing_gradle_flag(gradle_args: &[String], target_task: &str) -> Option<String> {
    let mut iter = gradle_args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--dry-run" || arg == "-m" {
            return Some(arg.clone());
        }
        if arg == "-x" || arg == "--exclude-task" {
            if let Some(next) = iter.next() {
                if target_task_matches_exclusion(next, target_task) {
                    return Some(format!("{arg} {next}"));
                }
            }
        } else if let Some(val) = arg
            .strip_prefix("--exclude-task=")
            .or_else(|| arg.strip_prefix("-x="))
        {
            if target_task_matches_exclusion(val, target_task) {
                return Some(arg.clone());
            }
        }
    }
    None
}

fn find_suppressing_config_flag(cfg: &VerifyInputsConfig) -> Option<String> {
    if let Some(flag) = find_suppressing_gradle_flag(&cfg.gradle_args, &cfg.task) {
        return Some(flag);
    }
    let tokens: Vec<String> = cfg
        .task
        .split_whitespace()
        .map(ToString::to_string)
        .collect();
    if tokens.len() > 1 {
        let primary_task = &tokens[0];
        if let Some(flag) = find_suppressing_gradle_flag(&tokens[1..], primary_task) {
            return Some(flag);
        }
    }
    None
}

fn gradle_args_excludes_task(gradle_args: &[String], task: &str) -> bool {
    let mut iter = gradle_args.iter();
    while let Some(arg) = iter.next() {
        if arg == "-x" || arg == "--exclude-task" {
            if let Some(next) = iter.next() {
                if task_matches(next, task) {
                    return true;
                }
            }
        } else if let Some(val) = arg
            .strip_prefix("--exclude-task=")
            .or_else(|| arg.strip_prefix("-x="))
        {
            if task_matches(val, task) {
                return true;
            }
        }
    }
    false
}

fn append_common_verify_gradle_args(
    args: &mut Vec<String>,
    upstream_tasks: &[String],
    extra_gradle_args: &[String],
) {
    if !extra_gradle_args
        .iter()
        .any(|a| a == "--console" || a.starts_with("--console="))
    {
        args.push("--console=plain".to_string());
    }
    for upstream in upstream_tasks {
        if !gradle_args_excludes_task(extra_gradle_args, upstream) {
            args.push("-x".to_string());
            args.push(upstream.clone());
        }
    }
    args.extend(extra_gradle_args.iter().cloned());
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
    if let Some(flag) = find_suppressing_config_flag(cfg) {
        return Ok(build_inconclusive_flag_report(
            cfg,
            resolve_sandbox_mode(cfg.sandbox_mode).unwrap_or(SandboxMode::Bwrap),
            &flag,
        ));
    }

    let canonical_project =
        fs::canonicalize(&cfg.project_dir).unwrap_or_else(|_| cfg.project_dir.clone());
    let manifest_ctx = load_declared_inputs_for_task(
        &cfg.project_dir,
        &cfg.task,
        cfg.fingerprints_path.as_deref(),
    )?;
    let mut staged_inputs = manifest_ctx.declared_inputs.clone();
    for out in &manifest_ctx.upstream_output_files {
        if !staged_inputs.contains(out) {
            staged_inputs.push(out.clone());
        }
    }
    for raw in &staged_inputs {
        let _ = to_project_relative(&cfg.project_dir, &canonical_project, raw)?;
    }

    if cfg.use_vm && !cfg.vm_offline {
        let mut gradle_args = vec!["--no-build-cache".to_string()];
        append_common_verify_gradle_args(
            &mut gradle_args,
            &manifest_ctx.upstream_tasks,
            &cfg.gradle_args,
        );
        let plan = build_vm_verify_inputs_plan_for_host(
            &canonical_project,
            &cfg.task,
            &staged_inputs,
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
            &manifest_ctx.manifest_path,
            manifest_ctx.declared_inputs,
            staged_inputs,
            Vec::new(),
            out,
            Some("Executed inside VM allowlist isolation (scaffold + declared inputs read-only, build/ read-write).".to_string()),
        ));
    }

    if cfg.use_vm && cfg.vm_offline {
        let mut offline_args = vec![cfg.task.clone(), "--no-build-cache".to_string()];
        append_common_verify_gradle_args(
            &mut offline_args,
            &manifest_ctx.upstream_tasks,
            &cfg.gradle_args,
        );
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
            &manifest_ctx.manifest_path,
            manifest_ctx.declared_inputs,
            staged_inputs,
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
    if let Some(flag) = find_suppressing_config_flag(cfg) {
        return Ok(build_inconclusive_flag_report(cfg, mode_used, &flag));
    }

    let canonical_project =
        fs::canonicalize(&cfg.project_dir).unwrap_or_else(|_| cfg.project_dir.clone());
    let manifest_ctx = load_declared_inputs_for_task(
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
        &canonical_sandbox,
        &manifest_ctx.declared_inputs,
        &manifest_ctx.upstream_output_files,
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
    append_common_verify_gradle_args(&mut args, &manifest_ctx.upstream_tasks, &cfg.gradle_args);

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
        &manifest_ctx.manifest_path,
        manifest_ctx.declared_inputs,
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

// ============================================================================
// Binary Trace Ring Reader (`native/rewind-trace/rewind_trace_ring.h`)
// ============================================================================

pub const TRACE_RING_MAGIC: &[u8; 8] = b"RWTR0001";
pub const TRACE_RING_VERSION: u32 = 1;
pub const TRACE_RING_HEADER_SIZE: usize = 64;
pub const TRACE_RING_SLOT_SIZE: usize = 64;
pub const TRACE_RING_SLOT_PATH_CAP: usize = 48;
pub const TRACE_FLAG_MORE: u8 = 0x01;
pub const TRACE_FLAG_TRUNCATED: u8 = 0x02;
pub const TRACE_FLAG_COMMITTED: u8 = 0x04;
pub const TRACE_OP_CONT: u8 = 7;

/// Filesystem/process operation captured in a trace ring slot.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TraceOpcode {
    Open = 1,
    OpenWrite = 2,
    Fopen = 3,
    Stat = 4,
    Exec = 5,
    Rename = 6,
}

impl TraceOpcode {
    /// Decode a raw slot opcode byte into a [`TraceOpcode`].
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Open),
            2 => Some(Self::OpenWrite),
            3 => Some(Self::Fopen),
            4 => Some(Self::Stat),
            5 => Some(Self::Exec),
            6 => Some(Self::Rename),
            _ => None,
        }
    }

    /// Returns `true` if this opcode represents a read/input-observing access.
    pub fn is_read_access(self) -> bool {
        matches!(self, Self::Open | Self::Fopen | Self::Stat | Self::Exec)
    }
}

/// Decoded trace event reassembled from one or more 64-byte ring slots.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TraceEvent {
    pub opcode: TraceOpcode,
    pub pid: u32,
    pub event_id: u64,
    pub path: String,
    pub truncated: bool,
}

/// Parsed 64-byte header of a `RWTR0001` trace file or SHM ring buffer.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TraceRingHeader {
    pub version: u32,
    pub slot_size: u32,
    pub slot_count: u32,
    pub flags: u32,
    pub head: u64,
    pub dropped: u64,
    pub written: u64,
}

#[derive(Clone, Debug)]
struct PendingTraceEvent {
    opcode: TraceOpcode,
    pid: u32,
    event_id: u64,
    path_bytes: Vec<u8>,
    truncated: bool,
}

impl PendingTraceEvent {
    fn finalize(self) -> TraceEvent {
        TraceEvent {
            opcode: self.opcode,
            pid: self.pid,
            event_id: self.event_id,
            path: String::from_utf8_lossy(&self.path_bytes).into_owned(),
            truncated: self.truncated,
        }
    }
}

/// Reader for `RWTR0001` binary trace files and POSIX SHM ring buffers.
pub struct TraceRingReader;

impl TraceRingReader {
    /// Parse and validate the 64-byte little-endian `RWTR0001` header.
    pub fn parse_header(bytes: &[u8]) -> Result<TraceRingHeader> {
        if bytes.len() < TRACE_RING_HEADER_SIZE {
            bail!(
                "trace ring header truncated: expected at least {} bytes, got {}",
                TRACE_RING_HEADER_SIZE,
                bytes.len()
            );
        }
        if &bytes[0..8] != TRACE_RING_MAGIC {
            bail!("invalid trace ring magic (expected RWTR0001)");
        }
        let version = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
        if version != TRACE_RING_VERSION {
            bail!(
                "unsupported trace ring version {version} (expected {TRACE_RING_VERSION})"
            );
        }
        let slot_size = u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);
        if slot_size != TRACE_RING_SLOT_SIZE as u32 {
            bail!(
                "unsupported trace ring slot_size {slot_size} (expected {TRACE_RING_SLOT_SIZE})"
            );
        }
        let slot_count = u32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let flags = u32::from_le_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        let head = u64::from_le_bytes(bytes[24..32].try_into().unwrap());
        let dropped = u64::from_le_bytes(bytes[32..40].try_into().unwrap());
        let written = u64::from_le_bytes(bytes[40..48].try_into().unwrap());

        Ok(TraceRingHeader {
            version,
            slot_size,
            slot_count,
            flags,
            head,
            dropped,
            written,
        })
    }

    /// Decode a linear trace file (`slot_count == 0`) or SHM ring buffer (`slot_count > 0`).
    pub fn decode_bytes(bytes: &[u8]) -> Result<(TraceRingHeader, Vec<TraceEvent>)> {
        let header = Self::parse_header(bytes)?;
        let mut slot_offsets: Vec<usize> = Vec::new();

        if header.slot_count == 0 {
            let num_slots = (bytes.len() - TRACE_RING_HEADER_SIZE) / TRACE_RING_SLOT_SIZE;
            slot_offsets.reserve(num_slots);
            for i in 0..num_slots {
                slot_offsets.push(TRACE_RING_HEADER_SIZE + i * TRACE_RING_SLOT_SIZE);
            }
        } else {
            if !header.slot_count.is_power_of_two() {
                bail!(
                    "SHM trace ring slot_count {} is not a power of two",
                    header.slot_count
                );
            }
            let slots_bytes = (header.slot_count as usize)
                .checked_mul(TRACE_RING_SLOT_SIZE)
                .context("trace ring slot byte count overflow")?;
            let required_len = TRACE_RING_HEADER_SIZE
                .checked_add(slots_bytes)
                .context("trace ring total byte count overflow")?;
            if bytes.len() < required_len {
                bail!(
                    "SHM trace ring truncated: expected at least {required_len} bytes, got {}",
                    bytes.len()
                );
            }
            let cap = header.slot_count as u64;
            let start = header.head.saturating_sub(cap);
            slot_offsets.reserve((header.head - start) as usize);
            for idx in start..header.head {
                let slot_idx = (idx % cap) as usize;
                slot_offsets.push(TRACE_RING_HEADER_SIZE + slot_idx * TRACE_RING_SLOT_SIZE);
            }
        }

        let mut pending: BTreeMap<(u32, u64), PendingTraceEvent> = BTreeMap::new();
        let mut events: Vec<TraceEvent> = Vec::new();

        for offset in slot_offsets {
            let slot = &bytes[offset..offset + TRACE_RING_SLOT_SIZE];
            let opcode_raw = slot[0];
            let slot_flags = slot[1];
            if opcode_raw == 0 || (slot_flags & TRACE_FLAG_COMMITTED) == 0 {
                continue;
            }

            let path_len =
                (u16::from_le_bytes([slot[2], slot[3]]) as usize).min(TRACE_RING_SLOT_PATH_CAP);
            let pid = u32::from_le_bytes([slot[4], slot[5], slot[6], slot[7]]);
            let event_id = u64::from_le_bytes(slot[8..16].try_into().unwrap());
            let chunk = &slot[16..16 + path_len];
            let has_more = (slot_flags & TRACE_FLAG_MORE) != 0;
            let is_truncated = (slot_flags & TRACE_FLAG_TRUNCATED) != 0;

            if opcode_raw == TRACE_OP_CONT {
                if has_more {
                    if let Some(entry) = pending.get_mut(&(pid, event_id)) {
                        entry.path_bytes.extend_from_slice(chunk);
                        entry.truncated |= is_truncated;
                    }
                } else if let Some(mut entry) = pending.remove(&(pid, event_id)) {
                    entry.path_bytes.extend_from_slice(chunk);
                    entry.truncated |= is_truncated;
                    events.push(entry.finalize());
                }
                continue;
            }

            let Some(opcode) = TraceOpcode::from_u8(opcode_raw) else {
                continue;
            };
            if let Some(prev) = pending.remove(&(pid, event_id)) {
                events.push(prev.finalize());
            }

            if has_more {
                pending.insert(
                    (pid, event_id),
                    PendingTraceEvent {
                        opcode,
                        pid,
                        event_id,
                        path_bytes: chunk.to_vec(),
                        truncated: is_truncated,
                    },
                );
            } else {
                events.push(TraceEvent {
                    opcode,
                    pid,
                    event_id,
                    path: String::from_utf8_lossy(chunk).into_owned(),
                    truncated: is_truncated,
                });
            }
        }

        for (_, leftover) in pending {
            events.push(leftover.finalize());
        }

        Ok((header, events))
    }

    /// Read and decode a single `RWTR0001` trace file from disk.
    pub fn read_file(path: &Path) -> Result<Vec<TraceEvent>> {
        let bytes = fs::read(path)
            .with_context(|| format!("failed to read trace file '{}'", path.display()))?;
        let (_, events) = Self::decode_bytes(&bytes)?;
        Ok(events)
    }

    /// Read a trace directory or a base trace file along with `<base>.<pid>` siblings.
    pub fn read_file_and_pid_siblings(base_path: &Path) -> Result<Vec<TraceEvent>> {
        let mut all_events = Vec::new();
        if base_path.is_dir() {
            let mut entries: Vec<(String, PathBuf)> = Vec::new();
            for entry in fs::read_dir(base_path)
                .with_context(|| format!("failed to read trace dir '{}'", base_path.display()))?
            {
                let entry = entry?;
                let path = entry.path();
                if path.is_file() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    entries.push((name, path));
                }
            }
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            for (_, path) in entries {
                let Ok(mut f) = fs::File::open(&path) else {
                    continue;
                };
                let mut magic = [0u8; 8];
                if f.read_exact(&mut magic).is_ok() && &magic == TRACE_RING_MAGIC {
                    all_events.extend(Self::read_file(&path)?);
                }
            }
            return Ok(all_events);
        }

        if base_path.is_file() {
            all_events.extend(Self::read_file(base_path)?);
        }

        if let (Some(raw_parent), Some(base_name)) = (
            base_path.parent(),
            base_path.file_name().and_then(|n| n.to_str()),
        ) {
            let parent = if raw_parent.as_os_str().is_empty() {
                Path::new(".")
            } else {
                raw_parent
            };
            if parent.is_dir() {
                let prefix = format!("{base_name}.");
                let mut siblings: Vec<(u32, String, PathBuf)> = Vec::new();
                for entry in fs::read_dir(parent)
                    .with_context(|| format!("failed to read dir '{}'", parent.display()))?
                {
                    let entry = entry?;
                    let path = entry.path();
                    if !path.is_file() {
                        continue;
                    }
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if let Some(suffix) = name.strip_prefix(&prefix) {
                        if let Ok(pid) = suffix.parse::<u32>() {
                            siblings.push((pid, name, path));
                        }
                    }
                }
                siblings.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
                for (_, _, sibling_path) in siblings {
                    all_events.extend(Self::read_file(&sibling_path)?);
                }
            }
        }

        Ok(all_events)
    }

    /// Read and decode a POSIX shared-memory `RWTR0001` ring buffer via safe two-stage `mmap`.
    #[cfg(unix)]
    pub fn read_shm(shm_name: &str) -> Result<Vec<TraceEvent>> {
        mod unix_shm {
            use std::ffi::{c_char, c_int, c_void};

            pub const O_RDONLY: c_int = 0;
            pub const PROT_READ: c_int = 1;
            pub const MAP_SHARED: c_int = 1;
            pub const MAP_FAILED: *mut c_void = usize::MAX as *mut c_void;

            extern "C" {
                pub fn shm_open(name: *const c_char, oflag: c_int, ...) -> c_int;
                pub fn mmap(
                    addr: *mut c_void,
                    len: usize,
                    prot: c_int,
                    flags: c_int,
                    fd: c_int,
                    offset: i64,
                ) -> *mut c_void;
                pub fn munmap(addr: *mut c_void, len: usize) -> c_int;
                pub fn close(fd: c_int) -> c_int;
            }
        }

        struct FdGuard(std::ffi::c_int);
        impl Drop for FdGuard {
            fn drop(&mut self) {
                unsafe {
                    unix_shm::close(self.0);
                }
            }
        }

        let normalized = if shm_name.starts_with('/') {
            shm_name.to_string()
        } else {
            format!("/{shm_name}")
        };
        let c_name = std::ffi::CString::new(normalized.as_str())
            .with_context(|| format!("invalid SHM name '{shm_name}'"))?;

        let fd = unsafe {
            unix_shm::shm_open(
                c_name.as_ptr(),
                unix_shm::O_RDONLY,
                0 as std::ffi::c_int,
            )
        };
        if fd < 0 {
            let err = std::io::Error::last_os_error();
            bail!("shm_open('{normalized}') failed: {err}");
        }
        let fd_guard = FdGuard(fd);

        let hdr_ptr = unsafe {
            unix_shm::mmap(
                std::ptr::null_mut(),
                TRACE_RING_HEADER_SIZE,
                unix_shm::PROT_READ,
                unix_shm::MAP_SHARED,
                fd_guard.0,
                0,
            )
        };
        if hdr_ptr == unix_shm::MAP_FAILED {
            let err = std::io::Error::last_os_error();
            bail!("mmap header('{normalized}') failed: {err}");
        }
        let mut hdr_bytes = [0u8; TRACE_RING_HEADER_SIZE];
        unsafe {
            std::ptr::copy_nonoverlapping(
                hdr_ptr as *const u8,
                hdr_bytes.as_mut_ptr(),
                TRACE_RING_HEADER_SIZE,
            );
            unix_shm::munmap(hdr_ptr, TRACE_RING_HEADER_SIZE);
        }

        let header = Self::parse_header(&hdr_bytes)?;
        if header.slot_count == 0 {
            bail!("SHM trace ring '{normalized}' has slot_count == 0");
        }
        let slots_bytes = (header.slot_count as usize)
            .checked_mul(TRACE_RING_SLOT_SIZE)
            .context("SHM trace ring size overflow")?;
        let total_size = TRACE_RING_HEADER_SIZE
            .checked_add(slots_bytes)
            .context("SHM trace ring total size overflow")?;
        const MAX_SHM_MAP_BYTES: usize = 64 * 1024 * 1024;
        if total_size > MAX_SHM_MAP_BYTES {
            bail!(
                "SHM trace ring '{normalized}' size {total_size} exceeds 64 MiB safety cap"
            );
        }

        let full_ptr = unsafe {
            unix_shm::mmap(
                std::ptr::null_mut(),
                total_size,
                unix_shm::PROT_READ,
                unix_shm::MAP_SHARED,
                fd_guard.0,
                0,
            )
        };
        if full_ptr == unix_shm::MAP_FAILED {
            let err = std::io::Error::last_os_error();
            bail!("mmap('{normalized}', {total_size}) failed: {err}");
        }

        let mut buf = vec![0u8; total_size];
        unsafe {
            std::ptr::copy_nonoverlapping(full_ptr as *const u8, buf.as_mut_ptr(), total_size);
            unix_shm::munmap(full_ptr, total_size);
        }
        drop(fd_guard);

        let (_, events) = Self::decode_bytes(&buf)?;
        Ok(events)
    }

    /// Read and decode a POSIX shared-memory `RWTR0001` ring buffer (unsupported on non-Unix).
    #[cfg(not(unix))]
    pub fn read_shm(_shm_name: &str) -> Result<Vec<TraceEvent>> {
        bail!("POSIX shared memory tracing is only supported on Unix")
    }
}

/// Find sorted, deduplicated project-relative read accesses outside `allowlisted_real_paths`.
pub fn find_undeclared_traced_reads(
    events: &[TraceEvent],
    canonical_project: &Path,
    allowlisted_real_paths: &BTreeSet<PathBuf>,
) -> Vec<String> {
    let project_aliases = macos_seatbelt_path_aliases(canonical_project);
    let mut allow_aliases = Vec::new();
    for allowed in allowlisted_real_paths {
        allow_aliases.extend(macos_seatbelt_path_aliases(allowed));
    }

    let mut undeclared = BTreeSet::new();
    for ev in events {
        if !ev.opcode.is_read_access() || ev.path.is_empty() {
            continue;
        }
        let raw_path = Path::new(&ev.path);
        let rel_path: Option<PathBuf> = if raw_path.is_relative() {
            if raw_path
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
            {
                None
            } else {
                Some(raw_path.to_path_buf())
            }
        } else {
            project_aliases
                .iter()
                .find_map(|proj_alias| {
                    raw_path
                        .strip_prefix(proj_alias)
                        .ok()
                        .map(Path::to_path_buf)
                })
                .or_else(|| {
                    macos_seatbelt_path_aliases(raw_path)
                        .into_iter()
                        .find_map(|cand| {
                            project_aliases.iter().find_map(|proj_alias| {
                                cand.strip_prefix(proj_alias).ok().map(Path::to_path_buf)
                            })
                        })
                })
                .or_else(|| {
                    fs::canonicalize(raw_path).ok().and_then(|real| {
                        project_aliases.iter().find_map(|proj_alias| {
                            real.strip_prefix(proj_alias).ok().map(Path::to_path_buf)
                        })
                    })
                })
        };

        let Some(rel) = rel_path else {
            continue;
        };
        let rel_norm = normalize_slash_path(&rel.to_string_lossy());
        if rel_norm.is_empty() || rel_norm == "." {
            continue;
        }
        if rel_norm == "build"
            || rel_norm.starts_with("build/")
            || rel_norm == ".gradle"
            || rel_norm.starts_with(".gradle/")
        {
            continue;
        }

        let abs_candidate = canonical_project.join(&rel);
        let candidate_aliases = macos_seatbelt_path_aliases(&abs_candidate);
        let is_allowlisted = candidate_aliases.iter().any(|cand| {
            allow_aliases
                .iter()
                .any(|allowed| cand == allowed || cand.starts_with(allowed))
        });
        if !is_allowlisted {
            undeclared.insert(rel_norm);
        }
    }

    undeclared.into_iter().collect()
}

/// Configure `DYLD_INSERT_LIBRARIES` / `LD_PRELOAD` and trace output env vars on a `Command`.
pub fn configure_trace_command_env(
    cmd: &mut Command,
    lib_path: &Path,
    trace_file: Option<&Path>,
    trace_shm: Option<&str>,
) {
    if cfg!(target_os = "macos") {
        cmd.env("DYLD_INSERT_LIBRARIES", lib_path);
    } else if cfg!(target_os = "linux") {
        cmd.env("LD_PRELOAD", lib_path);
    }
    if let Some(file) = trace_file {
        cmd.env("REWIND_TRACE_FILE", file);
    }
    if let Some(shm) = trace_shm {
        cmd.env("REWIND_TRACE_SHM", shm);
    }
}

// ============================================================================
// Linux Landlock LSM Read-Allowlist Support
// ============================================================================

pub const SYS_LANDLOCK_CREATE_RULESET: i64 = 444;
pub const SYS_LANDLOCK_ADD_RULE: i64 = 445;
pub const SYS_LANDLOCK_RESTRICT_SELF: i64 = 446;
pub const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1 << 0;
pub const LANDLOCK_RULE_PATH_BENEATH: u32 = 1;
pub const LANDLOCK_ACCESS_FS_EXECUTE: u64 = 1 << 0;
pub const LANDLOCK_ACCESS_FS_WRITE_FILE: u64 = 1 << 1;
pub const LANDLOCK_ACCESS_FS_READ_FILE: u64 = 1 << 2;
pub const LANDLOCK_ACCESS_FS_READ_DIR: u64 = 1 << 3;
pub const LANDLOCK_ACCESS_FS_REMOVE_DIR: u64 = 1 << 4;
pub const LANDLOCK_ACCESS_FS_REMOVE_FILE: u64 = 1 << 5;
pub const LANDLOCK_ACCESS_FS_MAKE_CHAR: u64 = 1 << 6;
pub const LANDLOCK_ACCESS_FS_MAKE_DIR: u64 = 1 << 7;
pub const LANDLOCK_ACCESS_FS_MAKE_REG: u64 = 1 << 8;
pub const LANDLOCK_ACCESS_FS_MAKE_SOCK: u64 = 1 << 9;
pub const LANDLOCK_ACCESS_FS_MAKE_FIFO: u64 = 1 << 10;
pub const LANDLOCK_ACCESS_FS_MAKE_BLOCK: u64 = 1 << 11;
pub const LANDLOCK_ACCESS_FS_MAKE_SYM: u64 = 1 << 12;
pub const LANDLOCK_ACCESS_FS_REFER: u64 = 1 << 13;
pub const LANDLOCK_ACCESS_FS_TRUNCATE: u64 = 1 << 14;
pub const LANDLOCK_ACCESS_FS_FILE_ONLY_MASK: u64 = LANDLOCK_ACCESS_FS_EXECUTE
    | LANDLOCK_ACCESS_FS_WRITE_FILE
    | LANDLOCK_ACCESS_FS_READ_FILE
    | LANDLOCK_ACCESS_FS_TRUNCATE;
pub const LANDLOCK_ACCESS_FS_READ_DIR_MASK: u64 =
    LANDLOCK_ACCESS_FS_EXECUTE | LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_READ_DIR;
pub const LANDLOCK_ACCESS_FS_READ_FILE_MASK: u64 =
    LANDLOCK_ACCESS_FS_EXECUTE | LANDLOCK_ACCESS_FS_READ_FILE;
pub const LANDLOCK_ACCESS_FS_V1_ALL: u64 = (1 << 13) - 1;
pub const LANDLOCK_ACCESS_FS_V2_ALL: u64 = (1 << 14) - 1;
pub const LANDLOCK_ACCESS_FS_V3_ALL: u64 = (1 << 15) - 1;

#[cfg(target_os = "linux")]
#[repr(C)]
struct LandlockRulesetAttr {
    handled_access_fs: u64,
}

#[cfg(target_os = "linux")]
#[repr(C, packed)]
struct LandlockPathBeneathAttr {
    allowed_access: u64,
    parent_fd: i32,
}

/// Result of probing Linux kernel Landlock LSM availability.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LandlockProbeResult {
    pub supported: bool,
    pub abi_version: Option<u32>,
    pub reason: String,
}

/// Single path rule in a [`LandlockRulesetPlan`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LandlockRule {
    pub path: PathBuf,
    pub access_mask: u64,
    pub is_dir: bool,
}

/// Complete, ABI-clamped Landlock ruleset ready to be enforced on a child process.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LandlockRulesetPlan {
    pub abi_version: u32,
    pub handled_access_fs: u64,
    pub rules: Vec<LandlockRule>,
}

/// Builder for constructing deduplicated, ABI-clamped [`LandlockRulesetPlan`] instances.
pub struct LandlockRulesetBuilder {
    abi_version: u32,
    handled_access_fs: u64,
    entries: BTreeMap<PathBuf, (u64, bool)>,
}

impl LandlockRulesetBuilder {
    /// Create a builder clamping `handled_access_fs` to the target Landlock ABI version.
    pub fn new(abi_version: u32) -> Self {
        let handled_access_fs = match abi_version {
            0..=1 => LANDLOCK_ACCESS_FS_V1_ALL,
            2 => LANDLOCK_ACCESS_FS_V2_ALL,
            _ => LANDLOCK_ACCESS_FS_V3_ALL,
        };
        Self {
            abi_version,
            handled_access_fs,
            entries: BTreeMap::new(),
        }
    }

    fn insert_entry(&mut self, path: PathBuf, mask: u64, is_dir: bool) {
        self.entries
            .entry(path)
            .and_modify(|(existing_mask, existing_is_dir)| {
                *existing_mask |= mask;
                *existing_is_dir |= is_dir;
            })
            .or_insert((mask, is_dir));
    }

    /// Allow read + execute + list access on a directory path.
    pub fn allow_read_dir(&mut self, path: impl Into<PathBuf>) -> &mut Self {
        self.insert_entry(path.into(), LANDLOCK_ACCESS_FS_READ_DIR_MASK, true);
        self
    }

    /// Allow read + execute access on a regular file path.
    pub fn allow_read_file(&mut self, path: impl Into<PathBuf>) -> &mut Self {
        self.insert_entry(path.into(), LANDLOCK_ACCESS_FS_READ_FILE_MASK, false);
        self
    }

    /// Allow read access on a path, choosing directory vs file access bits via `path.is_dir()`.
    pub fn allow_read_path(&mut self, path: impl Into<PathBuf>) -> &mut Self {
        let path = path.into();
        if path.is_dir() {
            self.allow_read_dir(path)
        } else {
            self.allow_read_file(path)
        }
    }

    /// Allow full read/write/create/remove access on a directory path.
    pub fn allow_read_write_dir(&mut self, path: impl Into<PathBuf>) -> &mut Self {
        self.insert_entry(path.into(), self.handled_access_fs, true);
        self
    }

    /// Allow read/write/truncate/execute access on a regular file path.
    pub fn allow_read_write_file(&mut self, path: impl Into<PathBuf>) -> &mut Self {
        self.insert_entry(path.into(), LANDLOCK_ACCESS_FS_FILE_ONLY_MASK, false);
        self
    }

    /// Allow read/write access on a path, choosing directory vs file access bits via `path.is_dir()`.
    pub fn allow_read_write_path(&mut self, path: impl Into<PathBuf>) -> &mut Self {
        let path = path.into();
        if path.is_dir() {
            self.allow_read_write_dir(path)
        } else {
            self.allow_read_write_file(path)
        }
    }

    /// Build a task-input allowlist plan that keeps `canonical_project` unreadable except for declared inputs.
    pub fn for_task_input_allowlist(
        abi_version: u32,
        canonical_project: &Path,
        sandbox_dir: &Path,
        gradle_home: &Path,
        allowlisted_real_paths: &BTreeSet<PathBuf>,
        extra_ro_paths: &[PathBuf],
    ) -> LandlockRulesetPlan {
        let mut builder = Self::new(abi_version);
        let overlaps_project = |candidate: &Path| -> bool {
            canonical_project.starts_with(candidate) || candidate.starts_with(canonical_project)
        };

        for sys_dir in [
            "/usr", "/lib", "/lib64", "/bin", "/sbin", "/etc", "/proc", "/dev", "/sys",
        ] {
            let p = Path::new(sys_dir);
            if !overlaps_project(p) {
                builder.allow_read_dir(p);
            }
        }

        if let Some(java_home) = std::env::var_os("JAVA_HOME").filter(|v| !v.is_empty()) {
            let p = PathBuf::from(java_home);
            if !overlaps_project(&p) {
                builder.allow_read_dir(p);
            }
        }

        let toolchains_root = default_toolchains_root();
        if !overlaps_project(&toolchains_root) {
            builder.allow_read_dir(toolchains_root);
        }

        for extra in extra_ro_paths {
            if !overlaps_project(extra) {
                builder.allow_read_path(extra);
            }
        }

        builder.allow_read_write_dir(sandbox_dir);
        builder.allow_read_write_dir(gradle_home);

        let project_under_tmp = canonical_project.starts_with(Path::new("/tmp"))
            || canonical_project.starts_with(Path::new("/var/tmp"));
        if !project_under_tmp {
            builder.allow_read_write_dir("/tmp");
            builder.allow_read_write_dir("/var/tmp");
        }

        for allowed in allowlisted_real_paths {
            builder.allow_read_path(allowed);
        }

        builder.build()
    }

    /// Finalize rules, merging duplicates and clamping masks to `handled_access_fs` and file-only bits.
    pub fn build(self) -> LandlockRulesetPlan {
        let rules = self
            .entries
            .into_iter()
            .map(|(path, (mask, is_dir))| {
                let mut access_mask = mask & self.handled_access_fs;
                if !is_dir {
                    access_mask &= LANDLOCK_ACCESS_FS_FILE_ONLY_MASK;
                }
                LandlockRule {
                    path,
                    access_mask,
                    is_dir,
                }
            })
            .collect();
        LandlockRulesetPlan {
            abi_version: self.abi_version,
            handled_access_fs: self.handled_access_fs,
            rules,
        }
    }
}

/// Probe Linux kernel Landlock LSM ABI support (`kernel >= 5.13`).
#[cfg(target_os = "linux")]
pub fn probe_landlock_support() -> LandlockProbeResult {
    extern "C" {
        fn syscall(num: std::ffi::c_long, ...) -> std::ffi::c_long;
    }

    let ret = unsafe {
        syscall(
            SYS_LANDLOCK_CREATE_RULESET as std::ffi::c_long,
            std::ptr::null::<u8>(),
            0usize,
            LANDLOCK_CREATE_RULESET_VERSION as std::ffi::c_long,
        )
    };
    if ret >= 1 {
        LandlockProbeResult {
            supported: true,
            abi_version: Some(ret as u32),
            reason: format!("Landlock ABI v{ret} supported"),
        }
    } else {
        let err = std::io::Error::last_os_error();
        LandlockProbeResult {
            supported: false,
            abi_version: None,
            reason: format!("Landlock unavailable: {err}"),
        }
    }
}

/// Probe Linux kernel Landlock LSM ABI support (non-Linux always returns unsupported).
#[cfg(not(target_os = "linux"))]
pub fn probe_landlock_support() -> LandlockProbeResult {
    LandlockProbeResult {
        supported: false,
        abi_version: None,
        reason: "Landlock LSM is only supported on Linux (kernel >= 5.13)".to_string(),
    }
}

/// Resolve [`SandboxMode::Landlock`] to `Landlock`, falling back to `Bwrap` or `Symlink`.
pub fn resolve_landlock_or_fallback(probe: &LandlockProbeResult, has_bwrap: bool) -> SandboxMode {
    if probe.supported {
        SandboxMode::Landlock
    } else if has_bwrap {
        SandboxMode::Bwrap
    } else {
        SandboxMode::Symlink
    }
}

/// Enforce a [`LandlockRulesetPlan`] on the calling process (Linux kernel >= 5.13).
#[cfg(target_os = "linux")]
pub fn apply_landlock_plan(plan: &LandlockRulesetPlan) -> Result<()> {
    use std::ffi::{c_int, c_long, c_ulong, CString};
    use std::os::unix::ffi::OsStrExt;

    mod linux_landlock {
        use std::ffi::{c_char, c_int, c_long};

        pub const PR_SET_NO_NEW_PRIVS: c_int = 38;
        pub const O_PATH: c_int = 0o10000000;
        pub const O_CLOEXEC: c_int = 0o2000000;

        extern "C" {
            pub fn syscall(num: c_long, ...) -> c_long;
            pub fn prctl(option: c_int, ...) -> c_int;
            pub fn open(pathname: *const c_char, flags: c_int, ...) -> c_int;
            pub fn close(fd: c_int) -> c_int;
        }
    }

    struct CloseGuard(c_int);
    impl Drop for CloseGuard {
        fn drop(&mut self) {
            unsafe {
                linux_landlock::close(self.0);
            }
        }
    }

    let rc = unsafe {
        linux_landlock::prctl(
            linux_landlock::PR_SET_NO_NEW_PRIVS,
            1 as c_ulong,
            0 as c_ulong,
            0 as c_ulong,
            0 as c_ulong,
        )
    };
    if rc < 0 {
        let err = std::io::Error::last_os_error();
        bail!("prctl(PR_SET_NO_NEW_PRIVS) failed: {err}");
    }

    let attr = LandlockRulesetAttr {
        handled_access_fs: plan.handled_access_fs,
    };
    let ruleset_fd = unsafe {
        linux_landlock::syscall(
            SYS_LANDLOCK_CREATE_RULESET as c_long,
            &attr as *const LandlockRulesetAttr,
            std::mem::size_of::<LandlockRulesetAttr>(),
            0 as c_long,
        )
    };
    if ruleset_fd < 0 {
        let err = std::io::Error::last_os_error();
        bail!("landlock_create_ruleset failed: {err}");
    }
    let ruleset_guard = CloseGuard(ruleset_fd as c_int);

    for rule in &plan.rules {
        if !rule.path.exists() {
            continue;
        }
        let Ok(c_path) = CString::new(rule.path.as_os_str().as_bytes()) else {
            continue;
        };
        let parent_fd = unsafe {
            linux_landlock::open(
                c_path.as_ptr(),
                linux_landlock::O_PATH | linux_landlock::O_CLOEXEC,
                0 as c_int,
            )
        };
        if parent_fd < 0 {
            continue;
        }
        let parent_guard = CloseGuard(parent_fd);

        let mut allowed_access = rule.access_mask & plan.handled_access_fs;
        if !rule.path.is_dir() {
            allowed_access &= LANDLOCK_ACCESS_FS_FILE_ONLY_MASK;
        }
        if allowed_access == 0 {
            continue;
        }
        let path_attr = LandlockPathBeneathAttr {
            allowed_access,
            parent_fd: parent_guard.0,
        };
        let add_rc = unsafe {
            linux_landlock::syscall(
                SYS_LANDLOCK_ADD_RULE as c_long,
                ruleset_guard.0 as c_long,
                LANDLOCK_RULE_PATH_BENEATH as c_long,
                &path_attr as *const LandlockPathBeneathAttr,
                0 as c_long,
            )
        };
        if add_rc < 0 {
            let err = std::io::Error::last_os_error();
            bail!(
                "landlock_add_rule failed for '{}': {err}",
                rule.path.display()
            );
        }
    }

    let restrict_rc = unsafe {
        linux_landlock::syscall(
            SYS_LANDLOCK_RESTRICT_SELF as c_long,
            ruleset_guard.0 as c_long,
            0 as c_long,
        )
    };
    if restrict_rc < 0 {
        let err = std::io::Error::last_os_error();
        bail!("landlock_restrict_self failed: {err}");
    }

    Ok(())
}

/// Enforce a [`LandlockRulesetPlan`] (unsupported on non-Linux).
#[cfg(not(target_os = "linux"))]
pub fn apply_landlock_plan(_plan: &LandlockRulesetPlan) -> Result<()> {
    bail!("Landlock LSM is only supported on Linux (kernel >= 5.13)")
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
                stdout: "> Task :compileJava\nBUILD SUCCESSFUL\n".to_string(),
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
        assert!(!args.windows(3).any(|a| a == ["--ro-bind", "/", "/"]));
        assert!(args.windows(2).any(|a| a == ["--tmpfs", "/tmp"]));
        let root_str = root.to_str().unwrap();
        assert!(args.windows(2).any(|a| a == ["--tmpfs", root_str]));
        for path in ["/sandbox", "/cache"] {
            assert!(args.windows(3).any(|a| a == ["--bind", path, path]));
        }
        for path in &inputs {
            let p = path.to_str().unwrap();
            assert!(args.windows(3).any(|a| a == ["--ro-bind", p, p]));
        }
    }

    #[test]
    fn verify_inputs_stages_upstream_outputs_and_excludes_upstream_task() {
        let proj = tempfile::tempdir().unwrap();
        let root = proj.path();
        fs::create_dir_all(root.join("src/main/java")).unwrap();
        fs::create_dir_all(root.join("build/classes/java/main")).unwrap();
        fs::create_dir_all(root.join("build/reports/rewind")).unwrap();
        fs::write(root.join("settings.gradle"), "rootProject.name = 'app'\n").unwrap();
        fs::write(root.join("build.gradle"), "plugins { id 'java' }\n").unwrap();
        fs::write(root.join("src/main/java/App.java"), "class App {}\n").unwrap();
        fs::write(
            root.join("build/classes/java/main/App.class"),
            b"classbytes",
        )
        .unwrap();
        fs::write(
            root.join("build/classes/java/main/Helper.class"),
            b"helperbytes",
        )
        .unwrap();

        let manifest = serde_json::json!({
            "schemaVersion": "rewind-cache-fingerprints/v1",
            "tasks": [
                {
                    "taskPath": ":compileJava",
                    "inputFiles": ["src/main/java/App.java"],
                    "outputFiles": [
                        "build/classes/java/main/App.class",
                        "build/classes/java/main/Helper.class"
                    ]
                },
                {
                    "taskPath": ":jar",
                    "inputFiles": ["build/classes/java/main/App.class"]
                }
            ]
        });
        fs::write(
            root.join("build/reports/rewind/cache-fingerprints.json"),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();

        let cfg = VerifyInputsConfig {
            project_dir: root.to_path_buf(),
            task: ":jar".to_string(),
            sandbox_mode: SandboxMode::Symlink,
            ..Default::default()
        };

        let report = verify_task_inputs_with_runner(&cfg, |inv| {
            assert!(inv
                .work_dir
                .join("build/classes/java/main/App.class")
                .exists());
            assert!(!inv
                .work_dir
                .join("build/classes/java/main/Helper.class")
                .exists());
            assert!(!inv.work_dir.join("src/main/java/App.java").exists());
            assert!(inv.args.contains(&"--console=plain".to_string()));
            assert!(inv
                .args
                .windows(2)
                .any(|w| w[0] == "-x" && w[1] == ":compileJava"));

            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :jar\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();

        assert!(report.passed);
        assert!(report
            .symlinked_inputs
            .contains(&"build/classes/java/main/App.class".to_string()));
        assert!(!report
            .symlinked_inputs
            .contains(&"build/classes/java/main/Helper.class".to_string()));

        // Respect explicit user exclusion and --console=... without duplicating flags.
        let cfg_explicit = VerifyInputsConfig {
            project_dir: root.to_path_buf(),
            task: ":jar".to_string(),
            sandbox_mode: SandboxMode::Symlink,
            gradle_args: vec![
                "-x".to_string(),
                ":compileJava".to_string(),
                "--console=rich".to_string(),
            ],
            ..Default::default()
        };
        let report_explicit = verify_task_inputs_with_runner(&cfg_explicit, |inv| {
            let x_count = inv.args.iter().filter(|a| *a == "-x").count();
            assert_eq!(x_count, 1);
            assert!(!inv.args.contains(&"--console=plain".to_string()));
            assert!(inv.args.contains(&"--console=rich".to_string()));
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :jar\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert!(report_explicit.passed);
    }

    #[test]
    fn bwrap_command_does_not_mount_root_ro_bind_and_isolates_project() {
        let proj = tempfile::tempdir().unwrap();
        let root = proj.path();
        write_test_project(root);
        let work = Path::new("/tmp/rewind-work");
        let gradle_home = Path::new("/tmp/rewind-gradle-home");
        let allowed = root.join("src/main/resources/declared.txt");
        let inputs = BTreeSet::from([allowed.clone()]);

        let cmd = bwrap_command(root, work, gradle_home, &inputs);
        let args: Vec<_> = cmd.get_args().map(|s| s.to_str().unwrap()).collect();

        assert!(!args.windows(3).any(|a| a == ["--ro-bind", "/", "/"]));
        for sys_dir in ["/usr", "/etc", "/bin"] {
            if Path::new(sys_dir).exists() {
                assert!(
                    args.windows(3)
                        .any(|a| a == ["--ro-bind", sys_dir, sys_dir]),
                    "expected --ro-bind for {sys_dir} in {args:?}"
                );
            }
        }
        assert!(args.windows(2).any(|a| a == ["--dev", "/dev"]));
        assert!(args.windows(2).any(|a| a == ["--proc", "/proc"]));
        assert!(args.windows(2).any(|a| a == ["--tmpfs", "/tmp"]));
        let root_str = root.to_str().unwrap();
        assert!(args.windows(2).any(|a| a == ["--tmpfs", root_str]));
        assert!(args
            .windows(3)
            .any(|a| a == ["--bind", "/tmp/rewind-work", "/tmp/rewind-work"]));
        assert!(args.windows(3).any(|a| {
            a == [
                "--bind",
                "/tmp/rewind-gradle-home",
                "/tmp/rewind-gradle-home",
            ]
        }));
        let allowed_str = allowed.to_str().unwrap();
        assert!(args
            .windows(3)
            .any(|a| a == ["--ro-bind", allowed_str, allowed_str]));
    }

    #[test]
    fn populate_scaffolding_includes_build_logic_and_version_catalog() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        for file in [
            "build-logic/build.gradle.kts",
            "build-logic/src/main/kotlin/Conventions.kt",
            "build-logic/build/stale.class",
            "gradle/libs.versions.toml",
            ".mvn/wrapper/maven-wrapper.properties",
            "subproject/custom.gradle.kts",
            "src/test/resources/fixture.gradle",
            "build/generated.gradle",
            ".gradle/cache.bin",
            ".rewind/state.json",
        ] {
            let path = tmp.path().join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "").unwrap();
        }
        let mut paths = BTreeSet::new();
        populate_scaffolding_symlinks(tmp.path(), out.path(), &mut paths, &mut BTreeSet::new())
            .unwrap();
        assert!(paths.contains("build-logic/build.gradle.kts"));
        assert!(paths.contains("build-logic/src/main/kotlin/Conventions.kt"));
        assert!(paths.contains("gradle/libs.versions.toml"));
        assert!(paths.contains(".mvn/wrapper/maven-wrapper.properties"));
        assert!(paths.contains("subproject/custom.gradle.kts"));
        assert!(!paths.contains("build-logic/build/stale.class"));
        assert!(!paths.contains("src/test/resources/fixture.gradle"));
        assert!(!paths.contains("build/generated.gradle"));
        assert!(!paths.contains(".gradle/cache.bin"));
        assert!(!paths.contains(".rewind/state.json"));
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

    fn build_trace_header(
        slot_count: u32,
        flags: u32,
        head: u64,
        dropped: u64,
        written: u64,
    ) -> [u8; TRACE_RING_HEADER_SIZE] {
        let mut hdr = [0u8; TRACE_RING_HEADER_SIZE];
        hdr[0..8].copy_from_slice(TRACE_RING_MAGIC);
        hdr[8..12].copy_from_slice(&TRACE_RING_VERSION.to_le_bytes());
        hdr[12..16].copy_from_slice(&(TRACE_RING_SLOT_SIZE as u32).to_le_bytes());
        hdr[16..20].copy_from_slice(&slot_count.to_le_bytes());
        hdr[20..24].copy_from_slice(&flags.to_le_bytes());
        hdr[24..32].copy_from_slice(&head.to_le_bytes());
        hdr[32..40].copy_from_slice(&dropped.to_le_bytes());
        hdr[40..48].copy_from_slice(&written.to_le_bytes());
        hdr
    }

    fn build_trace_slot(
        opcode: u8,
        flags: u8,
        pid: u32,
        event_id: u64,
        path_chunk: &[u8],
    ) -> [u8; TRACE_RING_SLOT_SIZE] {
        let mut slot = [0u8; TRACE_RING_SLOT_SIZE];
        let len = path_chunk.len().min(TRACE_RING_SLOT_PATH_CAP);
        slot[0] = opcode;
        slot[1] = flags;
        slot[2..4].copy_from_slice(&(len as u16).to_le_bytes());
        slot[4..8].copy_from_slice(&pid.to_le_bytes());
        slot[8..16].copy_from_slice(&event_id.to_le_bytes());
        slot[16..16 + len].copy_from_slice(&path_chunk[..len]);
        slot
    }

    #[test]
    fn trace_ring_reader_decodes_single_and_multi_slot_linear_file() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&build_trace_header(0, 0, 10, 0, 10));

        // Short single-slot events covering all 6 opcodes.
        buf.extend_from_slice(&build_trace_slot(
            TraceOpcode::Open as u8,
            TRACE_FLAG_COMMITTED,
            101,
            1,
            b"/proj/src/main/resources/declared.txt",
        ));
        buf.extend_from_slice(&build_trace_slot(
            TraceOpcode::OpenWrite as u8,
            TRACE_FLAG_COMMITTED,
            101,
            2,
            b"/proj/src/main/resources/undeclared_write.txt",
        ));
        buf.extend_from_slice(&build_trace_slot(
            TraceOpcode::Fopen as u8,
            TRACE_FLAG_COMMITTED,
            101,
            3,
            b"/proj/src/main/resources/secret.cfg",
        ));

        // Uncommitted slot (flags = 0) must be ignored.
        buf.extend_from_slice(&build_trace_slot(
            TraceOpcode::Open as u8,
            0,
            101,
            99,
            b"/proj/uncommitted.txt",
        ));

        // Empty slot (opcode = 0) must be ignored.
        buf.extend_from_slice(&build_trace_slot(0, TRACE_FLAG_COMMITTED, 101, 100, b"ignored"));

        // Long 130-byte path spanning 3 slots (48 + 48 + 34 = 130), interleaved with PID 202.
        let long_path = format!("/proj/{}/tail.dat", "a".repeat(115));
        assert_eq!(long_path.len(), 130);
        let long_bytes = long_path.as_bytes();

        buf.extend_from_slice(&build_trace_slot(
            TraceOpcode::Stat as u8,
            TRACE_FLAG_COMMITTED | TRACE_FLAG_MORE,
            101,
            4,
            &long_bytes[0..48],
        ));
        // Interleaved PID 202 event (Exec) while PID 101 continuation is in flight.
        buf.extend_from_slice(&build_trace_slot(
            TraceOpcode::Exec as u8,
            TRACE_FLAG_COMMITTED,
            202,
            1,
            b"/usr/bin/env",
        ));
        buf.extend_from_slice(&build_trace_slot(
            TRACE_OP_CONT,
            TRACE_FLAG_COMMITTED | TRACE_FLAG_MORE,
            101,
            4,
            &long_bytes[48..96],
        ));
        // Interleaved PID 202 Rename event.
        buf.extend_from_slice(&build_trace_slot(
            TraceOpcode::Rename as u8,
            TRACE_FLAG_COMMITTED,
            202,
            2,
            b"/proj/build/out.tmp",
        ));
        buf.extend_from_slice(&build_trace_slot(
            TRACE_OP_CONT,
            TRACE_FLAG_COMMITTED,
            101,
            4,
            &long_bytes[96..130],
        ));
        // Ignored build/ and .gradle/ reads + external read.
        buf.extend_from_slice(&build_trace_slot(
            TraceOpcode::Open as u8,
            TRACE_FLAG_COMMITTED,
            202,
            3,
            b"/proj/build/generated/tmp.txt",
        ));
        buf.extend_from_slice(&build_trace_slot(
            TraceOpcode::Open as u8,
            TRACE_FLAG_COMMITTED,
            202,
            4,
            b"/proj/.gradle/caches/x.bin",
        ));

        let (hdr, events) = TraceRingReader::decode_bytes(&buf).unwrap();
        assert_eq!(hdr.version, TRACE_RING_VERSION);
        assert_eq!(hdr.slot_count, 0);
        assert_eq!(events.len(), 8);
        assert_eq!(events[0].opcode, TraceOpcode::Open);
        assert_eq!(events[1].opcode, TraceOpcode::OpenWrite);
        assert_eq!(events[2].opcode, TraceOpcode::Fopen);
        assert_eq!(events[3].opcode, TraceOpcode::Exec);
        assert_eq!(events[3].pid, 202);
        assert_eq!(events[4].opcode, TraceOpcode::Rename);
        assert_eq!(events[5].opcode, TraceOpcode::Stat);
        assert_eq!(events[5].pid, 101);
        assert_eq!(events[5].event_id, 4);
        assert_eq!(events[5].path, long_path);
        assert!(!events[5].truncated);

        let project = Path::new("/proj");
        let allowlisted = BTreeSet::from([PathBuf::from("/proj/src/main/resources/declared.txt")]);
        let undeclared = find_undeclared_traced_reads(&events, project, &allowlisted);
        let expected_rel_long = long_path.strip_prefix("/proj/").unwrap().to_string();
        assert_eq!(
            undeclared,
            vec![
                expected_rel_long,
                "src/main/resources/secret.cfg".to_string()
            ]
        );
    }

    #[test]
    fn trace_ring_reader_decodes_wrapped_shm_ring_and_rejects_bad_magic() {
        // Power-of-2 ring of 4 slots, head = 6 => scans logical indices 2, 3, 4, 5 (slot 2, 3, 0, 1).
        let mut buf = vec![0u8; TRACE_RING_HEADER_SIZE + 4 * TRACE_RING_SLOT_SIZE];
        buf[0..TRACE_RING_HEADER_SIZE].copy_from_slice(&build_trace_header(4, 0, 6, 2, 6));

        let write_slot = |ring: &mut [u8], slot_idx: usize, slot: [u8; TRACE_RING_SLOT_SIZE]| {
            let off = TRACE_RING_HEADER_SIZE + slot_idx * TRACE_RING_SLOT_SIZE;
            ring[off..off + TRACE_RING_SLOT_SIZE].copy_from_slice(&slot);
        };

        // idx 2 (slot 2): orphaned continuation slot whose starter at idx 1 was overwritten.
        write_slot(
            &mut buf,
            2,
            build_trace_slot(TRACE_OP_CONT, TRACE_FLAG_COMMITTED, 50, 1, b"/orphaned"),
        );
        // idx 3 (slot 3): starter of wrapped multi-slot event.
        write_slot(
            &mut buf,
            3,
            build_trace_slot(
                TraceOpcode::Open as u8,
                TRACE_FLAG_COMMITTED | TRACE_FLAG_MORE,
                50,
                2,
                b"/proj/part1/",
            ),
        );
        // idx 4 (slot 0): continuation finishing idx 3.
        write_slot(
            &mut buf,
            0,
            build_trace_slot(
                TRACE_OP_CONT,
                TRACE_FLAG_COMMITTED | TRACE_FLAG_TRUNCATED,
                50,
                2,
                b"part2.txt",
            ),
        );
        // idx 5 (slot 1): single-slot Stat event.
        write_slot(
            &mut buf,
            1,
            build_trace_slot(TraceOpcode::Stat as u8, TRACE_FLAG_COMMITTED, 51, 9, b"/proj/s.txt"),
        );

        let (hdr, events) = TraceRingReader::decode_bytes(&buf).unwrap();
        assert_eq!(hdr.slot_count, 4);
        assert_eq!(hdr.head, 6);
        assert_eq!(hdr.dropped, 2);
        assert_eq!(events.len(), 2);
        assert_eq!(
            events[0],
            TraceEvent {
                opcode: TraceOpcode::Open,
                pid: 50,
                event_id: 2,
                path: "/proj/part1/part2.txt".to_string(),
                truncated: true,
            }
        );
        assert_eq!(
            events[1],
            TraceEvent {
                opcode: TraceOpcode::Stat,
                pid: 51,
                event_id: 9,
                path: "/proj/s.txt".to_string(),
                truncated: false,
            }
        );

        // Reject invalid magic.
        let mut bad_magic = buf.clone();
        bad_magic[0..8].copy_from_slice(b"BADMAGIC");
        assert!(TraceRingReader::decode_bytes(&bad_magic).is_err());

        // Reject bad version.
        let mut bad_ver = buf.clone();
        bad_ver[8..12].copy_from_slice(&2u32.to_le_bytes());
        assert!(TraceRingReader::decode_bytes(&bad_ver).is_err());

        // Reject bad slot_size.
        let mut bad_slot_size = buf.clone();
        bad_slot_size[12..16].copy_from_slice(&32u32.to_le_bytes());
        assert!(TraceRingReader::decode_bytes(&bad_slot_size).is_err());

        // Reject non-power-of-two SHM slot_count.
        let mut bad_pow2 = buf.clone();
        bad_pow2[16..20].copy_from_slice(&3u32.to_le_bytes());
        assert!(TraceRingReader::decode_bytes(&bad_pow2).is_err());

        // Reject truncated header.
        assert!(TraceRingReader::decode_bytes(&buf[..32]).is_err());
    }

    #[test]
    fn trace_ring_reader_reads_pid_sibling_files_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("trace.rwtr");

        let mut f1 = Vec::new();
        f1.extend_from_slice(&build_trace_header(0, 0, 1, 0, 1));
        f1.extend_from_slice(&build_trace_slot(
            TraceOpcode::Open as u8,
            TRACE_FLAG_COMMITTED,
            1001,
            1,
            b"/proj/a.txt",
        ));

        let mut f2 = Vec::new();
        f2.extend_from_slice(&build_trace_header(0, 0, 1, 0, 1));
        f2.extend_from_slice(&build_trace_slot(
            TraceOpcode::Fopen as u8,
            TRACE_FLAG_COMMITTED,
            1002,
            1,
            b"/proj/b.txt",
        ));

        fs::write(dir.path().join("trace.rwtr.1002"), &f2).unwrap();
        fs::write(dir.path().join("trace.rwtr.1001"), &f1).unwrap();
        // Non-PID sibling should be ignored by sibling scan.
        fs::write(dir.path().join("trace.rwtr.bak"), b"not a trace").unwrap();

        let events = TraceRingReader::read_file_and_pid_siblings(&base).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].pid, 1001);
        assert_eq!(events[0].path, "/proj/a.txt");
        assert_eq!(events[1].pid, 1002);
        assert_eq!(events[1].path, "/proj/b.txt");

        // Directory mode reads all RWTR0001 files deterministically and ignores non-magic files.
        let dir_events = TraceRingReader::read_file_and_pid_siblings(dir.path()).unwrap();
        assert_eq!(dir_events.len(), 2);

        // Verify configure_trace_command_env sets trace env vars.
        let mut cmd = Command::new("echo");
        configure_trace_command_env(
            &mut cmd,
            Path::new("/opt/librewind_trace.so"),
            Some(&base),
            Some("/rw_shm_1"),
        );
        let envs: BTreeMap<String, String> = cmd
            .get_envs()
            .filter_map(|(k, v)| {
                Some((
                    k.to_str()?.to_string(),
                    v?.to_str()?.to_string(),
                ))
            })
            .collect();
        assert_eq!(
            envs.get("REWIND_TRACE_FILE").map(String::as_str),
            Some(base.to_str().unwrap())
        );
        assert_eq!(
            envs.get("REWIND_TRACE_SHM").map(String::as_str),
            Some("/rw_shm_1")
        );
        if cfg!(target_os = "macos") {
            assert_eq!(
                envs.get("DYLD_INSERT_LIBRARIES").map(String::as_str),
                Some("/opt/librewind_trace.so")
            );
        } else if cfg!(target_os = "linux") {
            assert_eq!(
                envs.get("LD_PRELOAD").map(String::as_str),
                Some("/opt/librewind_trace.so")
            );
        }
    }

    #[test]
    fn seatbelt_profile_canonicalizes_private_var_tmp_escapes_and_allows_dyld_jdk() {
        let proj_var = Path::new("/var/folders/x/proj");
        let sandbox = Path::new("/tmp/sbx");
        let declared_file = Path::new("/var/folders/x/proj/src/declared.txt");
        let inputs = BTreeSet::from([declared_file.to_path_buf()]);

        let profile_var = build_seatbelt_profile(proj_var, sandbox, &inputs);
        assert!(profile_var.contains("(deny file-read* (subpath \"/var/folders/x/proj\"))"));
        assert!(
            profile_var.contains("(deny file-read* (subpath \"/private/var/folders/x/proj\"))")
        );
        assert!(profile_var.contains("(allow file-read* (subpath \"/System/Library/dyld\"))"));
        assert!(profile_var.contains(
            "(allow file-read* (subpath \"/System/Volumes/Preboot/Cryptexes/OS/System/Library/dyld\"))"
        ));
        assert!(
            profile_var.contains("(allow file-read* (subpath \"/Library/Java/JavaVirtualMachines\"))")
        );
        assert!(profile_var.contains("(allow file-read* (subpath \"/usr/lib\"))"));
        assert!(profile_var.contains("(allow file-read* (literal \"/var/folders/x/proj/src/declared.txt\"))"));
        assert!(profile_var.contains("(allow file-read* (literal \"/private/var/folders/x/proj/src/declared.txt\"))"));
        assert!(profile_var.contains("(allow file-read-metadata (literal \"/private/var/folders/x/proj/src\"))"));
        assert!(!profile_var.contains("undeclared"));

        // Special characters (\, ", \n) must be escaped/stripped so quotes cannot break Seatbelt syntax.
        let weird_proj = Path::new("/tmp/my \"quoted\"\\dir\nproj");
        let weird_profile = build_seatbelt_profile(weird_proj, sandbox, &BTreeSet::new());
        assert!(weird_profile.contains(
            "(deny file-read* (subpath \"/tmp/my \\\"quoted\\\"\\\\dirproj\"))"
        ));
        assert!(weird_profile.contains(
            "(deny file-read* (subpath \"/private/tmp/my \\\"quoted\\\"\\\\dirproj\"))"
        ));
        for line in weird_profile.lines() {
            // Every non-header rule line must be balanced on a single line.
            if line.starts_with("(deny") || line.starts_with("(allow file-read") {
                assert!(line.ends_with(')'), "malformed multi-line rule: {line}");
            }
        }
    }

    #[test]
    fn landlock_ruleset_builder_clamps_abi_masks_and_isolates_project_root() {
        let mut b1 = LandlockRulesetBuilder::new(1);
        b1.allow_read_file("/etc/hosts");
        b1.allow_read_write_file("/tmp/rw_file");
        let p1 = b1.build();
        assert_eq!(p1.handled_access_fs, LANDLOCK_ACCESS_FS_V1_ALL);
        let etc_rule = p1.rules.iter().find(|r| r.path == Path::new("/etc/hosts")).unwrap();
        assert_eq!(etc_rule.access_mask & LANDLOCK_ACCESS_FS_READ_DIR, 0);
        assert_eq!(etc_rule.access_mask & LANDLOCK_ACCESS_FS_MAKE_DIR, 0);
        let rw_file_rule = p1
            .rules
            .iter()
            .find(|r| r.path == Path::new("/tmp/rw_file"))
            .unwrap();
        // ABI v1 must clamp out TRUNCATE (v3) and dir-only bits.
        assert_eq!(rw_file_rule.access_mask & LANDLOCK_ACCESS_FS_TRUNCATE, 0);
        assert_eq!(rw_file_rule.access_mask & LANDLOCK_ACCESS_FS_MAKE_DIR, 0);
        assert_ne!(rw_file_rule.access_mask & LANDLOCK_ACCESS_FS_WRITE_FILE, 0);

        let p2 = LandlockRulesetBuilder::new(2).build();
        assert_eq!(p2.handled_access_fs, LANDLOCK_ACCESS_FS_V2_ALL);
        let p3 = LandlockRulesetBuilder::new(3).build();
        assert_eq!(p3.handled_access_fs, LANDLOCK_ACCESS_FS_V3_ALL);

        // Non-/tmp project: /tmp and /var/tmp get RW, project root is NOT allowed.
        let proj = Path::new("/workspace/proj");
        let sbx = Path::new("/var/sandbox/run1");
        let ghome = Path::new("/var/gradle-home");
        let allowed_file = Path::new("/workspace/proj/src/Input.java");
        let allowlisted = BTreeSet::from([allowed_file.to_path_buf()]);
        let plan_non_tmp = LandlockRulesetBuilder::for_task_input_allowlist(
            3,
            proj,
            sbx,
            ghome,
            &allowlisted,
            &[PathBuf::from("/workspace"), PathBuf::from("/opt/sdk")],
        );
        assert!(plan_non_tmp.rules.iter().any(|r| r.path == Path::new("/usr")));
        assert!(plan_non_tmp.rules.iter().any(|r| r.path == Path::new("/opt/sdk")));
        // Ancestor /workspace of project must NOT be added as RO!
        assert!(!plan_non_tmp.rules.iter().any(|r| r.path == Path::new("/workspace")));
        assert!(!plan_non_tmp.rules.iter().any(|r| r.path == proj));
        assert!(plan_non_tmp.rules.iter().any(|r| r.path == allowed_file));
        assert!(plan_non_tmp
            .rules
            .iter()
            .any(|r| r.path == sbx && (r.access_mask & LANDLOCK_ACCESS_FS_WRITE_FILE) != 0));
        assert!(plan_non_tmp
            .rules
            .iter()
            .any(|r| r.path == Path::new("/tmp") && (r.access_mask & LANDLOCK_ACCESS_FS_WRITE_FILE) != 0));

        // Project under /tmp: /tmp and /var/tmp MUST NOT be granted RW!
        let tmp_proj = Path::new("/tmp/myproj");
        let tmp_allowed = BTreeSet::from([PathBuf::from("/tmp/myproj/declared.txt")]);
        let plan_tmp = LandlockRulesetBuilder::for_task_input_allowlist(
            3,
            tmp_proj,
            sbx,
            ghome,
            &tmp_allowed,
            &[],
        );
        assert!(!plan_tmp.rules.iter().any(|r| r.path == Path::new("/tmp")));
        assert!(!plan_tmp.rules.iter().any(|r| r.path == Path::new("/var/tmp")));
        assert!(!plan_tmp.rules.iter().any(|r| r.path == tmp_proj));
        assert!(plan_tmp.rules.iter().any(|r| r.path == sbx));
        assert!(plan_tmp.rules.iter().any(|r| r.path == ghome));
        assert!(plan_tmp
            .rules
            .iter()
            .any(|r| r.path == Path::new("/tmp/myproj/declared.txt")));

        // Fallback resolution logic.
        let supported = LandlockProbeResult {
            supported: true,
            abi_version: Some(3),
            reason: "ok".to_string(),
        };
        let unsupported = LandlockProbeResult {
            supported: false,
            abi_version: None,
            reason: "old kernel".to_string(),
        };
        assert_eq!(
            resolve_landlock_or_fallback(&supported, false),
            SandboxMode::Landlock
        );
        assert_eq!(
            resolve_landlock_or_fallback(&unsupported, true),
            SandboxMode::Bwrap
        );
        assert_eq!(
            resolve_landlock_or_fallback(&unsupported, false),
            SandboxMode::Symlink
        );
    }

    #[test]
    fn verify_inputs_rejects_traversal_and_outside_sandbox_destinations() {
        let proj = tempfile::tempdir().unwrap();
        write_test_project(proj.path());
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("secret.txt"), "secret").unwrap();

        // 1. Direct relative path validation rejects ParentDir, RootDir, CurDir-only, and empty.
        for bad_rel in ["", ".", "..", "../secret.txt", "src/../../secret.txt", "/etc/passwd"] {
            assert!(
                validate_sandbox_rel_path(Path::new(bad_rel)).is_err(),
                "expected validate_sandbox_rel_path to reject '{bad_rel}'"
            );
        }

        // 2. Manifest containing traversal paths fails before creating directories outside sandbox.
        let escape_target = outside.path().join("escaped_dir/evil.txt");
        let bad_manifest = proj.path().join("bad-manifest.json");
        for bad_input in [
            "../../escaped_dir/evil.txt",
            "src/../../escaped_dir/evil.txt",
            ".",
            "",
            &format!("{}/../../escaped_dir/evil.txt", proj.path().display()),
        ] {
            let manifest = serde_json::json!({
                "tasks": [{
                    "taskPath": ":processCustom",
                    "inputFiles": [bad_input]
                }]
            });
            fs::write(&bad_manifest, serde_json::to_string(&manifest).unwrap()).unwrap();
            let cfg = VerifyInputsConfig {
                project_dir: proj.path().to_path_buf(),
                task: ":processCustom".to_string(),
                fingerprints_path: Some(bad_manifest.clone()),
                sandbox_mode: SandboxMode::Symlink,
                ..Default::default()
            };
            let err = verify_task_inputs_with_runner(&cfg, |_| {
                panic!("runner must not run for traversal input '{bad_input}'")
            })
            .unwrap_err();
            assert!(
                err.to_string().contains("normal components")
                    || err.to_string().contains("must not be empty")
                    || err.to_string().contains("traversal"),
                "unexpected error for '{bad_input}': {err}"
            );
            assert!(!escape_target.parent().unwrap().exists());
        }

        // 3. Extra allowed traversal path is also rejected, while `./...` works.
        let cfg_bad_extra = VerifyInputsConfig {
            project_dir: proj.path().to_path_buf(),
            task: ":processCustom".to_string(),
            sandbox_mode: SandboxMode::Symlink,
            extra_allowed_paths: vec![PathBuf::from("../secret.txt")],
            ..Default::default()
        };
        assert!(verify_task_inputs_with_runner(&cfg_bad_extra, |_| unreachable!()).is_err());

        let cfg_curdir_extra = VerifyInputsConfig {
            project_dir: proj.path().to_path_buf(),
            task: ":processCustom".to_string(),
            sandbox_mode: SandboxMode::Symlink,
            extra_allowed_paths: vec![PathBuf::from("./src/main/resources/undeclared.txt")],
            ..Default::default()
        };
        let report_ok = verify_task_inputs_with_runner(&cfg_curdir_extra, |inv| {
            assert!(inv.work_dir.join("src/main/resources/undeclared.txt").exists());
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :processCustom\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert!(report_ok.passed);

        // 4. Pre-existing symlink inside sandbox pointing outside cannot be traversed to create dirs/links.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let sandbox = tempfile::tempdir().unwrap();
            let canon_sandbox = fs::canonicalize(sandbox.path()).unwrap();
            let outside_dir = outside.path().join("sandbox_escape_target");
            fs::create_dir_all(&outside_dir).unwrap();
            symlink(&outside_dir, sandbox.path().join("escape_dir")).unwrap();

            let err = create_symlink_or_copy(
                &proj.path().join("src/main/resources/declared.txt"),
                sandbox.path(),
                &canon_sandbox,
                Path::new("escape_dir/nested/link.txt"),
            )
            .unwrap_err();
            assert!(
                err.to_string().contains("outside sandbox")
                    || err.to_string().contains("escapes sandbox"),
                "{err}"
            );
            assert!(!outside_dir.join("nested").exists());
        }
    }

    #[test]
    fn verify_inputs_requires_positive_task_execution_and_rejects_suppressing_flags() {
        let proj = tempfile::tempdir().unwrap();
        write_test_project(proj.path());

        // 1. Execution-suppressing flags must return passed=false, inconclusive=true without invoking runner.
        for bad_args in [
            vec!["--dry-run".to_string()],
            vec!["-m".to_string()],
            vec!["-x".to_string(), ":processCustom".to_string()],
            vec!["-x".to_string(), "processCustom".to_string()],
            vec!["--exclude-task".to_string(), ":processCustom".to_string()],
            vec!["--exclude-task=processCustom".to_string()],
        ] {
            let cfg = VerifyInputsConfig {
                project_dir: proj.path().to_path_buf(),
                task: ":processCustom".to_string(),
                sandbox_mode: SandboxMode::Symlink,
                gradle_args: bad_args.clone(),
                ..Default::default()
            };
            let report = verify_task_inputs_with_runner(&cfg, |_| {
                panic!("runner must not execute when {bad_args:?} suppresses target task")
            })
            .unwrap();
            assert!(!report.passed, "expected !passed for {bad_args:?}");
            assert!(report.inconclusive, "expected inconclusive for {bad_args:?}");
            assert!(report.summary.starts_with("Inconclusive:"), "{}", report.summary);
        }

        // 2. Non-executing Gradle outcomes (even with exit_code == 0) must NOT report passed=true.
        for non_exec_stdout in [
            "> Task :processCustom UP-TO-DATE\nBUILD SUCCESSFUL\n",
            "> Task :processCustom SKIPPED\nBUILD SUCCESSFUL\n",
            "> Task :processCustom FROM-CACHE\nBUILD SUCCESSFUL\n",
            "> Task :processCustom NO-SOURCE\nBUILD SUCCESSFUL\n",
            "BUILD SUCCESSFUL\n",
            ":processCustom SKIPPED\nBUILD SUCCESSFUL\n",
        ] {
            let cfg = VerifyInputsConfig {
                project_dir: proj.path().to_path_buf(),
                task: ":processCustom".to_string(),
                sandbox_mode: SandboxMode::Symlink,
                ..Default::default()
            };
            let report = verify_task_inputs_with_runner(&cfg, |_| {
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: non_exec_stdout.to_string(),
                    stderr: String::new(),
                })
            })
            .unwrap();
            assert!(!report.passed, "must not pass for stdout: {non_exec_stdout:?}");
            assert!(report.inconclusive, "expected inconclusive for stdout: {non_exec_stdout:?}");
        }

        // 3. Positive execution evidence (including ANSI-styled rich console) passes.
        let cfg_ok = VerifyInputsConfig {
            project_dir: proj.path().to_path_buf(),
            task: ":processCustom".to_string(),
            sandbox_mode: SandboxMode::Symlink,
            ..Default::default()
        };
        let report_ok = verify_task_inputs_with_runner(&cfg_ok, |_| {
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "\x1b[1m> Task :processCustom\x1b[m\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert!(report_ok.passed);
        assert!(!report_ok.inconclusive);
    }

    #[test]
    fn verify_inputs_stages_only_overlapping_upstream_outputs_and_declared_children() {
        let proj = tempfile::tempdir().unwrap();
        let root = proj.path();
        fs::create_dir_all(root.join("build/generated")).unwrap();
        fs::create_dir_all(root.join("build/other")).unwrap();
        fs::create_dir_all(root.join("build/reports/rewind")).unwrap();
        fs::write(root.join("settings.gradle"), "rootProject.name = 'app'\n").unwrap();
        fs::write(root.join("build.gradle"), "// demo\n").unwrap();
        fs::write(root.join("build/generated/used.json"), "{\"ok\":true}\n").unwrap();
        fs::write(root.join("build/generated/unused.json"), "{\"secret\":true}\n").unwrap();
        fs::write(root.join("build/other/sibling.txt"), "sibling\n").unwrap();

        let manifest = serde_json::json!({
            "schemaVersion": "rewind-cache-fingerprints/v1",
            "tasks": [
                {
                    "taskPath": ":generate",
                    "inputFiles": [],
                    "outputFiles": [
                        "build/generated",
                        "build/other/sibling.txt"
                    ]
                },
                {
                    "taskPath": ":consumeFile",
                    "inputFiles": ["build/generated/used.json"]
                },
                {
                    "taskPath": ":consumeDir",
                    "inputFiles": ["build/generated"]
                }
            ]
        });
        fs::write(
            root.join("build/reports/rewind/cache-fingerprints.json"),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();

        // Consumer declaring single child file inside upstream output directory:
        // must exclude `:generate`, stage ONLY `build/generated/used.json`, and NOT stage
        // `build/generated/unused.json` or `build/other/sibling.txt`.
        let cfg_child = VerifyInputsConfig {
            project_dir: root.to_path_buf(),
            task: ":consumeFile".to_string(),
            sandbox_mode: SandboxMode::Symlink,
            ..Default::default()
        };
        let report_child = verify_task_inputs_with_runner(&cfg_child, |inv| {
            assert!(inv.args.windows(2).any(|w| w == ["-x", ":generate"]));
            assert!(inv.work_dir.join("build/generated/used.json").is_file());
            assert!(!inv.work_dir.join("build/generated/unused.json").exists());
            assert!(!inv.work_dir.join("build/other/sibling.txt").exists());
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :consumeFile\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert!(report_child.passed);
        assert_eq!(
            report_child.symlinked_inputs,
            vec!["build/generated/used.json".to_string()]
        );

        // Consumer declaring parent directory while another task outputs a child inside it:
        // staging must succeed cleanly without violating symlink containment.
        let manifest_rev = serde_json::json!({
            "schemaVersion": "rewind-cache-fingerprints/v1",
            "tasks": [
                {
                    "taskPath": ":genChild",
                    "inputFiles": [],
                    "outputFiles": ["build/generated/used.json"]
                },
                {
                    "taskPath": ":consumeDir",
                    "inputFiles": ["build/generated"]
                }
            ]
        });
        let rev_path = root.join("rev-manifest.json");
        fs::write(&rev_path, serde_json::to_string(&manifest_rev).unwrap()).unwrap();
        let cfg_dir = VerifyInputsConfig {
            project_dir: root.to_path_buf(),
            task: ":consumeDir".to_string(),
            fingerprints_path: Some(rev_path),
            sandbox_mode: SandboxMode::Symlink,
            ..Default::default()
        };
        let report_dir = verify_task_inputs_with_runner(&cfg_dir, |inv| {
            assert!(inv.args.windows(2).any(|w| w == ["-x", ":genChild"]));
            assert!(inv.work_dir.join("build/generated/used.json").is_file());
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :consumeDir\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert!(report_dir.passed);
    }

    #[test]
    fn verify_inputs_excludes_non_overlapping_producers_and_declared_dependencies() {
        let proj = tempfile::tempdir().unwrap();
        let root = proj.path();
        fs::create_dir_all(root.join("src/main/resources")).unwrap();
        fs::create_dir_all(root.join("build/generated")).unwrap();
        fs::create_dir_all(root.join("build/shared")).unwrap();
        fs::create_dir_all(root.join("build/reports/rewind")).unwrap();
        fs::write(root.join("settings.gradle"), "rootProject.name = 'app'\n").unwrap();
        fs::write(root.join("build.gradle"), "// demo\n").unwrap();
        fs::write(root.join("src/main/resources/declared.txt"), "ok\n").unwrap();
        fs::write(root.join("build/generated/secret.txt"), "undeclared\n").unwrap();
        fs::write(root.join("build/shared/used.txt"), "used\n").unwrap();
        fs::write(root.join("build/shared/unused.txt"), "unused\n").unwrap();

        let manifest = serde_json::json!({
            "schemaVersion": "rewind-cache-fingerprints/v1",
            "tasks": [
                {
                    "taskPath": ":generateSecret",
                    "inputFiles": [],
                    "outputFiles": ["build/generated/secret.txt"]
                },
                {
                    "taskPath": ":generateShared",
                    "inputFiles": [],
                    "outputFiles": ["build/shared"]
                },
                {
                    "taskPath": ":prepStep",
                    "inputFiles": [],
                    "outputFiles": []
                },
                {
                    "taskPath": ":consume",
                    "dependsOn": [":prepStep"],
                    "inputFiles": [
                        "src/main/resources/declared.txt",
                        "build/shared/used.txt"
                    ]
                }
            ]
        });
        fs::write(
            root.join("build/reports/rewind/cache-fingerprints.json"),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();

        let cfg = VerifyInputsConfig {
            project_dir: root.to_path_buf(),
            task: ":consume".to_string(),
            sandbox_mode: SandboxMode::Symlink,
            ..Default::default()
        };

        let report = verify_task_inputs_with_runner(&cfg, |inv| {
            // Non-overlapping producer AND declared dependency MUST both be excluded with -x.
            assert!(
                inv.args.windows(2).any(|w| w == ["-x", ":generateSecret"]),
                "expected -x :generateSecret in {:?}",
                inv.args
            );
            assert!(
                inv.args.windows(2).any(|w| w == ["-x", ":generateShared"]),
                "expected -x :generateShared in {:?}",
                inv.args
            );
            assert!(
                inv.args.windows(2).any(|w| w == ["-x", ":prepStep"]),
                "expected -x :prepStep in {:?}",
                inv.args
            );
            assert!(
                !inv.args.windows(2).any(|w| w == ["-x", ":consume"]),
                "target task must not exclude itself: {:?}",
                inv.args
            );

            // Declared/overlapping inputs MUST be staged; non-overlapping producer outputs MUST NOT.
            assert!(inv.work_dir.join("src/main/resources/declared.txt").is_file());
            assert!(inv.work_dir.join("build/shared/used.txt").is_file());
            assert!(!inv.work_dir.join("build/generated/secret.txt").exists());
            assert!(!inv.work_dir.join("build/shared/unused.txt").exists());

            let missing_abs = inv.work_dir.join("build/generated/secret.txt");
            Ok(GradleInvocationOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: format!(
                    "Execution failed for task ':consume'.\n> java.nio.file.NoSuchFileException: {}",
                    missing_abs.display()
                ),
            })
        })
        .unwrap();

        assert!(!report.passed);
        assert!(!report.inconclusive);
        assert_eq!(report.missing_inputs.len(), 1);
        assert_eq!(
            report.missing_inputs[0].missing_path,
            "build/generated/secret.txt"
        );
    }
}
