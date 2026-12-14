//! Build-cache relocatability verifier and dual-path relocatability audit.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::artifact_diff::{
    diff_artifacts, remediation_for_category, ArtifactDiffKind, ArtifactDiffReport, DiffCategory,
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

/// Configuration for dual-path relocatability auditing without build cache (`audit_relocatability`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditRelocatabilityConfig {
    pub project_dir: PathBuf,
    pub tasks: Vec<String>,
    #[serde(default)]
    pub output_paths: Vec<String>,
    #[serde(default)]
    pub gradle_args: Vec<String>,
    #[serde(default = "default_max_diff_entries")]
    pub max_diff_entries: usize,
    #[serde(default)]
    pub vm_matrix: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub criu_vm: Option<String>,
}

impl Default for AuditRelocatabilityConfig {
    fn default() -> Self {
        Self {
            project_dir: PathBuf::from("."),
            tasks: vec!["build".to_string()],
            output_paths: Vec::new(),
            gradle_args: Vec::new(),
            max_diff_entries: default_max_diff_entries(),
            vm_matrix: false,
            criu_vm: None,
        }
    }
}

/// Result of running the same clean build across two distinct workspace path lengths.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditRelocatabilityReport {
    /// `true` only when `verdict == relocatable`.
    pub relocatable: bool,
    /// `relocatable`, `not_relocatable` (path-dependent output: embedded path, differing
    /// content or missing output) or `inconclusive` (no outputs compared).
    #[serde(default)]
    pub verdict: CacheRelocationVerdict,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict_reason: Option<String>,
    /// Outputs compared between the two workspaces.
    #[serde(default)]
    pub compared_outputs: usize,
    pub embedded_absolute_path: bool,
    pub dir_a: String,
    pub dir_b: String,
    pub exit_code_a: i32,
    pub exit_code_b: i32,
    pub diffs: Vec<OutputArtifactDiff>,
    pub categories: Vec<DiffCategory>,
    pub remediations: Vec<String>,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vm_matrix_report: Option<crate::build_snapshot::VmMatrixRelocatabilityReport>,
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

pub(crate) fn should_skip_copy_entry(root: &Path, path: &Path, is_dir: bool) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    (is_dir
        && matches!(name.as_ref(), "build" | "target")
        && path.parent().is_some_and(|dir| is_project_dir(root, dir)))
        || (is_dir && matches!(name.as_ref(), "node_modules" | ".venv"))
        || (name.starts_with("bazel-") && path.parent() == Some(root))
        || name.as_ref() == ".gradle"
        || name.starts_with(".rewind")
}

fn should_skip_copy_entry_for_mode(
    root: &Path,
    path: &Path,
    is_dir: bool,
    mode: ProjectCopyMode,
) -> bool {
    match mode {
        ProjectCopyMode::CleanBuild => should_skip_copy_entry(root, path, is_dir),
        ProjectCopyMode::PreserveIncrementalState => {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            name.as_ref() == ".git"
                || name.starts_with(".rewind")
                || (!is_dir && name.ends_with(".lock"))
                || (is_dir && matches!(name.as_ref(), "node_modules" | ".venv"))
                || (name.starts_with("bazel-") && path.parent() == Some(root))
        }
    }
}

/// Recursively copy a project directory for isolated build execution.
///
/// Preserves `.git` for git-aware build plugins while skipping project outputs
/// (`build`, `target`), `node_modules`, `.venv`, root `bazel-*` convenience symlinks,
/// `.gradle`, and `.rewind*` entries, and preserves file permissions (including the
/// executable bit on `gradlew`).
pub fn copy_project_for_build(src: &Path, dst: &Path) -> Result<()> {
    copy_project_for_build_excluding(src, dst, &[])
}

/// Like [`copy_project_for_build`], additionally skipping any normalized project-relative
/// paths in `extra_skip_rel_paths` (such as custom `--class-dir` output directories).
pub(crate) fn copy_project_for_build_excluding(
    src: &Path,
    dst: &Path,
    extra_skip_rel_paths: &[PathBuf],
) -> Result<()> {
    copy_project_with_mode(src, dst, ProjectCopyMode::CleanBuild, extra_skip_rel_paths)
}

/// Recursively copy a project directory while preserving `build/`, subproject `build/`,
/// `target/`, and `.gradle/` incremental compilation state.
///
/// Excludes `.git`, `.rewind`, `.rewind-rt`, `node_modules`, `.venv`, root `bazel-*`
/// entries, symlinks escaping the project root, and transient daemon lock files (`*.lock`).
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
            && src_path.strip_prefix(root).is_ok_and(|rel| {
                extra_skip_rel_paths
                    .iter()
                    .any(|skip| !skip.as_os_str().is_empty() && rel == skip.as_path())
            });

        if src_path == dst_root
            || skip_explicit
            || should_skip_copy_entry_for_mode(root, &src_path, file_type.is_dir(), mode)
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
        let target = if target.is_absolute() {
            let depth = src.strip_prefix(root)?.components().count() - 1;
            PathBuf::from("../".repeat(depth)).join(resolved.strip_prefix(root)?)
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
    tok.strip_prefix(':')
        .is_some_and(|rest| !rest.is_empty() && rest.split(':').all(|seg| !seg.is_empty()))
}

