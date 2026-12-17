//! Build-cache relocatability verifier.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::OsString;
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::artifact_diff::{
    diff_artifacts, remediation_for_category, ArtifactDiffKind, ArtifactDiffReport,
    ArtifactEntryDiff, DiffCategory, EntryDiffKind,
};

/// Invocation parameters passed to a Gradle runner (real `gradlew` or mock in tests).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GradleInvocation {
    pub work_dir: PathBuf,
    pub args: Vec<String>,
}

/// Captured output from a single Gradle invocation.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GradleInvocationOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Per-output comparison result between two build workspaces.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutputArtifactDiff {
    pub relative_path: String,
    pub identical: bool,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report: Option<ArtifactDiffReport>,
    pub categories: Vec<DiffCategory>,
    pub summary: String,
}

/// Aggregated output comparison across all inspected build outputs.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct OutputComparisonSummary {
    pub all_identical: bool,
    pub diffs: Vec<OutputArtifactDiff>,
    pub categories: Vec<DiffCategory>,
    pub remediations: Vec<String>,
    pub embedded_absolute_path: bool,
}

/// Configuration for the 3-run build-cache relocatability proof (`verify_build_cache`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifyCacheConfig {
    pub project_dir: PathBuf,
    pub tasks: Vec<String>,
    #[serde(default)]
    pub output_paths: Vec<String>,
    #[serde(default)]
    pub gradle_args: Vec<String>,
    #[serde(default = "default_max_diff_entries")]
    pub max_diff_entries: usize,
}

impl Default for VerifyCacheConfig {
    fn default() -> Self {
        Self {
            project_dir: PathBuf::from("."),
            tasks: vec!["build".to_string()],
            output_paths: Vec::new(),
            gradle_args: Vec::new(),
            max_diff_entries: default_max_diff_entries(),
        }
    }
}

/// Summary of a single Gradle build step within [`VerifyCacheReport`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheVerifyRunSummary {
    pub label: String,
    pub work_dir: String,
    pub args: Vec<String>,
    pub exit_code: i32,
    pub from_cache_tasks: Vec<String>,
}

/// Verdict of the build-cache relocatability verification.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheRelocationVerdict {
    /// dirB got at least one FROM-CACHE hit and every compared output matched the clean build.
    Relocatable,
    /// The cache did not relocate: dirB missed entries dirA stored, the restored build failed,
    /// an output was missing, or an output embeds an absolute workspace path.
    NotRelocatable,
    /// Cache keys relocated (FROM-CACHE hits in dirB), but restored outputs differ from a clean
    /// build in content without an embedded path: a reproducibility defect, not a relocation one.
    NotReproducible,
    /// Nothing was proven: no FROM-CACHE hit and nothing stored, or no outputs were compared.
    #[default]
    Inconclusive,
}

/// Result of the 3-run build-cache relocatability verification.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifyCacheReport {
    /// `true` only when `verdict == relocatable`.
    pub relocatable: bool,
    #[serde(default)]
    pub verdict: CacheRelocationVerdict,
    /// Why the verdict is not `relocatable` (absent when relocatable).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict_reason: Option<String>,
    /// Number of cache entries dirA stored in the isolated local build cache.
    #[serde(default)]
    pub cache_entries_stored: usize,
    /// Outputs compared between cached dirB and clean dirB_clean.
    #[serde(default)]
    pub compared_outputs: usize,
    /// Outputs that were byte-identical (only differing outputs are listed in `diffs`).
    #[serde(default)]
    pub identical_outputs: usize,
    /// Outputs that differ from the clean build without an embedded absolute path
    /// (timestamps or other non-deterministic content).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub non_reproducible_outputs: Vec<String>,
    pub from_cache_observed: bool,
    pub embedded_absolute_path: bool,
    pub cache_dir: String,
    pub dir_a: String,
    pub dir_b: String,
    pub dir_b_clean: String,
    pub runs: Vec<CacheVerifyRunSummary>,
    pub diffs: Vec<OutputArtifactDiff>,
    pub categories: Vec<DiffCategory>,
    pub remediations: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_detail: Option<String>,
    pub summary: String,
}

const fn default_max_diff_entries() -> usize {
    64
}

static TEMP_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

/// RAII temporary directory guard removed on drop (avoids `tempfile` in non-test builds).
pub(crate) struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    pub(crate) fn new(prefix: &str) -> Result<Self> {
        let seq = TEMP_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("rewind-{prefix}-{pid}-{seq}"));
        if path.exists() {
            let _ = fs::remove_dir_all(&path);
        }
        fs::create_dir_all(&path)
            .with_context(|| format!("failed to create temp dir '{}'", path.display()))?;
        Ok(Self { path })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

pub(crate) fn is_project_dir(root: &Path, dir: &Path) -> bool {
    if dir == root {
        return true;
    }
    dir.strip_prefix(root)
        .is_ok_and(|rel| !rel.iter().any(|part| part == "src"))
        && ["build.gradle", "build.gradle.kts", "pom.xml", "Cargo.toml"]
            .iter()
            .any(|script| dir.join(script).is_file())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ProjectCopyMode {
    CleanBuild,
    PreserveIncrementalState,
}

fn is_rewind_internal_component(name: &str) -> bool {
    matches!(
        name,
        ".rewind" | ".rewind-rt" | ".rewind-gradle-home" | ".rewind-jdk-manifest.json"
    ) || (name.starts_with(".rewind-syscalls-") && name.ends_with(".strace"))
}

/// Shared source-tree exclusions applied consistently to both clean and incremental copies.
/// Preserves `.git` and source/dependency lockfiles (e.g. `versions.lock`) across modes.
fn should_skip_shared_source_entry(
    root: &Path,
    path: &Path,
    is_dir: bool,
    is_symlink: Option<bool>,
) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let is_root_bazel_symlink = name.starts_with("bazel-")
        && path.parent() == Some(root)
        && is_symlink.unwrap_or_else(|| {
            fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
        });
    (is_dir && matches!(name.as_ref(), "node_modules" | ".venv"))
        || is_root_bazel_symlink
        || is_rewind_internal_component(name.as_ref())
}

/// Known transient build-state lock files (such as `.gradle/*.lock` and `.gradle/<ver>/*.lock`).
/// Source and dependency lockfiles outside `.gradle` (such as `versions.lock`) are preserved.
fn is_transient_build_state_lock(root: &Path, path: &Path, is_dir: bool) -> bool {
    if is_dir {
        return false;
    }
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    if !name.ends_with(".lock") {
        return false;
    }
    path.strip_prefix(root)
        .ok()
        .and_then(Path::parent)
        .is_some_and(|parent| parent.components().any(|c| c.as_os_str() == ".gradle"))
}

pub(crate) fn should_skip_copy_entry(root: &Path, path: &Path, is_dir: bool) -> bool {
    should_skip_copy_entry_for_mode(root, path, is_dir, None, ProjectCopyMode::CleanBuild)
}

fn should_skip_copy_entry_for_mode(
    root: &Path,
    path: &Path,
    is_dir: bool,
    is_symlink: Option<bool>,
    mode: ProjectCopyMode,
) -> bool {
    if should_skip_shared_source_entry(root, path, is_dir, is_symlink) {
        return true;
    }
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    match mode {
        ProjectCopyMode::CleanBuild => {
            (is_dir
                && matches!(name.as_ref(), "build" | "target")
                && path.parent().is_some_and(|dir| is_project_dir(root, dir)))
                || name.as_ref() == ".gradle"
        }
        ProjectCopyMode::PreserveIncrementalState => is_transient_build_state_lock(root, path, is_dir),
    }
}

/// Recursively copy a project directory for isolated build execution.
///
/// Preserves `.git` for git-aware build plugins while skipping project outputs
/// (`build`, `target`), `node_modules`, `.venv`, root `bazel-*` convenience symlinks,
/// `.gradle`, and verifier-owned `.rewind` / `.rewind-rt` entries, and preserves file permissions
/// (including the executable bit on `gradlew`).
pub fn copy_project_for_build(src: &Path, dst: &Path) -> Result<()> {
    copy_project_for_build_excluding(src, dst, &[])
}

/// Like [`copy_project_for_build`], additionally skipping any normalized project-relative
/// paths in `extra_skip_rel_paths` (such as explicit `--class-dir` / `--output-path` directories
/// or runtime-discovered compiler task destinations).
pub(crate) fn copy_project_for_build_excluding(
    src: &Path,
    dst: &Path,
    extra_skip_rel_paths: &[PathBuf],
) -> Result<()> {
    let normalized_skips: Vec<PathBuf> = extra_skip_rel_paths
        .iter()
        .filter_map(|p| normalize_extra_skip_rel_path(p))
        .collect();
    copy_project_with_mode(src, dst, ProjectCopyMode::CleanBuild, &normalized_skips)
}

fn normalize_extra_skip_rel_path(path: &Path) -> Option<PathBuf> {
    let mut clean = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Normal(part) if !part.is_empty() => clean.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
            Component::Normal(_) => {}
        }
    }
    (!clean.as_os_str().is_empty()).then_some(clean)
}

fn matches_extra_skip_rel_path(rel: &Path, extra_skip_rel_paths: &[PathBuf]) -> bool {
    extra_skip_rel_paths
        .iter()
        .any(|skip| !skip.as_os_str().is_empty() && (rel == skip.as_path() || rel.starts_with(skip.as_path())))
}

/// Recursively copy a project directory while preserving `build/`, subproject `build/`,
/// `target/`, `.gradle/` incremental compilation state, `.git`, and source/dependency lockfiles.
///
/// Shares source-copy exclusions (`.rewind`, `.rewind-rt`, `node_modules`, `.venv`, root `bazel-*`) with
/// [`copy_project_for_build`], skips symlinks escaping the project root, and excludes only known
/// transient build-state lock files (`.gradle/**/*.lock`).
pub fn copy_project_preserving_incremental_state(src: &Path, dst: &Path) -> Result<()> {
    copy_project_with_mode(src, dst, ProjectCopyMode::PreserveIncrementalState, &[])
}

fn copy_project_with_mode(
    src: &Path,
    dst: &Path,
    mode: ProjectCopyMode,
    extra_skip_rel_paths: &[PathBuf],
) -> Result<()> {
    if !src.is_dir() {
        bail!("project_dir '{}' is not a directory", src.display());
    }
    fs::create_dir_all(dst)
        .with_context(|| format!("failed to create destination '{}'", dst.display()))?;

    let root = src.canonicalize()?;
    copy_dir_filtered(
        &root,
        dst,
        &dst.canonicalize()?,
        &root,
        mode,
        extra_skip_rel_paths,
    )
}

fn copy_dir_filtered(
    src_dir: &Path,
    dst_dir: &Path,
    dst_root: &Path,
    root: &Path,
    mode: ProjectCopyMode,
    extra_skip_rel_paths: &[PathBuf],
) -> Result<()> {
    let mut entries: Vec<fs::DirEntry> = fs::read_dir(src_dir)
        .with_context(|| format!("failed to read directory '{}'", src_dir.display()))?
        .collect::<std::io::Result<Vec<_>>>()
        .with_context(|| format!("failed to iterate directory '{}'", src_dir.display()))?;
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        let file_name = entry.file_name();
        let name = file_name.to_string_lossy();
        let src_path = entry.path();
        let dst_path = dst_dir.join(&file_name);
        let file_type = entry
            .file_type()
            .with_context(|| format!("failed to stat '{}'", src_path.display()))?;

        let skip_explicit = mode == ProjectCopyMode::CleanBuild
            && !extra_skip_rel_paths.is_empty()
            && (src_path
                .strip_prefix(root)
                .is_ok_and(|rel| matches_extra_skip_rel_path(rel, extra_skip_rel_paths))
                || (file_type.is_symlink()
                    && src_path.canonicalize().is_ok_and(|resolved| {
                        resolved
                            .strip_prefix(root)
                            .is_ok_and(|rel| matches_extra_skip_rel_path(rel, extra_skip_rel_paths))
                    })));

        if src_path == dst_root
            || skip_explicit
            || should_skip_copy_entry_for_mode(
                root,
                &src_path,
                file_type.is_dir(),
                Some(file_type.is_symlink()),
                mode,
            )
        {
            continue;
        }
        if file_type.is_dir() {
            fs::create_dir_all(&dst_path)
                .with_context(|| format!("failed to create directory '{}'", dst_path.display()))?;
            copy_dir_filtered(
                &src_path,
                &dst_path,
                dst_root,
                root,
                mode,
                extra_skip_rel_paths,
            )?;
        } else if file_type.is_symlink() {
            match mode {
                ProjectCopyMode::CleanBuild => {
                    copy_symlink_entry(&src_path, &dst_path, root, mode)?;
                }
                ProjectCopyMode::PreserveIncrementalState => {
                    // Exclude symlinks that escape the project root or cannot be resolved.
                    let Ok(resolved) = src_path.canonicalize() else {
                        continue;
                    };
                    if !resolved.starts_with(root) {
                        continue;
                    }
                    copy_symlink_entry(&src_path, &dst_path, root, mode)?;
                }
            }
        } else if file_type.is_file() {
            copy_regular_file_preserving_mode(&src_path, &dst_path, &name)?;
        }
    }
    Ok(())
}

fn copy_regular_file_preserving_mode(src: &Path, dst: &Path, file_name: &str) -> Result<()> {
    fs::copy(src, dst).with_context(|| {
        format!("failed to copy '{}' to '{}'", src.display(), dst.display())
    })?;
    let src_meta =
        fs::metadata(src).with_context(|| format!("failed to read metadata '{}'", src.display()))?;
    let mut perms = src_meta.permissions();

    #[cfg(unix)]
    if file_name == "gradlew" {
        use std::os::unix::fs::PermissionsExt;
        let mode = perms.mode();
        if mode & 0o100 == 0 {
            perms.set_mode(mode | 0o755);
        }
    }

    #[cfg(not(unix))]
    let _ = file_name;

    fs::set_permissions(dst, perms)
        .with_context(|| format!("failed to set permissions on '{}'", dst.display()))?;
    Ok(())
}

