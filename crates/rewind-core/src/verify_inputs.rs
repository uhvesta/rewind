//! Task input-allowlist verifier, fingerprint diffing, and annotation advisor.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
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

#[derive(Clone, Debug, Default)]
struct ParsedOutputs {
    files: BTreeSet<String>,
    dirs: BTreeSet<String>,
}

impl ParsedOutputs {
    fn is_empty(&self) -> bool {
        self.files.is_empty() && self.dirs.is_empty()
    }
}

#[derive(Clone, Debug, Default)]
struct ParsedTaskFingerprint {
    input_files: BTreeSet<String>,
    input_dirs: BTreeSet<String>,
    empty_input_dirs: BTreeSet<String>,
    outputs: Option<ParsedOutputs>,
    depends_on: Option<Vec<String>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum StagedInputKind {
    RegularFile,
    Directory,
    ExtraAllowed,
}

/// Entry kind preserved in an allowlist for post-execution trace verification.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum AllowlistEntryKind {
    /// Exact regular-file entry (no descendant prefix matching).
    RegularFile,
    /// Explicitly declared directory entry (descendant prefix matching allowed).
    Directory,
}

fn is_windows_absolute_path(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    let is_drive = bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes.len() == 2 || matches!(bytes[2], b'\\' | b'/'));
    if is_drive {
        return true;
    }
    if raw.starts_with(r"\\?\") || raw.starts_with(r"\\.\") {
        return true;
    }
    if let Some(rest) = raw.strip_prefix(r"\\") {
        return !rest.is_empty()
            && !rest.starts_with(['\\', '/'])
            && rest.contains(['\\', '/']);
    }
    false
}

fn is_windows_formatted_path(raw: &str) -> bool {
    cfg!(windows) || is_windows_absolute_path(raw)
}

fn normalize_slash_path(raw: &str) -> String {
    let normalized: std::borrow::Cow<'_, str> = if is_windows_formatted_path(raw) {
        std::borrow::Cow::Owned(raw.replace('\\', "/"))
    } else {
        std::borrow::Cow::Borrowed(raw)
    };
    strip_leading_curdir(&normalized).to_string()
}

fn normalize_absolute_gradle_task_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        String::new()
    } else if trimmed.starts_with(':') {
        trimmed.to_string()
    } else {
        format!(":{trimmed}")
    }
}

fn task_matches(candidate: &str, requested: &str) -> bool {
    if candidate == requested {
        return true;
    }
    let norm_cand = candidate.trim_start_matches(':');
    let norm_req = requested.trim_start_matches(':');
    norm_cand == norm_req
}

fn manifest_candidate_paths(project_dir: &Path) -> [PathBuf; 4] {
    [
        project_dir.join("build/reports/rewind/cache-fingerprints.json"),
        project_dir.join("build/reports/rewind/task-fingerprints.json"),
        project_dir.join("build/reports/rewind/task-io-manifest.json"),
        project_dir.join(".rewind/task-io-manifest.json"),
    ]
}

fn manifest_has_dep_or_output_metadata(tasks: &BTreeMap<String, ParsedTaskFingerprint>) -> bool {
    tasks.values().any(|fp| {
        fp.outputs.as_ref().is_some_and(|o| !o.is_empty())
            || fp.depends_on.as_ref().is_some_and(|d| !d.is_empty())
    })
}

fn manifest_has_explicit_dep_or_output_fields(
    tasks: &BTreeMap<String, ParsedTaskFingerprint>,
) -> bool {
    tasks
        .values()
        .any(|fp| fp.outputs.is_some() || fp.depends_on.is_some())
}

fn resolve_manifest_path(project_dir: &Path, explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(p) = explicit {
        if !p.is_file() {
            bail!("manifest file not found: '{}'", p.display());
        }
        return Ok(p.to_path_buf());
    }

    for c in manifest_candidate_paths(project_dir) {
        if c.is_file() {
            return Ok(c);
        }
    }
    bail!(
        "no cache-fingerprints.json or task-io-manifest.json found in '{}'",
        project_dir.display()
    )
}

fn parse_input_files_value_strict(
    path: &Path,
    task_path: &str,
    key: &str,
    val: &Value,
) -> Result<BTreeSet<String>> {
    let mut set = BTreeSet::new();
    match val {
        Value::Array(items) => {
            for (idx, item) in items.iter().enumerate() {
                match item {
                    Value::String(s) => {
                        set.insert(normalize_slash_path(s));
                    }
                    Value::Object(obj) => {
                        let Some(raw_path) = obj.get("path").and_then(|v| v.as_str()) else {
                            bail!(
                                "malformed object entry at index {} in '{}' for task '{}' in '{}': missing string 'path'",
                                idx,
                                key,
                                task_path,
                                path.display()
                            );
                        };
                        set.insert(normalize_slash_path(raw_path));
                    }
                    _ => {
                        bail!(
                            "malformed element at index {} in '{}' for task '{}' in '{}': expected string or object with 'path'",
                            idx,
                            key,
                            task_path,
                            path.display()
                        );
                    }
                }
            }
        }
        Value::Object(obj) => {
            for k in obj.keys() {
                set.insert(normalize_slash_path(k));
            }
        }
        _ => {
            bail!(
                "malformed '{}' for task '{}' in '{}': expected array or object",
                key,
                task_path,
                path.display()
            );
        }
    }
    Ok(set)
}

fn parse_task_dependencies_value_strict(
    path: &Path,
    task_path: &str,
    obj: &serde_json::Map<String, Value>,
) -> Result<Option<Vec<String>>> {
    let mut seen_key = false;
    let mut deps = BTreeSet::new();
    for key in [
        "dependsOn",
        "depends_on",
        "taskDependencies",
        "task_dependencies",
        "dependencies",
        "predecessors",
    ] {
        let Some(val) = obj.get(key) else {
            continue;
        };
        let Some(arr) = val.as_array() else {
            bail!(
                "malformed '{}' for task '{}' in '{}': expected array",
                key,
                task_path,
                path.display()
            );
        };
        seen_key = true;
        for (idx, item) in arr.iter().enumerate() {
            let raw = match item {
                Value::String(s) => s.as_str(),
                Value::Object(dep_obj) => dep_obj
                    .get("taskPath")
                    .and_then(|v| v.as_str())
                    .or_else(|| dep_obj.get("path").and_then(|v| v.as_str()))
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "malformed dependency object at index {} in '{}' for task '{}' in '{}': missing string 'taskPath' or 'path'",
                            idx,
                            key,
                            task_path,
                            path.display()
                        )
                    })?,
                _ => {
                    bail!(
                        "malformed dependency element at index {} in '{}' for task '{}' in '{}': expected string or object",
                        idx,
                        key,
                        task_path,
                        path.display()
                    );
                }
            };
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                deps.insert(trimmed.to_string());
            }
        }
    }
    Ok(seen_key.then(|| deps.into_iter().collect()))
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

    let mut by_task = BTreeMap::new();
    for (idx, item) in tasks_arr.iter().enumerate() {
        let Some(obj) = item.as_object() else {
            bail!(
                "malformed task entry at index {} in '{}': expected JSON object",
                idx,
                path.display()
            );
        };
        let primary_tp = match obj.get("taskPath") {
            Some(v) => Some(
                v.as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "malformed 'taskPath' at task index {} in '{}': expected non-empty string",
                            idx,
                            path.display()
                        )
                    })?,
            ),
            None => None,
        };
        let snake_tp = match obj.get("task_path") {
            Some(v) => Some(
                v.as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "malformed 'task_path' at task index {} in '{}': expected non-empty string",
                            idx,
                            path.display()
                        )
                    })?,
            ),
            None => None,
        };
        let task_path = primary_tp.or(snake_tp).ok_or_else(|| {
            anyhow::anyhow!(
                "missing 'taskPath' at task index {} in '{}'",
                idx,
                path.display()
            )
        })?;
        let input_files = {
            let mut m = BTreeSet::new();
            let mut took_primary_input_key = false;
            for key in ["inputFiles", "input_files", "inputs", "declaredInputs", "declared_inputs"] {
                if let Some(val) = obj.get(key) {
                    let parsed_in = parse_input_files_value_strict(path, task_path, key, val)?;
                    if !took_primary_input_key && !parsed_in.is_empty() {
                        m.extend(parsed_in);
                        took_primary_input_key = true;
                    }
                }
            }
            m
        };
        let input_dirs = {
            let mut m = BTreeSet::new();
            for key in ["inputDirs", "input_dirs"] {
                if let Some(val) = obj.get(key) {
                    m.extend(parse_input_files_value_strict(path, task_path, key, val)?);
                }
            }
            m
        };
        let empty_input_dirs = {
            let mut m = BTreeSet::new();
            for key in ["emptyInputDirs", "empty_input_dirs"] {
                if let Some(val) = obj.get(key) {
                    m.extend(parse_input_files_value_strict(path, task_path, key, val)?);
                }
            }
            m
        };
        let outputs = {
            let mut seen_key = false;
            let mut parsed = ParsedOutputs::default();
            for key in [
                "outputFiles",
                "output_files",
                "outputs",
                "declaredOutputs",
                "declared_outputs",
                "outputPaths",
                "output_paths",
            ] {
                if let Some(val) = obj.get(key) {
                    seen_key = true;
                    parsed
                        .files
                        .extend(parse_input_files_value_strict(path, task_path, key, val)?);
                }
            }
            for key in ["outputDirs", "output_dirs"] {
                if let Some(val) = obj.get(key) {
                    seen_key = true;
                    parsed
                        .dirs
                        .extend(parse_input_files_value_strict(path, task_path, key, val)?);
                }
            }
            if !parsed.dirs.is_empty() {
                let dir_keys: BTreeSet<String> = parsed
                    .dirs
                    .iter()
                    .map(|d| {
                        normalize_slash_path(d)
                            .trim_end_matches('/')
                            .to_string()
                    })
                    .collect();
                parsed.files.retain(|f| {
                    let norm = normalize_slash_path(f);
                    !dir_keys.contains(norm.trim_end_matches('/'))
                });
            }
            seen_key.then_some(parsed)
        };
        let parsed = ParsedTaskFingerprint {
            input_files,
            input_dirs,
            empty_input_dirs,
            outputs,
            depends_on: parse_task_dependencies_value_strict(path, task_path, obj)?,
        };
        by_task.insert(task_path.to_string(), parsed);
    }
    Ok(by_task)
}

struct TaskManifestContext {
    manifest_path: PathBuf,
    resolved_task_path: String,
    declared_input_files: Vec<String>,
    declared_input_dirs: Vec<String>,
    empty_input_dirs: Vec<String>,
    upstream_tasks: Vec<String>,
    upstream_output_files: Vec<String>,
    upstream_output_dirs: Vec<String>,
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

struct ParsedManifestCandidate {
    cand_order: usize,
    path: PathBuf,
    mtime: Option<std::time::SystemTime>,
    has_dep_or_output_meta: bool,
    has_explicit_dep_or_output_fields: bool,
    tasks: BTreeMap<String, ParsedTaskFingerprint>,
}

fn load_declared_inputs_for_task(
    project_dir: &Path,
    task: &str,
    explicit_manifest: Option<&Path>,
) -> Result<TaskManifestContext> {
    let (manifest_path, tasks) = if explicit_manifest.is_some() {
        let p = resolve_manifest_path(project_dir, explicit_manifest)?;
        let parsed = parse_fingerprints_or_manifest(&p)?;
        (p, parsed)
    } else {
        let mut existing: Vec<(usize, PathBuf, Option<std::time::SystemTime>)> =
            manifest_candidate_paths(project_dir)
                .into_iter()
                .enumerate()
                .filter(|(_, c)| c.is_file())
                .map(|(idx, c)| {
                    let mtime = fs::metadata(&c).and_then(|m| m.modified()).ok();
                    (idx, c, mtime)
                })
                .collect();
        if existing.is_empty() {
            bail!(
                "no cache-fingerprints.json or task-io-manifest.json found in '{}'",
                project_dir.display()
            );
        }

        // Prefer the newest manifest by modification time; break equal-mtime ties by candidate order.
        existing.sort_by(|(idx_a, _, mtime_a), (idx_b, _, mtime_b)| {
            mtime_b.cmp(mtime_a).then_with(|| idx_a.cmp(idx_b))
        });

        let mut parsed_candidates = Vec::with_capacity(existing.len());
        let mut parse_failures: Vec<(usize, PathBuf, Option<std::time::SystemTime>, anyhow::Error)> =
            Vec::new();
        for (cand_order, cand_path, mtime) in existing {
            match parse_fingerprints_or_manifest(&cand_path) {
                Ok(parsed) => {
                    let has_dep_or_output_meta = manifest_has_dep_or_output_metadata(&parsed);
                    let has_explicit_dep_or_output_fields =
                        manifest_has_explicit_dep_or_output_fields(&parsed);
                    parsed_candidates.push(ParsedManifestCandidate {
                        cand_order,
                        path: cand_path,
                        mtime,
                        has_dep_or_output_meta,
                        has_explicit_dep_or_output_fields,
                        tasks: parsed,
                    });
                }
                Err(err) => {
                    parse_failures.push((cand_order, cand_path, mtime, err));
                }
            }
        }
        if parsed_candidates.is_empty() {
            if let Some((_, _, _, err)) = parse_failures.into_iter().next() {
                return Err(err);
            }
            let p = resolve_manifest_path(project_dir, None)?;
            let parsed = parse_fingerprints_or_manifest(&p)?;
            (p, parsed)
        } else {
            // Sort newest mtime first; if two manifests have identical mtimes (e.g. coarse FS),
            // break ties in favor of richer dependency/output metadata, then candidate order.
            parsed_candidates.sort_by(|a, b| {
                b.mtime
                    .cmp(&a.mtime)
                    .then_with(|| b.has_dep_or_output_meta.cmp(&a.has_dep_or_output_meta))
                    .then_with(|| {
                        b.has_explicit_dep_or_output_fields
                            .cmp(&a.has_explicit_dep_or_output_fields)
                    })
                    .then_with(|| a.cand_order.cmp(&b.cand_order))
            });

            let primary_idx = parsed_candidates
                .iter()
                .position(|cand| cand.tasks.keys().any(|k| task_matches(k, task)))
                .unwrap_or(0);

            let primary = parsed_candidates.remove(primary_idx);
            let primary_path = primary.path;
            let primary_mtime = primary.mtime;
            let mut primary_tasks = primary.tasks;

            // AB-GBN-03: Fail closed if any manifest candidate at or newer than (or with
            // indeterminate mtime vs) the selected valid manifest failed to parse.
            for (_fail_order, fail_path, fail_mtime, fail_err) in &parse_failures {
                let newer_or_ambiguous = match (fail_mtime, primary_mtime) {
                    (Some(ft), Some(pt)) => *ft >= pt,
                    _ => true,
                };
                if newer_or_ambiguous {
                    bail!(
                        "failed to parse newer manifest candidate '{}' (refusing fallback to '{}'): {:#}",
                        fail_path.display(),
                        primary_path.display(),
                        fail_err
                    );
                }
            }

            // AB-GBN-04 & AC-GBN-03: Merge genuinely absent (`None`) metadata from sibling manifests
            // (iterated newest-first, including siblings whose explicit metadata fields are empty)
            // resolving each absent field independently from the newest sibling that declares it.
            let primary_has_explicit_fields =
                manifest_has_explicit_dep_or_output_fields(&primary_tasks);

            for sibling in &parsed_candidates {
                if !sibling.has_explicit_dep_or_output_fields {
                    continue;
                }
                for (sib_task, sib_fp) in &sibling.tasks {
                    if let Some((_, existing_fp)) = primary_tasks
                        .iter_mut()
                        .find(|(k, _)| task_matches(k, sib_task))
                    {
                        if existing_fp.outputs.is_none() {
                            if let Some(sib_out) = &sib_fp.outputs {
                                existing_fp.outputs = Some(sib_out.clone());
                            }
                        }
                        if existing_fp.depends_on.is_none() {
                            if let Some(sib_deps) = &sib_fp.depends_on {
                                existing_fp.depends_on = Some(sib_deps.clone());
                            }
                        }
                    }
                }
            }

            let mut pending_refs: std::collections::VecDeque<String> = primary_tasks
                .values()
                .flat_map(|fp| fp.depends_on.iter().flatten().cloned())
                .collect();
            let mut resolved_refs: BTreeSet<String> = primary_tasks.keys().cloned().collect();
            while let Some(dep_ref) = pending_refs.pop_front() {
                if resolved_refs.iter().any(|k| task_matches(k, &dep_ref)) {
                    continue;
                }
                let mut merged_dep: Option<(String, ParsedTaskFingerprint)> = None;
                for sibling in &parsed_candidates {
                    if let Some((sib_name, sib_fp)) = sibling
                        .tasks
                        .iter()
                        .find(|(k, _)| task_matches(k, &dep_ref))
                    {
                        match &mut merged_dep {
                            None => merged_dep = Some((sib_name.clone(), sib_fp.clone())),
                            Some((_, acc)) => {
                                if acc.outputs.is_none() {
                                    acc.outputs = sib_fp.outputs.clone();
                                }
                                if acc.depends_on.is_none() {
                                    acc.depends_on = sib_fp.depends_on.clone();
                                }
                            }
                        }
                    }
                }
                if let Some((dep_name, dep_fp)) = merged_dep {
                    for next_dep in dep_fp.depends_on.iter().flatten() {
                        if !resolved_refs.iter().any(|k| task_matches(k, next_dep)) {
                            pending_refs.push_back(next_dep.clone());
                        }
                    }
                    resolved_refs.insert(dep_name.clone());
                    primary_tasks.insert(dep_name, dep_fp);
                }
            }

            if !primary_has_explicit_fields {
                for sibling in parsed_candidates {
                    if !sibling.has_explicit_dep_or_output_fields {
                        continue;
                    }
                    for (sib_task, sib_fp) in sibling.tasks {
                        if let Some((_, existing_fp)) = primary_tasks
                            .iter_mut()
                            .find(|(k, _)| task_matches(k, &sib_task))
                        {
                            if existing_fp.outputs.is_none() {
                                if let Some(sib_out) = sib_fp.outputs {
                                    existing_fp.outputs = Some(sib_out);
                                }
                            }
                            if existing_fp.depends_on.is_none() {
                                if let Some(sib_deps) = sib_fp.depends_on {
                                    existing_fp.depends_on = Some(sib_deps);
                                }
                            }
                        } else if sib_fp.outputs.is_some() || sib_fp.depends_on.is_some() {
                            primary_tasks.insert(sib_task, sib_fp);
                        }
                    }
                }
            }
            (primary_path, primary_tasks)
        }
    };

    let matched = tasks.iter().find(|(k, _)| task_matches(k, task));
    let Some((matched_task_name, task_fp)) = matched else {
        bail!(
            "task '{}' not found in manifest '{}'",
            task,
            manifest_path.display()
        );
    };
    let resolved_task_path = normalize_absolute_gradle_task_path(matched_task_name);

    let canonical_project =
        fs::canonicalize(project_dir).unwrap_or_else(|_| project_dir.to_path_buf());
    let declared_input_files: Vec<String> = task_fp.input_files.iter().cloned().collect();
    let declared_input_dirs: Vec<String> = task_fp.input_dirs.iter().cloned().collect();
    let empty_input_dirs: Vec<String> = task_fp.empty_input_dirs.iter().cloned().collect();
    let target_inputs_norm: Vec<(&String, String, StagedInputKind)> = declared_input_files
        .iter()
        .map(|p| {
            (
                p,
                normalize_manifest_path_for_overlap(project_dir, &canonical_project, p),
                StagedInputKind::RegularFile,
            )
        })
        .chain(declared_input_dirs.iter().map(|p| {
            (
                p,
                normalize_manifest_path_for_overlap(project_dir, &canonical_project, p),
                StagedInputKind::Directory,
            )
        }))
        .collect();

    // Collect transitive declared dependencies of the target task so upstream tasks
    // without declared outputs (e.g. ad-hoc writers) are also excluded with `-x`.
    // AC-GBN-04: Normalize all producer/dependency exclusions to absolute `:...` Gradle paths
    // before deduplication and `-x` argument construction.
    let mut upstream_task_set = BTreeSet::new();
    let mut visited_deps = BTreeSet::new();
    let mut queue = std::collections::VecDeque::new();
    queue.push_back(matched_task_name.clone());
    visited_deps.insert(normalize_absolute_gradle_task_path(matched_task_name));
    while let Some(curr) = queue.pop_front() {
        let Some(curr_fp) = tasks.get(&curr) else {
            continue;
        };
        for dep in curr_fp.depends_on.iter().flatten() {
            if task_matches(dep, matched_task_name) {
                continue;
            }
            if let Some((canonical_dep, _)) = tasks.iter().find(|(k, _)| task_matches(k, dep)) {
                let norm_dep = normalize_absolute_gradle_task_path(canonical_dep);
                if !norm_dep.is_empty() {
                    upstream_task_set.insert(norm_dep.clone());
                    if visited_deps.insert(norm_dep) {
                        queue.push_back(canonical_dep.clone());
                    }
                }
            } else {
                let norm_dep = normalize_absolute_gradle_task_path(dep);
                if !norm_dep.is_empty() {
                    upstream_task_set.insert(norm_dep);
                }
            }
        }
    }

    let mut upstream_output_file_set = BTreeSet::new();
    let mut upstream_output_dir_set = BTreeSet::new();
    for (other_task_name, other_fp) in &tasks {
        let Some(other_outputs) = other_fp.outputs.as_ref() else {
            continue;
        };
        if task_matches(other_task_name, matched_task_name) || other_outputs.is_empty() {
            continue;
        }
        // Exclude every producer task in the manifest so it cannot run inside the sandbox and
        // recreate undeclared inputs, while continuing to stage ONLY declared/overlapping inputs.
        let norm_producer = normalize_absolute_gradle_task_path(other_task_name);
        if !norm_producer.is_empty() {
            upstream_task_set.insert(norm_producer);
        }
        let producer_dir_norms: BTreeSet<String> = other_outputs
            .dirs
            .iter()
            .map(|d| {
                normalize_manifest_path_for_overlap(project_dir, &canonical_project, d)
                    .trim_end_matches('/')
                    .to_string()
            })
            .collect();
        for (out_raw, out_is_dir) in other_outputs
            .dirs
            .iter()
            .map(|p| (p, true))
            .chain(other_outputs.files.iter().map(|p| (p, false)))
        {
            let out_norm =
                normalize_manifest_path_for_overlap(project_dir, &canonical_project, out_raw);
            if !out_is_dir && producer_dir_norms.contains(out_norm.trim_end_matches('/')) {
                continue;
            }
            for (in_raw, in_norm, in_kind) in &target_inputs_norm {
                match classify_path_overlap(&out_norm, in_norm) {
                    Some(PathOverlapKind::Exact) | Some(PathOverlapKind::ChildInsideParent) => {
                        if out_is_dir {
                            upstream_output_dir_set.insert(out_raw.clone());
                        } else {
                            upstream_output_file_set.insert(out_raw.clone());
                        }
                    }
                    Some(PathOverlapKind::ParentCoversChild) => {
                        // Upstream task declares an output directory and consumer declares a child
                        // inside it: stage ONLY the consumer's declared child path with its own kind.
                        if *in_kind == StagedInputKind::Directory {
                            upstream_output_dir_set.insert((*in_raw).clone());
                        } else {
                            upstream_output_file_set.insert((*in_raw).clone());
                        }
                    }
                    None => {}
                }
            }
        }
    }
    let upstream_dir_norms: BTreeSet<String> = upstream_output_dir_set
        .iter()
        .map(|d| {
            normalize_manifest_path_for_overlap(project_dir, &canonical_project, d)
                .trim_end_matches('/')
                .to_string()
        })
        .collect();
    upstream_output_file_set.retain(|f| {
        let f_norm = normalize_manifest_path_for_overlap(project_dir, &canonical_project, f);
        !upstream_dir_norms.contains(f_norm.trim_end_matches('/'))
    });
    let upstream_tasks: Vec<String> = upstream_task_set.into_iter().collect();

    Ok(TaskManifestContext {
        manifest_path,
        resolved_task_path,
        declared_input_files,
        declared_input_dirs,
        empty_input_dirs,
        upstream_tasks,
        upstream_output_files: upstream_output_file_set.into_iter().collect(),
        upstream_output_dirs: upstream_output_dir_set.into_iter().collect(),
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

fn ensure_owner_writable(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = fs::symlink_metadata(path)
            .with_context(|| format!("failed to stat staged path '{}'", path.display()))?;
        if meta.file_type().is_symlink() {
            return Ok(());
        }
        let mode = meta.permissions().mode();
        let needed = if meta.is_dir() { 0o700 } else { 0o200 };
        if (mode & needed) != needed {
            fs::set_permissions(path, fs::Permissions::from_mode(mode | needed)).with_context(
                || format!("failed to make staged path '{}' writable", path.display()),
            )?;
        }
    }
    #[cfg(not(unix))]
    {
        let meta = fs::symlink_metadata(path)
            .with_context(|| format!("failed to stat staged path '{}'", path.display()))?;
        let mut perms = meta.permissions();
        if perms.readonly() {
            perms.set_readonly(false);
            fs::set_permissions(path, perms).with_context(|| {
                format!("failed to make staged path '{}' writable", path.display())
            })?;
        }
    }
    Ok(())
}

fn copy_file_cow_writable(src: &Path, dst: &Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::ffi::{c_char, CString};
        use std::os::unix::ffi::OsStrExt;

        extern "C" {
            fn clonefile(src: *const c_char, dst: *const c_char, flags: u32) -> i32;
        }

        if let (Ok(c_src), Ok(c_dst)) = (
            CString::new(src.as_os_str().as_bytes()),
            CString::new(dst.as_os_str().as_bytes()),
        ) {
            let rc = unsafe { clonefile(c_src.as_ptr(), c_dst.as_ptr(), 0) };
            if rc == 0 {
                return ensure_owner_writable(dst);
            }
            let _ = fs::remove_file(dst);
        }
    }

    #[cfg(target_os = "linux")]
    {
        use std::os::unix::io::AsRawFd;

        extern "C" {
            fn ioctl(fd: std::ffi::c_int, request: std::ffi::c_ulong, ...) -> std::ffi::c_int;
        }
        const FICLONE: std::ffi::c_ulong = 0x4004_9409;

        if let Ok(src_file) = fs::File::open(src) {
            if let Ok(dst_file) = fs::File::create(dst) {
                let rc = unsafe { ioctl(dst_file.as_raw_fd(), FICLONE, src_file.as_raw_fd()) };
                if rc == 0 {
                    if let Ok(meta) = src_file.metadata() {
                        let _ = dst_file.set_permissions(meta.permissions());
                    }
                    drop(dst_file);
                    drop(src_file);
                    return ensure_owner_writable(dst);
                }
                drop(dst_file);
                let _ = fs::remove_file(dst);
            }
        }
    }

    fs::copy(src, dst).with_context(|| {
        format!(
            "failed to copy '{}' to '{}'",
            src.display(),
            dst.display()
        )
    })?;
    ensure_owner_writable(dst)
}

fn canonicalize_existing_prefix(path: &Path) -> PathBuf {
    let mut existing = path.to_path_buf();
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name().map(|n| n.to_os_string()) else {
            break;
        };
        suffix.push(name);
        if !existing.pop() {
            return path.to_path_buf();
        }
    }
    let mut base = fs::canonicalize(&existing).unwrap_or(existing);
    for seg in suffix.into_iter().rev() {
        base.push(seg);
    }
    base
}

fn ensure_canonical_disjoint(src: &Path, dst: &Path, context: &str) -> Result<()> {
    let canon_src = canonicalize_existing_prefix(src);
    let canon_dst = canonicalize_existing_prefix(dst);
    if canon_dst == canon_src
        || canon_dst.starts_with(&canon_src)
        || canon_src.starts_with(&canon_dst)
    {
        bail!(
            "refusing {context}: canonical source '{}' and destination '{}' contain each other",
            canon_src.display(),
            canon_dst.display()
        );
    }
    Ok(())
}

fn copy_dir_private(
    src_dir: &Path,
    dst_dir: &Path,
    active_ancestors: &mut BTreeSet<PathBuf>,
) -> Result<()> {
    let canon_src = fs::canonicalize(src_dir).unwrap_or_else(|_| src_dir.to_path_buf());
    ensure_canonical_disjoint(&canon_src, dst_dir, "recursive directory staging")?;
    if !active_ancestors.insert(canon_src.clone()) {
        return Ok(());
    }

    let result = (|| -> Result<()> {
        match fs::symlink_metadata(dst_dir) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    bail!(
                        "staged destination directory '{}' must not be a symlink",
                        dst_dir.display()
                    );
                }
                if !meta.is_dir() {
                    return Ok(());
                }
                ensure_owner_writable(dst_dir)?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir_all(dst_dir).with_context(|| {
                    format!("failed to create staged directory '{}'", dst_dir.display())
                })?;
            }
            Err(e) => {
                return Err(e).with_context(|| {
                    format!("failed to inspect staged directory '{}'", dst_dir.display())
                });
            }
        }

        let mut entries: Vec<fs::DirEntry> = fs::read_dir(src_dir)
            .with_context(|| format!("failed to read staged source dir '{}'", src_dir.display()))?
            .collect::<std::io::Result<Vec<_>>>()
            .with_context(|| {
                format!(
                    "failed to iterate staged source dir '{}'",
                    src_dir.display()
                )
            })?;
        entries.sort_by_key(|e| e.file_name());

        for entry in entries {
            let entry_src = entry.path();
            let entry_dst = dst_dir.join(entry.file_name());
            let ftype = entry
                .file_type()
                .with_context(|| format!("failed to inspect '{}'", entry_src.display()))?;
            if ftype.is_dir() {
                copy_dir_private(&entry_src, &entry_dst, active_ancestors)?;
            } else if ftype.is_file() {
                if fs::symlink_metadata(&entry_dst).is_err() {
                    copy_file_cow_writable(&entry_src, &entry_dst)?;
                }
            } else if ftype.is_symlink() {
                // Materialize intra-checkout symlinks as private copies rather than symlinks into checkout.
                if let Ok(resolved) = fs::canonicalize(&entry_src) {
                    if resolved.is_dir() {
                        copy_dir_private(&resolved, &entry_dst, active_ancestors)?;
                    } else if resolved.is_file() && fs::symlink_metadata(&entry_dst).is_err() {
                        copy_file_cow_writable(&resolved, &entry_dst)?;
                    }
                }
            }
        }
        Ok(())
    })();

    active_ancestors.remove(&canon_src);
    result
}

fn stage_private_copy(
    src: &Path,
    sandbox_dir: &Path,
    canonical_sandbox: &Path,
    rel: &Path,
    allow_dir: bool,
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

    let resolved_src = fs::canonicalize(src).unwrap_or_else(|_| src.to_path_buf());
    ensure_canonical_disjoint(&resolved_src, canonical_sandbox, "sandbox staging")?;
    ensure_canonical_disjoint(&resolved_src, &dst, "sandbox destination staging")?;
    if resolved_src.is_dir() || fs::metadata(src).is_ok_and(|m| m.is_dir()) {
        if !allow_dir {
            bail!(
                "refusing recursive directory staging for non-directory declaration '{}' (target '{}')",
                rel.display(),
                resolved_src.display()
            );
        }
        let mut active_ancestors = BTreeSet::new();
        return copy_dir_private(&resolved_src, &dst, &mut active_ancestors);
    }

    if let Ok(meta) = fs::symlink_metadata(&dst) {
        if meta.file_type().is_symlink() {
            bail!(
                "staged destination '{}' must not be a symlink in sandbox '{}'",
                rel.display(),
                sandbox_dir.display()
            );
        }
        return Ok(());
    }

    if resolved_src.is_file() {
        copy_file_cow_writable(&resolved_src, &dst)?;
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

fn insert_allowlist_entry(
    allowlisted_real_paths: &mut BTreeSet<PathBuf>,
    allowlisted_entries: &mut BTreeMap<PathBuf, AllowlistEntryKind>,
    path: PathBuf,
    entry_kind: AllowlistEntryKind,
) {
    allowlisted_real_paths.insert(path.clone());
    allowlisted_entries.entry(path).or_insert(entry_kind);
}

fn populate_scaffolding_copies(
    project_dir: &Path,
    sandbox_dir: &Path,
    recorded: &mut BTreeSet<String>,
    allowlisted_real_paths: &mut BTreeSet<PathBuf>,
    allowlisted_entries: &mut BTreeMap<PathBuf, AllowlistEntryKind>,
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
            stage_private_copy(&canonical_src, sandbox_dir, &canonical_sandbox, rel, false)?;
            recorded.insert(rel_norm);
            insert_allowlist_entry(
                allowlisted_real_paths,
                allowlisted_entries,
                canonical_src,
                AllowlistEntryKind::RegularFile,
            );
        }
    }
    Ok(())
}

fn strip_leading_curdir(raw: &str) -> &str {
    let mut s = raw;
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
    if raw.is_empty() {
        bail!("staged input path must not be empty");
    }
    if !cfg!(windows) && is_windows_absolute_path(raw) {
        let win_norm = raw.replace('\\', "/");
        if win_norm.split('/').any(|seg| seg == "..") {
            bail!(
                "staged input path '{}' must not contain '..' traversal",
                raw
            );
        }
        return Ok(None);
    }
    let normalized_raw = if cfg!(windows) {
        raw.replace('\\', "/")
    } else {
        raw.to_string()
    };
    let candidate = Path::new(&normalized_raw);
    if candidate.is_relative() {
        let stripped = strip_leading_curdir(&normalized_raw);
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
    kind: StagedInputKind,
    recorded: &mut BTreeSet<String>,
    allowlisted_real_paths: &mut BTreeSet<PathBuf>,
    allowlisted_entries: &mut BTreeMap<PathBuf, AllowlistEntryKind>,
    staged_dirs: &mut Vec<(PathBuf, PathBuf)>,
) -> Result<()> {
    if let Some(rel) = to_project_relative(project_dir, canonical_project, raw)? {
        let src = canonical_project.join(&rel);
        if src.exists() {
            let real_src = fs::canonicalize(&src).with_context(|| {
                format!("failed to canonicalize declared input '{}'", src.display())
            })?;
            let target_is_dir =
                real_src.is_dir() || fs::metadata(&src).is_ok_and(|m| m.is_dir());
            if kind == StagedInputKind::RegularFile && target_is_dir {
                bail!(
                    "declared regular input file '{}' resolves to directory '{}' (directories must be declared explicitly via inputDirs)",
                    raw,
                    real_src.display()
                );
            }
            let allow_dir = matches!(kind, StagedInputKind::Directory | StagedInputKind::ExtraAllowed)
                && target_is_dir;
            let entry_kind = if allow_dir {
                AllowlistEntryKind::Directory
            } else {
                AllowlistEntryKind::RegularFile
            };
            let mut targets_to_stage = vec![rel.clone()];
            if real_src != src {
                if let Ok(target_rel) = real_src.strip_prefix(canonical_project) {
                    if !target_rel.as_os_str().is_empty() {
                        if let Ok(clean_target_rel) = validate_sandbox_rel_path(target_rel) {
                            if clean_target_rel != rel {
                                targets_to_stage.push(clean_target_rel);
                            }
                        }
                    }
                }
            }
            for stage_rel in targets_to_stage {
                let covered_by_staged_dir = staged_dirs.iter().any(|(dir_rel, dir_real)| {
                    if let Ok(sub) = stage_rel.strip_prefix(dir_rel) {
                        !sub.as_os_str().is_empty()
                            && fs::canonicalize(dir_real.join(sub)).ok().as_ref() == Some(&real_src)
                    } else {
                        false
                    }
                });
                if !covered_by_staged_dir {
                    stage_private_copy(
                        &real_src,
                        sandbox_dir,
                        canonical_sandbox,
                        &stage_rel,
                        allow_dir,
                    )?;
                    if allow_dir {
                        staged_dirs.push((stage_rel.clone(), real_src.clone()));
                    }
                }
                recorded.insert(normalize_slash_path(&stage_rel.to_string_lossy()));
            }
            let raw_path = Path::new(raw);
            if raw_path.is_absolute() && raw_path.exists() {
                insert_allowlist_entry(
                    allowlisted_real_paths,
                    allowlisted_entries,
                    raw_path.to_path_buf(),
                    entry_kind,
                );
            }
            insert_allowlist_entry(allowlisted_real_paths, allowlisted_entries, src, entry_kind);
            insert_allowlist_entry(
                allowlisted_real_paths,
                allowlisted_entries,
                real_src,
                entry_kind,
            );
        }
    } else if cfg!(windows) || !is_windows_absolute_path(raw) {
        let p = PathBuf::from(raw);
        if p.exists() {
            let real_src = fs::canonicalize(&p).with_context(|| {
                format!("failed to canonicalize external allowed path '{}'", p.display())
            })?;
            let target_is_dir = real_src.is_dir() || fs::metadata(&p).is_ok_and(|m| m.is_dir());
            if kind == StagedInputKind::RegularFile && target_is_dir {
                bail!(
                    "declared regular input file '{}' resolves to directory '{}' (directories must be declared explicitly via inputDirs)",
                    raw,
                    real_src.display()
                );
            }
            let entry_kind = if matches!(kind, StagedInputKind::Directory | StagedInputKind::ExtraAllowed)
                && target_is_dir
            {
                AllowlistEntryKind::Directory
            } else {
                AllowlistEntryKind::RegularFile
            };
            insert_allowlist_entry(allowlisted_real_paths, allowlisted_entries, p, entry_kind);
            insert_allowlist_entry(
                allowlisted_real_paths,
                allowlisted_entries,
                real_src,
                entry_kind,
            );
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn populate_declared_input_copies(
    project_dir: &Path,
    canonical_project: &Path,
    sandbox_dir: &Path,
    canonical_sandbox: &Path,
    declared_input_files: &[String],
    declared_input_dirs: &[String],
    upstream_output_files: &[String],
    upstream_output_dirs: &[String],
    extra_allowed: &[PathBuf],
    recorded: &mut BTreeSet<String>,
    allowlisted_real_paths: &mut BTreeSet<PathBuf>,
    allowlisted_entries: &mut BTreeMap<PathBuf, AllowlistEntryKind>,
) -> Result<()> {
    let mut staged_dirs = Vec::new();
    for raw in declared_input_files {
        stage_allowed_input_path(
            project_dir,
            canonical_project,
            sandbox_dir,
            canonical_sandbox,
            raw,
            StagedInputKind::RegularFile,
            recorded,
            allowlisted_real_paths,
            allowlisted_entries,
            &mut staged_dirs,
        )?;
    }

    for raw in declared_input_dirs {
        stage_allowed_input_path(
            project_dir,
            canonical_project,
            sandbox_dir,
            canonical_sandbox,
            raw,
            StagedInputKind::Directory,
            recorded,
            allowlisted_real_paths,
            allowlisted_entries,
            &mut staged_dirs,
        )?;
    }

    for raw in upstream_output_files {
        stage_allowed_input_path(
            project_dir,
            canonical_project,
            sandbox_dir,
            canonical_sandbox,
            raw,
            StagedInputKind::RegularFile,
            recorded,
            allowlisted_real_paths,
            allowlisted_entries,
            &mut staged_dirs,
        )?;
    }

    for raw in upstream_output_dirs {
        stage_allowed_input_path(
            project_dir,
            canonical_project,
            sandbox_dir,
            canonical_sandbox,
            raw,
            StagedInputKind::Directory,
            recorded,
            allowlisted_real_paths,
            allowlisted_entries,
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
            StagedInputKind::ExtraAllowed,
            recorded,
            allowlisted_real_paths,
            allowlisted_entries,
            &mut staged_dirs,
        )?;
    }

    Ok(())
}

fn populate_empty_input_dirs(
    project_dir: &Path,
    canonical_project: &Path,
    sandbox_dir: &Path,
    canonical_sandbox: &Path,
    empty_input_dirs: &[String],
    recorded: &mut BTreeSet<String>,
) -> Result<()> {
    for raw in empty_input_dirs {
        let Some(rel) = to_project_relative(project_dir, canonical_project, raw)? else {
            continue;
        };
        let src = canonical_project.join(&rel);
        if !fs::metadata(&src).is_ok_and(|m| m.is_dir()) {
            continue;
        }
        let real_src = fs::canonicalize(&src).unwrap_or_else(|_| src.clone());
        ensure_canonical_disjoint(&real_src, canonical_sandbox, "empty input directory staging")?;
        let mut targets_to_stage = vec![rel.clone()];
        if real_src != src {
            if let Ok(target_rel) = real_src.strip_prefix(canonical_project) {
                if !target_rel.as_os_str().is_empty() {
                    if let Ok(clean_target_rel) = validate_sandbox_rel_path(target_rel) {
                        if clean_target_rel != rel {
                            targets_to_stage.push(clean_target_rel);
                        }
                    }
                }
            }
        }
        for stage_rel in targets_to_stage {
            let (clean_rel, dst) = verify_sandbox_destination_strictly_beneath(
                sandbox_dir,
                canonical_sandbox,
                &stage_rel,
            )?;
            match fs::symlink_metadata(&dst) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        bail!(
                            "staged empty directory '{}' must not be a symlink in sandbox '{}'",
                            clean_rel.display(),
                            sandbox_dir.display()
                        );
                    }
                    if meta.is_dir() {
                        ensure_owner_writable(&dst)?;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    fs::create_dir_all(&dst).with_context(|| {
                        format!("failed to create staged empty dir '{}'", dst.display())
                    })?;
                    ensure_owner_writable(&dst)?;
                }
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!("failed to inspect staged empty dir '{}'", dst.display())
                    });
                }
            }
            recorded.insert(normalize_slash_path(&clean_rel.to_string_lossy()));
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

fn matching_macos_private_prefix(path: &Path) -> Option<&'static str> {
    let s = path.to_string_lossy();
    if s == "/var" || s.starts_with("/var/") || s == "/private/var" || s.starts_with("/private/var/")
    {
        Some("var")
    } else if s == "/tmp"
        || s.starts_with("/tmp/")
        || s == "/private/tmp"
        || s.starts_with("/private/tmp/")
    {
        Some("tmp")
    } else if s == "/etc"
        || s.starts_with("/etc/")
        || s == "/private/etc"
        || s.starts_with("/private/etc/")
    {
        Some("etc")
    } else {
        None
    }
}

fn is_verified_macos_private_prefix_equivalent(prefix: &str) -> bool {
    let (plain, private) = match prefix {
        "var" => ("/var", "/private/var"),
        "tmp" => ("/tmp", "/private/tmp"),
        "etc" => ("/etc", "/private/etc"),
        _ => return false,
    };
    cfg!(target_os = "macos")
        || matches!(
            (fs::canonicalize(plain), fs::canonicalize(private)),
            (Ok(a), Ok(b)) if a == b
        )
}

fn swap_macos_private_prefix_unconditional(path: &Path) -> Option<PathBuf> {
    let s = path.to_string_lossy();
    if s == "/var"
        || s.starts_with("/var/")
        || s == "/tmp"
        || s.starts_with("/tmp/")
        || s == "/etc"
        || s.starts_with("/etc/")
    {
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

fn swap_macos_private_prefix_with(
    path: &Path,
    allow_macos_private_aliases: Option<bool>,
) -> Option<PathBuf> {
    let prefix = matching_macos_private_prefix(path)?;
    let allowed = match allow_macos_private_aliases {
        Some(flag) => flag,
        None => is_verified_macos_private_prefix_equivalent(prefix),
    };
    if !allowed {
        return None;
    }
    swap_macos_private_prefix_unconditional(path)
}

fn swap_macos_private_prefix(path: &Path) -> Option<PathBuf> {
    swap_macos_private_prefix_with(path, None)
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

fn macos_path_aliases_with(
    path: &Path,
    allow_macos_private_aliases: Option<bool>,
) -> Vec<PathBuf> {
    let mut aliases = Vec::new();
    let mut seen = BTreeSet::new();
    let mut push_unique = |p: PathBuf| {
        if seen.insert(p.clone()) {
            aliases.push(p);
        }
    };

    // Always preserve the original path as the first entry.
    push_unique(path.to_path_buf());
    if let Some(swapped) = swap_macos_private_prefix_with(path, allow_macos_private_aliases) {
        push_unique(swapped);
    }
    let synthesize_private_canonical = allow_macos_private_aliases.unwrap_or(cfg!(target_os = "macos"));
    if synthesize_private_canonical {
        let canonical = canonicalize_macos_seatbelt_path(path);
        if let Some(swapped_canon) =
            swap_macos_private_prefix_with(&canonical, allow_macos_private_aliases)
        {
            push_unique(swapped_canon);
        }
        push_unique(canonical);
    }
    if path.exists() {
        if let Ok(real) = fs::canonicalize(path) {
            if let Some(swapped_real) =
                swap_macos_private_prefix_with(&real, allow_macos_private_aliases)
            {
                push_unique(swapped_real);
            }
            push_unique(real);
        }
    }
    aliases
}

fn seatbelt_profile_path_aliases(path: &Path) -> Vec<PathBuf> {
    macos_path_aliases_with(path, Some(true))
}

fn is_path_equal_or_inside_any(candidate: &Path, roots: &[PathBuf]) -> bool {
    let candidate_aliases = seatbelt_profile_path_aliases(candidate);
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

    let project_aliases = seatbelt_profile_path_aliases(canonical_project);
    let mut denied_projects = BTreeSet::new();
    for alias in &project_aliases {
        denied_projects.insert(alias.clone());
    }
    for alias in &denied_projects {
        let escaped = escape_seatbelt_path(alias);
        profile.push_str(&format!("(deny file-read* (subpath \"{escaped}\"))\n"));
        profile.push_str(&format!("(deny file-write* (subpath \"{escaped}\"))\n"));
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
        for alias in seatbelt_profile_path_aliases(&tc_path) {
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
    for sb_alias in seatbelt_profile_path_aliases(sandbox_dir) {
        let escaped = escape_seatbelt_path(&sb_alias);
        let covers_project = project_aliases
            .iter()
            .any(|proj| proj == &sb_alias || proj.starts_with(&sb_alias));
        if !covers_project {
            profile.push_str(&format!("(allow file-read* (subpath \"{escaped}\"))\n"));
            profile.push_str(&format!("(allow file-write* (subpath \"{escaped}\"))\n"));
        }
        ancestors.extend(sb_alias.ancestors().skip(1).map(Path::to_path_buf));
    }

    for p in allowlisted_real_paths {
        let filter = if p.is_dir() { "subpath" } else { "literal" };
        for alias in seatbelt_profile_path_aliases(p) {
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

fn paths_overlap(a: &Path, b: &Path) -> bool {
    let ra = resolve_existing_or_lexical_path(a);
    let rb = resolve_existing_or_lexical_path(b);
    a.starts_with(b) || b.starts_with(a) || ra.starts_with(&rb) || rb.starts_with(&ra)
}

fn resolve_isolated_gradle_home_with(
    sandbox_dir: &Path,
    canonical_project: &Path,
    env_gradle_user_home: Option<&OsStr>,
    env_home: Option<&OsStr>,
) -> Result<(PathBuf, bool)> {
    let candidate = env_gradle_user_home
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| env_home.filter(|v| !v.is_empty()).map(|v| PathBuf::from(v).join(".gradle")));

    if let Some(raw_home) = candidate {
        let joined = if raw_home.is_relative() {
            sandbox_dir.join(raw_home)
        } else {
            raw_home
        };
        if !paths_overlap(&joined, canonical_project) && fs::create_dir_all(&joined).is_ok() {
            let canon = fs::canonicalize(&joined)
                .unwrap_or_else(|_| resolve_existing_or_lexical_path(&joined));
            if !paths_overlap(&canon, canonical_project) {
                return Ok((canon, false));
            }
        }
    }

    let canon_sandbox = fs::canonicalize(sandbox_dir)
        .unwrap_or_else(|_| resolve_existing_or_lexical_path(sandbox_dir));
    let fallback = canon_sandbox.join(".rewind-gradle-home");
    fs::create_dir_all(&fallback).with_context(|| {
        format!(
            "failed to create isolated GRADLE_USER_HOME '{}'",
            fallback.display()
        )
    })?;
    let canon_fallback = fs::canonicalize(&fallback).unwrap_or(fallback);
    if paths_overlap(&canon_fallback, canonical_project) {
        bail!(
            "isolated GRADLE_USER_HOME '{}' overlaps project directory '{}'",
            canon_fallback.display(),
            canonical_project.display()
        );
    }
    Ok((canon_fallback, true))
}

fn resolve_isolated_gradle_home(
    sandbox_dir: &Path,
    canonical_project: &Path,
) -> Result<(PathBuf, bool)> {
    let gh = std::env::var_os("GRADLE_USER_HOME");
    let home = std::env::var_os("HOME");
    resolve_isolated_gradle_home_with(sandbox_dir, canonical_project, gh.as_deref(), home.as_deref())
}

fn build_bwrap_args(
    project: &Path,
    work: &Path,
    gradle_home: &Path,
    inputs: &BTreeSet<PathBuf>,
) -> Vec<std::ffi::OsString> {
    let mut args: Vec<std::ffi::OsString> = Vec::new();
    let canon_project = resolve_existing_or_lexical_path(project);
    let canon_gradle_home = resolve_existing_or_lexical_path(gradle_home);
    let overlaps_project = |candidate: &Path| -> bool {
        let resolved = resolve_existing_or_lexical_path(candidate);
        project.starts_with(candidate)
            || candidate.starts_with(project)
            || canon_project.starts_with(&resolved)
            || resolved.starts_with(&canon_project)
    };

    let mut mounted_ro_roots: Vec<PathBuf> = Vec::new();
    for sys_dir in ["/usr", "/lib", "/lib64", "/bin", "/sbin", "/etc", "/opt"] {
        let p = Path::new(sys_dir);
        if p.exists() && !overlaps_project(p) {
            args.push("--ro-bind".into());
            args.push(p.as_os_str().to_os_string());
            args.push(p.as_os_str().to_os_string());
            mounted_ro_roots.push(p.to_path_buf());
            if let Ok(canon) = fs::canonicalize(p) {
                if canon.as_path() != p
                    && canon.exists()
                    && !overlaps_project(&canon)
                    && !mounted_ro_roots.iter().any(|m| canon.starts_with(m))
                {
                    args.push("--ro-bind".into());
                    args.push(canon.as_os_str().to_os_string());
                    args.push(canon.as_os_str().to_os_string());
                    mounted_ro_roots.push(canon);
                }
            }
        }
    }

    if let Some(java_home) = std::env::var_os("JAVA_HOME").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(java_home);
        if p.exists() && !overlaps_project(&p) {
            if !mounted_ro_roots.iter().any(|m| p.starts_with(m)) {
                args.push("--ro-bind".into());
                args.push(p.as_os_str().to_os_string());
                args.push(p.as_os_str().to_os_string());
                mounted_ro_roots.push(p.clone());
            }
            if let Ok(canon) = fs::canonicalize(&p) {
                if canon != p
                    && canon.exists()
                    && !overlaps_project(&canon)
                    && !mounted_ro_roots.iter().any(|m| canon.starts_with(m))
                {
                    args.push("--ro-bind".into());
                    args.push(canon.as_os_str().to_os_string());
                    args.push(canon.as_os_str().to_os_string());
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
        args.push("--ro-bind".into());
        args.push(toolchains_root.as_os_str().to_os_string());
        args.push(toolchains_root.as_os_str().to_os_string());
        mounted_ro_roots.push(toolchains_root);
    }

    for tok in ["--dev", "/dev", "--proc", "/proc", "--tmpfs", "/tmp"] {
        args.push(tok.into());
    }

    let gh_is_strict_ancestor = (project.starts_with(gradle_home) && project != gradle_home)
        || (canon_project.starts_with(&canon_gradle_home) && canon_project != canon_gradle_home);
    let gh_overlaps = overlaps_project(gradle_home);

    // If GRADLE_USER_HOME is a strict ancestor of the project checkout, bind it BEFORE
    // masking the project checkout with --tmpfs so the checkout stays masked (and use its
    // canonical path when symlinked so no separate alias bypasses the tmpfs mask).
    if gh_is_strict_ancestor {
        let gh_is_symlink = fs::symlink_metadata(gradle_home)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false);
        let bind_gh = if gh_is_symlink {
            canon_gradle_home.as_path()
        } else {
            gradle_home
        };
        args.push("--bind".into());
        args.push(bind_gh.as_os_str().to_os_string());
        args.push(bind_gh.as_os_str().to_os_string());
    }

    // Mask the checkout after mounting /tmp and any ancestor GRADLE_USER_HOME.
    args.push("--tmpfs".into());
    args.push(project.as_os_str().to_os_string());
    if canon_project != project && canon_project.exists() {
        args.push("--tmpfs".into());
        args.push(canon_project.as_os_str().to_os_string());
    }

    // Bind the writable sandbox work dir, and bind GRADLE_USER_HOME only when it does not
    // unmask the project checkout.
    if !overlaps_project(work) {
        args.push("--bind".into());
        args.push(work.as_os_str().to_os_string());
        args.push(work.as_os_str().to_os_string());
    }
    if !gh_overlaps {
        args.push("--bind".into());
        args.push(gradle_home.as_os_str().to_os_string());
        args.push(gradle_home.as_os_str().to_os_string());
    }
    for path in inputs {
        if !(path.is_file() || path.is_dir()) {
            continue;
        }
        if path.starts_with(work) || (!gh_overlaps && path.starts_with(gradle_home)) {
            continue;
        }
        if mounted_ro_roots.iter().any(|m| path.starts_with(m)) {
            continue;
        }
        args.push("--ro-bind".into());
        args.push(path.as_os_str().to_os_string());
        args.push(path.as_os_str().to_os_string());
    }
    args
}

fn bwrap_command(
    project: &Path,
    work: &Path,
    gradle_home: &Path,
    inputs: &BTreeSet<PathBuf>,
) -> Command {
    let mut cmd = Command::new("bwrap");
    cmd.args(build_bwrap_args(project, work, gradle_home, inputs));
    cmd
}

const VM_ALLOWLIST_UNAVAILABLE_MARKER: &str = "REWIND_VM_ALLOWLIST_UNAVAILABLE:";

const VM_GUEST_ALLOWLIST_SH: &str = r#"count="$1"
shift
sb=$(mktemp -d /tmp/rewind-vm-allowlist.XXXXXX) || {
  echo "REWIND_VM_ALLOWLIST_UNAVAILABLE: failed to create guest sandbox directory" >&2
  exit 125
}
cleanup() { rm -rf "$sb"; }
trap cleanup INT TERM HUP
i=0
while [ "$i" -lt "$count" ]; do
  rel="$1"
  shift
  i=$((i + 1))
  src="/workspace/$rel"
  if [ -e "$src" ] && [ ! -e "$sb/$rel" ]; then
    dst="$sb/$rel"
    mkdir -p "$(dirname "$dst")" || { cleanup; exit 125; }
    if [ -L "$src" ]; then
      cp -aL "$src" "$dst" || { cleanup; exit 125; }
    else
      cp -a "$src" "$dst" || { cleanup; exit 125; }
    fi
  fi
done
if command -v bwrap >/dev/null 2>&1 && bwrap --ro-bind / / --dev /dev --proc /proc --tmpfs /workspace true >/dev/null 2>&1; then
  if [ -n "${GRADLE_USER_HOME:-}" ]; then
    gdir="$GRADLE_USER_HOME"
  elif [ -n "${HOME:-}" ]; then
    gdir="$HOME/.gradle"
  else
    gdir="$sb/.gradle-home"
  fi
  case "$gdir" in
    /workspace|/workspace/*|"") gdir="$sb/.gradle-home" ;;
  esac
  if ! mkdir -p "$gdir" 2>/dev/null; then
    gdir="$sb/.gradle-home"
    mkdir -p "$gdir" || { cleanup; exit 125; }
  fi
  GRADLE_USER_HOME="$gdir" bwrap --ro-bind / / --dev /dev --proc /proc --tmpfs /tmp --bind "$gdir" "$gdir" --tmpfs /workspace --bind "$sb" /workspace --chdir /workspace "$@"
  rc=$?
elif command -v unshare >/dev/null 2>&1 && unshare -rm mount -t tmpfs tmpfs /tmp >/dev/null 2>&1; then
  unshare -rm sh -c 'mount -t tmpfs tmpfs /workspace && mount --bind "$1" /workspace && cd /workspace && shift && exec "$@"' _ "$sb" "$@"
  rc=$?
else
  echo "REWIND_VM_ALLOWLIST_UNAVAILABLE: guest VM lacks bwrap or unshare -rm for enforced filesystem allowlist isolation" >&2
  rc=125
fi
cleanup
exit "$rc""#;

fn is_macos_host_os(host_os: &str) -> bool {
    matches!(
        host_os.trim().to_ascii_lowercase().as_str(),
        "macos" | "darwin" | "mac"
    )
}

fn resolve_vm_bwrap_gradle_home_with_env(
    sandbox_dir: &Path,
    canonical_project: &Path,
    spec_env: &[(String, String)],
) -> Result<(PathBuf, bool)> {
    let spec_gh = spec_env
        .iter()
        .rev()
        .find(|(k, _)| k == "GRADLE_USER_HOME")
        .map(|(_, v)| std::ffi::OsString::from(v));
    let proc_gh = std::env::var_os("GRADLE_USER_HOME");
    let effective_gh = spec_gh.or(proc_gh);
    let home = std::env::var_os("HOME");
    resolve_isolated_gradle_home_with(
        sandbox_dir,
        canonical_project,
        effective_gh.as_deref(),
        home.as_deref(),
    )
}

fn wrap_command_spec_with_bwrap(
    spec: &SnapshotCommandSpec,
    canonical_project: &Path,
    sandbox_dir: &Path,
    allowlisted_real_paths: &BTreeSet<PathBuf>,
) -> Result<SnapshotCommandSpec> {
    let (gradle_home, custom_home) =
        resolve_vm_bwrap_gradle_home_with_env(sandbox_dir, canonical_project, &spec.env)?;
    let canonical_sandbox =
        fs::canonicalize(sandbox_dir).unwrap_or_else(|_| sandbox_dir.to_path_buf());
    let mut args: Vec<String> = build_bwrap_args(
        canonical_project,
        &canonical_sandbox,
        &gradle_home,
        allowlisted_real_paths,
    )
    .into_iter()
    .map(|a| a.to_string_lossy().into_owned())
    .collect();
    args.push("--chdir".to_string());
    args.push(canonical_sandbox.display().to_string());
    args.push(spec.program.clone());
    args.extend(spec.args.iter().cloned());

    let mut env = spec.env.clone();
    if custom_home {
        env.retain(|(k, _)| k != "GRADLE_USER_HOME");
        env.push((
            "GRADLE_USER_HOME".to_string(),
            gradle_home.display().to_string(),
        ));
    }

    Ok(SnapshotCommandSpec {
        program: "bwrap".to_string(),
        args,
        env,
        cwd: spec.cwd.clone().or_else(|| Some(sandbox_dir.to_path_buf())),
    })
}

fn find_vm_guest_command_start(args: &[String]) -> Result<usize> {
    let search_from = args
        .iter()
        .position(|a| a == "--")
        .map(|i| i + 1)
        .unwrap_or_else(|| 4.min(args.len()));
    let env_idx = args
        .iter()
        .enumerate()
        .skip(search_from)
        .find(|(_, a)| a.as_str() == "env")
        .map(|(i, _)| i)
        .ok_or_else(|| {
            anyhow::anyhow!("unexpected VM bridge command layout: missing 'env' wrapper")
        })?;
    let mut idx = env_idx + 1;
    while idx < args.len() && args[idx].contains('=') {
        idx += 1;
    }
    if idx >= args.len() {
        bail!("unexpected VM bridge command layout: missing guest command after env");
    }
    Ok(idx)
}

fn single_quote_sh_arg(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn wrap_vm_guest_command_with_allowlist(
    spec: &SnapshotCommandSpec,
    allowed_rel_paths: &[String],
) -> Result<SnapshotCommandSpec> {
    let split_idx = find_vm_guest_command_start(&spec.args)?;
    let quote_for_remote_sh = spec.program == "colima";
    let mut wrapped_args = Vec::with_capacity(spec.args.len() + allowed_rel_paths.len() + 5);
    wrapped_args.extend(spec.args[..split_idx].iter().cloned());
    wrapped_args.push("sh".to_string());
    wrapped_args.push("-c".to_string());
    wrapped_args.push(if quote_for_remote_sh {
        single_quote_sh_arg(VM_GUEST_ALLOWLIST_SH)
    } else {
        VM_GUEST_ALLOWLIST_SH.to_string()
    });
    wrapped_args.push("_".to_string());
    wrapped_args.push(allowed_rel_paths.len().to_string());
    for rel in allowed_rel_paths {
        wrapped_args.push(if quote_for_remote_sh {
            single_quote_sh_arg(rel)
        } else {
            rel.clone()
        });
    }
    wrapped_args.extend(spec.args[split_idx..].iter().cloned());

    Ok(SnapshotCommandSpec {
        program: spec.program.clone(),
        args: wrapped_args,
        env: spec.env.clone(),
        cwd: spec.cwd.clone(),
    })
}

fn run_sandboxed_gradlew(
    inv: &GradleInvocation,
    mode: SandboxMode,
    canonical_project: &Path,
    allowlisted_real_paths: &BTreeSet<PathBuf>,
) -> Result<GradleInvocationOutput> {
    if let Some(flag) = find_sandbox_escape_gradle_flag(&inv.args, Some(&inv.work_dir)) {
        bail!(
            "refusing to execute gradlew with sandbox-escaping flag '{}'",
            flag
        );
    }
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
            let canonical_sandbox = inv
                .work_dir
                .canonicalize()
                .unwrap_or_else(|_| inv.work_dir.clone());
            let (gradle_home, redirected) =
                resolve_isolated_gradle_home(&canonical_sandbox, canonical_project)?;
            let sandbox_gradlew = canonical_sandbox.join(
                gradlew
                    .file_name()
                    .unwrap_or_else(|| OsStr::new("gradlew")),
            );
            let effective_gradlew = if sandbox_gradlew.exists() {
                sandbox_gradlew
            } else {
                gradlew.clone()
            };
            let mut cmd = bwrap_command(
                canonical_project,
                &canonical_sandbox,
                &gradle_home,
                allowlisted_real_paths,
            );
            if redirected {
                cmd.env("GRADLE_USER_HOME", &gradle_home);
            }
            cmd.arg(&effective_gradlew)
                .args(&inv.args)
                .current_dir(&canonical_sandbox);
            cmd.output().context("failed to execute gradlew under bwrap")?
        }
        SandboxMode::Landlock => {
            #[cfg(target_os = "linux")]
            {
                use std::os::unix::process::CommandExt;
                let probe = probe_landlock_support();
                if probe.supported {
                    let canonical_sandbox = inv
                        .work_dir
                        .canonicalize()
                        .unwrap_or_else(|_| inv.work_dir.clone());
                    let (gradle_home, redirected) =
                        resolve_isolated_gradle_home(&canonical_sandbox, canonical_project)?;
                    let plan = LandlockRulesetBuilder::for_task_input_allowlist(
                        probe.abi_version.unwrap_or(1),
                        canonical_project,
                        &canonical_sandbox,
                        &gradle_home,
                        allowlisted_real_paths,
                        &[],
                    );
                    let mut cmd = Command::new(&gradlew);
                    if redirected {
                        cmd.env("GRADLE_USER_HOME", &gradle_home);
                    }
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
    let trimmed = token.trim_matches(|c: char| {
        matches!(
            c,
            '\'' | '"' | ',' | ';' | ')' | ']' | '}' | '(' | '[' | '{' | '`'
        )
    });
    if trimmed.ends_with(':') && !(trimmed.len() == 2 && trimmed.as_bytes()[0].is_ascii_alphabetic()) {
        trimmed.trim_end_matches(':')
    } else {
        trimmed
    }
}

fn usable_workspace_prefix(path: &Path) -> Option<String> {
    if !path.is_absolute() {
        return None;
    }
    let s = path.to_string_lossy();
    if s.is_empty() || s == "/" || s == "." || s == ".." {
        return None;
    }
    Some(s.into_owned())
}

fn is_missing_file_error_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    if lower.contains("cannot find symbol") {
        return false;
    }
    line.contains("NoSuchFileException")
        || line.contains("FileNotFoundException")
        || line.contains("FileNotFoundError")
        || line.contains("ENOENT")
        || line.contains("No such file")
        || lower.contains("does not exist")
        || lower.contains("doesn't exist")
        || lower.contains("missing file:")
        || lower.contains("could not read")
        || lower.contains("failed to read")
        || lower.contains("cannot find")
        || lower.contains("file not found")
        || lower.contains("not found:")
}

fn normalize_missing_candidate(
    raw_token: &str,
    sandbox_dir: &Path,
    canonical_sandbox: &Path,
    project_dir: &Path,
    canonical_project: &Path,
    extra_sandbox_prefix: Option<&Path>,
) -> Option<String> {
    let cleaned = strip_path_delimiters(raw_token).trim();
    if cleaned.is_empty() || cleaned.contains("://") {
        return None;
    }

    let resolved_canon_project = if canonical_project.is_absolute() {
        canonical_project.to_path_buf()
    } else {
        fs::canonicalize(project_dir).unwrap_or_else(|_| canonical_project.to_path_buf())
    };
    let prefixes: Vec<String> = [
        usable_workspace_prefix(canonical_sandbox),
        usable_workspace_prefix(sandbox_dir),
        extra_sandbox_prefix.and_then(usable_workspace_prefix),
        usable_workspace_prefix(&resolved_canon_project),
        usable_workspace_prefix(project_dir),
    ]
    .into_iter()
    .flatten()
    .collect();

    let mut matched_prefix = false;
    let mut stripped = cleaned;
    for prefix in &prefixes {
        if let Some(rest) = cleaned.strip_prefix(prefix.as_str()) {
            stripped = rest;
            matched_prefix = true;
            break;
        }
    }

    if !matched_prefix {
        let is_abs_or_drive = cleaned.starts_with('/')
            || (cfg!(windows) && cleaned.starts_with('\\'))
            || is_windows_absolute_path(cleaned);
        if is_abs_or_drive {
            return None;
        }
    }

    let trimmed_rel = if is_windows_formatted_path(cleaned) {
        stripped.trim_start_matches(['/', '\\'])
    } else {
        stripped.trim_start_matches('/')
    };
    let rel = normalize_slash_path(trimmed_rel);
    if rel.is_empty() || rel.starts_with('/') || rel == "." || rel == ".." {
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
    extra_sandbox_prefix: Option<&Path>,
) -> Vec<String> {
    let mut found = BTreeSet::new();
    let combined = format!("{stdout}\n{stderr}");

    let resolved_canon_project = if canonical_project.is_absolute() {
        canonical_project.to_path_buf()
    } else {
        fs::canonicalize(project_dir).unwrap_or_else(|_| canonical_project.to_path_buf())
    };
    let workspace_prefixes: Vec<String> = [
        usable_workspace_prefix(sandbox_dir),
        usable_workspace_prefix(canonical_sandbox),
        usable_workspace_prefix(project_dir),
        usable_workspace_prefix(&resolved_canon_project),
        extra_sandbox_prefix.and_then(usable_workspace_prefix),
    ]
    .into_iter()
    .flatten()
    .collect();

    for line in combined.lines() {
        if !is_missing_file_error_line(line) {
            continue;
        }

        // 1. Extract explicit quoted substrings on lines mentioning missing/read errors.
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
                    &resolved_canon_project,
                    extra_sandbox_prefix,
                ) {
                    if rel.contains('/') || rel.contains('.') {
                        found.insert(rel);
                    }
                }
                rest = &after_start[end + 1..];
            }
        }

        // 2. Extract whitespace-delimited tokens that reference sandbox_dir, project_dir, or relative paths.
        for tok in line.split_whitespace() {
            let trimmed = strip_path_delimiters(tok);
            let touches_workspace = workspace_prefixes
                .iter()
                .any(|prefix| trimmed.contains(prefix.as_str()));
            let looks_like_rel_path = trimmed.contains('/') || trimmed.contains('\\');
            if touches_workspace || looks_like_rel_path {
                if let Some(rel) = normalize_missing_candidate(
                    trimmed,
                    sandbox_dir,
                    canonical_sandbox,
                    project_dir,
                    &resolved_canon_project,
                    extra_sandbox_prefix,
                ) {
                    found.insert(rel);
                }
            }
        }
    }

    found.into_iter().collect()
}

fn task_short_name(task: &str) -> &str {
    task.rsplit(':').next().unwrap_or(task)
}

#[allow(clippy::too_many_arguments)]
fn map_missing_inputs(
    project_dir: &Path,
    canonical_project: &Path,
    sandbox_dir: &Path,
    canonical_sandbox: &Path,
    extra_sandbox_prefix: Option<&Path>,
    task: &str,
    stdout: &str,
    stderr: &str,
) -> Vec<MissingInputFinding> {
    let resolved_canon_project = if canonical_project.is_absolute() {
        canonical_project.to_path_buf()
    } else {
        fs::canonicalize(project_dir).unwrap_or_else(|_| canonical_project.to_path_buf())
    };
    let candidates = extract_missing_file_candidates(
        stdout,
        stderr,
        sandbox_dir,
        canonical_sandbox,
        project_dir,
        &resolved_canon_project,
        extra_sandbox_prefix,
    );
    let task_name = task_short_name(task);

    candidates
        .into_iter()
        .map(|rel| {
            let candidate_in_proj = resolved_canon_project.join(&rel);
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

#[derive(Clone, Debug, Eq, PartialEq)]
enum TargetTaskExecution {
    Executed,
    NotExecuted(String),
    Missing,
}

fn inspect_target_task_execution(
    target_task: &str,
    resolved_manifest_task: Option<&str>,
    stdout: &str,
    stderr: &str,
) -> TargetTaskExecution {
    let mut exact_status: Option<TargetTaskExecution> = None;
    let mut short_status: Option<TargetTaskExecution> = None;
    let effective_target = resolved_manifest_task.unwrap_or(target_task).trim();
    let allow_short_fallback =
        resolved_manifest_task.is_none() && !effective_target.contains(':');

    for raw_line in stdout.lines().chain(stderr.lines()) {
        let Some((task_path, outcome)) = crate::verify_cache::parse_gradle_task_line(raw_line)
        else {
            continue;
        };
        let status = if outcome.is_empty() {
            TargetTaskExecution::Executed
        } else {
            TargetTaskExecution::NotExecuted(outcome)
        };

        if task_matches(&task_path, effective_target) {
            // Once a non-executed outcome (e.g. SKIPPED / UP-TO-DATE / FROM-CACHE) is seen for the
            // target task, never let a nested `./gradlew` child's `> Task :target` overwrite it.
            exact_status = Some(match exact_status {
                Some(TargetTaskExecution::NotExecuted(prev)) => {
                    TargetTaskExecution::NotExecuted(prev)
                }
                _ => status,
            });
        } else if allow_short_fallback && task_short_name(&task_path) == effective_target {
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

enum DisallowedVerifyGradleFlag {
    ExecutionSuppressing(String),
    SandboxEscape(String),
}

fn build_inconclusive_flag_report(
    cfg: &VerifyInputsConfig,
    mode_used: SandboxMode,
    flag: &DisallowedVerifyGradleFlag,
) -> VerifyInputsReport {
    let manifest_source = cfg
        .fingerprints_path
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let summary = match flag {
        DisallowedVerifyGradleFlag::ExecutionSuppressing(flag_str) => format!(
            "Inconclusive: execution-suppressing Gradle flag '{}' prevents task '{}' from executing its actions; remove it before verifying declared inputs.",
            flag_str, cfg.task
        ),
        DisallowedVerifyGradleFlag::SandboxEscape(flag_str) => format!(
            "Inconclusive: Gradle flag '{}' overrides the project/build/settings location outside the isolated sandbox for task '{}'; remove it before verifying declared inputs.",
            flag_str, cfg.task
        ),
    };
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
        summary,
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
    resolved_task_path: &str,
    declared_inputs: Vec<String>,
    symlinked_inputs: Vec<String>,
    symlinked_scaffolding: Vec<String>,
    out: GradleInvocationOutput,
    vm_isolation_note: Option<String>,
) -> VerifyInputsReport {
    let (passed, inconclusive, execution_status) = if out.exit_code != 0 {
        (false, false, TargetTaskExecution::Missing)
    } else {
        let status = inspect_target_task_execution(
            &cfg.task,
            Some(resolved_task_path),
            &out.stdout,
            &out.stderr,
        );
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
        let vm_workspace = cfg.use_vm.then(|| Path::new(DEFAULT_VM_WORKSPACE));
        map_missing_inputs(
            &cfg.project_dir,
            canonical_project,
            sandbox_dir,
            canonical_sandbox,
            vm_workspace,
            resolved_task_path,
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
                cfg.task, resolved_task_path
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

fn build_or_settings_path_escapes_sandbox(raw: &str, sandbox_dir: Option<&Path>) -> bool {
    if raw.trim().is_empty() {
        return true;
    }
    if !cfg!(windows) && is_windows_absolute_path(raw) {
        return true;
    }
    let normalized = if cfg!(windows) {
        raw.replace('\\', "/")
    } else {
        raw.to_string()
    };
    let p = Path::new(&normalized);
    if p.components()
        .any(|c| matches!(c, Component::Prefix(_) | Component::RootDir))
    {
        let Some(sb) = sandbox_dir else {
            return true;
        };
        let canon_sb = resolve_existing_or_lexical_path(sb);
        let resolved_p = resolve_existing_or_lexical_path(p);
        return !resolved_p.starts_with(&canon_sb);
    }

    let mut depth: usize = 0;
    for comp in p.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(_) => depth += 1,
            Component::ParentDir => {
                if depth == 0 {
                    return true;
                }
                depth -= 1;
            }
            Component::Prefix(_) | Component::RootDir => return true,
        }
    }
    if let Some(sb) = sandbox_dir {
        let canon_sb = resolve_existing_or_lexical_path(sb);
        let resolved_p = resolve_existing_or_lexical_path(&sb.join(p));
        if !resolved_p.starts_with(&canon_sb) {
            return true;
        }
    }
    false
}

fn is_gradle_value_taking_flag(tok: &str) -> bool {
    matches!(
        tok,
        "-x" | "--exclude-task"
            | "-I"
            | "--init-script"
            | "-g"
            | "--gradle-user-home"
            | "--project-cache-dir"
            | "--include-build"
    )
}

fn scan_forwarded_gradle_args(
    args: &[String],
    sandbox_dir: Option<&Path>,
) -> (Option<String>, Vec<String>) {
    let mut first_disallowed: Option<String> = None;
    let mut sanitized = Vec::with_capacity(args.len());
    let mut i = 0;
    while i < args.len() {
        let raw = &args[i];
        let trimmed = raw.trim();

        if trimmed == "-p" || trimmed == "--project-dir" {
            let (step, desc) = if let Some(next) = args.get(i + 1) {
                (2, format!("{trimmed} {next}"))
            } else {
                (1, trimmed.to_string())
            };
            if first_disallowed.is_none() {
                first_disallowed = Some(desc);
            }
            i += step;
            continue;
        }
        if (trimmed.starts_with("-p") && trimmed.len() > 2)
            || trimmed.starts_with("--project-dir=")
        {
            if first_disallowed.is_none() {
                first_disallowed = Some(trimmed.to_string());
            }
            i += 1;
            continue;
        }

        if matches!(
            trimmed,
            "-b" | "--build-file" | "-c" | "--settings-file"
        ) {
            if let Some(next) = args.get(i + 1) {
                if build_or_settings_path_escapes_sandbox(next, sandbox_dir) {
                    if first_disallowed.is_none() {
                        first_disallowed = Some(format!("{trimmed} {next}"));
                    }
                } else {
                    sanitized.push(raw.clone());
                    sanitized.push(next.clone());
                }
                i += 2;
            } else {
                if first_disallowed.is_none() {
                    first_disallowed = Some(trimmed.to_string());
                }
                i += 1;
            }
            continue;
        }

        let inline_file_val = trimmed
            .strip_prefix("--build-file=")
            .or_else(|| trimmed.strip_prefix("--settings-file="))
            .or_else(|| trimmed.strip_prefix("-b="))
            .or_else(|| trimmed.strip_prefix("-c="))
            .or_else(|| (trimmed.starts_with("-b") && trimmed.len() > 2).then(|| &trimmed[2..]))
            .or_else(|| (trimmed.starts_with("-c") && trimmed.len() > 2).then(|| &trimmed[2..]));
        if let Some(val) = inline_file_val {
            if build_or_settings_path_escapes_sandbox(val, sandbox_dir) {
                if first_disallowed.is_none() {
                    first_disallowed = Some(trimmed.to_string());
                }
            } else {
                sanitized.push(raw.clone());
            }
            i += 1;
            continue;
        }

        if is_gradle_value_taking_flag(trimmed) {
            sanitized.push(raw.clone());
            if let Some(next) = args.get(i + 1) {
                sanitized.push(next.clone());
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }

        sanitized.push(raw.clone());
        i += 1;
    }
    (first_disallowed, sanitized)
}

fn find_sandbox_escape_gradle_flag(
    gradle_args: &[String],
    sandbox_dir: Option<&Path>,
) -> Option<String> {
    scan_forwarded_gradle_args(gradle_args, sandbox_dir).0
}

fn sanitize_forwarded_gradle_args(
    gradle_args: &[String],
    sandbox_dir: Option<&Path>,
) -> Vec<String> {
    scan_forwarded_gradle_args(gradle_args, sandbox_dir).1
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

fn find_disallowed_config_flag(cfg: &VerifyInputsConfig) -> Option<DisallowedVerifyGradleFlag> {
    if let Some(flag) = find_suppressing_config_flag(cfg) {
        return Some(DisallowedVerifyGradleFlag::ExecutionSuppressing(flag));
    }
    if let Some(flag) = find_sandbox_escape_gradle_flag(&cfg.gradle_args, None) {
        return Some(DisallowedVerifyGradleFlag::SandboxEscape(flag));
    }
    let tokens: Vec<String> = cfg
        .task
        .split_whitespace()
        .map(ToString::to_string)
        .collect();
    if let Some(flag) = find_sandbox_escape_gradle_flag(&tokens, None) {
        return Some(DisallowedVerifyGradleFlag::SandboxEscape(flag));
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
    let sanitized_extra = sanitize_forwarded_gradle_args(extra_gradle_args, None);
    if !sanitized_extra
        .iter()
        .any(|a| a == "--console" || a.starts_with("--console="))
    {
        args.push("--console=plain".to_string());
    }
    let mut emitted_exclusions = BTreeSet::new();
    for upstream in upstream_tasks {
        let norm_upstream = normalize_absolute_gradle_task_path(upstream);
        if !norm_upstream.is_empty()
            && emitted_exclusions.insert(norm_upstream.clone())
            && !gradle_args_excludes_task(&sanitized_extra, &norm_upstream)
        {
            args.push("-x".to_string());
            args.push(norm_upstream);
        }
    }
    args.extend(sanitized_extra);
}

struct StagedVerifySandbox {
    _guard: TempDirGuard,
    sandbox_dir: PathBuf,
    canonical_sandbox: PathBuf,
    symlinked_scaffolding: BTreeSet<String>,
    symlinked_inputs: BTreeSet<String>,
    allowlisted_real_paths: BTreeSet<PathBuf>,
    allowlisted_entries: BTreeMap<PathBuf, AllowlistEntryKind>,
}

fn collect_canonical_staged_source_dirs(
    project_dir: &Path,
    canonical_project: &Path,
    manifest_ctx: &TaskManifestContext,
    extra_allowed_paths: &[PathBuf],
) -> Result<Vec<PathBuf>> {
    let mut dirs = vec![canonical_project.to_path_buf()];
    let raw_entries = manifest_ctx
        .declared_input_dirs
        .iter()
        .map(|s| s.as_str())
        .chain(manifest_ctx.upstream_output_dirs.iter().map(|s| s.as_str()))
        .chain(manifest_ctx.empty_input_dirs.iter().map(|s| s.as_str()))
        .map(str::to_string)
        .chain(
            extra_allowed_paths
                .iter()
                .map(|p| p.to_string_lossy().into_owned()),
        );
    for raw in raw_entries {
        let Some(rel) = to_project_relative(project_dir, canonical_project, &raw)? else {
            continue;
        };
        let candidate = canonical_project.join(&rel);
        if let Ok(canon) = fs::canonicalize(&candidate) {
            if canon.is_dir() {
                dirs.push(canon);
            }
        }
    }
    Ok(dirs)
}

fn ensure_sandbox_temp_root_outside_sources(
    temp_root: &Path,
    project_dir: &Path,
    canonical_project: &Path,
    manifest_ctx: &TaskManifestContext,
    extra_allowed_paths: &[PathBuf],
) -> Result<()> {
    let canon_temp = canonicalize_existing_prefix(temp_root);
    let source_dirs = collect_canonical_staged_source_dirs(
        project_dir,
        canonical_project,
        manifest_ctx,
        extra_allowed_paths,
    )?;
    for src_dir in source_dirs {
        let canon_src = canonicalize_existing_prefix(&src_dir);
        if canon_temp == canon_src || canon_temp.starts_with(&canon_src) {
            bail!(
                "refusing to create verification sandbox inside staged source directory '{}' (temp root '{}')",
                canon_src.display(),
                canon_temp.display()
            );
        }
    }
    Ok(())
}

fn stage_verify_inputs_sandbox(
    cfg: &VerifyInputsConfig,
    canonical_project: &Path,
    manifest_ctx: &TaskManifestContext,
) -> Result<StagedVerifySandbox> {
    let temp_root = std::env::temp_dir();
    ensure_sandbox_temp_root_outside_sources(
        &temp_root,
        &cfg.project_dir,
        canonical_project,
        manifest_ctx,
        &cfg.extra_allowed_paths,
    )?;
    let guard = TempDirGuard::new("verify-inputs")?;
    stage_verify_inputs_sandbox_with_guard(cfg, canonical_project, manifest_ctx, guard)
}

fn stage_verify_inputs_sandbox_with_guard(
    cfg: &VerifyInputsConfig,
    canonical_project: &Path,
    manifest_ctx: &TaskManifestContext,
    guard: TempDirGuard,
) -> Result<StagedVerifySandbox> {
    let sandbox_dir = guard.path().to_path_buf();
    let canonical_sandbox =
        fs::canonicalize(&sandbox_dir).unwrap_or_else(|_| sandbox_dir.clone());
    ensure_canonical_disjoint(
        canonical_project,
        &canonical_sandbox,
        "verification sandbox setup",
    )?;
    for src_dir in collect_canonical_staged_source_dirs(
        &cfg.project_dir,
        canonical_project,
        manifest_ctx,
        &cfg.extra_allowed_paths,
    )? {
        ensure_canonical_disjoint(&src_dir, &canonical_sandbox, "verification sandbox setup")?;
    }

    let mut symlinked_scaffolding = BTreeSet::new();
    let mut symlinked_inputs = BTreeSet::new();
    let mut allowlisted_real_paths = BTreeSet::new();
    let mut allowlisted_entries = BTreeMap::new();

    populate_scaffolding_copies(
        canonical_project,
        &sandbox_dir,
        &mut symlinked_scaffolding,
        &mut allowlisted_real_paths,
        &mut allowlisted_entries,
    )?;
    populate_declared_input_copies(
        &cfg.project_dir,
        canonical_project,
        &sandbox_dir,
        &canonical_sandbox,
        &manifest_ctx.declared_input_files,
        &manifest_ctx.declared_input_dirs,
        &manifest_ctx.upstream_output_files,
        &manifest_ctx.upstream_output_dirs,
        &cfg.extra_allowed_paths,
        &mut symlinked_inputs,
        &mut allowlisted_real_paths,
        &mut allowlisted_entries,
    )?;
    populate_empty_input_dirs(
        &cfg.project_dir,
        canonical_project,
        &sandbox_dir,
        &canonical_sandbox,
        &manifest_ctx.empty_input_dirs,
        &mut symlinked_inputs,
    )?;

    Ok(StagedVerifySandbox {
        _guard: guard,
        sandbox_dir,
        canonical_sandbox,
        symlinked_scaffolding,
        symlinked_inputs,
        allowlisted_real_paths,
        allowlisted_entries,
    })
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
    if let Some(flag) = find_disallowed_config_flag(cfg) {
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

    let combined_declared_inputs_for_report = || {
        let mut all: BTreeSet<String> = manifest_ctx.declared_input_files.iter().cloned().collect();
        all.extend(manifest_ctx.declared_input_dirs.iter().cloned());
        all.extend(manifest_ctx.empty_input_dirs.iter().cloned());
        all.into_iter().collect()
    };

    let finish_vm_report =
        |sandbox: StagedVerifySandbox, out: GradleInvocationOutput, note: &str| {
            build_verify_inputs_report(
                cfg,
                &canonical_project,
                &sandbox.sandbox_dir,
                &sandbox.canonical_sandbox,
                SandboxMode::Bwrap,
                &manifest_ctx.manifest_path,
                &manifest_ctx.resolved_task_path,
                combined_declared_inputs_for_report(),
                sandbox.symlinked_inputs.into_iter().collect(),
                sandbox.symlinked_scaffolding.into_iter().collect(),
                out,
                Some(note.to_string()),
            )
        };

    if cfg.use_vm {
        if !is_macos_host_os(host_os) {
            if cfg.sandbox_mode == SandboxMode::SandboxExec {
                bail!("SandboxMode::SandboxExec is only supported on macOS");
            }
            if !prober.probe_tool("bwrap").available {
                bail!(
                    "VM task input verification (`--vm`) on '{}' requires `bwrap` (bubblewrap) for enforced filesystem allowlist isolation, which is unavailable; install `bwrap` or run without `--vm`",
                    host_os
                );
            }

            let sandbox = stage_verify_inputs_sandbox(cfg, &canonical_project, &manifest_ctx)?;
            if !cfg.vm_offline {
                let mut args = vec![
                    manifest_ctx.resolved_task_path.clone(),
                    "--no-daemon".to_string(),
                    "--max-workers=2".to_string(),
                    "--no-build-cache".to_string(),
                ];
                append_common_verify_gradle_args(
                    &mut args,
                    &manifest_ctx.upstream_tasks,
                    &cfg.gradle_args,
                );
                let inner_cmd = SnapshotCommandSpec {
                    program: sandbox
                        .canonical_sandbox
                        .join("gradlew")
                        .display()
                        .to_string(),
                    args,
                    env: Vec::new(),
                    cwd: Some(sandbox.canonical_sandbox.clone()),
                };
                let bwrap_cmd = wrap_command_spec_with_bwrap(
                    &inner_cmd,
                    &canonical_project,
                    &sandbox.canonical_sandbox,
                    &sandbox.allowlisted_real_paths,
                )?;
                let out = spec_runner(&bwrap_cmd)?;
                return Ok(finish_vm_report(
                    sandbox,
                    out,
                    "Executed inside bwrap allowlist isolation (staged scaffold + declared inputs, checkout masked with tmpfs).",
                ));
            }

            let mut offline_args = vec![
                manifest_ctx.resolved_task_path.clone(),
                "--no-build-cache".to_string(),
            ];
            append_common_verify_gradle_args(
                &mut offline_args,
                &manifest_ctx.upstream_tasks,
                &cfg.gradle_args,
            );
            let (mut warmup, mut offline) = build_vm_offline_plan_for_host(
                &sandbox.canonical_sandbox,
                "gradlew",
                &offline_args,
                true,
                cfg.criu_vm.as_deref(),
                prober,
                toolchains_root,
                host_os,
                host_arch,
            )?;
            warmup.command = wrap_command_spec_with_bwrap(
                &warmup.command,
                &canonical_project,
                &sandbox.canonical_sandbox,
                &sandbox.allowlisted_real_paths,
            )?;
            offline.command = wrap_command_spec_with_bwrap(
                &offline.command,
                &canonical_project,
                &sandbox.canonical_sandbox,
                &sandbox.allowlisted_real_paths,
            )?;
            let out = execute_offline_build_with(&warmup, &offline, |phase| {
                spec_runner(&phase.command)
            })?;
            return Ok(finish_vm_report(
                sandbox,
                out,
                "Executed inside bwrap allowlist/network-isolated offline namespace (staged workspace + warmup + unshare -rn --offline).",
            ));
        }

        // macOS Linux-VM verification path: stage allowlisted copies on host AND
        // enforce a guest-side allowlist inside `/workspace`.
        let sandbox = stage_verify_inputs_sandbox(cfg, &canonical_project, &manifest_ctx)?;
        let mut staged_inputs = manifest_ctx.declared_input_files.clone();
        for dir in &manifest_ctx.declared_input_dirs {
            if !staged_inputs.contains(dir) {
                staged_inputs.push(dir.clone());
            }
        }
        for out in manifest_ctx
            .upstream_output_files
            .iter()
            .chain(manifest_ctx.upstream_output_dirs.iter())
        {
            if !staged_inputs.contains(out) {
                staged_inputs.push(out.clone());
            }
        }
        for rel in &sandbox.symlinked_inputs {
            if !staged_inputs.contains(rel) {
                staged_inputs.push(rel.clone());
            }
        }
        let allowed_vm_rel_paths: Vec<String> = sandbox
            .symlinked_scaffolding
            .iter()
            .chain(sandbox.symlinked_inputs.iter())
            .cloned()
            .collect::<BTreeSet<String>>()
            .into_iter()
            .collect();

        if !cfg.vm_offline {
            let mut gradle_args = vec!["--no-build-cache".to_string()];
            append_common_verify_gradle_args(
                &mut gradle_args,
                &manifest_ctx.upstream_tasks,
                &cfg.gradle_args,
            );
            let plan = build_vm_verify_inputs_plan_for_host(
                &sandbox.sandbox_dir,
                &manifest_ctx.resolved_task_path,
                &staged_inputs,
                &gradle_args,
                cfg.criu_vm.as_deref(),
                prober,
                toolchains_root,
                host_os,
                host_arch,
            )?;
            if plan.vm_runtime.is_none() {
                bail!("VM task input verification requires an active Linux VM runtime on macOS");
            }
            let wrapped_cmd =
                wrap_vm_guest_command_with_allowlist(&plan.command, &allowed_vm_rel_paths)?;
            let out = spec_runner(&wrapped_cmd)?;
            if out.stderr.contains(VM_ALLOWLIST_UNAVAILABLE_MARKER) {
                bail!(
                    "VM filesystem allowlist isolation unavailable inside guest: {}",
                    tail_excerpt(&out.stderr)
                );
            }
            return Ok(finish_vm_report(
                sandbox,
                out,
                "Executed inside VM allowlist isolation (staged scaffold + declared inputs, undeclared workspace masked).",
            ));
        }

        let mut offline_args = vec![
            manifest_ctx.resolved_task_path.clone(),
            "--no-build-cache".to_string(),
        ];
        append_common_verify_gradle_args(
            &mut offline_args,
            &manifest_ctx.upstream_tasks,
            &cfg.gradle_args,
        );
        let (mut warmup, mut offline) = build_vm_offline_plan_for_host(
            &sandbox.sandbox_dir,
            "gradlew",
            &offline_args,
            true,
            cfg.criu_vm.as_deref(),
            prober,
            toolchains_root,
            host_os,
            host_arch,
        )?;
        warmup.command =
            wrap_vm_guest_command_with_allowlist(&warmup.command, &allowed_vm_rel_paths)?;
        offline.command =
            wrap_vm_guest_command_with_allowlist(&offline.command, &allowed_vm_rel_paths)?;
        let out = execute_offline_build_with(&warmup, &offline, |phase| {
            spec_runner(&phase.command)
        })?;
        if out.stderr.contains(VM_ALLOWLIST_UNAVAILABLE_MARKER) {
            bail!(
                "VM filesystem allowlist isolation unavailable inside guest: {}",
                tail_excerpt(&out.stderr)
            );
        }
        return Ok(finish_vm_report(
            sandbox,
            out,
            "Executed inside VM allowlist/network-isolated offline namespace (staged workspace + warmup + unshare -rn --offline).",
        ));
    }

    // cfg.vm_offline == true && cfg.use_vm == false
    let mode_used = resolve_sandbox_mode(cfg.sandbox_mode)?;
    verify_task_inputs_inner(cfg, mode_used, |inv, allowlisted_real_paths| {
        let mut offline_args = inv.args.clone();
        if !offline_args.iter().any(|a| a == "--no-build-cache") {
            offline_args.push("--no-build-cache".to_string());
        }
        let work_dir = if mode_used == SandboxMode::Bwrap && !is_macos_host_os(host_os) {
            fs::canonicalize(&inv.work_dir).unwrap_or_else(|_| inv.work_dir.clone())
        } else {
            inv.work_dir.clone()
        };
        let (mut warmup, mut offline) = build_vm_offline_plan_for_host(
            &work_dir,
            "gradlew",
            &offline_args,
            false,
            cfg.criu_vm.as_deref(),
            prober,
            toolchains_root,
            host_os,
            host_arch,
        )?;
        if mode_used == SandboxMode::Bwrap && !is_macos_host_os(host_os) {
            warmup.command = wrap_command_spec_with_bwrap(
                &warmup.command,
                &canonical_project,
                &work_dir,
                allowlisted_real_paths,
            )?;
            offline.command = wrap_command_spec_with_bwrap(
                &offline.command,
                &canonical_project,
                &work_dir,
                allowlisted_real_paths,
            )?;
        }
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
    if let Some(flag) = find_disallowed_config_flag(cfg) {
        return Ok(build_inconclusive_flag_report(cfg, mode_used, &flag));
    }

    let canonical_project =
        fs::canonicalize(&cfg.project_dir).unwrap_or_else(|_| cfg.project_dir.clone());
    let manifest_ctx = load_declared_inputs_for_task(
        &cfg.project_dir,
        &cfg.task,
        cfg.fingerprints_path.as_deref(),
    )?;

    let sandbox = stage_verify_inputs_sandbox(cfg, &canonical_project, &manifest_ctx)?;

    let mut args = vec![
        manifest_ctx.resolved_task_path.clone(),
        "--no-daemon".to_string(),
        "--max-workers=2".to_string(),
        "--no-build-cache".to_string(),
    ];
    append_common_verify_gradle_args(&mut args, &manifest_ctx.upstream_tasks, &cfg.gradle_args);

    let out = exec(
        &GradleInvocation {
            work_dir: sandbox.sandbox_dir.clone(),
            args,
        },
        &sandbox.allowlisted_real_paths,
    )?;

    let mut all_declared: BTreeSet<String> = manifest_ctx.declared_input_files.into_iter().collect();
    all_declared.extend(manifest_ctx.declared_input_dirs);
    all_declared.extend(manifest_ctx.empty_input_dirs);
    let declared_inputs: Vec<String> = all_declared.into_iter().collect();

    Ok(build_verify_inputs_report(
        cfg,
        &canonical_project,
        &sandbox.sandbox_dir,
        &sandbox.canonical_sandbox,
        mode_used,
        &manifest_ctx.manifest_path,
        &manifest_ctx.resolved_task_path,
        declared_inputs,
        sandbox.symlinked_inputs.into_iter().collect(),
        sandbox.symlinked_scaffolding.into_iter().collect(),
        out,
        None,
    ))
}

fn tail_excerpt(s: &str) -> String {
    let lines: Vec<&str> = s.lines().collect();
    let start = lines.len().saturating_sub(25);
    lines[start..].join("\n")
}

// ============================================================================
// Binary Trace Ring Reader (`native/rewind-trace/rewind_trace_ring.h`)
// ============================================================================

pub const TRACE_RING_MAGIC: &[u8; 8] = b"RWTR0001";
pub const TRACE_RING_VERSION: u32 = 1;
pub const TRACE_RING_HEADER_SIZE: usize = 64;
pub const TRACE_RING_SLOT_SIZE: usize = 64;
pub const TRACE_RING_SLOT_PATH_CAP: usize = 48;
pub const TRACE_RING_MIN_SLOTS: u32 = 64;
pub const TRACE_RING_DEFAULT_SLOTS: u32 = 65_536;
pub const TRACE_RING_MAX_SLOTS: u32 = 524_288;
pub const TRACE_RING_MAX_SHM_BYTES: usize = 64 * 1024 * 1024;
pub const TRACE_FLAG_MORE: u8 = 0x01;
pub const TRACE_FLAG_TRUNCATED: u8 = 0x02;
pub const TRACE_FLAG_COMMITTED: u8 = 0x04;
pub const TRACE_FLAG_IN_PROGRESS: u8 = 0x08;
const TRACE_FLAG_KNOWN_MASK: u8 =
    TRACE_FLAG_MORE | TRACE_FLAG_TRUNCATED | TRACE_FLAG_COMMITTED | TRACE_FLAG_IN_PROGRESS;
pub const TRACE_OP_CONT: u8 = 7;
pub const TRACE_HDR_FLAG_INCOMPLETE: u32 = 0x01;
pub const TRACE_HDR_FLAG_SINK_ERROR: u32 = 0x02;
const TRACE_NON_UTF8_PREFIX: &str = "<unresolved-non-utf8:";

const _: () = assert!(TRACE_RING_MIN_SLOTS.is_power_of_two());
const _: () = assert!(TRACE_RING_MAX_SLOTS.is_power_of_two());
const _: () = assert!(TRACE_RING_DEFAULT_SLOTS >= TRACE_RING_MIN_SLOTS);
const _: () = assert!(TRACE_RING_DEFAULT_SLOTS <= TRACE_RING_MAX_SLOTS);
const _: () = assert!(
    TRACE_RING_HEADER_SIZE + (TRACE_RING_MAX_SLOTS as usize) * TRACE_RING_SLOT_SIZE
        <= TRACE_RING_MAX_SHM_BYTES
);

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
    OpenRdwr = 8,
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
            8 => Some(Self::OpenRdwr),
            _ => None,
        }
    }

    /// Returns `true` if this opcode represents a read/input-observing access.
    pub fn is_read_access(self) -> bool {
        matches!(
            self,
            Self::Open | Self::OpenRdwr | Self::Fopen | Self::Stat | Self::Exec
        )
    }

    /// Returns `true` if this opcode represents a write/mutating access.
    pub fn is_write_access(self) -> bool {
        matches!(self, Self::OpenWrite | Self::OpenRdwr | Self::Rename)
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_path: Option<String>,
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

impl TraceRingHeader {
    /// Returns `true` if the trace header indicates an incomplete trace stream.
    pub fn is_incomplete(&self) -> bool {
        (self.flags & TRACE_HDR_FLAG_INCOMPLETE) != 0
    }

    /// Returns `true` if the trace sink recorded an unrecoverable write error.
    pub fn has_sink_error(&self) -> bool {
        (self.flags & TRACE_HDR_FLAG_SINK_ERROR) != 0
    }
}

#[derive(Clone, Debug)]
struct PendingTraceEvent {
    opcode: TraceOpcode,
    pid: u32,
    event_id: u64,
    path_bytes: Vec<u8>,
    truncated: bool,
}

fn decode_trace_path_bytes(bytes: &[u8], header_flags: &mut u32) -> String {
    match std::str::from_utf8(bytes) {
        Ok(valid) => valid.to_string(),
        Err(_) => {
            *header_flags |= TRACE_HDR_FLAG_INCOMPLETE;
            format!("{TRACE_NON_UTF8_PREFIX}{}>", hex::encode(bytes))
        }
    }
}

fn decode_trace_event_paths(bytes: &[u8], header_flags: &mut u32) -> (String, Option<String>) {
    if let Some(nul_pos) = bytes.iter().position(|&b| b == 0) {
        let req = decode_trace_path_bytes(&bytes[..nul_pos], header_flags);
        let res_bytes = &bytes[nul_pos + 1..];
        let res = if res_bytes.is_empty() {
            None
        } else {
            Some(decode_trace_path_bytes(res_bytes, header_flags))
        };
        (req, res)
    } else {
        (decode_trace_path_bytes(bytes, header_flags), None)
    }
}

impl PendingTraceEvent {
    fn finalize(self, header_flags: &mut u32) -> TraceEvent {
        let (path, resolved_path) = decode_trace_event_paths(&self.path_bytes, header_flags);
        TraceEvent {
            opcode: self.opcode,
            pid: self.pid,
            event_id: self.event_id,
            path,
            resolved_path,
            truncated: self.truncated,
        }
    }
}

fn is_rewind_trace_pid_bin_name(name: &str) -> bool {
    name.strip_prefix("rewind-trace.")
        .and_then(|rest| rest.strip_suffix(".bin"))
        .is_some_and(|pid_str| {
            !pid_str.is_empty()
                && pid_str.bytes().all(|b| b.is_ascii_digit())
                && pid_str.parse::<u32>().is_ok()
        })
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
        if slot_count > TRACE_RING_MAX_SLOTS {
            bail!(
                "unsupported trace ring slot_count {slot_count} (exceeds max {TRACE_RING_MAX_SLOTS})"
            );
        }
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
        let mut header = Self::parse_header(bytes)?;
        let mut slot_offsets: Vec<usize> = Vec::new();

        if header.slot_count == 0 {
            let payload_len = bytes.len() - TRACE_RING_HEADER_SIZE;
            if payload_len % TRACE_RING_SLOT_SIZE != 0 {
                bail!(
                    "misaligned linear trace file length {}: payload {payload_len} is not a multiple of {TRACE_RING_SLOT_SIZE}",
                    bytes.len()
                );
            }
            let num_slots = payload_len / TRACE_RING_SLOT_SIZE;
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
            let raw_path_len = u16::from_le_bytes([slot[2], slot[3]]) as usize;

            if (slot_flags & !TRACE_FLAG_KNOWN_MASK) != 0 {
                bail!("invalid trace slot flags 0x{slot_flags:02x} at offset {offset}");
            }
            if raw_path_len > TRACE_RING_SLOT_PATH_CAP {
                bail!(
                    "oversized trace slot path_len {raw_path_len} at offset {offset} (max {TRACE_RING_SLOT_PATH_CAP})"
                );
            }
            if (slot_flags & TRACE_FLAG_IN_PROGRESS) != 0 {
                header.flags |= TRACE_HDR_FLAG_INCOMPLETE;
                continue;
            }
            if opcode_raw == 0 || (slot_flags & TRACE_FLAG_COMMITTED) == 0 {
                if header.slot_count == 0 || header.head <= header.slot_count as u64 {
                    header.flags |= TRACE_HDR_FLAG_INCOMPLETE;
                }
                continue;
            }

            let pid = u32::from_le_bytes([slot[4], slot[5], slot[6], slot[7]]);
            let event_id = u64::from_le_bytes(slot[8..16].try_into().unwrap());
            let chunk = &slot[16..16 + raw_path_len];
            let has_more = (slot_flags & TRACE_FLAG_MORE) != 0;
            let is_truncated = (slot_flags & TRACE_FLAG_TRUNCATED) != 0;

            if opcode_raw == TRACE_OP_CONT {
                if has_more {
                    if let Some(entry) = pending.get_mut(&(pid, event_id)) {
                        entry.path_bytes.extend_from_slice(chunk);
                        entry.truncated |= is_truncated;
                    } else if header.slot_count == 0 || header.head <= header.slot_count as u64 {
                        header.flags |= TRACE_HDR_FLAG_INCOMPLETE;
                    }
                } else if let Some(mut entry) = pending.remove(&(pid, event_id)) {
                    entry.path_bytes.extend_from_slice(chunk);
                    entry.truncated |= is_truncated;
                    events.push(entry.finalize(&mut header.flags));
                } else if header.slot_count == 0 || header.head <= header.slot_count as u64 {
                    header.flags |= TRACE_HDR_FLAG_INCOMPLETE;
                }
                continue;
            }

            let Some(opcode) = TraceOpcode::from_u8(opcode_raw) else {
                bail!("unknown trace slot opcode {opcode_raw} at offset {offset}");
            };
            if let Some(mut prev) = pending.remove(&(pid, event_id)) {
                prev.truncated = true;
                header.flags |= TRACE_HDR_FLAG_INCOMPLETE;
                events.push(prev.finalize(&mut header.flags));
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
                let (path, resolved_path) = decode_trace_event_paths(chunk, &mut header.flags);
                events.push(TraceEvent {
                    opcode,
                    pid,
                    event_id,
                    path,
                    resolved_path,
                    truncated: is_truncated,
                });
            }
        }

        for (_, mut leftover) in pending {
            leftover.truncated = true;
            header.flags |= TRACE_HDR_FLAG_INCOMPLETE;
            events.push(leftover.finalize(&mut header.flags));
        }

        Ok((header, events))
    }

    fn validate_complete_ring_trace(
        source_desc: &str,
        bytes: &[u8],
        header: &TraceRingHeader,
        pre_header: Option<&TraceRingHeader>,
    ) -> Result<()> {
        if pre_header.is_some_and(|h| h.has_sink_error() || h.is_incomplete())
            || header.has_sink_error()
        {
            bail!(
                "{source_desc} marked incomplete/sink_error (flags=0x{:x})",
                header.flags
            );
        }
        if header.slot_count > 0 {
            if header.dropped > 0 {
                bail!("{source_desc} dropped {} event(s)", header.dropped);
            }
            if header.head > header.slot_count as u64 {
                bail!(
                    "{source_desc} wrapped around (head={} > slot_count={})",
                    header.head,
                    header.slot_count
                );
            }
            if header.written != header.head {
                bail!(
                    "{source_desc} has incomplete slot reservations (written={}, head={})",
                    header.written,
                    header.head
                );
            }
            for idx in 0..(header.head as usize) {
                let off = TRACE_RING_HEADER_SIZE + idx * TRACE_RING_SLOT_SIZE;
                let slot = &bytes[off..off + TRACE_RING_SLOT_SIZE];
                let opcode_raw = slot[0];
                let slot_flags = slot[1];
                let raw_path_len = u16::from_le_bytes([slot[2], slot[3]]) as usize;
                if (slot_flags & TRACE_FLAG_IN_PROGRESS) != 0
                    || (slot_flags & TRACE_FLAG_COMMITTED) == 0
                    || opcode_raw == 0
                {
                    bail!(
                        "{source_desc} has incomplete slot reservation at index {idx} (opcode={opcode_raw}, flags=0x{slot_flags:x})"
                    );
                }
                if (slot_flags & !TRACE_FLAG_KNOWN_MASK) != 0
                    || raw_path_len > TRACE_RING_SLOT_PATH_CAP
                    || (opcode_raw != TRACE_OP_CONT && TraceOpcode::from_u8(opcode_raw).is_none())
                {
                    bail!(
                        "{source_desc} has invalid slot record at index {idx} (opcode={opcode_raw}, flags=0x{slot_flags:x}, path_len={raw_path_len})"
                    );
                }
            }
        }
        if header.is_incomplete() {
            bail!(
                "{source_desc} marked incomplete/sink_error (flags=0x{:x})",
                header.flags
            );
        }
        Ok(())
    }

    /// Read and decode a single `RWTR0001` trace file from disk.
    pub fn read_file(path: &Path) -> Result<Vec<TraceEvent>> {
        let bytes = fs::read(path)
            .with_context(|| format!("failed to read trace file '{}'", path.display()))?;
        let (header, events) = Self::decode_bytes(&bytes)?;
        let source_desc = format!("trace file '{}'", path.display());
        Self::validate_complete_ring_trace(&source_desc, &bytes, &header, None)?;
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
                let name = entry.file_name().to_string_lossy().into_owned();
                if path.is_file() || (is_rewind_trace_pid_bin_name(&name) && !path.is_dir()) {
                    entries.push((name, path));
                }
            }
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            for (name, path) in entries {
                if is_rewind_trace_pid_bin_name(&name) {
                    all_events.extend(Self::read_file(&path)?);
                    continue;
                }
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
                        if !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()) {
                            if let Ok(pid) = suffix.parse::<u32>() {
                                siblings.push((pid, name, path));
                            }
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
        use std::os::unix::io::{AsRawFd, FromRawFd};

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
        let shm_file = unsafe { fs::File::from_raw_fd(fd) };

        let hdr_meta = shm_file
            .metadata()
            .with_context(|| format!("fstat('{normalized}') before header mmap failed"))?;
        let hdr_avail = hdr_meta.len();
        if hdr_avail > i64::MAX as u64 || hdr_avail < TRACE_RING_HEADER_SIZE as u64 {
            bail!(
                "SHM trace ring '{normalized}' too small for header: expected at least {TRACE_RING_HEADER_SIZE} bytes, got {hdr_avail}"
            );
        }

        let hdr_ptr = unsafe {
            unix_shm::mmap(
                std::ptr::null_mut(),
                TRACE_RING_HEADER_SIZE,
                unix_shm::PROT_READ,
                unix_shm::MAP_SHARED,
                shm_file.as_raw_fd(),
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
        if !header.slot_count.is_power_of_two() {
            bail!(
                "SHM trace ring '{normalized}' slot_count {} is not a power of two",
                header.slot_count
            );
        }
        if header.slot_count > TRACE_RING_MAX_SLOTS {
            bail!(
                "SHM trace ring '{normalized}' slot_count {} exceeds max {TRACE_RING_MAX_SLOTS}",
                header.slot_count
            );
        }
        let slots_bytes = (header.slot_count as usize)
            .checked_mul(TRACE_RING_SLOT_SIZE)
            .context("SHM trace ring size overflow")?;
        let total_size = TRACE_RING_HEADER_SIZE
            .checked_add(slots_bytes)
            .context("SHM trace ring total size overflow")?;
        if total_size > TRACE_RING_MAX_SHM_BYTES {
            bail!(
                "SHM trace ring '{normalized}' size {total_size} exceeds 64 MiB safety cap"
            );
        }

        let full_meta = shm_file
            .metadata()
            .with_context(|| format!("fstat('{normalized}') before full mmap failed"))?;
        let full_avail = full_meta.len();
        if full_avail > i64::MAX as u64 || full_avail < total_size as u64 {
            bail!(
                "SHM trace ring '{normalized}' truncated: expected at least {total_size} bytes, got {full_avail}"
            );
        }

        let full_ptr = unsafe {
            unix_shm::mmap(
                std::ptr::null_mut(),
                total_size,
                unix_shm::PROT_READ,
                unix_shm::MAP_SHARED,
                shm_file.as_raw_fd(),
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
        drop(shm_file);

        let (decoded_header, events) = Self::decode_bytes(&buf)?;
        if decoded_header.slot_count != header.slot_count {
            bail!(
                "SHM trace ring '{normalized}' slot_count changed concurrently ({} -> {})",
                header.slot_count,
                decoded_header.slot_count
            );
        }
        let source_desc = format!("SHM trace ring '{normalized}'");
        Self::validate_complete_ring_trace(&source_desc, &buf, &decoded_header, Some(&header))?;
        Ok(events)
    }

    /// Read and decode a POSIX shared-memory `RWTR0001` ring buffer (unsupported on non-Unix).
    #[cfg(not(unix))]
    pub fn read_shm(_shm_name: &str) -> Result<Vec<TraceEvent>> {
        bail!("POSIX shared memory tracing is only supported on Unix")
    }
}

fn lexically_pop_path(path: &mut PathBuf) {
    if matches!(path.components().next_back(), Some(Component::Normal(_))) {
        path.pop();
    }
}

fn resolve_existing_or_lexical_path_with_ambiguity(path: &Path) -> (PathBuf, bool) {
    if let Ok(real) = fs::canonicalize(path) {
        return (real, false);
    }

    let abs_storage;
    let effective_path = if path.is_absolute() {
        path
    } else if let Ok(cwd) = std::env::current_dir() {
        abs_storage = cwd.join(path);
        abs_storage.as_path()
    } else {
        path
    };

    let mut base = PathBuf::new();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut ambiguous = false;
    for comp in effective_path.components() {
        match comp {
            Component::Prefix(p) => {
                base.push(p.as_os_str());
                tail.clear();
            }
            Component::RootDir => {
                base.push(Component::RootDir.as_os_str());
                tail.clear();
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if !tail.is_empty() {
                    tail.pop();
                } else {
                    if fs::symlink_metadata(&base).is_ok_and(|m| m.file_type().is_symlink()) {
                        ambiguous = true;
                    }
                    let parent = base.join("..");
                    if let Ok(canon_parent) = fs::canonicalize(&parent) {
                        base = canon_parent;
                    } else {
                        lexically_pop_path(&mut base);
                    }
                }
            }
            Component::Normal(part) => {
                if tail.is_empty() {
                    let next = base.join(part);
                    if let Ok(canon_next) = fs::canonicalize(&next) {
                        base = canon_next;
                    } else {
                        if fs::symlink_metadata(&next).is_ok_and(|m| m.file_type().is_symlink()) {
                            ambiguous = true;
                        }
                        tail.push(part.to_os_string());
                    }
                } else {
                    tail.push(part.to_os_string());
                }
            }
        }
    }

    for part in tail {
        base.push(part);
    }
    (base, ambiguous)
}

fn resolve_existing_or_lexical_path(path: &Path) -> PathBuf {
    resolve_existing_or_lexical_path_with_ambiguity(path).0
}

/// Result of verifying traced read accesses against a project allowlist.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TracedReadAnalysis {
    pub undeclared_reads: Vec<String>,
    pub truncated_reads: Vec<String>,
    pub unresolved_reads: Vec<String>,
    pub incomplete: bool,
}

fn is_unresolved_trace_marker(path: &str) -> bool {
    path.starts_with("<unresolved-dirfd:")
        || path.starts_with("<unresolved-cwd>/")
        || path == "<unresolved-cwd>"
        || path == "<unresolved-realpath>"
        || path.starts_with("<unresolved-realpath:")
        || path == "<unresolved-symlink>"
        || path.starts_with("<unresolved-symlink:")
        || path.starts_with(TRACE_NON_UTF8_PREFIX)
}

fn recorded_resolved_aliases_with(
    path: &Path,
    allow_macos_private_aliases: Option<bool>,
) -> Vec<PathBuf> {
    let has_parent = path.components().any(|c| matches!(c, Component::ParentDir));
    let base = if has_parent {
        path.to_path_buf()
    } else {
        let mut out = PathBuf::new();
        for comp in path.components() {
            if !matches!(comp, Component::CurDir) {
                out.push(comp.as_os_str());
            }
        }
        out
    };
    let mut aliases = Vec::new();
    let mut seen = BTreeSet::new();
    if seen.insert(base.clone()) {
        aliases.push(base.clone());
    }
    if let Some(swapped) = swap_macos_private_prefix_with(&base, allow_macos_private_aliases) {
        if seen.insert(swapped.clone()) {
            aliases.push(swapped);
        }
    }
    aliases
}

/// Analyze traced read events against `canonical_project` and typed `allowlisted_entries`,
/// using recorded access-time resolved targets when present (falling back to path
/// normalization for legacy events) and flagging truncated or unresolved read events.
pub fn analyze_traced_reads(
    events: &[TraceEvent],
    canonical_project: &Path,
    allowlisted_entries: &BTreeMap<PathBuf, AllowlistEntryKind>,
) -> TracedReadAnalysis {
    analyze_traced_reads_with_macos_aliases(events, canonical_project, allowlisted_entries, None)
}

fn analyze_traced_reads_with_macos_aliases(
    events: &[TraceEvent],
    canonical_project: &Path,
    allowlisted_entries: &BTreeMap<PathBuf, AllowlistEntryKind>,
    allow_macos_private_aliases: Option<bool>,
) -> TracedReadAnalysis {
    let norm_project = resolve_existing_or_lexical_path(canonical_project);
    let project_aliases = macos_path_aliases_with(&norm_project, allow_macos_private_aliases);

    let mut allow_aliases: Vec<(PathBuf, AllowlistEntryKind)> = Vec::new();
    for (allowed, entry_kind) in allowlisted_entries {
        let norm_allowed = if allowed.is_relative() {
            norm_project.join(allowed)
        } else if let Ok(rel) = allowed.strip_prefix(canonical_project) {
            norm_project.join(rel)
        } else {
            allowed.to_path_buf()
        };
        for alias in recorded_resolved_aliases_with(&norm_allowed, allow_macos_private_aliases) {
            allow_aliases.push((alias, *entry_kind));
        }
    }

    let mut undeclared = BTreeSet::new();
    let mut truncated_reads = BTreeSet::new();
    let mut unresolved_reads = BTreeSet::new();
    for ev in events {
        if !ev.opcode.is_read_access() || ev.path.is_empty() {
            continue;
        }
        let is_unresolved = is_unresolved_trace_marker(&ev.path)
            || ev
                .resolved_path
                .as_deref()
                .is_some_and(is_unresolved_trace_marker);
        if ev.truncated {
            truncated_reads.insert(ev.path.clone());
            if is_unresolved {
                unresolved_reads.insert(ev.path.clone());
            }
            continue;
        }
        if is_unresolved {
            unresolved_reads.insert(ev.path.clone());
            continue;
        }

        let candidate_aliases = if let Some(ref recorded_resolved) = ev.resolved_path {
            let res_path = Path::new(recorded_resolved);
            if res_path.components().any(|c| matches!(c, Component::ParentDir)) {
                unresolved_reads.insert(ev.path.clone());
                continue;
            }
            let abs_res = if res_path.is_relative() {
                norm_project.join(res_path)
            } else {
                res_path.to_path_buf()
            };
            recorded_resolved_aliases_with(&abs_res, allow_macos_private_aliases)
        } else {
            let raw_path = Path::new(&ev.path);
            let abs_input = if raw_path.is_relative() {
                norm_project.join(raw_path)
            } else {
                raw_path.to_path_buf()
            };
            let (resolved_abs, ambiguous) =
                resolve_existing_or_lexical_path_with_ambiguity(&abs_input);
            if ambiguous {
                unresolved_reads.insert(ev.path.clone());
                continue;
            }
            macos_path_aliases_with(&resolved_abs, allow_macos_private_aliases)
        };

        let rel_path = candidate_aliases.iter().find_map(|cand| {
            project_aliases
                .iter()
                .find_map(|proj_alias| cand.strip_prefix(proj_alias).ok().map(Path::to_path_buf))
        });

        let Some(rel) = rel_path else {
            continue;
        };
        let has_parent_dir = rel.components().any(|c| matches!(c, Component::ParentDir));
        let is_allowlisted = !has_parent_dir
            && candidate_aliases.iter().any(|cand| {
                !cand.components().any(|c| matches!(c, Component::ParentDir))
                    && allow_aliases.iter().any(|(allowed, entry_kind)| match entry_kind {
                        AllowlistEntryKind::RegularFile => cand == allowed,
                        AllowlistEntryKind::Directory => {
                            cand == allowed || cand.starts_with(allowed)
                        }
                    })
            });
        let Some(rel_str) = rel.to_str() else {
            if !is_allowlisted {
                #[cfg(unix)]
                let marker = {
                    use std::os::unix::ffi::OsStrExt;
                    format!(
                        "{TRACE_NON_UTF8_PREFIX}{}>",
                        hex::encode(rel.as_os_str().as_bytes())
                    )
                };
                #[cfg(not(unix))]
                let marker = format!(
                    "{TRACE_NON_UTF8_PREFIX}{}>",
                    hex::encode(ev.path.as_bytes())
                );
                unresolved_reads.insert(marker);
            }
            continue;
        };
        let rel_norm = normalize_slash_path(rel_str);
        if rel_norm.is_empty() || rel_norm == "." {
            continue;
        }
        if !has_parent_dir
            && (rel_norm == "build"
                || rel_norm.starts_with("build/")
                || rel_norm == ".gradle"
                || rel_norm.starts_with(".gradle/"))
        {
            continue;
        }

        if !is_allowlisted {
            undeclared.insert(rel_norm);
        }
    }

    let truncated_reads: Vec<String> = truncated_reads.into_iter().collect();
    let unresolved_reads: Vec<String> = unresolved_reads.into_iter().collect();
    let incomplete = !truncated_reads.is_empty() || !unresolved_reads.is_empty();
    TracedReadAnalysis {
        undeclared_reads: undeclared.into_iter().collect(),
        truncated_reads,
        unresolved_reads,
        incomplete,
    }
}

/// Find sorted, deduplicated project-relative read accesses outside typed `allowlisted_entries`.
/// Errors if any read access event was truncated (`ev.truncated == true`) or carried an
/// unresolved relative path marker (`<unresolved-dirfd:...>`, `<unresolved-cwd>/...`) as
/// verification evidence is incomplete.
pub fn find_undeclared_traced_reads(
    events: &[TraceEvent],
    canonical_project: &Path,
    allowlisted_entries: &BTreeMap<PathBuf, AllowlistEntryKind>,
) -> Result<Vec<String>> {
    let analysis = analyze_traced_reads(events, canonical_project, allowlisted_entries);
    if analysis.incomplete {
        let mut reasons = Vec::new();
        if !analysis.truncated_reads.is_empty() {
            reasons.push(format!(
                "{} truncated read event(s) (first: '{}')",
                analysis.truncated_reads.len(),
                analysis
                    .truncated_reads
                    .first()
                    .map(String::as_str)
                    .unwrap_or("")
            ));
        }
        if !analysis.unresolved_reads.is_empty() {
            reasons.push(format!(
                "{} unresolved read event(s) (first: '{}')",
                analysis.unresolved_reads.len(),
                analysis
                    .unresolved_reads
                    .first()
                    .map(String::as_str)
                    .unwrap_or("")
            ));
        }
        bail!(
            "incomplete traced-read verification evidence: {}; undeclared reads observed: {:?}",
            reasons.join(", "),
            analysis.undeclared_reads
        );
    }
    Ok(analysis.undeclared_reads)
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
    match trace_file {
        Some(file) => {
            let effective_file = if !file.as_os_str().is_empty()
                && (file.is_relative()
                    || file
                        .components()
                        .any(|c| matches!(c, Component::ParentDir | Component::CurDir)))
            {
                resolve_existing_or_lexical_path(file)
            } else {
                file.to_path_buf()
            };
            cmd.env("REWIND_TRACE_FILE", effective_file);
        }
        None => {
            cmd.env_remove("REWIND_TRACE_FILE");
        }
    }
    match trace_shm {
        Some(shm) => {
            cmd.env("REWIND_TRACE_SHM", shm);
        }
        None => {
            cmd.env_remove("REWIND_TRACE_SHM");
        }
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
pub const LANDLOCK_ACCESS_FS_RW_DEVICE_MASK: u64 =
    LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_WRITE_FILE | LANDLOCK_ACCESS_FS_TRUNCATE;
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
        let resolved_project = resolve_existing_or_lexical_path(canonical_project);
        let overlaps_project = |candidate: &Path| -> bool {
            let resolved_cand = resolve_existing_or_lexical_path(candidate);
            canonical_project.starts_with(candidate)
                || candidate.starts_with(canonical_project)
                || resolved_project.starts_with(&resolved_cand)
                || resolved_cand.starts_with(&resolved_project)
        };

        for sys_dir in [
            "/usr", "/lib", "/lib64", "/bin", "/sbin", "/etc", "/proc", "/dev", "/sys",
        ] {
            let p = Path::new(sys_dir);
            if !overlaps_project(p) {
                builder.allow_read_dir(p);
            }
        }
        for dev_rw in ["/dev/null", "/dev/zero", "/dev/tty"] {
            let p = Path::new(dev_rw);
            if !overlaps_project(p) && (dev_rw == "/dev/null" || p.exists()) {
                builder.insert_entry(p.to_path_buf(), LANDLOCK_ACCESS_FS_RW_DEVICE_MASK, false);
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

        if !overlaps_project(sandbox_dir) {
            builder.allow_read_write_dir(sandbox_dir);
        }
        if !overlaps_project(gradle_home) {
            builder.allow_read_write_dir(gradle_home);
        }

        if !overlaps_project(Path::new("/tmp")) && !overlaps_project(Path::new("/var/tmp")) {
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

    fn set_test_file_mtime_offset_secs(path: &Path, secs_ago: u64) {
        let ts = std::time::SystemTime::now() - std::time::Duration::from_secs(secs_ago);
        let file = fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_modified(ts).unwrap();
    }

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

        // 5. On Linux with empty prober (bwrap absent), both --vm and --vm --vm-offline fail explicitly
        // instead of falling back to un-isolated gradlew in the raw checkout.
        let linux_vm_err = verify_task_inputs_vm_with(
            &use_vm_cfg,
            &EmptyProber,
            tc_root.path(),
            "linux",
            JdkArch::X64,
            |_| unreachable!(),
        )
        .unwrap_err()
        .to_string();
        assert!(
            linux_vm_err.contains("bwrap"),
            "unexpected missing bwrap error for --vm: {linux_vm_err}"
        );

        let linux_vm_offline_cfg = VerifyInputsConfig {
            use_vm: true,
            vm_offline: true,
            ..use_vm_cfg.clone()
        };
        let linux_vm_off_err = verify_task_inputs_vm_with(
            &linux_vm_offline_cfg,
            &EmptyProber,
            tc_root.path(),
            "linux",
            JdkArch::X64,
            |_| unreachable!(),
        )
        .unwrap_err()
        .to_string();
        assert!(
            linux_vm_off_err.contains("bwrap"),
            "unexpected missing bwrap error for --vm --vm-offline: {linux_vm_off_err}"
        );
    }

    #[test]
    fn t_gbn_01_linux_vm_and_vm_offline_require_bwrap_and_stage_allowlist() {
        use crate::snapshot::{CapabilityProber, ToolProbeStatus};

        struct BwrapProber;
        impl CapabilityProber for BwrapProber {
            fn probe_tool(&self, tool: &str) -> ToolProbeStatus {
                ToolProbeStatus {
                    name: tool.to_string(),
                    available: tool == "bwrap",
                    version: None,
                    path: (tool == "bwrap").then(|| "/usr/bin/bwrap".to_string()),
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

        let proj = tempfile::tempdir().unwrap();
        write_test_project(proj.path());
        fs::write(proj.path().join("src/main/resources/extra.txt"), "extra\n").unwrap();
        let canonical_proj = fs::canonicalize(proj.path()).unwrap();
        let tc_root = tempfile::tempdir().unwrap();

        // 1. Linux --vm runs under bwrap against staged sandbox (not raw checkout),
        // staging declared + extra_allowed_paths while omitting undeclared.txt.
        let vm_cfg = VerifyInputsConfig {
            project_dir: proj.path().to_path_buf(),
            task: ":processCustom".to_string(),
            use_vm: true,
            extra_allowed_paths: vec![PathBuf::from("src/main/resources/extra.txt")],
            ..Default::default()
        };
        let pass_report = verify_task_inputs_vm_with(
            &vm_cfg,
            &BwrapProber,
            tc_root.path(),
            "linux",
            JdkArch::X64,
            |cmd| {
                assert_eq!(cmd.program, "bwrap");
                let cwd = cmd.cwd.as_ref().expect("bwrap cwd must be set");
                assert_ne!(cwd, &canonical_proj);
                assert!(cwd.join("src/main/resources/declared.txt").is_file());
                assert!(cwd.join("src/main/resources/extra.txt").is_file());
                assert!(!cwd.join("src/main/resources/undeclared.txt").exists());
                let canon_proj_str = canonical_proj.to_str().unwrap();
                assert!(cmd
                    .args
                    .windows(2)
                    .any(|w| w == ["--tmpfs", canon_proj_str]));
                let canon_cwd = fs::canonicalize(cwd).unwrap();
                let canon_cwd_str = canon_cwd.to_str().unwrap();
                assert!(cmd
                    .args
                    .windows(3)
                    .any(|w| w == ["--bind", canon_cwd_str, canon_cwd_str]));
                assert!(cmd.args.contains(&":processCustom".to_string()));
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :processCustom\nBUILD SUCCESSFUL\n".to_string(),
                    stderr: String::new(),
                })
            },
        )
        .unwrap();
        assert!(pass_report.passed);
        assert_eq!(pass_report.sandbox_mode_used, SandboxMode::Bwrap);
        assert!(pass_report
            .symlinked_inputs
            .contains(&"src/main/resources/declared.txt".to_string()));
        assert!(pass_report
            .symlinked_inputs
            .contains(&"src/main/resources/extra.txt".to_string()));
        assert!(pass_report.vm_isolation_note.is_some());

        // Missing undeclared file reported from masked checkout path maps cleanly.
        let fail_report = verify_task_inputs_vm_with(
            &vm_cfg,
            &BwrapProber,
            tc_root.path(),
            "linux",
            JdkArch::X64,
            |_| {
                Ok(GradleInvocationOutput {
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: format!(
                        "NoSuchFileException: {}/src/main/resources/undeclared.txt",
                        canonical_proj.display()
                    ),
                })
            },
        )
        .unwrap();
        assert!(!fail_report.passed);
        assert_eq!(fail_report.missing_inputs.len(), 1);
        assert_eq!(
            fail_report.missing_inputs[0].missing_path,
            "src/main/resources/undeclared.txt"
        );

        // 2. Linux --vm --vm-offline wraps BOTH warmup and offline_isolated under bwrap
        // against the staged allowlist sandbox rather than the raw project directory.
        let vm_offline_cfg = VerifyInputsConfig {
            vm_offline: true,
            ..vm_cfg
        };
        let mut seen_phases = Vec::new();
        let offline_report = verify_task_inputs_vm_with(
            &vm_offline_cfg,
            &BwrapProber,
            tc_root.path(),
            "linux",
            JdkArch::X64,
            |cmd| {
                assert_eq!(cmd.program, "bwrap");
                let cwd = cmd.cwd.as_ref().expect("bwrap cwd must be set");
                assert_ne!(cwd, &canonical_proj);
                assert!(cwd.join("src/main/resources/declared.txt").is_file());
                assert!(!cwd.join("src/main/resources/undeclared.txt").exists());
                let canon_proj_str = canonical_proj.to_str().unwrap();
                assert!(cmd
                    .args
                    .windows(2)
                    .any(|w| w == ["--tmpfs", canon_proj_str]));

                if cmd.args.contains(&"--dry-run".to_string()) {
                    seen_phases.push("warmup");
                    Ok(GradleInvocationOutput {
                        exit_code: 0,
                        stdout: "warmed".to_string(),
                        stderr: String::new(),
                    })
                } else {
                    seen_phases.push("offline_isolated");
                    assert!(cmd.args.contains(&"unshare".to_string()));
                    assert!(cmd.args.contains(&"-rn".to_string()));
                    assert!(cmd.args.contains(&"--offline".to_string()));
                    Ok(GradleInvocationOutput {
                        exit_code: 0,
                        stdout: "> Task :processCustom\nBUILD SUCCESSFUL\n".to_string(),
                        stderr: String::new(),
                    })
                }
            },
        )
        .unwrap();
        assert_eq!(seen_phases, vec!["warmup", "offline_isolated"]);
        assert!(offline_report.passed);
        assert_eq!(offline_report.sandbox_mode_used, SandboxMode::Bwrap);
        assert!(offline_report.vm_isolation_note.is_some());
    }

    #[test]
    fn t_gbn_01_macos_vm_and_vm_offline_stage_allowlist_and_wrap_guest_isolation() {
        use crate::jdk_toolchain::{
            JdkManifest, JdkOs, JdkSpec, JdkVendor, JDK_MANIFEST_FILENAME,
        };
        use crate::snapshot::{CapabilityProber, ToolProbeStatus};

        struct LimaProber;
        impl CapabilityProber for LimaProber {
            fn probe_tool(&self, tool: &str) -> ToolProbeStatus {
                ToolProbeStatus {
                    name: tool.to_string(),
                    available: tool == "limactl",
                    version: None,
                    path: (tool == "limactl").then(|| "/opt/homebrew/bin/limactl".to_string()),
                    license: None,
                    note: None,
                }
            }

            fn list_lima_instances(&self) -> Vec<String> {
                vec!["rewind-criu".to_string()]
            }

            fn probe_cow_fs(&self, _path: &Path) -> bool {
                false
            }
        }

        let proj = tempfile::tempdir().unwrap();
        write_test_project(proj.path());
        let canonical_proj = fs::canonicalize(proj.path()).unwrap();

        let tc_root = tempfile::tempdir().unwrap();
        let spec = JdkSpec::new(JdkVendor::ZuluCrac, 21, JdkOs::Linux, JdkArch::Arm64);
        let cache_dir = tc_root.path().join(spec.cache_key());
        fs::create_dir_all(cache_dir.join("bin")).unwrap();
        fs::write(cache_dir.join("bin/java"), "#!/bin/sh\necho mock\n").unwrap();
        let jdk_manifest = JdkManifest {
            vendor: spec.vendor,
            version: spec.version,
            os: spec.os,
            arch: spec.arch,
            sha256: "0".repeat(64),
            source_url: "https://example.invalid/jdk.tar.gz".to_string(),
            fetched_at_utc: "2026-01-01T00:00:00Z".to_string(),
        };
        fs::write(
            cache_dir.join(JDK_MANIFEST_FILENAME),
            serde_json::to_string_pretty(&jdk_manifest).unwrap(),
        )
        .unwrap();

        let vm_cfg = VerifyInputsConfig {
            project_dir: proj.path().to_path_buf(),
            task: ":processCustom".to_string(),
            use_vm: true,
            ..Default::default()
        };

        // 1. macOS --vm stages sandbox_dir (not raw checkout) and wraps guest command
        // with allowlist isolation listing declared/scaffolding paths only.
        let fail_report = verify_task_inputs_vm_with(
            &vm_cfg,
            &LimaProber,
            tc_root.path(),
            "macos",
            JdkArch::Arm64,
            |cmd| {
                assert_eq!(cmd.program, "limactl");
                let cwd = cmd.cwd.as_ref().expect("limactl cwd must be set");
                assert_ne!(cwd, &canonical_proj);
                assert!(cwd.join("src/main/resources/declared.txt").is_file());
                assert!(!cwd.join("src/main/resources/undeclared.txt").exists());
                assert!(cmd.args.contains(&"sh".to_string()));
                assert!(cmd
                    .args
                    .iter()
                    .any(|a| a.contains("REWIND_VM_ALLOWLIST_UNAVAILABLE")));
                assert!(cmd
                    .args
                    .contains(&"src/main/resources/declared.txt".to_string()));
                assert!(!cmd
                    .args
                    .contains(&"src/main/resources/undeclared.txt".to_string()));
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
        assert!(!fail_report.passed);
        assert_eq!(fail_report.missing_inputs.len(), 1);
        assert_eq!(
            fail_report.missing_inputs[0].missing_path,
            "src/main/resources/undeclared.txt"
        );

        // If guest reports allowlist isolation unavailable, fail explicitly instead of claiming isolation.
        let guest_unavail_err = verify_task_inputs_vm_with(
            &vm_cfg,
            &LimaProber,
            tc_root.path(),
            "macos",
            JdkArch::Arm64,
            |_| {
                Ok(GradleInvocationOutput {
                    exit_code: 125,
                    stdout: String::new(),
                    stderr: "REWIND_VM_ALLOWLIST_UNAVAILABLE: guest VM lacks bwrap or unshare -rm"
                        .to_string(),
                })
            },
        )
        .unwrap_err()
        .to_string();
        assert!(
            guest_unavail_err.contains("allowlist isolation unavailable"),
            "unexpected guest isolation error: {guest_unavail_err}"
        );

        // 2. macOS --vm --vm-offline stages allowlist sandbox and wraps BOTH warmup and offline phases.
        let vm_offline_cfg = VerifyInputsConfig {
            vm_offline: true,
            ..vm_cfg
        };
        let mut phases = Vec::new();
        let offline_report = verify_task_inputs_vm_with(
            &vm_offline_cfg,
            &LimaProber,
            tc_root.path(),
            "macos",
            JdkArch::Arm64,
            |cmd| {
                assert_eq!(cmd.program, "limactl");
                let cwd = cmd.cwd.as_ref().expect("limactl cwd must be set");
                assert_ne!(cwd, &canonical_proj);
                assert!(cwd.join("src/main/resources/declared.txt").is_file());
                assert!(!cwd.join("src/main/resources/undeclared.txt").exists());
                assert!(cmd
                    .args
                    .contains(&"src/main/resources/declared.txt".to_string()));
                assert!(!cmd
                    .args
                    .contains(&"src/main/resources/undeclared.txt".to_string()));
                if cmd.args.contains(&"--dry-run".to_string()) {
                    phases.push("warmup");
                    Ok(GradleInvocationOutput {
                        exit_code: 0,
                        stdout: "warmed".to_string(),
                        stderr: String::new(),
                    })
                } else {
                    phases.push("offline_isolated");
                    assert!(cmd.args.contains(&"unshare".to_string()));
                    assert!(cmd.args.contains(&"-rn".to_string()));
                    assert!(cmd.args.contains(&"--offline".to_string()));
                    Ok(GradleInvocationOutput {
                        exit_code: 0,
                        stdout: "> Task :processCustom\nBUILD SUCCESSFUL\n".to_string(),
                        stderr: String::new(),
                    })
                }
            },
        )
        .unwrap();
        assert_eq!(phases, vec!["warmup", "offline_isolated"]);
        assert!(offline_report.passed);
        assert!(offline_report.vm_isolation_note.is_some());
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
        let mut entries = BTreeMap::new();
        populate_scaffolding_copies(tmp.path(), out.path(), &mut paths, &mut BTreeSet::new(), &mut entries)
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
        let mut entries = BTreeMap::new();
        populate_scaffolding_copies(tmp.path(), out.path(), &mut paths, &mut BTreeSet::new(), &mut entries)
            .unwrap();
        assert_eq!(paths.len(), 3);
        assert!(!paths.contains("buildSrc/build/stale"));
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
        let allowlisted = BTreeMap::from([(
            PathBuf::from("/proj/src/main/resources/declared.txt"),
            AllowlistEntryKind::RegularFile,
        )]);
        let undeclared = find_undeclared_traced_reads(&events, project, &allowlisted).unwrap();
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
    fn trace_ring_reader_handles_open_rdwr_unresolved_dirfd_and_sink_error_flags() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&build_trace_header(
            0,
            TRACE_HDR_FLAG_INCOMPLETE | TRACE_HDR_FLAG_SINK_ERROR,
            4,
            0,
            4,
        ));
        buf.extend_from_slice(&build_trace_slot(
            TraceOpcode::OpenRdwr as u8,
            TRACE_FLAG_COMMITTED,
            303,
            1,
            b"/proj/src/rw.dat",
        ));
        buf.extend_from_slice(&build_trace_slot(
            TraceOpcode::OpenWrite as u8,
            TRACE_FLAG_COMMITTED,
            303,
            2,
            b"/proj/src/write_only.dat",
        ));
        buf.extend_from_slice(&build_trace_slot(
            TraceOpcode::Open as u8,
            TRACE_FLAG_COMMITTED,
            303,
            3,
            b"<unresolved-dirfd:9>/secret.txt",
        ));

        let (hdr, events) = TraceRingReader::decode_bytes(&buf).unwrap();
        assert!(hdr.is_incomplete());
        assert!(hdr.has_sink_error());
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].opcode, TraceOpcode::OpenRdwr);
        assert!(events[0].opcode.is_read_access());
        assert!(events[0].opcode.is_write_access());
        assert!(!events[1].opcode.is_read_access());
        assert!(events[1].opcode.is_write_access());

        let project = Path::new("/proj");
        let analysis = analyze_traced_reads(&events, project, &BTreeMap::new());
        assert!(analysis.incomplete);
        assert_eq!(analysis.undeclared_reads, vec!["src/rw.dat".to_string()]);
        assert_eq!(
            analysis.unresolved_reads,
            vec!["<unresolved-dirfd:9>/secret.txt".to_string()]
        );
        let unresolved_err =
            find_undeclared_traced_reads(&events, project, &BTreeMap::new()).unwrap_err();
        assert!(
            unresolved_err.to_string().contains("incomplete")
                && unresolved_err.to_string().contains("unresolved read event"),
            "{unresolved_err}"
        );

        let dir = tempfile::tempdir().unwrap();
        let bad_trace = dir.path().join("err.rwtr");
        fs::write(&bad_trace, &buf).unwrap();
        let err = TraceRingReader::read_file(&bad_trace).unwrap_err();
        assert!(err.to_string().contains("incomplete/sink_error"), "{err}");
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
                resolved_path: None,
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
                resolved_path: None,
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
            if line.starts_with("(deny") || line.starts_with("(allow file-read") || line.starts_with("(allow file-write") {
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

            let err = stage_private_copy(
                &proj.path().join("src/main/resources/declared.txt"),
                sandbox.path(),
                &canon_sandbox,
                Path::new("escape_dir/nested/link.txt"),
                false,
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
                    "inputDirs": ["build/generated"]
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
                    "inputDirs": ["build/generated"]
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

    #[test]
    fn trace_ring_reader_rejects_misaligned_linear_file_and_oversized_slot_count() {
        // 1. Misaligned linear trace file lengths (e.g., header + 1 byte, header + slot + 17 bytes) must fail.
        let mut misaligned_hdr = build_trace_header(0, 0, 1, 0, 1).to_vec();
        misaligned_hdr.push(0xAA);
        let err = TraceRingReader::decode_bytes(&misaligned_hdr).unwrap_err();
        assert!(err.to_string().contains("misaligned"), "{err}");

        let mut misaligned_slot = Vec::new();
        misaligned_slot.extend_from_slice(&build_trace_header(0, 0, 1, 0, 1));
        misaligned_slot.extend_from_slice(&build_trace_slot(
            TraceOpcode::Open as u8,
            TRACE_FLAG_COMMITTED,
            42,
            1,
            b"/proj/a.txt",
        ));
        misaligned_slot.extend_from_slice(&[0u8; 17]);
        let dir = tempfile::tempdir().unwrap();
        let bad_file = dir.path().join("misaligned.rwtr");
        fs::write(&bad_file, &misaligned_slot).unwrap();
        let err_file = TraceRingReader::read_file(&bad_file).unwrap_err();
        assert!(err_file.to_string().contains("misaligned"), "{err_file}");

        // 2. Shared slot cap: TRACE_RING_MAX_SLOTS (524_288) fits within 64 MiB and parses cleanly,
        //    while anything above TRACE_RING_MAX_SLOTS (e.g. 1_048_576) is rejected in parse_header & decode_bytes.
        let max_hdr_bytes = build_trace_header(TRACE_RING_MAX_SLOTS, 0, 0, 0, 0);
        let parsed_max = TraceRingReader::parse_header(&max_hdr_bytes).unwrap();
        assert_eq!(parsed_max.slot_count, TRACE_RING_MAX_SLOTS);
        assert!(
            TRACE_RING_HEADER_SIZE + (TRACE_RING_MAX_SLOTS as usize) * TRACE_RING_SLOT_SIZE
                <= TRACE_RING_MAX_SHM_BYTES
        );

        let over_cap_hdr = build_trace_header(TRACE_RING_MAX_SLOTS * 2, 0, 0, 0, 0);
        let err_hdr = TraceRingReader::parse_header(&over_cap_hdr).unwrap_err();
        assert!(err_hdr.to_string().contains("exceeds max"), "{err_hdr}");
        let err_dec = TraceRingReader::decode_bytes(&over_cap_hdr).unwrap_err();
        assert!(err_dec.to_string().contains("exceeds max"), "{err_dec}");
    }

    #[test]
    fn trace_ring_reader_marks_unfinished_more_chains_truncated_and_incomplete() {
        // Case A: Starter with MORE at EOF (no terminating CONT slot).
        let mut eof_more = Vec::new();
        eof_more.extend_from_slice(&build_trace_header(0, 0, 2, 0, 2));
        eof_more.extend_from_slice(&build_trace_slot(
            TraceOpcode::Open as u8,
            TRACE_FLAG_COMMITTED | TRACE_FLAG_MORE,
            77,
            10,
            b"/proj/very/long/partial/",
        ));
        eof_more.extend_from_slice(&build_trace_slot(
            TRACE_OP_CONT,
            TRACE_FLAG_COMMITTED | TRACE_FLAG_MORE,
            77,
            10,
            b"still_unfinished_",
        ));

        let (hdr_a, events_a) = TraceRingReader::decode_bytes(&eof_more).unwrap();
        assert!(hdr_a.is_incomplete(), "unfinished MORE must mark header incomplete");
        assert_eq!(events_a.len(), 1);
        assert!(events_a[0].truncated, "unfinished MORE event must be marked truncated");
        assert_eq!(events_a[0].path, "/proj/very/long/partial/still_unfinished_");

        let dir = tempfile::tempdir().unwrap();
        let file_a = dir.path().join("unfinished_eof.rwtr");
        fs::write(&file_a, &eof_more).unwrap();
        let err_a = TraceRingReader::read_file(&file_a).unwrap_err();
        assert!(err_a.to_string().contains("incomplete"), "{err_a}");

        // Case B: Unfinished MORE preempted mid-chain by a new non-CONT event for same (pid, event_id).
        let mut preempt_more = Vec::new();
        preempt_more.extend_from_slice(&build_trace_header(0, 0, 2, 0, 2));
        preempt_more.extend_from_slice(&build_trace_slot(
            TraceOpcode::Open as u8,
            TRACE_FLAG_COMMITTED | TRACE_FLAG_MORE,
            88,
            5,
            b"/proj/partial_part/",
        ));
        preempt_more.extend_from_slice(&build_trace_slot(
            TraceOpcode::Stat as u8,
            TRACE_FLAG_COMMITTED,
            88,
            5,
            b"/proj/complete.txt",
        ));

        let (hdr_b, events_b) = TraceRingReader::decode_bytes(&preempt_more).unwrap();
        assert!(hdr_b.is_incomplete());
        assert_eq!(events_b.len(), 2);
        assert!(events_b[0].truncated);
        assert_eq!(events_b[0].path, "/proj/partial_part/");
        assert!(!events_b[1].truncated);
        assert_eq!(events_b[1].path, "/proj/complete.txt");

        let file_b = dir.path().join("unfinished_preempt.rwtr");
        fs::write(&file_b, &preempt_more).unwrap();
        let err_b = TraceRingReader::read_file(&file_b).unwrap_err();
        assert!(err_b.to_string().contains("incomplete"), "{err_b}");

        // Case C: <unresolved-cwd>/... tag is preserved by TraceRingReader, collected in
        // TracedReadAnalysis::unresolved_reads, and rejected with an incomplete-evidence error.
        let mut cwd_tag = Vec::new();
        cwd_tag.extend_from_slice(&build_trace_header(0, 0, 2, 0, 2));
        cwd_tag.extend_from_slice(&build_trace_slot(
            TraceOpcode::Open as u8,
            TRACE_FLAG_COMMITTED,
            99,
            1,
            b"<unresolved-cwd>/secret.txt",
        ));
        cwd_tag.extend_from_slice(&build_trace_slot(
            TraceOpcode::Open as u8,
            TRACE_FLAG_COMMITTED,
            99,
            2,
            b"/proj/src/real_read.txt",
        ));
        let (hdr_c, events_c) = TraceRingReader::decode_bytes(&cwd_tag).unwrap();
        assert!(!hdr_c.is_incomplete());
        assert_eq!(events_c[0].path, "<unresolved-cwd>/secret.txt");
        let analysis_c = analyze_traced_reads(&events_c, Path::new("/proj"), &BTreeMap::new());
        assert!(analysis_c.incomplete);
        assert_eq!(
            analysis_c.unresolved_reads,
            vec!["<unresolved-cwd>/secret.txt".to_string()]
        );
        assert_eq!(
            analysis_c.undeclared_reads,
            vec!["src/real_read.txt".to_string()]
        );
        let err_c =
            find_undeclared_traced_reads(&events_c, Path::new("/proj"), &BTreeMap::new())
                .unwrap_err();
        assert!(
            err_c.to_string().contains("incomplete")
                && err_c.to_string().contains("unresolved read event")
                && err_c.to_string().contains("<unresolved-cwd>/secret.txt"),
            "{err_c}"
        );

        // Unresolved write-only event must not trigger incomplete read verification evidence.
        let unresolved_write_only = vec![TraceEvent {
            opcode: TraceOpcode::OpenWrite,
            pid: 99,
            event_id: 3,
            path: "<unresolved-cwd>/out.txt".to_string(),
            resolved_path: None,
            truncated: false,
        }];
        let ok_write = find_undeclared_traced_reads(
            &unresolved_write_only,
            Path::new("/proj"),
            &BTreeMap::new(),
        )
        .unwrap();
        assert!(ok_write.is_empty());
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn trace_ring_reader_shm_fstats_undersized_and_rejects_oversized_and_unfinished_more() {
        use std::ffi::{c_char, c_int, c_void, CString};

        const O_RDWR: c_int = 0x2;
        #[cfg(target_os = "macos")]
        const O_CREAT: c_int = 0x200;
        #[cfg(target_os = "macos")]
        const O_EXCL: c_int = 0x800;
        #[cfg(target_os = "linux")]
        const O_CREAT: c_int = 0x40;
        #[cfg(target_os = "linux")]
        const O_EXCL: c_int = 0x80;

        const PROT_RW: c_int = 3;
        const MAP_SHARED: c_int = 1;
        const MAP_FAILED: *mut c_void = usize::MAX as *mut c_void;

        extern "C" {
            fn shm_open(name: *const c_char, oflag: c_int, ...) -> c_int;
            fn shm_unlink(name: *const c_char) -> c_int;
            fn ftruncate(fd: c_int, length: i64) -> c_int;
            fn mmap(
                addr: *mut c_void,
                len: usize,
                prot: c_int,
                flags: c_int,
                fd: c_int,
                offset: i64,
            ) -> *mut c_void;
            fn munmap(addr: *mut c_void, len: usize) -> c_int;
            fn close(fd: c_int) -> c_int;
        }

        struct ShmGuard(CString);
        impl Drop for ShmGuard {
            fn drop(&mut self) {
                unsafe {
                    shm_unlink(self.0.as_ptr());
                }
            }
        }

        let create_shm = |tag: &str, size: usize, payload: &[u8]| -> (String, ShmGuard) {
            let name = format!("/rw_t_{}_{}", std::process::id(), tag);
            assert!(name.len() < 31, "macOS SHM name too long: {name}");
            let cname = CString::new(name.as_str()).unwrap();
            unsafe {
                shm_unlink(cname.as_ptr());
                let fd = shm_open(cname.as_ptr(), O_RDWR | O_CREAT | O_EXCL, 0o600 as c_int);
                assert!(fd >= 0, "shm_open({name}) failed: {}", std::io::Error::last_os_error());
                if size > 0 {
                    assert_eq!(ftruncate(fd, size as i64), 0);
                }
                if !payload.is_empty() && size > 0 {
                    let map_len = size.max(payload.len());
                    let ptr = mmap(std::ptr::null_mut(), map_len, PROT_RW, MAP_SHARED, fd, 0);
                    assert_ne!(ptr, MAP_FAILED, "mmap failed: {}", std::io::Error::last_os_error());
                    std::ptr::copy_nonoverlapping(payload.as_ptr(), ptr as *mut u8, payload.len().min(size));
                    munmap(ptr, map_len);
                }
                close(fd);
            }
            (name, ShmGuard(cname))
        };

        // 1. Undersized for header (0 bytes before ftruncate < 64) -> rejected before header mmap (no SIGBUS).
        let (name_small_hdr, _g1) = create_shm("h", 0, &[]);
        let err1 = TraceRingReader::read_shm(&name_small_hdr).unwrap_err();
        assert!(err1.to_string().contains("too small for header"), "{err1}");

        // 2. Undersized for full ring (64..=64KiB backed while header claims 4096 slots = 262208 bytes) -> rejected before full mmap.
        //    (4096 slots > 64 KiB handles page-size rounding on 4K/16K/64K kernels like macOS arm64.)
        let hdr_4096 = build_trace_header(4096, 0, 0, 0, 0);
        let (name_small_ring, _g2) = create_shm("r", 128, &hdr_4096);
        let err2 = TraceRingReader::read_shm(&name_small_ring).unwrap_err();
        assert!(err2.to_string().contains("truncated"), "{err2}");

        // 3. Header claiming > TRACE_RING_MAX_SLOTS -> rejected cleanly.
        let hdr_over = build_trace_header(TRACE_RING_MAX_SLOTS * 2, 0, 0, 0, 0);
        let (name_over, _g3) = create_shm("o", 64, &hdr_over);
        let err3 = TraceRingReader::read_shm(&name_over).unwrap_err();
        assert!(err3.to_string().contains("exceeds max"), "{err3}");

        // 4. Validly sized SHM ring with unfinished MORE continuation chain -> rejected as incomplete.
        let mut ring_unfinished = vec![0u8; TRACE_RING_HEADER_SIZE + 64 * TRACE_RING_SLOT_SIZE];
        ring_unfinished[0..64].copy_from_slice(&build_trace_header(64, 0, 1, 0, 1));
        ring_unfinished[64..128].copy_from_slice(&build_trace_slot(
            TraceOpcode::Open as u8,
            TRACE_FLAG_COMMITTED | TRACE_FLAG_MORE,
            12,
            0,
            b"/proj/truncated_shm_prefix/",
        ));
        let (name_inc, _g4) = create_shm("i", ring_unfinished.len(), &ring_unfinished);
        let err4 = TraceRingReader::read_shm(&name_inc).unwrap_err();
        assert!(err4.to_string().contains("incomplete"), "{err4}");

        // 5. Validly sized SHM ring with complete event -> succeeds.
        let mut ring_ok = vec![0u8; TRACE_RING_HEADER_SIZE + 64 * TRACE_RING_SLOT_SIZE];
        ring_ok[0..64].copy_from_slice(&build_trace_header(64, 0, 1, 0, 1));
        ring_ok[64..128].copy_from_slice(&build_trace_slot(
            TraceOpcode::Open as u8,
            TRACE_FLAG_COMMITTED,
            12,
            0,
            b"/proj/shm_ok.txt",
        ));
        let (name_ok, _g5) = create_shm("ok", ring_ok.len(), &ring_ok);
        let events = TraceRingReader::read_shm(&name_ok).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].path, "/proj/shm_ok.txt");

        // 6. K-GBN-06: SHM ring with dropped > 0 must be rejected.
        let mut ring_dropped = ring_ok.clone();
        ring_dropped[0..64].copy_from_slice(&build_trace_header(64, 0, 1, 3, 1));
        let (name_drop, _g6) = create_shm("drop", ring_dropped.len(), &ring_dropped);
        let err6 = TraceRingReader::read_shm(&name_drop).unwrap_err();
        assert!(err6.to_string().contains("dropped"), "{err6}");

        // 7. K-GBN-06: SHM ring with head > slot_count wraparound must be rejected by read_shm()
        //    (while low-level decode_bytes keeps rolling-window support).
        let mut ring_wrap = vec![0u8; TRACE_RING_HEADER_SIZE + 64 * TRACE_RING_SLOT_SIZE];
        ring_wrap[0..64].copy_from_slice(&build_trace_header(64, 0, 65, 0, 65));
        for idx in 0..64usize {
            let off = TRACE_RING_HEADER_SIZE + idx * TRACE_RING_SLOT_SIZE;
            ring_wrap[off..off + TRACE_RING_SLOT_SIZE].copy_from_slice(&build_trace_slot(
                TraceOpcode::Open as u8,
                TRACE_FLAG_COMMITTED,
                12,
                idx as u64,
                b"/proj/w.txt",
            ));
        }
        let (wrap_hdr, wrap_events) = TraceRingReader::decode_bytes(&ring_wrap).unwrap();
        assert_eq!(wrap_hdr.head, 65);
        assert_eq!(wrap_events.len(), 64);
        let (name_wrap, _g7) = create_shm("wrap", ring_wrap.len(), &ring_wrap);
        let err7 = TraceRingReader::read_shm(&name_wrap).unwrap_err();
        assert!(err7.to_string().contains("wrapped around"), "{err7}");

        // 8. K-GBN-06: SHM ring with incomplete slot reservation (IN_PROGRESS / uncommitted / written < head) must be rejected.
        let mut ring_inprog = vec![0u8; TRACE_RING_HEADER_SIZE + 64 * TRACE_RING_SLOT_SIZE];
        ring_inprog[0..64].copy_from_slice(&build_trace_header(64, 0, 1, 0, 1));
        ring_inprog[64..128].copy_from_slice(&build_trace_slot(
            TraceOpcode::Open as u8,
            TRACE_FLAG_IN_PROGRESS,
            12,
            0,
            b"/proj/inflight.txt",
        ));
        let (name_inprog, _g8) = create_shm("prog", ring_inprog.len(), &ring_inprog);
        let err8 = TraceRingReader::read_shm(&name_inprog).unwrap_err();
        assert!(err8.to_string().contains("incomplete slot reservation"), "{err8}");

        let mut ring_written_mismatch = ring_ok.clone();
        ring_written_mismatch[0..64].copy_from_slice(&build_trace_header(64, 0, 1, 0, 0));
        let (name_wm, _g9) = create_shm("wm", ring_written_mismatch.len(), &ring_written_mismatch);
        let err9 = TraceRingReader::read_shm(&name_wm).unwrap_err();
        assert!(err9.to_string().contains("incomplete slot reservations"), "{err9}");
    }

    #[test]
    fn traced_read_verification_rejects_incomplete_header_traversal_bypass_and_truncated_reads() {
        // 1. K-GBN-04: TRACE_HDR_FLAG_INCOMPLETE alone (without SINK_ERROR) is rejected by read_file and siblings.
        let dir = tempfile::tempdir().unwrap();
        let trace_base = dir.path().join("trace.rwtr");
        let mut inc_file = Vec::new();
        inc_file.extend_from_slice(&build_trace_header(
            0,
            TRACE_HDR_FLAG_INCOMPLETE,
            1,
            0,
            1,
        ));
        inc_file.extend_from_slice(&build_trace_slot(
            TraceOpcode::Open as u8,
            TRACE_FLAG_COMMITTED,
            44,
            1,
            b"/proj/before_close.txt",
        ));
        let sibling_path = dir.path().join("trace.rwtr.44");
        fs::write(&sibling_path, &inc_file).unwrap();
        let err_single = TraceRingReader::read_file(&sibling_path).unwrap_err();
        assert!(err_single.to_string().contains("incomplete"), "{err_single}");
        let err_sib = TraceRingReader::read_file_and_pid_siblings(&trace_base).unwrap_err();
        assert!(err_sib.to_string().contains("incomplete"), "{err_sib}");

        // 2. K-GBN-05: Lexical and canonical '..' path traversal cannot bypass project/build/allowlist checks.
        let fake_proj = Path::new("/proj");
        let fake_allow = BTreeMap::from([(
            PathBuf::from("/proj/declared"),
            AllowlistEntryKind::Directory,
        )]);
        let traversal_events = vec![
            TraceEvent {
                opcode: TraceOpcode::Open,
                pid: 1,
                event_id: 1,
                path: "/proj/build/../secret_from_build.txt".to_string(),
                resolved_path: None,
                truncated: false,
            },
            TraceEvent {
                opcode: TraceOpcode::Fopen,
                pid: 1,
                event_id: 2,
                path: "/proj/declared/../secret_from_declared.txt".to_string(),
                resolved_path: None,
                truncated: false,
            },
            TraceEvent {
                opcode: TraceOpcode::Stat,
                pid: 1,
                event_id: 3,
                path: "build/../rel_secret.txt".to_string(),
                resolved_path: None,
                truncated: false,
            },
            TraceEvent {
                opcode: TraceOpcode::Open,
                pid: 1,
                event_id: 4,
                path: "/proj/declared/sub/../allowed.txt".to_string(),
                resolved_path: None,
                truncated: false,
            },
            TraceEvent {
                opcode: TraceOpcode::Open,
                pid: 1,
                event_id: 5,
                path: "/proj/../outside_secret.txt".to_string(),
                resolved_path: None,
                truncated: false,
            },
            TraceEvent {
                opcode: TraceOpcode::Open,
                pid: 1,
                event_id: 6,
                path: "/proj/build/real_build_artifact.class".to_string(),
                resolved_path: None,
                truncated: false,
            },
        ];
        let undeclared_fake =
            find_undeclared_traced_reads(&traversal_events, fake_proj, &fake_allow).unwrap();
        assert_eq!(
            undeclared_fake,
            vec![
                "rel_secret.txt".to_string(),
                "secret_from_build.txt".to_string(),
                "secret_from_declared.txt".to_string(),
            ]
        );

        // Real-filesystem canonicalization + nearest-ancestor fallback test (handles macOS /var -> /private/var & symlinks).
        let real_tmp = tempfile::tempdir().unwrap();
        let real_proj = real_tmp.path().join("project");
        fs::create_dir_all(real_proj.join("declared_dir")).unwrap();
        fs::create_dir_all(real_proj.join("build")).unwrap();
        fs::write(real_proj.join("declared_dir/ok.txt"), "ok").unwrap();
        fs::write(real_proj.join("secret.txt"), "secret").unwrap();
        let real_allow = BTreeMap::from([(
            real_proj.join("declared_dir"),
            AllowlistEntryKind::Directory,
        )]);
        let real_events = vec![
            TraceEvent {
                opcode: TraceOpcode::Open,
                pid: 2,
                event_id: 1,
                path: real_proj
                    .join("declared_dir/../secret.txt")
                    .to_string_lossy()
                    .into_owned(),
                resolved_path: None,
                truncated: false,
            },
            TraceEvent {
                opcode: TraceOpcode::Stat,
                pid: 2,
                event_id: 2,
                path: real_proj
                    .join("build/missing_dir/../../secret_nonexistent.txt")
                    .to_string_lossy()
                    .into_owned(),
                resolved_path: None,
                truncated: false,
            },
            TraceEvent {
                opcode: TraceOpcode::Open,
                pid: 2,
                event_id: 3,
                path: real_proj
                    .join("declared_dir/ok.txt")
                    .to_string_lossy()
                    .into_owned(),
                resolved_path: None,
                truncated: false,
            },
        ];
        let undeclared_real =
            find_undeclared_traced_reads(&real_events, &real_proj, &real_allow).unwrap();
        assert_eq!(
            undeclared_real,
            vec![
                "secret.txt".to_string(),
                "secret_nonexistent.txt".to_string(),
            ]
        );

        // 3. K-GBN-08: Truncated read events must be treated as incomplete verification evidence,
        //    while truncated write events do not invalidate read verification.
        let truncated_write_only = vec![TraceEvent {
            opcode: TraceOpcode::OpenWrite,
            pid: 3,
            event_id: 1,
            path: "/proj/very_long_output_path".to_string(),
            resolved_path: None,
            truncated: true,
        }];
        let ok_after_write =
            find_undeclared_traced_reads(&truncated_write_only, fake_proj, &fake_allow).unwrap();
        assert!(ok_after_write.is_empty());

        let truncated_read_events = vec![
            TraceEvent {
                opcode: TraceOpcode::Open,
                pid: 3,
                event_id: 2,
                path: format!("/proj/declared/{}", "x".repeat(1000)),
                resolved_path: None,
                truncated: true,
            },
            TraceEvent {
                opcode: TraceOpcode::Open,
                pid: 3,
                event_id: 3,
                path: "/proj/normal_undeclared.txt".to_string(),
                resolved_path: None,
                truncated: false,
            },
        ];
        let analysis = analyze_traced_reads(&truncated_read_events, fake_proj, &fake_allow);
        assert!(analysis.incomplete);
        assert_eq!(analysis.truncated_reads.len(), 1);
        assert_eq!(
            analysis.undeclared_reads,
            vec!["normal_undeclared.txt".to_string()]
        );
        let err_trunc =
            find_undeclared_traced_reads(&truncated_read_events, fake_proj, &fake_allow)
                .unwrap_err();
        assert!(
            err_trunc.to_string().contains("truncated read event"),
            "{err_trunc}"
        );
    }

    #[test]
    fn trace_ring_reader_rejects_damaged_or_empty_rewind_trace_pid_bin_in_dir() {
        let dir = tempfile::tempdir().unwrap();
        let mut good_file = Vec::new();
        good_file.extend_from_slice(&build_trace_header(0, 0, 1, 0, 1));
        good_file.extend_from_slice(&build_trace_slot(
            TraceOpcode::Open as u8,
            TRACE_FLAG_COMMITTED,
            101,
            1,
            b"/proj/good.txt",
        ));
        fs::write(dir.path().join("rewind-trace.101.bin"), &good_file).unwrap();
        // Unrelated files (even with .bin suffix that does not match rewind-trace.<pid>.bin) are ignored.
        fs::write(dir.path().join("notes.txt"), b"unrelated").unwrap();
        fs::write(dir.path().join("rewind-trace.notapid.bin"), b"").unwrap();

        let ok_events = TraceRingReader::read_file_and_pid_siblings(dir.path()).unwrap();
        assert_eq!(ok_events.len(), 1);
        assert_eq!(ok_events[0].path, "/proj/good.txt");

        // 0-byte rewind-trace.<pid>.bin must propagate an error instead of being silently ignored.
        let empty_pid_bin = dir.path().join("rewind-trace.202.bin");
        fs::write(&empty_pid_bin, b"").unwrap();
        let err_empty = TraceRingReader::read_file_and_pid_siblings(dir.path()).unwrap_err();
        assert!(err_empty.to_string().contains("truncated"), "{err_empty}");
        fs::remove_file(&empty_pid_bin).unwrap();

        // Truncated non-empty rewind-trace.<pid>.bin must propagate an error.
        let truncated_pid_bin = dir.path().join("rewind-trace.250.bin");
        fs::write(&truncated_pid_bin, b"RWTR0001_SHORT").unwrap();
        let err_short = TraceRingReader::read_file_and_pid_siblings(dir.path()).unwrap_err();
        assert!(err_short.to_string().contains("truncated"), "{err_short}");
        fs::remove_file(&truncated_pid_bin).unwrap();

        // Damaged-magic (64-byte) rewind-trace.<pid>.bin must also propagate an error.
        let bad_magic_pid_bin = dir.path().join("rewind-trace.303.bin");
        let mut bad_magic = vec![0u8; TRACE_RING_HEADER_SIZE];
        bad_magic[..8].copy_from_slice(b"BADMAGIC");
        fs::write(&bad_magic_pid_bin, &bad_magic).unwrap();
        let err_magic = TraceRingReader::read_file_and_pid_siblings(dir.path()).unwrap_err();
        assert!(
            err_magic.to_string().contains("invalid trace ring magic"),
            "{err_magic}"
        );
        fs::remove_file(&bad_magic_pid_bin).unwrap();

        // Incomplete-flag rewind-trace.<pid>.bin must propagate an error as well.
        let mut inc_file = Vec::new();
        inc_file.extend_from_slice(&build_trace_header(0, TRACE_HDR_FLAG_INCOMPLETE, 1, 0, 1));
        inc_file.extend_from_slice(&build_trace_slot(
            TraceOpcode::Open as u8,
            TRACE_FLAG_COMMITTED,
            404,
            1,
            b"/proj/partial.txt",
        ));
        fs::write(dir.path().join("rewind-trace.404.bin"), &inc_file).unwrap();
        let err_inc = TraceRingReader::read_file_and_pid_siblings(dir.path()).unwrap_err();
        assert!(err_inc.to_string().contains("incomplete"), "{err_inc}");
    }

    #[test]
    fn trace_ring_reader_rejects_and_distinguishes_non_utf8_paths() {
        // 1. Valid multi-byte UTF-8 character split across a 48-byte slot boundary must reassemble cleanly.
        let mut split_utf8_path = b"/proj/".to_vec();
        split_utf8_path.extend_from_slice(&vec![b'a'; 41]); // 6 + 41 = 47 bytes
        split_utf8_path.extend_from_slice("🦀.txt".as_bytes()); // 4-byte UTF-8 char straddles byte 48!
        assert_eq!(split_utf8_path.len(), 55);

        let mut split_buf = Vec::new();
        split_buf.extend_from_slice(&build_trace_header(0, 0, 2, 0, 2));
        split_buf.extend_from_slice(&build_trace_slot(
            TraceOpcode::Open as u8,
            TRACE_FLAG_COMMITTED | TRACE_FLAG_MORE,
            10,
            1,
            &split_utf8_path[..48],
        ));
        split_buf.extend_from_slice(&build_trace_slot(
            TRACE_OP_CONT,
            TRACE_FLAG_COMMITTED,
            10,
            1,
            &split_utf8_path[48..],
        ));
        let (split_hdr, split_events) = TraceRingReader::decode_bytes(&split_buf).unwrap();
        assert!(!split_hdr.is_incomplete());
        assert_eq!(split_events.len(), 1);
        assert_eq!(split_events[0].path, String::from_utf8(split_utf8_path).unwrap());

        // 2. Distinct invalid UTF-8 filenames (single-slot and multi-slot) must mark trace incomplete
        //    and never silently collapse to U+FFFD.
        let mut non_utf8_buf = Vec::new();
        non_utf8_buf.extend_from_slice(&build_trace_header(0, 0, 4, 0, 4));
        non_utf8_buf.extend_from_slice(&build_trace_slot(
            TraceOpcode::Open as u8,
            TRACE_FLAG_COMMITTED,
            11,
            1,
            b"/proj/file_\xfe.txt",
        ));
        non_utf8_buf.extend_from_slice(&build_trace_slot(
            TraceOpcode::Open as u8,
            TRACE_FLAG_COMMITTED,
            11,
            2,
            b"/proj/file_\xff.txt",
        ));
        let mut long_non_utf8 = vec![b'/'; 1];
        long_non_utf8.extend_from_slice(b"proj/");
        long_non_utf8.extend_from_slice(&vec![b'x'; 45]);
        long_non_utf8.push(0xff);
        non_utf8_buf.extend_from_slice(&build_trace_slot(
            TraceOpcode::Stat as u8,
            TRACE_FLAG_COMMITTED | TRACE_FLAG_MORE,
            11,
            3,
            &long_non_utf8[..48],
        ));
        non_utf8_buf.extend_from_slice(&build_trace_slot(
            TRACE_OP_CONT,
            TRACE_FLAG_COMMITTED,
            11,
            3,
            &long_non_utf8[48..],
        ));

        let (bad_hdr, bad_events) = TraceRingReader::decode_bytes(&non_utf8_buf).unwrap();
        assert!(bad_hdr.is_incomplete());
        assert_eq!(bad_events.len(), 3);
        assert_ne!(bad_events[0].path, bad_events[1].path);
        assert!(!bad_events[0].path.contains('\u{FFFD}'));
        assert!(!bad_events[1].path.contains('\u{FFFD}'));
        assert!(!bad_events[2].path.contains('\u{FFFD}'));

        let dir = tempfile::tempdir().unwrap();
        let bad_file = dir.path().join("non_utf8.rwtr");
        fs::write(&bad_file, &non_utf8_buf).unwrap();
        let read_err = TraceRingReader::read_file(&bad_file).unwrap_err();
        assert!(read_err.to_string().contains("incomplete"), "{read_err}");

        // Even if an allowlist literally has U+FFFD, invalid UTF-8 trace events cannot match it.
        let fffd_allow = BTreeMap::from([(
            PathBuf::from("/proj/file_\u{FFFD}.txt"),
            AllowlistEntryKind::RegularFile,
        )]);
        let analysis = analyze_traced_reads(&bad_events, Path::new("/proj"), &fffd_allow);
        assert!(analysis.incomplete);
        assert_eq!(analysis.unresolved_reads.len(), 3);
        assert!(find_undeclared_traced_reads(&bad_events, Path::new("/proj"), &fffd_allow).is_err());

        // 3. On Unix, canonicalization via a UTF-8 symlink to a non-UTF-8 filename must not collapse via lossy UTF-8.
        #[cfg(unix)]
        {
            use std::ffi::OsStr;
            use std::os::unix::ffi::OsStrExt;
            use std::os::unix::fs::symlink;

            let proj_root = dir.path().join("unix_proj");
            fs::create_dir_all(&proj_root).unwrap();
            let raw_target_a = proj_root.join(OsStr::from_bytes(b"secret_\xfe.txt"));
            let raw_target_b = proj_root.join(OsStr::from_bytes(b"secret_\xff.txt"));
            if fs::write(&raw_target_a, b"a").is_ok() && fs::write(&raw_target_b, b"b").is_ok() {
                let link_a = proj_root.join("link_a");
                let link_b = proj_root.join("link_b");
                symlink(&raw_target_a, &link_a).unwrap();
                symlink(&raw_target_b, &link_b).unwrap();

                let evs = vec![
                    TraceEvent {
                        opcode: TraceOpcode::Open,
                        pid: 1,
                        event_id: 1,
                        path: link_a.to_string_lossy().into_owned(),
                        resolved_path: None,
                        truncated: false,
                    },
                    TraceEvent {
                        opcode: TraceOpcode::Open,
                        pid: 1,
                        event_id: 2,
                        path: link_b.to_string_lossy().into_owned(),
                        resolved_path: None,
                        truncated: false,
                    },
                ];
                let res = analyze_traced_reads(&evs, &proj_root, &BTreeMap::new());
                assert!(res.incomplete);
                assert_eq!(res.unresolved_reads.len(), 2);
                assert_ne!(res.unresolved_reads[0], res.unresolved_reads[1]);

                let exact_allow = BTreeMap::from([
                    (raw_target_a, AllowlistEntryKind::RegularFile),
                    (raw_target_b, AllowlistEntryKind::RegularFile),
                ]);
                let ok = find_undeclared_traced_reads(&evs, &proj_root, &exact_allow).unwrap();
                assert!(ok.is_empty());
            }
        }
    }

    #[test]
    fn trace_ring_reader_validates_linear_slot_state_opcodes_and_chunk_lengths() {
        let dir = tempfile::tempdir().unwrap();

        // 1. IN_PROGRESS slot (both alone and combined with COMMITTED) must mark trace incomplete and fail read_file.
        for flags in [TRACE_FLAG_IN_PROGRESS, TRACE_FLAG_IN_PROGRESS | TRACE_FLAG_COMMITTED] {
            let mut buf = Vec::new();
            buf.extend_from_slice(&build_trace_header(0, 0, 1, 0, 1));
            buf.extend_from_slice(&build_trace_slot(
                TraceOpcode::Open as u8,
                flags,
                55,
                1,
                b"/proj/inflight.txt",
            ));
            let (hdr, events) = TraceRingReader::decode_bytes(&buf).unwrap();
            assert!(hdr.is_incomplete(), "flags=0x{flags:x} should mark incomplete");
            assert!(events.is_empty());

            let p = dir.path().join(format!("inprog_{flags}.rwtr"));
            fs::write(&p, &buf).unwrap();
            let err = TraceRingReader::read_file(&p).unwrap_err();
            assert!(err.to_string().contains("incomplete"), "{err}");
        }

        // 2. Uncommitted (flags = 0) and zero-opcode slots in linear files must mark incomplete and fail read_file.
        for (tag, op, flags) in [
            ("uncommitted", TraceOpcode::Open as u8, 0u8),
            ("zero_opcode", 0u8, TRACE_FLAG_COMMITTED),
        ] {
            let mut buf = Vec::new();
            buf.extend_from_slice(&build_trace_header(0, 0, 1, 0, 1));
            buf.extend_from_slice(&build_trace_slot(op, flags, 56, 1, b"/proj/x.txt"));
            let (hdr, events) = TraceRingReader::decode_bytes(&buf).unwrap();
            assert!(hdr.is_incomplete(), "{tag} must mark linear trace incomplete");
            assert!(events.is_empty());

            let p = dir.path().join(format!("{tag}.rwtr"));
            fs::write(&p, &buf).unwrap();
            assert!(TraceRingReader::read_file(&p).is_err());
        }

        // 3. Unknown opcode must be rejected by decode_bytes and read_file.
        for bad_op in [9u8, 42u8, 255u8] {
            let mut buf = Vec::new();
            buf.extend_from_slice(&build_trace_header(0, 0, 1, 0, 1));
            buf.extend_from_slice(&build_trace_slot(
                bad_op,
                TRACE_FLAG_COMMITTED,
                57,
                1,
                b"/proj/unknown_op.txt",
            ));
            let err = TraceRingReader::decode_bytes(&buf).unwrap_err();
            assert!(err.to_string().contains("unknown trace slot opcode"), "{err}");

            let p = dir.path().join(format!("bad_op_{bad_op}.rwtr"));
            fs::write(&p, &buf).unwrap();
            assert!(TraceRingReader::read_file(&p).is_err());
        }

        // 4. Oversized chunk lengths (> TRACE_RING_SLOT_PATH_CAP = 48) must be rejected instead of clamped.
        for bad_len in [49u16, 65535u16] {
            let mut buf = Vec::new();
            buf.extend_from_slice(&build_trace_header(0, 0, 1, 0, 1));
            let mut slot = build_trace_slot(
                TraceOpcode::Open as u8,
                TRACE_FLAG_COMMITTED,
                58,
                1,
                b"/proj/oversized.txt",
            );
            slot[2..4].copy_from_slice(&bad_len.to_le_bytes());
            buf.extend_from_slice(&slot);
            let err = TraceRingReader::decode_bytes(&buf).unwrap_err();
            assert!(err.to_string().contains("oversized trace slot path_len"), "{err}");

            let p = dir.path().join(format!("oversized_{bad_len}.rwtr"));
            fs::write(&p, &buf).unwrap();
            assert!(TraceRingReader::read_file(&p).is_err());
        }

        // 5. Unknown slot flag bits must be rejected.
        let mut bad_flags_buf = Vec::new();
        bad_flags_buf.extend_from_slice(&build_trace_header(0, 0, 1, 0, 1));
        bad_flags_buf.extend_from_slice(&build_trace_slot(
            TraceOpcode::Open as u8,
            TRACE_FLAG_COMMITTED | 0x80,
            59,
            1,
            b"/proj/bad_flags.txt",
        ));
        let err_flags = TraceRingReader::decode_bytes(&bad_flags_buf).unwrap_err();
        assert!(err_flags.to_string().contains("invalid trace slot flags"), "{err_flags}");
    }

    #[test]
    fn trace_ring_reader_read_file_enforces_shm_ring_completeness_checks() {
        let dir = tempfile::tempdir().unwrap();

        // 1. Valid exactly-full ring-format file (head == slot_count == 64, written == 64, dropped == 0) succeeds.
        let mut full_ok = vec![0u8; TRACE_RING_HEADER_SIZE + 64 * TRACE_RING_SLOT_SIZE];
        full_ok[0..64].copy_from_slice(&build_trace_header(64, 0, 64, 0, 64));
        for idx in 0..64usize {
            let off = TRACE_RING_HEADER_SIZE + idx * TRACE_RING_SLOT_SIZE;
            full_ok[off..off + TRACE_RING_SLOT_SIZE].copy_from_slice(&build_trace_slot(
                TraceOpcode::Open as u8,
                TRACE_FLAG_COMMITTED,
                71,
                idx as u64,
                format!("/proj/full_{idx}.txt").as_bytes(),
            ));
        }
        let ok_path = dir.path().join("ring_full_ok.rwtr");
        fs::write(&ok_path, &full_ok).unwrap();
        let ok_events = TraceRingReader::read_file(&ok_path).unwrap();
        assert_eq!(ok_events.len(), 64);

        // 2. Ring-format file with dropped > 0 must be rejected.
        let mut ring_dropped = full_ok.clone();
        ring_dropped[0..64].copy_from_slice(&build_trace_header(64, 0, 64, 2, 64));
        let drop_path = dir.path().join("ring_dropped.rwtr");
        fs::write(&drop_path, &ring_dropped).unwrap();
        let err_drop = TraceRingReader::read_file(&drop_path).unwrap_err();
        assert!(err_drop.to_string().contains("dropped"), "{err_drop}");

        // 3. Ring-format file with head > slot_count wraparound must be rejected by read_file()
        //    while low-level decode_bytes() still supports rolling-window decoding.
        let mut ring_wrap = full_ok.clone();
        ring_wrap[0..64].copy_from_slice(&build_trace_header(64, 0, 65, 0, 65));
        let (wrap_hdr, wrap_events) = TraceRingReader::decode_bytes(&ring_wrap).unwrap();
        assert_eq!(wrap_hdr.head, 65);
        assert_eq!(wrap_events.len(), 64);
        let wrap_path = dir.path().join("ring_wrap.rwtr");
        fs::write(&wrap_path, &ring_wrap).unwrap();
        let err_wrap = TraceRingReader::read_file(&wrap_path).unwrap_err();
        assert!(err_wrap.to_string().contains("wrapped around"), "{err_wrap}");

        // 4. Ring-format file with written != head (incomplete slot reservations) must be rejected.
        let mut ring_written_mismatch = full_ok.clone();
        ring_written_mismatch[0..64].copy_from_slice(&build_trace_header(64, 0, 64, 0, 63));
        let wm_path = dir.path().join("ring_wm.rwtr");
        fs::write(&wm_path, &ring_written_mismatch).unwrap();
        let err_wm = TraceRingReader::read_file(&wm_path).unwrap_err();
        assert!(
            err_wm.to_string().contains("incomplete slot reservations"),
            "{err_wm}"
        );

        // 5. Ring-format file with uncommitted, zero-opcode, or IN_PROGRESS slot must be rejected.
        for (tag, op, flags) in [
            ("uncommitted", TraceOpcode::Open as u8, 0u8),
            ("zero_opcode", 0u8, TRACE_FLAG_COMMITTED),
            ("in_progress", TraceOpcode::Open as u8, TRACE_FLAG_IN_PROGRESS),
        ] {
            let mut bad_slot_ring = vec![0u8; TRACE_RING_HEADER_SIZE + 64 * TRACE_RING_SLOT_SIZE];
            bad_slot_ring[0..64].copy_from_slice(&build_trace_header(64, 0, 1, 0, 1));
            bad_slot_ring[64..128]
                .copy_from_slice(&build_trace_slot(op, flags, 72, 0, b"/proj/slot.txt"));
            let (dec_hdr, _) = TraceRingReader::decode_bytes(&bad_slot_ring).unwrap();
            assert!(
                dec_hdr.is_incomplete(),
                "decode_bytes should mark {tag} unwrapped ring slot incomplete"
            );
            let bad_path = dir.path().join(format!("ring_{tag}.rwtr"));
            fs::write(&bad_path, &bad_slot_ring).unwrap();
            let err_slot = TraceRingReader::read_file(&bad_path).unwrap_err();
            assert!(
                err_slot.to_string().contains("incomplete slot reservation"),
                "{tag}: {err_slot}"
            );
        }

        // 6. Ring-format file with unfinished MORE chain must be rejected.
        let mut ring_more = vec![0u8; TRACE_RING_HEADER_SIZE + 64 * TRACE_RING_SLOT_SIZE];
        ring_more[0..64].copy_from_slice(&build_trace_header(64, 0, 1, 0, 1));
        ring_more[64..128].copy_from_slice(&build_trace_slot(
            TraceOpcode::Open as u8,
            TRACE_FLAG_COMMITTED | TRACE_FLAG_MORE,
            73,
            0,
            b"/proj/partial/",
        ));
        let more_path = dir.path().join("ring_more.rwtr");
        fs::write(&more_path, &ring_more).unwrap();
        let err_more = TraceRingReader::read_file(&more_path).unwrap_err();
        assert!(err_more.to_string().contains("incomplete"), "{err_more}");
    }

    #[test]
    fn configure_trace_command_env_removes_unrequested_sink_vars() {
        let trace_file = Path::new("/tmp/rewind_trace_file.rwtr");
        let lib_path = Path::new("/opt/librewind_trace.so");

        // 1. File sink mode (trace_shm = None) must explicitly remove inherited/stale REWIND_TRACE_SHM.
        let mut file_cmd = Command::new("echo");
        file_cmd.env("REWIND_TRACE_SHM", "/inherited_shm_ring");
        configure_trace_command_env(&mut file_cmd, lib_path, Some(trace_file), None);
        let file_envs: BTreeMap<String, Option<String>> = file_cmd
            .get_envs()
            .filter_map(|(k, v)| {
                Some((
                    k.to_str()?.to_string(),
                    v.and_then(|val| val.to_str().map(str::to_string)),
                ))
            })
            .collect();
        assert_eq!(
            file_envs.get("REWIND_TRACE_FILE"),
            Some(&Some(trace_file.to_string_lossy().into_owned()))
        );
        assert_eq!(file_envs.get("REWIND_TRACE_SHM"), Some(&None));

        // 2. SHM sink mode (trace_file = None) must explicitly remove inherited/stale REWIND_TRACE_FILE.
        let mut shm_cmd = Command::new("echo");
        shm_cmd.env("REWIND_TRACE_FILE", "/tmp/inherited.rwtr");
        configure_trace_command_env(&mut shm_cmd, lib_path, None, Some("/rw_shm_active"));
        let shm_envs: BTreeMap<String, Option<String>> = shm_cmd
            .get_envs()
            .filter_map(|(k, v)| {
                Some((
                    k.to_str()?.to_string(),
                    v.and_then(|val| val.to_str().map(str::to_string)),
                ))
            })
            .collect();
        assert_eq!(shm_envs.get("REWIND_TRACE_FILE"), Some(&None));
        assert_eq!(
            shm_envs.get("REWIND_TRACE_SHM"),
            Some(&Some("/rw_shm_active".to_string()))
        );

        // 3. Neither sink requested must explicitly remove both sink env vars.
        let mut none_cmd = Command::new("echo");
        none_cmd.env("REWIND_TRACE_FILE", "/tmp/stale.rwtr");
        none_cmd.env("REWIND_TRACE_SHM", "/stale_shm");
        configure_trace_command_env(&mut none_cmd, lib_path, None, None);
        let none_envs: BTreeMap<String, Option<String>> = none_cmd
            .get_envs()
            .filter_map(|(k, v)| {
                Some((
                    k.to_str()?.to_string(),
                    v.and_then(|val| val.to_str().map(str::to_string)),
                ))
            })
            .collect();
        assert_eq!(none_envs.get("REWIND_TRACE_FILE"), Some(&None));
        assert_eq!(none_envs.get("REWIND_TRACE_SHM"), Some(&None));
    }

    #[test]
    fn staged_inputs_and_scaffolding_are_independent_writable_copies() {
        let proj = tempfile::tempdir().unwrap();
        let root = proj.path();
        write_test_project(root);
        fs::create_dir_all(root.join("src/main/resources/nested_dir")).unwrap();
        fs::write(
            root.join("src/main/resources/nested_dir/item.txt"),
            "original-item\n",
        )
        .unwrap();
        fs::write(root.join("src/main/resources/readonly.txt"), "readonly-orig\n").unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::{symlink, PermissionsExt};
            fs::set_permissions(
                root.join("gradlew"),
                fs::Permissions::from_mode(0o755),
            )
            .unwrap();
            fs::set_permissions(
                root.join("src/main/resources/readonly.txt"),
                fs::Permissions::from_mode(0o444),
            )
            .unwrap();
            symlink(
                root.join("src/main/resources/declared.txt"),
                root.join("src/main/resources/nested_dir/linked_input.txt"),
            )
            .unwrap();
        }

        let manifest = serde_json::json!({
            "schemaVersion": "rewind-cache-fingerprints/v1",
            "tasks": [
                {
                    "taskPath": ":processCustom",
                    "inputFiles": [
                        "src/main/resources/declared.txt",
                        "src/main/resources/readonly.txt"
                    ],
                    "inputDirs": [
                        "src/main/resources/nested_dir"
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
            task: ":processCustom".to_string(),
            sandbox_mode: SandboxMode::Symlink,
            ..Default::default()
        };

        let report = verify_task_inputs_with_runner(&cfg, |inv| {
            let staged_declared = inv.work_dir.join("src/main/resources/declared.txt");
            let staged_readonly = inv.work_dir.join("src/main/resources/readonly.txt");
            let staged_dir_item = inv.work_dir.join("src/main/resources/nested_dir/item.txt");
            let staged_scaffolding = inv.work_dir.join("build.gradle");
            let staged_gradlew = inv.work_dir.join("gradlew");

            // No staged file or directory may be a symlink pointing into the checkout.
            for p in [
                &staged_declared,
                &staged_readonly,
                &staged_dir_item,
                &staged_scaffolding,
                &staged_gradlew,
                &inv.work_dir.join("src/main/resources/nested_dir"),
            ] {
                let meta = fs::symlink_metadata(p).unwrap();
                assert!(
                    !meta.file_type().is_symlink(),
                    "staged path '{}' must be an independent copy, not a symlink",
                    p.display()
                );
            }

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let staged_linked = inv
                    .work_dir
                    .join("src/main/resources/nested_dir/linked_input.txt");
                let linked_meta = fs::symlink_metadata(&staged_linked).unwrap();
                assert!(!linked_meta.file_type().is_symlink());
                fs::write(&staged_linked, "rewritten-from-linked-copy\n").unwrap();

                let gw_mode = fs::metadata(&staged_gradlew).unwrap().permissions().mode();
                assert_ne!(gw_mode & 0o111, 0, "gradlew must remain executable");
            }

            // Simulate a task (e.g. formatter/rewriter) mutating staged inputs & scaffolding.
            fs::write(&staged_declared, "formatted-declared\n").unwrap();
            fs::write(&staged_readonly, "formatted-readonly\n").unwrap();
            fs::write(&staged_dir_item, "formatted-item\n").unwrap();
            fs::write(&staged_scaffolding, "// mutated in sandbox\n").unwrap();

            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :processCustom\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();

        assert!(report.passed);
        // Original checkout files MUST remain completely untouched.
        assert_eq!(
            fs::read_to_string(root.join("src/main/resources/declared.txt")).unwrap(),
            "ok\n"
        );
        assert_eq!(
            fs::read_to_string(root.join("src/main/resources/readonly.txt")).unwrap(),
            "readonly-orig\n"
        );
        assert_eq!(
            fs::read_to_string(root.join("src/main/resources/nested_dir/item.txt")).unwrap(),
            "original-item\n"
        );
        assert_eq!(
            fs::read_to_string(root.join("build.gradle")).unwrap(),
            "// root\n"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let orig_ro_mode = fs::metadata(root.join("src/main/resources/readonly.txt"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(orig_ro_mode & 0o222, 0);
            fs::set_permissions(
                root.join("src/main/resources/readonly.txt"),
                fs::Permissions::from_mode(0o644),
            )
            .unwrap();
        }
    }

    #[test]
    fn seatbelt_profile_denies_writes_to_project_and_allows_sandbox_writes_only() {
        let proj = Path::new("/var/folders/x/proj");
        let sandbox = Path::new("/tmp/rewind-sbx");
        let declared_file = Path::new("/var/folders/x/proj/src/declared.txt");
        let declared_dir = Path::new("/var/folders/x/proj/src/resources");
        let allowlisted = BTreeSet::from([declared_file.to_path_buf(), declared_dir.to_path_buf()]);

        let profile = build_seatbelt_profile(proj, sandbox, &allowlisted);
        assert!(profile.contains("(deny file-write* (subpath \"/var/folders/x/proj\"))"));
        assert!(profile.contains("(deny file-write* (subpath \"/private/var/folders/x/proj\"))"));
        assert!(profile.contains("(deny file-read* (subpath \"/var/folders/x/proj\"))"));
        assert!(profile.contains("(deny file-read* (subpath \"/private/var/folders/x/proj\"))"));

        assert!(profile.contains("(allow file-write* (subpath \"/tmp/rewind-sbx\"))"));
        assert!(profile.contains("(allow file-write* (subpath \"/private/tmp/rewind-sbx\"))"));

        // Allowlisted inputs inside project_dir may be readable if referenced directly,
        // but must NEVER be granted file-write*.
        assert!(!profile.contains("(allow file-write* (literal \"/var/folders/x/proj/src/declared.txt\"))"));
        assert!(!profile.contains("(allow file-write* (subpath \"/var/folders/x/proj/src/resources\"))"));
        assert!(!profile.contains("(allow file-write* (subpath \"/var/folders/x/proj\"))"));

        // If sandbox_dir were ever an ancestor of project_dir, do not re-allow writes over project_dir.
        let nested_proj = Path::new("/tmp/parent/proj");
        let ancestor_sbx = Path::new("/tmp/parent");
        let nested_profile = build_seatbelt_profile(nested_proj, ancestor_sbx, &BTreeSet::new());
        assert!(nested_profile.contains("(deny file-write* (subpath \"/tmp/parent/proj\"))"));
        assert!(!nested_profile.contains("(allow file-write* (subpath \"/tmp/parent\"))"));
        assert!(!nested_profile.contains("(allow file-read* (subpath \"/tmp/parent\"))"));
    }

    #[test]
    fn u_gbn_02_default_verify_inputs_excludes_producers_across_fingerprints_and_manifests() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("build/gen")).unwrap();
        fs::create_dir_all(root.join("build/reports/rewind")).unwrap();
        fs::write(root.join("gradlew"), "#!/bin/sh\nexit 0\n").unwrap();
        fs::write(root.join("settings.gradle"), "rootProject.name = 'demo'\n").unwrap();
        fs::write(root.join("build.gradle"), "// root\n").unwrap();
        fs::write(root.join("src/in.txt"), "src-input\n").unwrap();
        fs::write(root.join("build/gen/generated.txt"), "generated-output\n").unwrap();

        // Case A: default cache-fingerprints.json lacks outputFiles/dependsOn, while
        // task-io-manifest.json in the same reports dir has full producer metadata.
        // verify_task_inputs_with_runner must prefer/supplement the richer metadata and
        // exclude both `:producer` (with outputs) and `:sideEffectProducer` (dependsOn only).
        let minimal_fingerprints = serde_json::json!({
            "schema": "rewind-cache-fingerprints/v1",
            "tasks": [
                {
                    "taskPath": ":producer",
                    "inputFiles": []
                },
                {
                    "taskPath": ":consumer",
                    "inputFiles": [
                        { "path": "src/in.txt" },
                        { "path": "build/gen/generated.txt" }
                    ]
                }
            ]
        });
        fs::write(
            root.join("build/reports/rewind/cache-fingerprints.json"),
            serde_json::to_string_pretty(&minimal_fingerprints).unwrap(),
        )
        .unwrap();

        let rich_manifest = serde_json::json!({
            "tasks": [
                {
                    "taskPath": ":producer",
                    "declaredInputs": [],
                    "declaredOutputs": ["build/gen/generated.txt"],
                    "dependsOn": []
                },
                {
                    "taskPath": ":sideEffectProducer",
                    "declaredInputs": [],
                    "declaredOutputs": []
                },
                {
                    "taskPath": ":consumer",
                    "declaredInputs": ["src/in.txt", "build/gen/generated.txt"],
                    "declaredOutputs": [],
                    "dependsOn": [":producer", ":sideEffectProducer"]
                }
            ]
        });
        let manifest_path = root.join("build/reports/rewind/task-io-manifest.json");
        fs::write(&manifest_path, serde_json::to_string_pretty(&rich_manifest).unwrap()).unwrap();

        let cfg = VerifyInputsConfig {
            project_dir: root.to_path_buf(),
            task: ":consumer".to_string(),
            sandbox_mode: SandboxMode::Symlink,
            ..Default::default()
        };

        let mut seen_args: Vec<String> = Vec::new();
        let report = verify_task_inputs_with_runner(&cfg, |inv| {
            seen_args = inv.args.clone();
            assert!(inv.work_dir.join("src/in.txt").is_file());
            assert!(inv.work_dir.join("build/gen/generated.txt").is_file());
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :consumer\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert!(report.passed);
        assert!(
            report.manifest_source.ends_with("task-io-manifest.json"),
            "Expected richer task-io-manifest.json when cache-fingerprints.json lacks metadata, got {}",
            report.manifest_source
        );
        assert!(report
            .symlinked_inputs
            .contains(&"build/gen/generated.txt".to_string()));
        assert!(
            seen_args.windows(2).any(|w| w == ["-x", ":producer"]),
            "Expected -x :producer in {seen_args:?}"
        );
        assert!(
            seen_args
                .windows(2)
                .any(|w| w == ["-x", ":sideEffectProducer"]),
            "Expected -x :sideEffectProducer in {seen_args:?}"
        );

        // Case B: remove task-io-manifest.json and verify cache-fingerprints.json carrying
        // outputFiles + dependsOn works directly under default lookup.
        fs::remove_file(&manifest_path).unwrap();
        let rich_fingerprints = serde_json::json!({
            "schema": "rewind-cache-fingerprints/v1",
            "tasks": [
                {
                    "taskPath": ":producer",
                    "inputFiles": [],
                    "outputFiles": ["build/gen/generated.txt"],
                    "outputDirs": ["build/gen"],
                    "dependsOn": []
                },
                {
                    "taskPath": ":sideEffectProducer",
                    "inputFiles": [],
                    "outputFiles": [],
                    "outputDirs": [],
                    "dependsOn": []
                },
                {
                    "taskPath": ":consumer",
                    "inputFiles": [
                        { "path": "src/in.txt" },
                        { "path": "build/gen/generated.txt" }
                    ],
                    "outputFiles": [],
                    "outputDirs": [],
                    "dependsOn": [":producer", ":sideEffectProducer"]
                }
            ]
        });
        fs::write(
            root.join("build/reports/rewind/cache-fingerprints.json"),
            serde_json::to_string_pretty(&rich_fingerprints).unwrap(),
        )
        .unwrap();

        let mut seen_args_fp: Vec<String> = Vec::new();
        let report_fp = verify_task_inputs_with_runner(&cfg, |inv| {
            seen_args_fp = inv.args.clone();
            assert!(inv.work_dir.join("build/gen/generated.txt").is_file());
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :consumer\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert!(report_fp.passed);
        assert!(seen_args_fp.windows(2).any(|w| w == ["-x", ":producer"]));
        assert!(seen_args_fp
            .windows(2)
            .any(|w| w == ["-x", ":sideEffectProducer"]));
    }

    #[cfg(unix)]
    #[test]
    fn u_gbn_04_recorded_resolved_target_preserves_identity_after_symlink_repoint() {
        use std::os::unix::fs::symlink;

        // 1. Decode single-slot and multi-slot NUL-separated request\0resolved payloads.
        let mut ring = Vec::new();
        ring.extend_from_slice(&build_trace_header(0, 0, 3, 0, 3));
        ring.extend_from_slice(&build_trace_slot(
            TraceOpcode::Open as u8,
            TRACE_FLAG_COMMITTED,
            77,
            1,
            b"/proj/link\0/proj/secret.txt",
        ));
        let long_req = format!("/proj/dir/{}/link", "a".repeat(32));
        let long_res = format!("/proj/hidden/{}/secret.txt", "b".repeat(32));
        let mut long_payload = Vec::new();
        long_payload.extend_from_slice(long_req.as_bytes());
        long_payload.push(0);
        long_payload.extend_from_slice(long_res.as_bytes());
        let chunks: Vec<&[u8]> = long_payload.chunks(48).collect();
        assert!(chunks.len() >= 2);
        for (idx, chunk) in chunks.iter().enumerate() {
            let op = if idx == 0 {
                TraceOpcode::Stat as u8
            } else {
                TRACE_OP_CONT
            };
            let flags = TRACE_FLAG_COMMITTED
                | if idx + 1 < chunks.len() {
                    TRACE_FLAG_MORE
                } else {
                    0
                };
            ring.extend_from_slice(&build_trace_slot(op, flags, 77, 2, chunk));
        }

        let (_hdr, decoded) = TraceRingReader::decode_bytes(&ring).unwrap();
        assert_eq!(decoded.len(), 2);
        assert_eq!(decoded[0].path, "/proj/link");
        assert_eq!(decoded[0].resolved_path.as_deref(), Some("/proj/secret.txt"));
        assert_eq!(decoded[1].path, long_req);
        assert_eq!(decoded[1].resolved_path.as_deref(), Some(long_res.as_str()));

        // 2. Verify symlink repointing after trace capture cannot hide undeclared reads.
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("proj");
        fs::create_dir_all(proj.join("declared")).unwrap();
        fs::create_dir_all(proj.join("secret")).unwrap();
        fs::create_dir_all(proj.join("hidden/sub")).unwrap();
        fs::create_dir_all(proj.join("other")).unwrap();

        let declared_ok = proj.join("declared/ok.txt");
        let secret_file = proj.join("secret/leak.txt");
        let hidden_data = proj.join("hidden/data.txt");
        fs::write(&declared_ok, "ok").unwrap();
        fs::write(&secret_file, "leak").unwrap();
        fs::write(&hidden_data, "hidden").unwrap();

        let sym_file = proj.join("active_link");
        symlink(&secret_file, &sym_file).unwrap();
        let sym_dir = proj.join("other/sym");
        symlink(proj.join("hidden/sub"), &sym_dir).unwrap();
        let sym_declared = proj.join("declared_link");
        symlink(&declared_ok, &sym_declared).unwrap();

        let canon_secret = fs::canonicalize(&secret_file).unwrap();
        let canon_hidden_data = fs::canonicalize(&hidden_data).unwrap();
        let canon_declared_ok = fs::canonicalize(&declared_ok).unwrap();

        let events = vec![
            TraceEvent {
                opcode: TraceOpcode::Open,
                pid: 10,
                event_id: 1,
                path: sym_file.to_string_lossy().into_owned(),
                resolved_path: Some(canon_secret.to_string_lossy().into_owned()),
                truncated: false,
            },
            TraceEvent {
                opcode: TraceOpcode::Stat,
                pid: 10,
                event_id: 2,
                path: sym_dir.join("../data.txt").to_string_lossy().into_owned(),
                resolved_path: Some(canon_hidden_data.to_string_lossy().into_owned()),
                truncated: false,
            },
            TraceEvent {
                opcode: TraceOpcode::Open,
                pid: 10,
                event_id: 3,
                path: sym_declared.to_string_lossy().into_owned(),
                resolved_path: Some(canon_declared_ok.to_string_lossy().into_owned()),
                truncated: false,
            },
        ];

        // Mutate/repoint/delete symlinks BEFORE running verification.
        fs::remove_file(&sym_file).unwrap();
        symlink(&declared_ok, &sym_file).unwrap();
        fs::remove_file(&sym_dir).unwrap();
        fs::remove_file(&sym_declared).unwrap();
        symlink(&secret_file, &sym_declared).unwrap();

        let allow = BTreeMap::from([(proj.join("declared"), AllowlistEntryKind::Directory)]);
        let undeclared = find_undeclared_traced_reads(&events, &proj, &allow).unwrap();
        assert_eq!(
            undeclared,
            vec![
                "hidden/data.txt".to_string(),
                "secret/leak.txt".to_string(),
            ]
        );
    }

    #[test]
    fn u_gbn_05_linux_isolation_prevents_gradle_user_home_from_reexposing_checkout() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let parent_dir = root.join("workspace");
        let project = parent_dir.join("repo");
        let child_gh = project.join(".gradle-nested");
        let sandbox = root.join("sbx");
        let sibling_gh = root.join("sibling-gradle-home");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&child_gh).unwrap();
        fs::create_dir_all(&sandbox).unwrap();
        fs::create_dir_all(&sibling_gh).unwrap();

        // 1. resolve_isolated_gradle_home_with redirects any overlapping GRADLE_USER_HOME or HOME/.gradle.
        for overlapping in [&parent_dir, &project, &child_gh] {
            let (resolved, redirected) = resolve_isolated_gradle_home_with(
                &sandbox,
                &project,
                Some(overlapping.as_os_str()),
                None,
            )
            .unwrap();
            assert!(redirected, "expected redirect for {}", overlapping.display());
            assert_eq!(resolved, sandbox.join(".rewind-gradle-home"));
            assert!(!paths_overlap(&resolved, &project));
        }

        // Overlapping HOME/.gradle when GRADLE_USER_HOME is unset.
        let (home_resolved, home_redirected) =
            resolve_isolated_gradle_home_with(&sandbox, &project, None, Some(project.as_os_str()))
                .unwrap();
        assert!(home_redirected);
        assert_eq!(home_resolved, sandbox.join(".rewind-gradle-home"));

        // Non-overlapping sibling GRADLE_USER_HOME stays unredirected.
        let (sib_resolved, sib_redirected) = resolve_isolated_gradle_home_with(
            &sandbox,
            &project,
            Some(sibling_gh.as_os_str()),
            None,
        )
        .unwrap();
        assert!(!sib_redirected);
        assert_eq!(sib_resolved, sibling_gh);

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let sym_parent = root.join("sym-parent");
            symlink(&parent_dir, &sym_parent).unwrap();

            // Symlink pointing to project ancestor must also redirect.
            let (sym_resolved, sym_redirected) = resolve_isolated_gradle_home_with(
                &sandbox,
                &project,
                Some(sym_parent.as_os_str()),
                None,
            )
            .unwrap();
            assert!(sym_redirected);
            assert_eq!(sym_resolved, sandbox.join(".rewind-gradle-home"));

            // Direct Landlock check against symlinked ancestor gradle_home must refuse RW rule.
            let sym_ll_plan = LandlockRulesetBuilder::for_task_input_allowlist(
                3,
                &project,
                &sandbox,
                &sym_parent,
                &BTreeSet::new(),
                &[],
            );
            assert!(!sym_ll_plan.rules.iter().any(|r| r.path == sym_parent));

            // Direct build_bwrap_args check with symlinked ancestor must bind canonical ancestor
            // before --tmpfs project and never bind the unmasked symlink alias separately.
            let sym_bwrap_args: Vec<String> =
                build_bwrap_args(&project, &sandbox, &sym_parent, &BTreeSet::new())
                    .into_iter()
                    .map(|a| a.to_string_lossy().into_owned())
                    .collect();
            let sym_str = sym_parent.display().to_string();
            assert!(!sym_bwrap_args.contains(&sym_str));
            let bind_parent_pos = sym_bwrap_args
                .windows(3)
                .position(|w| {
                    w[0] == "--bind"
                        && w[1] == parent_dir.display().to_string()
                        && w[2] == parent_dir.display().to_string()
                })
                .expect("expected canonical parent bind");
            let mask_proj_pos = sym_bwrap_args
                .windows(2)
                .position(|w| w[0] == "--tmpfs" && w[1] == project.display().to_string())
                .expect("expected --tmpfs project mask");
            assert!(bind_parent_pos < mask_proj_pos);
        }

        // 2. Direct build_bwrap_args checks: ancestor binds BEFORE --tmpfs project; equal/inside refused.
        let ancestor_args: Vec<String> =
            build_bwrap_args(&project, &sandbox, &parent_dir, &BTreeSet::new())
                .into_iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
        let bind_gh_pos = ancestor_args
            .windows(3)
            .position(|w| {
                w[0] == "--bind"
                    && w[1] == parent_dir.display().to_string()
                    && w[2] == parent_dir.display().to_string()
            })
            .expect("expected ancestor --bind");
        let tmpfs_proj_pos = ancestor_args
            .windows(2)
            .position(|w| w[0] == "--tmpfs" && w[1] == project.display().to_string())
            .expect("expected --tmpfs project");
        assert!(
            bind_gh_pos < tmpfs_proj_pos,
            "ancestor GRADLE_USER_HOME bind must precede --tmpfs project: {ancestor_args:?}"
        );

        for inner in [&project, &child_gh] {
            let inner_args: Vec<String> =
                build_bwrap_args(&project, &sandbox, inner, &BTreeSet::new())
                    .into_iter()
                    .map(|a| a.to_string_lossy().into_owned())
                    .collect();
            assert!(
                !inner_args.windows(2).any(|w| w[0] == "--bind" && w[1] == inner.display().to_string()),
                "overlapping GRADLE_USER_HOME {} must not be bound in {inner_args:?}",
                inner.display()
            );
        }

        // 3. Direct LandlockRulesetBuilder checks: overlapping gradle_home never gets RW access.
        for overlapping in [&parent_dir, &project, &child_gh] {
            let plan = LandlockRulesetBuilder::for_task_input_allowlist(
                3,
                &project,
                &sandbox,
                overlapping,
                &BTreeSet::new(),
                &[],
            );
            assert!(
                !plan.rules.iter().any(|r| r.path == *overlapping || r.path == project),
                "Landlock must not allow overlapping GRADLE_USER_HOME {}",
                overlapping.display()
            );
        }

        // 4. wrap_command_spec_with_bwrap overwrites overlapping GRADLE_USER_HOME from spec.env.
        let spec = SnapshotCommandSpec {
            program: "./gradlew".to_string(),
            args: vec![":test".to_string()],
            env: vec![("GRADLE_USER_HOME".to_string(), parent_dir.display().to_string())],
            cwd: None,
        };
        let wrapped = wrap_command_spec_with_bwrap(&spec, &project, &sandbox, &BTreeSet::new()).unwrap();
        let expected_isolated = sandbox.join(".rewind-gradle-home").display().to_string();
        assert_eq!(
            wrapped
                .env
                .iter()
                .filter(|(k, _)| k == "GRADLE_USER_HOME")
                .map(|(_, v)| v.as_str())
                .collect::<Vec<_>>(),
            vec![expected_isolated.as_str()]
        );
    }

    #[cfg(unix)]
    #[test]
    fn v_gbn_04_trailing_whitespace_file_is_not_trimmed_into_directory_allowlist() {
        let dir = tempfile::tempdir().unwrap();
        let proj = fs::canonicalize(dir.path()).unwrap();
        let dir_with_undeclared = proj.join("dir");
        fs::create_dir_all(&dir_with_undeclared).unwrap();
        let space_file = dir_with_undeclared.join(" ");
        let undeclared_sibling = dir_with_undeclared.join("secret.txt");
        fs::write(&space_file, "declared-space-file").unwrap();
        fs::write(&undeclared_sibling, "undeclared-sibling").unwrap();

        let trailing_space_file = proj.join("inputs ");
        let leading_space_file = proj.join(" leading.txt");
        let same_prefix_dir = proj.join("inputs");
        fs::create_dir_all(&same_prefix_dir).unwrap();
        let undeclared_in_dir = same_prefix_dir.join("leak.txt");
        fs::write(&trailing_space_file, "declared-trailing-space").unwrap();
        fs::write(&leading_space_file, "declared-leading-space").unwrap();
        fs::write(&undeclared_in_dir, "undeclared-in-dir").unwrap();

        let manifest_path = proj.join("build/reports/rewind/task-io-manifest.json");
        fs::create_dir_all(manifest_path.parent().unwrap()).unwrap();
        let manifest = serde_json::json!({
            "tasks": [
                {
                    "taskPath": ":consumer",
                    "inputFiles": [
                        "dir/ ",
                        { "path": "inputs " },
                        "./ leading.txt"
                    ],
                    "outputFiles": [],
                    "outputDirs": [],
                    "dependsOn": []
                }
            ]
        });
        fs::write(&manifest_path, serde_json::to_string_pretty(&manifest).unwrap()).unwrap();

        let ctx = load_declared_inputs_for_task(&proj, ":consumer", Some(&manifest_path)).unwrap();
        assert_eq!(
            ctx.declared_input_files,
            vec![
                " leading.txt".to_string(),
                "dir/ ".to_string(),
                "inputs ".to_string(),
            ]
        );

        let sandbox = proj.join("sbx");
        let canon_sandbox = fs::canonicalize(sandbox.parent().unwrap())
            .unwrap()
            .join("sbx");
        fs::create_dir_all(&sandbox).unwrap();
        let mut recorded = BTreeSet::new();
        let mut allowlisted = BTreeSet::new();
        let mut allowlisted_entries = BTreeMap::new();
        populate_declared_input_copies(
            &proj,
            &proj,
            &sandbox,
            &canon_sandbox,
            &ctx.declared_input_files,
            &ctx.declared_input_dirs,
            &ctx.upstream_output_files,
            &ctx.upstream_output_dirs,
            &[],
            &mut recorded,
            &mut allowlisted,
            &mut allowlisted_entries,
        )
        .unwrap();

        assert!(sandbox.join("dir/ ").is_file());
        assert!(!sandbox.join("dir/secret.txt").exists());
        assert!(sandbox.join("inputs ").is_file());
        assert!(sandbox.join(" leading.txt").is_file());
        assert!(!sandbox.join("inputs").exists());
        assert_eq!(
            recorded,
            BTreeSet::from([
                " leading.txt".to_string(),
                "dir/ ".to_string(),
                "inputs ".to_string(),
            ])
        );
        assert_eq!(
            allowlisted,
            BTreeSet::from([
                fs::canonicalize(&space_file).unwrap(),
                fs::canonicalize(&trailing_space_file).unwrap(),
                fs::canonicalize(&leading_space_file).unwrap(),
            ])
        );

        let events = vec![
            TraceEvent {
                opcode: TraceOpcode::Open,
                pid: 1,
                event_id: 1,
                path: space_file.to_string_lossy().into_owned(),
                resolved_path: Some(space_file.to_string_lossy().into_owned()),
                truncated: false,
            },
            TraceEvent {
                opcode: TraceOpcode::Open,
                pid: 1,
                event_id: 2,
                path: undeclared_sibling.to_string_lossy().into_owned(),
                resolved_path: Some(undeclared_sibling.to_string_lossy().into_owned()),
                truncated: false,
            },
            TraceEvent {
                opcode: TraceOpcode::Open,
                pid: 1,
                event_id: 3,
                path: undeclared_in_dir.to_string_lossy().into_owned(),
                resolved_path: Some(undeclared_in_dir.to_string_lossy().into_owned()),
                truncated: false,
            },
        ];
        let undeclared =
            find_undeclared_traced_reads(&events, &proj, &allowlisted_entries).unwrap();
        assert_eq!(
            undeclared,
            vec![
                "dir/secret.txt".to_string(),
                "inputs/leak.txt".to_string(),
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn v_gbn_05_ordinary_file_replaced_by_symlink_after_capture_retains_identity() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let proj = fs::canonicalize(dir.path()).unwrap();
        fs::create_dir_all(proj.join("declared")).unwrap();
        let declared_ok = proj.join("declared/ok.txt");
        let ordinary = proj.join("ordinary.txt");
        fs::write(&declared_ok, "declared").unwrap();
        fs::write(&ordinary, "ordinary-undeclared").unwrap();

        let ordinary_str = ordinary.to_string_lossy().into_owned();
        let mut payload = Vec::new();
        payload.extend_from_slice(ordinary_str.as_bytes());
        payload.push(0);
        payload.extend_from_slice(ordinary_str.as_bytes());

        let mut ring = Vec::new();
        let n_slots = payload.len().div_ceil(TRACE_RING_SLOT_PATH_CAP);
        ring.extend_from_slice(&build_trace_header(
            0,
            0,
            n_slots as u64,
            0,
            n_slots as u64,
        ));
        let chunks: Vec<&[u8]> = payload.chunks(TRACE_RING_SLOT_PATH_CAP).collect();
        for (idx, chunk) in chunks.iter().enumerate() {
            let op = if idx == 0 {
                TraceOpcode::Open as u8
            } else {
                TRACE_OP_CONT
            };
            let flags = TRACE_FLAG_COMMITTED
                | if idx + 1 < chunks.len() {
                    TRACE_FLAG_MORE
                } else {
                    0
                };
            ring.extend_from_slice(&build_trace_slot(op, flags, 91, 1, chunk));
        }

        let (_hdr, events) = TraceRingReader::decode_bytes(&ring).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].path, ordinary_str);
        assert_eq!(events[0].resolved_path.as_deref(), Some(ordinary_str.as_str()));

        // Replace ordinary.txt with a symlink pointing to declared/ok.txt AFTER capture.
        fs::remove_file(&ordinary).unwrap();
        symlink(&declared_ok, &ordinary).unwrap();

        let allow = BTreeMap::from([(
            fs::canonicalize(&declared_ok).unwrap(),
            AllowlistEntryKind::RegularFile,
        )]);
        let undeclared = find_undeclared_traced_reads(&events, &proj, &allow).unwrap();
        assert_eq!(undeclared, vec!["ordinary.txt".to_string()]);
    }

    #[test]
    fn w_gbn_02_requires_manifest_resolved_task_path_to_execute() {
        let proj = tempfile::tempdir().unwrap();
        let root = proj.path();
        write_test_project(root);

        let manifest = serde_json::json!({
            "schemaVersion": "rewind-cache-fingerprints/v1",
            "tasks": [
                {
                    "taskPath": ":probe",
                    "hasActions": true,
                    "inputFiles": [
                        { "path": "src/main/resources/declared.txt" }
                    ],
                    "outputFiles": [],
                    "dependsOn": []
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
            task: "probe".to_string(),
            sandbox_mode: SandboxMode::Symlink,
            ..Default::default()
        };

        // 1. Subproject task ':sub:probe' executing alone must NOT satisfy manifest task ':probe'.
        let wrong_subproject = verify_task_inputs_with_runner(&cfg, |_| {
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :sub:probe\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert!(!wrong_subproject.passed);
        assert!(wrong_subproject.inconclusive);
        assert!(
            wrong_subproject.summary.contains("> Task :probe"),
            "{}",
            wrong_subproject.summary
        );

        // 2. ':probe UP-TO-DATE' alongside executed ':sub:probe' must still be inconclusive.
        let skipped_root = verify_task_inputs_with_runner(&cfg, |_| {
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :probe UP-TO-DATE\n> Task :sub:probe\nBUILD SUCCESSFUL\n"
                    .to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert!(!skipped_root.passed);
        assert!(skipped_root.inconclusive);

        // 3. Exact ':probe' execution passes.
        let exact_exec = verify_task_inputs_with_runner(&cfg, |_| {
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :probe\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert!(exact_exec.passed);
        assert!(!exact_exec.inconclusive);

        // 4. Even an unqualified manifest taskPath ("probe") must not accept ':sub:probe'.
        let unqual_manifest = serde_json::json!({
            "tasks": [
                {
                    "taskPath": "probe",
                    "inputFiles": ["src/main/resources/declared.txt"]
                }
            ]
        });
        let unqual_path = root.join("unqual-manifest.json");
        fs::write(&unqual_path, serde_json::to_string(&unqual_manifest).unwrap()).unwrap();
        let unqual_cfg = VerifyInputsConfig {
            fingerprints_path: Some(unqual_path),
            ..cfg
        };
        let wrong_unqual = verify_task_inputs_with_runner(&unqual_cfg, |_| {
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :sub:probe\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert!(!wrong_unqual.passed);
        assert!(wrong_unqual.inconclusive);
    }

    #[test]
    fn w_gbn_03_landlock_plan_grants_write_access_to_dev_null_and_stdio_devices() {
        let proj = Path::new("/workspace/proj");
        let sbx = Path::new("/var/sandbox/run1");
        let ghome = Path::new("/var/gradle-home");

        let plan_v3 = LandlockRulesetBuilder::for_task_input_allowlist(
            3,
            proj,
            sbx,
            ghome,
            &BTreeSet::new(),
            &[],
        );
        let dev_dir_rule = plan_v3
            .rules
            .iter()
            .find(|r| r.path == Path::new("/dev"))
            .expect("expected /dev read rule");
        assert!(dev_dir_rule.is_dir);
        assert_eq!(dev_dir_rule.access_mask & LANDLOCK_ACCESS_FS_WRITE_FILE, 0);

        let dev_null_rule = plan_v3
            .rules
            .iter()
            .find(|r| r.path == Path::new("/dev/null"))
            .expect("expected /dev/null write rule");
        assert!(!dev_null_rule.is_dir);
        assert_ne!(dev_null_rule.access_mask & LANDLOCK_ACCESS_FS_WRITE_FILE, 0);
        assert_ne!(dev_null_rule.access_mask & LANDLOCK_ACCESS_FS_READ_FILE, 0);
        assert_ne!(dev_null_rule.access_mask & LANDLOCK_ACCESS_FS_TRUNCATE, 0);
        assert_eq!(dev_null_rule.access_mask & LANDLOCK_ACCESS_FS_EXECUTE, 0);

        for optional_dev in ["/dev/zero", "/dev/tty"] {
            let p = Path::new(optional_dev);
            if p.exists() {
                let r = plan_v3
                    .rules
                    .iter()
                    .find(|rule| rule.path == p)
                    .unwrap_or_else(|| panic!("expected rule for {optional_dev}"));
                assert!(!r.is_dir);
                assert_ne!(r.access_mask & LANDLOCK_ACCESS_FS_WRITE_FILE, 0);
                assert_ne!(r.access_mask & LANDLOCK_ACCESS_FS_TRUNCATE, 0);
            }
        }

        // ABI v1 clamps out TRUNCATE while retaining READ_FILE | WRITE_FILE on /dev/null.
        let plan_v1 = LandlockRulesetBuilder::for_task_input_allowlist(
            1,
            proj,
            sbx,
            ghome,
            &BTreeSet::new(),
            &[],
        );
        let dev_null_v1 = plan_v1
            .rules
            .iter()
            .find(|r| r.path == Path::new("/dev/null"))
            .expect("expected /dev/null rule on ABI v1");
        assert_ne!(dev_null_v1.access_mask & LANDLOCK_ACCESS_FS_WRITE_FILE, 0);
        assert_eq!(dev_null_v1.access_mask & LANDLOCK_ACCESS_FS_TRUNCATE, 0);
    }

    #[cfg(unix)]
    #[test]
    fn w_gbn_04_stages_and_allowlists_declared_symlink_paths_and_targets() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let proj = fs::canonicalize(dir.path().join("proj")).unwrap_or_else(|_| {
            fs::create_dir_all(dir.path().join("proj")).unwrap();
            fs::canonicalize(dir.path().join("proj")).unwrap()
        });
        let outside_dir = dir.path().join("outside");
        fs::create_dir_all(proj.join("src")).unwrap();
        fs::create_dir_all(proj.join("shared/dir_target")).unwrap();
        fs::create_dir_all(proj.join("build/reports/rewind")).unwrap();
        fs::create_dir_all(&outside_dir).unwrap();
        fs::write(proj.join("settings.gradle"), "rootProject.name = 'sym'\n").unwrap();
        fs::write(proj.join("build.gradle"), "// sym\n").unwrap();
        fs::write(proj.join("gradlew"), "#!/bin/sh\nexit 0\n").unwrap();

        let internal_target = proj.join("shared/internal_target.txt");
        let dir_target = proj.join("shared/dir_target");
        let dir_item = dir_target.join("item.txt");
        let secret = proj.join("shared/secret.txt");
        let external_target = outside_dir.join("ext_target.txt");
        fs::write(&internal_target, "internal-ok\n").unwrap();
        fs::write(&dir_item, "dir-item\n").unwrap();
        fs::write(&secret, "secret\n").unwrap();
        fs::write(&external_target, "external-ok\n").unwrap();

        let internal_link = proj.join("src/internal_link.txt");
        let external_link = proj.join("src/external_link.txt");
        let sym_dir = proj.join("src/sym_dir");
        symlink(&internal_target, &internal_link).unwrap();
        symlink(&external_target, &external_link).unwrap();
        symlink(&dir_target, &sym_dir).unwrap();

        // Manifest declares ONLY the un-canonicalized symlink paths.
        let manifest = serde_json::json!({
            "schemaVersion": "rewind-cache-fingerprints/v1",
            "tasks": [
                {
                    "taskPath": ":symTask",
                    "inputFiles": [
                        { "path": "src/internal_link.txt" },
                        { "path": "src/external_link.txt" }
                    ],
                    "inputDirs": [
                        "src/sym_dir"
                    ]
                }
            ]
        });
        fs::write(
            proj.join("build/reports/rewind/cache-fingerprints.json"),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();

        let cfg = VerifyInputsConfig {
            project_dir: proj.clone(),
            task: ":symTask".to_string(),
            sandbox_mode: SandboxMode::Symlink,
            ..Default::default()
        };

        let report = verify_task_inputs_with_runner(&cfg, |inv| {
            assert_eq!(
                fs::read_to_string(inv.work_dir.join("src/internal_link.txt")).unwrap(),
                "internal-ok\n"
            );
            assert_eq!(
                fs::read_to_string(inv.work_dir.join("shared/internal_target.txt")).unwrap(),
                "internal-ok\n"
            );
            assert_eq!(
                fs::read_to_string(inv.work_dir.join("src/external_link.txt")).unwrap(),
                "external-ok\n"
            );
            assert_eq!(
                fs::read_to_string(inv.work_dir.join("src/sym_dir/item.txt")).unwrap(),
                "dir-item\n"
            );
            assert_eq!(
                fs::read_to_string(inv.work_dir.join("shared/dir_target/item.txt")).unwrap(),
                "dir-item\n"
            );
            assert!(!inv.work_dir.join("shared/secret.txt").exists());
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :symTask\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert!(report.passed);
        for expected in [
            "src/internal_link.txt",
            "shared/internal_target.txt",
            "src/external_link.txt",
            "src/sym_dir",
            "shared/dir_target",
        ] {
            assert!(
                report.symlinked_inputs.contains(&expected.to_string()),
                "expected '{expected}' in {:?}",
                report.symlinked_inputs
            );
        }

        // Direct sandbox staging & allowlist verification (for Seatbelt/bwrap/Landlock/trace reads).
        let manifest_ctx = load_declared_inputs_for_task(&proj, ":symTask", None).unwrap();
        let staged = stage_verify_inputs_sandbox(&cfg, &proj, &manifest_ctx).unwrap();
        assert!(staged.allowlisted_real_paths.contains(&internal_link));
        assert!(staged
            .allowlisted_real_paths
            .contains(&fs::canonicalize(&internal_target).unwrap()));
        assert!(staged.allowlisted_real_paths.contains(&external_link));
        assert!(staged
            .allowlisted_real_paths
            .contains(&fs::canonicalize(&external_target).unwrap()));
        assert!(staged.allowlisted_real_paths.contains(&sym_dir));
        assert!(staged
            .allowlisted_real_paths
            .contains(&fs::canonicalize(&dir_target).unwrap()));

        let events = vec![
            TraceEvent {
                opcode: TraceOpcode::Open,
                pid: 1,
                event_id: 1,
                path: internal_link.to_string_lossy().into_owned(),
                resolved_path: Some(
                    fs::canonicalize(&internal_target)
                        .unwrap()
                        .to_string_lossy()
                        .into_owned(),
                ),
                truncated: false,
            },
            TraceEvent {
                opcode: TraceOpcode::Open,
                pid: 1,
                event_id: 2,
                path: dir_item.to_string_lossy().into_owned(),
                resolved_path: Some(
                    fs::canonicalize(&dir_item)
                        .unwrap()
                        .to_string_lossy()
                        .into_owned(),
                ),
                truncated: false,
            },
            TraceEvent {
                opcode: TraceOpcode::Open,
                pid: 1,
                event_id: 3,
                path: secret.to_string_lossy().into_owned(),
                resolved_path: Some(
                    fs::canonicalize(&secret)
                        .unwrap()
                        .to_string_lossy()
                        .into_owned(),
                ),
                truncated: false,
            },
        ];
        let undeclared =
            find_undeclared_traced_reads(&events, &proj, &staged.allowlisted_entries).unwrap();
        assert_eq!(undeclared, vec!["shared/secret.txt".to_string()]);
    }

    #[test]
    fn w_gbn_05_parses_and_stages_empty_declared_input_directories() {
        let proj = tempfile::tempdir().unwrap();
        let root = proj.path();
        fs::create_dir_all(root.join("src/empty_inputs")).unwrap();
        fs::create_dir_all(root.join("src/nested/empty_sub")).unwrap();
        fs::create_dir_all(root.join("build/reports/rewind")).unwrap();
        fs::write(root.join("settings.gradle"), "rootProject.name = 'empty'\n").unwrap();
        fs::write(root.join("build.gradle"), "// empty\n").unwrap();
        fs::write(root.join("gradlew"), "#!/bin/sh\nexit 0\n").unwrap();

        let fingerprints = serde_json::json!({
            "schemaVersion": "rewind-cache-fingerprints/v1",
            "tasks": [
                {
                    "taskPath": ":consumeEmptyDirs",
                    "hasActions": true,
                    "inputFiles": [],
                    "inputDirs": [
                        "src/empty_inputs",
                        "src/nested/empty_sub"
                    ],
                    "outputFiles": [],
                    "dependsOn": []
                }
            ]
        });
        fs::write(
            root.join("build/reports/rewind/cache-fingerprints.json"),
            serde_json::to_string_pretty(&fingerprints).unwrap(),
        )
        .unwrap();

        let cfg = VerifyInputsConfig {
            project_dir: root.to_path_buf(),
            task: ":consumeEmptyDirs".to_string(),
            sandbox_mode: SandboxMode::Symlink,
            ..Default::default()
        };

        let report = verify_task_inputs_with_runner(&cfg, |inv| {
            assert!(inv.work_dir.join("src/empty_inputs").is_dir());
            assert!(inv.work_dir.join("src/nested/empty_sub").is_dir());
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :consumeEmptyDirs\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert!(report.passed);
        assert!(report
            .declared_inputs
            .contains(&"src/empty_inputs".to_string()));
        assert!(report
            .declared_inputs
            .contains(&"src/nested/empty_sub".to_string()));
        assert!(report
            .symlinked_inputs
            .contains(&"src/empty_inputs".to_string()));
        assert!(report
            .symlinked_inputs
            .contains(&"src/nested/empty_sub".to_string()));
    }

    #[test]
    fn w_gbn_06_ordinary_failures_do_not_fabricate_missing_inputs_with_relative_project_dir() {
        let proj = tempfile::tempdir().unwrap();
        let root = proj.path();
        write_test_project(root);
        let canon_root = fs::canonicalize(root).unwrap();
        let sbx = tempfile::tempdir().unwrap();
        let canon_sbx = fs::canonicalize(sbx.path()).unwrap();

        // 1. Even with project_dir = ".", ordinary Gradle/javac failures must NOT match '.'
        //    or report build scripts, URLs, or exception classes as missing inputs.
        let ordinary_stdout = "> Task :fail FAILED\n";
        let ordinary_stderr = format!(
            "FAILURE: Build failed with an exception.\n\n\
             * Where:\n\
             Build file '{}/build.gradle' line: 5\n\n\
             * What went wrong:\n\
             Execution failed for task ':fail'.\n\
             > java.lang.IllegalStateException: intentional failure in 1.2s (see build.gradle)\n\n\
             /abs/proj/src/main/java/App.java:8: error: cannot find symbol\n\
               symbol: class MissingType\n\n\
             * Try:\n\
             > Run with --stacktrace option to get the stack trace.\n\
             > Get more help at https://help.gradle.org.\n",
            canon_sbx.display()
        );
        let ordinary_findings = map_missing_inputs(
            Path::new("."),
            &canon_root,
            sbx.path(),
            &canon_sbx,
            None,
            ":fail",
            ordinary_stdout,
            &ordinary_stderr,
        );
        assert!(
            ordinary_findings.is_empty(),
            "Expected zero missing inputs for ordinary failure, got: {ordinary_findings:?}"
        );

        // 2. Real missing-file errors still extract cleanly when project_dir = ".".
        let missing_stderr = format!(
            "Execution failed for task ':processCustom'.\n\
             > java.nio.file.NoSuchFileException: {}/src/main/resources/undeclared.txt\n\
             cat: {}/src/main/resources/declared.txt: No such file or directory\n",
            canon_sbx.display(),
            canon_sbx.display()
        );
        let real_findings = map_missing_inputs(
            Path::new("."),
            &canon_root,
            sbx.path(),
            &canon_sbx,
            None,
            ":processCustom",
            "",
            &missing_stderr,
        );
        let paths: Vec<&str> = real_findings
            .iter()
            .map(|f| f.missing_path.as_str())
            .collect();
        assert_eq!(
            paths,
            vec![
                "src/main/resources/declared.txt",
                "src/main/resources/undeclared.txt"
            ]
        );
        assert!(real_findings.iter().all(|f| f.exists_in_project));
        assert!(real_findings
            .iter()
            .all(|f| f.resolved_project_path.as_deref().is_some_and(|p| Path::new(p).is_absolute())));

        // 3. End-to-end runner test: ordinary task failure reports missing_inputs=[] and clear summary.
        let cfg = VerifyInputsConfig {
            project_dir: root.to_path_buf(),
            task: ":processCustom".to_string(),
            sandbox_mode: SandboxMode::Symlink,
            ..Default::default()
        };
        let report = verify_task_inputs_with_runner(&cfg, |inv| {
            Ok(GradleInvocationOutput {
                exit_code: 1,
                stdout: "> Task :processCustom FAILED\n".to_string(),
                stderr: format!(
                    "* Where:\nBuild file '{}/build.gradle' line: 3\n\n* What went wrong:\nExecution failed for task ':processCustom'.\n> boom.v1\n",
                    inv.work_dir.display()
                ),
            })
        })
        .unwrap();
        assert!(!report.passed);
        assert!(!report.inconclusive);
        assert!(report.missing_inputs.is_empty(), "{:?}", report.missing_inputs);
        assert!(
            report.summary.contains("no specific missing path matched"),
            "{}",
            report.summary
        );
    }

    #[test]
    fn x_gbn_06_configure_trace_command_env_absolutizes_relative_trace_file() {
        let lib_path = Path::new("/opt/librewind_trace.so");
        let other_dir = tempfile::tempdir().unwrap();

        let rel_trace = Path::new("rel-traces/sub/trace.rwtr");
        let mut rel_cmd = Command::new("echo");
        rel_cmd.current_dir(other_dir.path());
        configure_trace_command_env(&mut rel_cmd, lib_path, Some(rel_trace), None);
        let rel_env = rel_cmd
            .get_envs()
            .find_map(|(k, v)| {
                (k == "REWIND_TRACE_FILE")
                    .then(|| v.and_then(|val| val.to_str().map(str::to_string)))
                    .flatten()
            })
            .expect("REWIND_TRACE_FILE should be set");
        let rel_env_path = Path::new(&rel_env);
        assert!(
            rel_env_path.is_absolute(),
            "Expected absolute REWIND_TRACE_FILE, got '{rel_env}'"
        );
        assert_eq!(rel_env_path, resolve_existing_or_lexical_path(rel_trace));

        let dotdot_rel = Path::new("./rel-traces/../traces/trace.rwtr");
        let mut dotdot_cmd = Command::new("echo");
        configure_trace_command_env(&mut dotdot_cmd, lib_path, Some(dotdot_rel), None);
        let dotdot_env = dotdot_cmd
            .get_envs()
            .find_map(|(k, v)| {
                (k == "REWIND_TRACE_FILE")
                    .then(|| v.and_then(|val| val.to_str().map(str::to_string)))
                    .flatten()
            })
            .expect("REWIND_TRACE_FILE should be set");
        let dotdot_path = Path::new(&dotdot_env);
        assert!(dotdot_path.is_absolute(), "got '{dotdot_env}'");
        assert!(
            !dotdot_path
                .components()
                .any(|c| matches!(c, Component::ParentDir | Component::CurDir)),
            "Expected normalized REWIND_TRACE_FILE without '.' or '..', got '{dotdot_env}'"
        );
        assert_eq!(dotdot_path, resolve_existing_or_lexical_path(dotdot_rel));

        let abs_dotdot = Path::new("/tmp/rewind_a/../rewind_b/trace.rwtr");
        let mut abs_cmd = Command::new("echo");
        configure_trace_command_env(&mut abs_cmd, lib_path, Some(abs_dotdot), None);
        let abs_env = abs_cmd
            .get_envs()
            .find_map(|(k, v)| {
                (k == "REWIND_TRACE_FILE")
                    .then(|| v.and_then(|val| val.to_str().map(str::to_string)))
                    .flatten()
            })
            .expect("REWIND_TRACE_FILE should be set");
        assert!(
            !Path::new(&abs_env)
                .components()
                .any(|c| matches!(c, Component::ParentDir | Component::CurDir)),
            "Expected normalized absolute path, got '{abs_env}'"
        );

        let mut empty_cmd = Command::new("echo");
        configure_trace_command_env(&mut empty_cmd, lib_path, Some(Path::new("")), None);
        let empty_env = empty_cmd
            .get_envs()
            .find_map(|(k, v)| {
                (k == "REWIND_TRACE_FILE")
                    .then(|| v.and_then(|val| val.to_str().map(str::to_string)))
                    .flatten()
            })
            .expect("REWIND_TRACE_FILE should be set");
        assert_eq!(empty_env, "");
    }

    #[test]
    fn y_gbn_01_rejects_and_strips_project_dir_and_external_build_or_settings_overrides() {
        let proj = tempfile::tempdir().unwrap();
        write_test_project(proj.path());
        let orig_str = proj.path().to_string_lossy().into_owned();
        let outside = tempfile::tempdir().unwrap();
        let outside_str = outside.path().to_string_lossy().into_owned();

        // 1. All project-dir and external build/settings override forms must fail as inconclusive
        //    before staging or invoking the runner, across both non-VM and VM entry points.
        let disallowed_cases = [
            (
                vec!["-p".to_string(), orig_str.clone()],
                ":processCustom".to_string(),
                "-p",
            ),
            (
                vec![format!("-p{orig_str}")],
                ":processCustom".to_string(),
                "-p",
            ),
            (
                vec![format!("-p={orig_str}")],
                ":processCustom".to_string(),
                "-p=",
            ),
            (
                vec!["--project-dir".to_string(), orig_str.clone()],
                ":processCustom".to_string(),
                "--project-dir",
            ),
            (
                vec![format!("--project-dir={orig_str}")],
                ":processCustom".to_string(),
                "--project-dir=",
            ),
            (
                vec!["-p".to_string(), ".".to_string()],
                ":processCustom".to_string(),
                "-p",
            ),
            (
                vec!["-p".to_string()],
                ":processCustom".to_string(),
                "-p",
            ),
            (
                vec!["-b".to_string(), format!("{orig_str}/build.gradle")],
                ":processCustom".to_string(),
                "-b",
            ),
            (
                vec![format!("--build-file={orig_str}/build.gradle")],
                ":processCustom".to_string(),
                "--build-file=",
            ),
            (
                vec!["-b".to_string(), "../escape.gradle".to_string()],
                ":processCustom".to_string(),
                "-b",
            ),
            (
                vec!["--build-file".to_string(), format!("{outside_str}/other.gradle")],
                ":processCustom".to_string(),
                "--build-file",
            ),
            (
                vec!["-c".to_string(), format!("{orig_str}/settings.gradle")],
                ":processCustom".to_string(),
                "-c",
            ),
            (
                vec![format!("--settings-file={orig_str}/settings.gradle")],
                ":processCustom".to_string(),
                "--settings-file=",
            ),
            (
                vec!["--settings-file=../escape-settings.gradle".to_string()],
                ":processCustom".to_string(),
                "--settings-file=",
            ),
            (
                vec![format!("-c{outside_str}/settings.gradle")],
                ":processCustom".to_string(),
                "-c",
            ),
            (
                Vec::new(),
                format!(":processCustom -p {orig_str}"),
                "-p",
            ),
        ];

        for (gradle_args, task, expected_substr) in disallowed_cases {
            let cfg = VerifyInputsConfig {
                project_dir: proj.path().to_path_buf(),
                task: task.clone(),
                sandbox_mode: SandboxMode::Symlink,
                gradle_args: gradle_args.clone(),
                ..Default::default()
            };
            let report = verify_task_inputs_with_runner(&cfg, |_| {
                panic!("runner must not execute for sandbox-escaping args {gradle_args:?} / task '{task}'")
            })
            .unwrap();
            assert!(!report.passed, "expected !passed for {gradle_args:?} / '{task}'");
            assert!(report.inconclusive, "expected inconclusive for {gradle_args:?} / '{task}'");
            assert!(
                report.summary.starts_with("Inconclusive:")
                    && report.summary.contains(expected_substr),
                "unexpected summary for {gradle_args:?}: {}",
                report.summary
            );

            // Also blocked in VM path before staging or invoking VM command runner.
            let vm_cfg = VerifyInputsConfig {
                use_vm: true,
                ..cfg.clone()
            };
            let vm_report = verify_task_inputs_with_runner(&vm_cfg, |_| {
                panic!("VM runner must not execute for sandbox-escaping args {gradle_args:?}")
            })
            .unwrap();
            assert!(!vm_report.passed);
            assert!(vm_report.inconclusive);

            // Defense in depth: `append_common_verify_gradle_args` strips disallowed flags.
            let mut assembled = vec![":processCustom".to_string()];
            append_common_verify_gradle_args(&mut assembled, &[], &gradle_args);
            assert!(
                !assembled.iter().any(|a| a == "-p"
                    || a.starts_with("-p")
                    || a == "--project-dir"
                    || a.starts_with("--project-dir=")
                    || a == "-b"
                    || a.starts_with("-b")
                    || a == "--build-file"
                    || a.starts_with("--build-file=")
                    || a == "-c"
                    || a.starts_with("-c")
                    || a == "--settings-file"
                    || a.starts_with("--settings-file=")
                    || a.contains(&orig_str)
                    || a.contains(&outside_str)),
                "append_common_verify_gradle_args leaked disallowed flag in {assembled:?}"
            );
        }

        // 2. Safe relative build/settings file flags inside the sandbox and benign Gradle flags
        //    (like -P..., --parallel, --project-cache-dir, -I) remain allowed and forwarded.
        fs::create_dir_all(proj.path().join("sub")).unwrap();
        fs::write(proj.path().join("sub/alt.gradle"), "// alt\n").unwrap();
        fs::write(proj.path().join("alt-settings.gradle"), "rootProject.name = 'alt'\n").unwrap();
        let safe_args = vec![
            "-b".to_string(),
            "sub/alt.gradle".to_string(),
            "--settings-file=alt-settings.gradle".to_string(),
            "-Pprop=-p".to_string(),
            "--parallel".to_string(),
            "--project-cache-dir".to_string(),
            "/tmp/pc".to_string(),
        ];
        let safe_cfg = VerifyInputsConfig {
            project_dir: proj.path().to_path_buf(),
            task: ":processCustom".to_string(),
            sandbox_mode: SandboxMode::Symlink,
            gradle_args: safe_args.clone(),
            ..Default::default()
        };
        let safe_report = verify_task_inputs_with_runner(&safe_cfg, |inv| {
            assert!(inv.work_dir.join("sub/alt.gradle").is_file());
            assert!(inv.work_dir.join("alt-settings.gradle").is_file());
            for expected in &safe_args {
                assert!(inv.args.contains(expected), "missing {expected} in {:?}", inv.args);
            }
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :processCustom\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert!(safe_report.passed);
        assert!(!safe_report.inconclusive);

        // 3. Defense in depth in `run_sandboxed_gradlew` (Symlink mode): even direct invocation
        //    with `-p` / `--project-dir` or out-of-sandbox `-b` / `-c` must fail before executing gradlew.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let sandbox = tempfile::tempdir().unwrap();
            let gw = sandbox.path().join("gradlew");
            fs::write(
                &gw,
                "#!/bin/sh\necho '> Task :processCustom'\necho BUILD SUCCESSFUL\n",
            )
            .unwrap();
            fs::set_permissions(&gw, fs::Permissions::from_mode(0o755)).unwrap();
            fs::create_dir_all(sandbox.path().join("sub")).unwrap();
            fs::write(sandbox.path().join("sub/alt.gradle"), "// alt\n").unwrap();

            for bad_direct in [
                vec![":processCustom".to_string(), "-p".to_string(), orig_str.clone()],
                vec![":processCustom".to_string(), format!("--project-dir={orig_str}")],
                vec![":processCustom".to_string(), "-b".to_string(), format!("{orig_str}/build.gradle")],
                vec![":processCustom".to_string(), "-c".to_string(), "../settings.gradle".to_string()],
                vec![
                    ":processCustom".to_string(),
                    "--build-file".to_string(),
                    format!("{}/../outside.gradle", sandbox.path().display()),
                ],
            ] {
                let inv = GradleInvocation {
                    work_dir: sandbox.path().to_path_buf(),
                    args: bad_direct.clone(),
                };
                let err = run_sandboxed_gradlew(&inv, SandboxMode::Symlink, proj.path(), &BTreeSet::new())
                    .unwrap_err();
                assert!(
                    err.to_string().contains("sandbox-escaping"),
                    "unexpected error for {bad_direct:?}: {err}"
                );
            }

            // In-sandbox paths (both relative and explicitly inside sandbox) are permitted.
            let in_sandbox_inv = GradleInvocation {
                work_dir: sandbox.path().to_path_buf(),
                args: vec![
                    ":processCustom".to_string(),
                    "-b".to_string(),
                    sandbox.path().join("sub/alt.gradle").display().to_string(),
                ],
            };
            let ok_out =
                run_sandboxed_gradlew(&in_sandbox_inv, SandboxMode::Symlink, proj.path(), &BTreeSet::new())
                    .unwrap();
            assert_eq!(ok_out.exit_code, 0);

            // End-to-end `verify_task_inputs` with a gradlew that would pass if `-p <orig>` reached it.
            let orig_gw = proj.path().join("gradlew");
            fs::write(
                &orig_gw,
                "#!/bin/sh\nwhile [ \"$#\" -gt 0 ]; do\n  case \"$1\" in\n    -p) cd \"$2\" || exit 1; shift 2 ;;\n    --project-dir=*) cd \"${1#--project-dir=}\" || exit 1; shift ;;\n    *) shift ;;\n  esac\ndone\nif [ -f src/main/resources/undeclared.txt ]; then\n  echo '> Task :processCustom'\n  echo BUILD SUCCESSFUL\n  exit 0\nfi\necho 'NoSuchFileException: src/main/resources/undeclared.txt' >&2\nexit 1\n",
            )
            .unwrap();
            fs::set_permissions(&orig_gw, fs::Permissions::from_mode(0o755)).unwrap();

            let escape_cfg = VerifyInputsConfig {
                project_dir: proj.path().to_path_buf(),
                task: ":processCustom".to_string(),
                sandbox_mode: SandboxMode::Symlink,
                gradle_args: vec!["-p".to_string(), orig_str.clone()],
                ..Default::default()
            };
            let escape_rep = verify_task_inputs(&escape_cfg).unwrap();
            assert!(!escape_rep.passed);
            assert!(escape_rep.inconclusive);

            let baseline_cfg = VerifyInputsConfig {
                project_dir: proj.path().to_path_buf(),
                task: ":processCustom".to_string(),
                sandbox_mode: SandboxMode::Symlink,
                ..Default::default()
            };
            let baseline_rep = verify_task_inputs(&baseline_cfg).unwrap();
            assert!(!baseline_rep.passed);
            assert!(!baseline_rep.inconclusive);
            assert_eq!(baseline_rep.missing_inputs.len(), 1);
            assert_eq!(
                baseline_rep.missing_inputs[0].missing_path,
                "src/main/resources/undeclared.txt"
            );
        }
    }

    #[test]
    fn z_gbn_02_partial_cache_fingerprints_merges_sibling_manifest_producer_exclusions() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("build/gen")).unwrap();
        fs::create_dir_all(root.join("build/consumer")).unwrap();
        fs::create_dir_all(root.join("build/reports/rewind")).unwrap();
        fs::create_dir_all(root.join(".rewind")).unwrap();
        fs::write(root.join("gradlew"), "#!/bin/sh\nexit 0\n").unwrap();
        fs::write(root.join("settings.gradle"), "rootProject.name = 'demo'\n").unwrap();
        fs::write(root.join("build.gradle"), "// root\n").unwrap();
        fs::write(root.join("src/in.txt"), "src-input\n").unwrap();
        fs::write(root.join("build/gen/generated.txt"), "generated-output\n").unwrap();

        // Partial cache-fingerprints.json: `:consumer` declares an output file (so
        // manifest_has_dep_or_output_metadata is true!) and omits `build/gen/generated.txt`
        // as well as `:producer` / `dependsOn`.
        let partial_fingerprints = serde_json::json!({
            "schemaVersion": "rewind-cache-fingerprints/v1",
            "tasks": [
                {
                    "taskPath": ":consumer",
                    "inputFiles": [
                        { "path": "src/in.txt" }
                    ],
                    "outputFiles": ["build/consumer/out.txt"]
                }
            ]
        });
        fs::write(
            root.join("build/reports/rewind/cache-fingerprints.json"),
            serde_json::to_string_pretty(&partial_fingerprints).unwrap(),
        )
        .unwrap();

        // Full task-io-manifest.json has `:producer` output, `:sideEffectProducer`, and `:consumer` dependsOn.
        let full_manifest = serde_json::json!({
            "tasks": [
                {
                    "taskPath": ":producer",
                    "declaredInputs": [],
                    "declaredOutputs": ["build/gen/generated.txt"],
                    "dependsOn": []
                },
                {
                    "taskPath": ":sideEffectProducer",
                    "declaredInputs": [],
                    "declaredOutputs": []
                },
                {
                    "taskPath": ":consumer",
                    "declaredInputs": ["src/in.txt", "build/gen/generated.txt"],
                    "declaredOutputs": ["build/consumer/out.txt"],
                    "dependsOn": [":producer", ":sideEffectProducer"]
                }
            ]
        });
        fs::write(
            root.join("build/reports/rewind/task-io-manifest.json"),
            serde_json::to_string_pretty(&full_manifest).unwrap(),
        )
        .unwrap();
        set_test_file_mtime_offset_secs(&root.join("build/reports/rewind/task-io-manifest.json"), 60);

        // Additional sibling manifest `.rewind/task-io-manifest.json` adds a transitive dependency.
        let dot_rewind_manifest = serde_json::json!({
            "tasks": [
                {
                    "taskPath": ":sideEffectProducer",
                    "declaredInputs": [],
                    "declaredOutputs": [],
                    "dependsOn": [":transitivePrep"]
                }
            ]
        });
        fs::write(
            root.join(".rewind/task-io-manifest.json"),
            serde_json::to_string_pretty(&dot_rewind_manifest).unwrap(),
        )
        .unwrap();
        set_test_file_mtime_offset_secs(&root.join(".rewind/task-io-manifest.json"), 60);
        set_test_file_mtime_offset_secs(&root.join("build/reports/rewind/cache-fingerprints.json"), 10);

        let cfg = VerifyInputsConfig {
            project_dir: root.to_path_buf(),
            task: ":consumer".to_string(),
            sandbox_mode: SandboxMode::Symlink,
            ..Default::default()
        };

        // Runner simulates Gradle: if `-x :producer` is missing, `:producer` would regenerate
        // `build/gen/generated.txt` and falsely pass! With sibling merge, `-x :producer`,
        // `-x :sideEffectProducer`, and `-x :transitivePrep` are all passed so it fails cleanly.
        let mut seen_args: Vec<String> = Vec::new();
        let report = verify_task_inputs_with_runner(&cfg, |inv| {
            seen_args = inv.args.clone();
            let producer_excluded = inv.args.windows(2).any(|w| w == ["-x", ":producer"]);
            if !producer_excluded {
                return Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :producer\n> Task :consumer\nBUILD SUCCESSFUL\n".to_string(),
                    stderr: String::new(),
                });
            }
            assert!(!inv.work_dir.join("build/gen/generated.txt").exists());
            Ok(GradleInvocationOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: format!(
                    "Execution failed for task ':consumer'.\n> java.nio.file.NoSuchFileException: {}",
                    inv.work_dir.join("build/gen/generated.txt").display()
                ),
            })
        })
        .unwrap();

        assert!(
            !report.passed,
            "Incomplete cache-fingerprints.json must NOT falsely pass when sibling manifest has producer exclusions"
        );
        assert!(
            seen_args.windows(2).any(|w| w == ["-x", ":producer"]),
            "Expected -x :producer in {seen_args:?}"
        );
        assert!(
            seen_args
                .windows(2)
                .any(|w| w == ["-x", ":sideEffectProducer"]),
            "Expected -x :sideEffectProducer in {seen_args:?}"
        );
        assert!(
            seen_args
                .windows(2)
                .any(|w| w == ["-x", ":transitivePrep"]),
            "Expected -x :transitivePrep in {seen_args:?}"
        );
        assert_eq!(report.missing_inputs.len(), 1);
        assert_eq!(
            report.missing_inputs[0].missing_path,
            "build/gen/generated.txt"
        );

        // Now declare `build/gen/generated.txt` in cache-fingerprints.json (still keeping `:producer`
        // and `dependsOn` omitted from cache-fingerprints.json) and verify upstream exclusions +
        // staged upstream output still work cleanly.
        let declared_fingerprints = serde_json::json!({
            "schemaVersion": "rewind-cache-fingerprints/v1",
            "tasks": [
                {
                    "taskPath": ":consumer",
                    "inputFiles": [
                        { "path": "src/in.txt" },
                        { "path": "build/gen/generated.txt" }
                    ],
                    "outputFiles": ["build/consumer/out.txt"]
                }
            ]
        });
        fs::write(
            root.join("build/reports/rewind/cache-fingerprints.json"),
            serde_json::to_string_pretty(&declared_fingerprints).unwrap(),
        )
        .unwrap();

        let mut seen_args_declared: Vec<String> = Vec::new();
        let report_declared = verify_task_inputs_with_runner(&cfg, |inv| {
            seen_args_declared = inv.args.clone();
            assert!(inv.work_dir.join("src/in.txt").is_file());
            assert!(inv.work_dir.join("build/gen/generated.txt").is_file());
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :consumer\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert!(report_declared.passed);
        assert!(seen_args_declared
            .windows(2)
            .any(|w| w == ["-x", ":producer"]));
        assert!(seen_args_declared
            .windows(2)
            .any(|w| w == ["-x", ":sideEffectProducer"]));
        assert!(seen_args_declared
            .windows(2)
            .any(|w| w == ["-x", ":transitivePrep"]));
    }

    #[test]
    fn aa_gbn_01_filtered_file_tree_manifest_stages_only_matched_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        fs::create_dir_all(root.join("data/sub")).unwrap();
        fs::create_dir_all(root.join("unfiltered/empty_sub")).unwrap();
        fs::create_dir_all(root.join("build/reports/rewind")).unwrap();
        fs::write(root.join("gradlew"), "#!/bin/sh\nexit 0\n").unwrap();
        fs::write(root.join("settings.gradle"), "rootProject.name = 'filtered'\n").unwrap();
        fs::write(root.join("build.gradle"), "// filtered\n").unwrap();
        fs::write(root.join("data/in.txt"), "allowed\n").unwrap();
        fs::write(root.join("data/secret.json"), "secret\n").unwrap();
        fs::write(root.join("data/sub/nested.secret"), "nested-secret\n").unwrap();
        fs::write(root.join("unfiltered/u.txt"), "unfiltered\n").unwrap();

        let fingerprints = serde_json::json!({
            "schemaVersion": "rewind-cache-fingerprints/v1",
            "tasks": [
                {
                    "taskPath": ":filteredConsumer",
                    "hasActions": true,
                    "inputFiles": [
                        { "path": "data/in.txt" }
                    ],
                    "inputDirs": [],
                    "outputFiles": [],
                    "dependsOn": []
                },
                {
                    "taskPath": ":unfilteredConsumer",
                    "hasActions": true,
                    "inputFiles": [
                        { "path": "unfiltered/u.txt" }
                    ],
                    "inputDirs": [
                        "unfiltered",
                        "unfiltered/empty_sub"
                    ],
                    "outputFiles": [],
                    "dependsOn": []
                }
            ]
        });
        fs::write(
            root.join("build/reports/rewind/cache-fingerprints.json"),
            serde_json::to_string_pretty(&fingerprints).unwrap(),
        )
        .unwrap();

        let filtered_cfg = VerifyInputsConfig {
            project_dir: root.to_path_buf(),
            task: ":filteredConsumer".to_string(),
            sandbox_mode: SandboxMode::Symlink,
            ..Default::default()
        };
        let filtered_report = verify_task_inputs_with_runner(&filtered_cfg, |inv| {
            assert!(inv.work_dir.join("data/in.txt").is_file());
            assert!(!inv.work_dir.join("data/secret.json").exists());
            assert!(!inv.work_dir.join("data/sub/nested.secret").exists());
            let missing_abs = inv.work_dir.join("data/secret.json");
            Ok(GradleInvocationOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: format!(
                    "Execution failed for task ':filteredConsumer'.\n> java.nio.file.NoSuchFileException: {}",
                    missing_abs.display()
                ),
            })
        })
        .unwrap();
        assert!(!filtered_report.passed);
        assert_eq!(filtered_report.declared_inputs, vec!["data/in.txt"]);
        assert_eq!(filtered_report.missing_inputs.len(), 1);
        assert_eq!(filtered_report.missing_inputs[0].missing_path, "data/secret.json");

        let unfiltered_cfg = VerifyInputsConfig {
            project_dir: root.to_path_buf(),
            task: ":unfilteredConsumer".to_string(),
            sandbox_mode: SandboxMode::Symlink,
            ..Default::default()
        };
        let unfiltered_report = verify_task_inputs_with_runner(&unfiltered_cfg, |inv| {
            assert!(inv.work_dir.join("unfiltered/u.txt").is_file());
            assert!(inv.work_dir.join("unfiltered/empty_sub").is_dir());
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :unfilteredConsumer\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert!(unfiltered_report.passed);
    }

    #[test]
    fn aa_gbn_02_newer_manifest_overrides_stale_fingerprints_while_merging_missing_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("build/gen")).unwrap();
        fs::create_dir_all(root.join("build/reports/rewind")).unwrap();
        fs::create_dir_all(root.join(".rewind")).unwrap();
        fs::write(root.join("gradlew"), "#!/bin/sh\nexit 0\n").unwrap();
        fs::write(root.join("settings.gradle"), "rootProject.name = 'freshness'\n").unwrap();
        fs::write(root.join("build.gradle"), "// freshness\n").unwrap();
        fs::write(root.join("src/stale.txt"), "stale\n").unwrap();
        fs::write(root.join("src/fresh.txt"), "fresh\n").unwrap();
        fs::write(root.join("build/gen/generated.txt"), "gen\n").unwrap();

        // 1. Old stale cache-fingerprints.json (120s old): carries stale `src/stale.txt`,
        //    outputFiles (making manifest_has_dep_or_output_metadata == true!), and `:oldDep`.
        let stale_fp_path = root.join("build/reports/rewind/cache-fingerprints.json");
        let stale_fp = serde_json::json!({
            "schemaVersion": "rewind-cache-fingerprints/v1",
            "tasks": [
                {
                    "taskPath": ":staleProducer",
                    "inputFiles": [],
                    "outputFiles": ["build/stale/out.txt"],
                    "dependsOn": []
                },
                {
                    "taskPath": ":consumer",
                    "inputFiles": [{ "path": "src/stale.txt" }],
                    "outputFiles": ["build/consumer/old.txt"],
                    "dependsOn": [":oldDep"]
                }
            ]
        });
        fs::write(&stale_fp_path, serde_json::to_string_pretty(&stale_fp).unwrap()).unwrap();
        set_test_file_mtime_offset_secs(&stale_fp_path, 120);

        // 2. Intermediate `.rewind/task-io-manifest.json` (60s old): carries `:producer` output
        //    and `:consumer` dependsOn `[":producer"]`.
        let dot_manifest_path = root.join(".rewind/task-io-manifest.json");
        let dot_manifest = serde_json::json!({
            "tasks": [
                {
                    "taskPath": ":producer",
                    "declaredInputs": [],
                    "declaredOutputs": ["build/gen/generated.txt"],
                    "dependsOn": []
                },
                {
                    "taskPath": ":consumer",
                    "declaredInputs": ["src/stale.txt"],
                    "declaredOutputs": [],
                    "dependsOn": [":producer"]
                }
            ]
        });
        fs::write(&dot_manifest_path, serde_json::to_string_pretty(&dot_manifest).unwrap()).unwrap();
        set_test_file_mtime_offset_secs(&dot_manifest_path, 60);

        // 3. Newest `build/reports/rewind/task-io-manifest.json` (10s old): updated inputs
        //    (`src/fresh.txt` + `build/gen/generated.txt`) with NO outputFiles or dependsOn
        //    on `:consumer` itself. Must beat older `cache-fingerprints.json` and older
        //    `.rewind/task-io-manifest.json`, while merging missing `:producer` / `dependsOn`.
        let fresh_manifest_path = root.join("build/reports/rewind/task-io-manifest.json");
        let fresh_manifest = serde_json::json!({
            "tasks": [
                {
                    "taskPath": ":consumer",
                    "declaredInputs": ["src/fresh.txt", "build/gen/generated.txt"]
                }
            ]
        });
        fs::write(&fresh_manifest_path, serde_json::to_string_pretty(&fresh_manifest).unwrap()).unwrap();
        set_test_file_mtime_offset_secs(&fresh_manifest_path, 10);

        let cfg = VerifyInputsConfig {
            project_dir: root.to_path_buf(),
            task: ":consumer".to_string(),
            sandbox_mode: SandboxMode::Symlink,
            ..Default::default()
        };

        let mut seen_args = Vec::new();
        let report = verify_task_inputs_with_runner(&cfg, |inv| {
            seen_args = inv.args.clone();
            assert!(inv.work_dir.join("src/fresh.txt").is_file());
            assert!(inv.work_dir.join("build/gen/generated.txt").is_file());
            assert!(
                !inv.work_dir.join("src/stale.txt").exists(),
                "Stale cache-fingerprints input must not be staged when task-io-manifest.json is newer"
            );
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :consumer\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();

        assert!(report.passed);
        assert!(
            report
                .manifest_source
                .ends_with("build/reports/rewind/task-io-manifest.json"),
            "Expected newest task-io-manifest.json, got {}",
            report.manifest_source
        );
        assert_eq!(
            report.declared_inputs,
            vec![
                "build/gen/generated.txt".to_string(),
                "src/fresh.txt".to_string(),
            ]
        );
        // Newer sibling `.rewind/task-io-manifest.json` fills missing `:consumer.dependsOn` (`:producer`),
        // without pulling obsolete `:oldDep` from the older `cache-fingerprints.json` once filled.
        assert!(seen_args.windows(2).any(|w| w == ["-x", ":producer"]));
        assert!(seen_args.windows(2).any(|w| w == ["-x", ":staleProducer"]));
        assert!(!seen_args.windows(2).any(|w| w == ["-x", ":oldDep"]));

        // 4. Conversely, when `cache-fingerprints.json` is written NEWER than `task-io-manifest.json`
        //    (e.g. removing `build/gen/generated.txt` and updating inputs to `src/stale.txt`),
        //    `cache-fingerprints.json` must take precedence over the now-older `task-io-manifest.json`
        //    while still merging missing `:producer` exclusion from the older manifest.
        let newer_fp = serde_json::json!({
            "schemaVersion": "rewind-cache-fingerprints/v1",
            "tasks": [
                {
                    "taskPath": ":consumer",
                    "inputFiles": [{ "path": "src/stale.txt" }]
                }
            ]
        });
        fs::write(&stale_fp_path, serde_json::to_string_pretty(&newer_fp).unwrap()).unwrap();

        let mut seen_args_fp = Vec::new();
        let report_fp = verify_task_inputs_with_runner(&cfg, |inv| {
            seen_args_fp = inv.args.clone();
            assert!(inv.work_dir.join("src/stale.txt").is_file());
            assert!(!inv.work_dir.join("src/fresh.txt").exists());
            assert!(!inv.work_dir.join("build/gen/generated.txt").exists());
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :consumer\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert!(report_fp.passed);
        assert!(report_fp
            .manifest_source
            .ends_with("build/reports/rewind/cache-fingerprints.json"));
        assert_eq!(report_fp.declared_inputs, vec!["src/stale.txt".to_string()]);
        assert!(seen_args_fp.windows(2).any(|w| w == ["-x", ":producer"]));
    }

    #[test]
    fn aa_gbn_03_nested_gradle_child_does_not_overwrite_non_executed_outer_target() {
        let proj = tempfile::tempdir().unwrap();
        let root = proj.path();
        write_test_project(root);

        let manifest = serde_json::json!({
            "schemaVersion": "rewind-cache-fingerprints/v1",
            "tasks": [
                {
                    "taskPath": ":skipProbe",
                    "hasActions": true,
                    "inputFiles": [{ "path": "src/main/resources/declared.txt" }],
                    "outputFiles": [],
                    "dependsOn": []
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
            task: ":skipProbe".to_string(),
            sandbox_mode: SandboxMode::Symlink,
            ..Default::default()
        };

        // 1. Outer `:skipProbe` SKIPPED / UP-TO-DATE / FROM-CACHE / NO-SOURCE followed by
        //    another task running nested `./gradlew :skipProbe` must stay inconclusive.
        for outcome in ["SKIPPED", "UP-TO-DATE", "FROM-CACHE", "NO-SOURCE"] {
            let report = verify_task_inputs_with_runner(&cfg, |_| {
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: format!(
                        "> Task :skipProbe {outcome}\n\
                         > Task :nestedRunner\n\
                         > Task :skipProbe\n\
                         BUILD SUCCESSFUL in 100ms\n\
                         1 actionable task: 1 executed\n\
                         BUILD SUCCESSFUL in 200ms\n"
                    ),
                    stderr: String::new(),
                })
            })
            .unwrap();
            assert!(!report.passed, "Nested child falsely passed for outer {outcome}");
            assert!(
                report.inconclusive,
                "Expected inconclusive for outer {outcome} + nested child"
            );
            assert!(
                report.summary.contains(outcome),
                "Expected '{outcome}' in summary: {}",
                report.summary
            );
        }

        // 2. Dependency running nested `./gradlew :skipProbe` BEFORE outer `> Task :skipProbe SKIPPED`
        //    must also remain inconclusive (both with and without intermediate BUILD SUCCESSFUL).
        for nested_stdout in [
            "> Task :prep\n> Task :skipProbe\nBUILD SUCCESSFUL in 100ms\n> Task :skipProbe SKIPPED\nBUILD SUCCESSFUL in 200ms\n",
            "> Task :prep\n> Task :skipProbe\n> Task :skipProbe SKIPPED\nBUILD SUCCESSFUL in 200ms\n",
        ] {
            let report = verify_task_inputs_with_runner(&cfg, |_| {
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: nested_stdout.to_string(),
                    stderr: String::new(),
                })
            })
            .unwrap();
            assert!(!report.passed, "Nested prep falsely passed for:\n{nested_stdout}");
            assert!(report.inconclusive);
            assert!(report.summary.contains("SKIPPED"), "{}", report.summary);
        }

        // 3. Genuine execution without any non-executed header passes cleanly.
        let ok_report = verify_task_inputs_with_runner(&cfg, |_| {
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :dep\n> Task :skipProbe\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert!(ok_report.passed);
        assert!(!ok_report.inconclusive);

        // 4. End-to-end `verify_task_inputs` with a real child script simulating nested `./gradlew :skipProbe`.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let orig_gw = root.join("gradlew");
            fs::write(
                &orig_gw,
                "#!/bin/sh\n\
                 echo '> Task :skipProbe SKIPPED'\n\
                 echo '> Task :runNested'\n\
                 sh -c \"echo '> Task :skipProbe'; echo 'BUILD SUCCESSFUL in 10ms'\"\n\
                 echo 'BUILD SUCCESSFUL in 20ms'\n\
                 exit 0\n",
            )
            .unwrap();
            fs::set_permissions(&orig_gw, fs::Permissions::from_mode(0o755)).unwrap();

            let e2e = verify_task_inputs(&cfg).unwrap();
            assert!(!e2e.passed);
            assert!(e2e.inconclusive);
            assert!(e2e.summary.contains("SKIPPED"), "{}", e2e.summary);
        }
    }

    #[test]
    fn ab_gbn_01_empty_input_dirs_create_empty_dirs_without_copying_excluded_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        fs::create_dir_all(root.join("data/empty_sub")).unwrap();
        fs::create_dir_all(root.join("data/excluded_only_sub")).unwrap();
        fs::create_dir_all(root.join("build/reports/rewind")).unwrap();
        fs::write(root.join("gradlew"), "#!/bin/sh\nexit 0\n").unwrap();
        fs::write(root.join("settings.gradle"), "rootProject.name = 'ab01'\n").unwrap();
        fs::write(root.join("build.gradle"), "// ab01\n").unwrap();
        fs::write(root.join("data/in.txt"), "allowed\n").unwrap();
        fs::write(root.join("data/.gitignore"), "*.secret\n").unwrap();
        fs::write(root.join("data/excluded_only_sub/.gitignore"), "*\n").unwrap();

        let manifest = serde_json::json!({
            "schemaVersion": "rewind-cache-fingerprints/v1",
            "tasks": [
                {
                    "taskPath": ":treeTask",
                    "hasActions": true,
                    "inputFiles": [{ "path": "data/in.txt" }],
                    "inputDirs": [],
                    "emptyInputDirs": ["data/empty_sub", "data/excluded_only_sub"],
                    "outputFiles": [],
                    "dependsOn": []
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
            task: ":treeTask".to_string(),
            sandbox_mode: SandboxMode::Symlink,
            ..Default::default()
        };

        let report = verify_task_inputs_with_runner(&cfg, |inv| {
            assert!(inv.work_dir.join("data/in.txt").is_file());
            assert!(inv.work_dir.join("data/empty_sub").is_dir());
            assert!(inv.work_dir.join("data/excluded_only_sub").is_dir());
            assert!(!inv.work_dir.join("data/.gitignore").exists());
            assert!(!inv.work_dir.join("data/excluded_only_sub/.gitignore").exists());
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :treeTask\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();

        assert!(report.passed);
        assert!(report.symlinked_inputs.contains(&"data/in.txt".to_string()));
        assert!(report.symlinked_inputs.contains(&"data/empty_sub".to_string()));
        assert!(report
            .symlinked_inputs
            .contains(&"data/excluded_only_sub".to_string()));

        // Empty directories from FileTree must NOT be added to allowlisted_real_paths
        // (which would grant Seatbelt subpath / bwrap ro-bind access to excluded files inside them).
        let canonical_root = fs::canonicalize(root).unwrap();
        let ctx = load_declared_inputs_for_task(root, ":treeTask", None).unwrap();
        let staged = stage_verify_inputs_sandbox(&cfg, &canonical_root, &ctx).unwrap();
        assert!(!staged
            .allowlisted_real_paths
            .contains(&canonical_root.join("data")));
        assert!(!staged
            .allowlisted_real_paths
            .contains(&canonical_root.join("data/empty_sub")));
        assert!(!staged
            .allowlisted_real_paths
            .contains(&canonical_root.join("data/excluded_only_sub")));
    }

    #[test]
    fn ab_gbn_02_local_and_vm_invocations_use_normalized_absolute_resolved_task_path() {
        use crate::jdk_toolchain::{
            JdkManifest, JdkOs, JdkSpec, JdkVendor, JDK_MANIFEST_FILENAME,
        };
        use crate::snapshot::{CapabilityProber, ToolProbeStatus};

        struct MultiProber {
            tool: &'static str,
            path: &'static str,
            lima: bool,
        }
        impl CapabilityProber for MultiProber {
            fn probe_tool(&self, tool: &str) -> ToolProbeStatus {
                ToolProbeStatus {
                    name: tool.to_string(),
                    available: tool == self.tool,
                    version: None,
                    path: (tool == self.tool).then(|| self.path.to_string()),
                    license: None,
                    note: None,
                }
            }

            fn list_lima_instances(&self) -> Vec<String> {
                if self.lima {
                    vec!["rewind-criu".to_string()]
                } else {
                    Vec::new()
                }
            }

            fn probe_cow_fs(&self, _path: &Path) -> bool {
                false
            }
        }

        let proj = tempfile::tempdir().unwrap();
        let root = proj.path();
        write_test_project(root);

        // Unqualified manifest taskPath ("probe") must normalize to ":probe".
        let unqual_manifest = serde_json::json!({
            "schemaVersion": "rewind-cache-fingerprints/v1",
            "tasks": [
                {
                    "taskPath": "probe",
                    "hasActions": true,
                    "inputFiles": [{ "path": "src/main/resources/declared.txt" }],
                    "outputFiles": [],
                    "dependsOn": []
                }
            ]
        });
        fs::write(
            root.join("build/reports/rewind/cache-fingerprints.json"),
            serde_json::to_string_pretty(&unqual_manifest).unwrap(),
        )
        .unwrap();

        let tc_root = tempfile::tempdir().unwrap();
        let spec = JdkSpec::new(JdkVendor::ZuluCrac, 21, JdkOs::Linux, JdkArch::Arm64);
        let cache_dir = tc_root.path().join(spec.cache_key());
        fs::create_dir_all(cache_dir.join("bin")).unwrap();
        fs::write(cache_dir.join("bin/java"), "#!/bin/sh\necho mock\n").unwrap();
        let jdk_manifest = JdkManifest {
            vendor: spec.vendor,
            version: spec.version,
            os: spec.os,
            arch: spec.arch,
            sha256: "0".repeat(64),
            source_url: "https://example.invalid/jdk.tar.gz".to_string(),
            fetched_at_utc: "2026-01-01T00:00:00Z".to_string(),
        };
        fs::write(
            cache_dir.join(JDK_MANIFEST_FILENAME),
            serde_json::to_string_pretty(&jdk_manifest).unwrap(),
        )
        .unwrap();

        let local_cfg = VerifyInputsConfig {
            project_dir: root.to_path_buf(),
            task: "probe".to_string(),
            sandbox_mode: SandboxMode::Symlink,
            ..Default::default()
        };
        let mut local_args = Vec::new();
        let local_rep = verify_task_inputs_with_runner(&local_cfg, |inv| {
            local_args = inv.args.clone();
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :probe\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert!(local_rep.passed);
        assert_eq!(local_args.first().map(String::as_str), Some(":probe"));
        assert!(!local_args.iter().any(|a| a == "probe"));

        // Linux VM (non-offline & offline)
        let bwrap_prober = MultiProber {
            tool: "bwrap",
            path: "/usr/bin/bwrap",
            lima: false,
        };
        for vm_offline in [false, true] {
            let vm_cfg = VerifyInputsConfig {
                use_vm: true,
                vm_offline,
                ..local_cfg.clone()
            };
            let rep = verify_task_inputs_vm_with(
                &vm_cfg,
                &bwrap_prober,
                tc_root.path(),
                "linux",
                JdkArch::X64,
                |cmd| {
                    assert!(cmd.args.contains(&":probe".to_string()), "{:?}", cmd.args);
                    assert!(!cmd.args.contains(&"probe".to_string()), "{:?}", cmd.args);
                    if cmd.args.contains(&"--dry-run".to_string()) {
                        Ok(GradleInvocationOutput {
                            exit_code: 0,
                            stdout: "warmed".to_string(),
                            stderr: String::new(),
                        })
                    } else {
                        Ok(GradleInvocationOutput {
                            exit_code: 0,
                            stdout: "> Task :probe\nBUILD SUCCESSFUL\n".to_string(),
                            stderr: String::new(),
                        })
                    }
                },
            )
            .unwrap();
            assert!(rep.passed);
        }

        // macOS VM (non-offline & offline)
        let lima_prober = MultiProber {
            tool: "limactl",
            path: "/opt/homebrew/bin/limactl",
            lima: true,
        };
        for vm_offline in [false, true] {
            let vm_cfg = VerifyInputsConfig {
                use_vm: true,
                vm_offline,
                ..local_cfg.clone()
            };
            let rep = verify_task_inputs_vm_with(
                &vm_cfg,
                &lima_prober,
                tc_root.path(),
                "macos",
                JdkArch::Arm64,
                |cmd| {
                    assert!(cmd.args.contains(&":probe".to_string()), "{:?}", cmd.args);
                    assert!(!cmd.args.contains(&"probe".to_string()), "{:?}", cmd.args);
                    if cmd.args.contains(&"--dry-run".to_string()) {
                        Ok(GradleInvocationOutput {
                            exit_code: 0,
                            stdout: "warmed".to_string(),
                            stderr: String::new(),
                        })
                    } else {
                        Ok(GradleInvocationOutput {
                            exit_code: 0,
                            stdout: "> Task :probe\nBUILD SUCCESSFUL\n".to_string(),
                            stderr: String::new(),
                        })
                    }
                },
            )
            .unwrap();
            assert!(rep.passed);
        }
    }

    #[test]
    fn ab_gbn_03_fails_closed_when_newer_manifest_candidate_cannot_be_parsed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_test_project(root);

        let older_valid = root.join("build/reports/rewind/cache-fingerprints.json");
        set_test_file_mtime_offset_secs(&older_valid, 60);

        let newer_corrupt = root.join("build/reports/rewind/task-io-manifest.json");
        fs::write(&newer_corrupt, "{ not valid json").unwrap();
        set_test_file_mtime_offset_secs(&newer_corrupt, 10);

        let cfg = VerifyInputsConfig {
            project_dir: root.to_path_buf(),
            task: ":processCustom".to_string(),
            sandbox_mode: SandboxMode::Symlink,
            ..Default::default()
        };

        let err = verify_task_inputs_with_runner(&cfg, |_| unreachable!())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("task-io-manifest.json"),
            "Error must preserve offending manifest path: {err}"
        );
        assert!(
            err.contains("failed to parse JSON"),
            "Error must preserve parse error: {err}"
        );

        // Missing 'tasks' array in a newer manifest also fails closed.
        fs::write(&newer_corrupt, r#"{"schemaVersion":"broken"}"#).unwrap();
        set_test_file_mtime_offset_secs(&newer_corrupt, 10);
        let err_schema = verify_task_inputs_with_runner(&cfg, |_| unreachable!())
            .unwrap_err()
            .to_string();
        assert!(err_schema.contains("task-io-manifest.json"), "{err_schema}");
        assert!(err_schema.contains("missing 'tasks' array"), "{err_schema}");

        // Equal-mtime corrupt manifest (same coarse timestamp tick) also fails closed.
        set_test_file_mtime_offset_secs(&newer_corrupt, 60);
        let err_tie = verify_task_inputs_with_runner(&cfg, |_| unreachable!())
            .unwrap_err()
            .to_string();
        assert!(err_tie.contains("task-io-manifest.json"), "{err_tie}");

        // Strictly older corrupt manifest does NOT block a newer valid manifest.
        set_test_file_mtime_offset_secs(&newer_corrupt, 120);
        set_test_file_mtime_offset_secs(&older_valid, 5);
        let ok = verify_task_inputs_with_runner(&cfg, |_| {
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :processCustom\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert!(ok.passed);
    }

    #[test]
    fn ab_gbn_04_respects_explicit_empty_depends_on_and_does_not_resurrect_removed_producers() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("build/existing")).unwrap();
        fs::create_dir_all(root.join("build/removed")).unwrap();
        fs::create_dir_all(root.join("build/reports/rewind")).unwrap();
        fs::write(root.join("gradlew"), "#!/bin/sh\nexit 0\n").unwrap();
        fs::write(root.join("settings.gradle"), "rootProject.name = 'ab04'\n").unwrap();
        fs::write(root.join("build.gradle"), "// ab04\n").unwrap();
        fs::write(root.join("src/in.txt"), "in\n").unwrap();
        fs::write(root.join("build/existing/old.txt"), "old-out\n").unwrap();
        fs::write(root.join("build/removed/out.txt"), "removed-out\n").unwrap();

        let old_fp = serde_json::json!({
            "schemaVersion": "rewind-cache-fingerprints/v1",
            "tasks": [
                {
                    "taskPath": ":removedProducer",
                    "inputFiles": [],
                    "outputFiles": ["build/removed/out.txt"],
                    "dependsOn": []
                },
                {
                    "taskPath": ":existingProducer",
                    "inputFiles": [],
                    "outputFiles": ["build/existing/old.txt"],
                    "dependsOn": []
                },
                {
                    "taskPath": ":consumer",
                    "inputFiles": [{ "path": "src/in.txt" }],
                    "outputFiles": ["build/consumer/old.txt"],
                    "dependsOn": [":oldDep", ":removedProducer"]
                }
            ]
        });
        let old_fp_path = root.join("build/reports/rewind/cache-fingerprints.json");
        fs::write(&old_fp_path, serde_json::to_string_pretty(&old_fp).unwrap()).unwrap();
        set_test_file_mtime_offset_secs(&old_fp_path, 60);

        let new_manifest = serde_json::json!({
            "tasks": [
                {
                    "taskPath": ":existingProducer",
                    "declaredInputs": [],
                    "declaredOutputs": [],
                    "dependsOn": []
                },
                {
                    "taskPath": ":consumer",
                    "declaredInputs": ["src/in.txt"],
                    "declaredOutputs": [],
                    "dependsOn": []
                }
            ]
        });
        let new_manifest_path = root.join("build/reports/rewind/task-io-manifest.json");
        fs::write(&new_manifest_path, serde_json::to_string_pretty(&new_manifest).unwrap()).unwrap();
        set_test_file_mtime_offset_secs(&new_manifest_path, 10);

        let cfg = VerifyInputsConfig {
            project_dir: root.to_path_buf(),
            task: ":consumer".to_string(),
            sandbox_mode: SandboxMode::Symlink,
            ..Default::default()
        };

        let mut seen_args = Vec::new();
        let report = verify_task_inputs_with_runner(&cfg, |inv| {
            seen_args = inv.args.clone();
            assert!(!inv.work_dir.join("build/removed/out.txt").exists());
            assert!(!inv.work_dir.join("build/existing/old.txt").exists());
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :consumer\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert!(report.passed);
        assert!(
            !seen_args.iter().any(|a| a == ":oldDep" || a == ":removedProducer" || a == ":existingProducer"),
            "Explicit empty dependsOn/declaredOutputs must not resurrect removed deps/producers: {seen_args:?}"
        );

        // When `:consumer` genuinely omits `dependsOn` (absent key, not `[]`), sibling enrichment
        // fills `:consumer.dependsOn` and pulls referenced `:removedProducer`, while still leaving
        // `:existingProducer` (which explicitly declared `declaredOutputs: []`) un-resurrected.
        let absent_deps_manifest = serde_json::json!({
            "tasks": [
                {
                    "taskPath": ":existingProducer",
                    "declaredInputs": [],
                    "declaredOutputs": [],
                    "dependsOn": []
                },
                {
                    "taskPath": ":consumer",
                    "declaredInputs": ["src/in.txt"],
                    "declaredOutputs": []
                }
            ]
        });
        fs::write(
            &new_manifest_path,
            serde_json::to_string_pretty(&absent_deps_manifest).unwrap(),
        )
        .unwrap();
        set_test_file_mtime_offset_secs(&new_manifest_path, 5);

        let mut enriched_args = Vec::new();
        let enriched_report = verify_task_inputs_with_runner(&cfg, |inv| {
            enriched_args = inv.args.clone();
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :consumer\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert!(enriched_report.passed);
        assert!(enriched_args.windows(2).any(|w| w == ["-x", ":oldDep"]));
        assert!(enriched_args
            .windows(2)
            .any(|w| w == ["-x", ":removedProducer"]));
        assert!(!enriched_args.iter().any(|a| a == ":existingProducer"));
    }

    #[test]
    fn ac_gbn_01_dir_inputs_stage_matched_files_and_empty_dirs_without_excluded_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        fs::create_dir_all(root.join("dir_inputs/.git")).unwrap();
        fs::create_dir_all(root.join("dir_inputs/empty_sub")).unwrap();
        fs::create_dir_all(root.join("dir_inputs/excluded_only_sub")).unwrap();
        fs::create_dir_all(root.join("sym_empty_target")).unwrap();
        fs::create_dir_all(root.join("build/reports/rewind")).unwrap();
        fs::write(root.join("gradlew"), "#!/bin/sh\nexit 0\n").unwrap();
        fs::write(root.join("settings.gradle"), "rootProject.name = 'ac01'\n").unwrap();
        fs::write(root.join("build.gradle"), "// ac01\n").unwrap();
        fs::write(root.join("dir_inputs/keep.txt"), "keep\n").unwrap();
        fs::write(root.join("dir_inputs/.gitignore"), "*.secret\n").unwrap();
        fs::write(root.join("dir_inputs/.git/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(root.join("dir_inputs/excluded_only_sub/.gitignore"), "*\n").unwrap();

        #[cfg(unix)]
        std::os::unix::fs::symlink(
            root.join("sym_empty_target"),
            root.join("dir_inputs/sym_empty"),
        )
        .unwrap();

        let empty_dirs_json = if cfg!(unix) {
            serde_json::json!([
                "dir_inputs/empty_sub",
                "dir_inputs/excluded_only_sub",
                "dir_inputs/sym_empty"
            ])
        } else {
            serde_json::json!(["dir_inputs/empty_sub", "dir_inputs/excluded_only_sub"])
        };

        let manifest = serde_json::json!({
            "schemaVersion": "rewind-cache-fingerprints/v1",
            "tasks": [
                {
                    "taskPath": ":dirTask",
                    "hasActions": true,
                    "inputFiles": [{ "path": "dir_inputs/keep.txt" }],
                    "inputDirs": [],
                    "emptyInputDirs": empty_dirs_json,
                    "outputFiles": [],
                    "dependsOn": []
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
            task: ":dirTask".to_string(),
            sandbox_mode: SandboxMode::Symlink,
            ..Default::default()
        };

        let report = verify_task_inputs_with_runner(&cfg, |inv| {
            assert!(inv.work_dir.join("dir_inputs/keep.txt").is_file());
            assert!(inv.work_dir.join("dir_inputs/empty_sub").is_dir());
            assert!(inv.work_dir.join("dir_inputs/excluded_only_sub").is_dir());
            assert!(!inv.work_dir.join("dir_inputs/.gitignore").exists());
            assert!(!inv.work_dir.join("dir_inputs/.git").exists());
            assert!(!inv
                .work_dir
                .join("dir_inputs/excluded_only_sub/.gitignore")
                .exists());
            #[cfg(unix)]
            {
                let sym_dir = inv.work_dir.join("dir_inputs/sym_empty");
                assert!(sym_dir.is_dir());
                assert!(!fs::symlink_metadata(&sym_dir).unwrap().file_type().is_symlink());
                assert!(inv.work_dir.join("sym_empty_target").is_dir());
            }
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :dirTask\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert!(report.passed);

        let canonical_root = fs::canonicalize(root).unwrap();
        let ctx = load_declared_inputs_for_task(root, ":dirTask", None).unwrap();
        let staged = stage_verify_inputs_sandbox(&cfg, &canonical_root, &ctx).unwrap();
        assert!(!staged
            .allowlisted_real_paths
            .contains(&canonical_root.join("dir_inputs")));
        assert!(!staged
            .allowlisted_real_paths
            .contains(&canonical_root.join("dir_inputs/empty_sub")));
        assert!(!staged
            .allowlisted_real_paths
            .contains(&canonical_root.join("dir_inputs/excluded_only_sub")));
        assert!(!staged
            .allowlisted_real_paths
            .contains(&canonical_root.join("sym_empty_target")));
        assert!(staged
            .allowlisted_real_paths
            .contains(&canonical_root.join("dir_inputs/keep.txt")));
    }

    #[test]
    fn ac_gbn_02_malformed_task_entries_fail_closed_instead_of_silently_parsing_empty() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_test_project(root);

        let older_valid = root.join("build/reports/rewind/cache-fingerprints.json");
        set_test_file_mtime_offset_secs(&older_valid, 60);

        let newer_bad = root.join("build/reports/rewind/task-io-manifest.json");
        let cfg = VerifyInputsConfig {
            project_dir: root.to_path_buf(),
            task: ":processCustom".to_string(),
            sandbox_mode: SandboxMode::Symlink,
            ..Default::default()
        };

        let malformed_payloads = [
            serde_json::json!({ "tasks": [123] }),
            serde_json::json!({ "tasks": [{ "inputFiles": ["src/main/resources/declared.txt"] }] }),
            serde_json::json!({ "tasks": [{ "taskPath": 42, "inputFiles": ["src/main/resources/declared.txt"] }] }),
            serde_json::json!({ "tasks": [{ "taskPath": "   ", "inputFiles": [] }] }),
            serde_json::json!({ "tasks": [{ "taskPath": ":processCustom", "inputFiles": "not-an-array" }] }),
            serde_json::json!({ "tasks": [{ "taskPath": ":processCustom", "inputFiles": [123] }] }),
            serde_json::json!({ "tasks": [{ "taskPath": ":processCustom", "inputFiles": [{ "sha256": "abc" }] }] }),
            serde_json::json!({ "tasks": [{ "taskPath": ":processCustom", "inputFiles": ["src/main/resources/declared.txt"], "declaredInputs": [false] }] }),
            serde_json::json!({ "tasks": [{ "taskPath": ":processCustom", "inputDirs": "src/main" }] }),
            serde_json::json!({ "tasks": [{ "taskPath": ":processCustom", "emptyInputDirs": [null] }] }),
            serde_json::json!({ "tasks": [{ "taskPath": ":processCustom", "outputFiles": 123 }] }),
            serde_json::json!({ "tasks": [{ "taskPath": ":processCustom", "dependsOn": ":dep" }] }),
            serde_json::json!({ "tasks": [{ "taskPath": ":processCustom", "dependsOn": [{}] }] }),
        ];

        for bad_json in &malformed_payloads {
            fs::write(&newer_bad, serde_json::to_string_pretty(bad_json).unwrap()).unwrap();
            set_test_file_mtime_offset_secs(&newer_bad, 10);

            let err = verify_task_inputs_with_runner(&cfg, |_| unreachable!())
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("refusing fallback to") && err.contains("task-io-manifest.json"),
                "Malformed newer manifest must fail closed instead of falling back for payload {bad_json}: {err}"
            );
        }

        // Even when no fallback manifest exists, direct parsing must return the malformed entry error.
        fs::remove_file(&older_valid).unwrap();
        let err_single = verify_task_inputs_with_runner(&cfg, |_| unreachable!())
            .unwrap_err()
            .to_string();
        assert!(
            err_single.contains("malformed") || err_single.contains("missing 'taskPath'"),
            "Malformed sole manifest must fail with structural error: {err_single}"
        );
    }

    #[test]
    fn ac_gbn_03_sibling_manifests_with_empty_metadata_block_older_fields_per_field() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("build/removed")).unwrap();
        fs::create_dir_all(root.join("build/stale")).unwrap();
        fs::create_dir_all(root.join("build/reports/rewind")).unwrap();
        fs::create_dir_all(root.join(".rewind")).unwrap();
        fs::write(root.join("gradlew"), "#!/bin/sh\nexit 0\n").unwrap();
        fs::write(root.join("settings.gradle"), "rootProject.name = 'ac03'\n").unwrap();
        fs::write(root.join("build.gradle"), "// ac03\n").unwrap();
        fs::write(root.join("src/in.txt"), "in\n").unwrap();
        fs::write(root.join("build/removed/out.txt"), "removed-out\n").unwrap();
        fs::write(root.join("build/stale/out.txt"), "stale-out\n").unwrap();

        // 1. Oldest manifest carries removed producer outputs and stale consumer dependency/outputs.
        let older_fp_path = root.join("build/reports/rewind/cache-fingerprints.json");
        let older_fp = serde_json::json!({
            "schemaVersion": "rewind-cache-fingerprints/v1",
            "tasks": [
                {
                    "taskPath": ":removedProducer",
                    "inputFiles": [],
                    "outputFiles": ["build/removed/out.txt"],
                    "dependsOn": []
                },
                {
                    "taskPath": ":staleProducer",
                    "inputFiles": [],
                    "outputFiles": ["build/stale/out.txt"],
                    "dependsOn": []
                },
                {
                    "taskPath": ":consumer",
                    "inputFiles": [{ "path": "src/in.txt" }],
                    "outputFiles": ["build/stale/consumer.txt"],
                    "dependsOn": [":oldDep"]
                }
            ]
        });
        fs::write(&older_fp_path, serde_json::to_string_pretty(&older_fp).unwrap()).unwrap();
        set_test_file_mtime_offset_secs(&older_fp_path, 120);

        // 2. Intermediate sibling has ONLY empty explicit metadata arrays (has_dep_or_output_meta == false,
        //    has_explicit_dep_or_output_fields == true):
        //    - `:removedProducer` explicitly cleared both `declaredOutputs: []` and `dependsOn: []`.
        //    - `:consumer` explicitly cleared `declaredOutputs: []` while omitting `dependsOn` (`None`).
        let middle_path = root.join(".rewind/task-io-manifest.json");
        let middle_manifest = serde_json::json!({
            "tasks": [
                {
                    "taskPath": ":removedProducer",
                    "declaredInputs": [],
                    "declaredOutputs": [],
                    "dependsOn": []
                },
                {
                    "taskPath": ":consumer",
                    "declaredInputs": ["src/stale.txt"],
                    "declaredOutputs": []
                }
            ]
        });
        fs::write(&middle_path, serde_json::to_string_pretty(&middle_manifest).unwrap()).unwrap();
        set_test_file_mtime_offset_secs(&middle_path, 60);

        // 3. Newest primary has NO explicit outputFiles or dependsOn fields (`!primary_has_explicit_fields`).
        let newest_path = root.join("build/reports/rewind/task-io-manifest.json");
        let newest_manifest = serde_json::json!({
            "tasks": [
                {
                    "taskPath": ":consumer",
                    "declaredInputs": ["src/in.txt"]
                }
            ]
        });
        fs::write(&newest_path, serde_json::to_string_pretty(&newest_manifest).unwrap()).unwrap();
        set_test_file_mtime_offset_secs(&newest_path, 10);

        let cfg = VerifyInputsConfig {
            project_dir: root.to_path_buf(),
            task: ":consumer".to_string(),
            sandbox_mode: SandboxMode::Symlink,
            ..Default::default()
        };

        let mut seen_args = Vec::new();
        let report = verify_task_inputs_with_runner(&cfg, |inv| {
            seen_args = inv.args.clone();
            assert!(!inv.work_dir.join("build/removed/out.txt").exists());
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :consumer\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert!(report.passed);
        // Absent `dependsOn` on `:consumer` resolves independently from `older_fp`, while
        // `:removedProducer`'s explicit empty `declaredOutputs: []` in `middle_manifest` blocks
        // resurrection of `:removedProducer` from `older_fp`.
        assert!(seen_args.windows(2).any(|w| w == ["-x", ":oldDep"]), "{seen_args:?}");
        assert!(seen_args.windows(2).any(|w| w == ["-x", ":staleProducer"]), "{seen_args:?}");
        assert!(
            !seen_args.iter().any(|a| a == ":removedProducer"),
            "Intermediate empty-field sibling must block older removed producer: {seen_args:?}"
        );

        // Now verify when middle explicitly sets `dependsOn: []` on `:consumer` AND clears
        // `:staleProducer`, ALL collections are empty (`has_dep_or_output_meta == false`), yet
        // middle still blocks `:oldDep`, `:removedProducer`, and `:staleProducer` from `older_fp`.
        let middle_all_empty = serde_json::json!({
            "tasks": [
                {
                    "taskPath": ":removedProducer",
                    "declaredInputs": [],
                    "declaredOutputs": [],
                    "dependsOn": []
                },
                {
                    "taskPath": ":staleProducer",
                    "declaredInputs": [],
                    "declaredOutputs": [],
                    "dependsOn": []
                },
                {
                    "taskPath": ":consumer",
                    "declaredInputs": ["src/stale.txt"],
                    "declaredOutputs": [],
                    "dependsOn": []
                }
            ]
        });
        fs::write(&middle_path, serde_json::to_string_pretty(&middle_all_empty).unwrap()).unwrap();
        set_test_file_mtime_offset_secs(&middle_path, 60);

        let mut cleared_args = Vec::new();
        let cleared_report = verify_task_inputs_with_runner(&cfg, |inv| {
            cleared_args = inv.args.clone();
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :consumer\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert!(cleared_report.passed);
        assert!(
            !cleared_args
                .iter()
                .any(|a| a == ":oldDep" || a == ":removedProducer" || a == ":staleProducer"),
            "Intermediate all-empty sibling must override older non-empty fields: {cleared_args:?}"
        );
    }

    #[test]
    fn ac_gbn_04_normalizes_all_manifest_producer_and_dep_exclusions_to_absolute_paths() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("build/gen")).unwrap();
        fs::create_dir_all(root.join("build/reports/rewind")).unwrap();
        fs::write(root.join("gradlew"), "#!/bin/sh\nexit 0\n").unwrap();
        fs::write(root.join("settings.gradle"), "rootProject.name = 'ac04'\n").unwrap();
        fs::write(root.join("build.gradle"), "// ac04\n").unwrap();
        fs::write(root.join("src/in.txt"), "in\n").unwrap();
        fs::write(root.join("build/gen/a.txt"), "a\n").unwrap();
        fs::write(root.join("build/gen/b.txt"), "b\n").unwrap();

        let manifest = serde_json::json!({
            "tasks": [
                {
                    "taskPath": "prodA",
                    "declaredInputs": [],
                    "declaredOutputs": ["build/gen/a.txt"]
                },
                {
                    "taskPath": "sub:prodB",
                    "declaredInputs": [],
                    "declaredOutputs": ["build/gen/b.txt"]
                },
                {
                    "taskPath": "prep",
                    "declaredInputs": [],
                    "dependsOn": ["deepPrep", "nested:deep"]
                },
                {
                    "taskPath": "consumer",
                    "declaredInputs": ["src/in.txt"],
                    "dependsOn": ["prep", ":prep", "sub:prep"]
                }
            ]
        });
        fs::write(
            root.join("build/reports/rewind/task-io-manifest.json"),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();

        let cfg = VerifyInputsConfig {
            project_dir: root.to_path_buf(),
            task: "consumer".to_string(),
            sandbox_mode: SandboxMode::Symlink,
            ..Default::default()
        };

        let mut seen_args = Vec::new();
        let report = verify_task_inputs_with_runner(&cfg, |inv| {
            seen_args = inv.args.clone();
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :consumer\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert!(report.passed);

        let excluded: Vec<&str> = seen_args
            .windows(2)
            .filter_map(|w| (w[0] == "-x").then_some(w[1].as_str()))
            .collect();
        assert_eq!(
            excluded,
            vec![
                ":deepPrep",
                ":nested:deep",
                ":prep",
                ":prodA",
                ":sub:prep",
                ":sub:prodB",
            ],
            "All exclusions must be normalized to absolute `:...` Gradle paths and deduplicated: {seen_args:?}"
        );

        // Defense in depth: `append_common_verify_gradle_args` normalizes and deduplicates raw exclusions.
        let mut raw_args = Vec::new();
        append_common_verify_gradle_args(
            &mut raw_args,
            &[
                "prodA".to_string(),
                ":prodA".to_string(),
                "sub:prodB".to_string(),
                ":sub:prodB".to_string(),
            ],
            &["-x".to_string(), "prodA".to_string()],
        );
        let dedup_excluded: Vec<&str> = raw_args
            .windows(2)
            .filter_map(|w| (w[0] == "-x").then_some(w[1].as_str()))
            .collect();
        assert_eq!(dedup_excluded, vec![":sub:prodB", "prodA"]);
    }

    #[cfg(unix)]
    #[test]
    fn ad_gbn_01_preserves_unix_backslashes_and_normalizes_only_windows_paths() {
        let dir = tempfile::tempdir().unwrap();
        let proj = fs::canonicalize(dir.path()).unwrap();
        fs::create_dir_all(proj.join("sub")).unwrap();
        fs::create_dir_all(proj.join("build/dir")).unwrap();
        fs::create_dir_all(proj.join("build/reports/rewind")).unwrap();
        fs::write(proj.join("gradlew"), "#!/bin/sh\nexit 0\n").unwrap();
        fs::write(proj.join("settings.gradle"), "rootProject.name = 'ad01'\n").unwrap();
        fs::write(proj.join("build.gradle"), "// ad01\n").unwrap();

        let bs_rel = proj.join(r"sub/a\b.txt");
        let bs_lead = proj.join(r"\leading.txt");
        let bs_build_file = proj.join(r"build/dir\file.txt");
        let bs_scaffolding = proj.join(r"weird\settings.gradle");
        let dotgradle_literal = proj.join(r".gradle\secret.txt");
        let bs_undeclared = proj.join(r"sub/secret\file.txt");
        let bs_missing = proj.join(r"sub/miss\ing.txt");
        fs::write(&bs_rel, "bs-rel\n").unwrap();
        fs::write(&bs_lead, "bs-lead\n").unwrap();
        fs::write(&bs_build_file, "bs-build\n").unwrap();
        fs::write(&bs_scaffolding, "// weird\n").unwrap();
        fs::write(&dotgradle_literal, "not-dot-gradle-dir\n").unwrap();
        fs::write(&bs_undeclared, "secret\n").unwrap();
        fs::write(&bs_missing, "exists-in-proj\n").unwrap();

        // 1. Windows-formatted paths normalize '\' -> '/'; Unix paths keep '\' intact.
        assert_eq!(normalize_slash_path(r"C:\repo\src\in.txt"), "C:/repo/src/in.txt");
        assert_eq!(
            normalize_slash_path(r"\\server\share\dir\file.txt"),
            "//server/share/dir/file.txt"
        );
        assert_eq!(normalize_slash_path(r"sub/a\b.txt"), r"sub/a\b.txt");
        assert_eq!(normalize_slash_path(r"./\leading.txt"), r"\leading.txt");
        assert_eq!(normalize_slash_path(r"./.gitignore"), ".gitignore");

        // Windows absolute paths never resolve as project-relative on Unix and always escape sandbox.
        assert_eq!(
            to_project_relative(&proj, &proj, r"C:\repo\src\in.txt").unwrap(),
            None
        );
        assert!(build_or_settings_path_escapes_sandbox(r"C:\outside\build.gradle", None));
        assert!(build_or_settings_path_escapes_sandbox(
            r"\\server\share\build.gradle",
            None
        ));
        assert!(!build_or_settings_path_escapes_sandbox(r"weird\settings.gradle", None));

        // 2. Overlap detection does NOT conflate `build/dir` directory with literal file `build/dir\file.txt`.
        assert_eq!(
            classify_path_overlap("build/dir", r"build/dir\file.txt"),
            None
        );

        let manifest = serde_json::json!({
            "schemaVersion": "rewind-cache-fingerprints/v1",
            "tasks": [
                {
                    "taskPath": ":producer",
                    "inputFiles": [],
                    "outputDirs": ["build/dir"]
                },
                {
                    "taskPath": ":bsTask",
                    "inputFiles": [
                        { "path": r"sub/a\b.txt" },
                        r"./\leading.txt",
                        r"build/dir\file.txt",
                        r"C:\external\win.txt"
                    ]
                }
            ]
        });
        fs::write(
            proj.join("build/reports/rewind/cache-fingerprints.json"),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();

        let cfg = VerifyInputsConfig {
            project_dir: proj.clone(),
            task: ":bsTask".to_string(),
            sandbox_mode: SandboxMode::Symlink,
            gradle_args: vec!["-c".to_string(), r"weird\settings.gradle".to_string()],
            ..Default::default()
        };

        let report = verify_task_inputs_with_runner(&cfg, |inv| {
            assert!(inv.work_dir.join(r"sub/a\b.txt").is_file());
            assert!(inv.work_dir.join(r"\leading.txt").is_file());
            assert!(inv.work_dir.join(r"build/dir\file.txt").is_file());
            assert!(inv.work_dir.join(r"weird\settings.gradle").is_file());
            assert!(!inv.work_dir.join("C:").exists());
            assert!(!inv.work_dir.join("sub/a/b.txt").exists());
            assert!(inv.args.windows(2).any(|w| w == ["-c", r"weird\settings.gradle"]));
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :bsTask\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert!(report.passed);
        assert!(report.symlinked_inputs.contains(&r"sub/a\b.txt".to_string()));
        assert!(report.symlinked_inputs.contains(&r"\leading.txt".to_string()));
        assert!(report.symlinked_inputs.contains(&r"build/dir\file.txt".to_string()));
        assert!(report
            .symlinked_scaffolding
            .contains(&r"weird\settings.gradle".to_string()));

        // 3. Missing-input mapping & traced-read verification preserve Unix '\' without corrupting paths.
        let sbx = tempfile::tempdir().unwrap();
        let canon_sbx = fs::canonicalize(sbx.path()).unwrap();
        let stderr = format!(
            "java.nio.file.NoSuchFileException: {}/sub/miss\\ing.txt\n\
             java.nio.file.NoSuchFileException: {}/\\leading.txt\n",
            canon_sbx.display(),
            canon_sbx.display()
        );
        let mapped = map_missing_inputs(
            &proj,
            &proj,
            sbx.path(),
            &canon_sbx,
            None,
            ":bsTask",
            "",
            &stderr,
        );
        let mapped_paths: Vec<&str> = mapped.iter().map(|m| m.missing_path.as_str()).collect();
        assert!(mapped_paths.contains(&r"sub/miss\ing.txt"), "{mapped:?}");
        assert!(mapped_paths.contains(&r"\leading.txt"), "{mapped:?}");

        let ctx = load_declared_inputs_for_task(&proj, ":bsTask", None).unwrap();
        let staged = stage_verify_inputs_sandbox(&cfg, &proj, &ctx).unwrap();
        let trace_events = vec![
            TraceEvent {
                opcode: TraceOpcode::Open,
                pid: 1,
                event_id: 1,
                path: bs_rel.to_string_lossy().into_owned(),
                resolved_path: Some(bs_rel.to_string_lossy().into_owned()),
                truncated: false,
            },
            TraceEvent {
                opcode: TraceOpcode::Open,
                pid: 1,
                event_id: 2,
                path: bs_undeclared.to_string_lossy().into_owned(),
                resolved_path: Some(bs_undeclared.to_string_lossy().into_owned()),
                truncated: false,
            },
            TraceEvent {
                opcode: TraceOpcode::Open,
                pid: 1,
                event_id: 3,
                path: dotgradle_literal.to_string_lossy().into_owned(),
                resolved_path: Some(dotgradle_literal.to_string_lossy().into_owned()),
                truncated: false,
            },
        ];
        let undeclared =
            find_undeclared_traced_reads(&trace_events, &proj, &staged.allowlisted_entries)
                .unwrap();
        assert_eq!(
            undeclared,
            vec![
                r".gradle\secret.txt".to_string(),
                r"sub/secret\file.txt".to_string(),
            ]
        );
    }

    #[test]
    fn ad_gbn_02_fails_closed_when_input_file_resolves_to_directory_or_swapped_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let proj = fs::canonicalize(dir.path()).unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside_dir = outside.path().join("ext_secret_dir");
        fs::create_dir_all(&outside_dir).unwrap();
        fs::write(outside_dir.join("secret.txt"), "ext-secret\n").unwrap();

        fs::create_dir_all(proj.join("src/actual_dir")).unwrap();
        fs::create_dir_all(proj.join("src/explicit_dir")).unwrap();
        fs::create_dir_all(proj.join("shared/target_dir")).unwrap();
        fs::create_dir_all(proj.join("build/reports/rewind")).unwrap();
        fs::write(proj.join("gradlew"), "#!/bin/sh\nexit 0\n").unwrap();
        fs::write(proj.join("settings.gradle"), "rootProject.name = 'ad02'\n").unwrap();
        fs::write(proj.join("build.gradle"), "// ad02\n").unwrap();
        fs::write(proj.join("src/actual_dir/item.txt"), "nested\n").unwrap();
        fs::write(proj.join("src/explicit_dir/ok.txt"), "ok\n").unwrap();
        fs::write(proj.join("shared/target_dir/secret.txt"), "target-secret\n").unwrap();

        let cfg = VerifyInputsConfig {
            project_dir: proj.clone(),
            task: ":typedTask".to_string(),
            sandbox_mode: SandboxMode::Symlink,
            ..Default::default()
        };

        // 1. Direct directory placed inside `inputFiles` must fail closed.
        let direct_dir_manifest = serde_json::json!({
            "schemaVersion": "rewind-cache-fingerprints/v1",
            "tasks": [{
                "taskPath": ":typedTask",
                "inputFiles": ["src/actual_dir"]
            }]
        });
        let fp_path = proj.join("build/reports/rewind/cache-fingerprints.json");
        fs::write(&fp_path, serde_json::to_string_pretty(&direct_dir_manifest).unwrap()).unwrap();
        let err_direct = verify_task_inputs_with_runner(&cfg, |_| {
            panic!("runner must not execute when inputFiles resolves to a directory")
        })
        .unwrap_err()
        .to_string();
        assert!(err_direct.contains("resolves to directory"), "{err_direct}");

        // 2. External directory declared in `inputFiles` must also fail closed without allowlisting.
        let ext_dir_manifest = serde_json::json!({
            "schemaVersion": "rewind-cache-fingerprints/v1",
            "tasks": [{
                "taskPath": ":typedTask",
                "inputFiles": [outside_dir.to_string_lossy()]
            }]
        });
        fs::write(&fp_path, serde_json::to_string_pretty(&ext_dir_manifest).unwrap()).unwrap();
        let ctx_ext = load_declared_inputs_for_task(&proj, ":typedTask", None).unwrap();
        let err_ext = stage_verify_inputs_sandbox(&cfg, &proj, &ctx_ext)
            .err()
            .expect("external directory in inputFiles must fail closed")
            .to_string();
        assert!(err_ext.contains("resolves to directory"), "{err_ext}");

        // 3. Regular file replaced with a symlink to a directory (internal or external) fails closed,
        //    even when the parent directory is explicitly listed in `inputDirs`.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let swapped = proj.join("src/explicit_dir/was_file.txt");
            symlink(proj.join("shared/target_dir"), &swapped).unwrap();

            let swapped_manifest = serde_json::json!({
                "schemaVersion": "rewind-cache-fingerprints/v1",
                "tasks": [{
                    "taskPath": ":typedTask",
                    "inputFiles": ["src/explicit_dir/was_file.txt"],
                    "inputDirs": ["src/explicit_dir"]
                }]
            });
            fs::write(&fp_path, serde_json::to_string_pretty(&swapped_manifest).unwrap()).unwrap();
            let err_swap = verify_task_inputs_with_runner(&cfg, |_| {
                panic!("runner must not execute when symlinked inputFiles points to directory")
            })
            .unwrap_err()
            .to_string();
            assert!(err_swap.contains("resolves to directory"), "{err_swap}");
            fs::remove_file(&swapped).unwrap();

            // External symlink target from `inputFiles` also fails closed.
            let ext_sym = proj.join("src/sym_to_outside");
            symlink(&outside_dir, &ext_sym).unwrap();
            let ext_sym_manifest = serde_json::json!({
                "schemaVersion": "rewind-cache-fingerprints/v1",
                "tasks": [{
                    "taskPath": ":typedTask",
                    "inputFiles": ["src/sym_to_outside"]
                }]
            });
            fs::write(&fp_path, serde_json::to_string_pretty(&ext_sym_manifest).unwrap()).unwrap();
            let err_ext_sym = verify_task_inputs_with_runner(&cfg, |_| unreachable!())
                .unwrap_err()
                .to_string();
            assert!(err_ext_sym.contains("resolves to directory"), "{err_ext_sym}");
            fs::remove_file(&ext_sym).unwrap();
        }

        // 4. Explicit `inputDirs` continues to allow recursive directory staging cleanly.
        let explicit_dir_manifest = serde_json::json!({
            "schemaVersion": "rewind-cache-fingerprints/v1",
            "tasks": [{
                "taskPath": ":typedTask",
                "inputFiles": [],
                "inputDirs": ["src/explicit_dir"]
            }]
        });
        fs::write(&fp_path, serde_json::to_string_pretty(&explicit_dir_manifest).unwrap()).unwrap();
        let report_ok = verify_task_inputs_with_runner(&cfg, |inv| {
            assert!(inv.work_dir.join("src/explicit_dir/ok.txt").is_file());
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :typedTask\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert!(report_ok.passed);
    }

    #[cfg(unix)]
    #[test]
    fn ad_gbn_05_trace_preserves_missing_leaf_parent_and_marks_ambiguous_resolutions_incomplete() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let proj = fs::canonicalize(dir.path()).unwrap();
        fs::create_dir_all(proj.join("declared")).unwrap();
        fs::create_dir_all(proj.join("secret")).unwrap();
        fs::write(proj.join("declared/ok.txt"), "ok\n").unwrap();

        // 1. Missing final component under symlink parent captured at trace time retains its
        //    access-time target even after the symlink is repointed to `declared`.
        let link_dir = proj.join("link_dir");
        symlink(proj.join("secret"), &link_dir).unwrap();
        let access_req = link_dir.join("missing.txt");
        let access_res = proj.join("secret/missing.txt");

        let missing_leaf_events = vec![TraceEvent {
            opcode: TraceOpcode::Stat,
            pid: 1,
            event_id: 1,
            path: access_req.to_string_lossy().into_owned(),
            resolved_path: Some(access_res.to_string_lossy().into_owned()),
            truncated: false,
        }];

        // Repoint `link_dir` -> `declared` BEFORE running verification.
        fs::remove_file(&link_dir).unwrap();
        symlink(proj.join("declared"), &link_dir).unwrap();

        let allow = BTreeMap::from([(
            fs::canonicalize(proj.join("declared")).unwrap(),
            AllowlistEntryKind::Directory,
        )]);
        let undeclared =
            find_undeclared_traced_reads(&missing_leaf_events, &proj, &allow).unwrap();
        assert_eq!(undeclared, vec!["secret/missing.txt".to_string()]);

        // 2. Unresolved symlink / realpath markers from native tracer mark read analysis incomplete
        //    and fail `find_undeclared_traced_reads`, while write-only events do not.
        for marker in ["<unresolved-symlink>", "<unresolved-realpath>"] {
            let mut ring = Vec::new();
            let req_path = format!("{}/declared/dangling", proj.display());
            let mut payload = Vec::new();
            payload.extend_from_slice(req_path.as_bytes());
            payload.push(0);
            payload.extend_from_slice(marker.as_bytes());
            let n_slots = payload.len().div_ceil(TRACE_RING_SLOT_PATH_CAP);
            ring.extend_from_slice(&build_trace_header(
                0,
                0,
                n_slots as u64,
                0,
                n_slots as u64,
            ));
            let chunks: Vec<&[u8]> = payload.chunks(TRACE_RING_SLOT_PATH_CAP).collect();
            for (idx, chunk) in chunks.iter().enumerate() {
                let op = if idx == 0 {
                    TraceOpcode::Stat as u8
                } else {
                    TRACE_OP_CONT
                };
                let flags = TRACE_FLAG_COMMITTED
                    | if idx + 1 < chunks.len() {
                        TRACE_FLAG_MORE
                    } else {
                        0
                    };
                ring.extend_from_slice(&build_trace_slot(op, flags, 77, 1, chunk));
            }
            let (_hdr, events) = TraceRingReader::decode_bytes(&ring).unwrap();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].resolved_path.as_deref(), Some(marker));

            let analysis = analyze_traced_reads(&events, &proj, &allow);
            assert!(analysis.incomplete, "marker {marker} must mark incomplete");
            assert_eq!(analysis.unresolved_reads, vec![req_path.clone()]);
            assert!(find_undeclared_traced_reads(&events, &proj, &allow).is_err());

            let write_only = vec![TraceEvent {
                opcode: TraceOpcode::OpenWrite,
                pid: 77,
                event_id: 2,
                path: req_path,
                resolved_path: Some(marker.to_string()),
                truncated: false,
            }];
            assert!(find_undeclared_traced_reads(&write_only, &proj, &allow)
                .unwrap()
                .is_empty());
        }

        // 3. Fallback resolution (resolved_path: None) hitting a dangling symlink on disk
        //    must also mark verification evidence incomplete instead of allowlisting it.
        let dangling_in_declared = proj.join("declared/dangling_link");
        symlink(proj.join("secret/nonexistent.txt"), &dangling_in_declared).unwrap();
        let fallback_dangling = vec![TraceEvent {
            opcode: TraceOpcode::Stat,
            pid: 88,
            event_id: 1,
            path: dangling_in_declared.to_string_lossy().into_owned(),
            resolved_path: None,
            truncated: false,
        }];
        let fallback_analysis = analyze_traced_reads(&fallback_dangling, &proj, &allow);
        assert!(fallback_analysis.incomplete);
        assert_eq!(
            fallback_analysis.unresolved_reads,
            vec![dangling_in_declared.to_string_lossy().into_owned()]
        );
        assert!(find_undeclared_traced_reads(&fallback_dangling, &proj, &allow).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn ae_gbn_03_preserves_allowlist_entry_kind_against_post_execution_mutations() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let proj = fs::canonicalize(dir.path()).unwrap();
        fs::create_dir_all(proj.join("src/declared_dir")).unwrap();
        fs::create_dir_all(proj.join("shared")).unwrap();
        fs::create_dir_all(proj.join("build/reports/rewind")).unwrap();
        fs::write(proj.join("gradlew"), "#!/bin/sh\nexit 0\n").unwrap();
        fs::write(proj.join("settings.gradle"), "rootProject.name = 'ae03'\n").unwrap();
        fs::write(proj.join("build.gradle"), "// ae03\n").unwrap();

        let decl_file = proj.join("src/declared_file");
        let replaced_with_dir = proj.join("src/mutated_entry");
        let deleted_file = proj.join("src/deleted_file");
        let link_file = proj.join("src/link_file");
        let link_target = proj.join("shared/allowed_target.txt");
        let dir_child = proj.join("src/declared_dir/item.txt");
        let secret_file = proj.join("shared/secret.txt");

        fs::write(&decl_file, "file-ok\n").unwrap();
        fs::write(&replaced_with_dir, "was-a-file\n").unwrap();
        fs::write(&deleted_file, "deleted-later\n").unwrap();
        fs::write(&link_target, "target-ok\n").unwrap();
        symlink(&link_target, &link_file).unwrap();
        fs::write(&dir_child, "dir-item\n").unwrap();
        fs::write(&secret_file, "secret\n").unwrap();

        let manifest = serde_json::json!({
            "schemaVersion": "rewind-cache-fingerprints/v1",
            "tasks": [{
                "taskPath": ":ae03Task",
                "inputFiles": [
                    "src/declared_file",
                    "src/mutated_entry",
                    "src/deleted_file",
                    "src/link_file"
                ],
                "inputDirs": ["src/declared_dir"]
            }]
        });
        fs::write(
            proj.join("build/reports/rewind/cache-fingerprints.json"),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();

        let cfg = VerifyInputsConfig {
            project_dir: proj.clone(),
            task: ":ae03Task".to_string(),
            sandbox_mode: SandboxMode::Symlink,
            ..Default::default()
        };
        let ctx = load_declared_inputs_for_task(&proj, ":ae03Task", None).unwrap();
        let staged = stage_verify_inputs_sandbox(&cfg, &proj, &ctx).unwrap();

        assert_eq!(
            staged.allowlisted_entries.get(&decl_file),
            Some(&AllowlistEntryKind::RegularFile)
        );
        assert_eq!(
            staged.allowlisted_entries.get(&replaced_with_dir),
            Some(&AllowlistEntryKind::RegularFile)
        );
        assert_eq!(
            staged.allowlisted_entries.get(&deleted_file),
            Some(&AllowlistEntryKind::RegularFile)
        );
        assert_eq!(
            staged.allowlisted_entries.get(&link_file),
            Some(&AllowlistEntryKind::RegularFile)
        );
        assert_eq!(
            staged.allowlisted_entries.get(&link_target),
            Some(&AllowlistEntryKind::RegularFile)
        );
        assert_eq!(
            staged.allowlisted_entries.get(&proj.join("src/declared_dir")),
            Some(&AllowlistEntryKind::Directory)
        );

        // Mutate the workspace AFTER staging (simulating in-task mutations before trace analysis):
        // 1. Replace `src/mutated_entry` (was RegularFile) with a directory containing `secret.txt`.
        fs::remove_file(&replaced_with_dir).unwrap();
        fs::create_dir_all(&replaced_with_dir).unwrap();
        let injected_descendant = replaced_with_dir.join("secret.txt");
        fs::write(&injected_descendant, "injected\n").unwrap();

        // 2. Delete `src/deleted_file` (was RegularFile) and probe a nonexistent descendant under it.
        fs::remove_file(&deleted_file).unwrap();
        let deleted_descendant = deleted_file.join("ghost.txt");

        // 3. Repoint `src/link_file` -> `shared/secret.txt`.
        fs::remove_file(&link_file).unwrap();
        symlink(&secret_file, &link_file).unwrap();

        // 4. Remove `src/declared_dir` post-execution; pre-execution Directory kind still allows its child.
        fs::remove_dir_all(proj.join("src/declared_dir")).unwrap();

        let events = vec![
            TraceEvent {
                opcode: TraceOpcode::Open,
                pid: 1,
                event_id: 1,
                path: decl_file.to_string_lossy().into_owned(),
                resolved_path: Some(decl_file.to_string_lossy().into_owned()),
                truncated: false,
            },
            TraceEvent {
                opcode: TraceOpcode::Open,
                pid: 1,
                event_id: 2,
                path: injected_descendant.to_string_lossy().into_owned(),
                resolved_path: Some(injected_descendant.to_string_lossy().into_owned()),
                truncated: false,
            },
            TraceEvent {
                opcode: TraceOpcode::Stat,
                pid: 1,
                event_id: 3,
                path: deleted_descendant.to_string_lossy().into_owned(),
                resolved_path: Some(deleted_descendant.to_string_lossy().into_owned()),
                truncated: false,
            },
            TraceEvent {
                opcode: TraceOpcode::Open,
                pid: 1,
                event_id: 4,
                path: link_file.to_string_lossy().into_owned(),
                resolved_path: Some(secret_file.to_string_lossy().into_owned()),
                truncated: false,
            },
            TraceEvent {
                opcode: TraceOpcode::Open,
                pid: 1,
                event_id: 5,
                path: dir_child.to_string_lossy().into_owned(),
                resolved_path: Some(dir_child.to_string_lossy().into_owned()),
                truncated: false,
            },
        ];

        let undeclared =
            find_undeclared_traced_reads(&events, &proj, &staged.allowlisted_entries).unwrap();
        assert_eq!(
            undeclared,
            vec![
                "shared/secret.txt".to_string(),
                "src/deleted_file/ghost.txt".to_string(),
                "src/mutated_entry/secret.txt".to_string(),
            ]
        );
    }

    #[test]
    fn ae_gbn_04_reconciles_overlapping_output_files_and_output_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let proj = fs::canonicalize(dir.path()).unwrap();
        fs::create_dir_all(proj.join("build/gen")).unwrap();
        fs::create_dir_all(proj.join("build/empty_gen")).unwrap();
        fs::create_dir_all(proj.join("build/reports/rewind")).unwrap();
        fs::write(proj.join("gradlew"), "#!/bin/sh\nexit 0\n").unwrap();
        fs::write(proj.join("settings.gradle"), "rootProject.name = 'ae04'\n").unwrap();
        fs::write(proj.join("build.gradle"), "// ae04\n").unwrap();
        fs::write(proj.join("build/gen/used.txt"), "generated\n").unwrap();

        let manifest = serde_json::json!({
            "schemaVersion": "rewind-cache-fingerprints/v1",
            "tasks": [
                {
                    "taskPath": ":producer",
                    "inputFiles": [],
                    "outputFiles": ["build/gen", "build/gen/used.txt"],
                    "outputDirs": ["./build/gen/"]
                },
                {
                    "taskPath": ":emptyDirProducer",
                    "inputFiles": [],
                    "outputFiles": ["build/empty_gen"],
                    "outputDirs": ["./build/empty_gen/"]
                },
                {
                    "taskPath": ":consumer",
                    "inputFiles": ["build/gen/used.txt"],
                    "inputDirs": ["build/gen"],
                    "dependsOn": [":producer"]
                },
                {
                    "taskPath": ":dirOnlyConsumer",
                    "inputFiles": [],
                    "inputDirs": ["build/empty_gen"],
                    "dependsOn": [":emptyDirProducer"]
                }
            ]
        });
        let manifest_path = proj.join("build/reports/rewind/cache-fingerprints.json");
        fs::write(
            &manifest_path,
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();

        let parsed = parse_fingerprints_or_manifest(&manifest_path).unwrap();
        let parsed_producer_outs = parsed[":producer"].outputs.as_ref().unwrap();
        assert_eq!(
            parsed_producer_outs.files,
            BTreeSet::from(["build/gen/used.txt".to_string()])
        );
        assert_eq!(
            parsed_producer_outs.dirs,
            BTreeSet::from(["build/gen/".to_string()])
        );
        let parsed_empty_outs = parsed[":emptyDirProducer"].outputs.as_ref().unwrap();
        assert!(parsed_empty_outs.files.is_empty(), "{:?}", parsed_empty_outs.files);
        assert_eq!(
            parsed_empty_outs.dirs,
            BTreeSet::from(["build/empty_gen/".to_string()])
        );

        let dir_only_ctx = load_declared_inputs_for_task(&proj, ":dirOnlyConsumer", None).unwrap();
        assert!(
            dir_only_ctx.upstream_output_files.is_empty(),
            "Directory in outputDirs must not remain in upstream_output_files: {:?}",
            dir_only_ctx.upstream_output_files
        );
        assert_eq!(dir_only_ctx.upstream_output_dirs, vec!["build/empty_gen/".to_string()]);

        let ctx = load_declared_inputs_for_task(&proj, ":consumer", None).unwrap();
        assert_eq!(
            ctx.upstream_output_files,
            vec!["build/gen/used.txt".to_string()],
            "Reconciled outputFiles should exclude the directory entry while preserving child regular files"
        );
        assert_eq!(ctx.upstream_output_dirs, vec!["build/gen/".to_string()]);

        let cfg = VerifyInputsConfig {
            project_dir: proj.clone(),
            task: ":consumer".to_string(),
            sandbox_mode: SandboxMode::Symlink,
            ..Default::default()
        };
        let report = verify_task_inputs_with_runner(&cfg, |inv| {
            assert!(inv.work_dir.join("build/gen/used.txt").is_file());
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :consumer\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert!(report.passed);
    }

    #[test]
    fn af_gbn_05_rejects_canonical_containment_and_sandbox_inside_staged_source() {
        let dir = tempfile::tempdir().unwrap();
        let proj = fs::canonicalize(dir.path()).unwrap();
        let inputs_dir = proj.join("inputs");
        fs::create_dir_all(inputs_dir.join("sub")).unwrap();
        fs::write(inputs_dir.join("sub/data.txt"), "payload\n").unwrap();

        // 1. copy_dir_private and stage_private_copy reject destination nested inside canonical source.
        let nested_dst = inputs_dir.join("sub/nested_copy");
        let mut ancestors = BTreeSet::new();
        let err_nested = copy_dir_private(&inputs_dir, &nested_dst, &mut ancestors).unwrap_err();
        assert!(
            err_nested.to_string().contains("contain each other"),
            "unexpected error for dst inside src: {err_nested}"
        );
        assert!(
            !nested_dst.exists(),
            "containment rejection must fail before creating destination directory"
        );

        let sandbox_inside_src = inputs_dir.join("sandbox_inside");
        fs::create_dir_all(&sandbox_inside_src).unwrap();
        let canon_sandbox_inside = fs::canonicalize(&sandbox_inside_src).unwrap();
        let err_stage = stage_private_copy(
            &inputs_dir,
            &sandbox_inside_src,
            &canon_sandbox_inside,
            Path::new("staged_copy"),
            true,
        )
        .unwrap_err();
        assert!(
            err_stage.to_string().contains("contain each other"),
            "unexpected error for sandbox inside staged src: {err_stage}"
        );
        assert!(!sandbox_inside_src.join("staged_copy").exists());

        // 2. Canonical source inside destination is also rejected before copying.
        let child_src = sandbox_inside_src.join("inner_src");
        fs::create_dir_all(&child_src).unwrap();
        let err_parent_dst = stage_private_copy(
            &child_src,
            &inputs_dir,
            &inputs_dir,
            Path::new("sandbox_inside"),
            true,
        )
        .unwrap_err();
        assert!(
            err_parent_dst.to_string().contains("contain each other"),
            "unexpected error for src inside dst: {err_parent_dst}"
        );

        // 3. Symlink inside staged source pointing to parent of destination cannot recurse infinitely.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let outside_sandbox = tempfile::tempdir().unwrap();
            let canon_outside_sandbox = fs::canonicalize(outside_sandbox.path()).unwrap();
            let sym_src_dir = proj.join("sym_inputs");
            fs::create_dir_all(&sym_src_dir).unwrap();
            symlink(&canon_outside_sandbox, sym_src_dir.join("escape_to_sandbox_root")).unwrap();

            let err_sym = stage_private_copy(
                &sym_src_dir,
                outside_sandbox.path(),
                &canon_outside_sandbox,
                Path::new("staged_sym"),
                true,
            )
            .unwrap_err();
            assert!(
                err_sym.to_string().contains("contain each other"),
                "unexpected error for symlinked containment: {err_sym}"
            );

            // 4. stage_verify_inputs_sandbox refuses creating a sandbox when a staged source resolves to temp_dir()
            //    or when temp root lies inside a staged source directory.
            let link_to_tmp = proj.join("tmp_input_link");
            symlink(std::env::temp_dir(), &link_to_tmp).unwrap();
            let cfg_tmp_link = VerifyInputsConfig {
                project_dir: proj.clone(),
                task: ":custom".to_string(),
                sandbox_mode: SandboxMode::Symlink,
                ..Default::default()
            };
            let ctx_tmp_link = TaskManifestContext {
                manifest_path: proj.join("manifest.json"),
                resolved_task_path: ":custom".to_string(),
                declared_input_files: Vec::new(),
                declared_input_dirs: vec!["tmp_input_link".to_string()],
                empty_input_dirs: Vec::new(),
                upstream_tasks: Vec::new(),
                upstream_output_files: Vec::new(),
                upstream_output_dirs: Vec::new(),
            };
            let err_sandbox_in_tmp =
                stage_verify_inputs_sandbox(&cfg_tmp_link, &proj, &ctx_tmp_link)
                    .err()
                    .expect("expected sandbox inside staged tmp link to fail");
            assert!(
                err_sandbox_in_tmp
                    .to_string()
                    .contains("inside staged source directory"),
                "unexpected error when staged source contains std::env::temp_dir(): {err_sandbox_in_tmp}"
            );
        }

        // 5. ensure_sandbox_temp_root_outside_sources rejects temp root inside project_dir or staged input dir.
        let ctx_normal = TaskManifestContext {
            manifest_path: proj.join("manifest.json"),
            resolved_task_path: ":custom".to_string(),
            declared_input_files: Vec::new(),
            declared_input_dirs: vec!["inputs".to_string()],
            empty_input_dirs: Vec::new(),
            upstream_tasks: Vec::new(),
            upstream_output_files: Vec::new(),
            upstream_output_dirs: Vec::new(),
        };
        let err_temp_in_inputs = ensure_sandbox_temp_root_outside_sources(
            &inputs_dir.join("sub"),
            &proj,
            &proj,
            &ctx_normal,
            &[],
        )
        .unwrap_err();
        assert!(
            err_temp_in_inputs
                .to_string()
                .contains("inside staged source directory"),
            "{err_temp_in_inputs}"
        );
    }

    #[test]
    fn ag_stat_09_inspect_target_task_execution_handles_task_names_with_spaces() {
        assert_eq!(
            inspect_target_task_execution(
                ":generate sources",
                Some(":generate sources"),
                "> Task :generate sources\nBUILD SUCCESSFUL\n",
                "",
            ),
            TargetTaskExecution::Executed
        );
        assert_eq!(
            inspect_target_task_execution(
                ":sub:generate sources",
                Some(":sub:generate sources"),
                "\x1b[1m> Task :sub:generate sources\x1b[0m\n",
                "",
            ),
            TargetTaskExecution::Executed
        );
        assert_eq!(
            inspect_target_task_execution(
                "generate sources",
                None,
                "> Task :sub:generate sources\n",
                "",
            ),
            TargetTaskExecution::Executed
        );
        assert_eq!(
            inspect_target_task_execution(
                ":generate sources",
                Some(":generate sources"),
                "> Task :generate sources UP-TO-DATE\n",
                "",
            ),
            TargetTaskExecution::NotExecuted("UP-TO-DATE".to_string())
        );
        assert_eq!(
            inspect_target_task_execution(
                ":generate sources",
                Some(":generate sources"),
                "> Task :generate sources FROM-CACHE\n",
                "",
            ),
            TargetTaskExecution::NotExecuted("FROM-CACHE".to_string())
        );
        assert_eq!(
            inspect_target_task_execution(
                ":generate sources",
                Some(":generate sources"),
                "> Task :generate sources\n",
                "> Task :generate sources NO-SOURCE\n",
            ),
            TargetTaskExecution::NotExecuted("NO-SOURCE".to_string())
        );
        assert_eq!(
            inspect_target_task_execution(
                ":generate sources",
                Some(":generate sources"),
                "> Task :generate sources SKIPPED\n> Task :generate sources\n",
                "",
            ),
            TargetTaskExecution::NotExecuted("SKIPPED".to_string())
        );
        assert_eq!(
            inspect_target_task_execution(
                ":generate",
                Some(":generate"),
                "> Task :generate sources\n",
                "",
            ),
            TargetTaskExecution::Missing
        );

        let proj = tempfile::tempdir().unwrap();
        let manifest_path = proj.path().join("manifest.json");
        let cfg = VerifyInputsConfig {
            project_dir: proj.path().to_path_buf(),
            task: ":generate sources".to_string(),
            ..Default::default()
        };
        let passed_report = build_verify_inputs_report(
            &cfg,
            proj.path(),
            proj.path(),
            proj.path(),
            SandboxMode::Symlink,
            &manifest_path,
            ":generate sources",
            vec!["src/in.txt".to_string()],
            vec!["src/in.txt".to_string()],
            Vec::new(),
            GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :generate sources\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            },
            None,
        );
        assert!(passed_report.passed, "{passed_report:?}");
        assert!(!passed_report.inconclusive);
    }

    #[test]
    fn ah_stat_11_macos_private_prefix_aliases_respect_host_os_and_equivalence() {
        // Explicit non-macOS mode suppresses synthetic `/private` <-> `/tmp|/var|/etc` aliasing.
        for p in [
            "/tmp/ah_stat_11_missing/a.txt",
            "/var/folders/ah_stat_11_missing/a.txt",
            "/etc/ah_stat_11_missing",
            "/private/tmp/ah_stat_11_missing/a.txt",
            "/private/var/folders/ah_stat_11_missing/a.txt",
            "/private/etc/ah_stat_11_missing",
        ] {
            let path = Path::new(p);
            assert_eq!(swap_macos_private_prefix_with(path, Some(false)), None, "{p}");
            assert_eq!(
                recorded_resolved_aliases_with(path, Some(false)),
                vec![path.to_path_buf()],
                "{p}"
            );
            assert!(
                !macos_path_aliases_with(path, Some(false))
                    .iter()
                    .any(|alias| alias != path),
                "unexpected alias for non-existent path on non-macOS: {p}"
            );
        }

        // Traced reads on non-macOS: `/var/proj/secret.txt` in allowlist MUST NOT allow reading
        // `/private/var/proj/secret.txt`, and reads under `/tmp/proj/...` must NOT be treated as
        // inside `/private/tmp/proj` (deterministic on both macOS and Linux).
        let proj_var = Path::new("/private/var/ah_stat_11_proj");
        let allow_var = BTreeMap::from([(
            PathBuf::from("/var/ah_stat_11_proj/secret.txt"),
            AllowlistEntryKind::RegularFile,
        )]);
        let evs_resolved = vec![TraceEvent {
            opcode: TraceOpcode::Open,
            pid: 1,
            event_id: 1,
            path: "/private/var/ah_stat_11_proj/secret.txt".to_string(),
            resolved_path: Some("/private/var/ah_stat_11_proj/secret.txt".to_string()),
            truncated: false,
        }];
        let evs_fallback = vec![TraceEvent {
            opcode: TraceOpcode::Open,
            pid: 1,
            event_id: 2,
            path: "/private/var/ah_stat_11_proj/secret.txt".to_string(),
            resolved_path: None,
            truncated: false,
        }];

        let linux_res_rec =
            analyze_traced_reads_with_macos_aliases(&evs_resolved, proj_var, &allow_var, Some(false));
        assert_eq!(linux_res_rec.undeclared_reads, vec!["secret.txt".to_string()]);
        let linux_res_fb =
            analyze_traced_reads_with_macos_aliases(&evs_fallback, proj_var, &allow_var, Some(false));
        assert_eq!(linux_res_fb.undeclared_reads, vec!["secret.txt".to_string()]);

        // With macOS `/private` aliases active (`Some(true)`), both paths refer to the same file.
        let macos_res_rec =
            analyze_traced_reads_with_macos_aliases(&evs_resolved, proj_var, &allow_var, Some(true));
        assert!(macos_res_rec.undeclared_reads.is_empty(), "{macos_res_rec:?}");
        let macos_res_fb =
            analyze_traced_reads_with_macos_aliases(&evs_fallback, proj_var, &allow_var, Some(true));
        assert!(macos_res_fb.undeclared_reads.is_empty(), "{macos_res_fb:?}");

        // `/tmp/proj` vs `/private/tmp/proj` read isolation on non-macOS.
        let proj_tmp = Path::new("/private/tmp/ah_stat_11_proj");
        let tmp_ev = vec![TraceEvent {
            opcode: TraceOpcode::Open,
            pid: 2,
            event_id: 1,
            path: "/tmp/ah_stat_11_proj/external.txt".to_string(),
            resolved_path: Some("/tmp/ah_stat_11_proj/external.txt".to_string()),
            truncated: false,
        }];
        let linux_outside = analyze_traced_reads_with_macos_aliases(
            &tmp_ev,
            proj_tmp,
            &BTreeMap::new(),
            Some(false),
        );
        assert!(linux_outside.undeclared_reads.is_empty(), "{linux_outside:?}");
        let macos_inside = analyze_traced_reads_with_macos_aliases(
            &tmp_ev,
            proj_tmp,
            &BTreeMap::new(),
            Some(true),
        );
        assert_eq!(macos_inside.undeclared_reads, vec!["external.txt".to_string()]);

        // Default host behavior: only swap on macOS or when roots are filesystem-equivalent.
        let host_swapped = swap_macos_private_prefix(Path::new("/tmp/ah_stat_11_host"));
        if cfg!(target_os = "macos") {
            assert_eq!(
                host_swapped.as_deref(),
                Some(Path::new("/private/tmp/ah_stat_11_host"))
            );
        } else if !is_verified_macos_private_prefix_equivalent("tmp") {
            assert_eq!(host_swapped, None);
        }
    }
}