/// Parse task paths marked `FROM-CACHE` in Gradle console output.
pub(crate) fn parse_from_cache_tasks(stdout: &str, stderr: &str) -> Vec<String> {
    let mut tasks = BTreeSet::new();
    for line in stdout.lines().chain(stderr.lines()) {
        let cleaned = strip_ansi_escapes(line);
        let trimmed = cleaned.trim();
        let Some(rest) = trimmed.strip_prefix("> Task ") else {
            continue;
        };
        let parts: Vec<&str> = rest.split_whitespace().collect();
        if parts.len() == 2 && parts[1] == "FROM-CACHE" && is_valid_gradle_task_path(parts[0]) {
            tasks.insert(parts[0].to_string());
        }
    }
    tasks.into_iter().collect()
}

/// Parse per-task execution outcomes from `> Task :path [OUTCOME]` console lines.
/// An empty string outcome (`""`) denotes `EXECUTED`.
pub(crate) fn parse_gradle_task_outcomes(stdout: &str, stderr: &str) -> BTreeMap<String, String> {
    let mut outcomes = BTreeMap::new();
    for line in stdout.lines().chain(stderr.lines()) {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("> Task ") {
            let parts: Vec<&str> = rest.split_whitespace().collect();
            if let Some(&task_path) = parts.first() {
                outcomes.insert(task_path.to_string(), parts[1..].join(" "));
            }
        }
    }
    outcomes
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
         }}\n"
    )
}

fn normalize_rel_path(raw: &str) -> String {
    raw.trim()
        .replace('\\', "/")
        .trim_start_matches("./")
        .to_string()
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
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("output path must not be empty");
    }
    let raw_path = Path::new(trimmed);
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
        return Ok(normalize_rel_path(&clean.to_string_lossy()));
    }

    let normalized_slash = trimmed.replace('\\', "/");
    let slash_path = Path::new(&normalized_slash);
    let clean = validate_normal_rel_path(raw, slash_path)?;
    let canon_joined = canonicalize_with_nonexistent_tail(&canon_project.join(&clean))?;
    if !canon_joined.starts_with(&canon_project) || canon_joined == canon_project {
        bail!(
            "output path '{}' resolves outside project_dir '{}'",
            raw,
            project_dir.display()
        );
    }
    Ok(normalize_rel_path(&clean.to_string_lossy()))
}

/// Relativize all explicit `--output-path` values against `project_dir`.
pub fn relativize_output_paths(project_dir: &Path, output_paths: &[String]) -> Result<Vec<String>> {
    output_paths
        .iter()
        .map(|p| relativize_output_path(project_dir, p))
        .collect()
}

fn resolve_strictly_inside_clone(
    clone_dir: &Path,
    canon_clone: &Path,
    rel: &str,
) -> Result<PathBuf> {
    let slash_rel = rel.trim().replace('\\', "/");
    let clean = validate_normal_rel_path(rel, Path::new(&slash_rel))?;
    let canon_target = canonicalize_with_nonexistent_tail(&canon_clone.join(&clean))?;
    if !canon_target.starts_with(canon_clone) || canon_target == canon_clone {
        bail!(
            "output path '{}' resolves outside workspace '{}'",
            rel,
            clone_dir.display()
        );
    }
    Ok(clone_dir.join(&clean))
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
        .any(|c| c == ".git" || c == ".gradle" || c.starts_with(".rewind"))
}

fn scan_build_outputs(root: &Path, out: &mut BTreeSet<String>) -> Result<()> {
    if !root.is_dir() {
        return Ok(());
    }
    for entry in walkdir::WalkDir::new(root).follow_links(false) {
        let entry = entry.with_context(|| format!("failed to walk '{}'", root.display()))?;
        if !entry.file_type().is_file() {
            continue;
        }
        let Ok(rel) = entry.path().strip_prefix(root) else {
            continue;
        };
        if is_build_output_rel_path(rel) {
            out.insert(normalize_rel_path(&rel.to_string_lossy()));
        }
    }
    Ok(())
}

/// Collect relative output paths to compare between two workspaces.
pub(crate) fn collect_output_paths(
    dir_a: &Path,
    dir_b: &Path,
    explicit: &[String],
) -> Result<Vec<String>> {
    let mut paths = BTreeSet::new();
    if !explicit.is_empty() {
        for raw in explicit {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                bail!("output path must not be empty");
            }
            let raw_path = Path::new(trimmed);
            if raw_path.is_absolute() {
                bail!(
                    "explicit output path '{}' must be relative to workspace",
                    raw
                );
            }
            let slash_rel = trimmed.replace('\\', "/");
            let clean = validate_normal_rel_path(raw, Path::new(&slash_rel))?;
            paths.insert(normalize_rel_path(&clean.to_string_lossy()));
        }
    } else {
        scan_build_outputs(dir_a, &mut paths)?;
        scan_build_outputs(dir_b, &mut paths)?;
    }
    Ok(paths.into_iter().collect())
}

impl OutputComparisonSummary {
    fn relocation_counts(&self) -> (usize, usize) {
        let different = self.diffs.iter().filter(|d| !d.identical);
        let timestamps = different
            .clone()
            .filter(|d| {
                d.report
                    .as_ref()
                    .is_some_and(|r| r.kind == ArtifactDiffKind::TimestampOnly)
            })
            .count();
        (different.count() - timestamps, timestamps)
    }
}