fn rebase_workspace_symlink_target(src_rel: &Path, resolved_rel: &Path) -> PathBuf {
    let depth = src_rel.components().count().saturating_sub(1);
    let mut out = PathBuf::new();
    for _ in 0..depth {
        out.push("..");
    }
    for comp in resolved_rel.components() {
        if let Component::Normal(seg) = comp {
            out.push(seg);
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

#[cfg(unix)]
fn check_relative_symlink_needs_rebase(
    src: &Path,
    src_rel: &Path,
    target: &Path,
    root: &Path,
) -> Result<bool> {
    let mut cur_rel: Vec<std::ffi::OsString> = src_rel
        .parent()
        .map(|p| {
            p.components()
                .filter_map(|c| match c {
                    Component::Normal(s) => Some(s.to_os_string()),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();
    let workspace_base = root.file_name();
    let comps: Vec<Component<'_>> = target.components().collect();
    let mut traversed_via_workspace_base = false;
    let mut idx = 0usize;

    while idx < comps.len() {
        match comps[idx] {
            Component::CurDir => {
                idx += 1;
            }
            Component::Normal(seg) => {
                cur_rel.push(seg.to_os_string());
                let mut cand = root.to_path_buf();
                for part in &cur_rel {
                    cand.push(part);
                }
                if let Ok(meta) = fs::symlink_metadata(&cand) {
                    if meta.file_type().is_symlink() {
                        let linked = fs::canonicalize(&cand)
                            .with_context(|| format!("cannot resolve symlink '{}'", src.display()))?;
                        if !linked.starts_with(root) {
                            bail!("symlink '{}' escapes workspace", src.display());
                        }
                        cur_rel = linked
                            .strip_prefix(root)?
                            .components()
                            .filter_map(|c| match c {
                                Component::Normal(s) => Some(s.to_os_string()),
                                _ => None,
                            })
                            .collect();
                    }
                }
                idx += 1;
            }
            Component::ParentDir => {
                if !cur_rel.is_empty() {
                    cur_rel.pop();
                    idx += 1;
                } else {
                    idx += 1;
                    while idx < comps.len() && matches!(comps[idx], Component::CurDir) {
                        idx += 1;
                    }
                    match (comps.get(idx), workspace_base) {
                        (Some(Component::Normal(next_seg)), Some(base)) if *next_seg == base => {
                            traversed_via_workspace_base = true;
                            cur_rel.clear();
                            idx += 1;
                        }
                        _ => {
                            bail!("symlink '{}' escapes workspace", src.display());
                        }
                    }
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                bail!("symlink '{}' escapes workspace", src.display());
            }
        }
    }

    Ok(traversed_via_workspace_base)
}

fn copy_symlink_entry(
    src: &Path,
    dst: &Path,
    root: &Path,
    mode: ProjectCopyMode,
) -> Result<()> {
    let resolved = src
        .canonicalize()
        .with_context(|| format!("cannot resolve symlink '{}'", src.display()))?;
    if !resolved.starts_with(root) {
        bail!("symlink '{}' escapes workspace", src.display());
    }
    #[cfg(unix)]
    let _ = mode;
    #[cfg(unix)]
    let target = fs::read_link(src)
        .with_context(|| format!("failed to read symlink '{}'", src.display()))?;
    #[cfg(unix)]
    {
        let src_rel = src.strip_prefix(root)?;
        let resolved_rel = resolved.strip_prefix(root)?;
        let target = if target.is_absolute()
            || check_relative_symlink_needs_rebase(src, src_rel, &target, root)?
        {
            rebase_workspace_symlink_target(src_rel, resolved_rel)
        } else {
            target
        };
        std::os::unix::fs::symlink(&target, dst).with_context(|| {
            format!(
                "failed to recreate symlink '{}' -> '{}'",
                dst.display(),
                target.display()
            )
        })?;
    }
    #[cfg(not(unix))]
    {
        let _ = rebase_workspace_symlink_target(src.strip_prefix(root)?, resolved.strip_prefix(root)?);
        if src.is_dir() {
            fs::create_dir_all(dst)?;
            if src.starts_with(&resolved) {
                bail!("recursive directory link '{}'", src.display());
            }
            copy_dir_filtered(&resolved, dst, dst, root, mode, &[])?;
        } else if src.is_file() {
            fs::copy(src, dst)?;
        }
    }
    Ok(())
}

/// Locate `gradlew` or `gradlew.bat` inside `project_dir`.
///
/// The returned path is absolute: callers also set `current_dir(project_dir)`, and on Unix a
/// relative program path such as `sub/gradlew` is resolved against the *new* working
/// directory (`sub/sub/gradlew`), so a relative `--dir sub` must never leak through.
pub(crate) fn resolve_gradlew(project_dir: &Path) -> Result<PathBuf> {
    #[cfg(windows)]
    let candidates = ["gradlew.bat", "gradlew"];
    #[cfg(not(windows))]
    let candidates = ["gradlew", "gradlew.bat"];

    let project_dir = &project_dir.canonicalize().with_context(|| {
        format!("cannot resolve project_dir '{}'", project_dir.display())
    })?;
    for name in candidates {
        let p = project_dir.join(name);
        if p.is_file() {
            return Ok(p);
        }
    }
    bail!(
        "Gradle wrapper not found in project_dir '{}'",
        project_dir.display()
    )
}

/// Execute a real `gradlew` invocation in `inv.work_dir`.
pub fn run_gradlew_command(inv: &GradleInvocation) -> Result<GradleInvocationOutput> {
    let gradlew = resolve_gradlew(&inv.work_dir)?;
    let output = Command::new(&gradlew)
        .current_dir(&inv.work_dir)
        .args(&inv.args)
        .output()
        .with_context(|| {
            format!(
                "failed to execute '{}' in '{}'",
                gradlew.display(),
                inv.work_dir.display()
            )
        })?;
    Ok(GradleInvocationOutput {
        exit_code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

fn strip_ansi_escapes(s: &str) -> String {
    if !s.contains('\x1b') {
        return s.to_string();
    }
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

fn is_valid_gradle_task_path(tok: &str) -> bool {
    tok.strip_prefix(':').is_some_and(|rest| {
        !rest.is_empty() && rest.split(':').all(|seg| !seg.trim().is_empty())
    })
}

const RECOGNIZED_TASK_OUTCOMES: [&str; 5] =
    ["FROM-CACHE", "UP-TO-DATE", "NO-SOURCE", "SKIPPED", "FAILED"];

/// Parse a single Gradle `> Task <path> [OUTCOME]` console line into `(task_path, outcome)`.
/// Recognized outcomes are stripped from the right so task names containing spaces parse cleanly.
/// An empty outcome (`""`) denotes `EXECUTED`.
pub(crate) fn parse_gradle_task_line(raw_line: &str) -> Option<(String, String)> {
    let cleaned = strip_ansi_escapes(raw_line);
    let trimmed = cleaned.trim();
    let rest = trimmed.strip_prefix("> Task ")?.trim_start();
    if rest.is_empty() {
        return None;
    }

    let (task_path, outcome) = if let Some((prefix, last)) = rest.rsplit_once(char::is_whitespace) {
        if RECOGNIZED_TASK_OUTCOMES.contains(&last) {
            (prefix.trim_end(), last)
        } else {
            (rest, "")
        }
    } else {
        (rest, "")
    };

    if !is_valid_gradle_task_path(task_path) {
        return None;
    }
    Some((task_path.to_string(), outcome.to_string()))
}

/// Parse per-task execution outcomes from `> Task :path [OUTCOME]` console lines.
/// An empty string outcome (`""`) denotes `EXECUTED`.
pub(crate) fn parse_gradle_task_outcomes(stdout: &str, stderr: &str) -> BTreeMap<String, String> {
    let mut outcomes = BTreeMap::new();
    for line in stdout.lines().chain(stderr.lines()) {
        if let Some((task_path, outcome)) = parse_gradle_task_line(line) {
            outcomes.insert(task_path, outcome);
        }
    }
    outcomes
}

/// Parse task paths marked `FROM-CACHE` in Gradle console output.
pub(crate) fn parse_from_cache_tasks(stdout: &str, stderr: &str) -> Vec<String> {
    parse_gradle_task_outcomes(stdout, stderr)
        .into_iter()
        .filter_map(|(task_path, outcome)| (outcome == "FROM-CACHE").then_some(task_path))
        .collect()
}

fn is_console_suppressing_flag(tok: &str) -> bool {
    if matches!(tok, "--quiet" | "-q" | "--warn" | "-w") {
        return true;
    }
    tok.strip_prefix("-Dorg.gradle.logging.level=").is_some_and(|lvl| {
        matches!(lvl.to_ascii_lowercase().as_str(), "quiet" | "warn" | "error")
    })
}

fn is_dry_run_flag(tok: &str) -> bool {
    matches!(tok, "--dry-run" | "-m")
}

pub(crate) fn is_project_dir_override_flag(tok: &str) -> bool {
    let t = tok.trim();
    t == "-p"
        || (t.starts_with("-p") && t.len() > 2)
        || t == "--project-dir"
        || t.starts_with("--project-dir=")
}

pub(crate) fn find_project_dir_override_flag<'a>(
    tasks: &'a [String],
    gradle_args: &'a [String],
) -> Option<&'a str> {
    gradle_args
        .iter()
        .chain(tasks.iter())
        .find(|tok| is_project_dir_override_flag(tok))
        .map(String::as_str)
}

pub(crate) fn strip_project_dir_override_args(tokens: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(tokens.len());
    let mut i = 0;
    while i < tokens.len() {
        let tok = &tokens[i];
        if is_project_dir_override_flag(tok) {
            let trimmed = tok.trim();
            if (trimmed == "-p" || trimmed == "--project-dir") && i + 1 < tokens.len() {
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        out.push(tok.clone());
        i += 1;
    }
    out
}

fn build_cache_init_script(cache_dir: &Path) -> String {
    let escaped = cache_dir
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    format!(
        "gradle.settingsEvaluated {{ settings ->\n\
         \tsettings.buildCache.remote?.enabled = false\n\
         \tsettings.buildCache {{\n\
         \t\tlocal {{\n\
         \t\t\tdirectory = new File(\"{escaped}\")\n\
         \t\t\tenabled = true\n\
         \t\t\tpush = true\n\
         \t\t}}\n\
         \t}}\n\
         }}\n\
         def rewindCcRequested = false\n\
         try {{\n\
         \trewindCcRequested = gradle.startParameter.metaClass.respondsTo(gradle.startParameter, \"isConfigurationCacheRequested\") && gradle.startParameter.isConfigurationCacheRequested()\n\
         }} catch (Throwable ignored) {{}}\n\
         if (!rewindCcRequested) {{\n\
         \tdef rewindTaskProvenance = java.util.Collections.synchronizedList(new java.util.ArrayList())\n\
         \tdef rewindRootRef = [null]\n\
         \tgradle.projectsLoaded {{ g ->\n\
         \t\ttry {{ rewindRootRef[0] = g.rootProject.projectDir.canonicalFile }} catch (Throwable ignored) {{}}\n\
         \t}}\n\
         \tgradle.taskGraph.afterTask {{ task ->\n\
         \t\ttry {{\n\
         \t\t\tdef rootFile = rewindRootRef[0]\n\
         \t\t\tif (rootFile == null) return\n\
         \t\t\tdef rootPath = rootFile.toPath()\n\
         \t\t\tdef outs = new java.util.LinkedHashSet<String>()\n\
         \t\t\ttask.outputs.files.files.each {{ f ->\n\
         \t\t\t\ttry {{\n\
         \t\t\t\t\tdef p = f.canonicalFile.toPath()\n\
         \t\t\t\t\tif (p.startsWith(rootPath)) {{\n\
         \t\t\t\t\t\tdef rel = rootPath.relativize(p).toString().replace(File.separatorChar, (char)'/')\n\
         \t\t\t\t\t\tif (!rel.isEmpty()) outs.add(rel)\n\
         \t\t\t\t\t}}\n\
         \t\t\t\t}} catch (Throwable ignored) {{}}\n\
         \t\t\t}}\n\
         \t\t\tdef st = task.state\n\
         \t\t\tdef outcome = st.skipped ? (st.skipMessage ?: \"SKIPPED\") : (st.failure != null ? \"FAILED\" : (st.didWork ? \"EXECUTED\" : \"UP-TO-DATE\"))\n\
         \t\t\trewindTaskProvenance.add([taskPath: task.path, outcome: outcome, outputs: outs.toList()])\n\
         \t\t}} catch (Throwable ignored) {{}}\n\
         \t}}\n\
         \tgradle.buildFinished {{\n\
         \t\ttry {{\n\
         \t\t\tdef rootFile = rewindRootRef[0]\n\
         \t\t\tif (rootFile != null && !rewindTaskProvenance.isEmpty()) {{\n\
         \t\t\t\tdef outDir = new File(rootFile, \".rewind\")\n\
         \t\t\t\toutDir.mkdirs()\n\
         \t\t\t\tdef outFile = new File(outDir, \"verify-cache-task-outputs.json\")\n\
         \t\t\t\toutFile.setText(groovy.json.JsonOutput.toJson([tasks: rewindTaskProvenance]), \"UTF-8\")\n\
         \t\t\t}}\n\
         \t\t}} catch (Throwable ignored) {{}}\n\
         \t}}\n\
         }}\n"
    )
}

fn format_normal_rel_path(path: &Path) -> String {
    path.components()
        .filter_map(|c| match c {
            Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn collect_normal_rel_segments(path: &Path) -> Vec<OsString> {
    path.components()
        .filter_map(|c| match c {
            Component::Normal(part) => Some(part.to_os_string()),
            _ => None,
        })
        .collect()
}

fn validate_normal_rel_path(raw: &str, path: &Path) -> Result<PathBuf> {
    let mut clean = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Normal(part) => {
                if part.is_empty() {
                    bail!("output path '{}' contains an empty component", raw);
                }
                clean.push(part);
            }
            Component::CurDir => {
                if !clean.as_os_str().is_empty() {
                    bail!(
                        "output path '{}' must contain only normal relative path components",
                        raw
                    );
                }
            }
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!(
                    "output path '{}' must be relative to project_dir without '..' traversal",
                    raw
                );
            }
        }
    }
    if clean.as_os_str().is_empty() {
        bail!("output path '{}' must not be empty", raw);
    }
    Ok(clean)
}

fn canonicalize_with_nonexistent_tail(path: &Path) -> Result<PathBuf> {
    let mut existing = path.to_path_buf();
    let mut tail = Vec::new();
    loop {
        if existing.exists() {
            let mut out = fs::canonicalize(&existing).with_context(|| {
                format!("failed to canonicalize path '{}'", existing.display())
            })?;
            for seg in tail.into_iter().rev() {
                out.push(seg);
            }
            return Ok(out);
        }
        if fs::symlink_metadata(&existing).is_ok() {
            bail!(
                "path '{}' traverses a dangling symlink '{}'",
                path.display(),
                existing.display()
            );
        }
        let Some(name) = existing.file_name().map(|n| n.to_os_string()) else {
            bail!("cannot resolve ancestor for path '{}'", path.display());
        };
        tail.push(name);
        if !existing.pop() {
            bail!("cannot resolve ancestor for path '{}'", path.display());
        }
    }
}

/// Relativize an explicit `--output-path` against `project_dir`, canonicalizing both
/// and rejecting paths outside `project_dir` or containing `..` traversal.
pub fn relativize_output_path(project_dir: &Path, raw: &str) -> Result<String> {
    if raw.trim().is_empty() {
        bail!("output path must not be empty");
    }
    let raw_path = Path::new(raw);
    if raw_path
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        bail!(
            "output path '{}' must not contain '..' traversal",
            raw
        );
    }
    let canon_project = fs::canonicalize(project_dir).with_context(|| {
        format!(
            "failed to canonicalize project_dir '{}'",
            project_dir.display()
        )
    })?;

    if raw_path.is_absolute() {
        let canon_candidate = canonicalize_with_nonexistent_tail(raw_path)?;
        let Ok(rel) = canon_candidate.strip_prefix(&canon_project) else {
            bail!(
                "output path '{}' is outside project_dir '{}'",
                raw,
                project_dir.display()
            );
        };
        let clean = validate_normal_rel_path(raw, rel)?;
        return Ok(format_normal_rel_path(&clean));
    }

    let clean = validate_normal_rel_path(raw, raw_path)?;
    let canon_joined = canonicalize_with_nonexistent_tail(&canon_project.join(&clean))?;
    if !canon_joined.starts_with(&canon_project) || canon_joined == canon_project {
        bail!(
            "output path '{}' resolves outside project_dir '{}'",
            raw,
            project_dir.display()
        );
    }
    Ok(format_normal_rel_path(&clean))
}

/// Relativize all explicit `--output-path` values against `project_dir`.
pub fn relativize_output_paths(project_dir: &Path, output_paths: &[String]) -> Result<Vec<String>> {
    output_paths
        .iter()
        .map(|p| relativize_output_path(project_dir, p))
        .collect()
}

const MAX_SYMLINK_HOPS: usize = 40;

#[derive(Clone, Debug, Eq, PartialEq)]
enum SymlinkProblem {
    Escaping(String),
    Dangling(String),
    Cyclic(String),
    Unsupported(String),
}

impl SymlinkProblem {
    fn description(&self) -> &str {
        match self {
            SymlinkProblem::Escaping(msg)
            | SymlinkProblem::Dangling(msg)
            | SymlinkProblem::Cyclic(msg)
            | SymlinkProblem::Unsupported(msg) => msg,
        }
    }
}

#[derive(Clone, Debug)]
enum WorkspaceOutput {
    Missing,
    RegularFile(PathBuf),
    Directory(PathBuf),
    ContainedFileSymlink {
        logical_target: PathBuf,
        resolved_file: PathBuf,
    },
    UnverifiedSymlink {
        logical_target: Option<PathBuf>,
        problem: SymlinkProblem,
    },
    UnsupportedEntry {
        reason: String,
    },
}

fn resolve_prefix_to_workspace_root(
    abs_target: &Path,
    canon_clone: &Path,
) -> Option<Vec<OsString>> {
    let mut cur = PathBuf::new();
    let mut comps = abs_target.components().peekable();
    while let Some(comp) = comps.next() {
        match comp {
            Component::Prefix(p) => {
                cur.push(p.as_os_str());
                if matches!(comps.peek(), Some(Component::RootDir)) {
                    continue;
                }
            }
            Component::RootDir => cur.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                cur.pop();
            }
            Component::Normal(seg) => {
                cur.push(seg);
            }
        }
        if cur.as_os_str().is_empty() {
            continue;
        }
        let Ok(canon_cur) = fs::canonicalize(&cur) else {
            return None;
        };
        if canon_cur == canon_clone {
            return Some(comps.map(|c| c.as_os_str().to_os_string()).collect());
        }
        if !canon_clone.starts_with(&canon_cur) {
            return None;
        }
        cur = canon_cur;
    }
    None
}

fn push_relative_components_front(pending: &mut VecDeque<OsString>, path: &Path) {
    for comp in path.components().rev() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => pending.push_front(OsString::from("..")),
            Component::Normal(seg) => pending.push_front(seg.to_os_string()),
            Component::RootDir | Component::Prefix(_) => {}
        }
    }
}

enum ContainedSymlinkResolution {
    RegularFile(PathBuf),
    Directory(PathBuf),
    Problem(SymlinkProblem),
}

fn resolve_contained_symlink(
    link_path: &Path,
    canon_clone: &Path,
    logical_target: &Path,
) -> ContainedSymlinkResolution {
    let mut pending: VecDeque<OsString> = VecDeque::new();
    let mut cur = if logical_target.is_absolute() {
        let Some(rest) = resolve_prefix_to_workspace_root(logical_target, canon_clone) else {
            return ContainedSymlinkResolution::Problem(SymlinkProblem::Escaping(format!(
                "symlink target '{}' resolves outside workspace '{}'",
                logical_target.display(),
                canon_clone.display()
            )));
        };
        pending.extend(rest);
        canon_clone.to_path_buf()
    } else {
        let Some(parent) = link_path.parent() else {
            return ContainedSymlinkResolution::Problem(SymlinkProblem::Unsupported(format!(
                "symlink '{}' has no parent directory",
                link_path.display()
            )));
        };
        push_relative_components_front(&mut pending, logical_target);
        parent.to_path_buf()
    };

    let mut hops = 0usize;
    let mut seen_leaf_links = BTreeSet::new();
    seen_leaf_links.insert(link_path.to_path_buf());

    while let Some(comp) = pending.pop_front() {
        if comp == "." {
            continue;
        }
        if comp == ".." {
            if cur == canon_clone {
                return ContainedSymlinkResolution::Problem(SymlinkProblem::Escaping(format!(
                    "symlink target '{}' escapes workspace '{}'",
                    logical_target.display(),
                    canon_clone.display()
                )));
            }
            cur.pop();
            continue;
        }
        let next = cur.join(&comp);
        match fs::symlink_metadata(&next) {
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return ContainedSymlinkResolution::Problem(SymlinkProblem::Dangling(format!(
                    "dangling symlink target '{}' (missing '{}')",
                    logical_target.display(),
                    next.display()
                )));
            }
            Err(e) => {
                return ContainedSymlinkResolution::Problem(SymlinkProblem::Unsupported(format!(
                    "cannot inspect symlink target '{}': {e}",
                    next.display()
                )));
            }
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    hops += 1;
                    if hops > MAX_SYMLINK_HOPS
                        || (pending.is_empty() && !seen_leaf_links.insert(next.clone()))
                    {
                        return ContainedSymlinkResolution::Problem(SymlinkProblem::Cyclic(
                            format!(
                                "cyclic symlink chain via '{}' -> '{}'",
                                link_path.display(),
                                logical_target.display()
                            ),
                        ));
                    }
                    let next_target = match fs::read_link(&next) {
                        Ok(t) => t,
                        Err(e) => {
                            return ContainedSymlinkResolution::Problem(
                                SymlinkProblem::Unsupported(format!(
                                    "failed to read symlink '{}': {e}",
                                    next.display()
                                )),
                            );
                        }
                    };
                    if next_target.is_absolute() {
                        let Some(rest) =
                            resolve_prefix_to_workspace_root(&next_target, canon_clone)
                        else {
                            return ContainedSymlinkResolution::Problem(SymlinkProblem::Escaping(
                                format!(
                                    "symlink target '{}' resolves outside workspace '{}'",
                                    next_target.display(),
                                    canon_clone.display()
                                ),
                            ));
                        };
                        cur = canon_clone.to_path_buf();
                        for c in rest.into_iter().rev() {
                            pending.push_front(c);
                        }
                    } else {
                        push_relative_components_front(&mut pending, &next_target);
                    }
                } else if !pending.is_empty() {
                    if meta.is_dir() {
                        cur = next;
                    } else {
                        return ContainedSymlinkResolution::Problem(SymlinkProblem::Dangling(
                            format!(
                                "symlink target '{}' traverses non-directory '{}'",
                                logical_target.display(),
                                next.display()
                            ),
                        ));
                    }
                } else if meta.file_type().is_file() {
                    if !next.starts_with(canon_clone) || next == canon_clone {
                        return ContainedSymlinkResolution::Problem(SymlinkProblem::Escaping(
                            format!(
                                "symlink target '{}' resolves outside workspace '{}'",
                                logical_target.display(),
                                canon_clone.display()
                            ),
                        ));
                    }
                    return ContainedSymlinkResolution::RegularFile(next);
                } else if meta.file_type().is_dir() {
                    return ContainedSymlinkResolution::Directory(next);
                } else {
                    return ContainedSymlinkResolution::Problem(SymlinkProblem::Unsupported(
                        format!(
                            "symlink target '{}' resolves to unsupported non-regular file '{}'",
                            logical_target.display(),
                            next.display()
                        ),
                    ));
                }
            }
        }
    }

    ContainedSymlinkResolution::Directory(cur)
}

fn inspect_workspace_output(canon_clone: &Path, rel: &Path) -> Result<WorkspaceOutput> {
    let rel_display = format_normal_rel_path(rel);
    let clean = validate_normal_rel_path(&rel_display, rel)?;
    let comps = collect_normal_rel_segments(&clean);
    if comps.is_empty() {
        bail!("output path '{}' must not be empty", rel_display);
    }

    let mut cur_dir = canon_clone.to_path_buf();
    for (idx, comp) in comps.iter().enumerate() {
        let is_last = idx + 1 == comps.len();
        let candidate = cur_dir.join(comp);
        match fs::symlink_metadata(&candidate) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(WorkspaceOutput::Missing),
            Err(e) => {
                return Ok(WorkspaceOutput::UnsupportedEntry {
                    reason: format!("cannot inspect output '{}': {e}", candidate.display()),
                });
            }
            Ok(meta) => {
                if !is_last {
                    if meta.file_type().is_symlink() {
                        let logical_target = match fs::read_link(&candidate) {
                            Ok(t) => t,
                            Err(e) => {
                                return Ok(WorkspaceOutput::UnverifiedSymlink {
                                    logical_target: None,
                                    problem: SymlinkProblem::Unsupported(format!(
                                        "failed to read symlink '{}': {e}",
                                        candidate.display()
                                    )),
                                });
                            }
                        };
                        match resolve_contained_symlink(&candidate, canon_clone, &logical_target) {
                            ContainedSymlinkResolution::Directory(dir) => cur_dir = dir,
                            ContainedSymlinkResolution::RegularFile(_) => {
                                return Ok(WorkspaceOutput::Missing);
                            }
                            ContainedSymlinkResolution::Problem(problem) => {
                                return Ok(WorkspaceOutput::UnverifiedSymlink {
                                    logical_target: Some(logical_target),
                                    problem,
                                });
                            }
                        }
                    } else if meta.is_dir() {
                        cur_dir = candidate;
                    } else {
                        return Ok(WorkspaceOutput::Missing);
                    }
                } else if meta.file_type().is_symlink() {
                    let logical_target = match fs::read_link(&candidate) {
                        Ok(t) => t,
                        Err(e) => {
                            return Ok(WorkspaceOutput::UnverifiedSymlink {
                                logical_target: None,
                                problem: SymlinkProblem::Unsupported(format!(
                                    "failed to read symlink '{}': {e}",
                                    candidate.display()
                                )),
                            });
                        }
                    };
                    return Ok(
                        match resolve_contained_symlink(&candidate, canon_clone, &logical_target) {
                            ContainedSymlinkResolution::RegularFile(resolved_file) => {
                                WorkspaceOutput::ContainedFileSymlink {
                                    logical_target,
                                    resolved_file,
                                }
                            }
                            ContainedSymlinkResolution::Directory(dir) => {
                                WorkspaceOutput::UnverifiedSymlink {
                                    logical_target: Some(logical_target),
                                    problem: SymlinkProblem::Unsupported(format!(
                                        "symlink '{}' resolves to directory '{}' rather than a regular file",
                                        rel_display,
                                        dir.display()
                                    )),
                                }
                            }
                            ContainedSymlinkResolution::Problem(problem) => {
                                WorkspaceOutput::UnverifiedSymlink {
                                    logical_target: Some(logical_target),
                                    problem,
                                }
                            }
                        },
                    );
                } else if meta.file_type().is_file() {
                    return Ok(WorkspaceOutput::RegularFile(candidate));
                } else if meta.file_type().is_dir() {
                    return Ok(WorkspaceOutput::Directory(candidate));
                } else {
                    return Ok(WorkspaceOutput::UnsupportedEntry {
                        reason: format!(
                            "output '{}' has unsupported non-regular file type",
                            rel_display
                        ),
                    });
                }
            }
        }
    }
    Ok(WorkspaceOutput::Missing)
}

fn is_build_dir_symlink_rel_path(rel: &Path) -> bool {
    let comps: Vec<String> = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    if comps.last().map(String::as_str) != Some("build") {
        return false;
    }
    !comps.iter().any(|c| {
        c == "src"
            || c == "buildSrc"
            || c == ".git"
            || c == ".gradle"
            || is_rewind_internal_component(c)
    })
}

fn is_uncompared_status(status: &str) -> bool {
    matches!(
        status,
        "missing_in_both" | "inconclusive_symlink" | "unsupported_entry"
    )
}

fn symlink_target_embeds_root(target: &str, roots: &[&Path]) -> Vec<String> {
    let mut hits = Vec::new();
    for &root in roots {
        let mut candidates = vec![root.to_string_lossy().into_owned()];
        if let Ok(canon) = fs::canonicalize(root) {
            let canon_str = canon.to_string_lossy().into_owned();
            if !candidates.contains(&canon_str) {
                candidates.push(canon_str);
            }
        }
        for root_str in candidates {
            if !root_str.is_empty() && target.contains(&root_str) {
                let hit = format!("symlink_target: {target}");
                if !hits.contains(&hit) {
                    hits.push(hit);
                }
            }
        }
    }
    hits
}

fn is_build_output_rel_path(rel: &Path) -> bool {
    let comps: Vec<String> = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    let Some(build_idx) = comps.iter().position(|c| c == "build") else {
        return false;
    };
    let after_build = &comps[build_idx + 1..];
    if after_build.is_empty() {
        return false;
    }
    if matches!(after_build[0].as_str(), "tmp" | "kotlin") {
        return false;
    }
    if comps[..build_idx]
        .iter()
        .any(|c| c == "src" || c == "buildSrc")
        || after_build[0] == "reports"
        || (after_build[0] == "test-results" && rel.extension().is_some_and(|ext| ext == "xml"))
    {
        return false;
    }
    !comps
        .iter()
        .any(|c| c == ".git" || c == ".gradle" || is_rewind_internal_component(c))
}

fn is_empty_dir_on_disk(dir: &Path) -> Result<bool> {
    let mut entries = fs::read_dir(dir)
        .with_context(|| format!("failed to read directory '{}'", dir.display()))?;
    Ok(entries.next().transpose()?.is_none())
}

fn scan_build_outputs(root: &Path, out: &mut BTreeSet<PathBuf>) -> Result<()> {
    if !root.is_dir() {
        return Ok(());
    }
    for entry in walkdir::WalkDir::new(root).follow_links(false) {
        let entry = entry.with_context(|| format!("failed to walk '{}'", root.display()))?;
        let ft = entry.file_type();
        let Ok(rel) = entry.path().strip_prefix(root) else {
            continue;
        };
        let include = if ft.is_dir() {
            is_build_output_rel_path(rel) && is_empty_dir_on_disk(entry.path())?
        } else if ft.is_symlink() {
            is_build_output_rel_path(rel) || is_build_dir_symlink_rel_path(rel)
        } else {
            is_build_output_rel_path(rel)
        };
        if include {
            let mut clean = PathBuf::new();
            for part in collect_normal_rel_segments(rel) {
                clean.push(part);
            }
            if !clean.as_os_str().is_empty() {
                out.insert(clean);
            }
        }
    }
    Ok(())
}

fn is_internal_metadata_rel_path(rel: &Path) -> bool {
    let comps: Vec<String> = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    if comps
        .iter()
        .any(|c| c == ".git" || c == ".gradle" || is_rewind_internal_component(c))
    {
        return true;
    }
    comps
        .iter()
        .position(|c| c == "build")
        .is_some_and(|idx| {
            comps.get(idx + 1).map(String::as_str) == Some("reports")
                && comps.get(idx + 2).map(String::as_str) == Some("rewind")
        })
}

fn has_symlink_component(root: &Path, rel: &Path) -> bool {
    let mut cur = root.to_path_buf();
    for part in collect_normal_rel_segments(rel) {
        cur.push(part);
        if let Ok(meta) = fs::symlink_metadata(&cur) {
            if meta.file_type().is_symlink() {
                return true;
            }
        }
    }
    false
}

fn is_from_cache_task(
    task: &str,
    from_cache_tasks: &[String],
    provenance: &TaskOutputProvenance,
) -> bool {
    task_matches_set(from_cache_tasks, task)
        || lookup_task_outcome(&provenance.dir_b_manifest_outcomes, task)
            .is_some_and(|outcome| outcome.eq_ignore_ascii_case("FROM-CACHE"))
}

fn collect_from_cache_declared_outputs(
    ws_a: &Path,
    ws_b: &Path,
    provenance: &TaskOutputProvenance,
    from_cache_tasks: &[String],
    out: &mut BTreeSet<PathBuf>,
) -> Result<()> {
    let entries = provenance
        .dir_b_output_to_tasks
        .iter()
        .chain(provenance.dir_b_clean_output_to_tasks.iter());
    for (raw_rel, tasks) in entries {
        if !tasks
            .iter()
            .any(|task| is_from_cache_task(task, from_cache_tasks, provenance))
        {
            continue;
        }
        let Ok(clean_rel) = validate_normal_rel_path(raw_rel, Path::new(raw_rel)) else {
            continue;
        };
        if is_internal_metadata_rel_path(&clean_rel) {
            continue;
        }
        if has_symlink_component(ws_a, &clean_rel) || has_symlink_component(ws_b, &clean_rel) {
            out.insert(clean_rel);
            continue;
        }
        let meta_a = fs::symlink_metadata(ws_a.join(&clean_rel));
        let meta_b = fs::symlink_metadata(ws_b.join(&clean_rel));
        if matches!(&meta_a, Err(e) if e.kind() == ErrorKind::NotFound)
            && matches!(&meta_b, Err(e) if e.kind() == ErrorKind::NotFound)
        {
            continue;
        }
        if meta_a
            .as_ref()
            .is_err_and(|e| e.kind() != ErrorKind::NotFound)
            || meta_b
                .as_ref()
                .is_err_and(|e| e.kind() != ErrorKind::NotFound)
        {
            out.insert(clean_rel);
            continue;
        }
        let is_dir_a = meta_a.as_ref().is_ok_and(|m| m.file_type().is_dir());
        let is_dir_b = meta_b.as_ref().is_ok_and(|m| m.file_type().is_dir());
        let is_non_dir_a = meta_a.as_ref().is_ok_and(|m| !m.file_type().is_dir());
        let is_non_dir_b = meta_b.as_ref().is_ok_and(|m| !m.file_type().is_dir());

        if is_non_dir_a || is_non_dir_b {
            out.insert(clean_rel.clone());
        }
        if is_dir_a || is_dir_b {
            let mut walked_any = false;
            for abs_dir in [
                is_dir_a.then(|| ws_a.join(&clean_rel)),
                is_dir_b.then(|| ws_b.join(&clean_rel)),
            ]
            .into_iter()
            .flatten()
            {
                for entry in walkdir::WalkDir::new(&abs_dir).follow_links(false) {
                    let entry = entry.with_context(|| {
                        format!("failed to walk declared output '{}'", abs_dir.display())
                    })?;
                    let ft = entry.file_type();
                    if ft.is_dir() && !is_empty_dir_on_disk(entry.path())? {
                        continue;
                    }
                    let Ok(sub_rel) = entry.path().strip_prefix(&abs_dir) else {
                        continue;
                    };
                    let mut full_rel = clean_rel.clone();
                    for part in collect_normal_rel_segments(sub_rel) {
                        full_rel.push(part);
                    }
                    if !is_internal_metadata_rel_path(&full_rel) {
                        out.insert(full_rel);
                        walked_any = true;
                    }
                }
            }
            if !walked_any && (is_dir_a != is_dir_b) {
                out.insert(clean_rel);
            }
        }
    }
    Ok(())
}

/// Collect relative output paths to compare between two workspaces.
pub(crate) fn collect_output_paths(
    dir_a: &Path,
    dir_b: &Path,
    explicit: &[String],
) -> Result<Vec<PathBuf>> {
    let mut paths = BTreeSet::new();
    if !explicit.is_empty() {
        for raw in explicit {
            if raw.trim().is_empty() {
                bail!("output path must not be empty");
            }
            let raw_path = Path::new(raw);
            if raw_path.is_absolute() {
                bail!(
                    "explicit output path '{}' must be relative to workspace",
                    raw
                );
            }
            let clean = validate_normal_rel_path(raw, raw_path)?;
            paths.insert(clean);
        }
    } else {
        scan_build_outputs(dir_a, &mut paths)?;
        scan_build_outputs(dir_b, &mut paths)?;
    }
    Ok(paths.into_iter().collect())
}

impl OutputArtifactDiff {
    fn is_pure_timestamp_only(&self) -> bool {
        self.report.as_ref().is_some_and(|r| {
            r.kind == ArtifactDiffKind::TimestampOnly
                && r.only_in_a == 0
                && r.only_in_b == 0
                && r.content_changed == 0
                && r.order_changed == 0
                && r.metadata_changed == 0
                && !self.categories.iter().any(|c| *c != DiffCategory::Timestamp)
                && !r.categories.iter().any(|c| *c != DiffCategory::Timestamp)
        })
    }
}

impl OutputComparisonSummary {
    fn relocation_counts(&self) -> (usize, usize) {
        let different = self
            .diffs
            .iter()
            .filter(|d| !d.identical && !is_uncompared_status(&d.status));
        let timestamps = different
            .clone()
            .filter(|d| d.is_pure_timestamp_only())
            .count();
        (different.count() - timestamps, timestamps)
    }
}

/// Compare outputs between `dir_a` and `dir_b` using `artifact_diff::diff_artifacts`.
#[cfg(test)]
pub(crate) fn compare_build_outputs(
    dir_a: &Path,
    dir_b: &Path,
    explicit_outputs: &[String],
    max_diff_entries: usize,
) -> Result<OutputComparisonSummary> {
    compare_build_outputs_with_extra_roots(
        dir_a,
        dir_b,
        &[],
        &[],
        explicit_outputs,
        max_diff_entries,
    )
}

/// Compare outputs between `dir_a` and `dir_b`, additionally checking `extra_roots_a` /
/// `extra_roots_b` when scanning for embedded workspace roots (for example `dirA` inside a
/// cached build output restored into `dirB`).
#[cfg(test)]
pub(crate) fn compare_build_outputs_with_extra_roots(
    dir_a: &Path,
    dir_b: &Path,
    extra_roots_a: &[&Path],
    extra_roots_b: &[&Path],
    explicit_outputs: &[String],
    max_diff_entries: usize,
) -> Result<OutputComparisonSummary> {
    compare_build_outputs_with_provenance(
        dir_a,
        dir_b,
        extra_roots_a,
        extra_roots_b,
        explicit_outputs,
        None,
        max_diff_entries,
    )
}

fn compare_build_outputs_with_provenance(
    dir_a: &Path,
    dir_b: &Path,
    extra_roots_a: &[&Path],
    extra_roots_b: &[&Path],
    explicit_outputs: &[String],
    provenance: Option<(&TaskOutputProvenance, &[String])>,
    max_diff_entries: usize,
) -> Result<OutputComparisonSummary> {
    let mut rel_path_set: BTreeSet<PathBuf> =
        collect_output_paths(dir_a, dir_b, explicit_outputs)?
            .into_iter()
            .collect();
    if explicit_outputs.is_empty() {
        if let Some((prov, from_cache_tasks)) = provenance {
            collect_from_cache_declared_outputs(
                dir_a,
                dir_b,
                prov,
                from_cache_tasks,
                &mut rel_path_set,
            )?;
        }
    }
    let rel_paths: Vec<PathBuf> = rel_path_set.into_iter().collect();
    let canon_a = fs::canonicalize(dir_a).unwrap_or_else(|_| dir_a.to_path_buf());
    let canon_b = fs::canonicalize(dir_b).unwrap_or_else(|_| dir_b.to_path_buf());
    let max_entries = if max_diff_entries == 0 {
        default_max_diff_entries()
    } else {
        max_diff_entries
    };

    let mut diffs = Vec::new();
    let mut category_set = BTreeSet::new();
    let mut all_identical = true;

    for rel_path in rel_paths {
        let rel = format_normal_rel_path(&rel_path);
        let out_a = inspect_workspace_output(&canon_a, &rel_path)?;
        let out_b = inspect_workspace_output(&canon_b, &rel_path)?;

        let collect_file_evidence = |path_a: &Path, path_b: &Path| -> Vec<String> {
            let mut evidence = Vec::new();
            for root in std::iter::once(dir_a).chain(extra_roots_a.iter().copied()) {
                for item in workspace_root_evidence(path_a, root) {
                    if evidence.len() < 6 && !evidence.contains(&item) {
                        evidence.push(item);
                    }
                }
            }
            for root in std::iter::once(dir_b).chain(extra_roots_b.iter().copied()) {
                for item in workspace_root_evidence(path_b, root) {
                    if evidence.len() < 6 && !evidence.contains(&item) {
                        evidence.push(item);
                    }
                }
            }
            evidence
        };

        let attach_embedded_path_evidence =
            |evidence: &[String],
             categories: &mut Vec<DiffCategory>,
             report: &mut ArtifactDiffReport,
             summary: &mut String,
             category_set: &mut BTreeSet<DiffCategory>,
             prefix: &str| {
                if evidence.is_empty() {
                    return;
                }
                category_set.insert(DiffCategory::EmbeddedAbsolutePath);
                if !categories.contains(&DiffCategory::EmbeddedAbsolutePath) {
                    categories.push(DiffCategory::EmbeddedAbsolutePath);
                }
                if !report
                    .categories
                    .contains(&DiffCategory::EmbeddedAbsolutePath)
                {
                    report.categories.push(DiffCategory::EmbeddedAbsolutePath);
                }
                let path_rem =
                    remediation_for_category(DiffCategory::EmbeddedAbsolutePath).to_string();
                if !report.remediations.contains(&path_rem) {
                    report.remediations.push(path_rem);
                }
                summary.push_str(&format!("; {prefix}: {}", evidence.join("; ")));
            };

        let ensure_content_diff_category =
            |categories: &mut Vec<DiffCategory>,
             report: &mut ArtifactDiffReport,
             category_set: &mut BTreeSet<DiffCategory>| {
                category_set.insert(DiffCategory::ContentDiff);
                if !categories.contains(&DiffCategory::ContentDiff) {
                    categories.push(DiffCategory::ContentDiff);
                }
                if !report.categories.contains(&DiffCategory::ContentDiff) {
                    report.categories.push(DiffCategory::ContentDiff);
                }
                let rem = remediation_for_category(DiffCategory::ContentDiff).to_string();
                if !report.remediations.contains(&rem) {
                    report.remediations.push(rem);
                }
            };

        match (out_a, out_b) {
            (
                WorkspaceOutput::UnverifiedSymlink {
                    logical_target: lt_a,
                    problem: prob_a,
                },
                _,
            ) => {
                all_identical = false;
                let target_note = lt_a
                    .as_ref()
                    .map(|t| format!(" (target '{}')", t.display()))
                    .unwrap_or_default();
                diffs.push(OutputArtifactDiff {
                    relative_path: rel.clone(),
                    identical: false,
                    status: "inconclusive_symlink".to_string(),
                    report: None,
                    categories: Vec::new(),
                    summary: format!(
                        "symlink output '{rel}'{target_note} in first workspace cannot be safely verified: {}",
                        prob_a.description()
                    ),
                });
            }
            (
                _,
                WorkspaceOutput::UnverifiedSymlink {
                    logical_target: lt_b,
                    problem: prob_b,
                },
            ) => {
                all_identical = false;
                let target_note = lt_b
                    .as_ref()
                    .map(|t| format!(" (target '{}')", t.display()))
                    .unwrap_or_default();
                diffs.push(OutputArtifactDiff {
                    relative_path: rel.clone(),
                    identical: false,
                    status: "inconclusive_symlink".to_string(),
                    report: None,
                    categories: Vec::new(),
                    summary: format!(
                        "symlink output '{rel}'{target_note} in second workspace cannot be safely verified: {}",
                        prob_b.description()
                    ),
                });
            }
            (WorkspaceOutput::UnsupportedEntry { reason }, _) => {
                all_identical = false;
                diffs.push(OutputArtifactDiff {
                    relative_path: rel.clone(),
                    identical: false,
                    status: "unsupported_entry".to_string(),
                    report: None,
                    categories: Vec::new(),
                    summary: format!("first workspace: {reason}"),
                });
            }
            (_, WorkspaceOutput::UnsupportedEntry { reason }) => {
                all_identical = false;
                diffs.push(OutputArtifactDiff {
                    relative_path: rel.clone(),
                    identical: false,
                    status: "unsupported_entry".to_string(),
                    report: None,
                    categories: Vec::new(),
                    summary: format!("second workspace: {reason}"),
                });
            }
            (WorkspaceOutput::Missing, WorkspaceOutput::Missing) => {
                all_identical = false;
                diffs.push(OutputArtifactDiff {
                    relative_path: rel.clone(),
                    identical: false,
                    status: "missing_in_both".to_string(),
                    report: None,
                    categories: Vec::new(),
                    summary: format!("expected output '{rel}' was not produced in either workspace"),
                });
            }
            (
                WorkspaceOutput::RegularFile(_)
                | WorkspaceOutput::Directory(_)
                | WorkspaceOutput::ContainedFileSymlink { .. },
                WorkspaceOutput::Missing,
            ) => {
                all_identical = false;
                diffs.push(OutputArtifactDiff {
                    relative_path: rel.clone(),
                    identical: false,
                    status: "missing_in_second".to_string(),
                    report: None,
                    categories: Vec::new(),
                    summary: format!(
                        "output '{rel}' produced in first workspace but missing in second"
                    ),
                });
            }
            (
                WorkspaceOutput::Missing,
                WorkspaceOutput::RegularFile(_)
                | WorkspaceOutput::Directory(_)
                | WorkspaceOutput::ContainedFileSymlink { .. },
            ) => {
                all_identical = false;
                diffs.push(OutputArtifactDiff {
                    relative_path: rel.clone(),
                    identical: false,
                    status: "missing_in_first".to_string(),
                    report: None,
                    categories: Vec::new(),
                    summary: format!(
                        "output '{rel}' missing in first workspace but produced in second"
                    ),
                });
            }
            (
                WorkspaceOutput::RegularFile(path_a),
                WorkspaceOutput::RegularFile(path_b),
            ) => {
                let mut report = diff_artifacts(&path_a, &path_b, max_entries)?;
                let identical =
                    report.bytes_identical && report.kind == ArtifactDiffKind::Identical;
                if !identical {
                    all_identical = false;
                }
                for cat in &report.categories {
                    category_set.insert(*cat);
                }
                let mut categories = report.categories.clone();
                let status = report.kind.to_string();
                let mut summary = report.summary.clone();
                if !identical {
                    let evidence = collect_file_evidence(&path_a, &path_b);
                    attach_embedded_path_evidence(
                        &evidence,
                        &mut categories,
                        &mut report,
                        &mut summary,
                        &mut category_set,
                        "embeds its workspace path",
                    );
                }
                diffs.push(OutputArtifactDiff {
                    relative_path: rel,
                    identical,
                    status,
                    report: Some(report),
                    categories,
                    summary,
                });
            }
            (WorkspaceOutput::Directory(path_a), WorkspaceOutput::Directory(path_b)) => {
                let mut report = diff_artifacts(&path_a, &path_b, max_entries)?;
                let mut identical =
                    report.bytes_identical && report.kind == ArtifactDiffKind::Identical;
                for cat in &report.categories {
                    category_set.insert(*cat);
                }
                let mut categories = report.categories.clone();
                let mut status = report.kind.to_string();
                let mut summary = report.summary.clone();

                let roots_a: Vec<&Path> =
                    std::iter::once(dir_a).chain(extra_roots_a.iter().copied()).collect();
                let roots_b: Vec<&Path> =
                    std::iter::once(dir_b).chain(extra_roots_b.iter().copied()).collect();

                let scan_nested = |dir: &Path,
                                   canon_ws: &Path,
                                   roots: &[&Path]|
                 -> Result<(
                    BTreeMap<Vec<OsString>, PathBuf>,
                    BTreeSet<Vec<OsString>>,
                    Vec<String>,
                    Vec<String>,
                    Vec<String>,
                )> {
                    let mut contained_files = BTreeMap::new();
                    let mut empty_dirs = BTreeSet::new();
                    let mut unverified_symlinks = Vec::new();
                    let mut unsupported_entries = Vec::new();
                    let mut sym_evidence = Vec::new();

                    for entry in walkdir::WalkDir::new(dir).follow_links(false) {
                        let entry = entry.with_context(|| {
                            format!("failed walking directory output '{}'", dir.display())
                        })?;
                        let ft = entry.file_type();
                        if ft.is_file() {
                            continue;
                        }
                        if ft.is_dir() {
                            let rel_sub_path = entry.path().strip_prefix(dir).unwrap_or(entry.path());
                            if !rel_sub_path.as_os_str().is_empty()
                                && !is_internal_metadata_rel_path(rel_sub_path)
                                && is_empty_dir_on_disk(entry.path())?
                            {
                                empty_dirs.insert(collect_normal_rel_segments(rel_sub_path));
                            }
                            continue;
                        }
                        let rel_sub_path = entry.path().strip_prefix(dir).unwrap_or(entry.path());
                        let rel_sub_key = collect_normal_rel_segments(rel_sub_path);
                        let rel_sub = format_normal_rel_path(rel_sub_path);
                        if ft.is_symlink() {
                            let logical_target = match fs::read_link(entry.path()) {
                                Ok(t) => t,
                                Err(e) => {
                                    unverified_symlinks.push(format!(
                                        "{rel}/{rel_sub} (failed to read symlink: {e})"
                                    ));
                                    continue;
                                }
                            };
                            let lt_str = logical_target.to_string_lossy().into_owned();
                            for item in symlink_target_embeds_root(&lt_str, roots) {
                                let tagged = format!("{rel_sub}: {item}");
                                if sym_evidence.len() < 6 && !sym_evidence.contains(&tagged) {
                                    sym_evidence.push(tagged);
                                }
                            }
                            match resolve_contained_symlink(entry.path(), canon_ws, &logical_target)
                            {
                                ContainedSymlinkResolution::RegularFile(resolved) => {
                                    contained_files.insert(rel_sub_key, resolved);
                                }
                                ContainedSymlinkResolution::Directory(target_dir) => {
                                    unverified_symlinks.push(format!(
                                        "{rel}/{rel_sub} -> '{}' (resolves to directory '{}')",
                                        lt_str,
                                        target_dir.display()
                                    ));
                                }
                                ContainedSymlinkResolution::Problem(prob) => {
                                    unverified_symlinks.push(format!(
                                        "{rel}/{rel_sub} -> '{}' ({})",
                                        lt_str,
                                        prob.description()
                                    ));
                                }
                            }
                        } else {
                            unsupported_entries.push(format!(
                                "{rel}/{rel_sub} (unsupported non-regular file type)"
                            ));
                        }
                    }

                    Ok((
                        contained_files,
                        empty_dirs,
                        unverified_symlinks,
                        unsupported_entries,
                        sym_evidence,
                    ))
                };

                let (contained_a, empty_dirs_a, unverified_a, unsupported_a, sym_ev_a) =
                    scan_nested(&path_a, &canon_a, &roots_a)?;
                let (contained_b, empty_dirs_b, unverified_b, unsupported_b, sym_ev_b) =
                    scan_nested(&path_b, &canon_b, &roots_b)?;

                let join_rel_sub = |segs: &[OsString]| -> String {
                    segs.iter()
                        .map(|s| s.to_string_lossy())
                        .collect::<Vec<_>>()
                        .join("/")
                };
                let path_for_segs = |root: &Path, segs: &[OsString]| -> PathBuf {
                    let mut p = root.to_path_buf();
                    for s in segs {
                        p.push(s);
                    }
                    p
                };
                for segs in &empty_dirs_a {
                    if fs::symlink_metadata(path_for_segs(&path_b, segs)).is_err() {
                        let rel_sub = join_rel_sub(segs);
                        identical = false;
                        report.bytes_identical = false;
                        report.kind = ArtifactDiffKind::ContentDiff;
                        report.only_in_a += 1;
                        report.total_diffs += 1;
                        status = report.kind.to_string();
                        ensure_content_diff_category(&mut categories, &mut report, &mut category_set);
                        if report.entry_diffs.len() < max_entries {
                            report.entry_diffs.push(ArtifactEntryDiff {
                                path: rel_sub.clone(),
                                kind: EntryDiffKind::OnlyInA,
                                detail: "only in A (empty directory)".to_string(),
                                sha256_a: None,
                                sha256_b: None,
                                timestamp_a: None,
                                timestamp_b: None,
                                index_a: None,
                                index_b: None,
                                category: Some(DiffCategory::ContentDiff),
                                categories: vec![DiffCategory::ContentDiff],
                                text_diffs: Vec::new(),
                                remediation: Some(
                                    remediation_for_category(DiffCategory::ContentDiff).to_string(),
                                ),
                                writer_task: None,
                            });
                        }
                        summary.push_str(&format!(
                            "; empty directory '{rel_sub}' only in first workspace"
                        ));
                    }
                }
                for segs in &empty_dirs_b {
                    if fs::symlink_metadata(path_for_segs(&path_a, segs)).is_err() {
                        let rel_sub = join_rel_sub(segs);
                        identical = false;
                        report.bytes_identical = false;
                        report.kind = ArtifactDiffKind::ContentDiff;
                        report.only_in_b += 1;
                        report.total_diffs += 1;
                        status = report.kind.to_string();
                        ensure_content_diff_category(&mut categories, &mut report, &mut category_set);
                        if report.entry_diffs.len() < max_entries {
                            report.entry_diffs.push(ArtifactEntryDiff {
                                path: rel_sub.clone(),
                                kind: EntryDiffKind::OnlyInB,
                                detail: "only in B (empty directory)".to_string(),
                                sha256_a: None,
                                sha256_b: None,
                                timestamp_a: None,
                                timestamp_b: None,
                                index_a: None,
                                index_b: None,
                                category: Some(DiffCategory::ContentDiff),
                                categories: vec![DiffCategory::ContentDiff],
                                text_diffs: Vec::new(),
                                remediation: Some(
                                    remediation_for_category(DiffCategory::ContentDiff).to_string(),
                                ),
                                writer_task: None,
                            });
                        }
                        summary.push_str(&format!(
                            "; empty directory '{rel_sub}' only in second workspace"
                        ));
                    }
                }

                let mut combined_sym_evidence = sym_ev_a;
                for item in sym_ev_b {
                    if combined_sym_evidence.len() < 6 && !combined_sym_evidence.contains(&item) {
                        combined_sym_evidence.push(item);
                    }
                }
                if !combined_sym_evidence.is_empty() {
                    identical = false;
                    report.bytes_identical = false;
                    report.kind = ArtifactDiffKind::ContentDiff;
                    report.content_changed = report.content_changed.max(1);
                    report.total_diffs = report.total_diffs.max(1);
                    status = report.kind.to_string();
                    attach_embedded_path_evidence(
                        &combined_sym_evidence,
                        &mut categories,
                        &mut report,
                        &mut summary,
                        &mut category_set,
                        "nested symlink target embeds its workspace path",
                    );
                }

                for (rel_sub_key, rf_a) in &contained_a {
                    if let Some(rf_b) = contained_b.get(rel_sub_key) {
                        let rel_sub = rel_sub_key
                            .iter()
                            .map(|s| s.to_string_lossy())
                            .collect::<Vec<_>>()
                            .join("/");
                        let target_report = diff_artifacts(rf_a, rf_b, max_entries)?;
                        let target_identical = target_report.bytes_identical
                            && target_report.kind == ArtifactDiffKind::Identical;
                        if !target_identical {
                            identical = false;
                            report.bytes_identical = false;
                            if target_report.kind == ArtifactDiffKind::TimestampOnly
                                && report.kind == ArtifactDiffKind::Identical
                            {
                                report.kind = ArtifactDiffKind::TimestampOnly;
                                report.timestamp_changed = report.timestamp_changed.max(1);
                            } else {
                                report.kind = ArtifactDiffKind::ContentDiff;
                                report.content_changed = report.content_changed.max(1);
                            }
                            report.total_diffs = report.total_diffs.max(1);
                            status = report.kind.to_string();
                            for cat in &target_report.categories {
                                category_set.insert(*cat);
                                if !categories.contains(cat) {
                                    categories.push(*cat);
                                }
                                if !report.categories.contains(cat) {
                                    report.categories.push(*cat);
                                }
                            }
                            let target_evidence = collect_file_evidence(rf_a, rf_b);
                            attach_embedded_path_evidence(
                                &target_evidence,
                                &mut categories,
                                &mut report,
                                &mut summary,
                                &mut category_set,
                                "nested symlink target embeds its workspace path",
                            );
                            summary.push_str(&format!(
                                "; nested symlink '{rel_sub}' target content differs ({})",
                                target_report.summary
                            ));
                        }
                    }
                }

                if !identical {
                    let evidence = collect_file_evidence(&path_a, &path_b);
                    attach_embedded_path_evidence(
                        &evidence,
                        &mut categories,
                        &mut report,
                        &mut summary,
                        &mut category_set,
                        "embeds its workspace path",
                    );
                }

                let mut unverified_notes = unverified_a;
                unverified_notes.extend(unverified_b);
                let mut unsupported_notes = unsupported_a;
                unsupported_notes.extend(unsupported_b);
                let has_embedded_path = categories.contains(&DiffCategory::EmbeddedAbsolutePath);

                if !has_embedded_path
                    && !unverified_notes.is_empty()
                    && (identical || report.kind == ArtifactDiffKind::TimestampOnly)
                {
                    all_identical = false;
                    diffs.push(OutputArtifactDiff {
                        relative_path: rel,
                        identical: false,
                        status: "inconclusive_symlink".to_string(),
                        report: None,
                        categories: Vec::new(),
                        summary: format!(
                            "directory output contains unverified nested symlink(s): {}",
                            unverified_notes.join("; ")
                        ),
                    });
                } else if !has_embedded_path
                    && !unsupported_notes.is_empty()
                    && (identical || report.kind == ArtifactDiffKind::TimestampOnly)
                {
                    all_identical = false;
                    diffs.push(OutputArtifactDiff {
                        relative_path: rel,
                        identical: false,
                        status: "unsupported_entry".to_string(),
                        report: None,
                        categories: Vec::new(),
                        summary: format!(
                            "directory output contains unsupported nested entry/entries: {}",
                            unsupported_notes.join("; ")
                        ),
                    });
                } else {
                    if !identical {
                        all_identical = false;
                    }
                    if !unverified_notes.is_empty() {
                        summary.push_str(&format!(
                            "; unverified nested symlink(s): {}",
                            unverified_notes.join("; ")
                        ));
                    }
                    diffs.push(OutputArtifactDiff {
                        relative_path: rel,
                        identical,
                        status,
                        report: Some(report),
                        categories,
                        summary,
                    });
                }
            }
            (
                WorkspaceOutput::ContainedFileSymlink {
                    logical_target: lt_a,
                    resolved_file: rf_a,
                },
                WorkspaceOutput::ContainedFileSymlink {
                    logical_target: lt_b,
                    resolved_file: rf_b,
                },
            ) => {
                let mut report = diff_artifacts(&rf_a, &rf_b, max_entries)?;
                let target_identical =
                    report.bytes_identical && report.kind == ArtifactDiffKind::Identical;
                let logical_identical = lt_a == lt_b;
                let identical = logical_identical && target_identical;
                if !identical {
                    all_identical = false;
                }
                for cat in &report.categories {
                    category_set.insert(*cat);
                }
                let mut categories = report.categories.clone();

                let lt_a_str = lt_a.to_string_lossy().into_owned();
                let lt_b_str = lt_b.to_string_lossy().into_owned();

                if !logical_identical {
                    report.bytes_identical = false;
                    report.kind = ArtifactDiffKind::ContentDiff;
                    report.artifact_type = "symlink".to_string();
                    report.content_changed = report.content_changed.max(1);
                    report.total_diffs = report.total_diffs.max(1);
                    if report.entry_diffs.is_empty() {
                        report.entry_diffs.push(ArtifactEntryDiff {
                            path: rel.clone(),
                            kind: EntryDiffKind::ContentChanged,
                            detail: format!(
                                "symlink target differs: '{lt_a_str}' vs '{lt_b_str}'"
                            ),
                            sha256_a: Some(report.sha256_a.clone()),
                            sha256_b: Some(report.sha256_b.clone()),
                            timestamp_a: None,
                            timestamp_b: None,
                            index_a: None,
                            index_b: None,
                            category: Some(DiffCategory::ContentDiff),
                            categories: vec![DiffCategory::ContentDiff],
                            text_diffs: vec![
                                format!("-{lt_a_str}"),
                                format!("+{lt_b_str}"),
                            ],
                            remediation: Some(
                                remediation_for_category(DiffCategory::ContentDiff).to_string(),
                            ),
                            writer_task: None,
                        });
                    }
                    ensure_content_diff_category(&mut categories, &mut report, &mut category_set);
                }

                let status = report.kind.to_string();
                let mut summary = if logical_identical {
                    report.summary.clone()
                } else {
                    format!(
                        "symlink target differs ('{lt_a_str}' vs '{lt_b_str}'); {}",
                        report.summary
                    )
                };

                if !identical {
                    let roots_a: Vec<&Path> =
                        std::iter::once(dir_a).chain(extra_roots_a.iter().copied()).collect();
                    let roots_b: Vec<&Path> =
                        std::iter::once(dir_b).chain(extra_roots_b.iter().copied()).collect();
                    let mut sym_evidence = symlink_target_embeds_root(&lt_a_str, &roots_a);
                    for item in symlink_target_embeds_root(&lt_b_str, &roots_b) {
                        if !sym_evidence.contains(&item) {
                            sym_evidence.push(item);
                        }
                    }
                    attach_embedded_path_evidence(
                        &sym_evidence,
                        &mut categories,
                        &mut report,
                        &mut summary,
                        &mut category_set,
                        "symlink target embeds its workspace path",
                    );
                    if !target_identical {
                        let file_evidence = collect_file_evidence(&rf_a, &rf_b);
                        attach_embedded_path_evidence(
                            &file_evidence,
                            &mut categories,
                            &mut report,
                            &mut summary,
                            &mut category_set,
                            "embeds its workspace path",
                        );
                    }
                }

                diffs.push(OutputArtifactDiff {
                    relative_path: rel,
                    identical,
                    status,
                    report: Some(report),
                    categories,
                    summary,
                });
            }
            (
                WorkspaceOutput::ContainedFileSymlink {
                    logical_target,
                    resolved_file: rf_a,
                },
                WorkspaceOutput::RegularFile(rf_b),
            ) => {
                all_identical = false;
                let mut report = diff_artifacts(&rf_a, &rf_b, max_entries)?;
                let target_identical =
                    report.bytes_identical && report.kind == ArtifactDiffKind::Identical;
                for cat in &report.categories {
                    category_set.insert(*cat);
                }
                let mut categories = report.categories.clone();
                report.bytes_identical = false;
                report.kind = ArtifactDiffKind::ContentDiff;
                report.artifact_type = "symlink_vs_file".to_string();
                report.content_changed = report.content_changed.max(1);
                report.total_diffs = report.total_diffs.max(1);
                ensure_content_diff_category(&mut categories, &mut report, &mut category_set);

                let lt_str = logical_target.to_string_lossy().into_owned();
                let mut summary = format!(
                    "file type differs (first is symlink -> '{lt_str}', second is regular file); {}",
                    report.summary
                );
                let roots_a: Vec<&Path> =
                    std::iter::once(dir_a).chain(extra_roots_a.iter().copied()).collect();
                let sym_evidence = symlink_target_embeds_root(&lt_str, &roots_a);
                attach_embedded_path_evidence(
                    &sym_evidence,
                    &mut categories,
                    &mut report,
                    &mut summary,
                    &mut category_set,
                    "symlink target embeds its workspace path",
                );
                if !target_identical {
                    let file_evidence = collect_file_evidence(&rf_a, &rf_b);
                    attach_embedded_path_evidence(
                        &file_evidence,
                        &mut categories,
                        &mut report,
                        &mut summary,
                        &mut category_set,
                        "embeds its workspace path",
                    );
                }
                let status = report.kind.to_string();
                diffs.push(OutputArtifactDiff {
                    relative_path: rel,
                    identical: false,
                    status,
                    report: Some(report),
                    categories,
                    summary,
                });
            }
            (
                WorkspaceOutput::RegularFile(rf_a),
                WorkspaceOutput::ContainedFileSymlink {
                    logical_target,
                    resolved_file: rf_b,
                },
            ) => {
                all_identical = false;
                let mut report = diff_artifacts(&rf_a, &rf_b, max_entries)?;
                let target_identical =
                    report.bytes_identical && report.kind == ArtifactDiffKind::Identical;
                for cat in &report.categories {
                    category_set.insert(*cat);
                }
                let mut categories = report.categories.clone();
                report.bytes_identical = false;
                report.kind = ArtifactDiffKind::ContentDiff;
                report.artifact_type = "file_vs_symlink".to_string();
                report.content_changed = report.content_changed.max(1);
                report.total_diffs = report.total_diffs.max(1);
                ensure_content_diff_category(&mut categories, &mut report, &mut category_set);

                let lt_str = logical_target.to_string_lossy().into_owned();
                let mut summary = format!(
                    "file type differs (first is regular file, second is symlink -> '{lt_str}'); {}",
                    report.summary
                );
                let roots_b: Vec<&Path> =
                    std::iter::once(dir_b).chain(extra_roots_b.iter().copied()).collect();
                let sym_evidence = symlink_target_embeds_root(&lt_str, &roots_b);
                attach_embedded_path_evidence(
                    &sym_evidence,
                    &mut categories,
                    &mut report,
                    &mut summary,
                    &mut category_set,
                    "symlink target embeds its workspace path",
                );
                if !target_identical {
                    let file_evidence = collect_file_evidence(&rf_a, &rf_b);
                    attach_embedded_path_evidence(
                        &file_evidence,
                        &mut categories,
                        &mut report,
                        &mut summary,
                        &mut category_set,
                        "embeds its workspace path",
                    );
                }
                let status = report.kind.to_string();
                diffs.push(OutputArtifactDiff {
                    relative_path: rel,
                    identical: false,
                    status,
                    report: Some(report),
                    categories,
                    summary,
                });
            }
            (WorkspaceOutput::Directory(_), _) | (_, WorkspaceOutput::Directory(_)) => {
                all_identical = false;
                diffs.push(OutputArtifactDiff {
                    relative_path: rel.clone(),
                    identical: false,
                    status: "type_mismatch".to_string(),
                    report: None,
                    categories: vec![DiffCategory::ContentDiff],
                    summary: format!(
                        "output '{rel}' type differs (directory in one workspace, file in the other)"
                    ),
                });
            }
        }
    }

    let categories: Vec<DiffCategory> = category_set.into_iter().collect();
    let remediations: Vec<String> = categories
        .iter()
        .map(|&c| remediation_for_category(c).to_string())
        .collect();
    let embedded_absolute_path = categories.contains(&DiffCategory::EmbeddedAbsolutePath);

    Ok(OutputComparisonSummary {
        all_identical,
        diffs,
        categories,
        remediations,
        embedded_absolute_path,
    })
}

/// `entry: line` evidence (at most 3) of `workspace` (as given or canonicalized) inside `output`.
fn workspace_root_evidence(output: &Path, workspace: &Path) -> Vec<String> {
    let mut roots = vec![workspace.to_string_lossy().into_owned()];
    if let Ok(canon) = fs::canonicalize(workspace) {
        let canon = canon.to_string_lossy().into_owned();
        if !roots.contains(&canon) {
            roots.push(canon);
        }
    }
    let mut out = Vec::new();
    for root in roots {
        if let Ok(hits) = crate::artifact_diff::find_root_occurrences(output, &root) {
            for hit in hits {
                let item = format!("{}: {}", hit.entry, hit.line);
                if out.len() < 3 && !out.contains(&item) {
                    out.push(item);
                }
            }
        }
    }
    out
}

fn validate_tasks(tasks: &[String]) -> Result<()> {
    if tasks.is_empty() {
        bail!("at least one Gradle task must be specified");
    }
    Ok(())
}

/// Run the 3-step build-cache relocatability proof using the real `gradlew` binary.
pub fn verify_build_cache(cfg: &VerifyCacheConfig) -> Result<VerifyCacheReport> {
    verify_build_cache_with_runner(cfg, run_gradlew_command)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SingletonGradleFlagGroup {
    MaxWorkers,
    Console,
    Daemon,
    ConfigCache,
}

fn singleton_flag_group(tok: &str) -> Option<SingletonGradleFlagGroup> {
    if tok == "--max-workers"
        || tok.starts_with("--max-workers=")
        || tok.starts_with("-Dorg.gradle.workers.max=")
    {
        Some(SingletonGradleFlagGroup::MaxWorkers)
    } else if tok == "--console" || tok.starts_with("--console=") {
        Some(SingletonGradleFlagGroup::Console)
    } else if tok == "--daemon"
        || tok == "--no-daemon"
        || tok.starts_with("-Dorg.gradle.daemon=")
    {
        Some(SingletonGradleFlagGroup::Daemon)
    } else if tok == "--configuration-cache"
        || tok == "--no-configuration-cache"
        || tok.starts_with("-Dorg.gradle.configuration-cache=")
    {
        Some(SingletonGradleFlagGroup::ConfigCache)
    } else {
        None
    }
}

fn append_hermetic_gradle_flags(args: &mut Vec<String>, user_args: &[String]) {
    if !user_args
        .iter()
        .chain(args.iter())
        .any(|a| singleton_flag_group(a) == Some(SingletonGradleFlagGroup::Console))
    {
        args.push("--console=plain".to_string());
    }
    if !user_args
        .iter()
        .chain(args.iter())
        .any(|a| singleton_flag_group(a) == Some(SingletonGradleFlagGroup::Daemon))
    {
        args.push("--no-daemon".to_string());
    }
    if !user_args
        .iter()
        .chain(args.iter())
        .any(|a| singleton_flag_group(a) == Some(SingletonGradleFlagGroup::ConfigCache))
    {
        args.push("--no-configuration-cache".to_string());
    }
}

/// Assemble Gradle CLI arguments for hermetic verification/audit runs, avoiding duplicate or
/// conflicting `--max-workers`, `--console`, `--daemon`/`--no-daemon`,
/// `--configuration-cache`/`--no-configuration-cache`, and mandatory cache/rerun flags when
/// the caller also supplies `--gradle-arg`.
pub(crate) fn assemble_gradle_args(
    tasks: &[String],
    mandatory_flags: &[String],
    user_args: &[String],
) -> Vec<String> {
    let locks_cache_semantics = mandatory_flags.iter().any(|f| {
        matches!(
            f.as_str(),
            "--build-cache" | "--no-build-cache" | "--rerun-tasks"
        )
    });
    let clean_tasks = strip_project_dir_override_args(tasks);
    let clean_user_args = strip_project_dir_override_args(user_args);

    let mut parsed_user: Vec<(Option<SingletonGradleFlagGroup>, Vec<String>)> = Vec::new();
    let mut i = 0;
    while i < clean_user_args.len() {
        let tok = &clean_user_args[i];
        if locks_cache_semantics
            && (matches!(
                tok.as_str(),
                "--build-cache" | "--no-build-cache" | "--rerun-tasks"
            ) || is_console_suppressing_flag(tok)
                || is_dry_run_flag(tok))
        {
            i += 1;
            continue;
        }
        if (tok == "--max-workers" || tok == "--console") && i + 1 < clean_user_args.len() {
            parsed_user.push((
                singleton_flag_group(tok),
                vec![tok.clone(), clean_user_args[i + 1].clone()],
            ));
            i += 2;
        } else {
            parsed_user.push((singleton_flag_group(tok), vec![tok.clone()]));
            i += 1;
        }
    }

    let last_idx_for = |group: SingletonGradleFlagGroup| -> Option<usize> {
        parsed_user.iter().rposition(|(g, _)| *g == Some(group))
    };
    let last_max_workers = last_idx_for(SingletonGradleFlagGroup::MaxWorkers);
    let last_console = last_idx_for(SingletonGradleFlagGroup::Console);
    let last_daemon = last_idx_for(SingletonGradleFlagGroup::Daemon);
    let last_config_cache = last_idx_for(SingletonGradleFlagGroup::ConfigCache);

    let mandatory_has = |group: SingletonGradleFlagGroup| -> bool {
        mandatory_flags
            .iter()
            .any(|f| singleton_flag_group(f) == Some(group))
    };
    let mandatory_max_workers = mandatory_has(SingletonGradleFlagGroup::MaxWorkers);
    let mandatory_console = mandatory_has(SingletonGradleFlagGroup::Console);
    let mandatory_daemon = mandatory_has(SingletonGradleFlagGroup::Daemon);
    let mandatory_config_cache = mandatory_has(SingletonGradleFlagGroup::ConfigCache);

    let mut args = clean_tasks;
    args.extend(mandatory_flags.iter().cloned());
    if !mandatory_max_workers && last_max_workers.is_none() {
        args.push("--max-workers=2".to_string());
    }
    append_hermetic_gradle_flags(&mut args, &clean_user_args);

    for (idx, (group, tokens)) in parsed_user.into_iter().enumerate() {
        let keep = match group {
            None => true,
            Some(SingletonGradleFlagGroup::MaxWorkers) => {
                !mandatory_max_workers && last_max_workers == Some(idx)
            }
            Some(SingletonGradleFlagGroup::Console) => {
                !mandatory_console && last_console == Some(idx)
            }
            Some(SingletonGradleFlagGroup::Daemon) => {
                !mandatory_daemon && last_daemon == Some(idx)
            }
            Some(SingletonGradleFlagGroup::ConfigCache) => {
                !mandatory_config_cache && last_config_cache == Some(idx)
            }
        };
        if keep {
            args.extend(tokens);
        }
    }
    args
}

#[derive(Default)]
struct TaskOutputProvenance {
    dir_b_output_to_tasks: BTreeMap<String, BTreeSet<String>>,
    dir_b_clean_output_to_tasks: BTreeMap<String, BTreeSet<String>>,
    project_output_to_tasks: BTreeMap<String, BTreeSet<String>>,
    dir_b_manifest_outcomes: BTreeMap<String, String>,
}

fn normalize_provenance_rel_path(raw: &str, roots: &[&Path]) -> Option<String> {
    if raw.is_empty() {
        return None;
    }
    let candidate = if cfg!(windows) {
        raw.replace('\\', "/")
    } else {
        raw.to_string()
    };
    let p = Path::new(&candidate);
    if p.is_absolute() {
        for &root in roots {
            if let Ok(rel) = p.strip_prefix(root) {
                let norm = format_normal_rel_path(rel);
                if !norm.is_empty() {
                    return Some(norm);
                }
            }
            if let Ok(canon_root) = fs::canonicalize(root) {
                if let Ok(rel) = p.strip_prefix(&canon_root) {
                    let norm = format_normal_rel_path(rel);
                    if !norm.is_empty() {
                        return Some(norm);
                    }
                }
            }
        }
        return None;
    }
    let stripped = candidate.trim_start_matches("./").trim_end_matches('/');
    if stripped.is_empty() || stripped == "." {
        None
    } else {
        Some(stripped.to_string())
    }
}

fn collect_provenance_paths_from_value(
    val: Option<&serde_json::Value>,
    roots: &[&Path],
    out: &mut Vec<String>,
) {
    let Some(val) = val else {
        return;
    };
    match val {
        serde_json::Value::Array(items) => {
            for item in items {
                match item {
                    serde_json::Value::String(s) => {
                        if let Some(norm) = normalize_provenance_rel_path(s, roots) {
                            out.push(norm);
                        }
                    }
                    serde_json::Value::Object(obj) => {
                        if let Some(s) = obj.get("path").and_then(|v| v.as_str()) {
                            if let Some(norm) = normalize_provenance_rel_path(s, roots) {
                                out.push(norm);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        serde_json::Value::Object(obj) => {
            for k in obj.keys() {
                if let Some(norm) = normalize_provenance_rel_path(k, roots) {
                    out.push(norm);
                }
            }
        }
        _ => {}
    }
}

fn load_provenance_file_into(
    path: &Path,
    roots: &[&Path],
    output_to_tasks: &mut BTreeMap<String, BTreeSet<String>>,
    mut dir_b_manifest_outcomes: Option<&mut BTreeMap<String, String>>,
) -> bool {
    let Ok(raw) = fs::read_to_string(path) else {
        return false;
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return false;
    };
    let mut loaded_any = false;
    if let Some(map) = val.get("artifactWriters").and_then(|v| v.as_object()) {
        for (out_path, task_val) in map {
            if let (Some(task), Some(norm)) = (
                task_val.as_str().map(str::trim).filter(|s| !s.is_empty()),
                normalize_provenance_rel_path(out_path, roots),
            ) {
                output_to_tasks
                    .entry(norm)
                    .or_default()
                    .insert(task.to_string());
                loaded_any = true;
            }
        }
    }
    if let Some(tasks) = val.get("tasks").and_then(|v| v.as_array()) {
        for task_val in tasks {
            let Some(obj) = task_val.as_object() else {
                continue;
            };
            let Some(task_path) = obj
                .get("taskPath")
                .or_else(|| obj.get("task_path"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            if let Some(outcomes) = dir_b_manifest_outcomes.as_deref_mut() {
                let manifest_outcome = obj
                    .get("outcome")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .map(|s| if s == "EXECUTED" { "" } else { s })
                    .map(str::to_string)
                    .or_else(|| {
                        let did_work = obj.get("didWork").and_then(|v| v.as_bool())?;
                        let skipped = obj.get("skipped").and_then(|v| v.as_bool()).unwrap_or(false);
                        if did_work && !skipped {
                            Some(String::new())
                        } else {
                            None
                        }
                    });
                if let Some(outcome) = manifest_outcome {
                    outcomes
                        .entry(task_path.to_string())
                        .or_insert(outcome);
                }
            }
            let mut paths = Vec::new();
            for key in [
                "outputs",
                "outputFiles",
                "output_files",
                "outputDirs",
                "output_dirs",
                "declaredOutputs",
                "declared_outputs",
                "outputPaths",
                "output_paths",
            ] {
                collect_provenance_paths_from_value(obj.get(key), roots, &mut paths);
            }
            if !paths.is_empty() {
                loaded_any = true;
                for norm in paths {
                    output_to_tasks
                        .entry(norm)
                        .or_default()
                        .insert(task_path.to_string());
                }
            }
        }
    }
    loaded_any
}

fn collect_verify_cache_provenance(
    dir_b: &Path,
    dir_b_clean: &Path,
    project_dir: &Path,
) -> TaskOutputProvenance {
    const MANIFEST_RELS: &[&str] = &[
        ".rewind/verify-cache-task-outputs.json",
        "build/reports/rewind/task-io-manifest.json",
        ".rewind/task-io-manifest.json",
        "build/reports/rewind/cache-fingerprints.json",
        "build/reports/rewind/artifact-writers.json",
        ".rewind/artifact-writers.json",
    ];
    let roots = [dir_b, dir_b_clean, project_dir];
    let mut provenance = TaskOutputProvenance::default();
    let mut loaded_from_runs = false;

    for rel in MANIFEST_RELS {
        if load_provenance_file_into(
            &dir_b.join(rel),
            &roots,
            &mut provenance.dir_b_output_to_tasks,
            Some(&mut provenance.dir_b_manifest_outcomes),
        ) {
            loaded_from_runs = true;
        }
    }
    for rel in MANIFEST_RELS {
        if load_provenance_file_into(
            &dir_b_clean.join(rel),
            &roots,
            &mut provenance.dir_b_clean_output_to_tasks,
            None,
        ) {
            loaded_from_runs = true;
        }
    }
    if !loaded_from_runs {
        for rel in MANIFEST_RELS {
            load_provenance_file_into(
                &project_dir.join(rel),
                &roots,
                &mut provenance.project_output_to_tasks,
                None,
            );
        }
    }
    provenance
}

fn lookup_task_outcome<'a>(outcomes: &'a BTreeMap<String, String>, task: &str) -> Option<&'a str> {
    if let Some(v) = outcomes.get(task) {
        return Some(v.as_str());
    }
    let norm = task.trim_start_matches(':');
    outcomes
        .iter()
        .find(|(k, _)| k.trim_start_matches(':') == norm)
        .map(|(_, v)| v.as_str())
}

fn task_matches_set(tasks: &[String], candidate: &str) -> bool {
    let norm = candidate.trim_start_matches(':');
    tasks
        .iter()
        .any(|t| t == candidate || t.trim_start_matches(':') == norm)
}

fn lookup_map_owners(
    rel_path: &str,
    map: &BTreeMap<String, BTreeSet<String>>,
) -> BTreeSet<String> {
    let mut owners = BTreeSet::new();
    for (manifest_path, tasks) in map {
        if manifest_path == rel_path
            || rel_path.starts_with(&format!("{manifest_path}/"))
            || manifest_path.starts_with(&format!("{rel_path}/"))
        {
            owners.extend(tasks.iter().cloned());
        }
    }
    owners
}

fn resolve_dir_b_owners(
    rel_path: &str,
    report: Option<&ArtifactDiffReport>,
    provenance: &TaskOutputProvenance,
) -> BTreeSet<String> {
    let mut owners = lookup_map_owners(rel_path, &provenance.dir_b_output_to_tasks);
    if let Some(rep) = report {
        for task in rep.writer_attribution.values() {
            let trimmed = task.trim();
            if !trimmed.is_empty() {
                owners.insert(trimmed.to_string());
            }
        }
    }
    owners
}

fn normalize_owner_task_set(tasks: &BTreeSet<String>) -> BTreeSet<String> {
    tasks
        .iter()
        .map(|t| t.trim_start_matches(':').to_string())
        .collect()
}

fn has_conflicting_ownership(
    rel_path: &str,
    report: Option<&ArtifactDiffReport>,
    provenance: &TaskOutputProvenance,
) -> bool {
    let owners_b = resolve_dir_b_owners(rel_path, report, provenance);
    let owners_clean = lookup_map_owners(rel_path, &provenance.dir_b_clean_output_to_tasks);
    if owners_clean.is_empty() {
        return false;
    }
    if owners_b.is_empty() {
        return !provenance.dir_b_output_to_tasks.is_empty();
    }
    normalize_owner_task_set(&owners_b) != normalize_owner_task_set(&owners_clean)
}

fn output_embeds_workspace_root(canon_ws: &Path, rel: &Path, target_root: &Path) -> bool {
    match inspect_workspace_output(canon_ws, rel) {
        Ok(WorkspaceOutput::RegularFile(path)) | Ok(WorkspaceOutput::Directory(path)) => {
            !workspace_root_evidence(&path, target_root).is_empty()
        }
        Ok(WorkspaceOutput::ContainedFileSymlink {
            logical_target,
            resolved_file,
        }) => {
            !symlink_target_embeds_root(&logical_target.to_string_lossy(), &[target_root]).is_empty()
                || !workspace_root_evidence(&resolved_file, target_root).is_empty()
        }
        _ => false,
    }
}

fn is_explicitly_uncached_output(
    diff: &OutputArtifactDiff,
    canon_b: &Path,
    dir_a: &Path,
    provenance: &TaskOutputProvenance,
    from_cache_tasks: &[String],
    outcomes_b: &BTreeMap<String, String>,
    outcomes_clean: &BTreeMap<String, String>,
) -> bool {
    if is_uncompared_status(&diff.status) {
        return false;
    }
    if has_conflicting_ownership(&diff.relative_path, diff.report.as_ref(), provenance) {
        return false;
    }
    let owners = resolve_dir_b_owners(&diff.relative_path, diff.report.as_ref(), provenance);
    if owners.is_empty() {
        return false;
    }
    let all_owners_uncached_executed = owners.iter().all(|owner| {
        if is_from_cache_task(owner, from_cache_tasks, provenance) {
            return false;
        }
        let outcome_b = lookup_task_outcome(outcomes_b, owner)
            .or_else(|| lookup_task_outcome(&provenance.dir_b_manifest_outcomes, owner));
        let Some(ob) = outcome_b else {
            return false;
        };
        if !ob.is_empty() {
            return false;
        }
        if let Some(oc) = lookup_task_outcome(outcomes_clean, owner) {
            if !oc.is_empty() {
                return false;
            }
        }
        true
    });
    if !all_owners_uncached_executed {
        return false;
    }
    !output_embeds_workspace_root(canon_b, Path::new(&diff.relative_path), dir_a)
}

/// Run the 3-step build-cache relocatability proof using a custom/mock Gradle runner.
///
/// Steps:
/// 1. Populate an isolated local Gradle build cache from `dirA`.
/// 2. Restore from that isolated build cache in a longer path `dirB`, checking `FROM-CACHE`.
/// 3. Run a clean `--no-build-cache --rerun-tasks` build in `dirB_clean`.
/// 4. Diff restored vs clean outputs via [`diff_artifacts`].
pub fn verify_build_cache_with_runner<F>(
    cfg: &VerifyCacheConfig,
    mut runner: F,
) -> Result<VerifyCacheReport>
where
    F: FnMut(&GradleInvocation) -> Result<GradleInvocationOutput>,
{
    validate_tasks(&cfg.tasks)?;
    if !cfg.project_dir.is_dir() {
        bail!(
            "project_dir '{}' is not a directory",
            cfg.project_dir.display()
        );
    }
    let explicit_outputs = relativize_output_paths(&cfg.project_dir, &cfg.output_paths)?;

    if let Some(flag) = find_project_dir_override_flag(&cfg.tasks, &cfg.gradle_args) {
        let reason = format!(
            "Gradle flag '{flag}' overrides the project directory and would escape the isolated cache-verification workspace"
        );
        return Ok(VerifyCacheReport {
            relocatable: false,
            verdict: CacheRelocationVerdict::Inconclusive,
            verdict_reason: Some(reason.clone()),
            cache_entries_stored: 0,
            compared_outputs: 0,
            identical_outputs: 0,
            non_reproducible_outputs: Vec::new(),
            from_cache_observed: false,
            embedded_absolute_path: false,
            cache_dir: String::new(),
            dir_a: String::new(),
            dir_b: String::new(),
            dir_b_clean: String::new(),
            runs: Vec::new(),
            diffs: Vec::new(),
            categories: Vec::new(),
            remediations: vec![
                "Remove `-p` / `--project-dir` overrides from `--gradle-arg` or tasks and pass the target project root via `--dir` instead."
                    .to_string(),
            ],
            failure_detail: None,
            summary: format!("Build-cache relocatability INCONCLUSIVE: {reason}."),
        });
    }

    if let Some(flag) = cfg
        .gradle_args
        .iter()
        .chain(cfg.tasks.iter())
        .find(|tok| is_console_suppressing_flag(tok) || is_dry_run_flag(tok))
    {
        let reason = format!(
            "Gradle flag '{flag}' suppresses or skips task console outcomes required to verify build-cache relocation"
        );
        return Ok(VerifyCacheReport {
            relocatable: false,
            verdict: CacheRelocationVerdict::Inconclusive,
            verdict_reason: Some(reason.clone()),
            cache_entries_stored: 0,
            compared_outputs: 0,
            identical_outputs: 0,
            non_reproducible_outputs: Vec::new(),
            from_cache_observed: false,
            embedded_absolute_path: false,
            cache_dir: String::new(),
            dir_a: String::new(),
            dir_b: String::new(),
            dir_b_clean: String::new(),
            runs: Vec::new(),
            diffs: Vec::new(),
            categories: Vec::new(),
            remediations: vec![
                "Remove `--quiet`, `-q`, `--warn`, `-w`, `--dry-run`, and `-m` from `--gradle-arg` and re-run `rewind build verify cache`."
                    .to_string(),
            ],
            failure_detail: None,
            summary: format!("Build-cache relocatability INCONCLUSIVE: {reason}."),
        });
    }

    let temp = TempDirGuard::new("verify-cache")?;
    let cache_dir = temp.path().join("local-build-cache");
    fs::create_dir_all(&cache_dir)?;

    let init_script_path = temp.path().join("rewind-local-cache.init.gradle");
    fs::write(&init_script_path, build_cache_init_script(&cache_dir))?;
    let init_script_str = init_script_path.to_string_lossy().into_owned();

    let dir_a = temp.path().join("a");
    let dir_b = temp
        .path()
        .join("b-relocatability-longer-workspace-path");
    let dir_b_clean = temp
        .path()
        .join("b-clean-relocatability-longer-workspace-path");

    let skip_rel_paths: Vec<PathBuf> = explicit_outputs.iter().map(PathBuf::from).collect();
    copy_project_for_build_excluding(&cfg.project_dir, &dir_a, &skip_rel_paths)?;
    copy_project_for_build_excluding(&cfg.project_dir, &dir_b, &skip_rel_paths)?;
    copy_project_for_build_excluding(&cfg.project_dir, &dir_b_clean, &skip_rel_paths)?;

    // Run 1: populate isolated local Gradle cache from dirA.
    let args_a = assemble_gradle_args(
        &cfg.tasks,
        &[
            "--build-cache".to_string(),
            "--rerun-tasks".to_string(),
            "--init-script".to_string(),
            init_script_str.clone(),
        ],
        &cfg.gradle_args,
    );

    let out_a = runner(&GradleInvocation {
        work_dir: dir_a.clone(),
        args: args_a.clone(),
    })?;
    let run_a_summary = CacheVerifyRunSummary {
        label: "populate_cache_dirA".to_string(),
        work_dir: dir_a.to_string_lossy().into_owned(),
        args: args_a,
        exit_code: out_a.exit_code,
        from_cache_tasks: parse_from_cache_tasks(&out_a.stdout, &out_a.stderr),
    };
    if out_a.exit_code != 0 {
        bail!(
            "baseline cache-populate build in dirA failed with exit code {}: {}",
            out_a.exit_code,
            excerpt(&out_a.stdout, &out_a.stderr)
        );
    }
    // Measured before dirB runs (dirB pushes its own misses into the same cache).
    let cache_entries_stored = count_build_cache_entries(&cache_dir);

    // Run 2: restore from isolated cache in longer path dirB.
    let args_b = assemble_gradle_args(
        &cfg.tasks,
        &[
            "--build-cache".to_string(),
            "--init-script".to_string(),
            init_script_str,
        ],
        &cfg.gradle_args,
    );

    let out_b = runner(&GradleInvocation {
        work_dir: dir_b.clone(),
        args: args_b.clone(),
    })?;
    let from_cache_tasks = parse_from_cache_tasks(&out_b.stdout, &out_b.stderr);
    let from_cache_tasks_len = from_cache_tasks.len();
    let from_cache_observed = !from_cache_tasks.is_empty();
    let cache_entries_after_b = count_build_cache_entries(&cache_dir);
    let run_b_summary = CacheVerifyRunSummary {
        label: "restore_cache_dirB".to_string(),
        work_dir: dir_b.to_string_lossy().into_owned(),
        args: args_b,
        exit_code: out_b.exit_code,
        from_cache_tasks,
    };

    // Run 3: clean build without cache in dirB_clean.
    let args_clean = assemble_gradle_args(
        &cfg.tasks,
        &[
            "--no-build-cache".to_string(),
            "--rerun-tasks".to_string(),
        ],
        &cfg.gradle_args,
    );

    let out_clean = runner(&GradleInvocation {
        work_dir: dir_b_clean.clone(),
        args: args_clean.clone(),
    })?;
    let run_clean_summary = CacheVerifyRunSummary {
        label: "clean_build_dirB_clean".to_string(),
        work_dir: dir_b_clean.to_string_lossy().into_owned(),
        args: args_clean,
        exit_code: out_clean.exit_code,
        from_cache_tasks: parse_from_cache_tasks(&out_clean.stdout, &out_clean.stderr),
    };
    if out_clean.exit_code != 0 {
        bail!(
            "clean reference build in dirB_clean failed with exit code {}: {}",
            out_clean.exit_code,
            excerpt(&out_clean.stdout, &out_clean.stderr)
        );
    }

    let runs = vec![run_a_summary, run_b_summary, run_clean_summary];

    if out_b.exit_code != 0 {
        let failure_detail = Some(format!(
            "cached build in dirB failed with exit code {}: {}",
            out_b.exit_code,
            excerpt(&out_b.stdout, &out_b.stderr)
        ));
        let (verdict, verdict_reason, remediations, summary) =
            if cache_entries_stored == 0 && !from_cache_observed {
                let reason = format!(
                    "build in dirB failed (exit code {}), and dirA stored 0 build-cache entries with no FROM-CACHE hit observed: failure cannot be attributed to cache relocation",
                    out_b.exit_code
                );
                (
                    CacheRelocationVerdict::Inconclusive,
                    Some(reason.clone()),
                    vec![
                        "Inspect `failureDetail` to resolve the dirB build failure and ensure the build cache is enabled with cacheable tasks before re-running `rewind build verify cache`."
                            .to_string(),
                    ],
                    format!("Build-cache relocatability INCONCLUSIVE: {reason}."),
                )
            } else if from_cache_observed {
                let reason = format!(
                    "the build restored from the relocated cache failed in dirB (exit code {})",
                    out_b.exit_code
                );
                (
                    CacheRelocationVerdict::NotRelocatable,
                    Some(reason),
                    Vec::new(),
                    format!(
                        "Build-cache restore failed in dirB (exit code {}).",
                        out_b.exit_code
                    ),
                )
            } else {
                let reason = format!(
                    "dirA stored {cache_entries_stored} build-cache entr(ies) but dirB at a different path got no FROM-CACHE hit and failed (exit code {})",
                    out_b.exit_code
                );
                (
                    CacheRelocationVerdict::NotRelocatable,
                    Some(reason),
                    Vec::new(),
                    format!(
                        "Build-cache restore failed in dirB (exit code {}).",
                        out_b.exit_code
                    ),
                )
            };
        return Ok(VerifyCacheReport {
            relocatable: false,
            verdict,
            verdict_reason,
            cache_entries_stored,
            compared_outputs: 0,
            identical_outputs: 0,
            non_reproducible_outputs: Vec::new(),
            from_cache_observed,
            embedded_absolute_path: false,
            cache_dir: cache_dir.to_string_lossy().into_owned(),
            dir_a: dir_a.to_string_lossy().into_owned(),
            dir_b: dir_b.to_string_lossy().into_owned(),
            dir_b_clean: dir_b_clean.to_string_lossy().into_owned(),
            runs,
            diffs: Vec::new(),
            categories: Vec::new(),
            remediations,
            failure_detail,
            summary,
        });
    }

    let outcomes_a = parse_gradle_task_outcomes(&out_a.stdout, &out_a.stderr);
    let outcomes_b = parse_gradle_task_outcomes(&out_b.stdout, &out_b.stderr);
    let outcomes_clean = parse_gradle_task_outcomes(&out_clean.stdout, &out_clean.stderr);
    let provenance = collect_verify_cache_provenance(&dir_b, &dir_b_clean, &cfg.project_dir);
    let canon_b = fs::canonicalize(&dir_b).unwrap_or_else(|_| dir_b.to_path_buf());
    let from_cache_list = &runs[1].from_cache_tasks;

    let cmp = compare_build_outputs_with_provenance(
        &dir_b,
        &dir_b_clean,
        &[&dir_a],
        &[],
        &explicit_outputs,
        Some((&provenance, from_cache_list)),
        cfg.max_diff_entries,
    )?;

    let mut attributed_diffs = Vec::new();
    let mut ignored_uncached_differing = Vec::new();
    let mut ignored_uncached_total = 0usize;
    for d in cmp.diffs {
        if is_explicitly_uncached_output(
            &d,
            &canon_b,
            &dir_a,
            &provenance,
            from_cache_list,
            &outcomes_b,
            &outcomes_clean,
        ) {
            ignored_uncached_total += 1;
            if !d.identical {
                ignored_uncached_differing.push(d.relative_path);
            }
        } else {
            attributed_diffs.push(d);
        }
    }

    let filtered_summary = OutputComparisonSummary {
        all_identical: attributed_diffs.iter().all(|d| d.identical),
        diffs: attributed_diffs,
        categories: Vec::new(),
        remediations: Vec::new(),
        embedded_absolute_path: false,
    };
    let (mismatched, timestamps) = filtered_summary.relocation_counts();
    let compared_outputs = filtered_summary
        .diffs
        .iter()
        .filter(|d| !is_uncompared_status(&d.status))
        .count();
    let conflicting_ownership_outputs: Vec<String> = filtered_summary
        .diffs
        .iter()
        .filter(|d| !is_uncompared_status(&d.status))
        .filter(|d| has_conflicting_ownership(&d.relative_path, d.report.as_ref(), &provenance))
        .map(|d| d.relative_path.clone())
        .collect();
    let verified_from_cache_outputs = filtered_summary
        .diffs
        .iter()
        .filter(|d| !is_uncompared_status(&d.status))
        .filter(|d| !has_conflicting_ownership(&d.relative_path, d.report.as_ref(), &provenance))
        .filter(|d| {
            resolve_dir_b_owners(&d.relative_path, d.report.as_ref(), &provenance)
                .iter()
                .any(|owner| is_from_cache_task(owner, from_cache_list, &provenance))
        })
        .count();
    let identical_outputs = filtered_summary
        .diffs
        .iter()
        .filter(|d| d.identical)
        .count();
    let differing: Vec<OutputArtifactDiff> = filtered_summary
        .diffs
        .into_iter()
        .filter(|d| !d.identical)
        .collect();
    let mut filtered_cat_set = BTreeSet::new();
    for d in &differing {
        for &cat in &d.categories {
            filtered_cat_set.insert(cat);
        }
    }
    let categories: Vec<DiffCategory> = filtered_cat_set.into_iter().collect();
    let remediations: Vec<String> = categories
        .iter()
        .map(|&c| remediation_for_category(c).to_string())
        .collect();
    let embedded_absolute_path = categories.contains(&DiffCategory::EmbeddedAbsolutePath);

    let is_timestamp_only = |d: &OutputArtifactDiff| d.is_pure_timestamp_only();
    let is_missing_in_both = |d: &OutputArtifactDiff| d.status == "missing_in_both";
    let is_unverified_symlink = |d: &OutputArtifactDiff| {
        matches!(
            d.status.as_str(),
            "inconclusive_symlink" | "unsupported_entry"
        )
    };
    // Outputs absent on one side, or embedding a workspace path, are relocation failures.
    // Outputs missing in both workspaces or unverified symlinks indicate inconclusive verification.
    let relocation_breaking: Vec<&str> = differing
        .iter()
        .filter(|d| {
            !is_uncompared_status(&d.status)
                && (d.report.is_none()
                    || d.categories.contains(&DiffCategory::EmbeddedAbsolutePath))
        })
        .map(|d| d.relative_path.as_str())
        .collect();
    let missing_in_both_outputs: Vec<&str> = differing
        .iter()
        .filter(|d| is_missing_in_both(d))
        .map(|d| d.relative_path.as_str())
        .collect();
    let unverified_symlink_outputs: Vec<&str> = differing
        .iter()
        .filter(|d| is_unverified_symlink(d))
        .map(|d| d.relative_path.as_str())
        .collect();
    let non_reproducible_outputs: Vec<String> = differing
        .iter()
        .filter(|d| {
            d.report.is_some() && !d.categories.contains(&DiffCategory::EmbeddedAbsolutePath)
        })
        .map(|d| d.relative_path.clone())
        .collect();
    let content_non_reproducible: Vec<&str> = differing
        .iter()
        .filter(|d| {
            d.report.is_some()
                && !is_timestamp_only(d)
                && !d.categories.contains(&DiffCategory::EmbeddedAbsolutePath)
        })
        .map(|d| d.relative_path.as_str())
        .collect();
    let checked = format!(
        "{compared_outputs} output(s) compared, {identical_outputs} identical, {timestamps} timestamp-only"
    );

    let reexecuted_in_b: Vec<String> = outcomes_b
        .iter()
        .filter(|(task, out_b_status)| {
            out_b_status.is_empty()
                && outcomes_a
                    .get(*task)
                    .is_some_and(|out_a_status| out_a_status.is_empty())
        })
        .map(|(task, _)| task.clone())
        .collect();
    let all_b_up_to_date_or_skipped = !outcomes_b.is_empty()
        && outcomes_b
            .values()
            .all(|o| matches!(o.as_str(), "UP-TO-DATE" | "NO-SOURCE" | "SKIPPED"));
    let missing_console_evidence = outcomes_a.is_empty() || outcomes_b.is_empty();
    let partial_cache_miss = from_cache_observed
        && (from_cache_tasks_len < cache_entries_stored
            || cache_entries_after_b > cache_entries_stored);

    let (verdict, verdict_reason, summary) = if missing_console_evidence {
        let missing_side = match (outcomes_a.is_empty(), outcomes_b.is_empty()) {
            (true, true) => "dirA and dirB",
            (true, false) => "dirA",
            (false, true) => "dirB",
            (false, false) => unreachable!(),
        };
        let reason = format!(
            "no Gradle task outcome lines (`> Task :...`) were observed in {missing_side} console output (console output may be suppressed by `--quiet`/`-q` or logging configuration)"
        );
        (
            CacheRelocationVerdict::Inconclusive,
            Some(reason.clone()),
            format!("Build-cache relocatability INCONCLUSIVE: {reason} ({checked})."),
        )
    } else if !from_cache_observed && all_b_up_to_date_or_skipped {
        let reason = if compared_outputs == 0 {
            format!(
                "no FROM-CACHE hit in dirB and 0 outputs compared (all {} task(s) UP-TO-DATE/NO-SOURCE/SKIPPED)",
                outcomes_b.len()
            )
        } else {
            format!(
                "no FROM-CACHE hit in dirB (all {} task(s) UP-TO-DATE/NO-SOURCE/SKIPPED)",
                outcomes_b.len()
            )
        };
        (
            CacheRelocationVerdict::Inconclusive,
            Some(reason.clone()),
            format!("Build-cache relocatability INCONCLUSIVE: {reason}."),
        )
    } else if !from_cache_observed && cache_entries_stored > 0 {
        let reason = format!(
            "dirA stored {cache_entries_stored} build-cache entr(ies) but dirB at a different path got no FROM-CACHE hit: cache keys are path-sensitive"
        );
        (
            CacheRelocationVerdict::NotRelocatable,
            Some(reason.clone()),
            format!("Build cache is NOT relocatable: {reason} ({checked})."),
        )
    } else if partial_cache_miss {
        let reexec_detail = if reexecuted_in_b.is_empty() {
            String::new()
        } else {
            format!(" (re-executed tasks: {})", reexecuted_in_b.join(", "))
        };
        let reason = if from_cache_tasks_len < cache_entries_stored {
            format!(
                "dirA stored {cache_entries_stored} build-cache entr(ies) but dirB only restored {from_cache_tasks_len} FROM-CACHE task(s){reexec_detail}: cache keys are path-sensitive"
            )
        } else {
            let extra = cache_entries_after_b.saturating_sub(cache_entries_stored);
            format!(
                "dirA stored {cache_entries_stored} build-cache entr(ies) and dirB restored {from_cache_tasks_len} FROM-CACHE task(s), but dirB missed cache and stored {extra} additional entr(ies){reexec_detail}: cache keys are path-sensitive"
            )
        };
        (
            CacheRelocationVerdict::NotRelocatable,
            Some(reason.clone()),
            format!("Build cache is NOT relocatable: {reason} ({checked})."),
        )
    } else if !from_cache_observed {
        let reason = "no FROM-CACHE hit in dirB and dirA stored no build-cache entries (build cache disabled, or no cacheable task ran)".to_string();
        (
            CacheRelocationVerdict::Inconclusive,
            Some(reason.clone()),
            format!("Build-cache relocatability INCONCLUSIVE: {reason}; nothing was restored from cache ({checked})."),
        )
    } else if !relocation_breaking.is_empty() {
        let reason = format!(
            "{} output(s) restored from cache are missing or embed an absolute workspace path: {}",
            relocation_breaking.len(),
            relocation_breaking.join(", ")
        );
        (
            CacheRelocationVerdict::NotRelocatable,
            Some(reason.clone()),
            format!("Build cache is NOT relocatable: {reason} ({checked})."),
        )
    } else if mismatched > 0 {
        let reason = format!(
            "cache keys relocated (FROM-CACHE hits in dirB) but {} output(s) are not reproducible (content differs from a clean build without an embedded path): {}",
            content_non_reproducible.len(),
            content_non_reproducible.join(", ")
        );
        (
            CacheRelocationVerdict::NotReproducible,
            Some(reason.clone()),
            format!("Build-cache key relocated, but outputs are NOT reproducible: {reason} ({checked})."),
        )
    } else if !missing_in_both_outputs.is_empty() {
        let reason = format!(
            "explicit --output-path output(s) were not produced in either dirB or dirB_clean: {}",
            missing_in_both_outputs.join(", ")
        );
        (
            CacheRelocationVerdict::Inconclusive,
            Some(reason.clone()),
            format!("Build-cache relocatability INCONCLUSIVE: {reason} ({checked})."),
        )
    } else if !unverified_symlink_outputs.is_empty() {
        let reason = format!(
            "build output(s) include escaping, dangling, cyclic, or unsupported symlink/entry target(s) that cannot be safely verified: {}",
            unverified_symlink_outputs.join(", ")
        );
        (
            CacheRelocationVerdict::Inconclusive,
            Some(reason.clone()),
            format!("Build-cache relocatability INCONCLUSIVE: {reason} ({checked})."),
        )
    } else if !conflicting_ownership_outputs.is_empty() {
        let reason = format!(
            "task output provenance conflicted between dirB and dirB_clean for {} output(s): {}",
            conflicting_ownership_outputs.len(),
            conflicting_ownership_outputs.join(", ")
        );
        (
            CacheRelocationVerdict::Inconclusive,
            Some(reason.clone()),
            format!("Build-cache relocatability INCONCLUSIVE: {reason} ({checked})."),
        )
    } else if compared_outputs == 0 {
        let reason = if ignored_uncached_total > 0 {
            format!(
                "FROM-CACHE hits were observed, but all {ignored_uncached_total} discovered output(s) belonged to uncached task(s) with 0 cached outputs to compare (pass --output-path for cached outputs)"
            )
        } else {
            "FROM-CACHE hits were observed but no build outputs were discovered to compare (pass --output-path)".to_string()
        };
        (
            CacheRelocationVerdict::Inconclusive,
            Some(reason.clone()),
            format!("Build-cache relocatability INCONCLUSIVE: {reason}."),
        )
    } else if explicit_outputs.is_empty() && verified_from_cache_outputs == 0 {
        let reason = "FROM-CACHE hits were observed, but none of the compared outputs could be verified as outputs of a FROM-CACHE task (task output provenance unavailable or unmatched; pass --output-path)".to_string();
        (
            CacheRelocationVerdict::Inconclusive,
            Some(reason.clone()),
            format!("Build-cache relocatability INCONCLUSIVE: {reason} ({checked})."),
        )
    } else {
        let ts_note = if timestamps > 0 {
            format!(
                "; {timestamps} output(s) differ only in timestamps: {}",
                non_reproducible_outputs.join(", ")
            )
        } else {
            String::new()
        };
        let uncached_note = if !ignored_uncached_differing.is_empty() {
            format!(
                "; excluded {} uncached task output(s): {}",
                ignored_uncached_differing.len(),
                ignored_uncached_differing.join(", ")
            )
        } else {
            String::new()
        };
        (
            CacheRelocationVerdict::Relocatable,
            None,
            format!(
                "Build cache is relocatable across distinct workspace paths ({checked}, FROM-CACHE observed{ts_note}{uncached_note})."
            ),
        )
    };

    Ok(VerifyCacheReport {
        relocatable: verdict == CacheRelocationVerdict::Relocatable,
        verdict,
        verdict_reason,
        cache_entries_stored,
        compared_outputs,
        identical_outputs,
        non_reproducible_outputs,
        from_cache_observed,
        embedded_absolute_path,
        cache_dir: cache_dir.to_string_lossy().into_owned(),
        dir_a: dir_a.to_string_lossy().into_owned(),
        dir_b: dir_b.to_string_lossy().into_owned(),
        dir_b_clean: dir_b_clean.to_string_lossy().into_owned(),
        runs,
        diffs: differing,
        categories,
        remediations,
        failure_detail: None,
        summary,
    })
}

/// Count entries in an isolated Gradle local build cache directory (ignores Gradle's
/// `gc.properties`, lock files and hidden files).
fn count_build_cache_entries(cache_dir: &Path) -> usize {
    let Ok(entries) = fs::read_dir(cache_dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            !(name == "gc.properties" || name.ends_with(".lock") || name.starts_with('.'))
        })
        .count()
}

fn excerpt(stdout: &str, stderr: &str) -> String {
    let mut lines: Vec<&str> = Vec::new();
    if !stderr.trim().is_empty() {
        lines.extend(stderr.lines().filter(|l| !l.trim().is_empty()));
    }
    if !stdout.trim().is_empty() {
        lines.extend(stdout.lines().filter(|l| !l.trim().is_empty()));
    }
    if lines.len() <= 30 {
        lines.join("\n")
    } else {
        let omitted = lines.len() - 30;
        let head = lines[..15].join("\n");
        let tail = lines[lines.len() - 15..].join("\n");
        format!("{head}\n... ({omitted} lines omitted) ...\n{tail}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_sample_project(root: &Path) {
        fs::create_dir_all(root.join("src/main/java")).unwrap();
        fs::create_dir_all(root.join("build/stale")).unwrap();
        fs::create_dir_all(root.join(".git/objects")).unwrap();
        fs::create_dir_all(root.join(".gradle/8.0")).unwrap();
        fs::create_dir_all(root.join(".rewind/runs")).unwrap();
        fs::create_dir_all(root.join("target/debug")).unwrap();

        fs::write(root.join("settings.gradle"), "rootProject.name = 'demo'\n").unwrap();
        fs::write(root.join("build.gradle"), "// demo\n").unwrap();
        fs::write(root.join("src/main/java/App.java"), "class App {}\n").unwrap();
        fs::write(root.join("build/stale/old.jar"), "old").unwrap();
        fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(root.join(".gradle/8.0/lock"), "lock").unwrap();
        fs::write(root.join(".rewind/runs/r1.json"), "{}").unwrap();
        fs::write(root.join("target/debug/bin"), "bin").unwrap();

        let gradlew = root.join("gradlew");
        fs::write(&gradlew, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(&gradlew).unwrap().permissions();
            perms.set_mode(0o644);
            fs::set_permissions(&gradlew, perms).unwrap();
        }
    }

    #[test]
    fn copy_project_skips_build_artifacts_and_preserves_gradlew_exec_bit() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        create_sample_project(src.path());

        copy_project_for_build(src.path(), dst.path()).unwrap();

        assert!(dst.path().join("settings.gradle").is_file());
        assert!(dst.path().join("src/main/java/App.java").is_file());
        assert!(dst.path().join("gradlew").is_file());
        assert!(dst.path().join(".git").is_dir());
        assert!(dst.path().join(".git/HEAD").is_file());
        assert!(!dst.path().join(".gradle").exists());
        assert!(!dst.path().join("build").exists());
        assert!(!dst.path().join("target").exists());
        assert!(!dst.path().join(".rewind").exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(dst.path().join("gradlew"))
                .unwrap()
                .permissions()
                .mode();
            assert_ne!(mode & 0o100, 0, "gradlew must be executable after copy");
        }
    }

    fn extract_init_cache_dir(args: &[String]) -> PathBuf {
        let idx = args.iter().position(|a| a == "--init-script").unwrap();
        let script = fs::read_to_string(&args[idx + 1]).unwrap();
        let start = script.find("new File(\"").unwrap() + "new File(\"".len();
        let end = script[start..].find("\")").unwrap() + start;
        PathBuf::from(&script[start..end])
    }

    #[test]
    fn verify_build_cache_passes_when_relocatable_and_from_cache_observed() {
        let proj = tempfile::tempdir().unwrap();
        create_sample_project(proj.path());

        let cfg = VerifyCacheConfig {
            project_dir: proj.path().to_path_buf(),
            tasks: vec!["jar".to_string()],
            output_paths: vec!["build/libs/app.jar".to_string()],
            gradle_args: Vec::new(),
            max_diff_entries: 32,
        };

        let valid_empty_zip: &[u8] = b"PK\x05\x06\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00";
        let report = verify_build_cache_with_runner(&cfg, |inv| {
            assert!(inv.args.contains(&"--no-daemon".to_string()));
            assert!(inv.args.contains(&"--max-workers=2".to_string()));

            let out_jar = inv.work_dir.join("build/libs/app.jar");
            fs::create_dir_all(out_jar.parent().unwrap())?;

            if inv.args.contains(&"--build-cache".to_string()) {
                let cache_dir = extract_init_cache_dir(&inv.args);
                let cached = cache_dir.join("jar-entry.bin");
                if inv.args.contains(&"--rerun-tasks".to_string()) {
                    fs::write(&cached, valid_empty_zip)?;
                    fs::write(&out_jar, valid_empty_zip)?;
                    return Ok(GradleInvocationOutput {
                        exit_code: 0,
                        stdout: "> Task :jar\nBUILD SUCCESSFUL\n".to_string(),
                        stderr: String::new(),
                    });
                } else {
                    let bytes = fs::read(&cached)?;
                    fs::write(&out_jar, bytes)?;
                    return Ok(GradleInvocationOutput {
                        exit_code: 0,
                        stdout: "> Task :jar FROM-CACHE\nBUILD SUCCESSFUL\n".to_string(),
                        stderr: String::new(),
                    });
                }
            }

            // Run 3: clean --no-build-cache --rerun-tasks
            assert!(inv.args.contains(&"--no-build-cache".to_string()));
            assert!(inv.args.contains(&"--rerun-tasks".to_string()));
            fs::write(&out_jar, valid_empty_zip)?;
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :jar\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();

        assert!(report.relocatable);
        assert!(report.from_cache_observed);
        assert!(!report.embedded_absolute_path);
        assert_eq!(report.runs.len(), 3);
        assert!(report.dir_b.len() > report.dir_a.len());
    }

    #[test]
    fn verify_build_cache_detects_embedded_absolute_path_leak_from_cache() {
        let proj = tempfile::tempdir().unwrap();
        create_sample_project(proj.path());

        let cfg = VerifyCacheConfig {
            project_dir: proj.path().to_path_buf(),
            tasks: vec!["generateMetadata".to_string()],
            output_paths: Vec::new(),
            gradle_args: Vec::new(),
            max_diff_entries: 32,
        };

        let report = verify_build_cache_with_runner(&cfg, |inv| {
            let out_file = inv.work_dir.join("build/generated/meta.txt");
            fs::create_dir_all(out_file.parent().unwrap())?;

            if inv.args.contains(&"--build-cache".to_string()) {
                let cache_dir = extract_init_cache_dir(&inv.args);
                let cached = cache_dir.join("meta.txt");
                if inv.args.contains(&"--rerun-tasks".to_string()) {
                    let payload = format!("workspace={}\n", inv.work_dir.display());
                    fs::write(&cached, &payload)?;
                    fs::write(&out_file, &payload)?;
                    return Ok(GradleInvocationOutput {
                        exit_code: 0,
                        stdout: "> Task :generateMetadata\n".to_string(),
                        stderr: String::new(),
                    });
                } else {
                    let bytes = fs::read(&cached)?;
                    fs::write(&out_file, bytes)?;
                    return Ok(GradleInvocationOutput {
                        exit_code: 0,
                        stdout: "> Task :generateMetadata FROM-CACHE\n".to_string(),
                        stderr: String::new(),
                    });
                }
            }

            let payload = format!("workspace={}\n", inv.work_dir.display());
            fs::write(&out_file, payload)?;
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :generateMetadata\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();

        assert!(!report.relocatable);
        assert_eq!(report.verdict, CacheRelocationVerdict::NotRelocatable);
        assert!(report.from_cache_observed);
        assert!(report.embedded_absolute_path);
        assert!(report
            .categories
            .contains(&DiffCategory::EmbeddedAbsolutePath));
        assert!(report.summary.contains("NOT relocatable"));
        assert!(report.summary.contains("build/generated/meta.txt"));
    }

    /// Mock 3-run Gradle: `stored` writes a cache entry in run A, `hit` marks run B FROM-CACHE,
    /// and `write(run, work_dir)` produces outputs (run: 0 = A, 1 = B cached, 2 = B clean).
    fn run_mock_verify_cache(
        output_paths: Vec<String>,
        stored: bool,
        hit: bool,
        write: impl Fn(usize, &Path) -> Result<()>,
    ) -> VerifyCacheReport {
        let proj = tempfile::tempdir().unwrap();
        create_sample_project(proj.path());
        let cfg = VerifyCacheConfig {
            project_dir: proj.path().to_path_buf(),
            tasks: vec!["build".to_string()],
            output_paths,
            gradle_args: Vec::new(),
            max_diff_entries: 32,
        };
        let mut call = 0usize;
        verify_build_cache_with_runner(&cfg, |inv| {
            let run = call;
            call += 1;
            if run == 0 && stored {
                let cache_dir = extract_init_cache_dir(&inv.args);
                fs::write(cache_dir.join("0123456789abcdef0123456789abcdef"), b"entry")?;
            }
            write(run, &inv.work_dir)?;
            let task = if run == 1 && hit {
                "> Task :jar FROM-CACHE"
            } else {
                "> Task :jar"
            };
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: format!("{task}\nBUILD SUCCESSFUL\n"),
                stderr: String::new(),
            })
        })
        .unwrap()
    }

    fn write_out(dir: &Path, rel: &str, bytes: &[u8]) -> Result<()> {
        let p = dir.join(rel);
        fs::create_dir_all(p.parent().unwrap())?;
        fs::write(p, bytes)?;
        Ok(())
    }

    #[test]
    fn verify_cache_zero_hits_nothing_stored_is_inconclusive() {
        let report = run_mock_verify_cache(Vec::new(), false, false, |_, dir| {
            write_out(dir, "build/libs/app.txt", b"fixed\n")
        });
        assert!(!report.relocatable);
        assert_eq!(report.verdict, CacheRelocationVerdict::Inconclusive);
        assert!(!report.from_cache_observed);
        assert_eq!(report.compared_outputs, 1);
        assert_eq!(report.identical_outputs, 1);
        assert!(report.diffs.is_empty(), "identical outputs are counted, not listed");
        assert!(report.verdict_reason.unwrap().contains("no FROM-CACHE hit"));
        assert!(report.summary.contains("INCONCLUSIVE"));
    }

    #[test]
    fn verify_cache_stored_but_missed_is_not_relocatable() {
        let report = run_mock_verify_cache(Vec::new(), true, false, |_, dir| {
            write_out(dir, "build/libs/app.txt", b"fixed\n")
        });
        assert!(!report.relocatable);
        assert_eq!(report.verdict, CacheRelocationVerdict::NotRelocatable);
        assert_eq!(report.cache_entries_stored, 1);
        assert!(report.summary.contains("path-sensitive"));
    }

    #[test]
    fn verify_cache_hits_but_zero_outputs_is_inconclusive() {
        let report = run_mock_verify_cache(Vec::new(), true, true, |_, _| Ok(()));
        assert!(!report.relocatable);
        assert_eq!(report.verdict, CacheRelocationVerdict::Inconclusive);
        assert!(report.from_cache_observed);
        assert_eq!(report.compared_outputs, 0);
        assert!(report.verdict_reason.unwrap().contains("no build outputs"));
    }

    #[test]
    fn verify_cache_hits_with_timestamp_and_manifest_diff_is_not_reproducible() {
        let report = run_mock_verify_cache(Vec::new(), true, true, |run, dir| {
            // Cached dirB carries dirA's jar (time 1, manifest stamp A); the clean build
            // produces time 2 and a different Bnd-LastModified value. No path is embedded.
            let (time, stamp): (u16, &[u8]) = if run == 2 {
                (2, b"Bnd-LastModified: 222\n")
            } else {
                (1, b"Bnd-LastModified: 111\n")
            };
            write_out(
                dir,
                "build/libs/app.jar",
                &build_test_stored_zip(&[("META-INF/MANIFEST.MF", stamp, 0, time, 33)]),
            )?;
            write_out(
                dir,
                "build/libs/plain.jar",
                &build_test_stored_zip(&[("x", b"x", 0, if run == 2 { 2 } else { 1 }, 33)]),
            )?;
            write_out(dir, "build/libs/same.txt", b"same\n")
        });
        assert!(!report.relocatable);
        assert_eq!(report.verdict, CacheRelocationVerdict::NotReproducible);
        assert!(!report.embedded_absolute_path);
        assert_eq!(report.compared_outputs, 3);
        assert_eq!(report.identical_outputs, 1);
        assert_eq!(report.diffs.len(), 2);
        assert_eq!(
            report.non_reproducible_outputs,
            vec!["build/libs/app.jar".to_string(), "build/libs/plain.jar".to_string()]
        );
        assert!(report.summary.contains("key relocated"));
        assert!(report.summary.contains("NOT reproducible"));
        assert!(report.summary.contains("build/libs/app.jar"));
        assert!(!report.summary.contains("NOT relocatable"));
    }

    #[test]
    fn verify_cache_hits_with_timestamp_only_diff_is_relocatable_and_named() {
        let report = run_mock_verify_cache(Vec::new(), true, true, |run, dir| {
            let prov = serde_json::json!({
                "tasks": [
                    {
                        "taskPath": ":jar",
                        "outcome": if run == 1 { "FROM-CACHE" } else { "EXECUTED" },
                        "outputs": ["build/libs/plain.jar"]
                    }
                ]
            });
            write_out(
                dir,
                ".rewind/verify-cache-task-outputs.json",
                serde_json::to_string(&prov)?.as_bytes(),
            )?;
            write_out(
                dir,
                "build/libs/plain.jar",
                &build_test_stored_zip(&[("x", b"x", 0, if run == 2 { 2 } else { 1 }, 33)]),
            )
        });
        assert!(report.relocatable);
        assert_eq!(report.verdict, CacheRelocationVerdict::Relocatable);
        assert_eq!(report.non_reproducible_outputs, vec!["build/libs/plain.jar".to_string()]);
        assert!(report.summary.contains("differ only in timestamps"));
    }

    #[cfg(unix)]
    #[test]
    fn run_gradlew_command_resolves_relative_nested_dir_once() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let sub = root.path().join("sub");
        fs::create_dir_all(&sub).unwrap();
        let gradlew = sub.join("gradlew");
        fs::write(&gradlew, "#!/bin/sh\npwd\n").unwrap();
        fs::set_permissions(&gradlew, fs::Permissions::from_mode(0o755)).unwrap();

        // A relative `sub` must resolve to `<root>/sub/gradlew`, not `sub/sub/gradlew`.
        let relative = pathdiff_relative(root.path());
        let out = run_gradlew_command(&GradleInvocation {
            work_dir: relative.join("sub"),
            args: Vec::new(),
        })
        .unwrap();
        assert_eq!(out.exit_code, 0, "stderr: {}", out.stderr);
        assert_eq!(
            PathBuf::from(out.stdout.trim()).canonicalize().unwrap(),
            sub.canonicalize().unwrap()
        );
    }

    /// Express `target` relative to the process cwd (`../..` prefix) without changing cwd.
    fn pathdiff_relative(target: &Path) -> PathBuf {
        let cwd = std::env::current_dir().unwrap().canonicalize().unwrap();
        let target = target.canonicalize().unwrap();
        let common = cwd
            .components()
            .zip(target.components())
            .take_while(|(a, b)| a == b)
            .count();
        let mut rel = PathBuf::new();
        for _ in common..cwd.components().count() {
            rel.push("..");
        }
        for comp in target.components().skip(common) {
            rel.push(comp);
        }
        rel
    }

    fn build_test_stored_zip(entries: &[(&str, &[u8], u32, u16, u16)]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut cd = Vec::new();
        for (name, data, ext_attr, dos_time, dos_date) in entries {
            let lfh_offset = out.len() as u32;
            let crc = crate::artifact_diff::crc32_ieee(data);
            let len = data.len() as u32;
            let name_bytes = name.as_bytes();
            let name_len = name_bytes.len() as u16;

            out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&dos_time.to_le_bytes());
            out.extend_from_slice(&dos_date.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&name_len.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(data);

            cd.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            cd.extend_from_slice(&((3u16 << 8) | 20u16).to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&dos_time.to_le_bytes());
            cd.extend_from_slice(&dos_date.to_le_bytes());
            cd.extend_from_slice(&crc.to_le_bytes());
            cd.extend_from_slice(&len.to_le_bytes());
            cd.extend_from_slice(&len.to_le_bytes());
            cd.extend_from_slice(&name_len.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&ext_attr.to_le_bytes());
            cd.extend_from_slice(&lfh_offset.to_le_bytes());
            cd.extend_from_slice(name_bytes);
        }

        let cd_offset = out.len() as u32;
        let cd_size = cd.len() as u32;
        let count = entries.len() as u16;
        out.extend_from_slice(&cd);

        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[test]
    fn copy_keeps_source_packages() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        for file in [
            "src/main/java/com/acme/build/Foo.java",
            "src/main/kotlin/com/acme/target/Foo.kt",
            "src/main/java/com/acme/build.gradle",
            "docs/build/index",
            "lib/build.gradle.kts",
            "lib/build/out",
            "lib/target/out",
        ] {
            let path = src.path().join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "").unwrap();
        }
        copy_project_for_build(src.path(), dst.path()).unwrap();
        for file in [
            "src/main/java/com/acme/build/Foo.java",
            "src/main/kotlin/com/acme/target/Foo.kt",
            "docs/build/index",
        ] {
            assert!(dst.path().join(file).is_file());
        }
        assert!(!dst.path().join("lib/build").exists());
        assert!(!dst.path().join("lib/target").exists());
        assert!(build_cache_init_script(dst.path()).contains("remote?.enabled = false"));
    }

    #[cfg(unix)]
    #[test]
    fn relative_links_resolve_inside_copy_only() {
        use std::os::unix::fs::symlink;
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        fs::create_dir(src.path().join("sub")).unwrap();
        fs::write(src.path().join("data"), "old").unwrap();
        symlink("../data", src.path().join("sub/link")).unwrap();
        copy_project_for_build(src.path(), dst.path()).unwrap();
        fs::write(dst.path().join("data"), "new").unwrap();
        assert_eq!(
            fs::read_to_string(dst.path().join("sub/link")).unwrap(),
            "new"
        );
        for target in ["..", "missing"] {
            symlink(target, src.path().join("bad")).unwrap();
            assert!(copy_symlink_entry(
                &src.path().join("bad"),
                &dst.path().join("bad"),
                src.path(),
                ProjectCopyMode::CleanBuild
            )
            .is_err());
            fs::remove_file(src.path().join("bad")).unwrap();
        }
    }

    #[test]
    fn default_relocation_ignores_reports_and_tracks_zip_times() {
        for path in [
            "build/test-results/test.xml",
            "lib/build/test-results/test/a.xml",
            "build/reports/a.txt",
            "buildSrc/build/libs/x.jar",
            "src/com/build/X.java",
        ] {
            assert!(!is_build_output_rel_path(Path::new(path)));
        }
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        for (dir, time) in [(a.path(), 1), (b.path(), 2)] {
            fs::create_dir(dir.join("build")).unwrap();
            fs::write(
                dir.join("build/a.jar"),
                build_test_stored_zip(&[("x", b"x", 0, time, 33)]),
            )
            .unwrap();
        }
        let cmp = compare_build_outputs(a.path(), b.path(), &[], 10).unwrap();
        assert!(!cmp.all_identical);
        assert_eq!(cmp.relocation_counts(), (0, 1));
        assert_eq!(cmp.diffs[0].status, "timestamp_only");
    }

    #[test]
    fn verify_build_cache_detects_wrapped_manifest_with_build_time_and_build_dir_from_dir_a() {
        let proj = tempfile::tempdir().unwrap();
        create_sample_project(proj.path());

        let cfg = VerifyCacheConfig {
            project_dir: proj.path().to_path_buf(),
            tasks: vec!["jar".to_string()],
            output_paths: Vec::new(),
            gradle_args: Vec::new(),
            max_diff_entries: 32,
        };

        let wrap_manifest = |dir: &Path, time: &str| {
            let line = format!("Build-Dir: {}", dir.display());
            let mut wrapped = String::from("Manifest-Version: 1.0\r\n");
            let bytes = line.as_bytes();
            wrapped.push_str(std::str::from_utf8(&bytes[..bytes.len().min(72)]).unwrap());
            let mut pos = 72;
            while pos < bytes.len() {
                let end = (pos + 71).min(bytes.len());
                wrapped.push_str("\r\n ");
                wrapped.push_str(std::str::from_utf8(&bytes[pos..end]).unwrap());
                pos = end;
            }
            wrapped.push_str(&format!("\r\nBuild-Time: {time}\r\n"));
            wrapped
        };

        let report = verify_build_cache_with_runner(&cfg, |inv| {
            let jar_path = inv.work_dir.join("build/libs/app.jar");
            fs::create_dir_all(jar_path.parent().unwrap())?;

            if inv.args.contains(&"--build-cache".to_string()) {
                let cache_dir = extract_init_cache_dir(&inv.args);
                let cached = cache_dir.join("app.jar");
                if inv.args.contains(&"--rerun-tasks".to_string()) {
                    let manifest = wrap_manifest(&inv.work_dir, "2026-12-13T01:00:00Z");
                    let jar = build_test_stored_zip(&[(
                        "META-INF/MANIFEST.MF",
                        manifest.as_bytes(),
                        0,
                        0,
                        33,
                    )]);
                    fs::write(&cached, &jar)?;
                    fs::write(&jar_path, &jar)?;
                    return Ok(GradleInvocationOutput {
                        exit_code: 0,
                        stdout: "> Task :jar\n".to_string(),
                        stderr: String::new(),
                    });
                } else {
                    let jar = fs::read(&cached)?;
                    fs::write(&jar_path, jar)?;
                    return Ok(GradleInvocationOutput {
                        exit_code: 0,
                        stdout: "> Task :jar FROM-CACHE\n".to_string(),
                        stderr: String::new(),
                    });
                }
            }

            let manifest = wrap_manifest(&inv.work_dir, "2026-12-13T02:00:00Z");
            let jar = build_test_stored_zip(&[(
                "META-INF/MANIFEST.MF",
                manifest.as_bytes(),
                0,
                0,
                33,
            )]);
            fs::write(&jar_path, jar)?;
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :jar\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();

        assert!(!report.relocatable);
        assert_eq!(report.verdict, CacheRelocationVerdict::NotRelocatable);
        assert!(report.embedded_absolute_path);
        assert!(report
            .categories
            .contains(&DiffCategory::EmbeddedAbsolutePath));
        assert!(report.categories.contains(&DiffCategory::Timestamp));

        let diff = report
            .diffs
            .iter()
            .find(|d| d.relative_path == "build/libs/app.jar")
            .expect("app.jar diff");
        assert!(
            diff.summary.contains("META-INF/MANIFEST.MF: Build-Dir:")
                && diff.summary.contains(&report.dir_a)
                && diff.summary.contains(&report.dir_b_clean),
            "{}",
            diff.summary
        );
    }

    #[test]
    fn verify_cache_and_audit_preserve_git_dir_in_cloned_workspaces() {
        let proj = tempfile::tempdir().unwrap();
        create_sample_project(proj.path());
        fs::write(
            proj.path().join(".git/config"),
            "[core]\n\trepositoryformatversion = 0\n",
        )
        .unwrap();

        let cfg = VerifyCacheConfig {
            project_dir: proj.path().to_path_buf(),
            tasks: vec!["jar".to_string()],
            output_paths: vec!["build/libs/app.jar".to_string()],
            gradle_args: Vec::new(),
            max_diff_entries: 32,
        };

        let valid_empty_zip: &[u8] =
            b"PK\x05\x06\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00";
        let mut verify_dirs: Vec<PathBuf> = Vec::new();
        let verify_report = verify_build_cache_with_runner(&cfg, |inv| {
            assert!(
                inv.work_dir.join(".git/HEAD").is_file(),
                ".git/HEAD missing in {}",
                inv.work_dir.display()
            );
            assert!(
                inv.work_dir.join(".git/config").is_file(),
                ".git/config missing in {}",
                inv.work_dir.display()
            );
            verify_dirs.push(inv.work_dir.clone());

            write_out(&inv.work_dir, "build/libs/app.jar", valid_empty_zip)?;
            if inv.args.contains(&"--build-cache".to_string()) {
                let cache_dir = extract_init_cache_dir(&inv.args);
                let cached = cache_dir.join("jar-entry.bin");
                if inv.args.contains(&"--rerun-tasks".to_string()) {
                    fs::write(&cached, valid_empty_zip)?;
                    return Ok(GradleInvocationOutput {
                        exit_code: 0,
                        stdout: "> Task :jar\nBUILD SUCCESSFUL\n".to_string(),
                        stderr: String::new(),
                    });
                }
                let _ = fs::read(&cached)?;
                return Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :jar FROM-CACHE\nBUILD SUCCESSFUL\n".to_string(),
                    stderr: String::new(),
                });
            }

            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :jar\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();

        assert!(verify_report.relocatable);
        assert_eq!(
            verify_dirs,
            vec![
                PathBuf::from(&verify_report.dir_a),
                PathBuf::from(&verify_report.dir_b),
                PathBuf::from(&verify_report.dir_b_clean),
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn copy_project_for_build_skips_bazel_convenience_symlinks_and_node_modules() {
        use std::os::unix::fs::symlink;

        let src = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        create_sample_project(src.path());

        fs::create_dir_all(outside.path().join("bazel-external-bin")).unwrap();
        symlink(
            outside.path().join("bazel-external-bin"),
            src.path().join("bazel-bin"),
        )
        .unwrap();
        symlink(
            outside.path().join("nonexistent-bazel-out"),
            src.path().join("bazel-out"),
        )
        .unwrap();

        fs::create_dir_all(src.path().join("node_modules/pkg")).unwrap();
        fs::write(src.path().join("node_modules/pkg/index.js"), "module.exports = {};\n").unwrap();
        fs::create_dir_all(src.path().join(".venv/bin")).unwrap();
        fs::write(src.path().join(".venv/bin/python"), "").unwrap();

        copy_project_for_build(src.path(), dst.path()).unwrap();
        assert!(!dst.path().join("bazel-bin").exists());
        assert!(!dst.path().join("bazel-out").exists());
        assert!(!dst.path().join("node_modules").exists());
        assert!(!dst.path().join(".venv").exists());
        assert!(dst.path().join("src/main/java/App.java").is_file());

        // Arbitrary escaping symlink must still fail with "escapes workspace".
        let dst_bad = tempfile::tempdir().unwrap();
        let bad_target = outside.path().join("secret");
        fs::write(&bad_target, "secret").unwrap();
        symlink(&bad_target, src.path().join("bad_link")).unwrap();
        let err = copy_project_for_build(src.path(), dst_bad.path()).unwrap_err();
        assert!(err.to_string().contains("escapes workspace"), "{err}");
    }

    #[test]
    fn verify_cache_passes_console_plain_no_daemon_and_no_config_cache() {
        let proj = tempfile::tempdir().unwrap();
        create_sample_project(proj.path());

        let cfg = VerifyCacheConfig {
            project_dir: proj.path().to_path_buf(),
            tasks: vec!["jar".to_string()],
            output_paths: vec!["build/libs/app.jar".to_string()],
            gradle_args: Vec::new(),
            max_diff_entries: 32,
        };

        let valid_empty_zip: &[u8] =
            b"PK\x05\x06\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00";
        let mut seen_verify_args = Vec::new();
        let report = verify_build_cache_with_runner(&cfg, |inv| {
            seen_verify_args.push(inv.args.clone());
            write_out(&inv.work_dir, "build/libs/app.jar", valid_empty_zip)?;
            if inv.args.contains(&"--build-cache".to_string()) {
                let cache_dir = extract_init_cache_dir(&inv.args);
                let cached = cache_dir.join("jar-entry.bin");
                if inv.args.contains(&"--rerun-tasks".to_string()) {
                    fs::write(&cached, valid_empty_zip)?;
                } else {
                    let _ = fs::read(&cached)?;
                }
            }
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :jar FROM-CACHE\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert!(report.relocatable);
        assert_eq!(seen_verify_args.len(), 3);
        for args in &seen_verify_args {
            assert!(args.contains(&"--console=plain".to_string()), "{args:?}");
            assert!(args.contains(&"--no-daemon".to_string()), "{args:?}");
            assert!(
                args.contains(&"--no-configuration-cache".to_string()),
                "{args:?}"
            );
        }

        // User-supplied flags must not be duplicated or overridden.
        let mut custom_args = vec!["build".to_string()];
        let user_args = vec![
            "--console=rich".to_string(),
            "--daemon".to_string(),
            "--configuration-cache".to_string(),
        ];
        append_hermetic_gradle_flags(&mut custom_args, &user_args);
        assert!(!custom_args.contains(&"--console=plain".to_string()));
        assert!(!custom_args.contains(&"--no-daemon".to_string()));
        assert!(!custom_args.contains(&"--no-configuration-cache".to_string()));
    }

    #[test]
    fn assemble_gradle_args_deduplicates_singleton_and_mandatory_flags() {
        let tasks = vec!["build".to_string()];
        let mandatory = vec![
            "--build-cache".to_string(),
            "--rerun-tasks".to_string(),
            "--init-script".to_string(),
            "/tmp/cache.init.gradle".to_string(),
        ];
        let user = vec![
            "--no-build-cache".to_string(),
            "--rerun-tasks".to_string(),
            "--console=rich".to_string(),
            "--console".to_string(),
            "plain".to_string(),
            "--max-workers=4".to_string(),
            "--max-workers".to_string(),
            "8".to_string(),
            "-Dorg.gradle.daemon=true".to_string(),
            "--no-daemon".to_string(),
            "--configuration-cache".to_string(),
            "-Dorg.gradle.configuration-cache=false".to_string(),
            "--info".to_string(),
        ];
        let args = assemble_gradle_args(&tasks, &mandatory, &user);
        assert_eq!(
            args,
            vec![
                "build",
                "--build-cache",
                "--rerun-tasks",
                "--init-script",
                "/tmp/cache.init.gradle",
                "--console",
                "plain",
                "--max-workers",
                "8",
                "--no-daemon",
                "-Dorg.gradle.configuration-cache=false",
                "--info",
            ]
        );

        // When mandatory_flags specifies singleton flags, conflicting user_args must not duplicate them.
        let mandatory_singletons = vec![
            "--no-daemon".to_string(),
            "--max-workers=4".to_string(),
            "--console=plain".to_string(),
            "--no-configuration-cache".to_string(),
        ];
        let conflicting_user = vec![
            "--daemon".to_string(),
            "--max-workers".to_string(),
            "16".to_string(),
            "--console".to_string(),
            "rich".to_string(),
            "--configuration-cache".to_string(),
            "--stacktrace".to_string(),
        ];
        let strict_args = assemble_gradle_args(&tasks, &mandatory_singletons, &conflicting_user);
        assert_eq!(
            strict_args,
            vec![
                "build",
                "--no-daemon",
                "--max-workers=4",
                "--console=plain",
                "--no-configuration-cache",
                "--stacktrace",
            ]
        );
    }

    #[test]
    fn excerpt_preserves_head_and_tail_when_exceeding_30_lines() {
        let short_stdout = (1..=10)
            .map(|i| format!("out-{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(excerpt(&short_stdout, ""), short_stdout);

        let stderr_lines = (1..=20)
            .map(|i| format!("err-{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let stdout_lines = (1..=20)
            .map(|i| format!("out-{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let combined = excerpt(&stdout_lines, &stderr_lines);
        let lines: Vec<&str> = combined.lines().collect();
        assert_eq!(lines.len(), 31);
        assert_eq!(lines[0], "err-1");
        assert_eq!(lines[14], "err-15");
        assert_eq!(lines[15], "... (10 lines omitted) ...");
        assert_eq!(lines[16], "out-6");
        assert_eq!(lines[30], "out-20");
    }

    #[test]
    fn verify_build_cache_partial_from_cache_miss_is_not_relocatable_and_names_task() {
        let proj = tempfile::tempdir().unwrap();
        create_sample_project(proj.path());

        let cfg = VerifyCacheConfig {
            project_dir: proj.path().to_path_buf(),
            tasks: vec!["build".to_string()],
            output_paths: vec!["build/libs/app.txt".to_string()],
            gradle_args: Vec::new(),
            max_diff_entries: 32,
        };

        let mut call = 0usize;
        let report = verify_build_cache_with_runner(&cfg, |inv| {
            call += 1;
            write_out(&inv.work_dir, "build/libs/app.txt", b"deterministic\n")?;
            match call {
                1 => {
                    // dirA stores 2 cache entries (:compileJava and :codegen).
                    let cache_dir = extract_init_cache_dir(&inv.args);
                    fs::write(cache_dir.join("entry-compileJava"), b"c")?;
                    fs::write(cache_dir.join("entry-codegen"), b"g")?;
                    Ok(GradleInvocationOutput {
                        exit_code: 0,
                        stdout: "> Task :compileJava\n> Task :codegen\nBUILD SUCCESSFUL\n"
                            .to_string(),
                        stderr: String::new(),
                    })
                }
                2 => {
                    // dirB gets FROM-CACHE on :compileJava, but misses and re-executes :codegen.
                    Ok(GradleInvocationOutput {
                        exit_code: 0,
                        stdout: "> Task :compileJava FROM-CACHE\n> Task :codegen\nBUILD SUCCESSFUL\n"
                            .to_string(),
                        stderr: String::new(),
                    })
                }
                _ => Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :compileJava\n> Task :codegen\nBUILD SUCCESSFUL\n".to_string(),
                    stderr: String::new(),
                }),
            }
        })
        .unwrap();

        assert!(!report.relocatable);
        assert_eq!(report.verdict, CacheRelocationVerdict::NotRelocatable);
        assert!(report.from_cache_observed);
        assert_eq!(report.cache_entries_stored, 2);
        let reason = report.verdict_reason.as_deref().unwrap();
        assert!(reason.contains(":codegen"), "{reason}");
        assert!(report.summary.contains(":codegen"), "{}", report.summary);
        assert!(report.summary.contains("NOT relocatable"), "{}", report.summary);
    }

    #[test]
    fn copy_project_preserving_incremental_state_keeps_build_and_gradle_and_excludes_locks_git_rewind() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        create_sample_project(src.path());

        // Add subproject build/, .rewind-rt/, source/dependency lockfiles, and transient .gradle/*.lock files.
        fs::create_dir_all(src.path().join("sub/build/classes/java/main")).unwrap();
        fs::write(src.path().join("sub/build.gradle.kts"), "// sub\n").unwrap();
        fs::write(src.path().join("sub/build/classes/java/main/Sub.class"), b"sub").unwrap();
        fs::create_dir_all(src.path().join(".rewind-rt/runs")).unwrap();
        fs::write(src.path().join(".rewind-rt/runs/run.json"), "{}").unwrap();
        fs::write(src.path().join("gradle.lockfile"), "dep=1\n").unwrap();
        fs::write(src.path().join("versions.lock"), "com.acme:lib=1.2.3\n").unwrap();
        fs::create_dir_all(src.path().join("gradle/dependency-locks")).unwrap();
        fs::write(
            src.path().join("gradle/dependency-locks/compileClasspath.lock"),
            "com.acme:dep=2.0.0\n",
        )
        .unwrap();
        fs::write(src.path().join(".gradle/daemon.lock"), "locked").unwrap();
        fs::write(src.path().join(".gradle/8.0/fileHashes.lock"), "locked").unwrap();
        fs::write(src.path().join(".gradle/8.0/executionHistory.bin"), b"history").unwrap();

        #[cfg(unix)]
        let outside = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let secret = outside.path().join("secret.txt");
            fs::write(&secret, "secret").unwrap();
            symlink(&secret, src.path().join("escape_link")).unwrap();
            symlink(&secret, src.path().join(".gradle/escape_cache_link")).unwrap();
            symlink(
                src.path().join("settings.gradle"),
                src.path().join("internal_link"),
            )
            .unwrap();
        }

        copy_project_preserving_incremental_state(src.path(), dst.path()).unwrap();

        // Incremental state, .git, and source/dependency lockfiles preserved.
        assert!(dst.path().join("build/stale/old.jar").is_file());
        assert!(dst
            .path()
            .join("sub/build/classes/java/main/Sub.class")
            .is_file());
        assert!(dst.path().join("target/debug/bin").is_file());
        assert!(dst.path().join(".gradle/8.0/executionHistory.bin").is_file());
        assert!(dst.path().join("gradle.lockfile").is_file());
        assert!(dst.path().join("versions.lock").is_file());
        assert!(dst
            .path()
            .join("gradle/dependency-locks/compileClasspath.lock")
            .is_file());
        assert!(dst.path().join(".git/HEAD").is_file());
        assert!(dst.path().join(".gradle/8.0/lock").is_file());

        // Excluded entries (transient .gradle/*.lock, .rewind*, escaping symlinks).
        assert!(!dst.path().join(".rewind").exists());
        assert!(!dst.path().join(".rewind-rt").exists());
        assert!(!dst.path().join(".gradle/daemon.lock").exists());
        assert!(!dst.path().join(".gradle/8.0/fileHashes.lock").exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert!(fs::symlink_metadata(dst.path().join("escape_link")).is_err());
            assert!(fs::symlink_metadata(dst.path().join(".gradle/escape_cache_link")).is_err());
            assert!(dst.path().join("internal_link").exists());
            let mode = fs::metadata(dst.path().join("gradlew"))
                .unwrap()
                .permissions()
                .mode();
            assert_ne!(mode & 0o100, 0, "gradlew must remain executable");
        }
    }

    #[test]
    fn l_stat_02_clean_and_incremental_copies_preserve_git_and_non_gradle_lockfiles() {
        let src = tempfile::tempdir().unwrap();
        let clean_dst = tempfile::tempdir().unwrap();
        let inc_dst = tempfile::tempdir().unwrap();
        create_sample_project(src.path());

        fs::write(src.path().join("versions.lock"), "v=1\n").unwrap();
        fs::create_dir_all(src.path().join("sub/.gradle/8.0")).unwrap();
        fs::write(src.path().join("sub/build.gradle.kts"), "// sub\n").unwrap();
        fs::write(src.path().join("sub/versions.lock"), "sub=1\n").unwrap();
        fs::write(src.path().join("sub/.gradle/8.0/fileHashes.lock"), "locked").unwrap();
        fs::create_dir_all(src.path().join("node_modules/pkg")).unwrap();
        fs::write(src.path().join("node_modules/pkg/a.js"), "x").unwrap();

        copy_project_for_build(src.path(), clean_dst.path()).unwrap();
        copy_project_preserving_incremental_state(src.path(), inc_dst.path()).unwrap();

        for dst in [clean_dst.path(), inc_dst.path()] {
            assert!(dst.join(".git/HEAD").is_file());
            assert!(dst.join("versions.lock").is_file());
            assert!(dst.join("sub/versions.lock").is_file());
            assert!(!dst.join("node_modules").exists());
            assert!(!dst.join(".rewind").exists());
            assert!(!dst.join("sub/.gradle/8.0/fileHashes.lock").exists());
        }
        assert!(!clean_dst.path().join("sub/.gradle").exists());
        assert!(inc_dst.path().join("sub/.gradle/8.0").is_dir());
    }

    #[test]
    fn verify_build_cache_relativizes_in_project_output_paths_and_rejects_escapes() {
        let proj = tempfile::tempdir().unwrap();
        create_sample_project(proj.path());
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("external.jar"), b"identical-external").unwrap();

        // Reject paths outside project_dir and `..` traversal before running any build.
        for bad in [
            outside
                .path()
                .join("external.jar")
                .to_string_lossy()
                .into_owned(),
            "../outside.jar".to_string(),
            "build/../../outside.jar".to_string(),
            ".".to_string(),
            "".to_string(),
        ] {
            let cfg = VerifyCacheConfig {
                project_dir: proj.path().to_path_buf(),
                tasks: vec!["jar".to_string()],
                output_paths: vec![bad.clone()],
                gradle_args: Vec::new(),
                max_diff_entries: 16,
            };
            let err = verify_build_cache_with_runner(&cfg, |_| {
                panic!("runner must not execute for invalid output_path '{bad}'")
            })
            .unwrap_err();
            assert!(
                err.to_string().contains("outside")
                    || err.to_string().contains("traversal")
                    || err.to_string().contains("empty"),
                "unexpected error for '{bad}': {err}"
            );
        }

        // Absolute in-project output path (not yet present on disk) must be relativized
        // so dirB and dirB_clean compare their own clones instead of the same file.
        let abs_out = proj.path().join("build/libs/app.jar");
        let cfg = VerifyCacheConfig {
            project_dir: proj.path().to_path_buf(),
            tasks: vec!["jar".to_string()],
            output_paths: vec![abs_out.to_string_lossy().into_owned()],
            gradle_args: Vec::new(),
            max_diff_entries: 16,
        };
        let mut call = 0usize;
        let jar_from_a = build_test_stored_zip(&[("a.txt", b"from-dir-a", 0, 0, 33)]);
        let jar_clean_b = build_test_stored_zip(&[("a.txt", b"clean-dir-b-content", 0, 0, 33)]);
        let report = verify_build_cache_with_runner(&cfg, |inv| {
            call += 1;
            let jar = inv.work_dir.join("build/libs/app.jar");
            fs::create_dir_all(jar.parent().unwrap())?;
            if call == 1 {
                let cache_dir = extract_init_cache_dir(&inv.args);
                fs::write(cache_dir.join("entry-jar"), &jar_from_a)?;
                fs::write(&jar, &jar_from_a)?;
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :jar\n".to_string(),
                    stderr: String::new(),
                })
            } else if call == 2 {
                // Restored from dirA cache with different content from clean build.
                fs::write(&jar, &jar_from_a)?;
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :jar FROM-CACHE\n".to_string(),
                    stderr: String::new(),
                })
            } else {
                fs::write(&jar, &jar_clean_b)?;
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :jar\n".to_string(),
                    stderr: String::new(),
                })
            }
        })
        .unwrap();

        assert!(!report.relocatable);
        assert_eq!(report.verdict, CacheRelocationVerdict::NotReproducible);
        assert_eq!(report.compared_outputs, 1);
        assert_eq!(report.diffs[0].relative_path, "build/libs/app.jar");
    }

    #[test]
    fn cache01_no_source_or_skipped_without_cache_hit_is_inconclusive() {
        let proj = tempfile::tempdir().unwrap();
        create_sample_project(proj.path());
        let cfg = VerifyCacheConfig {
            project_dir: proj.path().to_path_buf(),
            tasks: vec!["build".to_string()],
            output_paths: Vec::new(),
            gradle_args: Vec::new(),
            max_diff_entries: 16,
        };

        for outcome in ["NO-SOURCE", "SKIPPED", "UP-TO-DATE"] {
            let report = verify_build_cache_with_runner(&cfg, |_| {
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: format!("> Task :compileJava {outcome}\n> Task :jar {outcome}\nBUILD SUCCESSFUL\n"),
                    stderr: String::new(),
                })
            })
            .unwrap();
            assert!(
                !report.relocatable,
                "outcome {outcome} with 0 cache hits and 0 outputs must not be relocatable"
            );
            assert_eq!(report.verdict, CacheRelocationVerdict::Inconclusive);
            assert!(report.summary.contains("INCONCLUSIVE"));
        }
    }

    #[test]
    fn cache02_parse_from_cache_tasks_accepts_only_valid_task_lines_without_unknown() {
        let stdout = "\
Note: Checking FROM-CACHE behavior in compiler output\n\
warning: :fakeTask FROM-CACHE inside diagnostic\n\
> Task : FROM-CACHE\n\
> Task :sub: FROM-CACHE\n\
> Task ::bad FROM-CACHE\n\
> Task jar FROM-CACHE\n\
> Task :jar FROM-CACHE extra\n\
> Task :jar FROM-CACHE\n\
\x1b[1m> Task :sub:compileJava FROM-CACHE\x1b[m\n";
        let stderr = "error: FROM-CACHE mentioned on stderr\n> Task :app:test FROM-CACHE\n";
        let parsed = parse_from_cache_tasks(stdout, stderr);
        assert_eq!(
            parsed,
            vec![
                ":app:test".to_string(),
                ":jar".to_string(),
                ":sub:compileJava".to_string(),
            ]
        );
        assert!(!parsed.iter().any(|t| t == "<unknown>"));

        // Arbitrary log text mentioning FROM-CACHE must never fabricate a cache hit.
        let proj = tempfile::tempdir().unwrap();
        create_sample_project(proj.path());
        let cfg = VerifyCacheConfig {
            project_dir: proj.path().to_path_buf(),
            tasks: vec!["jar".to_string()],
            output_paths: vec!["build/libs/app.txt".to_string()],
            gradle_args: Vec::new(),
            max_diff_entries: 16,
        };
        let report = verify_build_cache_with_runner(&cfg, |inv| {
            write_out(&inv.work_dir, "build/libs/app.txt", b"ok\n")?;
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "info: checking FROM-CACHE string\n> Task :jar\nBUILD SUCCESSFUL\n"
                    .to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert!(!report.from_cache_observed);
        assert!(!report.relocatable);
        assert_eq!(report.verdict, CacheRelocationVerdict::Inconclusive);
    }

    #[test]
    fn cache01_excludes_explicit_output_paths_from_all_project_copies() {
        let proj = tempfile::tempdir().unwrap();
        create_sample_project(proj.path());
        // Pre-existing stale output outside build/ and target/ (e.g. dist/result.json) plus a
        // non-output fixture file in the same directory that should remain preserved.
        write_out(proj.path(), "dist/result.json", br#"{"stale":true}"#).unwrap();
        write_out(proj.path(), "dist/keep.txt", b"keep\n").unwrap();

        let cfg = VerifyCacheConfig {
            project_dir: proj.path().to_path_buf(),
            tasks: vec!["distTask".to_string()],
            output_paths: vec!["dist/result.json".to_string()],
            gradle_args: Vec::new(),
            max_diff_entries: 16,
        };

        let mut call = 0usize;
        let report = verify_build_cache_with_runner(&cfg, |inv| {
            call += 1;
            // None of the three isolated copies may inherit stale dist/result.json.
            assert!(
                !inv.work_dir.join("dist/result.json").exists(),
                "stale explicit output_path must not be copied into {}",
                inv.work_dir.display()
            );
            assert!(
                inv.work_dir.join("dist/keep.txt").is_file(),
                "sibling non-output file in dist/ should still be copied"
            );
            match call {
                1 => {
                    // dirA populates cache entry and writes dist/result.json.
                    let cache_path = extract_init_cache_dir(&inv.args);
                    fs::write(cache_path.join("entry-dist"), b"cached").unwrap();
                    write_out(&inv.work_dir, "dist/result.json", br#"{"fresh":true}"#)?;
                    Ok(GradleInvocationOutput {
                        exit_code: 0,
                        stdout: "> Task :distTask\nBUILD SUCCESSFUL\n".to_string(),
                        stderr: String::new(),
                    })
                }
                2 => {
                    // Simulate dirB hitting FROM-CACHE without restoring dist/result.json:
                    // without excluding stale outputs, dirB would falsely match dirB_clean.
                    Ok(GradleInvocationOutput {
                        exit_code: 0,
                        stdout: "> Task :distTask FROM-CACHE\nBUILD SUCCESSFUL\n".to_string(),
                        stderr: String::new(),
                    })
                }
                _ => {
                    // dirB_clean produces fresh dist/result.json.
                    write_out(&inv.work_dir, "dist/result.json", br#"{"fresh":true}"#)?;
                    Ok(GradleInvocationOutput {
                        exit_code: 0,
                        stdout: "> Task :distTask\nBUILD SUCCESSFUL\n".to_string(),
                        stderr: String::new(),
                    })
                }
            }
        })
        .unwrap();

        assert!(!report.relocatable);
        assert_eq!(report.verdict, CacheRelocationVerdict::NotRelocatable);
        assert_eq!(report.diffs.len(), 1);
        assert_eq!(report.diffs[0].relative_path, "dist/result.json");
        assert_eq!(report.diffs[0].status, "missing_in_first");
    }

    #[test]
    fn i_stat_09_rejects_and_strips_quiet_flags_and_returns_inconclusive_without_task_lines() {
        let proj = tempfile::tempdir().unwrap();
        create_sample_project(proj.path());

        // 1. assemble_gradle_args strips console-suppressing and dry-run flags in cache verification mode.
        let assembled = assemble_gradle_args(
            &["jar".to_string()],
            &["--build-cache".to_string()],
            &[
                "--quiet".to_string(),
                "-q".to_string(),
                "--warn".to_string(),
                "-w".to_string(),
                "-Dorg.gradle.logging.level=quiet".to_string(),
                "--dry-run".to_string(),
                "-m".to_string(),
                "--info".to_string(),
            ],
        );
        assert!(!assembled.iter().any(|a| is_console_suppressing_flag(a)), "{assembled:?}");
        assert!(!assembled.iter().any(|a| is_dry_run_flag(a)), "{assembled:?}");
        assert!(assembled.contains(&"--info".to_string()), "{assembled:?}");

        // 2. Passing --quiet / -q via gradle_args or tasks is rejected as Inconclusive before running Gradle.
        for (gradle_args, tasks) in [
            (vec!["--quiet".to_string()], vec!["jar".to_string()]),
            (vec!["-q".to_string()], vec!["jar".to_string()]),
            (vec![], vec!["jar".to_string(), "-q".to_string()]),
            (vec!["-Dorg.gradle.logging.level=quiet".to_string()], vec!["jar".to_string()]),
        ] {
            let cfg = VerifyCacheConfig {
                project_dir: proj.path().to_path_buf(),
                tasks,
                output_paths: vec!["build/libs/app.txt".to_string()],
                gradle_args,
                max_diff_entries: 16,
            };
            let report = verify_build_cache_with_runner(&cfg, |_| {
                panic!("runner must not execute when console-suppressing flags are passed");
            })
            .unwrap();
            assert!(!report.relocatable);
            assert_eq!(report.verdict, CacheRelocationVerdict::Inconclusive);
            assert!(report.summary.contains("INCONCLUSIVE"), "{}", report.summary);
        }

        // 3. Even when Gradle outputs zero task lines (e.g. gradle.properties sets logging=quiet)
        //    after dirA stored entries into the cache, dirB must be Inconclusive, never NotRelocatable.
        let cfg = VerifyCacheConfig {
            project_dir: proj.path().to_path_buf(),
            tasks: vec!["jar".to_string()],
            output_paths: vec!["build/libs/app.txt".to_string()],
            gradle_args: Vec::new(),
            max_diff_entries: 16,
        };
        let mut call = 0usize;
        let report = verify_build_cache_with_runner(&cfg, |inv| {
            call += 1;
            write_out(&inv.work_dir, "build/libs/app.txt", b"ok\n")?;
            if call == 1 {
                let cache_dir = extract_init_cache_dir(&inv.args);
                fs::write(cache_dir.join("entry-jar"), b"cached")?;
                return Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "BUILD SUCCESSFUL\n".to_string(),
                    stderr: String::new(),
                });
            }
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "BUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert!(!report.relocatable);
        assert_eq!(report.verdict, CacheRelocationVerdict::Inconclusive);
        assert_eq!(report.cache_entries_stored, 1);
        assert!(report.summary.contains("INCONCLUSIVE"), "{}", report.summary);

        // Also test when dirA had task lines, stored entries, and dirB suppressed task lines.
        let mut call2 = 0usize;
        let report_b_suppressed = verify_build_cache_with_runner(&cfg, |inv| {
            call2 += 1;
            write_out(&inv.work_dir, "build/libs/app.txt", b"ok\n")?;
            if call2 == 1 {
                let cache_dir = extract_init_cache_dir(&inv.args);
                fs::write(cache_dir.join("entry-jar"), b"cached")?;
                return Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :jar\nBUILD SUCCESSFUL\n".to_string(),
                    stderr: String::new(),
                });
            }
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: if call2 == 2 {
                    "BUILD SUCCESSFUL\n"
                } else {
                    "> Task :jar\nBUILD SUCCESSFUL\n"
                }
                .to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert!(!report_b_suppressed.relocatable);
        assert_eq!(
            report_b_suppressed.verdict,
            CacheRelocationVerdict::Inconclusive
        );
    }

    #[test]
    fn j_stat_13_parses_task_names_with_spaces_across_all_outcomes() {
        let stdout = "\
> Task :make output\n\
> Task :sub:pack output FROM-CACHE\n\
> Task :check style UP-TO-DATE\n\
> Task :gen docs NO-SOURCE\n\
> Task :deploy artifact SKIPPED\n\
\x1b[31m> Task :verify step FAILED\x1b[0m\n";
        let outcomes = parse_gradle_task_outcomes(stdout, "");
        assert_eq!(outcomes.get(":make output").map(String::as_str), Some(""));
        assert_eq!(
            outcomes.get(":sub:pack output").map(String::as_str),
            Some("FROM-CACHE")
        );
        assert_eq!(
            outcomes.get(":check style").map(String::as_str),
            Some("UP-TO-DATE")
        );
        assert_eq!(
            outcomes.get(":gen docs").map(String::as_str),
            Some("NO-SOURCE")
        );
        assert_eq!(
            outcomes.get(":deploy artifact").map(String::as_str),
            Some("SKIPPED")
        );
        assert_eq!(
            outcomes.get(":verify step").map(String::as_str),
            Some("FAILED")
        );
        assert_eq!(
            parse_from_cache_tasks(stdout, ""),
            vec![":sub:pack output".to_string()]
        );

        // End-to-end cache verification with a task name containing spaces.
        let proj = tempfile::tempdir().unwrap();
        create_sample_project(proj.path());
        let cfg = VerifyCacheConfig {
            project_dir: proj.path().to_path_buf(),
            tasks: vec!["make output".to_string()],
            output_paths: vec!["build/libs/out.txt".to_string()],
            gradle_args: Vec::new(),
            max_diff_entries: 16,
        };
        let mut call = 0usize;
        let report = verify_build_cache_with_runner(&cfg, |inv| {
            call += 1;
            write_out(&inv.work_dir, "build/libs/out.txt", b"ok\n")?;
            if call == 1 {
                let cache_dir = extract_init_cache_dir(&inv.args);
                fs::write(cache_dir.join("entry-space"), b"cached")?;
                return Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :make output\nBUILD SUCCESSFUL\n".to_string(),
                    stderr: String::new(),
                });
            }
            let stdout = if call == 2 {
                "> Task :make output FROM-CACHE\nBUILD SUCCESSFUL\n"
            } else {
                "> Task :make output\nBUILD SUCCESSFUL\n"
            };
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: stdout.to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert_eq!(report.verdict, CacheRelocationVerdict::Relocatable);
        assert!(report.from_cache_observed);
        assert_eq!(report.runs[1].from_cache_tasks, vec![":make output".to_string()]);
    }

    #[test]
    fn k_stat_12_failed_dir_b_without_cache_evidence_is_inconclusive() {
        let proj = tempfile::tempdir().unwrap();
        create_sample_project(proj.path());
        let cfg = VerifyCacheConfig {
            project_dir: proj.path().to_path_buf(),
            tasks: vec!["jar".to_string()],
            output_paths: Vec::new(),
            gradle_args: Vec::new(),
            max_diff_entries: 16,
        };

        // 1. dirB fails with 0 entries stored by dirA and 0 FROM-CACHE hits -> Inconclusive with failure_detail.
        let mut call = 0usize;
        let report_no_evidence = verify_build_cache_with_runner(&cfg, |_| {
            call += 1;
            if call == 2 {
                Ok(GradleInvocationOutput {
                    exit_code: 1,
                    stdout: "> Task :jar FAILED\n".to_string(),
                    stderr: "FAILURE: transient failure in dirB\n".to_string(),
                })
            } else {
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :jar\nBUILD SUCCESSFUL\n".to_string(),
                    stderr: String::new(),
                })
            }
        })
        .unwrap();
        assert!(!report_no_evidence.relocatable);
        assert_eq!(report_no_evidence.verdict, CacheRelocationVerdict::Inconclusive);
        assert_eq!(report_no_evidence.cache_entries_stored, 0);
        assert!(!report_no_evidence.from_cache_observed);
        assert!(report_no_evidence
            .failure_detail
            .as_deref()
            .is_some_and(|d| d.contains("exit code 1") && d.contains("transient failure in dirB")));
        assert!(report_no_evidence.summary.contains("INCONCLUSIVE"));
        assert!(!report_no_evidence.remediations.is_empty());

        // 2. dirA stored cache and dirB observed FROM-CACHE before failing -> NotRelocatable.
        let mut call_hit = 0usize;
        let report_hit_fail = verify_build_cache_with_runner(&cfg, |inv| {
            call_hit += 1;
            match call_hit {
                1 => {
                    let cache_dir = extract_init_cache_dir(&inv.args);
                    fs::write(cache_dir.join("entry-jar"), b"cached")?;
                    Ok(GradleInvocationOutput {
                        exit_code: 0,
                        stdout: "> Task :compileJava\n> Task :jar\nBUILD SUCCESSFUL\n".to_string(),
                        stderr: String::new(),
                    })
                }
                2 => Ok(GradleInvocationOutput {
                    exit_code: 1,
                    stdout: "> Task :compileJava FROM-CACHE\n> Task :jar FAILED\n".to_string(),
                    stderr: "FAILURE: restored artifact broke downstream task\n".to_string(),
                }),
                _ => Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :compileJava\n> Task :jar\nBUILD SUCCESSFUL\n".to_string(),
                    stderr: String::new(),
                }),
            }
        })
        .unwrap();
        assert!(!report_hit_fail.relocatable);
        assert_eq!(report_hit_fail.verdict, CacheRelocationVerdict::NotRelocatable);
        assert_eq!(report_hit_fail.cache_entries_stored, 1);
        assert!(report_hit_fail.from_cache_observed);
        assert!(report_hit_fail
            .failure_detail
            .as_deref()
            .is_some_and(|d| d.contains("restored artifact broke downstream task")));

        // 3. dirA stored cache and dirB missed cache before failing -> NotRelocatable.
        let mut call_miss = 0usize;
        let report_miss_fail = verify_build_cache_with_runner(&cfg, |inv| {
            call_miss += 1;
            match call_miss {
                1 => {
                    let cache_dir = extract_init_cache_dir(&inv.args);
                    fs::write(cache_dir.join("entry-jar"), b"cached")?;
                    Ok(GradleInvocationOutput {
                        exit_code: 0,
                        stdout: "> Task :jar\nBUILD SUCCESSFUL\n".to_string(),
                        stderr: String::new(),
                    })
                }
                2 => Ok(GradleInvocationOutput {
                    exit_code: 1,
                    stdout: "> Task :jar FAILED\n".to_string(),
                    stderr: "FAILURE: path-sensitive task failed\n".to_string(),
                }),
                _ => Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :jar\nBUILD SUCCESSFUL\n".to_string(),
                    stderr: String::new(),
                }),
            }
        })
        .unwrap();
        assert!(!report_miss_fail.relocatable);
        assert_eq!(report_miss_fail.verdict, CacheRelocationVerdict::NotRelocatable);
        assert_eq!(report_miss_fail.cache_entries_stored, 1);
        assert!(!report_miss_fail.from_cache_observed);
        assert!(report_miss_fail
            .verdict_reason
            .as_deref()
            .is_some_and(|r| r.contains("no FROM-CACHE hit")));
    }

    #[test]
    fn m_stat_05_missing_in_both_explicit_output_path_yields_inconclusive() {
        // 1. Single explicit --output-path missing in both dirB and dirB_clean -> Inconclusive.
        let report_only_missing = run_mock_verify_cache(
            vec!["build/libs/nonexistent.jar".to_string()],
            true,
            true,
            |_, _| Ok(()),
        );
        assert!(!report_only_missing.relocatable);
        assert_eq!(
            report_only_missing.verdict,
            CacheRelocationVerdict::Inconclusive
        );
        assert_eq!(report_only_missing.compared_outputs, 0);
        assert_eq!(report_only_missing.diffs.len(), 1);
        assert_eq!(report_only_missing.diffs[0].status, "missing_in_both");
        assert!(report_only_missing.summary.contains("INCONCLUSIVE"));
        assert!(report_only_missing
            .verdict_reason
            .as_deref()
            .is_some_and(|r| r.contains("build/libs/nonexistent.jar")));

        // 2. One identical explicit output + one missing_in_both explicit output -> Inconclusive (not Relocatable).
        let report_mixed = run_mock_verify_cache(
            vec![
                "build/libs/ok.txt".to_string(),
                "build/libs/missing.jar".to_string(),
            ],
            true,
            true,
            |_, dir| write_out(dir, "build/libs/ok.txt", b"identical\n"),
        );
        assert!(!report_mixed.relocatable);
        assert_eq!(report_mixed.verdict, CacheRelocationVerdict::Inconclusive);
        assert_eq!(report_mixed.compared_outputs, 1);
        assert_eq!(report_mixed.identical_outputs, 1);
        assert_eq!(report_mixed.diffs.len(), 1);
        assert_eq!(report_mixed.diffs[0].relative_path, "build/libs/missing.jar");
        assert_eq!(report_mixed.diffs[0].status, "missing_in_both");

        // 3. One missing_in_first (real relocation failure) + one missing_in_both -> NotRelocatable wins.
        let report_real_break = run_mock_verify_cache(
            vec![
                "build/libs/one_sided.txt".to_string(),
                "build/libs/missing_both.jar".to_string(),
            ],
            true,
            true,
            |run, dir| {
                if run != 2 {
                    write_out(dir, "build/libs/one_sided.txt", b"only-clean\n")?;
                }
                Ok(())
            },
        );
        assert!(!report_real_break.relocatable);
        assert_eq!(
            report_real_break.verdict,
            CacheRelocationVerdict::NotRelocatable
        );
        assert_eq!(report_real_break.compared_outputs, 1);
    }

    #[test]
    fn n_stat_04_rejects_project_dir_overrides_and_strips_in_assemble_args() {
        let proj = tempfile::tempdir().unwrap();
        create_sample_project(proj.path());
        let orig = tempfile::tempdir().unwrap();
        let orig_str = orig.path().to_string_lossy().into_owned();

        let override_cases = [
            (
                vec!["-p".to_string(), orig_str.clone()],
                vec!["jar".to_string()],
                "-p",
            ),
            (
                vec![format!("-p{orig_str}")],
                vec!["jar".to_string()],
                "-p",
            ),
            (
                vec!["--project-dir".to_string(), orig_str.clone()],
                vec!["jar".to_string()],
                "--project-dir",
            ),
            (
                vec![format!("--project-dir={orig_str}")],
                vec!["jar".to_string()],
                "--project-dir=",
            ),
            (
                Vec::new(),
                vec!["jar".to_string(), "-p".to_string(), orig_str.clone()],
                "-p",
            ),
            (
                Vec::new(),
                vec!["jar".to_string(), format!("-p{orig_str}")],
                "-p",
            ),
            (
                Vec::new(),
                vec!["jar".to_string(), "--project-dir".to_string(), orig_str.clone()],
                "--project-dir",
            ),
            (
                Vec::new(),
                vec!["jar".to_string(), format!("--project-dir={orig_str}")],
                "--project-dir=",
            ),
        ];

        for (gradle_args, tasks, expected_substr) in override_cases {
            let cfg = VerifyCacheConfig {
                project_dir: proj.path().to_path_buf(),
                tasks: tasks.clone(),
                output_paths: vec!["build/libs/app.txt".to_string()],
                gradle_args: gradle_args.clone(),
                max_diff_entries: 16,
            };
            let report = verify_build_cache_with_runner(&cfg, |_| {
                panic!("runner must not execute when project-dir override is present");
            })
            .unwrap();
            assert!(!report.relocatable);
            assert_eq!(report.verdict, CacheRelocationVerdict::Inconclusive);
            assert!(
                report
                    .verdict_reason
                    .as_deref()
                    .is_some_and(|r| r.contains(expected_substr)),
                "{:?}",
                report.verdict_reason
            );
            assert!(report.summary.contains("INCONCLUSIVE"), "{}", report.summary);

            // Defense in depth: `assemble_gradle_args` also strips `-p` / `--project-dir` and their arguments.
            let assembled = assemble_gradle_args(
                &tasks,
                &["--build-cache".to_string()],
                &gradle_args,
            );
            assert!(
                !assembled.iter().any(|a| is_project_dir_override_flag(a) || a == &orig_str),
                "assembled args leaked project-dir override: {assembled:?}"
            );
        }

        // Benign flags starting with `-P` or `--p` (`--parallel`, `--project-cache-dir`) are preserved.
        let benign = assemble_gradle_args(
            &["jar".to_string()],
            &["--build-cache".to_string()],
            &[
                "-Pfoo=bar".to_string(),
                "--parallel".to_string(),
                "--project-cache-dir".to_string(),
                "/tmp/cache".to_string(),
                "--info".to_string(),
            ],
        );
        assert!(benign.contains(&"-Pfoo=bar".to_string()), "{benign:?}");
        assert!(benign.contains(&"--parallel".to_string()), "{benign:?}");
        assert!(benign.contains(&"--project-cache-dir".to_string()), "{benign:?}");
        assert!(benign.contains(&"/tmp/cache".to_string()), "{benign:?}");
    }

    #[cfg(unix)]
    #[test]
    fn t_stat_03_auto_discovery_inspects_symlinks_and_flags_unsafe_links_inconclusive() {
        use std::os::unix::fs::symlink;

        // 1. Differing logical symlink targets under build/ alongside identical regular output:
        //    must NOT return Relocatable (caught as NotReproducible).
        let report_diff_targets = run_mock_verify_cache(Vec::new(), true, true, |run, dir| {
            write_out(dir, "build/libs/regular.txt", b"same\n")?;
            write_out(dir, "dist/v1.txt", b"payload\n")?;
            write_out(dir, "dist/v2.txt", b"payload\n")?;
            let link = dir.join("build/libs/current.txt");
            let target = if run == 2 {
                "../../dist/v2.txt"
            } else {
                "../../dist/v1.txt"
            };
            symlink(target, link)?;
            Ok(())
        });
        assert!(!report_diff_targets.relocatable);
        assert_eq!(
            report_diff_targets.verdict,
            CacheRelocationVerdict::NotReproducible
        );
        assert_eq!(report_diff_targets.compared_outputs, 2);
        assert_eq!(report_diff_targets.identical_outputs, 1);
        assert!(report_diff_targets
            .diffs
            .iter()
            .any(|d| d.relative_path == "build/libs/current.txt"
                && d.summary.contains("symlink target differs")));

        // 2. Contained symlinks whose logical targets embed each workspace root -> NotRelocatable.
        let report_abs_sym = run_mock_verify_cache(Vec::new(), true, true, |_, dir| {
            write_out(dir, "dist/real.txt", b"payload\n")?;
            fs::create_dir_all(dir.join("build/libs"))?;
            symlink(dir.join("dist/real.txt"), dir.join("build/libs/abs.txt"))?;
            Ok(())
        });
        assert!(!report_abs_sym.relocatable);
        assert_eq!(
            report_abs_sym.verdict,
            CacheRelocationVerdict::NotRelocatable
        );
        assert!(report_abs_sym.embedded_absolute_path);

        // 3. Matching relative symlink target pointing to a contained file outside build/ whose
        //    contents differ -> inspected target catches NotReproducible.
        let report_target_content_diff =
            run_mock_verify_cache(Vec::new(), true, true, |run, dir| {
                let bytes: &[u8] = if run == 2 { b"clean\n" } else { b"cached\n" };
                write_out(dir, "dist/real.txt", bytes)?;
                fs::create_dir_all(dir.join("build/libs"))?;
                symlink("../../dist/real.txt", dir.join("build/libs/link.txt"))?;
                Ok(())
            });
        assert!(!report_target_content_diff.relocatable);
        assert_eq!(
            report_target_content_diff.verdict,
            CacheRelocationVerdict::NotReproducible
        );
        assert_eq!(
            report_target_content_diff.non_reproducible_outputs,
            vec!["build/libs/link.txt".to_string()]
        );

        // 4. Matching contained symlink target + identical target content (with provenance) -> Relocatable.
        let report_identical_sym = run_mock_verify_cache(Vec::new(), true, true, |run, dir| {
            let prov = serde_json::json!({
                "tasks": [
                    {
                        "taskPath": ":jar",
                        "outcome": if run == 1 { "FROM-CACHE" } else { "EXECUTED" },
                        "outputs": ["build/libs/link.txt"]
                    }
                ]
            });
            write_out(
                dir,
                ".rewind/verify-cache-task-outputs.json",
                serde_json::to_string(&prov)?.as_bytes(),
            )?;
            write_out(dir, "dist/real.txt", b"identical\n")?;
            fs::create_dir_all(dir.join("build/libs"))?;
            symlink("../../dist/real.txt", dir.join("build/libs/link.txt"))?;
            Ok(())
        });
        assert!(report_identical_sym.relocatable);
        assert_eq!(
            report_identical_sym.verdict,
            CacheRelocationVerdict::Relocatable
        );
        assert_eq!(report_identical_sym.compared_outputs, 1);
        assert_eq!(report_identical_sym.identical_outputs, 1);

        // 5. Symlink in one workspace vs regular file with identical bytes in the other -> NOT Relocatable.
        let report_sym_vs_file = run_mock_verify_cache(Vec::new(), true, true, |run, dir| {
            if run == 2 {
                write_out(dir, "dist/real.txt", b"identical\n")?;
                fs::create_dir_all(dir.join("build/libs"))?;
                symlink("../../dist/real.txt", dir.join("build/libs/out.txt"))?;
            } else {
                write_out(dir, "build/libs/out.txt", b"identical\n")?;
            }
            Ok(())
        });
        assert!(!report_sym_vs_file.relocatable);
        assert_eq!(
            report_sym_vs_file.verdict,
            CacheRelocationVerdict::NotReproducible
        );

        // 6. Escaping symlink alongside regular identical output -> Inconclusive (never reads outside).
        let outside = tempfile::tempdir().unwrap();
        let outside_secret = outside.path().join("secret.txt");
        fs::write(&outside_secret, b"secret-data\n").unwrap();
        let report_escaping = run_mock_verify_cache(Vec::new(), true, true, |_, dir| {
            write_out(dir, "build/libs/regular.txt", b"same\n")?;
            symlink(&outside_secret, dir.join("build/libs/escape.txt"))?;
            Ok(())
        });
        assert!(!report_escaping.relocatable);
        assert_eq!(report_escaping.verdict, CacheRelocationVerdict::Inconclusive);
        assert_eq!(report_escaping.compared_outputs, 1);
        assert!(report_escaping
            .diffs
            .iter()
            .any(|d| d.relative_path == "build/libs/escape.txt"
                && d.status == "inconclusive_symlink"));

        // 7. Dangling symlink alongside regular identical output -> Inconclusive.
        let report_dangling = run_mock_verify_cache(Vec::new(), true, true, |_, dir| {
            write_out(dir, "build/libs/regular.txt", b"same\n")?;
            symlink("missing-target.jar", dir.join("build/libs/dangling.jar"))?;
            Ok(())
        });
        assert!(!report_dangling.relocatable);
        assert_eq!(report_dangling.verdict, CacheRelocationVerdict::Inconclusive);
        assert!(report_dangling
            .diffs
            .iter()
            .any(|d| d.relative_path == "build/libs/dangling.jar"
                && d.status == "inconclusive_symlink"));

        // 8. Cyclic symlink alongside regular identical output -> Inconclusive.
        let report_cyclic = run_mock_verify_cache(Vec::new(), true, true, |_, dir| {
            write_out(dir, "build/libs/regular.txt", b"same\n")?;
            symlink("b.txt", dir.join("build/libs/a.txt"))?;
            symlink("a.txt", dir.join("build/libs/b.txt"))?;
            Ok(())
        });
        assert!(!report_cyclic.relocatable);
        assert_eq!(report_cyclic.verdict, CacheRelocationVerdict::Inconclusive);
        assert!(report_cyclic
            .diffs
            .iter()
            .any(|d| d.status == "inconclusive_symlink" && d.summary.contains("cyclic")));

        // 9. Unsupported symlink target (directory) alongside regular identical output -> Inconclusive.
        let report_dir_symlink = run_mock_verify_cache(Vec::new(), true, true, |_, dir| {
            write_out(dir, "build/libs/regular.txt", b"same\n")?;
            fs::create_dir_all(dir.join("dist/dir"))?;
            symlink("../../dist/dir", dir.join("build/libs/dirlink"))?;
            Ok(())
        });
        assert!(!report_dir_symlink.relocatable);
        assert_eq!(
            report_dir_symlink.verdict,
            CacheRelocationVerdict::Inconclusive
        );
        assert!(report_dir_symlink
            .diffs
            .iter()
            .any(|d| d.relative_path == "build/libs/dirlink"
                && d.status == "inconclusive_symlink"));
    }

    #[cfg(unix)]
    #[test]
    fn u_stat_04_directory_artifacts_check_nested_symlinks_relocation_and_dangling() {
        use std::os::unix::fs::symlink;

        let explicit = vec!["build/out_dir".to_string()];

        // 1. Directory artifact containing a broken relocated symlink restored from dirA into dirB
        //    alongside an identical regular file -> MUST fail as NotRelocatable.
        let dir_a_path_holder = std::sync::Mutex::new(None::<PathBuf>);
        let report_broken_relocated =
            run_mock_verify_cache(explicit.clone(), true, true, |run, dir| {
                write_out(dir, "build/out_dir/ok.txt", b"identical\n")?;
                let nested = dir.join("build/out_dir/sub/reloc_link");
                fs::create_dir_all(nested.parent().unwrap())?;
                match run {
                    0 => {
                        *dir_a_path_holder.lock().unwrap() = Some(dir.to_path_buf());
                        symlink(dir.join("missing_in_ws.txt"), nested)?;
                    }
                    1 => {
                        let dir_a = dir_a_path_holder
                            .lock()
                            .unwrap()
                            .clone()
                            .expect("run 0 must record dirA");
                        // Restored from cache: points to deleted/unrelocated dirA target!
                        symlink(dir_a.join("missing_in_ws.txt"), nested)?;
                    }
                    _ => {
                        symlink(dir.join("missing_in_ws.txt"), nested)?;
                    }
                }
                Ok(())
            });
        assert!(!report_broken_relocated.relocatable);
        assert_eq!(
            report_broken_relocated.verdict,
            CacheRelocationVerdict::NotRelocatable
        );
        assert!(report_broken_relocated.embedded_absolute_path);

        // 2. Directory artifact with identical dangling relative symlink -> Inconclusive (NOT Relocatable).
        let report_dangling = run_mock_verify_cache(explicit.clone(), true, true, |_, dir| {
            write_out(dir, "build/out_dir/ok.txt", b"identical\n")?;
            symlink("../does_not_exist", dir.join("build/out_dir/dangling"))?;
            Ok(())
        });
        assert!(!report_dangling.relocatable);
        assert_eq!(report_dangling.verdict, CacheRelocationVerdict::Inconclusive);
        assert!(report_dangling
            .diffs
            .iter()
            .any(|d| d.relative_path == "build/out_dir" && d.status == "inconclusive_symlink"));

        // 3. Directory artifact with nested cyclic symlinks -> Inconclusive.
        let report_cyclic = run_mock_verify_cache(explicit.clone(), true, true, |_, dir| {
            write_out(dir, "build/out_dir/ok.txt", b"identical\n")?;
            symlink("b", dir.join("build/out_dir/a"))?;
            symlink("a", dir.join("build/out_dir/b"))?;
            Ok(())
        });
        assert!(!report_cyclic.relocatable);
        assert_eq!(report_cyclic.verdict, CacheRelocationVerdict::Inconclusive);

        // 4. Directory artifact with nested escaping symlink -> Inconclusive.
        let outside = tempfile::tempdir().unwrap();
        let outside_file = outside.path().join("outside.txt");
        fs::write(&outside_file, b"outside\n").unwrap();
        let report_escaping = run_mock_verify_cache(explicit.clone(), true, true, |_, dir| {
            write_out(dir, "build/out_dir/ok.txt", b"identical\n")?;
            symlink(&outside_file, dir.join("build/out_dir/escape"))?;
            Ok(())
        });
        assert!(!report_escaping.relocatable);
        assert_eq!(report_escaping.verdict, CacheRelocationVerdict::Inconclusive);

        // 5. Contained nested symlink whose logical target matches (`../../dist/real.txt`)
        //    but resolved target file content differs across workspaces -> NotReproducible.
        let report_target_diff = run_mock_verify_cache(explicit, true, true, |run, dir| {
            let payload: &[u8] = if run == 2 { b"clean-v2\n" } else { b"cached-v1\n" };
            write_out(dir, "dist/real.txt", payload)?;
            fs::create_dir_all(dir.join("build/out_dir"))?;
            symlink("../../dist/real.txt", dir.join("build/out_dir/linked.txt"))?;
            Ok(())
        });
        assert!(!report_target_diff.relocatable);
        assert_eq!(
            report_target_diff.verdict,
            CacheRelocationVerdict::NotReproducible
        );
    }

    #[cfg(unix)]
    #[test]
    fn v_stat_07_verify_cache_rejects_non_executable_restored_artifact_against_executable_clean_ref() {
        use std::os::unix::fs::PermissionsExt;

        let proj = tempfile::tempdir().unwrap();
        create_sample_project(proj.path());

        let run_exec_check = |explicit: Vec<String>, rel_script: &str| {
            let cfg = VerifyCacheConfig {
                project_dir: proj.path().to_path_buf(),
                tasks: vec!["distScripts".to_string()],
                output_paths: explicit,
                gradle_args: Vec::new(),
                max_diff_entries: 32,
            };
            let run_idx = std::sync::atomic::AtomicUsize::new(0);
            verify_build_cache_with_runner(&cfg, |inv| {
                let idx = run_idx.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let out_path = inv.work_dir.join(rel_script);
                fs::create_dir_all(out_path.parent().unwrap())?;
                fs::write(&out_path, b"#!/bin/sh\necho ok\n")?;
                // dirA (0) and clean dirB (2) produce 0755; cached restore in dirB (1) loses +x -> 0644.
                let mode = if idx == 1 { 0o644 } else { 0o755 };
                fs::set_permissions(&out_path, fs::Permissions::from_mode(mode))?;

                if inv.args.contains(&"--build-cache".to_string()) {
                    let cache_dir = extract_init_cache_dir(&inv.args);
                    let marker = cache_dir.join("dist-entry.bin");
                    if inv.args.contains(&"--rerun-tasks".to_string()) {
                        fs::write(&marker, b"cached")?;
                        return Ok(GradleInvocationOutput {
                            exit_code: 0,
                            stdout: "> Task :distScripts\nBUILD SUCCESSFUL\n".to_string(),
                            stderr: String::new(),
                        });
                    }
                    let _ = fs::read(&marker)?;
                    return Ok(GradleInvocationOutput {
                        exit_code: 0,
                        stdout: "> Task :distScripts FROM-CACHE\nBUILD SUCCESSFUL\n".to_string(),
                        stderr: String::new(),
                    });
                }
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :distScripts\nBUILD SUCCESSFUL\n".to_string(),
                    stderr: String::new(),
                })
            })
            .unwrap()
        };

        // 1. Regular file output (auto-discovered under build/).
        let file_report = run_exec_check(Vec::new(), "build/scripts/tool.sh");
        assert!(
            !file_report.relocatable,
            "0644 restored regular file vs 0755 clean build must NOT be relocatable: {file_report:?}"
        );
        assert_eq!(file_report.verdict, CacheRelocationVerdict::NotReproducible);
        assert!(file_report.categories.contains(&DiffCategory::Permissions));

        // 2. Directory output containing the executable script.
        let dir_report = run_exec_check(vec!["build/scripts".to_string()], "build/scripts/tool.sh");
        assert!(
            !dir_report.relocatable,
            "0644 restored script inside directory vs 0755 clean build must NOT be relocatable: {dir_report:?}"
        );
        assert_eq!(dir_report.verdict, CacheRelocationVerdict::NotReproducible);
        assert!(dir_report.categories.contains(&DiffCategory::Permissions));
    }

    #[test]
    fn w_stat_03_verify_cache_rejects_executable_jar_launcher_change_with_timestamp_diff() {
        fn build_prefixed_stored_zip(prefix: &[u8], dos_time: u16) -> Vec<u8> {
            let mut out = prefix.to_vec();
            let data = b"\xCA\xFE\xBA\xBEapp";
            let name = b"app/Main.class";
            let crc = crate::artifact_diff::crc32_ieee(data);
            let lfh_offset = out.len() as u32;
            let len = data.len() as u32;
            let name_len = name.len() as u16;

            out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&dos_time.to_le_bytes());
            out.extend_from_slice(&33u16.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&name_len.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name);
            out.extend_from_slice(data);

            let cd_offset = out.len() as u32;
            let mut cd = Vec::new();
            cd.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            cd.extend_from_slice(&((3u16 << 8) | 20u16).to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&dos_time.to_le_bytes());
            cd.extend_from_slice(&33u16.to_le_bytes());
            cd.extend_from_slice(&crc.to_le_bytes());
            cd.extend_from_slice(&len.to_le_bytes());
            cd.extend_from_slice(&len.to_le_bytes());
            cd.extend_from_slice(&name_len.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&(0o100644u32 << 16).to_le_bytes());
            cd.extend_from_slice(&lfh_offset.to_le_bytes());
            cd.extend_from_slice(name);
            let cd_size = cd.len() as u32;
            out.extend_from_slice(&cd);

            out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&1u16.to_le_bytes());
            out.extend_from_slice(&1u16.to_le_bytes());
            out.extend_from_slice(&cd_size.to_le_bytes());
            out.extend_from_slice(&cd_offset.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out
        }

        // Restored executable JAR has both a ZIP timestamp diff AND a different launcher prefix.
        let report = run_mock_verify_cache(Vec::new(), true, true, |run, dir| {
            let (prefix, dos_time): (&[u8], u16) = if run == 2 {
                (b"#!/bin/sh\nEXEC_MODE=clean\nexec java -jar \"$0\"\n", 2)
            } else {
                (b"#!/bin/sh\nEXEC_MODE=cached\nexec java -jar \"$0\"\n", 1)
            };
            write_out(dir, "build/libs/app.jar", &build_prefixed_stored_zip(prefix, dos_time))
        });
        assert!(
            !report.relocatable,
            "launcher prefix diff must not be masked by ZIP timestamp diff: {report:?}"
        );
        assert_eq!(report.verdict, CacheRelocationVerdict::NotReproducible);
        assert_eq!(
            report.diffs[0].report.as_ref().map(|r| r.kind),
            Some(ArtifactDiffKind::ContentDiff)
        );
    }

    #[cfg(unix)]
    #[test]
    fn w_stat_04_verify_cache_rejects_non_executable_restored_jar_against_executable_clean_ref() {
        use std::os::unix::fs::PermissionsExt;

        let proj = tempfile::tempdir().unwrap();
        create_sample_project(proj.path());
        let cfg = VerifyCacheConfig {
            project_dir: proj.path().to_path_buf(),
            tasks: vec!["bootJar".to_string()],
            output_paths: Vec::new(),
            gradle_args: Vec::new(),
            max_diff_entries: 32,
        };
        let jar_bytes = build_test_stored_zip(&[("app/Main.class", b"\xCA\xFE\xBA\xBE", 0, 1, 33)]);
        let run_idx = std::sync::atomic::AtomicUsize::new(0);
        let report = verify_build_cache_with_runner(&cfg, |inv| {
            let idx = run_idx.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let out_path = inv.work_dir.join("build/libs/app.jar");
            fs::create_dir_all(out_path.parent().unwrap())?;
            fs::write(&out_path, &jar_bytes)?;
            // dirA (0) and clean dirB (2) produce executable JAR (0755); restored dirB (1) is 0644.
            let mode = if idx == 1 { 0o644 } else { 0o755 };
            fs::set_permissions(&out_path, fs::Permissions::from_mode(mode))?;

            if inv.args.contains(&"--build-cache".to_string()) {
                let cache_dir = extract_init_cache_dir(&inv.args);
                let marker = cache_dir.join("bootjar-entry.bin");
                if inv.args.contains(&"--rerun-tasks".to_string()) {
                    fs::write(&marker, b"cached")?;
                    return Ok(GradleInvocationOutput {
                        exit_code: 0,
                        stdout: "> Task :bootJar\nBUILD SUCCESSFUL\n".to_string(),
                        stderr: String::new(),
                    });
                }
                let _ = fs::read(&marker)?;
                return Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :bootJar FROM-CACHE\nBUILD SUCCESSFUL\n".to_string(),
                    stderr: String::new(),
                });
            }
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :bootJar\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();

        assert!(
            !report.relocatable,
            "0644 restored JAR vs 0755 clean executable JAR must NOT be relocatable: {report:?}"
        );
        assert_eq!(report.verdict, CacheRelocationVerdict::NotReproducible);
        assert!(report.categories.contains(&DiffCategory::Permissions));
    }

    #[cfg(unix)]
    #[test]
    fn x_stat_04_unix_backslash_and_whitespace_outputs_remain_distinct() {
        // 1. Auto-discovered regular outputs: `build/libs/a\b` vs `build/libs/a/b` must NOT
        //    collapse into a false Relocatable verdict.
        let report_backslash = run_mock_verify_cache(Vec::new(), true, true, |run, dir| {
            if run == 2 {
                write_out(dir, "build/libs/a/b", b"same\n")
            } else {
                write_out(dir, "build/libs/a\\b", b"same\n")
            }
        });
        assert!(
            !report_backslash.relocatable,
            "a\\b vs a/b must NOT report Relocatable: {report_backslash:?}"
        );
        assert_eq!(
            report_backslash.verdict,
            CacheRelocationVerdict::NotRelocatable
        );
        assert_eq!(report_backslash.compared_outputs, 2);
        assert_eq!(report_backslash.identical_outputs, 0);

        // 2. Auto-discovered regular outputs: `build/libs/result ` (trailing space) vs
        //    `build/libs/result` must NOT be trimmed into a false Relocatable verdict.
        let report_trailing_space = run_mock_verify_cache(Vec::new(), true, true, |run, dir| {
            if run == 2 {
                write_out(dir, "build/libs/result", b"same\n")
            } else {
                write_out(dir, "build/libs/result ", b"same\n")
            }
        });
        assert!(
            !report_trailing_space.relocatable,
            "trailing-space filename vs trimmed filename must NOT report Relocatable: {report_trailing_space:?}"
        );
        assert_eq!(
            report_trailing_space.verdict,
            CacheRelocationVerdict::NotRelocatable
        );
        assert_eq!(report_trailing_space.compared_outputs, 2);

        // 3. Extra output present in dirB (`result ` alongside identical `result`) must be caught.
        let report_extra_space = run_mock_verify_cache(Vec::new(), true, true, |run, dir| {
            write_out(dir, "build/libs/result", b"same\n")?;
            if run != 2 {
                write_out(dir, "build/libs/result ", b"same\n")?;
            }
            Ok(())
        });
        assert!(!report_extra_space.relocatable);
        assert_eq!(
            report_extra_space.verdict,
            CacheRelocationVerdict::NotRelocatable
        );
        assert_eq!(report_extra_space.compared_outputs, 2);
        assert_eq!(report_extra_space.identical_outputs, 1);

        // 4. Directory output comparison via `--output-path build/dist`: `a\b` vs `a/b` must fail.
        let report_dir = run_mock_verify_cache(
            vec!["build/dist".to_string()],
            true,
            true,
            |run, dir| {
                if run == 2 {
                    write_out(dir, "build/dist/a/b", b"same\n")
                } else {
                    write_out(dir, "build/dist/a\\b", b"same\n")
                }
            },
        );
        assert!(
            !report_dir.relocatable,
            "directory output a\\b vs a/b must NOT report Relocatable: {report_dir:?}"
        );
        assert_eq!(report_dir.verdict, CacheRelocationVerdict::NotReproducible);

        // 5. relativize_output_path and collect_output_paths preserve backslashes & trailing spaces.
        let proj = tempfile::tempdir().unwrap();
        create_sample_project(proj.path());
        assert_eq!(
            relativize_output_path(proj.path(), "build/libs/a\\b").unwrap(),
            "build/libs/a\\b"
        );
        assert_eq!(
            relativize_output_path(proj.path(), "build/libs/result ").unwrap(),
            "build/libs/result "
        );
        assert_eq!(
            relativize_output_path(
                proj.path(),
                &proj.path().join("build/libs/result ").to_string_lossy()
            )
            .unwrap(),
            "build/libs/result "
        );
        let collected = collect_output_paths(
            proj.path(),
            proj.path(),
            &[
                "build/libs/a\\b".to_string(),
                "build/libs/a/b".to_string(),
                "build/libs/result".to_string(),
                "build/libs/result ".to_string(),
            ],
        )
        .unwrap();
        assert_eq!(
            collected,
            vec![
                PathBuf::from("build/libs/a/b"),
                PathBuf::from("build/libs/a\\b"),
                PathBuf::from("build/libs/result"),
                PathBuf::from("build/libs/result "),
            ]
        );
    }

    #[test]
    fn y_stat_02_verify_cache_rejects_jar_with_reordered_local_headers_and_timestamp_diff() {
        fn build_reordered_lfh_zip(manifest_first: bool, dos_time: u16) -> Vec<u8> {
            let entries: [(&str, &[u8]); 2] = if manifest_first {
                [
                    ("META-INF/MANIFEST.MF", b"Manifest-Version: 1.0\r\nMain-Class: App\r\n"),
                    ("App.class", b"\xCA\xFE\xBA\xBEapp"),
                ]
            } else {
                [
                    ("App.class", b"\xCA\xFE\xBA\xBEapp"),
                    ("META-INF/MANIFEST.MF", b"Manifest-Version: 1.0\r\nMain-Class: App\r\n"),
                ]
            };
            let mut out = Vec::new();
            let mut offsets = [0u32; 2];
            for (i, (name, data)) in entries.iter().enumerate() {
                offsets[i] = out.len() as u32;
                let crc = crate::artifact_diff::crc32_ieee(data);
                let len = data.len() as u32;
                let name_bytes = name.as_bytes();
                out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
                out.extend_from_slice(&20u16.to_le_bytes());
                out.extend_from_slice(&0u16.to_le_bytes());
                out.extend_from_slice(&0u16.to_le_bytes());
                out.extend_from_slice(&dos_time.to_le_bytes());
                out.extend_from_slice(&33u16.to_le_bytes());
                out.extend_from_slice(&crc.to_le_bytes());
                out.extend_from_slice(&len.to_le_bytes());
                out.extend_from_slice(&len.to_le_bytes());
                out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
                out.extend_from_slice(&0u16.to_le_bytes());
                out.extend_from_slice(name_bytes);
                out.extend_from_slice(data);
            }
            // Keep Central Directory sorted identically in both: [App.class, META-INF/MANIFEST.MF].
            let cd_indices = if manifest_first { [1usize, 0usize] } else { [0usize, 1usize] };
            let cd_offset = out.len() as u32;
            let mut cd = Vec::new();
            for idx in cd_indices {
                let (name, data) = entries[idx];
                let crc = crate::artifact_diff::crc32_ieee(data);
                let len = data.len() as u32;
                let name_bytes = name.as_bytes();
                cd.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
                cd.extend_from_slice(&((3u16 << 8) | 20u16).to_le_bytes());
                cd.extend_from_slice(&20u16.to_le_bytes());
                cd.extend_from_slice(&0u16.to_le_bytes());
                cd.extend_from_slice(&0u16.to_le_bytes());
                cd.extend_from_slice(&dos_time.to_le_bytes());
                cd.extend_from_slice(&33u16.to_le_bytes());
                cd.extend_from_slice(&crc.to_le_bytes());
                cd.extend_from_slice(&len.to_le_bytes());
                cd.extend_from_slice(&len.to_le_bytes());
                cd.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
                cd.extend_from_slice(&0u16.to_le_bytes());
                cd.extend_from_slice(&0u16.to_le_bytes());
                cd.extend_from_slice(&0u16.to_le_bytes());
                cd.extend_from_slice(&0u16.to_le_bytes());
                cd.extend_from_slice(&(0o100644u32 << 16).to_le_bytes());
                cd.extend_from_slice(&offsets[idx].to_le_bytes());
                cd.extend_from_slice(name_bytes);
            }
            let cd_size = cd.len() as u32;
            out.extend_from_slice(&cd);
            out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&2u16.to_le_bytes());
            out.extend_from_slice(&2u16.to_le_bytes());
            out.extend_from_slice(&cd_size.to_le_bytes());
            out.extend_from_slice(&cd_offset.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out
        }

        let report = run_mock_verify_cache(Vec::new(), true, true, |run, dir| {
            let bytes = if run == 2 {
                build_reordered_lfh_zip(false, 2)
            } else {
                build_reordered_lfh_zip(true, 1)
            };
            write_out(dir, "build/libs/app.jar", &bytes)
        });
        assert!(
            !report.relocatable,
            "JAR with physically reordered local headers and timestamp diffs must NOT pass as Relocatable: {report:?}"
        );
        assert_eq!(report.verdict, CacheRelocationVerdict::NotReproducible);
        assert!(report.categories.contains(&DiffCategory::EntryOrder));
        assert_ne!(
            report.diffs[0].report.as_ref().map(|r| r.kind),
            Some(ArtifactDiffKind::TimestampOnly)
        );
    }

    #[test]
    fn y_stat_04_uncached_task_workspace_outputs_do_not_falsely_invalidate_cache_relocatability() {
        let proj = tempfile::tempdir().unwrap();
        create_sample_project(proj.path());

        let write_provenance = |work_dir: &Path, include_cached_jar: bool| -> Result<()> {
            let mut tasks = vec![serde_json::json!({
                "taskPath": ":writeEnvReport",
                "outputFiles": ["build/generated/env-report.txt"]
            })];
            if include_cached_jar {
                tasks.push(serde_json::json!({
                    "taskPath": ":jar",
                    "outputFiles": ["build/libs/app.jar"]
                }));
            }
            let manifest = serde_json::json!({ "tasks": tasks });
            write_out(
                work_dir,
                "build/reports/rewind/task-io-manifest.json",
                serde_json::to_string(&manifest)?.as_bytes(),
            )
        };

        // 1. `:jar` is FROM-CACHE (identical) while uncached `:writeEnvReport` runs independently
        //    in dirB and dirB_clean, embedding each workspace's own path -> MUST be Relocatable!
        let cfg = VerifyCacheConfig {
            project_dir: proj.path().to_path_buf(),
            tasks: vec!["build".to_string()],
            output_paths: Vec::new(),
            gradle_args: Vec::new(),
            max_diff_entries: 32,
        };
        let valid_empty_zip: &[u8] =
            b"PK\x05\x06\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00";
        let mut call = 0usize;
        let report_relocatable = verify_build_cache_with_runner(&cfg, |inv| {
            call += 1;
            write_out(&inv.work_dir, "build/libs/app.jar", valid_empty_zip)?;
            write_out(
                &inv.work_dir,
                "build/generated/env-report.txt",
                format!("cwd={}\n", inv.work_dir.display()).as_bytes(),
            )?;
            write_provenance(&inv.work_dir, true)?;
            if call == 1 {
                let cache_dir = extract_init_cache_dir(&inv.args);
                fs::write(cache_dir.join("entry-jar"), valid_empty_zip)?;
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :jar\n> Task :writeEnvReport\nBUILD SUCCESSFUL\n".to_string(),
                    stderr: String::new(),
                })
            } else if call == 2 {
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :jar FROM-CACHE\n> Task :writeEnvReport\nBUILD SUCCESSFUL\n"
                        .to_string(),
                    stderr: String::new(),
                })
            } else {
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :jar\n> Task :writeEnvReport\nBUILD SUCCESSFUL\n".to_string(),
                    stderr: String::new(),
                })
            }
        })
        .unwrap();

        assert!(
            report_relocatable.relocatable,
            "uncached task output embedding its own workspace path must not invalidate cache relocatability: {report_relocatable:?}"
        );
        assert_eq!(report_relocatable.verdict, CacheRelocationVerdict::Relocatable);
        assert!(!report_relocatable.embedded_absolute_path);
        assert_eq!(report_relocatable.compared_outputs, 1);
        assert_eq!(report_relocatable.identical_outputs, 1);
        assert!(report_relocatable.diffs.is_empty());
        assert!(report_relocatable
            .summary
            .contains("excluded 1 uncached task output(s): build/generated/env-report.txt"));

        // 2. If the uncached task output leaks dirA's path (cross-workspace contamination),
        //    it MUST still fail as NotRelocatable!
        let mut call_leak = 0usize;
        let dir_a_holder = std::sync::Mutex::new(None::<PathBuf>);
        let report_dir_a_leak = verify_build_cache_with_runner(&cfg, |inv| {
            call_leak += 1;
            write_out(&inv.work_dir, "build/libs/app.jar", valid_empty_zip)?;
            write_provenance(&inv.work_dir, true)?;
            if call_leak == 1 {
                *dir_a_holder.lock().unwrap() = Some(inv.work_dir.clone());
                let cache_dir = extract_init_cache_dir(&inv.args);
                fs::write(cache_dir.join("entry-jar"), valid_empty_zip)?;
                write_out(
                    &inv.work_dir,
                    "build/generated/env-report.txt",
                    format!("cwd={}\n", inv.work_dir.display()).as_bytes(),
                )?;
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :jar\n> Task :writeEnvReport\nBUILD SUCCESSFUL\n".to_string(),
                    stderr: String::new(),
                })
            } else if call_leak == 2 {
                let dir_a = dir_a_holder.lock().unwrap().clone().unwrap();
                write_out(
                    &inv.work_dir,
                    "build/generated/env-report.txt",
                    format!("leaked_from_a={}\n", dir_a.display()).as_bytes(),
                )?;
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :jar FROM-CACHE\n> Task :writeEnvReport\nBUILD SUCCESSFUL\n"
                        .to_string(),
                    stderr: String::new(),
                })
            } else {
                write_out(
                    &inv.work_dir,
                    "build/generated/env-report.txt",
                    format!("cwd={}\n", inv.work_dir.display()).as_bytes(),
                )?;
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :jar\n> Task :writeEnvReport\nBUILD SUCCESSFUL\n".to_string(),
                    stderr: String::new(),
                })
            }
        })
        .unwrap();
        assert!(!report_dir_a_leak.relocatable);
        assert_eq!(
            report_dir_a_leak.verdict,
            CacheRelocationVerdict::NotRelocatable
        );
        assert!(report_dir_a_leak.embedded_absolute_path);

        // 3. When ONLY uncached task outputs are compared (0 cached/unknown-owner outputs),
        //    verdict must be Inconclusive rather than falsely certifying Relocatable.
        let cfg_only_uncached = VerifyCacheConfig {
            output_paths: vec!["build/generated/env-report.txt".to_string()],
            ..cfg.clone()
        };
        let mut call_uncached_only = 0usize;
        let report_inconclusive = verify_build_cache_with_runner(&cfg_only_uncached, |inv| {
            call_uncached_only += 1;
            write_out(
                &inv.work_dir,
                "build/generated/env-report.txt",
                format!("cwd={}\n", inv.work_dir.display()).as_bytes(),
            )?;
            write_provenance(&inv.work_dir, false)?;
            if call_uncached_only == 1 {
                let cache_dir = extract_init_cache_dir(&inv.args);
                fs::write(cache_dir.join("entry-jar"), valid_empty_zip)?;
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :jar\n> Task :writeEnvReport\nBUILD SUCCESSFUL\n".to_string(),
                    stderr: String::new(),
                })
            } else if call_uncached_only == 2 {
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :jar FROM-CACHE\n> Task :writeEnvReport\nBUILD SUCCESSFUL\n"
                        .to_string(),
                    stderr: String::new(),
                })
            } else {
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :jar\n> Task :writeEnvReport\nBUILD SUCCESSFUL\n".to_string(),
                    stderr: String::new(),
                })
            }
        })
        .unwrap();
        assert!(!report_inconclusive.relocatable);
        assert_eq!(
            report_inconclusive.verdict,
            CacheRelocationVerdict::Inconclusive
        );
        assert_eq!(report_inconclusive.compared_outputs, 0);

        // 4. Unknown-owner differing outputs (no provenance) still fail conservatively.
        let mut call_unknown = 0usize;
        let report_unknown_owner = verify_build_cache_with_runner(&cfg, |inv| {
            call_unknown += 1;
            write_out(&inv.work_dir, "build/libs/app.jar", valid_empty_zip)?;
            write_out(
                &inv.work_dir,
                "build/generated/env-report.txt",
                format!("cwd={}\n", inv.work_dir.display()).as_bytes(),
            )?;
            if call_unknown == 1 {
                let cache_dir = extract_init_cache_dir(&inv.args);
                fs::write(cache_dir.join("entry-jar"), valid_empty_zip)?;
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :jar\n> Task :writeEnvReport\nBUILD SUCCESSFUL\n".to_string(),
                    stderr: String::new(),
                })
            } else if call_unknown == 2 {
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :jar FROM-CACHE\n> Task :writeEnvReport\nBUILD SUCCESSFUL\n"
                        .to_string(),
                    stderr: String::new(),
                })
            } else {
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :jar\n> Task :writeEnvReport\nBUILD SUCCESSFUL\n".to_string(),
                    stderr: String::new(),
                })
            }
        })
        .unwrap();
        assert!(!report_unknown_owner.relocatable);
        assert_eq!(
            report_unknown_owner.verdict,
            CacheRelocationVerdict::NotRelocatable
        );

        // 5. `.rewind/verify-cache-task-outputs.json` with `outputDirs` provenance (as emitted by
        //    `build_cache_init_script`) also distinguishes uncached vs FROM-CACHE tasks.
        assert!(build_cache_init_script(proj.path()).contains("verify-cache-task-outputs.json"));
        let mut call_init_fmt = 0usize;
        let report_init_fmt = verify_build_cache_with_runner(&cfg, |inv| {
            call_init_fmt += 1;
            write_out(&inv.work_dir, "build/libs/app.jar", valid_empty_zip)?;
            write_out(
                &inv.work_dir,
                "build/generated/sub/info.txt",
                format!("ws={}\n", inv.work_dir.display()).as_bytes(),
            )?;
            if call_init_fmt == 1 {
                let cache_dir = extract_init_cache_dir(&inv.args);
                fs::write(cache_dir.join("entry-jar"), valid_empty_zip)?;
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :jar\n> Task :writeEnvReport\nBUILD SUCCESSFUL\n".to_string(),
                    stderr: String::new(),
                })
            } else if call_init_fmt == 2 {
                let prov = serde_json::json!({
                    "tasks": [
                        { "taskPath": ":jar", "outcome": "FROM-CACHE", "outputs": ["build/libs/app.jar"] },
                        { "taskPath": ":writeEnvReport", "outcome": "EXECUTED", "outputs": ["build/generated"] }
                    ]
                });
                write_out(
                    &inv.work_dir,
                    ".rewind/verify-cache-task-outputs.json",
                    serde_json::to_string(&prov)?.as_bytes(),
                )?;
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :jar FROM-CACHE\n> Task :writeEnvReport\nBUILD SUCCESSFUL\n"
                        .to_string(),
                    stderr: String::new(),
                })
            } else {
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :jar\n> Task :writeEnvReport\nBUILD SUCCESSFUL\n".to_string(),
                    stderr: String::new(),
                })
            }
        })
        .unwrap();
        assert!(
            report_init_fmt.relocatable,
            "verify-cache-task-outputs.json outputDir provenance must pass Relocatable: {report_init_fmt:?}"
        );
        assert_eq!(report_init_fmt.compared_outputs, 1);
    }

    #[test]
    fn aa_stat_03_merges_from_cache_declared_outputs_under_default_excluded_dirs() {
        let proj = tempfile::tempdir().unwrap();
        create_sample_project(proj.path());

        let valid_empty_zip: &[u8] =
            b"PK\x05\x06\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00";
        let cfg = VerifyCacheConfig {
            project_dir: proj.path().to_path_buf(),
            tasks: vec!["build".to_string()],
            output_paths: Vec::new(),
            gradle_args: Vec::new(),
            max_diff_entries: 32,
        };

        // 1. FROM-CACHE `:reportTask` declares an output file under `build/reports/` that leaks
        //    dirA's path via `.rewind/verify-cache-task-outputs.json`, while `build/libs/app.jar`
        //    is identical. Must fail as NotRelocatable (EmbeddedAbsolutePath), never Relocatable!
        let mut call_1 = 0usize;
        let dir_a_path = std::sync::Mutex::new(None::<PathBuf>);
        let report_leaked_file = verify_build_cache_with_runner(&cfg, |inv| {
            call_1 += 1;
            write_out(&inv.work_dir, "build/libs/app.jar", valid_empty_zip)?;
            if call_1 == 1 {
                *dir_a_path.lock().unwrap() = Some(inv.work_dir.clone());
                let cache_dir = extract_init_cache_dir(&inv.args);
                fs::write(cache_dir.join("entry-jar"), valid_empty_zip)?;
                write_out(
                    &inv.work_dir,
                    "build/reports/checkstyle/main.xml",
                    format!("<report root=\"{}\"/>\n", inv.work_dir.display()).as_bytes(),
                )?;
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :jar\n> Task :reportTask\nBUILD SUCCESSFUL\n".to_string(),
                    stderr: String::new(),
                })
            } else if call_1 == 2 {
                let dir_a = dir_a_path.lock().unwrap().clone().unwrap();
                write_out(
                    &inv.work_dir,
                    "build/reports/checkstyle/main.xml",
                    format!("<report root=\"{}\"/>\n", dir_a.display()).as_bytes(),
                )?;
                let prov = serde_json::json!({
                    "tasks": [
                        { "taskPath": ":jar", "outcome": "FROM-CACHE", "outputs": ["build/libs/app.jar"] },
                        { "taskPath": ":reportTask", "outcome": "UP-TO-DATE", "outputs": ["build/reports/checkstyle/main.xml"] }
                    ]
                });
                write_out(
                    &inv.work_dir,
                    ".rewind/verify-cache-task-outputs.json",
                    serde_json::to_string(&prov)?.as_bytes(),
                )?;
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :jar FROM-CACHE\n> Task :reportTask FROM-CACHE\nBUILD SUCCESSFUL\n"
                        .to_string(),
                    stderr: String::new(),
                })
            } else {
                write_out(
                    &inv.work_dir,
                    "build/reports/checkstyle/main.xml",
                    format!("<report root=\"{}\"/>\n", inv.work_dir.display()).as_bytes(),
                )?;
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :jar\n> Task :reportTask\nBUILD SUCCESSFUL\n".to_string(),
                    stderr: String::new(),
                })
            }
        })
        .unwrap();
        assert!(!report_leaked_file.relocatable);
        assert_eq!(
            report_leaked_file.verdict,
            CacheRelocationVerdict::NotRelocatable
        );
        assert!(report_leaked_file.embedded_absolute_path);
        assert!(report_leaked_file
            .diffs
            .iter()
            .any(|d| d.relative_path == "build/reports/checkstyle/main.xml"));

        // 2. FROM-CACHE task declares an output directory under `build/reports/` via
        //    `cache-fingerprints.json` (`outputDirs`) with non-reproducible content, and another
        //    under `build/tmp/`. Must fail as NotReproducible!
        let mut call_2 = 0usize;
        let report_non_repro_dir = verify_build_cache_with_runner(&cfg, |inv| {
            call_2 += 1;
            write_out(&inv.work_dir, "build/libs/app.jar", valid_empty_zip)?;
            let manifest = serde_json::json!({
                "tasks": [
                    { "taskPath": ":jar", "outputFiles": ["build/libs/app.jar"] },
                    { "taskPath": ":jacocoReport", "outputDirs": ["build/reports/jacoco/html"] }
                ]
            });
            write_out(
                &inv.work_dir,
                "build/reports/rewind/cache-fingerprints.json",
                serde_json::to_string(&manifest)?.as_bytes(),
            )?;
            if call_2 == 1 {
                let cache_dir = extract_init_cache_dir(&inv.args);
                fs::write(cache_dir.join("entry-jar"), valid_empty_zip)?;
                write_out(
                    &inv.work_dir,
                    "build/reports/jacoco/html/index.html",
                    b"<html>run=cached</html>\n",
                )?;
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :jar\n> Task :jacocoReport\nBUILD SUCCESSFUL\n".to_string(),
                    stderr: String::new(),
                })
            } else if call_2 == 2 {
                write_out(
                    &inv.work_dir,
                    "build/reports/jacoco/html/index.html",
                    b"<html>run=cached</html>\n",
                )?;
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :jar FROM-CACHE\n> Task :jacocoReport FROM-CACHE\nBUILD SUCCESSFUL\n"
                        .to_string(),
                    stderr: String::new(),
                })
            } else {
                write_out(
                    &inv.work_dir,
                    "build/reports/jacoco/html/index.html",
                    b"<html>run=clean</html>\n",
                )?;
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :jar\n> Task :jacocoReport\nBUILD SUCCESSFUL\n".to_string(),
                    stderr: String::new(),
                })
            }
        })
        .unwrap();
        assert!(!report_non_repro_dir.relocatable);
        assert_eq!(
            report_non_repro_dir.verdict,
            CacheRelocationVerdict::NotReproducible
        );
        assert!(report_non_repro_dir
            .non_reproducible_outputs
            .contains(&"build/reports/jacoco/html/index.html".to_string()));

        // 3. Relocatable FROM-CACHE output under `build/reports/` via `task-io-manifest.json`
        //    (plus optional absent declared output) passes cleanly and counts in `compared_outputs`.
        let mut call_3 = 0usize;
        let report_clean = verify_build_cache_with_runner(&cfg, |inv| {
            call_3 += 1;
            write_out(&inv.work_dir, "build/libs/app.jar", valid_empty_zip)?;
            write_out(
                &inv.work_dir,
                "build/reports/summary.txt",
                b"deterministic-report\n",
            )?;
            let manifest = serde_json::json!({
                "tasks": [
                    { "taskPath": ":jar", "outputFiles": ["build/libs/app.jar"] },
                    {
                        "taskPath": ":reportTask",
                        "outputFiles": [
                            "build/reports/summary.txt",
                            "build/reports/optional-absent.txt"
                        ]
                    }
                ]
            });
            write_out(
                &inv.work_dir,
                "build/reports/rewind/task-io-manifest.json",
                serde_json::to_string(&manifest)?.as_bytes(),
            )?;
            if call_3 == 1 {
                let cache_dir = extract_init_cache_dir(&inv.args);
                fs::write(cache_dir.join("entry-jar"), valid_empty_zip)?;
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :jar\n> Task :reportTask\nBUILD SUCCESSFUL\n".to_string(),
                    stderr: String::new(),
                })
            } else if call_3 == 2 {
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :jar FROM-CACHE\n> Task :reportTask FROM-CACHE\nBUILD SUCCESSFUL\n"
                        .to_string(),
                    stderr: String::new(),
                })
            } else {
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :jar\n> Task :reportTask\nBUILD SUCCESSFUL\n".to_string(),
                    stderr: String::new(),
                })
            }
        })
        .unwrap();
        assert!(
            report_clean.relocatable,
            "deterministic FROM-CACHE report output must pass Relocatable: {report_clean:?}"
        );
        assert_eq!(report_clean.compared_outputs, 2);
        assert_eq!(report_clean.identical_outputs, 2);
    }

    #[test]
    fn ab_stat_02_metadata_exclusions_match_exact_verifier_entries_only() {
        // Verifier-owned directories/files remain excluded.
        for internal in [
            ".rewind/runs/r1.json",
            ".rewind-rt/cache/classpath/k.json",
            ".rewind-gradle-home/init.d/rewind.gradle",
            ".rewind-jdk-manifest.json",
            "build/reports/rewind/task-order.txt",
        ] {
            assert!(
                is_internal_metadata_rel_path(Path::new(internal)),
                "expected verifier metadata '{internal}' to be excluded"
            );
            assert!(
                !is_build_output_rel_path(Path::new(internal)),
                "expected verifier metadata '{internal}' not to be scanned as build output"
            );
        }

        // User paths merely prefixed with `.rewind` or `rewind` must NOT be excluded.
        for user_path in [
            "build/generated/.rewindable-index",
            "build/generated/.rewindable-cache/entry.bin",
        ] {
            assert!(
                !is_internal_metadata_rel_path(Path::new(user_path)),
                "user path '{user_path}' must not be excluded as internal metadata"
            );
            assert!(
                is_build_output_rel_path(Path::new(user_path)),
                "user build output '{user_path}' must be scanned"
            );
        }
        assert!(
            !is_internal_metadata_rel_path(Path::new("build/reports/rewindable/summary.txt")),
            "declared report under build/reports/rewindable must not be excluded as internal metadata"
        );

        let src = tempfile::tempdir().unwrap();
        let clean_dst = tempfile::tempdir().unwrap();
        let inc_dst = tempfile::tempdir().unwrap();
        create_sample_project(src.path());
        fs::create_dir_all(src.path().join("src/main/resources")).unwrap();
        fs::write(
            src.path().join("src/main/resources/.rewindable-index"),
            b"user-resource\n",
        )
        .unwrap();
        fs::create_dir_all(src.path().join("build/generated")).unwrap();
        fs::write(
            src.path().join("build/generated/.rewindable-index"),
            b"user-generated\n",
        )
        .unwrap();
        fs::create_dir_all(src.path().join(".rewind-rt/runs")).unwrap();
        fs::write(src.path().join(".rewind-rt/runs/r.json"), b"{}").unwrap();
        fs::write(src.path().join(".rewind-jdk-manifest.json"), b"{}").unwrap();

        copy_project_for_build(src.path(), clean_dst.path()).unwrap();
        copy_project_preserving_incremental_state(src.path(), inc_dst.path()).unwrap();

        assert!(clean_dst
            .path()
            .join("src/main/resources/.rewindable-index")
            .is_file());
        assert!(!clean_dst.path().join(".rewind").exists());
        assert!(!clean_dst.path().join(".rewind-rt").exists());
        assert!(!clean_dst.path().join(".rewind-jdk-manifest.json").exists());

        assert!(inc_dst
            .path()
            .join("src/main/resources/.rewindable-index")
            .is_file());
        assert!(inc_dst
            .path()
            .join("build/generated/.rewindable-index")
            .is_file());
        assert!(!inc_dst.path().join(".rewind").exists());
        assert!(!inc_dst.path().join(".rewind-rt").exists());
        assert!(!inc_dst.path().join(".rewind-jdk-manifest.json").exists());

        // User output `build/generated/.rewindable-index` is compared across clean/cached workspaces.
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        fs::create_dir_all(a.path().join("build/generated")).unwrap();
        fs::create_dir_all(b.path().join("build/generated")).unwrap();
        fs::write(a.path().join("build/generated/.rewindable-index"), b"v1").unwrap();
        fs::write(b.path().join("build/generated/.rewindable-index"), b"v2").unwrap();
        let cmp = compare_build_outputs(a.path(), b.path(), &[], 16).unwrap();
        assert!(!cmp.all_identical);
        assert_eq!(cmp.diffs.len(), 1);
        assert_eq!(
            cmp.diffs[0].relative_path,
            "build/generated/.rewindable-index"
        );
    }

    #[cfg(unix)]
    #[test]
    fn ac_stat_05_preserves_regular_bazel_files_and_dirs_while_skipping_symlinks() {
        use std::os::unix::fs::symlink;

        let src = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let clean_dst = tempfile::tempdir().unwrap();
        let inc_dst = tempfile::tempdir().unwrap();
        create_sample_project(src.path());

        // Real root regular file and real root directory starting with `bazel-` must be preserved.
        fs::write(src.path().join("bazel-config.properties"), "mode=strict\n").unwrap();
        fs::create_dir_all(src.path().join("bazel-integration/src/main/java")).unwrap();
        fs::write(
            src.path().join("bazel-integration/build.gradle.kts"),
            "// bazel integration subproject\n",
        )
        .unwrap();
        fs::write(
            src.path().join("bazel-integration/src/main/java/It.java"),
            "class It {}\n",
        )
        .unwrap();
        fs::create_dir_all(src.path().join("bazel-integration/build/classes")).unwrap();
        fs::write(
            src.path().join("bazel-integration/build/classes/It.class"),
            b"classbytes",
        )
        .unwrap();

        // Root convenience symlinks starting with `bazel-` must still be excluded.
        fs::create_dir_all(outside.path().join("bazel-external-bin")).unwrap();
        symlink(
            outside.path().join("bazel-external-bin"),
            src.path().join("bazel-bin"),
        )
        .unwrap();
        symlink(
            outside.path().join("nonexistent-bazel-out"),
            src.path().join("bazel-out"),
        )
        .unwrap();

        assert!(!should_skip_copy_entry(
            src.path(),
            &src.path().join("bazel-config.properties"),
            false
        ));
        assert!(!should_skip_copy_entry(
            src.path(),
            &src.path().join("bazel-integration"),
            true
        ));
        assert!(should_skip_copy_entry(
            src.path(),
            &src.path().join("bazel-bin"),
            false
        ));

        copy_project_for_build(src.path(), clean_dst.path()).unwrap();
        assert_eq!(
            fs::read_to_string(clean_dst.path().join("bazel-config.properties")).unwrap(),
            "mode=strict\n"
        );
        assert!(clean_dst
            .path()
            .join("bazel-integration/src/main/java/It.java")
            .is_file());
        assert!(!clean_dst.path().join("bazel-integration/build").exists());
        assert!(!clean_dst.path().join("bazel-bin").exists());
        assert!(!clean_dst.path().join("bazel-out").exists());

        copy_project_preserving_incremental_state(src.path(), inc_dst.path()).unwrap();
        assert_eq!(
            fs::read_to_string(inc_dst.path().join("bazel-config.properties")).unwrap(),
            "mode=strict\n"
        );
        assert!(inc_dst
            .path()
            .join("bazel-integration/build/classes/It.class")
            .is_file());
        assert!(!inc_dst.path().join("bazel-bin").exists());
        assert!(!inc_dst.path().join("bazel-out").exists());
    }

    #[test]
    fn ad_stat_02_provenance_normalization_preserves_trailing_and_leading_whitespace() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        assert_eq!(normalize_provenance_rel_path("", &[root]), None);
        assert_eq!(normalize_provenance_rel_path(".", &[root]), None);
        assert_eq!(normalize_provenance_rel_path("./", &[root]), None);
        assert_eq!(
            normalize_provenance_rel_path(" ", &[root]).as_deref(),
            Some(" ")
        );
        assert_eq!(
            normalize_provenance_rel_path("custom/result.txt ", &[root]).as_deref(),
            Some("custom/result.txt ")
        );
        assert_eq!(
            normalize_provenance_rel_path("./ custom/result.txt ", &[root]).as_deref(),
            Some(" custom/result.txt ")
        );
        let abs_ws = root.join("custom/result.txt ");
        assert_eq!(
            normalize_provenance_rel_path(&abs_ws.to_string_lossy(), &[root]).as_deref(),
            Some("custom/result.txt ")
        );

        // End-to-end: a FROM-CACHE task writing `custom/result.txt ` (outside standard build/ dirs)
        // with workspace-path leakage MUST be discovered via provenance and fail NotRelocatable,
        // while keeping `custom/result.txt` distinct.
        let proj = tempfile::tempdir().unwrap();
        create_sample_project(proj.path());
        let cfg = VerifyCacheConfig {
            project_dir: proj.path().to_path_buf(),
            tasks: vec!["build".to_string()],
            output_paths: Vec::new(),
            gradle_args: Vec::new(),
            max_diff_entries: 32,
        };
        let mut call = 0usize;
        let dir_a_holder = std::sync::Mutex::new(None::<PathBuf>);
        let report = verify_build_cache_with_runner(&cfg, |inv| {
            call += 1;
            let prov = serde_json::json!({
                "tasks": [
                    {
                        "taskPath": ":genCustom",
                        "outcome": if call == 2 { "FROM-CACHE" } else { "EXECUTED" },
                        "outputs": ["custom/result.txt "]
                    },
                    {
                        "taskPath": ":uncached",
                        "outcome": "EXECUTED",
                        "outputs": ["custom/result.txt"]
                    }
                ]
            });
            write_out(
                &inv.work_dir,
                ".rewind/verify-cache-task-outputs.json",
                serde_json::to_string(&prov)?.as_bytes(),
            )?;
            write_out(
                &inv.work_dir,
                "custom/result.txt",
                format!("own={}\n", inv.work_dir.display()).as_bytes(),
            )?;
            if call == 1 {
                *dir_a_holder.lock().unwrap() = Some(inv.work_dir.clone());
                let cache_dir = extract_init_cache_dir(&inv.args);
                fs::write(cache_dir.join("entry-custom"), b"cached")?;
                write_out(
                    &inv.work_dir,
                    "custom/result.txt ",
                    format!("leaked={}\n", inv.work_dir.display()).as_bytes(),
                )?;
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :genCustom\n> Task :uncached\nBUILD SUCCESSFUL\n".to_string(),
                    stderr: String::new(),
                })
            } else if call == 2 {
                let dir_a = dir_a_holder.lock().unwrap().clone().unwrap();
                write_out(
                    &inv.work_dir,
                    "custom/result.txt ",
                    format!("leaked={}\n", dir_a.display()).as_bytes(),
                )?;
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :genCustom FROM-CACHE\n> Task :uncached\nBUILD SUCCESSFUL\n"
                        .to_string(),
                    stderr: String::new(),
                })
            } else {
                write_out(
                    &inv.work_dir,
                    "custom/result.txt ",
                    format!("leaked={}\n", inv.work_dir.display()).as_bytes(),
                )?;
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :genCustom\n> Task :uncached\nBUILD SUCCESSFUL\n".to_string(),
                    stderr: String::new(),
                })
            }
        })
        .unwrap();

        assert!(!report.relocatable, "{report:?}");
        assert_eq!(report.verdict, CacheRelocationVerdict::NotRelocatable);
        assert!(
            report
                .diffs
                .iter()
                .any(|d| d.relative_path == "custom/result.txt "),
            "expected diff for whitespace-suffixed cached output, got {:?}",
            report.diffs
        );
    }

    #[test]
    fn ae_stat_05_requires_verified_from_cache_provenance_or_explicit_outputs() {
        // 1. FROM-CACHE task observed, but provenance is unavailable and no explicit output_paths
        //    were given: unrelated uncached `build/stable.txt` must NOT prove Relocatable.
        let no_prov = run_mock_verify_cache(Vec::new(), true, true, |_, dir| {
            write_out(dir, "build/stable.txt", b"identical\n")
        });
        assert!(!no_prov.relocatable);
        assert_eq!(no_prov.verdict, CacheRelocationVerdict::Inconclusive);
        assert_eq!(no_prov.compared_outputs, 1);
        assert!(no_prov
            .verdict_reason
            .as_deref()
            .is_some_and(|r| r.contains("provenance")));

        // 2. Provenance exists, but only names an unrelated non-FROM-CACHE / absent task output
        //    while unowned `build/stable.txt` is identical -> still Inconclusive.
        let unmatched_prov = run_mock_verify_cache(Vec::new(), true, true, |run, dir| {
            let prov = serde_json::json!({
                "tasks": [
                    {
                        "taskPath": ":jar",
                        "outcome": if run == 1 { "FROM-CACHE" } else { "EXECUTED" },
                        "outputs": ["build/libs/missing.jar"]
                    },
                    {
                        "taskPath": ":helper",
                        "outcome": "UP-TO-DATE",
                        "outputs": ["build/helper.txt"]
                    }
                ]
            });
            write_out(
                dir,
                ".rewind/verify-cache-task-outputs.json",
                serde_json::to_string(&prov)?.as_bytes(),
            )?;
            write_out(dir, "build/stable.txt", b"identical\n")
        });
        assert!(!unmatched_prov.relocatable);
        assert_eq!(unmatched_prov.verdict, CacheRelocationVerdict::Inconclusive);

        // 3. Provenance attributes a compared output (`build/libs/app.jar`) to FROM-CACHE `:jar`
        //    -> Relocatable.
        let valid_empty_zip: &[u8] =
            b"PK\x05\x06\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00";
        let with_prov = run_mock_verify_cache(Vec::new(), true, true, |run, dir| {
            let prov = serde_json::json!({
                "tasks": [
                    {
                        "taskPath": ":jar",
                        "outcome": if run == 1 { "FROM-CACHE" } else { "EXECUTED" },
                        "outputs": ["build/libs/app.jar"]
                    }
                ]
            });
            write_out(
                dir,
                ".rewind/verify-cache-task-outputs.json",
                serde_json::to_string(&prov)?.as_bytes(),
            )?;
            write_out(dir, "build/libs/app.jar", valid_empty_zip)?;
            write_out(dir, "build/stable.txt", b"identical\n")
        });
        assert!(with_prov.relocatable, "{with_prov:?}");
        assert_eq!(with_prov.verdict, CacheRelocationVerdict::Relocatable);

        // 4. Explicit `--output-path` without provenance -> Relocatable.
        let with_explicit = run_mock_verify_cache(
            vec!["build/stable.txt".to_string()],
            true,
            true,
            |_, dir| write_out(dir, "build/stable.txt", b"identical\n"),
        );
        assert!(with_explicit.relocatable, "{with_explicit:?}");
        assert_eq!(with_explicit.verdict, CacheRelocationVerdict::Relocatable);
    }

    #[test]
    fn af_stat_02_requires_dir_b_from_cache_ownership_and_rejects_conflicting_provenance() {
        let valid_empty_zip: &[u8] =
            b"PK\x05\x06\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00";

        // 1. Only dirB_clean has provenance claiming FROM-CACHE :jar owns `build/libs/app.jar`,
        //    while dirB emitted no provenance -> must NOT count toward verified_from_cache_outputs
        //    and must be Inconclusive.
        let clean_only_prov = run_mock_verify_cache(Vec::new(), true, true, |run, dir| {
            if run == 2 {
                let prov = serde_json::json!({
                    "tasks": [
                        { "taskPath": ":jar", "outcome": "EXECUTED", "outputs": ["build/libs/app.jar"] }
                    ]
                });
                write_out(
                    dir,
                    ".rewind/verify-cache-task-outputs.json",
                    serde_json::to_string(&prov)?.as_bytes(),
                )?;
            }
            write_out(dir, "build/libs/app.jar", valid_empty_zip)
        });
        assert!(!clean_only_prov.relocatable, "{clean_only_prov:?}");
        assert_eq!(clean_only_prov.verdict, CacheRelocationVerdict::Inconclusive);
        assert!(clean_only_prov
            .verdict_reason
            .as_deref()
            .is_some_and(|r| r.contains("provenance")));

        // 2. dirB claims `:jar` (FROM-CACHE) owns `build/libs/app.jar`, while dirB_clean claims
        //    `:repackage` owns `build/libs/app.jar` -> conflicting ownership => Inconclusive.
        let conflicting_owners = run_mock_verify_cache(Vec::new(), true, true, |run, dir| {
            let owner = if run == 1 { ":jar" } else { ":repackage" };
            let prov = serde_json::json!({
                "tasks": [
                    {
                        "taskPath": owner,
                        "outcome": if run == 1 { "FROM-CACHE" } else { "EXECUTED" },
                        "outputs": ["build/libs/app.jar"]
                    }
                ]
            });
            write_out(
                dir,
                ".rewind/verify-cache-task-outputs.json",
                serde_json::to_string(&prov)?.as_bytes(),
            )?;
            write_out(dir, "build/libs/app.jar", valid_empty_zip)
        });
        assert!(!conflicting_owners.relocatable, "{conflicting_owners:?}");
        assert_eq!(
            conflicting_owners.verdict,
            CacheRelocationVerdict::Inconclusive
        );
        assert!(conflicting_owners
            .verdict_reason
            .as_deref()
            .is_some_and(|r| r.contains("conflicted") && r.contains("build/libs/app.jar")));

        // 3. Even with explicit `--output-path`, conflicting ownership across dirB and dirB_clean
        //    must return Inconclusive.
        let explicit_conflict = run_mock_verify_cache(
            vec!["build/libs/app.jar".to_string()],
            true,
            true,
            |run, dir| {
                let owner = if run == 1 { ":jar" } else { ":other" };
                let prov = serde_json::json!({
                    "tasks": [
                        {
                            "taskPath": owner,
                            "outcome": if run == 1 { "FROM-CACHE" } else { "EXECUTED" },
                            "outputs": ["build/libs/app.jar"]
                        }
                    ]
                });
                write_out(
                    dir,
                    ".rewind/verify-cache-task-outputs.json",
                    serde_json::to_string(&prov)?.as_bytes(),
                )?;
                write_out(dir, "build/libs/app.jar", valid_empty_zip)
            },
        );
        assert!(!explicit_conflict.relocatable, "{explicit_conflict:?}");
        assert_eq!(
            explicit_conflict.verdict,
            CacheRelocationVerdict::Inconclusive
        );

        // 4. Stale provenance on project_dir alone (neither dirB nor dirB_clean wrote provenance)
        //    must NOT grant affirmative dirB FROM-CACHE ownership.
        let proj = tempfile::tempdir().unwrap();
        create_sample_project(proj.path());
        write_out(
            proj.path(),
            "build/reports/rewind/task-io-manifest.json",
            serde_json::to_string(&serde_json::json!({
                "tasks": [
                    { "taskPath": ":jar", "outputs": ["build/libs/app.jar"] }
                ]
            }))
            .unwrap()
            .as_bytes(),
        )
        .unwrap();
        let cfg = VerifyCacheConfig {
            project_dir: proj.path().to_path_buf(),
            tasks: vec!["jar".to_string()],
            output_paths: Vec::new(),
            gradle_args: Vec::new(),
            max_diff_entries: 16,
        };
        let mut call = 0usize;
        let stale_proj_prov = verify_build_cache_with_runner(&cfg, |inv| {
            call += 1;
            write_out(&inv.work_dir, "build/libs/app.jar", valid_empty_zip)?;
            if call == 1 {
                let cache_dir = extract_init_cache_dir(&inv.args);
                fs::write(cache_dir.join("entry-jar"), valid_empty_zip)?;
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :jar\nBUILD SUCCESSFUL\n".to_string(),
                    stderr: String::new(),
                })
            } else if call == 2 {
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :jar FROM-CACHE\nBUILD SUCCESSFUL\n".to_string(),
                    stderr: String::new(),
                })
            } else {
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :jar\nBUILD SUCCESSFUL\n".to_string(),
                    stderr: String::new(),
                })
            }
        })
        .unwrap();
        assert!(!stale_proj_prov.relocatable);
        assert_eq!(stale_proj_prov.verdict, CacheRelocationVerdict::Inconclusive);
    }

    #[cfg(unix)]
    #[test]
    fn ag_stat_07_relocates_relative_symlinks_traversing_workspace_basename() {
        use std::os::unix::fs::symlink;

        let outer = tempfile::tempdir().unwrap();
        let proj = outer.path().join("app");
        fs::create_dir_all(&proj).unwrap();
        create_sample_project(&proj);
        fs::create_dir_all(proj.join("config")).unwrap();
        fs::write(proj.join("config/settings.json"), "{\"env\":\"prod\"}\n").unwrap();
        fs::create_dir_all(proj.join("sub")).unwrap();

        // Intra-workspace symlink that exits through `..` and re-enters via source basename `app`.
        symlink("../app/config/settings.json", proj.join("rel_via_base.json")).unwrap();
        symlink("../../app/config/settings.json", proj.join("sub/nested_via_base.json")).unwrap();
        // Purely intra-workspace relative symlink stays untouched.
        symlink("config/settings.json", proj.join("intra.json")).unwrap();

        let dst = outer.path().join("a");
        fs::create_dir_all(&dst).unwrap();
        copy_project_for_build(&proj, &dst).unwrap();

        assert_eq!(
            fs::read_link(dst.join("rel_via_base.json")).unwrap(),
            PathBuf::from("config/settings.json")
        );
        assert_eq!(
            fs::read_link(dst.join("sub/nested_via_base.json")).unwrap(),
            PathBuf::from("../config/settings.json")
        );
        assert_eq!(
            fs::read_link(dst.join("intra.json")).unwrap(),
            PathBuf::from("config/settings.json")
        );
        assert_eq!(
            fs::read_to_string(dst.join("rel_via_base.json")).unwrap(),
            "{\"env\":\"prod\"}\n"
        );
        assert_eq!(
            fs::read_to_string(dst.join("sub/nested_via_base.json")).unwrap(),
            "{\"env\":\"prod\"}\n"
        );

        // End-to-end `verify_build_cache_with_runner`: relocated `dir_a`, `dir_b`, `dir_b_clean` can
        // all read through `rel_via_base.json` and `sub/nested_via_base.json`.
        let valid_empty_zip: &[u8] = b"PK\x05\x06\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00";
        let cfg = VerifyCacheConfig {
            project_dir: proj.clone(),
            tasks: vec!["jar".to_string()],
            output_paths: vec!["build/libs/app.jar".to_string()],
            gradle_args: Vec::new(),
            max_diff_entries: 16,
        };
        let rep = verify_build_cache_with_runner(&cfg, |inv| {
            let link_text = fs::read_to_string(inv.work_dir.join("rel_via_base.json"))?;
            let nested_text = fs::read_to_string(inv.work_dir.join("sub/nested_via_base.json"))?;
            assert_eq!(link_text, "{\"env\":\"prod\"}\n");
            assert_eq!(nested_text, "{\"env\":\"prod\"}\n");
            let out_jar = inv.work_dir.join("build/libs/app.jar");
            fs::create_dir_all(out_jar.parent().unwrap())?;
            fs::write(&out_jar, valid_empty_zip)?;
            if inv.args.contains(&"--build-cache".to_string()) && inv.args.contains(&"--rerun-tasks".to_string()) {
                let cache_dir = extract_init_cache_dir(&inv.args);
                fs::write(cache_dir.join("entry-jar"), valid_empty_zip)?;
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :jar\nBUILD SUCCESSFUL\n".to_string(),
                    stderr: String::new(),
                })
            } else if inv.args.contains(&"--build-cache".to_string()) {
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :jar FROM-CACHE\nBUILD SUCCESSFUL\n".to_string(),
                    stderr: String::new(),
                })
            } else {
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :jar\nBUILD SUCCESSFUL\n".to_string(),
                    stderr: String::new(),
                })
            }
        })
        .unwrap();
        assert!(rep.relocatable, "{rep:?}");

        // Escaping through a symlinked outside alias `outside_alias -> app` must fail as escaping.
        symlink("app", outer.path().join("outside_alias")).unwrap();
        symlink("../outside_alias/config/settings.json", proj.join("bad_alias.json")).unwrap();
        let bad_dst = outer.path().join("bad_a");
        fs::create_dir_all(&bad_dst).unwrap();
        let err = copy_project_for_build(&proj, &bad_dst).unwrap_err();
        assert!(
            err.to_string().contains("escapes workspace"),
            "unexpected error: {err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn ag_stat_08_rebases_workspace_root_symlink_to_dot() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("app");
        fs::create_dir_all(&src).unwrap();
        create_sample_project(&src);
        fs::create_dir_all(src.join("sub")).unwrap();

        let src_canon = src.canonicalize().unwrap();
        symlink(&src_canon, src.join("root_abs_link")).unwrap();
        symlink("../app", src.join("root_rel_link")).unwrap();
        symlink(&src_canon, src.join("sub/root_nested_link")).unwrap();

        let dst = tmp.path().join("copied");
        fs::create_dir_all(&dst).unwrap();
        copy_project_for_build(&src, &dst).unwrap();

        assert_eq!(
            fs::read_link(dst.join("root_abs_link")).unwrap(),
            PathBuf::from(".")
        );
        assert_eq!(
            fs::read_link(dst.join("root_rel_link")).unwrap(),
            PathBuf::from(".")
        );
        assert_eq!(
            fs::read_link(dst.join("sub/root_nested_link")).unwrap(),
            PathBuf::from("..")
        );

        let dst_canon = dst.canonicalize().unwrap();
        assert_eq!(dst.join("root_abs_link").canonicalize().unwrap(), dst_canon);
        assert_eq!(dst.join("root_rel_link").canonicalize().unwrap(), dst_canon);
        assert_eq!(dst.join("sub/root_nested_link").canonicalize().unwrap(), dst_canon);
        assert_eq!(dst.join("sub/root_nested_link").canonicalize().unwrap(), dst_canon);
        assert!(dst.join("root_abs_link/settings.gradle").is_file());
    }

    #[test]
    fn ah_stat_01_detects_missing_nested_empty_directories_and_compares_empty_dirs() {
        let valid_empty_zip: &[u8] =
            b"PK\x05\x06\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00";

        // 1. Discovered output: clean build creates `build/generated/required-empty-dir/` alongside
        //    identical `build/libs/app.jar`, while cached dirB omits the empty directory -> NotRelocatable.
        let missing_discovered = run_mock_verify_cache(Vec::new(), true, true, |run, dir| {
            let prov = serde_json::json!({
                "tasks": [
                    {
                        "taskPath": ":jar",
                        "outcome": if run == 1 { "FROM-CACHE" } else { "EXECUTED" },
                        "outputs": ["build/libs/app.jar", "build/generated"]
                    }
                ]
            });
            write_out(
                dir,
                ".rewind/verify-cache-task-outputs.json",
                serde_json::to_string(&prov)?.as_bytes(),
            )?;
            write_out(dir, "build/libs/app.jar", valid_empty_zip)?;
            write_out(dir, "build/generated/manifest.txt", b"ok\n")?;
            if run == 2 {
                fs::create_dir_all(dir.join("build/generated/required-empty-dir"))?;
            }
            Ok(())
        });
        assert!(!missing_discovered.relocatable, "{missing_discovered:?}");
        assert_eq!(
            missing_discovered.verdict,
            CacheRelocationVerdict::NotRelocatable
        );
        assert!(
            missing_discovered
                .diffs
                .iter()
                .any(|d| d.relative_path == "build/generated/required-empty-dir"
                    && d.status == "missing_in_first"),
            "expected missing_in_first diff for nested empty dir, got {:?}",
            missing_discovered.diffs
        );

        // 2. Declared-output expansion under `build/reports/gen` (not scanned by `scan_build_outputs`):
        //    clean build produces `build/reports/gen/required-empty-dir/`, cached dirB omits it -> NotRelocatable.
        let missing_declared = run_mock_verify_cache(Vec::new(), true, true, |run, dir| {
            let prov = serde_json::json!({
                "tasks": [
                    {
                        "taskPath": ":jar",
                        "outcome": if run == 1 { "FROM-CACHE" } else { "EXECUTED" },
                        "outputs": ["build/reports/gen"]
                    }
                ]
            });
            write_out(
                dir,
                ".rewind/verify-cache-task-outputs.json",
                serde_json::to_string(&prov)?.as_bytes(),
            )?;
            write_out(dir, "build/reports/gen/manifest.txt", b"ok\n")?;
            if run == 2 {
                fs::create_dir_all(dir.join("build/reports/gen/required-empty-dir"))?;
            }
            Ok(())
        });
        assert!(!missing_declared.relocatable, "{missing_declared:?}");
        assert_eq!(
            missing_declared.verdict,
            CacheRelocationVerdict::NotRelocatable
        );
        assert!(
            missing_declared
                .diffs
                .iter()
                .any(|d| d.relative_path == "build/reports/gen/required-empty-dir"),
            "expected diff for declared nested empty dir, got {:?}",
            missing_declared.diffs
        );

        // 3. Explicit `--output-path build/generated` directory comparison also catches missing nested empty dir.
        let missing_explicit = run_mock_verify_cache(
            vec!["build/generated".to_string()],
            true,
            true,
            |run, dir| {
                write_out(dir, "build/generated/manifest.txt", b"ok\n")?;
                if run == 2 {
                    fs::create_dir_all(dir.join("build/generated/required-empty-dir"))?;
                }
                Ok(())
            },
        );
        assert!(!missing_explicit.relocatable, "{missing_explicit:?}");
        assert_ne!(missing_explicit.verdict, CacheRelocationVerdict::Relocatable);

        // 4. Both dirB and dirB_clean produce the empty directory (and it is the ONLY FROM-CACHE output) -> Relocatable.
        let matching_empty = run_mock_verify_cache(Vec::new(), true, true, |run, dir| {
            let prov = serde_json::json!({
                "tasks": [
                    {
                        "taskPath": ":jar",
                        "outcome": if run == 1 { "FROM-CACHE" } else { "EXECUTED" },
                        "outputs": ["build/generated"]
                    }
                ]
            });
            write_out(
                dir,
                ".rewind/verify-cache-task-outputs.json",
                serde_json::to_string(&prov)?.as_bytes(),
            )?;
            fs::create_dir_all(dir.join("build/generated/required-empty-dir"))?;
            Ok(())
        });
        assert!(matching_empty.relocatable, "{matching_empty:?}");
        assert_eq!(matching_empty.verdict, CacheRelocationVerdict::Relocatable);
        assert_eq!(matching_empty.compared_outputs, 1);
        assert_eq!(matching_empty.identical_outputs, 1);
    }
}