/// Compare outputs between `dir_a` and `dir_b` using `artifact_diff::diff_artifacts`.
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
pub(crate) fn compare_build_outputs_with_extra_roots(
    dir_a: &Path,
    dir_b: &Path,
    extra_roots_a: &[&Path],
    extra_roots_b: &[&Path],
    explicit_outputs: &[String],
    max_diff_entries: usize,
) -> Result<OutputComparisonSummary> {
    let rel_paths = collect_output_paths(dir_a, dir_b, explicit_outputs)?;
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

    for rel in rel_paths {
        let path_a = resolve_strictly_inside_clone(dir_a, &canon_a, &rel)?;
        let path_b = resolve_strictly_inside_clone(dir_b, &canon_b, &rel)?;
        match (path_a.exists(), path_b.exists()) {
            (true, true) => {
                let mut report = diff_artifacts(&path_a, &path_b, max_entries)?;
                let identical =
                    report.bytes_identical || report.kind == ArtifactDiffKind::Identical;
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
                    // Each side's own workspace root (and any extra roots like dirA for cached
                    // outputs restored in dirB) embedded in its output (manifests unwrapped,
                    // archives decompressed) is path dependence even when the byte diff hides it.
                    let mut evidence = Vec::new();
                    for root in std::iter::once(dir_a).chain(extra_roots_a.iter().copied()) {
                        for item in workspace_root_evidence(&path_a, root) {
                            if evidence.len() < 6 && !evidence.contains(&item) {
                                evidence.push(item);
                            }
                        }
                    }
                    for root in std::iter::once(dir_b).chain(extra_roots_b.iter().copied()) {
                        for item in workspace_root_evidence(&path_b, root) {
                            if evidence.len() < 6 && !evidence.contains(&item) {
                                evidence.push(item);
                            }
                        }
                    }
                    if !evidence.is_empty() {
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
                            remediation_for_category(DiffCategory::EmbeddedAbsolutePath)
                                .to_string();
                        if !report.remediations.contains(&path_rem) {
                            report.remediations.push(path_rem);
                        }
                        summary.push_str(&format!(
                            "; embeds its workspace path: {}",
                            evidence.join("; ")
                        ));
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
            (true, false) => {
                all_identical = false;
                diffs.push(OutputArtifactDiff {
                    relative_path: rel.clone(),
                    identical: false,
                    status: "missing_in_second".to_string(),
                    report: None,
                    categories: Vec::new(),
                    summary: format!("output '{rel}' produced in first workspace but missing in second"),
                });
            }
            (false, true) => {
                all_identical = false;
                diffs.push(OutputArtifactDiff {
                    relative_path: rel.clone(),
                    identical: false,
                    status: "missing_in_first".to_string(),
                    report: None,
                    categories: Vec::new(),
                    summary: format!("output '{rel}' missing in first workspace but produced in second"),
                });
            }
            (false, false) => {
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

    let mut parsed_user: Vec<(Option<SingletonGradleFlagGroup>, Vec<String>)> = Vec::new();
    let mut i = 0;
    while i < user_args.len() {
        let tok = &user_args[i];
        if locks_cache_semantics
            && matches!(
                tok.as_str(),
                "--build-cache" | "--no-build-cache" | "--rerun-tasks"
            )
        {
            i += 1;
            continue;
        }
        if (tok == "--max-workers" || tok == "--console") && i + 1 < user_args.len() {
            parsed_user.push((
                singleton_flag_group(tok),
                vec![tok.clone(), user_args[i + 1].clone()],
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

    let mut args = tasks.to_vec();
    args.extend(mandatory_flags.iter().cloned());
    if !mandatory_max_workers && last_max_workers.is_none() {
        args.push("--max-workers=2".to_string());
    }
    append_hermetic_gradle_flags(&mut args, user_args);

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

    copy_project_for_build(&cfg.project_dir, &dir_a)?;
    copy_project_for_build(&cfg.project_dir, &dir_b)?;
    copy_project_for_build(&cfg.project_dir, &dir_b_clean)?;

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
        return Ok(VerifyCacheReport {
            relocatable: false,
            verdict: CacheRelocationVerdict::NotRelocatable,
            verdict_reason: Some(format!(
                "the build restored from the relocated cache failed in dirB (exit code {})",
                out_b.exit_code
            )),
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
            remediations: Vec::new(),
            failure_detail,
            summary: format!(
                "Build-cache restore failed in dirB (exit code {}).",
                out_b.exit_code
            ),
        });
    }

    let cmp = compare_build_outputs_with_extra_roots(
        &dir_b,
        &dir_b_clean,
        &[&dir_a],
        &[],
        &explicit_outputs,
        cfg.max_diff_entries,
    )?;
    let (mismatched, timestamps) = cmp.relocation_counts();
    let compared_outputs = cmp.diffs.len();
    let identical_outputs = cmp.diffs.iter().filter(|d| d.identical).count();
    let differing: Vec<OutputArtifactDiff> =
        cmp.diffs.into_iter().filter(|d| !d.identical).collect();
    let is_timestamp_only = |d: &OutputArtifactDiff| {
        d.report
            .as_ref()
            .is_some_and(|r| r.kind == ArtifactDiffKind::TimestampOnly)
    };
    // Outputs absent on one side, or embedding a workspace path, are relocation failures.
    let relocation_breaking: Vec<&str> = differing
        .iter()
        .filter(|d| {
            d.report.is_none() || d.categories.contains(&DiffCategory::EmbeddedAbsolutePath)
        })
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

    let outcomes_a = parse_gradle_task_outcomes(&out_a.stdout, &out_a.stderr);
    let outcomes_b = parse_gradle_task_outcomes(&out_b.stdout, &out_b.stderr);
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
    let partial_cache_miss = from_cache_observed
        && (from_cache_tasks_len < cache_entries_stored
            || cache_entries_after_b > cache_entries_stored);

    let (verdict, verdict_reason, summary) = if !from_cache_observed && cache_entries_stored > 0 {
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
    } else if !from_cache_observed && compared_outputs == 0 && all_b_up_to_date_or_skipped {
        let reason = format!(
            "no FROM-CACHE hit in dirB and 0 outputs compared (all {} task(s) UP-TO-DATE/NO-SOURCE/SKIPPED)",
            outcomes_b.len()
        );
        (
            CacheRelocationVerdict::Inconclusive,
            Some(reason.clone()),
            format!("Build-cache relocatability INCONCLUSIVE: {reason}."),
        )
    } else if !from_cache_observed {
        let reason = "no FROM-CACHE hit in dirB and dirA stored no build-cache entries (build cache disabled, or no cacheable task ran)".to_string();
        (
            CacheRelocationVerdict::Inconclusive,
            Some(reason.clone()),
            format!("Build-cache relocatability INCONCLUSIVE: {reason}; nothing was restored from cache ({checked})."),
        )
    } else if compared_outputs == 0 {
        let reason = "FROM-CACHE hits were observed but no build outputs were discovered to compare (pass --output-path)".to_string();
        (
            CacheRelocationVerdict::Inconclusive,
            Some(reason.clone()),
            format!("Build-cache relocatability INCONCLUSIVE: {reason}."),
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
    } else {
        let ts_note = if timestamps > 0 {
            format!(
                "; {timestamps} output(s) differ only in timestamps: {}",
                non_reproducible_outputs.join(", ")
            )
        } else {
            String::new()
        };
        (
            CacheRelocationVerdict::Relocatable,
            None,
            format!(
                "Build cache is relocatable across distinct workspace paths ({checked}, FROM-CACHE observed{ts_note})."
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
        embedded_absolute_path: cmp.embedded_absolute_path,
        cache_dir: cache_dir.to_string_lossy().into_owned(),
        dir_a: dir_a.to_string_lossy().into_owned(),
        dir_b: dir_b.to_string_lossy().into_owned(),
        dir_b_clean: dir_b_clean.to_string_lossy().into_owned(),
        runs,
        diffs: differing,
        categories: cmp.categories,
        remediations: cmp.remediations,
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

fn report_from_vm_matrix(
    mut matrix: crate::build_snapshot::VmMatrixRelocatabilityReport,
    default_outputs: bool,
) -> AuditRelocatabilityReport {
    // The matrix runner reports raw byte comparisons. Apply the same policy as local audits.
    let original_count = matrix.diffs.len();
    if default_outputs {
        matrix
            .diffs
            .retain(|d| is_build_output_rel_path(Path::new(&d.artifact_path)));
    }
    let timestamps = matrix
        .diffs
        .iter()
        .filter(|d| {
            d.diff_report
                .as_ref()
                .is_some_and(|r| r.kind == ArtifactDiffKind::TimestampOnly)
        })
        .count();
    if original_count != matrix.diffs.len() || timestamps > 0 {
        let failures = matrix.diffs.iter().filter(|d| !d.identical).count() - timestamps;
        let collisions = matrix.case_sensitivity_collisions.len();
        matrix.relocatable = failures == 0 && collisions == 0;
        matrix.summary = format!("VM relocation audit found {failures} differing outputs, {timestamps} timestamp-only differences and {collisions} case collisions.");
        let categories: BTreeSet<_> = matrix
            .diffs
            .iter()
            .filter_map(|d| d.diff_report.as_ref())
            .flat_map(|r| r.categories.iter().copied())
            .collect();
        matrix.categories.retain(|cat| categories.contains(cat));
        matrix.embedded_absolute_path = categories.contains(&DiffCategory::EmbeddedAbsolutePath);
        matrix.remediations = matrix
            .categories
            .iter()
            .map(|&cat| remediation_for_category(cat).to_owned())
            .collect();
        if collisions > 0 {
            matrix
                .remediations
                .push("Resolve case-sensitive path collisions.".to_owned());
        }
    }
    let dir_a = matrix
        .cells
        .first()
        .map(|c| c.workspace_dir.clone())
        .unwrap_or_default();
    let dir_b = matrix
        .cells
        .last()
        .map(|c| c.workspace_dir.clone())
        .unwrap_or_default();
    let exit_code_a = matrix.cells.first().map_or(0, |c| c.exit_code);
    let exit_code_b = matrix.cells.last().map_or(0, |c| c.exit_code);
    let all_diffs: Vec<OutputArtifactDiff> = matrix
        .diffs
        .iter()
        .map(|d| {
            let categories = d
                .diff_report
                .as_ref()
                .map(|r| r.categories.clone())
                .unwrap_or_default();
            let summary = match &d.diff_report {
                Some(r) => format!("{} vs {}: {}", d.cell_a, d.cell_b, r.summary),
                None => format!(
                    "{} vs {}: artifact missing in one cell",
                    d.cell_a, d.cell_b
                ),
            };
            let status = if d.identical {
                "identical".to_string()
            } else if let Some(report) = &d.diff_report {
                report.kind.to_string()
            } else {
                "missing_in_one".to_string()
            };
            OutputArtifactDiff {
                relative_path: d.artifact_path.clone(),
                identical: d.identical,
                status,
                report: d.diff_report.clone(),
                categories,
                summary,
            }
        })
        .collect();
    let compared_outputs = all_diffs.len();
    let diffs: Vec<OutputArtifactDiff> = all_diffs.into_iter().filter(|d| !d.identical).collect();

    AuditRelocatabilityReport {
        relocatable: matrix.relocatable,
        verdict: if matrix.relocatable {
            CacheRelocationVerdict::Relocatable
        } else {
            CacheRelocationVerdict::NotRelocatable
        },
        verdict_reason: None,
        compared_outputs,
        embedded_absolute_path: matrix.embedded_absolute_path,
        dir_a,
        dir_b,
        exit_code_a,
        exit_code_b,
        diffs,
        categories: matrix.categories.clone(),
        remediations: matrix.remediations.clone(),
        summary: matrix.summary.clone(),
        vm_matrix_report: Some(matrix),
    }
}

/// Audit build output relocatability across two distinct path lengths (or across the
/// cross-OS VM matrix when `cfg.vm_matrix == true`) using the real `gradlew`.
pub fn audit_relocatability(cfg: &AuditRelocatabilityConfig) -> Result<AuditRelocatabilityReport> {
    if cfg.vm_matrix {
        validate_tasks(&cfg.tasks)?;
        if !cfg.project_dir.is_dir() {
            bail!(
                "project_dir '{}' is not a directory",
                cfg.project_dir.display()
            );
        }
        let explicit_outputs = relativize_output_paths(&cfg.project_dir, &cfg.output_paths)?;
        let matrix = crate::build_snapshot::audit_relocatability_vm_matrix(
            &cfg.project_dir,
            &cfg.tasks,
            &explicit_outputs,
            &cfg.gradle_args,
            &[],
            cfg.criu_vm.as_deref(),
            &crate::jdk_toolchain::default_toolchains_root(),
            cfg.max_diff_entries,
        )?;
        return Ok(report_from_vm_matrix(matrix, explicit_outputs.is_empty()));
    }
    audit_relocatability_with_runner(cfg, run_gradlew_command)
}

/// Audit build output relocatability across `a` vs `b-relocatability-longer-path`
/// (or across the VM matrix when `cfg.vm_matrix == true`) using a runner.
pub fn audit_relocatability_with_runner<F>(
    cfg: &AuditRelocatabilityConfig,
    mut runner: F,
) -> Result<AuditRelocatabilityReport>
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

    if cfg.vm_matrix {
        let matrix = crate::build_snapshot::audit_relocatability_vm_matrix_with_runner(
            &cfg.project_dir,
            &cfg.tasks,
            &explicit_outputs,
            &cfg.gradle_args,
            &[],
            cfg.max_diff_entries,
            |_cell, inv| runner(inv),
        )?;
        return Ok(report_from_vm_matrix(matrix, explicit_outputs.is_empty()));
    }

    let temp = TempDirGuard::new("audit-reloc")?;
    let dir_a = temp.path().join("a");
    let dir_b = temp.path().join("b-relocatability-longer-path");

    copy_project_for_build(&cfg.project_dir, &dir_a)?;
    copy_project_for_build(&cfg.project_dir, &dir_b)?;

    let args = assemble_gradle_args(
        &cfg.tasks,
        &[
            "--no-build-cache".to_string(),
            "--rerun-tasks".to_string(),
        ],
        &cfg.gradle_args,
    );

    let out_a = runner(&GradleInvocation {
        work_dir: dir_a.clone(),
        args: args.clone(),
    })?;
    if out_a.exit_code != 0 {
        bail!(
            "audit build in '{}' failed with exit code {}: {}",
            dir_a.display(),
            out_a.exit_code,
            excerpt(&out_a.stdout, &out_a.stderr)
        );
    }

    let out_b = runner(&GradleInvocation {
        work_dir: dir_b.clone(),
        args,
    })?;
    if out_b.exit_code != 0 {
        bail!(
            "audit build in '{}' failed with exit code {}: {}",
            dir_b.display(),
            out_b.exit_code,
            excerpt(&out_b.stdout, &out_b.stderr)
        );
    }

    let cmp = compare_build_outputs(&dir_a, &dir_b, &explicit_outputs, cfg.max_diff_entries)?;
    let (mismatched, timestamps) = cmp.relocation_counts();
    let compared_outputs = cmp.diffs.len();
    let differing: Vec<OutputArtifactDiff> =
        cmp.diffs.into_iter().filter(|d| !d.identical).collect();
    let (verdict, verdict_reason, summary) = if compared_outputs == 0 {
        let searched = if explicit_outputs.is_empty() {
            format!(
                "searched every `build/` directory under '{}' and '{}'",
                dir_a.display(),
                dir_b.display()
            )
        } else {
            format!("--output-path {}", explicit_outputs.join(", "))
        };
        let reason = format!("no build outputs were found to compare ({searched})");
        (
            CacheRelocationVerdict::Inconclusive,
            Some(reason.clone()),
            format!("Dual-path relocatability audit INCONCLUSIVE: {reason}; pass --output-path or a task that produces outputs."),
        )
    } else if mismatched > 0 {
        let names: Vec<&str> = differing
            .iter()
            .filter(|d| {
                !d.report
                    .as_ref()
                    .is_some_and(|r| r.kind == ArtifactDiffKind::TimestampOnly)
            })
            .map(|d| d.relative_path.as_str())
            .collect();
        let has_missing_output = differing.iter().any(|d| d.report.is_none());
        let is_path_dependent = cmp.embedded_absolute_path || has_missing_output;
        if is_path_dependent {
            let reason = format!(
                "{mismatched} output(s) depend on the workspace path (embedded_absolute_path={}): {}",
                cmp.embedded_absolute_path,
                names.join(", ")
            );
            (
                CacheRelocationVerdict::NotRelocatable,
                Some(reason.clone()),
                format!("Dual-path relocatability audit found {mismatched} path-dependent output(s) out of {compared_outputs}: {reason}."),
            )
        } else {
            let ts_note = if timestamps > 0 {
                format!("; {timestamps} additional output(s) differ only in timestamps")
            } else {
                String::new()
            };
            let reason = format!(
                "{mismatched} output(s) differ due to non-deterministic content rather than workspace path dependence (embedded_absolute_path=false{ts_note}): {}",
                names.join(", ")
            );
            (
                CacheRelocationVerdict::NotReproducible,
                Some(reason.clone()),
                format!("Dual-path relocatability audit found {mismatched} non-deterministic output(s) out of {compared_outputs} (no embedded workspace path): {reason}."),
            )
        }
    } else {
        (
            CacheRelocationVerdict::Relocatable,
            None,
            format!(
                "Dual-path relocatability audit passed ({compared_outputs} output(s) checked, {timestamps} timestamp-only)."
            ),
        )
    };

    Ok(AuditRelocatabilityReport {
        relocatable: verdict == CacheRelocationVerdict::Relocatable,
        verdict,
        verdict_reason,
        compared_outputs,
        embedded_absolute_path: cmp.embedded_absolute_path,
        dir_a: dir_a.to_string_lossy().into_owned(),
        dir_b: dir_b.to_string_lossy().into_owned(),
        exit_code_a: out_a.exit_code,
        exit_code_b: out_b.exit_code,
        diffs: differing,
        categories: cmp.categories,
        remediations: cmp.remediations,
        summary,
        vm_matrix_report: None,
    })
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

    fn audit_cfg(proj: &Path) -> AuditRelocatabilityConfig {
        AuditRelocatabilityConfig {
            project_dir: proj.to_path_buf(),
            ..Default::default()
        }
    }

    #[test]
    fn audit_relocatability_zero_outputs_is_inconclusive() {
        let proj = tempfile::tempdir().unwrap();
        create_sample_project(proj.path());
        let report = audit_relocatability_with_runner(&audit_cfg(proj.path()), |_| {
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "BUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert!(!report.relocatable);
        assert_eq!(report.verdict, CacheRelocationVerdict::Inconclusive);
        assert_eq!(report.compared_outputs, 0);
        assert!(report.summary.contains("INCONCLUSIVE"));
        assert!(report.summary.contains("no build outputs were found to compare"));
        assert!(report.summary.contains("b-relocatability-longer-path"));
    }

    #[test]
    fn audit_relocatability_failing_build_is_an_error_not_a_pass() {
        let proj = tempfile::tempdir().unwrap();
        create_sample_project(proj.path());
        let mut call = 0;
        let err = audit_relocatability_with_runner(&audit_cfg(proj.path()), |inv| {
            call += 1;
            write_out(&inv.work_dir, "build/libs/app.txt", b"x")?;
            Ok(GradleInvocationOutput {
                exit_code: if call == 2 { 1 } else { 0 },
                stdout: "BUILD FAILED\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap_err();
        assert!(err.to_string().contains("failed with exit code 1"), "{err}");
    }

    #[test]
    fn audit_relocatability_separates_path_dependent_from_timestamp_only() {
        let proj = tempfile::tempdir().unwrap();
        create_sample_project(proj.path());
        let mut call = 0u16;
        let report = audit_relocatability_with_runner(&audit_cfg(proj.path()), |inv| {
            call += 1;
            write_out(
                &inv.work_dir,
                "build/libs/plain.jar",
                &build_test_stored_zip(&[("x", b"x", 0, call, 33)]),
            )?;
            Ok(GradleInvocationOutput::default())
        })
        .unwrap();
        assert_eq!(report.verdict, CacheRelocationVerdict::Relocatable);
        assert!(report.relocatable);

        let report = audit_relocatability_with_runner(&audit_cfg(proj.path()), |inv| {
            let payload = format!("workspace={}\n", inv.work_dir.display());
            write_out(&inv.work_dir, "build/generated/meta.txt", payload.as_bytes())?;
            Ok(GradleInvocationOutput::default())
        })
        .unwrap();
        assert_eq!(report.verdict, CacheRelocationVerdict::NotRelocatable);
        assert!(report.verdict_reason.unwrap().contains("build/generated/meta.txt"));
    }

    #[test]
    fn audit_relocatability_finds_workspace_path_in_wrapped_jar_manifest() {
        let proj = tempfile::tempdir().unwrap();
        create_sample_project(proj.path());
        let mut call = 0u16;
        let report = audit_relocatability_with_runner(&audit_cfg(proj.path()), |inv| {
            call += 1;
            // `java.util.jar.Manifest` wraps at 72 bytes with "\r\n " continuations.
            let line = format!("Build-Dir: {}", inv.work_dir.display());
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
            wrapped.push_str(&format!("\r\nBuild-Time: 2026-12-13T0{call}:00:00Z\r\n"));
            write_out(
                &inv.work_dir,
                "build/libs/app.jar",
                &build_test_stored_zip(&[("META-INF/MANIFEST.MF", wrapped.as_bytes(), 0, 0, 33)]),
            )?;
            Ok(GradleInvocationOutput::default())
        })
        .unwrap();
        assert_eq!(report.verdict, CacheRelocationVerdict::NotRelocatable);
        assert!(report.embedded_absolute_path);
        let diff = report
            .diffs
            .iter()
            .find(|d| d.relative_path.ends_with("app.jar"))
            .expect("app.jar compared");
        assert!(diff.categories.contains(&DiffCategory::EmbeddedAbsolutePath));
        assert!(
            diff.summary.contains("embeds its workspace path")
                && diff.summary.contains("META-INF/MANIFEST.MF: Build-Dir: "),
            "{}",
            diff.summary
        );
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

    #[test]
    fn audit_relocatability_detects_path_length_leak_and_passes_when_clean() {
        let proj = tempfile::tempdir().unwrap();
        create_sample_project(proj.path());

        let cfg = AuditRelocatabilityConfig {
            project_dir: proj.path().to_path_buf(),
            tasks: vec!["build".to_string()],
            output_paths: Vec::new(),
            gradle_args: Vec::new(),
            max_diff_entries: 32,
            ..Default::default()
        };

        let bad_report = audit_relocatability_with_runner(&cfg, |inv| {
            assert!(inv.args.contains(&"--no-build-cache".to_string()));
            assert!(inv.args.contains(&"--rerun-tasks".to_string()));
            assert!(inv.args.contains(&"--no-daemon".to_string()));
            assert!(inv.args.contains(&"--max-workers=2".to_string()));

            let out = inv.work_dir.join("build/info.properties");
            fs::create_dir_all(out.parent().unwrap())?;
            fs::write(&out, format!("root={}\n", inv.work_dir.display()))?;
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "OK\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();

        assert!(!bad_report.relocatable);
        assert!(bad_report.embedded_absolute_path);
        assert!(bad_report.dir_b.ends_with("b-relocatability-longer-path"));
        assert!(bad_report.dir_a.ends_with("/a") || bad_report.dir_a.ends_with("\\a"));

        let good_report = audit_relocatability_with_runner(&cfg, |inv| {
            let out = inv.work_dir.join("build/info.properties");
            fs::create_dir_all(out.parent().unwrap())?;
            fs::write(&out, "root=.\n")?;
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "OK\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();

        assert!(good_report.relocatable);
        assert!(!good_report.embedded_absolute_path);
        assert!(good_report.vm_matrix_report.is_none());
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
    fn audit_relocatability_vm_matrix_catches_permissions_timestamp_and_path_leaks() {
        let proj = tempfile::tempdir().unwrap();
        create_sample_project(proj.path());

        let legacy_json = r#"{"projectDir": "/tmp/proj", "tasks": ["build"]}"#;
        let legacy: AuditRelocatabilityConfig = serde_json::from_str(legacy_json).unwrap();
        assert!(!legacy.vm_matrix);
        assert_eq!(legacy.criu_vm, None);

        let cfg = AuditRelocatabilityConfig {
            project_dir: proj.path().to_path_buf(),
            tasks: vec!["build".to_string()],
            output_paths: vec![
                "build/libs/app.jar".to_string(),
                "build/generated/info.properties".to_string(),
            ],
            gradle_args: Vec::new(),
            max_diff_entries: 64,
            vm_matrix: true,
            criu_vm: Some("rewind-criu".to_string()),
        };

        let report = audit_relocatability_with_runner(&cfg, |inv| {
            fs::create_dir_all(inv.work_dir.join("build/libs"))?;
            fs::create_dir_all(inv.work_dir.join("build/generated"))?;
            let ws = inv.work_dir.to_string_lossy();
            let (ext_attr, dos_time) = if ws.contains("b-relocatability-longer-path") {
                (0o100775 << 16, 0x0000)
            } else if ws.contains("linux-ext4") {
                (0o100755 << 16, 0x0800)
            } else {
                (0o100755 << 16, 0x0000)
            };
            let jar = build_test_stored_zip(&[(
                "bin/run.sh",
                b"echo ok\n",
                ext_attr,
                dos_time,
                0x5821,
            )]);
            fs::write(inv.work_dir.join("build/libs/app.jar"), jar)?;
            fs::write(
                inv.work_dir.join("build/generated/info.properties"),
                format!("root={}\n", inv.work_dir.display()),
            )?;
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "BUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();

        assert!(!report.relocatable);
        assert!(report.embedded_absolute_path);
        assert!(report.categories.contains(&DiffCategory::Permissions));
        assert!(report.categories.contains(&DiffCategory::Timestamp));
        assert!(report
            .categories
            .contains(&DiffCategory::EmbeddedAbsolutePath));
        assert!(!report.remediations.is_empty());

        let matrix = report
            .vm_matrix_report
            .as_ref()
            .expect("expected vm_matrix_report");
        assert_eq!(matrix.cells.len(), 3);
        assert_eq!(report.summary, matrix.summary);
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
        let report = report_from_vm_matrix(
            crate::build_snapshot::VmMatrixRelocatabilityReport {
                relocatable: false,
                embedded_absolute_path: false,
                case_sensitivity_collisions: vec![],
                cells: vec![],
                diffs: vec![crate::build_snapshot::MatrixArtifactPairDiff {
                    cell_a: "a".into(),
                    cell_b: "b".into(),
                    artifact_path: "build/a.jar".into(),
                    identical: false,
                    diff_report: cmp.diffs[0].report.clone(),
                }],
                categories: cmp.categories,
                remediations: cmp.remediations,
                summary: String::new(),
            },
            true,
        );
        assert!(report.relocatable);
        assert_eq!(report.diffs[0].status, "timestamp_only");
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

        let mut audit_dirs: Vec<PathBuf> = Vec::new();
        let audit_report = audit_relocatability_with_runner(&audit_cfg(proj.path()), |inv| {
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
            audit_dirs.push(inv.work_dir.clone());
            write_out(&inv.work_dir, "build/libs/app.jar", valid_empty_zip)?;
            Ok(GradleInvocationOutput::default())
        })
        .unwrap();

        assert!(audit_report.relocatable);
        assert_eq!(
            audit_dirs,
            vec![
                PathBuf::from(&audit_report.dir_a),
                PathBuf::from(&audit_report.dir_b),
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

        let mut seen_audit_args = Vec::new();
        let audit_report = audit_relocatability_with_runner(&audit_cfg(proj.path()), |inv| {
            seen_audit_args.push(inv.args.clone());
            write_out(&inv.work_dir, "build/libs/app.jar", valid_empty_zip)?;
            Ok(GradleInvocationOutput::default())
        })
        .unwrap();
        assert!(audit_report.relocatable);
        assert_eq!(seen_audit_args.len(), 2);
        for args in &seen_audit_args {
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
    fn audit_relocatability_omits_identical_diffs_and_uses_accurate_reasons() {
        let proj = tempfile::tempdir().unwrap();
        create_sample_project(proj.path());

        let mut call = 0usize;
        let report = audit_relocatability_with_runner(&audit_cfg(proj.path()), |inv| {
            call += 1;
            write_out(&inv.work_dir, "build/libs/same.txt", b"identical\n")?;
            write_out(
                &inv.work_dir,
                "build/libs/nondet.txt",
                format!("random={call}\n").as_bytes(),
            )?;
            Ok(GradleInvocationOutput::default())
        })
        .unwrap();

        assert!(!report.relocatable);
        assert_eq!(report.verdict, CacheRelocationVerdict::NotReproducible);
        assert_eq!(report.compared_outputs, 2);
        assert_eq!(report.diffs.len(), 1);
        assert_eq!(report.diffs[0].relative_path, "build/libs/nondet.txt");
        assert!(!report.diffs[0].identical);
        let reason = report.verdict_reason.as_deref().unwrap();
        assert!(
            reason.contains("differ due to non-deterministic content rather than workspace path dependence"),
            "{reason}"
        );
        assert!(!reason.contains("timestamps"), "{reason}");

        // When an additional TimestampOnly diff exists alongside content nondeterminism, report it.
        let mut call2 = 0u16;
        let report_with_ts = audit_relocatability_with_runner(&audit_cfg(proj.path()), |inv| {
            call2 += 1;
            write_out(&inv.work_dir, "build/libs/same.txt", b"identical\n")?;
            write_out(
                &inv.work_dir,
                "build/libs/nondet.txt",
                format!("random={call2}\n").as_bytes(),
            )?;
            write_out(
                &inv.work_dir,
                "build/libs/ts.jar",
                &build_test_stored_zip(&[("x", b"x", 0, call2, 33)]),
            )?;
            Ok(GradleInvocationOutput::default())
        })
        .unwrap();
        assert_eq!(report_with_ts.verdict, CacheRelocationVerdict::NotReproducible);
        assert_eq!(report_with_ts.compared_outputs, 3);
        assert_eq!(report_with_ts.diffs.len(), 2);
        let ts_reason = report_with_ts.verdict_reason.as_deref().unwrap();
        assert!(
            ts_reason.contains("1 additional output(s) differ only in timestamps"),
            "{ts_reason}"
        );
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

        // Add subproject build/, .rewind-rt/, gradle.lockfile, and daemon *.lock files.
        fs::create_dir_all(src.path().join("sub/build/classes/java/main")).unwrap();
        fs::write(src.path().join("sub/build.gradle.kts"), "// sub\n").unwrap();
        fs::write(src.path().join("sub/build/classes/java/main/Sub.class"), b"sub").unwrap();
        fs::create_dir_all(src.path().join(".rewind-rt/runs")).unwrap();
        fs::write(src.path().join(".rewind-rt/runs/run.json"), "{}").unwrap();
        fs::write(src.path().join("gradle.lockfile"), "dep=1\n").unwrap();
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

        // Incremental state preserved.
        assert!(dst.path().join("build/stale/old.jar").is_file());
        assert!(dst
            .path()
            .join("sub/build/classes/java/main/Sub.class")
            .is_file());
        assert!(dst.path().join("target/debug/bin").is_file());
        assert!(dst.path().join(".gradle/8.0/executionHistory.bin").is_file());
        assert!(dst.path().join("gradle.lockfile").is_file());

        // Excluded entries.
        assert!(!dst.path().join(".git").exists());
        assert!(!dst.path().join(".rewind").exists());
        assert!(!dst.path().join(".rewind-rt").exists());
        assert!(!dst.path().join(".gradle/8.0/fileHashes.lock").exists());
        assert!(dst.path().join(".gradle/8.0/lock").is_file());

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
> Task :jar extra FROM-CACHE\n\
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
}
