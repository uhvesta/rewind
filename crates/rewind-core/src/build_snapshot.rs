//! CoW workspace/build-dir prefix snapshot engine, opt-in VM allowlist &
//! network-isolated `--vm-offline` execution, and BuildFS-style syscall trace auditing.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::bisect_tasks::TaskOrderEval;
use crate::gradle::{build_error_excerpt, hash_output_files, resolve_gradlew};
use crate::jdk_toolchain::JdkArch;
use crate::snapshot::{
    build_vm_bridge_command, select_linux_jdk_for_vm, select_macos_vm_runtime_from_probe,
    CapabilityProber, CapabilitySnapshot, HostCapabilityProber, MacosVmRuntime,
    SnapshotCommandSpec, SnapshotMode, SnapshotRunConfig, DEFAULT_CRIU_VM_NAME,
    DEFAULT_VM_TOOLCHAINS_ROOT, DEFAULT_VM_WORKSPACE,
};
use crate::verify_cache::{GradleInvocationOutput, TempDirGuard};

// ---------------------------------------------------------------------------
// 1. CoW Workspace / Build-Dir Prefix Snapshot Engine
// ---------------------------------------------------------------------------

/// Copy-on-Write directory cloning strategy actually used by [`clone_dir_cow`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CowBuildStrategy {
    ApfsClonefile,
    LinuxReflink,
    StandardCopy,
}

impl CowBuildStrategy {
    /// Canonical `snake_case` name for this CoW directory clone strategy.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ApfsClonefile => "apfs_clonefile",
            Self::LinuxReflink => "linux_reflink",
            Self::StandardCopy => "standard_copy",
        }
    }
}

impl fmt::Display for CowBuildStrategy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Outcome of cloning a build or `.gradle` directory via [`clone_dir_cow`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CowCloneOutcome {
    pub strategy: CowBuildStrategy,
    pub duration_ms: u64,
}

fn remove_existing_path(dst: &Path) -> Result<()> {
    let Ok(meta) = fs::symlink_metadata(dst) else {
        return Ok(());
    };
    if meta.is_dir() && !meta.file_type().is_symlink() {
        fs::remove_dir_all(dst)
            .with_context(|| format!("failed to remove existing directory '{}'", dst.display()))?;
    } else {
        fs::remove_file(dst)
            .with_context(|| format!("failed to remove existing path '{}'", dst.display()))?;
    }
    Ok(())
}

fn ensure_existing_restore_destination_is_real_dir(dst: &Path) -> Result<()> {
    match fs::symlink_metadata(dst) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                bail!("refusing snapshot restore through symlink '{}'", dst.display());
            }
            if !meta.is_dir() {
                bail!(
                    "snapshot restore destination '{}' exists and is not a directory",
                    dst.display()
                );
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| {
            format!("failed to inspect snapshot destination '{}'", dst.display())
        }),
    }
}

fn remove_existing_restore_dir(dst: &Path) -> Result<()> {
    ensure_existing_restore_destination_is_real_dir(dst)?;
    let Ok(meta) = fs::symlink_metadata(dst) else {
        return Ok(());
    };
    if meta.is_dir() && !meta.file_type().is_symlink() {
        fs::remove_dir_all(dst)
            .with_context(|| format!("failed to remove existing directory '{}'", dst.display()))?;
    }
    Ok(())
}

fn copy_dir_recursive_fallback(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)
        .with_context(|| format!("failed to create directory '{}'", dst.display()))?;
    let mut entries: Vec<fs::DirEntry> = fs::read_dir(src)
        .with_context(|| format!("failed to read directory '{}'", src.display()))?
        .collect::<std::io::Result<Vec<_>>>()
        .with_context(|| format!("failed to iterate directory '{}'", src.display()))?;
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        let ftype = entry
            .file_type()
            .with_context(|| format!("failed to stat '{}'", src_path.display()))?;
        if ftype.is_dir() {
            copy_dir_recursive_fallback(&src_path, &dst_path)?;
        } else if ftype.is_symlink() {
            let target = fs::read_link(&src_path)
                .with_context(|| format!("failed to read symlink '{}'", src_path.display()))?;
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&target, &dst_path).with_context(|| {
                    format!(
                        "failed to create symlink '{}' -> '{}'",
                        dst_path.display(),
                        target.display()
                    )
                })?;
            }
            #[cfg(not(unix))]
            {
                if src_path.is_dir() {
                    copy_dir_recursive_fallback(&src_path, &dst_path)?;
                } else if src_path.is_file() {
                    fs::copy(&src_path, &dst_path)?;
                }
            }
        } else if ftype.is_file() {
            fs::copy(&src_path, &dst_path).with_context(|| {
                format!(
                    "failed to copy '{}' to '{}'",
                    src_path.display(),
                    dst_path.display()
                )
            })?;
            if let Ok(meta) = fs::metadata(&src_path) {
                let _ = fs::set_permissions(&dst_path, meta.permissions());
            }
        }
    }
    Ok(())
}

/// Clone directory `src` to `dst` using Copy-on-Write (`cp -c -R` on macOS APFS,
/// `cp --reflink=auto -R` on Linux) with an automatic `cp -R` / recursive copy
/// fallback so non-CoW filesystems never fail.
pub fn clone_dir_cow(src: &Path, dst: &Path) -> Result<CowCloneOutcome> {
    let (src_clean, dst_clean) = crate::bisect_tasks::validate_and_resolve_cow_clone_paths(src, dst)?;
    clone_dir_cow_resolved(&src_clean, &dst_clean)
}

fn clone_dir_cow_within_root(
    src: &Path,
    project_root: &Path,
    rel_dst: &Path,
) -> Result<CowCloneOutcome> {
    let (src_clean, dst_clean) = crate::bisect_tasks::validate_and_resolve_cow_snapshot_store_paths(
        src,
        project_root,
        rel_dst,
    )?;
    clone_dir_cow_resolved(&src_clean, &dst_clean)
}

fn clone_dir_cow_resolved(src_clean: &Path, dst_clean: &Path) -> Result<CowCloneOutcome> {
    let started = Instant::now();
    remove_existing_path(dst_clean)?;
    if let Some(parent) = dst_clean.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).with_context(|| {
                format!("failed to create parent directory '{}'", parent.display())
            })?;
        }
    }

    let mut strategy = CowBuildStrategy::StandardCopy;
    let mut cloned = false;

    if cfg!(target_os = "macos") {
        if let Ok(status) = Command::new("cp")
            .args(["-c", "-R"])
            .arg(src_clean)
            .arg(dst_clean)
            .status()
        {
            if status.success() {
                strategy = CowBuildStrategy::ApfsClonefile;
                cloned = true;
            }
        }
        if !cloned {
            let _ = remove_existing_path(dst_clean);
        }
    } else if cfg!(target_os = "linux") {
        if let Ok(status) = Command::new("cp")
            .args(["--reflink=auto", "-R"])
            .arg(src_clean)
            .arg(dst_clean)
            .status()
        {
            if status.success() {
                strategy = CowBuildStrategy::LinuxReflink;
                cloned = true;
            }
        }
        if !cloned {
            let _ = remove_existing_path(dst_clean);
        }
    }

    if !cloned {
        let cp_ok = Command::new("cp")
            .arg("-R")
            .arg(src_clean)
            .arg(dst_clean)
            .status()
            .is_ok_and(|s| s.success());
        if !cp_ok {
            let _ = remove_existing_path(dst_clean);
            copy_dir_recursive_fallback(src_clean, dst_clean)?;
        }
        strategy = CowBuildStrategy::StandardCopy;
    }

    Ok(CowCloneOutcome {
        strategy,
        duration_ms: started.elapsed().as_millis() as u64,
    })
}

/// Captured state of a requested `output_files` path outside `build/` / `.gradle/`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ExtraOutputSnapshot {
    File(PathBuf),
    Dir(PathBuf),
    Symlink(PathBuf),
    Absent,
}

/// State of the project's root `build/` directory at prefix snapshot capture time.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RootBuildSnapshotState {
    /// Root `build/` existed (and was not protected) and was cloned into `build_snapshot_dir`.
    #[default]
    Present,
    /// Root `build/` did not exist at capture time; restore must remove any existing root `build/`.
    Absent,
    /// Root `build/` was excluded (e.g., protected nested Gradle project, symlink, or non-directory);
    /// restore must leave it untouched.
    Excluded,
}

/// Captured CoW snapshot of `build/` (and optional `.gradle/` plus subproject
/// `*/build/` directories) after executing a prefix of Gradle tasks.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BuildPrefixSnapshot {
    pub prefix_tasks: Vec<String>,
    pub build_snapshot_dir: PathBuf,
    #[serde(default)]
    pub root_build_state: RootBuildSnapshotState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gradle_snapshot_dir: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub subproject_build_snapshots: BTreeMap<String, PathBuf>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra_output_snapshots: BTreeMap<String, ExtraOutputSnapshot>,
    pub created_duration_ms: u64,
}

fn normalize_and_validate_snapshot_rel_path(rel: &Path) -> Result<String> {
    let mut parts: Vec<&str> = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(part) => {
                let s = part.to_str().ok_or_else(|| {
                    anyhow!(
                        "subproject snapshot path '{}' contains non-UTF-8 component",
                        rel.display()
                    )
                })?;
                if s.is_empty() || s == "." || s == ".." || s.contains(['/', '\\', '\0']) {
                    bail!(
                        "invalid subproject snapshot path component '{}' in '{}'",
                        s,
                        rel.display()
                    );
                }
                parts.push(s);
            }
            _ => {
                bail!(
                    "subproject snapshot path '{}' must contain only normal relative components",
                    rel.display()
                );
            }
        }
    }
    if parts.is_empty() {
        bail!("subproject snapshot relative path cannot be empty");
    }
    if parts.len() < 2 || parts.last() != Some(&"build") {
        bail!(
            "subproject snapshot relative path '{}' must end in 'build' under a subproject",
            rel.display()
        );
    }
    if parts[..parts.len() - 1]
        .iter()
        .any(|seg| crate::bisect_tasks::is_skipped_build_traversal_dir(std::ffi::OsStr::new(seg)))
    {
        bail!(
            "subproject snapshot relative path '{}' traverses a protected directory",
            rel.display()
        );
    }
    Ok(parts.join("/"))
}

fn validate_snapshot_rel_key(key: &str) -> Result<PathBuf> {
    if key.is_empty()
        || key.starts_with('/')
        || key.ends_with('/')
        || key.contains('\\')
        || key.contains('\0')
    {
        bail!("invalid snapshot relative key '{}'", key);
    }
    let mut rel_path = PathBuf::new();
    for seg in key.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." || seg.contains(['/', '\\', '\0']) {
            bail!("invalid snapshot relative key segment '{}' in '{}'", seg, key);
        }
        rel_path.push(seg);
    }
    let normalized = normalize_and_validate_snapshot_rel_path(&rel_path)?;
    if normalized != key {
        bail!(
            "non-canonical snapshot relative key '{}' (normalized '{}')",
            key,
            normalized
        );
    }
    Ok(rel_path)
}

fn collect_subproject_build_dirs(
    root: &Path,
    dir: &Path,
    seen: &mut BTreeSet<String>,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<()> {
    let entries = fs::read_dir(dir).with_context(|| {
        format!(
            "failed to read directory '{}' while discovering subproject build dirs",
            dir.display()
        )
    })?;
    let can_clean_build_here = crate::bisect_tasks::can_clean_gradle_build_dir(dir, dir == root);
    for entry_res in entries {
        let entry = entry_res.with_context(|| {
            format!("failed to read directory entry in '{}'", dir.display())
        })?;
        let ft = entry.file_type().with_context(|| {
            format!(
                "failed to inspect file type of '{}'",
                entry.path().display()
            )
        })?;
        if ft.is_symlink() || !ft.is_dir() {
            continue;
        }
        let name = entry.file_name();
        if crate::bisect_tasks::is_skipped_build_traversal_dir(&name) {
            continue;
        }
        let path = entry.path();
        if name == std::ffi::OsStr::new("build") {
            if dir == root {
                if crate::bisect_tasks::try_is_protected_build_dir(&path)? {
                    collect_subproject_build_dirs(root, &path, seen, out)?;
                }
                continue;
            }
            if can_clean_build_here && !crate::bisect_tasks::try_is_protected_build_dir(&path)? {
                let rel = path.strip_prefix(root).with_context(|| {
                    format!(
                        "subproject build dir '{}' is outside root '{}'",
                        path.display(),
                        root.display()
                    )
                })?;
                let rel_unix = normalize_and_validate_snapshot_rel_path(rel)?;
                if !seen.insert(rel_unix.clone()) {
                    bail!("duplicate normalized subproject build path '{}'", rel_unix);
                }
                out.push((rel_unix, path));
                continue;
            }
            collect_subproject_build_dirs(root, &path, seen, out)?;
            continue;
        }
        collect_subproject_build_dirs(root, &path, seen, out)?;
    }
    Ok(())
}

fn discover_subproject_build_dirs(project_dir: &Path) -> Result<Vec<(String, PathBuf)>> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    collect_subproject_build_dirs(project_dir, project_dir, &mut seen, &mut out)?;
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct SnapshotCacheContext {
    project_dir: Option<PathBuf>,
    project_input_fingerprint: Option<[u8; 32]>,
    tracked_extra_outputs: BTreeSet<String>,
    gradle_args: Vec<String>,
    snapshot_mode: Option<SnapshotMode>,
    criu_vm: Option<String>,
    turbo_prefix_until_step: Option<u64>,
    jdk_vendor: Option<String>,
    jdk_version: Option<u16>,
    env_digest: [u8; 32],
}

fn normalize_snapshot_project_dir(project_dir: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(project_dir) {
        return canon;
    }
    if project_dir.is_absolute() {
        return lexically_normalize(project_dir);
    }
    if let Ok(cwd) = std::env::current_dir() {
        return lexically_normalize(&cwd.join(project_dir));
    }
    lexically_normalize(project_dir)
}

fn normalize_extra_output_rel_key(raw: &str) -> Result<String> {
    if raw.is_empty() {
        bail!("output_files entry must not be empty");
    }
    let replaced = if cfg!(windows) {
        std::borrow::Cow::Owned(raw.replace('\\', "/"))
    } else {
        std::borrow::Cow::Borrowed(raw)
    };
    let raw_path = Path::new(replaced.as_ref());
    if raw_path.is_absolute() {
        bail!("output_files entry '{raw}' must be relative to the project directory");
    }
    let mut parts: Vec<&str> = Vec::new();
    for comp in raw_path.components() {
        match comp {
            Component::Normal(part) => {
                let s = part.to_str().ok_or_else(|| {
                    anyhow!("output_files entry '{raw}' contains non-UTF-8 path component")
                })?;
                let has_invalid_sep = if cfg!(windows) {
                    s.contains(['/', '\\', '\0'])
                } else {
                    s.contains(['/', '\0'])
                };
                if s.is_empty() || s == "." || s == ".." || has_invalid_sep {
                    bail!("invalid output_files component '{s}' in '{raw}'");
                }
                parts.push(s);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("output_files entry '{raw}' must stay within the project directory");
            }
        }
    }
    if parts.is_empty() {
        bail!("output_files entry '{raw}' must not resolve to the project root");
    }
    if matches!(
        parts[0],
        ".git" | ".rewind" | ".rewind-rt"
    ) {
        bail!("output_files entry '{raw}' cannot target internal metadata directory '{}'", parts[0]);
    }
    Ok(parts.join("/"))
}

fn validate_extra_output_path_in_root(
    root_canon: &Path,
    rel_key: &str,
    allow_leaf_symlink: bool,
) -> Result<PathBuf> {
    let clean_rel = normalize_extra_output_rel_key(rel_key)?;
    if clean_rel != rel_key {
        bail!("non-canonical extra output key '{rel_key}'");
    }
    let segments: Vec<&str> = clean_rel.split('/').collect();
    let mut cur = root_canon.to_path_buf();
    for (idx, seg) in segments.iter().enumerate() {
        let is_last = idx + 1 == segments.len();
        cur.push(seg);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    if !is_last || !allow_leaf_symlink {
                        bail!(
                            "refusing extra output operation through symlink '{}'",
                            cur.display()
                        );
                    }
                } else if !is_last && !meta.is_dir() {
                    bail!(
                        "extra output ancestor '{}' exists and is not a directory",
                        cur.display()
                    );
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                for rem in &segments[idx + 1..] {
                    cur.push(rem);
                }
                break;
            }
            Err(e) => {
                return Err(e).with_context(|| {
                    format!("failed to inspect extra output path '{}'", cur.display())
                });
            }
        }
    }
    if cur == root_canon || !cur.starts_with(root_canon) {
        bail!("extra output path '{}' escapes project root", cur.display());
    }
    Ok(cur)
}

fn is_path_covered_by_build_or_gradle(
    project_dir: &Path,
    rel: &str,
    subproject_build_keys: Option<&BTreeSet<String>>,
) -> Result<bool> {
    if rel == ".gradle" || rel.starts_with(".gradle/") {
        return Ok(true);
    }
    if (rel == "build" || rel.starts_with("build/"))
        && !crate::bisect_tasks::try_is_protected_build_dir(&project_dir.join("build"))?
    {
        return Ok(true);
    }
    if let Some(sub_keys) = subproject_build_keys {
        if sub_keys
            .iter()
            .any(|k| rel == k || rel.starts_with(&format!("{k}/")))
        {
            return Ok(true);
        }
    } else {
        let parts: Vec<&str> = rel.split('/').collect();
        if let Some(build_idx) = parts.iter().position(|&p| p == "build") {
            if build_idx > 0
                && !parts[..build_idx].iter().any(|seg| {
                    crate::bisect_tasks::is_skipped_build_traversal_dir(std::ffi::OsStr::new(seg))
                })
            {
                let mut parent = project_dir.to_path_buf();
                for seg in &parts[..build_idx] {
                    parent.push(seg);
                }
                if crate::bisect_tasks::can_clean_gradle_build_dir(&parent, false)
                    && !crate::bisect_tasks::try_is_protected_build_dir(&parent.join("build"))?
                {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

fn collect_tracked_extra_outputs(
    project_dir: &Path,
    output_files: &[String],
) -> Result<BTreeSet<String>> {
    let mut tracked = BTreeSet::new();
    for raw in output_files {
        let norm = normalize_extra_output_rel_key(raw)?;
        if !is_path_covered_by_build_or_gradle(project_dir, &norm, None)? {
            tracked.insert(norm);
        }
    }
    Ok(tracked)
}

fn hash_file_payload(
    path: &Path,
    meta: Option<&fs::Metadata>,
    hasher: &mut Sha256,
) -> Result<()> {
    let bytes = fs::read(path)
        .with_context(|| format!("failed to read project input '{}'", path.display()))?;
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(b"\0");
    hasher.update(&bytes);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let exec_mode = meta
            .map(|m| m.permissions().mode() & 0o111)
            .or_else(|| fs::metadata(path).ok().map(|m| m.permissions().mode() & 0o111))
            .unwrap_or(0);
        hasher.update(b"\0");
        hasher.update(exec_mode.to_le_bytes());
    }
    #[cfg(not(unix))]
    let _ = meta;
    Ok(())
}

fn is_excluded_snapshot_input_path(rel: &Path, excluded_outputs: &BTreeSet<String>) -> bool {
    let rel_norm = lexically_normalize(rel);
    excluded_outputs.iter().any(|ex| {
        let ex_norm = lexically_normalize(Path::new(ex));
        !ex_norm.as_os_str().is_empty()
            && (rel_norm == ex_norm || rel_norm.starts_with(&ex_norm))
    })
}

fn hash_snapshot_raw_bytes(bytes: &[u8], hasher: &mut Sha256) {
    let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    hasher.update(len.to_be_bytes());
    hasher.update(bytes);
}

fn hash_snapshot_path_components(path: &Path, hasher: &mut Sha256) {
    let comps: Vec<Component<'_>> = path.components().collect();
    let count = u32::try_from(comps.len()).unwrap_or(u32::MAX);
    hasher.update(count.to_be_bytes());
    for comp in comps {
        let (tag, bytes): (u8, &[u8]) = match comp {
            Component::Prefix(p) => (1, p.as_os_str().as_encoded_bytes()),
            Component::RootDir => (2, comp.as_os_str().as_encoded_bytes()),
            Component::CurDir => (3, comp.as_os_str().as_encoded_bytes()),
            Component::ParentDir => (4, comp.as_os_str().as_encoded_bytes()),
            Component::Normal(s) => (5, s.as_encoded_bytes()),
        };
        hasher.update([tag]);
        let len = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
        hasher.update(len.to_be_bytes());
        hasher.update(bytes);
    }
}

fn hash_project_inputs_dir(
    root: &Path,
    dir: &Path,
    excluded_outputs: &BTreeSet<String>,
    active_dirs: &mut BTreeSet<PathBuf>,
    hasher: &mut Sha256,
) -> Result<()> {
    let mut entries: Vec<fs::DirEntry> = fs::read_dir(dir)
        .with_context(|| format!("failed to read project directory '{}'", dir.display()))?
        .collect::<std::io::Result<Vec<_>>>()
        .with_context(|| format!("failed to iterate project directory '{}'", dir.display()))?;
    entries.sort_by_key(|e| e.file_name());

    let is_root = dir == root;
    let can_clean_here = crate::bisect_tasks::can_clean_gradle_build_dir(dir, is_root);

    for entry in entries {
        let name = entry.file_name();
        let path = entry.path();
        let ft = entry
            .file_type()
            .with_context(|| format!("failed to stat '{}'", path.display()))?;
        let rel = path
            .strip_prefix(root)
            .with_context(|| format!("path '{}' is outside root '{}'", path.display(), root.display()))?;
        if is_excluded_snapshot_input_path(rel, excluded_outputs) {
            continue;
        }

        if ft.is_dir() {
            if matches!(
                name.to_str(),
                Some(".git" | ".gradle" | ".rewind" | ".rewind-rt" | ".rewind-gradle-home")
            ) {
                continue;
            }
            if name == std::ffi::OsStr::new("build")
                && can_clean_here
                && !crate::bisect_tasks::try_is_protected_build_dir(&path)?
            {
                continue;
            }
            let canon_dir = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if active_dirs.insert(canon_dir.clone()) {
                hasher.update(b"D\0");
                hash_snapshot_path_components(rel, hasher);
                hasher.update(b"\n");
                let res = hash_project_inputs_dir(
                    root,
                    &path,
                    excluded_outputs,
                    active_dirs,
                    hasher,
                );
                active_dirs.remove(&canon_dir);
                res?;
            }
        } else if ft.is_symlink() {
            let target = fs::read_link(&path)
                .with_context(|| format!("failed to read symlink '{}'", path.display()))?;
            hasher.update(b"S\0");
            hash_snapshot_path_components(rel, hasher);
            hasher.update(b"\0");
            hash_snapshot_raw_bytes(target.as_os_str().as_encoded_bytes(), hasher);
            hasher.update(b"\0");
            match fs::metadata(&path) {
                Ok(meta) if meta.is_file() => {
                    hasher.update(b"F\0");
                    hash_file_payload(&path, Some(&meta), hasher)?;
                }
                Ok(meta) if meta.is_dir() => {
                    if matches!(
                        name.to_str(),
                        Some(".git" | ".gradle" | ".rewind" | ".rewind-rt" | ".rewind-gradle-home")
                    ) {
                        hasher.update(b"SKIPPED_DIR\0");
                    } else if name == std::ffi::OsStr::new("build")
                        && can_clean_here
                        && !crate::bisect_tasks::try_is_protected_build_dir(&path)?
                    {
                        hasher.update(b"SKIPPED_BUILD_DIR\0");
                    } else {
                        match fs::canonicalize(&path) {
                            Ok(canon_dir) => {
                                if active_dirs.insert(canon_dir.clone()) {
                                    hasher.update(b"D\0");
                                    let res = hash_project_inputs_dir(
                                        root,
                                        &path,
                                        excluded_outputs,
                                        active_dirs,
                                        hasher,
                                    );
                                    active_dirs.remove(&canon_dir);
                                    res?;
                                } else {
                                    hasher.update(b"CYCLE\0");
                                }
                            }
                            Err(_) => {
                                hasher.update(b"UNRESOLVED_DIR\0");
                            }
                        }
                    }
                }
                Ok(_) => {
                    hasher.update(b"SPECIAL\0");
                }
                Err(_) => {
                    hasher.update(b"BROKEN\0");
                }
            }
            hasher.update(b"\n");
        } else if ft.is_file() {
            // Only skip Rewind's own exact verifier-owned internal artifacts so user-owned
            // `.rewind*` files (e.g. `config/.rewind-policy`) participate in input fingerprinting.
            if let Some(name_str) = name.to_str() {
                if is_ignored_snapshot_input_file(is_root, name_str) {
                    continue;
                }
            }
            hasher.update(b"F\0");
            hash_snapshot_path_components(rel, hasher);
            hasher.update(b"\0");
            hash_file_payload(&path, None, hasher)?;
            hasher.update(b"\n");
        }
    }
    Ok(())
}

fn is_ignored_snapshot_input_file(is_root: bool, name_str: &str) -> bool {
    is_root
        && (name_str == ".rewind-jdk-manifest.json"
            || (name_str.starts_with(".rewind-syscalls-")
                && name_str.ends_with(".strace")
                && name_str.len() > ".rewind-syscalls-.strace".len())
            || (name_str.starts_with("rewind-") && name_str.ends_with(".log"))
            || (cfg!(test) && name_str == "invocations.log"))
}

fn compute_project_input_fingerprint(
    project_dir: &Path,
    excluded_outputs: &BTreeSet<String>,
) -> Result<[u8; 32]> {
    let mut hasher = Sha256::new();
    if project_dir.is_dir() {
        let canon = fs::canonicalize(project_dir).unwrap_or_else(|_| project_dir.to_path_buf());
        let mut active_dirs = BTreeSet::new();
        active_dirs.insert(canon.clone());
        hash_project_inputs_dir(&canon, &canon, excluded_outputs, &mut active_dirs, &mut hasher)?;
    } else {
        hasher.update(b"MISSING_PROJECT_DIR\0");
    }
    Ok(hasher.finalize().into())
}

fn is_ephemeral_snapshot_env_key(key: &std::ffi::OsStr) -> bool {
    let Some(s) = key.to_str() else {
        return false;
    };
    matches!(s, "PWD" | "OLDPWD" | "SHLVL" | "_")
        || (cfg!(test)
            && matches!(
                s,
                "REWIND_NO_CACHE"
                    | "REWIND_KEEP_PROBES"
                    | "REWIND_CACHE_TEST_API_SECRET"
                    | "REWIND_IMPORT_TEST_SECRET"
                    | "REWIND_TEST_AMBIENT_API_TOKEN"
            ))
}

fn compute_snapshot_env_digest() -> [u8; 32] {
    let mut entries: Vec<(Vec<u8>, Vec<u8>)> = std::env::vars_os()
        .filter(|(k, _)| !is_ephemeral_snapshot_env_key(k))
        .map(|(k, v)| {
            (
                k.as_encoded_bytes().to_vec(),
                v.as_encoded_bytes().to_vec(),
            )
        })
        .collect();
    entries.sort();
    let mut hasher = Sha256::new();
    hasher.update(b"rewind-snapshot-env-v1\0");
    hasher.update((entries.len() as u64).to_le_bytes());
    for (k, v) in &entries {
        hasher.update((k.len() as u64).to_le_bytes());
        hasher.update(k);
        hasher.update((v.len() as u64).to_le_bytes());
        hasher.update(v);
    }
    hasher.finalize().into()
}

impl SnapshotCacheContext {
    fn from_request(req: &AcceleratedEvalRequest<'_>) -> Result<Self> {
        let norm_dir = normalize_snapshot_project_dir(req.project_dir);
        let tracked_extra_outputs = collect_tracked_extra_outputs(&norm_dir, req.output_files)?;
        let fp = compute_project_input_fingerprint(&norm_dir, &tracked_extra_outputs)?;
        Ok(Self {
            project_dir: Some(norm_dir),
            project_input_fingerprint: Some(fp),
            tracked_extra_outputs,
            gradle_args: req.gradle_args.to_vec(),
            snapshot_mode: Some(req.snapshot.mode),
            criu_vm: req.snapshot.criu_vm.clone(),
            turbo_prefix_until_step: req.snapshot.turbo_prefix_until_step,
            jdk_vendor: req.snapshot.jdk_vendor.clone(),
            jdk_version: req.snapshot.jdk_version,
            env_digest: compute_snapshot_env_digest(),
        })
    }

    fn from_manual_capture(build_dir: &Path) -> Self {
        let project_dir = if build_dir.file_name() == Some(std::ffi::OsStr::new("build")) {
            build_dir.parent().map(|parent| {
                let dir = if parent.as_os_str().is_empty() {
                    Path::new(".")
                } else {
                    parent
                };
                normalize_snapshot_project_dir(dir)
            })
        } else {
            None
        };
        let project_input_fingerprint = project_dir
            .as_deref()
            .and_then(|dir| compute_project_input_fingerprint(dir, &BTreeSet::new()).ok());
        Self {
            project_dir,
            project_input_fingerprint,
            tracked_extra_outputs: BTreeSet::new(),
            gradle_args: Vec::new(),
            snapshot_mode: None,
            criu_vm: None,
            turbo_prefix_until_step: None,
            jdk_vendor: None,
            jdk_version: None,
            env_digest: compute_snapshot_env_digest(),
        }
    }

    fn matches(&self, req_ctx: &Self) -> bool {
        let proj_matches = match (&self.project_dir, &req_ctx.project_dir) {
            (Some(a), Some(b)) => a == b,
            (None, _) => true,
            _ => false,
        };
        let input_fp_matches = match (self.project_input_fingerprint, req_ctx.project_input_fingerprint) {
            (Some(a), Some(b)) => a == b,
            (None, _) => true,
            _ => false,
        };
        let extra_outputs_match = req_ctx
            .tracked_extra_outputs
            .is_subset(&self.tracked_extra_outputs);
        let mode_matches = match (self.snapshot_mode, req_ctx.snapshot_mode) {
            (Some(a), Some(b)) => a == b,
            (None, _) => true,
            _ => false,
        };
        proj_matches
            && input_fp_matches
            && extra_outputs_match
            && mode_matches
            && self.gradle_args == req_ctx.gradle_args
            && self.criu_vm == req_ctx.criu_vm
            && self.turbo_prefix_until_step == req_ctx.turbo_prefix_until_step
            && self.jdk_vendor == req_ctx.jdk_vendor
            && self.jdk_version == req_ctx.jdk_version
            && self.env_digest == req_ctx.env_digest
    }
}

#[derive(Clone, Debug)]
struct CachedPrefixEntry {
    snapshot: BuildPrefixSnapshot,
    context: SnapshotCacheContext,
    cached_eval: Option<TaskOrderEval>,
}

/// In-memory + on-disk CoW snapshot cache keyed by executed Gradle task prefixes.
pub struct BuildPrefixSnapshotCache {
    root_dir: PathBuf,
    owned_root: bool,
    next_seq: u64,
    entries: Vec<CachedPrefixEntry>,
    shared_cache: Option<(PathBuf, PathBuf)>,
}

impl BuildPrefixSnapshotCache {
    /// Create a prefix snapshot cache backed by `root_dir` (non-owning).
    pub fn new(root_dir: PathBuf) -> Self {
        Self {
            root_dir,
            owned_root: false,
            next_seq: 0,
            entries: Vec::new(),
            shared_cache: None,
        }
    }

    /// Create an owned prefix snapshot cache that removes `root_dir` on [`Drop`].
    pub fn new_owned(root_dir: PathBuf) -> Self {
        Self {
            root_dir,
            owned_root: true,
            next_seq: 0,
            entries: Vec::new(),
            shared_cache: None,
        }
    }

    /// Create an owned temporary prefix snapshot cache under `std::env::temp_dir()`.
    pub fn new_temp(prefix: &str) -> Result<Self> {
        let guard = TempDirGuard::new(prefix)?;
        let path = guard.path().to_path_buf();
        // Transfer ownership from TempDirGuard to self without deleting on guard drop.
        std::mem::forget(guard);
        Ok(Self::new_owned(path))
    }

    /// Backing root directory where captured prefix snapshots are stored.
    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    /// Lazily initialize `<root_dir>/local-build-cache` and
    /// `<root_dir>/rewind-local-cache.init.gradle`, returning the init-script path.
    pub fn ensure_shared_build_cache(&mut self) -> Result<&Path> {
        if self.shared_cache.is_none() {
            let pair = prepare_turbo_build_cache(&self.root_dir)?;
            self.shared_cache = Some(pair);
        }
        Ok(self
            .shared_cache
            .as_ref()
            .expect("shared_cache initialized")
            .1
            .as_path())
    }

    /// Return `["--build-cache", "--init-script", "<init_script>"]` backed by
    /// this cache's shared local build cache.
    pub fn turbo_cache_gradle_args(&mut self) -> Result<Vec<String>> {
        let init_script = self.ensure_shared_build_cache()?.to_path_buf();
        Ok(build_turbo_cache_gradle_args(&init_script))
    }

    /// Find the longest cached prefix `P = order[0..k]` with
    /// `min_prefix_len <= k <= order.len()`.
    pub fn longest_prefix_match(
        &self,
        order: &[String],
        min_prefix_len: usize,
    ) -> Option<(BuildPrefixSnapshot, usize)> {
        self.find_longest_entry(order, min_prefix_len, None)
            .map(|(entry, k)| (entry.snapshot.clone(), k))
    }

    fn find_longest_entry(
        &self,
        order: &[String],
        min_prefix_len: usize,
        req_ctx: Option<&SnapshotCacheContext>,
    ) -> Option<(&CachedPrefixEntry, usize)> {
        let min_len = min_prefix_len.max(1);
        let mut best: Option<(&CachedPrefixEntry, usize)> = None;
        for entry in &self.entries {
            if let Some(ctx) = req_ctx {
                if !entry.context.matches(ctx) {
                    continue;
                }
            }
            let k = entry.snapshot.prefix_tasks.len();
            if k < min_len || k > order.len() {
                continue;
            }
            if order[..k] == entry.snapshot.prefix_tasks[..]
                && best.as_ref().is_none_or(|(_, best_k)| k > *best_k)
            {
                best = Some((entry, k));
            }
        }
        best
    }

    /// Capture a CoW snapshot of `build_dir` (and optional `gradle_dir`) for `prefix_tasks`.
    pub fn capture_prefix_snapshot(
        &mut self,
        prefix_tasks: &[String],
        build_dir: &Path,
        gradle_dir: Option<&Path>,
    ) -> Result<BuildPrefixSnapshot> {
        let ctx = SnapshotCacheContext::from_manual_capture(build_dir);
        self.capture_prefix_snapshot_with_context(
            prefix_tasks,
            build_dir,
            gradle_dir,
            &[],
            ctx,
            None,
        )
    }

    fn capture_prefix_snapshot_with_context(
        &mut self,
        prefix_tasks: &[String],
        build_dir: &Path,
        gradle_dir: Option<&Path>,
        output_files: &[String],
        context: SnapshotCacheContext,
        cached_eval: Option<TaskOrderEval>,
    ) -> Result<BuildPrefixSnapshot> {
        let seq = self.next_seq;
        self.next_seq += 1;
        let slot_dir = self.root_dir.join(format!("prefix-{seq}"));
        fs::create_dir_all(&slot_dir).with_context(|| {
            format!(
                "failed to create prefix snapshot slot '{}'",
                slot_dir.display()
            )
        })?;

        let build_snap_dir = slot_dir.join("build");
        let mut total_ms = 0u64;
        let root_build_state = match fs::symlink_metadata(build_dir) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => RootBuildSnapshotState::Absent,
            Err(e) => {
                return Err(e).with_context(|| {
                    format!("failed to inspect root build dir '{}'", build_dir.display())
                });
            }
            Ok(meta) => {
                if !meta.file_type().is_symlink() && meta.is_dir() {
                    if !crate::bisect_tasks::try_is_protected_build_dir(build_dir)? {
                        let outcome = clone_dir_cow(build_dir, &build_snap_dir)?;
                        total_ms += outcome.duration_ms;
                        RootBuildSnapshotState::Present
                    } else {
                        RootBuildSnapshotState::Excluded
                    }
                } else {
                    RootBuildSnapshotState::Excluded
                }
            }
        };

        let gradle_snap_dir = match gradle_dir {
            Some(g) if g.is_dir() => {
                let dst = slot_dir.join(".gradle");
                let outcome = clone_dir_cow(g, &dst)?;
                total_ms += outcome.duration_ms;
                Some(dst)
            }
            _ => None,
        };

        let mut subproject_build_snapshots = BTreeMap::new();
        if build_dir.file_name() == Some(std::ffi::OsStr::new("build")) {
            if let Some(parent) = build_dir.parent() {
                let project_dir = if parent.as_os_str().is_empty() {
                    Path::new(".")
                } else {
                    parent
                };
                let discovered = discover_subproject_build_dirs(project_dir)?;
                if !discovered.is_empty() {
                    let subprojects_root = slot_dir.join("subprojects");
                    fs::create_dir_all(&subprojects_root)?;
                    for (rel_path, sub_build_dir) in discovered {
                        let rel_key = validate_snapshot_rel_key(&rel_path)?;
                        if subproject_build_snapshots.contains_key(&rel_path) {
                            bail!("duplicate subproject snapshot key '{}'", rel_path);
                        }
                        let snap_dst = subprojects_root.join(&rel_key);
                        let outcome = clone_dir_cow_within_root(
                            &sub_build_dir,
                            &subprojects_root,
                            &rel_key,
                        )?;
                        total_ms += outcome.duration_ms;
                        subproject_build_snapshots.insert(rel_path, snap_dst);
                    }
                }
            }
        }

        let mut extra_output_snapshots = BTreeMap::new();
        let project_dir_for_extra: Option<PathBuf> = context.project_dir.clone().or_else(|| {
            if build_dir.file_name() == Some(std::ffi::OsStr::new("build")) {
                build_dir.parent().map(|parent| {
                    let dir = if parent.as_os_str().is_empty() {
                        Path::new(".")
                    } else {
                        parent
                    };
                    normalize_snapshot_project_dir(dir)
                })
            } else {
                None
            }
        });
        if !output_files.is_empty() {
            if let Some(ref proj_dir) = project_dir_for_extra {
                let proj_canon = fs::canonicalize(proj_dir).unwrap_or_else(|_| proj_dir.clone());
                let sub_keys: BTreeSet<String> =
                    subproject_build_snapshots.keys().cloned().collect();
                let mut candidates = BTreeSet::new();
                for raw_out in output_files {
                    let rel = normalize_extra_output_rel_key(raw_out)?;
                    if !is_path_covered_by_build_or_gradle(&proj_canon, &rel, Some(&sub_keys))? {
                        candidates.insert(rel);
                    }
                }
                let mut sorted_candidates: Vec<String> = candidates.into_iter().collect();
                sorted_candidates.sort_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));

                let outputs_root = slot_dir.join("outputs");
                for rel in sorted_candidates {
                    if extra_output_snapshots
                        .keys()
                        .any(|captured: &String| rel.starts_with(&format!("{captured}/")))
                    {
                        continue;
                    }
                    let src_path = validate_extra_output_path_in_root(&proj_canon, &rel, true)?;
                    match fs::symlink_metadata(&src_path) {
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                            extra_output_snapshots.insert(rel, ExtraOutputSnapshot::Absent);
                        }
                        Err(e) => {
                            return Err(e).with_context(|| {
                                format!("failed to inspect output '{}'", src_path.display())
                            });
                        }
                        Ok(meta) => {
                            if meta.file_type().is_symlink() {
                                let canon_target = fs::canonicalize(&src_path).with_context(|| {
                                    format!(
                                        "output symlink '{}' could not be resolved within '{}'",
                                        rel,
                                        proj_canon.display()
                                    )
                                })?;
                                if !canon_target.starts_with(&proj_canon) {
                                    bail!(
                                        "output symlink '{}' escapes project root '{}'",
                                        rel,
                                        proj_canon.display()
                                    );
                                }
                                let link_target = fs::read_link(&src_path)?;
                                extra_output_snapshots
                                    .insert(rel, ExtraOutputSnapshot::Symlink(link_target));
                            } else if meta.is_dir() {
                                let dst_dir = outputs_root.join(&rel);
                                if let Some(parent) = dst_dir.parent() {
                                    fs::create_dir_all(parent)?;
                                }
                                let src_canon = fs::canonicalize(&src_path)?;
                                let outcome = clone_dir_cow_resolved(&src_canon, &dst_dir)?;
                                total_ms += outcome.duration_ms;
                                extra_output_snapshots.insert(rel, ExtraOutputSnapshot::Dir(dst_dir));
                            } else if meta.is_file() {
                                let dst_file = outputs_root.join(&rel);
                                if let Some(parent) = dst_file.parent() {
                                    fs::create_dir_all(parent)?;
                                }
                                fs::copy(&src_path, &dst_file).with_context(|| {
                                    format!(
                                        "failed to snapshot extra output '{}' to '{}'",
                                        src_path.display(),
                                        dst_file.display()
                                    )
                                })?;
                                let _ = fs::set_permissions(&dst_file, meta.permissions());
                                extra_output_snapshots
                                    .insert(rel, ExtraOutputSnapshot::File(dst_file));
                            } else {
                                bail!(
                                    "unsupported non-regular output entry '{}'",
                                    src_path.display()
                                );
                            }
                        }
                    }
                }
            }
        }

        let snap = BuildPrefixSnapshot {
            prefix_tasks: prefix_tasks.to_vec(),
            build_snapshot_dir: build_snap_dir,
            root_build_state,
            gradle_snapshot_dir: gradle_snap_dir,
            subproject_build_snapshots,
            extra_output_snapshots,
            created_duration_ms: total_ms,
        };
        self.insert_entry_with_context(snap.clone(), context, cached_eval);
        Ok(snap)
    }

    #[cfg(test)]
    fn insert_entry(&mut self, snapshot: BuildPrefixSnapshot, cached_eval: Option<TaskOrderEval>) {
        if let Some(existing) = self.entries.iter_mut().find(|e| {
            e.snapshot.prefix_tasks == snapshot.prefix_tasks
                && e.snapshot.build_snapshot_dir == snapshot.build_snapshot_dir
        }) {
            existing.snapshot = snapshot;
            if cached_eval.is_some() {
                existing.cached_eval = cached_eval;
            }
            return;
        }
        let ctx = SnapshotCacheContext::from_manual_capture(Path::new(""));
        self.insert_entry_with_context(snapshot, ctx, cached_eval);
    }

    fn insert_entry_with_context(
        &mut self,
        snapshot: BuildPrefixSnapshot,
        context: SnapshotCacheContext,
        cached_eval: Option<TaskOrderEval>,
    ) {
        if let Some(existing) = self
            .entries
            .iter_mut()
            .find(|e| e.snapshot.prefix_tasks == snapshot.prefix_tasks && e.context == context)
        {
            existing.snapshot = snapshot;
            if cached_eval.is_some() {
                existing.cached_eval = cached_eval;
            }
        } else {
            self.entries.push(CachedPrefixEntry {
                snapshot,
                context,
                cached_eval,
            });
        }
    }

    fn invalidate_entry(&mut self, snapshot: &BuildPrefixSnapshot, req_ctx: &SnapshotCacheContext) {
        self.entries
            .retain(|e| !(e.snapshot == *snapshot && e.context.matches(req_ctx)));
    }

    /// Restore a previously captured `BuildPrefixSnapshot` into `target_project_dir`.
    ///
    /// Preflights every snapshot destination (root `build`, `.gradle`, stale subproject `build/`
    /// removals, and all `subproject_build_snapshots` targets) and verifies that every snapshot
    /// component recorded as present still exists with its expected type before performing any
    /// filesystem mutations.
    pub fn restore_prefix_snapshot(
        &self,
        snap: &BuildPrefixSnapshot,
        target_project_dir: &Path,
    ) -> Result<CowCloneOutcome> {
        enum PlannedRestoreAction {
            Clone {
                src_clean: PathBuf,
                dst_clean: PathBuf,
                record_strategy: bool,
            },
            RemoveExisting {
                dst_clean: PathBuf,
            },
            RestoreExtraFile {
                src_file: PathBuf,
                dst_file: PathBuf,
            },
            RestoreExtraDir {
                src_dir: PathBuf,
                dst_dir: PathBuf,
            },
            RestoreExtraSymlink {
                target: PathBuf,
                dst_link: PathBuf,
            },
            RemoveExtraPath {
                dst_path: PathBuf,
            },
        }

        let project_root_canon = fs::canonicalize(target_project_dir).with_context(|| {
            format!(
                "target project directory '{}' does not exist",
                target_project_dir.display()
            )
        })?;
        if !project_root_canon.is_dir() {
            bail!(
                "target project directory '{}' is not a directory",
                target_project_dir.display()
            );
        }
        if !crate::bisect_tasks::is_real_gradle_project_dir(&project_root_canon) {
            bail!(
                "refusing to restore snapshot into '{}': target project directory is not a real Gradle project (expected settings.gradle[.kts] or build.gradle[.kts])",
                target_project_dir.display()
            );
        }
        validate_snapshot_artifacts_exist(snap)?;

        let mut planned: Vec<PlannedRestoreAction> = Vec::new();
        let mut planned_dsts: BTreeSet<PathBuf> = BTreeSet::new();

        match snap.root_build_state {
            RootBuildSnapshotState::Present => {
                let rel_build = Path::new("build");
                let (src_clean, dst_clean) =
                    crate::bisect_tasks::validate_and_resolve_cow_restore_paths(
                        &snap.build_snapshot_dir,
                        &project_root_canon,
                        rel_build,
                    )?;
                ensure_existing_restore_destination_is_real_dir(&dst_clean)?;
                if !crate::bisect_tasks::try_is_protected_build_dir(&dst_clean)? {
                    if !planned_dsts.insert(dst_clean.clone()) {
                        bail!(
                            "duplicate snapshot restore destination '{}'",
                            dst_clean.display()
                        );
                    }
                    planned.push(PlannedRestoreAction::Clone {
                        src_clean,
                        dst_clean,
                        record_strategy: true,
                    });
                }
            }
            RootBuildSnapshotState::Absent => {
                let dst_clean = crate::bisect_tasks::validate_project_restore_destination(
                    &project_root_canon,
                    Path::new("build"),
                )?;
                ensure_existing_restore_destination_is_real_dir(&dst_clean)?;
                if !crate::bisect_tasks::try_is_protected_build_dir(&dst_clean)? {
                    if !planned_dsts.insert(dst_clean.clone()) {
                        bail!(
                            "duplicate snapshot restore destination '{}'",
                            dst_clean.display()
                        );
                    }
                    planned.push(PlannedRestoreAction::RemoveExisting { dst_clean });
                }
            }
            RootBuildSnapshotState::Excluded => {}
        }

        if let Some(gradle_snap) = &snap.gradle_snapshot_dir {
            ensure_snapshot_component_dir(gradle_snap, ".gradle")?;
            let (src_clean, dst_clean) =
                crate::bisect_tasks::validate_and_resolve_cow_restore_paths(
                    gradle_snap,
                    &project_root_canon,
                    Path::new(".gradle"),
                )?;
            ensure_existing_restore_destination_is_real_dir(&dst_clean)?;
            if !planned_dsts.insert(dst_clean.clone()) {
                bail!(
                    "duplicate snapshot restore destination '{}'",
                    dst_clean.display()
                );
            }
            planned.push(PlannedRestoreAction::Clone {
                src_clean,
                dst_clean,
                record_strategy: false,
            });
        }

        for (rel_path, existing_sub_build) in discover_subproject_build_dirs(&project_root_canon)? {
            if !snap.subproject_build_snapshots.contains_key(&rel_path) {
                let rel_key = validate_snapshot_rel_key(&rel_path)?;
                let validated_existing =
                    crate::bisect_tasks::validate_project_restore_destination(
                        &project_root_canon,
                        &rel_key,
                    )?;
                if !crate::bisect_tasks::try_is_protected_build_dir(&existing_sub_build)?
                    && !crate::bisect_tasks::try_is_protected_build_dir(&validated_existing)?
                {
                    if !planned_dsts.insert(validated_existing.clone()) {
                        bail!(
                            "duplicate snapshot restore destination '{}'",
                            validated_existing.display()
                        );
                    }
                    planned.push(PlannedRestoreAction::RemoveExisting {
                        dst_clean: validated_existing,
                    });
                }
            }
        }

        for (rel_path, snap_dir) in &snap.subproject_build_snapshots {
            ensure_snapshot_component_dir(snap_dir, rel_path)?;
            let rel_key = validate_snapshot_rel_key(rel_path)?;
            let (src_clean, dst_clean) =
                crate::bisect_tasks::validate_and_resolve_cow_restore_paths(
                    snap_dir,
                    &project_root_canon,
                    &rel_key,
                )?;
            ensure_existing_restore_destination_is_real_dir(&dst_clean)?;
            if !crate::bisect_tasks::try_is_protected_build_dir(&dst_clean)? {
                if !planned_dsts.insert(dst_clean.clone()) {
                    bail!(
                        "duplicate snapshot restore destination '{}'",
                        dst_clean.display()
                    );
                }
                planned.push(PlannedRestoreAction::Clone {
                    src_clean,
                    dst_clean,
                    record_strategy: false,
                });
            }
        }

        for (rel_path, captured) in &snap.extra_output_snapshots {
            let dst_clean =
                validate_extra_output_path_in_root(&project_root_canon, rel_path, true)?;
            if !planned_dsts.insert(dst_clean.clone()) {
                bail!(
                    "duplicate snapshot restore destination '{}'",
                    dst_clean.display()
                );
            }
            match captured {
                ExtraOutputSnapshot::Absent => {
                    planned.push(PlannedRestoreAction::RemoveExtraPath {
                        dst_path: dst_clean,
                    });
                }
                ExtraOutputSnapshot::File(src_file) => {
                    if !src_file.is_file() {
                        bail!(
                            "extra output snapshot file '{}' is missing",
                            src_file.display()
                        );
                    }
                    planned.push(PlannedRestoreAction::RestoreExtraFile {
                        src_file: src_file.clone(),
                        dst_file: dst_clean,
                    });
                }
                ExtraOutputSnapshot::Dir(src_dir) => {
                    if !src_dir.is_dir() {
                        bail!(
                            "extra output snapshot directory '{}' is missing",
                            src_dir.display()
                        );
                    }
                    let src_canon = fs::canonicalize(src_dir)?;
                    planned.push(PlannedRestoreAction::RestoreExtraDir {
                        src_dir: src_canon,
                        dst_dir: dst_clean,
                    });
                }
                ExtraOutputSnapshot::Symlink(target) => {
                    planned.push(PlannedRestoreAction::RestoreExtraSymlink {
                        target: target.clone(),
                        dst_link: dst_clean,
                    });
                }
            }
        }

        let mut total_ms = 0u64;
        let mut strategy = CowBuildStrategy::StandardCopy;
        for action in planned {
            match action {
                PlannedRestoreAction::Clone {
                    src_clean,
                    dst_clean,
                    record_strategy,
                } => {
                    ensure_existing_restore_destination_is_real_dir(&dst_clean)?;
                    let outcome = clone_dir_cow_resolved(&src_clean, &dst_clean)?;
                    total_ms += outcome.duration_ms;
                    if record_strategy {
                        strategy = outcome.strategy;
                    }
                }
                PlannedRestoreAction::RemoveExisting { dst_clean } => {
                    let started = Instant::now();
                    remove_existing_restore_dir(&dst_clean)?;
                    total_ms += started.elapsed().as_millis() as u64;
                }
                PlannedRestoreAction::RestoreExtraFile { src_file, dst_file } => {
                    let started = Instant::now();
                    remove_existing_path(&dst_file)?;
                    if let Some(parent) = dst_file.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    fs::copy(&src_file, &dst_file).with_context(|| {
                        format!(
                            "failed to restore extra output file '{}' to '{}'",
                            src_file.display(),
                            dst_file.display()
                        )
                    })?;
                    if let Ok(meta) = fs::metadata(&src_file) {
                        let _ = fs::set_permissions(&dst_file, meta.permissions());
                    }
                    total_ms += started.elapsed().as_millis() as u64;
                }
                PlannedRestoreAction::RestoreExtraDir { src_dir, dst_dir } => {
                    let outcome = clone_dir_cow_resolved(&src_dir, &dst_dir)?;
                    total_ms += outcome.duration_ms;
                }
                PlannedRestoreAction::RestoreExtraSymlink { target, dst_link } => {
                    remove_existing_path(&dst_link)?;
                    if let Some(parent) = dst_link.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    #[cfg(unix)]
                    {
                        std::os::unix::fs::symlink(&target, &dst_link)?;
                    }
                    #[cfg(not(unix))]
                    {
                        let resolved = dst_link
                            .parent()
                            .unwrap_or(&project_root_canon)
                            .join(&target);
                        if resolved.is_file() {
                            fs::copy(&resolved, &dst_link)?;
                        }
                    }
                }
                PlannedRestoreAction::RemoveExtraPath { dst_path } => {
                    remove_existing_path(&dst_path)?;
                }
            }
        }

        Ok(CowCloneOutcome {
            strategy,
            duration_ms: total_ms,
        })
    }
}

impl Drop for BuildPrefixSnapshotCache {
    fn drop(&mut self) {
        if self.owned_root {
            let _ = fs::remove_dir_all(&self.root_dir);
        }
    }
}

/// Cumulative CoW prefix snapshot acceleration metrics.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BuildSnapshotStats {
    pub cow_clones: usize,
    pub prefix_hits: usize,
    pub suffix_only_runs: usize,
    pub full_runs: usize,
    pub total_clone_ms: u64,
    /// Final proof confirmations executed as independent cold, unsplit runs (clean build dir,
    /// full task list, one Gradle invocation each), bypassing the prefix cache.
    #[serde(default)]
    pub independent_confirmations: usize,
}

/// Request parameters for evaluating one candidate task ordering with prefix
/// snapshot acceleration.
#[derive(Clone, Debug)]
pub struct AcceleratedEvalRequest<'a> {
    pub project_dir: &'a Path,
    pub tasks: &'a [String],
    pub gradle_args: &'a [String],
    pub output_files: &'a [String],
    pub order: &'a [String],
    pub snapshot: &'a SnapshotRunConfig,
}

/// Generate a Gradle init script configuring the local build cache directory
/// with `enabled = true` and `push = true`.
pub fn build_local_cache_init_script(cache_dir: &Path) -> String {
    let escaped = cache_dir
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    format!(
        "gradle.settingsEvaluated {{ settings ->\n\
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

/// Create `<root_dir>/local-build-cache` and `<root_dir>/rewind-local-cache.init.gradle`
/// for shared Turbo CoW `--build-cache` acceleration.
pub fn prepare_turbo_build_cache(root_dir: &Path) -> Result<(PathBuf, PathBuf)> {
    let cache_dir = root_dir.join("local-build-cache");
    fs::create_dir_all(&cache_dir).with_context(|| {
        format!(
            "failed to create local build cache dir '{}'",
            cache_dir.display()
        )
    })?;
    let init_script = root_dir.join("rewind-local-cache.init.gradle");
    fs::write(&init_script, build_local_cache_init_script(&cache_dir)).with_context(|| {
        format!(
            "failed to write local build cache init script '{}'",
            init_script.display()
        )
    })?;
    Ok((cache_dir, init_script))
}

/// Format Gradle CLI arguments enabling the prepared shared local build cache.
pub fn build_turbo_cache_gradle_args(init_script: &Path) -> Vec<String> {
    vec![
        "--build-cache".to_string(),
        "--init-script".to_string(),
        init_script.display().to_string(),
    ]
}

/// Build extra Gradle CLI arguments required by `snapshot.mode`.
///
/// - `Criu` / `Vm`: `["--no-daemon"]`
/// - `Turbo`: `["-Prewind.turboPrefixUntilStep=<k>"]` when `prefix_k` (or
///   `snapshot.turbo_prefix_until_step`) is set.
/// - `None`: empty vector.
pub fn build_gradle_snapshot_args(
    snapshot: &SnapshotRunConfig,
    prefix_k: Option<usize>,
) -> Vec<String> {
    match snapshot.mode {
        SnapshotMode::None => Vec::new(),
        SnapshotMode::Turbo => {
            let step = prefix_k.or_else(|| snapshot.turbo_prefix_until_step.map(|v| v as usize));
            step.map(|k| vec![format!("-Prewind.turboPrefixUntilStep={k}")])
                .unwrap_or_default()
        }
        SnapshotMode::Criu | SnapshotMode::Vm => vec!["--no-daemon".to_string()],
    }
}

fn try_consume_run(remaining: &mut Option<&mut usize>) -> bool {
    match remaining {
        Some(rem) => {
            if **rem == 0 {
                false
            } else {
                **rem -= 1;
                true
            }
        }
        None => true,
    }
}

/// Evaluate `req.order` using [`BuildPrefixSnapshotCache`] acceleration while charging `remaining_runs`
/// once per actual Gradle invocation (`Ok(None)` when the budget is exhausted).
pub fn evaluate_task_order_with_snapshot_cache_budgeted<F>(
    cache: &mut BuildPrefixSnapshotCache,
    stats: &mut BuildSnapshotStats,
    req: &AcceleratedEvalRequest<'_>,
    remaining_runs: &mut usize,
    runner: F,
) -> Result<Option<TaskOrderEval>>
where
    F: FnMut(&[String], bool) -> Result<TaskOrderEval>,
{
    evaluate_task_order_with_snapshot_cache_inner(
        cache,
        stats,
        req,
        Some(remaining_runs),
        runner,
    )
}

/// Evaluate `req.order` using [`BuildPrefixSnapshotCache`] acceleration.
///
/// `runner(tasks_to_run, reset_clean_before_run)` executes either the full task
/// list cleanly (`reset_clean_before_run = true`) or only a suffix after a CoW
/// prefix restore (`reset_clean_before_run = false`).
pub fn evaluate_task_order_with_snapshot_cache<F>(
    cache: &mut BuildPrefixSnapshotCache,
    stats: &mut BuildSnapshotStats,
    req: &AcceleratedEvalRequest<'_>,
    runner: F,
) -> Result<TaskOrderEval>
where
    F: FnMut(&[String], bool) -> Result<TaskOrderEval>,
{
    evaluate_task_order_with_snapshot_cache_inner(cache, stats, req, None, runner)
        .map(|opt| opt.expect("unbudgeted snapshot evaluation always yields an outcome"))
}

fn maybe_confirm_unsplit_turbo_eval<F>(
    req: &AcceleratedEvalRequest<'_>,
    stats: &mut BuildSnapshotStats,
    remaining_runs: &mut Option<&mut usize>,
    split_eval: TaskOrderEval,
    runner: &mut F,
) -> Result<Option<TaskOrderEval>>
where
    F: FnMut(&[String], bool) -> Result<TaskOrderEval>,
{
    // Turbo snapshots only copy build/.gradle filesystem state across separate Gradle invocations,
    // so invocation-local JVM/Gradle state between prefix and suffix tasks is lost when split.
    // Never accept ANY split or suffix-only evaluation (pass OR fail) under Turbo without
    // confirming the complete unsplit order cleanly so neither false passes nor split-induced
    // failures are reported as authoritative.
    if req.snapshot.mode != SnapshotMode::Turbo {
        return Ok(Some(split_eval));
    }
    if !try_consume_run(remaining_runs) {
        return Ok(None);
    }
    stats.full_runs += 1;
    runner(req.order, true).map(Some)
}

fn ensure_snapshot_component_dir(path: &Path, label: &str) -> Result<()> {
    let meta = fs::symlink_metadata(path).with_context(|| {
        format!(
            "snapshot directory component '{label}' at '{}' is missing or inaccessible",
            path.display()
        )
    })?;
    if !meta.file_type().is_dir() {
        bail!(
            "snapshot directory component '{label}' at '{}' has unexpected type (expected directory)",
            path.display()
        );
    }
    Ok(())
}

fn ensure_snapshot_component_file(path: &Path, label: &str) -> Result<()> {
    let meta = fs::symlink_metadata(path).with_context(|| {
        format!(
            "snapshot file component '{label}' at '{}' is missing or inaccessible",
            path.display()
        )
    })?;
    if !meta.file_type().is_file() {
        bail!(
            "snapshot file component '{label}' at '{}' has unexpected type (expected regular file)",
            path.display()
        );
    }
    Ok(())
}

fn validate_snapshot_artifacts_exist(snap: &BuildPrefixSnapshot) -> Result<()> {
    if snap.root_build_state == RootBuildSnapshotState::Present {
        ensure_snapshot_component_dir(&snap.build_snapshot_dir, "build")?;
    }
    if let Some(gradle_snap) = &snap.gradle_snapshot_dir {
        ensure_snapshot_component_dir(gradle_snap, ".gradle")?;
    }
    for (rel_path, snap_dir) in &snap.subproject_build_snapshots {
        ensure_snapshot_component_dir(snap_dir, rel_path)?;
    }
    for (rel_path, captured) in &snap.extra_output_snapshots {
        match captured {
            ExtraOutputSnapshot::File(src_file) => {
                ensure_snapshot_component_file(src_file, rel_path)?;
            }
            ExtraOutputSnapshot::Dir(src_dir) => {
                ensure_snapshot_component_dir(src_dir, rel_path)?;
            }
            ExtraOutputSnapshot::Absent | ExtraOutputSnapshot::Symlink(_) => {}
        }
    }
    Ok(())
}

fn evaluate_task_order_with_snapshot_cache_inner<F>(
    cache: &mut BuildPrefixSnapshotCache,
    stats: &mut BuildSnapshotStats,
    req: &AcceleratedEvalRequest<'_>,
    mut remaining_runs: Option<&mut usize>,
    mut runner: F,
) -> Result<Option<TaskOrderEval>>
where
    F: FnMut(&[String], bool) -> Result<TaskOrderEval>,
{
    if req.snapshot.mode == SnapshotMode::None {
        if !try_consume_run(&mut remaining_runs) {
            return Ok(None);
        }
        stats.full_runs += 1;
        return runner(req.order, true).map(Some);
    }

    // Splitting into prefix + suffix costs two `--no-daemon` Gradle cold starts, so
    // unless an explicit lower threshold was configured, only split uncached prefixes
    // of length >= 3 while still reusing any already-cached prefix snapshot.
    let min_prefix_len = req.snapshot.threshold_steps.unwrap_or(3).max(1) as usize;
    let cache_lookup_min_len = req.snapshot.threshold_steps.unwrap_or(1).max(1) as usize;
    let req_ctx = SnapshotCacheContext::from_request(req)?;
    let requires_unsplit_turbo_confirm = req.snapshot.mode == SnapshotMode::Turbo;
    let min_cache_hit_suffix_budget = if requires_unsplit_turbo_confirm { 2 } else { 1 };
    let min_split_budget = if requires_unsplit_turbo_confirm { 3 } else { 2 };

    while let Some((entry, k)) = cache.find_longest_entry(req.order, cache_lookup_min_len, Some(&req_ctx)) {
        let snap = entry.snapshot.clone();
        let cached_eval = entry.cached_eval.clone();
        if validate_snapshot_artifacts_exist(&snap).is_err() {
            cache.invalidate_entry(&snap, &req_ctx);
            continue;
        }
        if k == req.order.len() && cached_eval.is_none() {
            // A captured snapshot of the whole order with no recorded evaluation is no evidence
            // of pass or fail: run the order cold (clean build dir, full task list).
            if !try_consume_run(&mut remaining_runs) {
                return Ok(None);
            }
            stats.full_runs += 1;
            return runner(req.order, true).map(Some);
        }
        let can_afford_cache_hit_suffix = remaining_runs
            .as_ref()
            .is_none_or(|rem| **rem >= min_cache_hit_suffix_budget);
        if k == req.order.len() || can_afford_cache_hit_suffix {
            if k < req.order.len() && !try_consume_run(&mut remaining_runs) {
                return Ok(None);
            }
            let outcome = cache.restore_prefix_snapshot(&snap, req.project_dir)?;
            stats.prefix_hits += 1;
            stats.cow_clones += 1;
            stats.suffix_only_runs += 1;
            stats.total_clone_ms += outcome.duration_ms;

            if k == req.order.len() {
                let output_hashes = if !req.output_files.is_empty() {
                    hash_output_files(req.project_dir, req.output_files)?
                } else {
                    cached_eval
                        .as_ref()
                        .map(|e| e.output_hashes.clone())
                        .unwrap_or_default()
                };
                return Ok(Some(TaskOrderEval {
                    passed: cached_eval.as_ref().is_some_and(|e| e.passed),
                    output_hashes,
                    excerpt: String::new(),
                }));
            }

            let suffix_eval = runner(&req.order[k..], false)?;
            return maybe_confirm_unsplit_turbo_eval(
                req,
                stats,
                &mut remaining_runs,
                suffix_eval,
                &mut runner,
            );
        }
        break;
    }

    let can_afford_split = remaining_runs
        .as_ref()
        .is_none_or(|rem| **rem >= min_split_budget);
    if req.order.len() >= 2 && can_afford_split {
        let k = (req.order.len() / 2).max(1);
        if k >= min_prefix_len {
            if !try_consume_run(&mut remaining_runs) {
                return Ok(None);
            }
            let prefix = &req.order[0..k];
            stats.full_runs += 1;
            let prefix_eval = runner(prefix, true)?;
            if !prefix_eval.passed {
                return maybe_confirm_unsplit_turbo_eval(
                    req,
                    stats,
                    &mut remaining_runs,
                    prefix_eval,
                    &mut runner,
                );
            }

            let build_dir = req.project_dir.join("build");
            let gradle_dir = req.project_dir.join(".gradle");
            let gradle_opt = if gradle_dir.is_dir() {
                Some(gradle_dir.as_path())
            } else {
                None
            };
            let snap = cache.capture_prefix_snapshot_with_context(
                prefix,
                &build_dir,
                gradle_opt,
                req.output_files,
                req_ctx,
                Some(prefix_eval),
            )?;
            stats.cow_clones += 1;
            stats.total_clone_ms += snap.created_duration_ms;

            if !try_consume_run(&mut remaining_runs) {
                return Ok(None);
            }
            let suffix_eval = runner(&req.order[k..], false)?;
            return maybe_confirm_unsplit_turbo_eval(
                req,
                stats,
                &mut remaining_runs,
                suffix_eval,
                &mut runner,
            );
        }
    }

    if !try_consume_run(&mut remaining_runs) {
        return Ok(None);
    }
    stats.full_runs += 1;
    runner(req.order, true).map(Some)
}

// ---------------------------------------------------------------------------
// 2. Opt-In VM Allowlist (`verify-inputs --vm`) & `--vm-offline` Isolation
// ---------------------------------------------------------------------------

/// Host-to-VM allowlist mount specification for VM-isolated `verify-inputs`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VmAllowlistMountSpec {
    pub host_path: PathBuf,
    pub vm_path: PathBuf,
    pub read_only: bool,
}

/// Execution plan produced by [`build_vm_verify_inputs_plan`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VmVerifyInputsPlan {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vm_runtime: Option<MacosVmRuntime>,
    pub vm_name: String,
    pub mounts: Vec<VmAllowlistMountSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linux_jdk_home: Option<PathBuf>,
    pub command: SnapshotCommandSpec,
}

const GRADLE_SCAFFOLD_ALLOWLIST: &[&str] = &[
    "gradlew",
    "gradlew.bat",
    "gradle",
    "settings.gradle",
    "settings.gradle.kts",
    "build.gradle",
    "build.gradle.kts",
    "gradle.properties",
];

fn host_os_label() -> &'static str {
    if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else {
        std::env::consts::OS
    }
}

fn is_macos_label(host_os: &str) -> bool {
    matches!(
        host_os.trim().to_ascii_lowercase().as_str(),
        "macos" | "darwin" | "mac"
    )
}

fn probe_capability_snapshot(prober: &dyn CapabilityProber, host_os: &str, host_arch: JdkArch) -> CapabilitySnapshot {
    CapabilitySnapshot {
        host_os: host_os.to_string(),
        host_arch,
        criu_available: prober.probe_tool("criu").available,
        limactl_available: prober.probe_tool("limactl").available,
        apple_container_available: prober.probe_tool("container").available,
        vfkit_available: prober.probe_tool("vfkit").available,
        colima_available: prober.probe_tool("colima").available,
        firecracker_available: prober.probe_tool("firecracker").available,
        cow_fs_supported: false,
        lima_instances: prober.list_lima_instances(),
    }
}

fn is_windows_origin_path(raw: &str) -> bool {
    if cfg!(windows) {
        return true;
    }
    let b = raw.as_bytes();
    if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/') {
        return true;
    }
    if let Some(rest) = raw.strip_prefix("\\\\") {
        if !rest.is_empty() && !rest.starts_with('\\') && rest.contains('\\') {
            return true;
        }
    }
    false
}

fn normalize_slash(raw: &str) -> String {
    let converted = if is_windows_origin_path(raw) {
        std::borrow::Cow::Owned(raw.replace('\\', "/"))
    } else {
        std::borrow::Cow::Borrowed(raw)
    };
    let mut s = converted.as_ref();
    while let Some(rest) = s.strip_prefix("./") {
        s = rest;
    }
    s.to_string()
}

fn collect_allowlist_mounts(
    project_dir: &Path,
    declared_inputs: &[String],
    vm_workspace: &Path,
) -> Vec<VmAllowlistMountSpec> {
    let mut seen_ro = BTreeSet::new();
    let mut mounts = Vec::new();

    for scaffold in GRADLE_SCAFFOLD_ALLOWLIST {
        let host_path = project_dir.join(scaffold);
        if host_path.exists() && seen_ro.insert((*scaffold).to_string()) {
            mounts.push(VmAllowlistMountSpec {
                host_path,
                vm_path: vm_workspace.join(scaffold),
                read_only: true,
            });
        }
    }

    for raw in declared_inputs {
        let raw_path = Path::new(raw);
        let (host_path, rel_key) = if raw_path.is_absolute() {
            if let Ok(rel) = raw_path.strip_prefix(project_dir) {
                let rel_s = normalize_slash(&rel.to_string_lossy());
                (raw_path.to_path_buf(), rel_s)
            } else {
                (raw_path.to_path_buf(), normalize_slash(raw))
            }
        } else {
            let rel_s = normalize_slash(raw);
            (project_dir.join(&rel_s), rel_s)
        };
        if !rel_key.is_empty() && seen_ro.insert(rel_key.clone()) {
            let vm_path = if Path::new(&rel_key).is_absolute() {
                PathBuf::from(&rel_key)
            } else {
                vm_workspace.join(&rel_key)
            };
            mounts.push(VmAllowlistMountSpec {
                host_path,
                vm_path,
                read_only: true,
            });
        }
    }

    if mounts.is_empty() {
        mounts.push(VmAllowlistMountSpec {
            host_path: project_dir.to_path_buf(),
            vm_path: vm_workspace.to_path_buf(),
            read_only: true,
        });
    }

    mounts.push(VmAllowlistMountSpec {
        host_path: project_dir.join("build"),
        vm_path: vm_workspace.join("build"),
        read_only: false,
    });

    mounts
}

fn gradlew_command_args(task: &str, gradle_args: &[String]) -> Vec<String> {
    let mut args = vec![
        task.to_string(),
        "--no-daemon".to_string(),
        "--max-workers=2".to_string(),
    ];
    args.extend(gradle_args.iter().cloned());
    args
}

/// Build an allowlist-mounted VM execution plan for `verify-inputs --vm` using
/// the current host OS and architecture.
pub fn build_vm_verify_inputs_plan(
    project_dir: &Path,
    task: &str,
    declared_inputs: &[String],
    gradle_args: &[String],
    criu_vm: Option<&str>,
    prober: &dyn CapabilityProber,
    toolchains_root: &Path,
) -> Result<VmVerifyInputsPlan> {
    build_vm_verify_inputs_plan_for_host(
        project_dir,
        task,
        declared_inputs,
        gradle_args,
        criu_vm,
        prober,
        toolchains_root,
        host_os_label(),
        JdkArch::host_default(),
    )
}

/// Deterministic cross-platform builder for [`build_vm_verify_inputs_plan`].
#[allow(clippy::too_many_arguments)]
pub fn build_vm_verify_inputs_plan_for_host(
    project_dir: &Path,
    task: &str,
    declared_inputs: &[String],
    gradle_args: &[String],
    criu_vm: Option<&str>,
    prober: &dyn CapabilityProber,
    toolchains_root: &Path,
    host_os: &str,
    host_arch: JdkArch,
) -> Result<VmVerifyInputsPlan> {
    if !project_dir.is_dir() {
        bail!("project_dir '{}' is not a directory", project_dir.display());
    }
    if task.trim().is_empty() {
        bail!("verify-inputs --vm requires a non-empty task name");
    }

    let vm_name = criu_vm
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_CRIU_VM_NAME)
        .to_string();
    let vm_workspace = Path::new(DEFAULT_VM_WORKSPACE);
    let mut mounts = collect_allowlist_mounts(project_dir, declared_inputs, vm_workspace);
    let inner_args = gradlew_command_args(task, gradle_args);

    if is_macos_label(host_os) {
        let cap = probe_capability_snapshot(prober, host_os, host_arch);
        let runtime = select_macos_vm_runtime_from_probe(&cap).ok_or_else(|| {
            anyhow!(
                "no macOS Linux-VM runtime found (checked limactl, container, vfkit, colima); install Lima (`brew install lima`)"
            )
        })?;
        let linux_jdk = select_linux_jdk_for_vm(toolchains_root, host_arch, None, None)?;
        mounts.push(VmAllowlistMountSpec {
            host_path: toolchains_root.to_path_buf(),
            vm_path: PathBuf::from(DEFAULT_VM_TOOLCHAINS_ROOT),
            read_only: true,
        });

        let inner_cmd = SnapshotCommandSpec {
            program: vm_workspace.join("gradlew").display().to_string(),
            args: inner_args,
            env: Vec::new(),
            cwd: Some(project_dir.to_path_buf()),
        };
        let command = build_vm_bridge_command(
            runtime,
            &vm_name,
            &inner_cmd,
            project_dir,
            vm_workspace,
            &linux_jdk,
        );
        Ok(VmVerifyInputsPlan {
            vm_runtime: Some(runtime),
            vm_name,
            mounts,
            linux_jdk_home: Some(linux_jdk.java_home),
            command,
        })
    } else {
        let gradlew = project_dir.join("gradlew");
        let command = if prober.probe_tool("bwrap").available {
            let mut args = vec![
                "--ro-bind".to_string(),
                "/".to_string(),
                "/".to_string(),
                "--dev".to_string(),
                "/dev".to_string(),
                "--proc".to_string(),
                "/proc".to_string(),
                "--tmpfs".to_string(),
                project_dir.display().to_string(),
            ];
            for m in &mounts {
                let flag = if m.read_only { "--ro-bind" } else { "--bind" };
                if m.host_path.exists() || !m.read_only {
                    args.push(flag.to_string());
                    args.push(m.host_path.display().to_string());
                    args.push(m.host_path.display().to_string());
                }
            }
            args.push(gradlew.display().to_string());
            args.extend(inner_args);
            SnapshotCommandSpec {
                program: "bwrap".to_string(),
                args,
                env: Vec::new(),
                cwd: Some(project_dir.to_path_buf()),
            }
        } else {
            SnapshotCommandSpec {
                program: gradlew.display().to_string(),
                args: inner_args,
                env: Vec::new(),
                cwd: Some(project_dir.to_path_buf()),
            }
        };

        Ok(VmVerifyInputsPlan {
            vm_runtime: None,
            vm_name,
            mounts,
            linux_jdk_home: None,
            command,
        })
    }
}

fn run_snapshot_command(spec: &SnapshotCommandSpec) -> Result<GradleInvocationOutput> {
    let mut cmd = Command::new(&spec.program);
    cmd.args(&spec.args);
    for (k, v) in &spec.env {
        cmd.env(k, v);
    }
    if let Some(cwd) = &spec.cwd {
        cmd.current_dir(cwd);
    }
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

/// Build the VM allowlist plan for `verify-inputs --vm` and execute it using
/// `runner` (enables deterministic unit testing without spawning a real VM).
#[allow(clippy::too_many_arguments)]
pub fn execute_vm_verify_inputs_with<F>(
    project_dir: &Path,
    task: &str,
    declared_inputs: &[String],
    gradle_args: &[String],
    criu_vm: Option<&str>,
    prober: &dyn CapabilityProber,
    toolchains_root: &Path,
    mut runner: F,
) -> Result<GradleInvocationOutput>
where
    F: FnMut(&VmVerifyInputsPlan) -> Result<GradleInvocationOutput>,
{
    let plan = build_vm_verify_inputs_plan(
        project_dir,
        task,
        declared_inputs,
        gradle_args,
        criu_vm,
        prober,
        toolchains_root,
    )?;
    runner(&plan)
}

/// Execute `verify-inputs --vm` against the live host / VM runtime.
pub fn execute_vm_verify_inputs(
    project_dir: &Path,
    task: &str,
    declared_inputs: &[String],
    gradle_args: &[String],
    criu_vm: Option<&str>,
    toolchains_root: &Path,
) -> Result<GradleInvocationOutput> {
    execute_vm_verify_inputs_with(
        project_dir,
        task,
        declared_inputs,
        gradle_args,
        criu_vm,
        &HostCapabilityProber,
        toolchains_root,
        |plan| run_snapshot_command(&plan.command),
    )
}

/// Single phase command within a two-phase `--vm-offline` build plan.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OfflinePhaseCommand {
    pub phase: &'static str,
    pub command: SnapshotCommandSpec,
}

/// Build the two-phase `--vm-offline` execution plan:
/// 1. `"warmup"`: dependency resolution / `--dry-run` with network enabled.
/// 2. `"offline_isolated"`: network-namespace isolation (`unshare -rn` keeping
///    `lo` up, bridged via `limactl shell <vm>` on macOS) + `--offline --no-daemon --max-workers=2`.
pub fn build_vm_offline_plan(
    project_dir: &Path,
    gradlew_name: &str,
    gradle_args: &[String],
    use_vm: bool,
    criu_vm: Option<&str>,
    prober: &dyn CapabilityProber,
    toolchains_root: &Path,
) -> Result<(OfflinePhaseCommand, OfflinePhaseCommand)> {
    build_vm_offline_plan_for_host(
        project_dir,
        gradlew_name,
        gradle_args,
        use_vm,
        criu_vm,
        prober,
        toolchains_root,
        host_os_label(),
        JdkArch::host_default(),
    )
}

/// Deterministic cross-platform builder for [`build_vm_offline_plan`].
#[allow(clippy::too_many_arguments)]
pub fn build_vm_offline_plan_for_host(
    project_dir: &Path,
    gradlew_name: &str,
    gradle_args: &[String],
    use_vm: bool,
    criu_vm: Option<&str>,
    prober: &dyn CapabilityProber,
    toolchains_root: &Path,
    host_os: &str,
    host_arch: JdkArch,
) -> Result<(OfflinePhaseCommand, OfflinePhaseCommand)> {
    if !project_dir.is_dir() {
        bail!("project_dir '{}' is not a directory", project_dir.display());
    }
    let gw_name = if gradlew_name.trim().is_empty() {
        "gradlew"
    } else {
        gradlew_name.trim()
    };

    let mut warmup_args = gradle_args.to_vec();
    if !warmup_args.iter().any(|a| a == "--dry-run") {
        warmup_args.push("--dry-run".to_string());
    }
    if !warmup_args.iter().any(|a| a == "--no-daemon") {
        warmup_args.push("--no-daemon".to_string());
    }
    if !warmup_args.iter().any(|a| a.starts_with("--max-workers")) {
        warmup_args.push("--max-workers=2".to_string());
    }

    let mut offline_gradle_args = gradle_args.to_vec();
    for flag in ["--offline", "--no-daemon", "--max-workers=2"] {
        if !offline_gradle_args.iter().any(|a| a == flag) {
            offline_gradle_args.push(flag.to_string());
        }
    }

    let vm_name = criu_vm
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_CRIU_VM_NAME);
    let vm_workspace = Path::new(DEFAULT_VM_WORKSPACE);

    if use_vm && is_macos_label(host_os) {
        let cap = probe_capability_snapshot(prober, host_os, host_arch);
        let runtime = select_macos_vm_runtime_from_probe(&cap).ok_or_else(|| {
            anyhow!(
                "no macOS Linux-VM runtime found for --vm-offline; install Lima (`brew install lima`)"
            )
        })?;
        let linux_jdk = select_linux_jdk_for_vm(toolchains_root, host_arch, None, None)?;
        let vm_gradlew = vm_workspace.join(gw_name).display().to_string();

        let warmup_inner = SnapshotCommandSpec {
            program: vm_gradlew.clone(),
            args: warmup_args,
            env: Vec::new(),
            cwd: Some(project_dir.to_path_buf()),
        };
        let warmup_cmd = build_vm_bridge_command(
            runtime,
            vm_name,
            &warmup_inner,
            project_dir,
            vm_workspace,
            &linux_jdk,
        );

        let mut unshare_args = vec![
            "-rn".to_string(),
            "sh".to_string(),
            "-c".to_string(),
            "ip link set lo up 2>/dev/null || true; exec \"$@\"".to_string(),
            "_".to_string(),
            vm_gradlew,
        ];
        unshare_args.extend(offline_gradle_args);
        let offline_inner = SnapshotCommandSpec {
            program: "unshare".to_string(),
            args: unshare_args,
            env: Vec::new(),
            cwd: Some(project_dir.to_path_buf()),
        };
        let offline_cmd = build_vm_bridge_command(
            runtime,
            vm_name,
            &offline_inner,
            project_dir,
            vm_workspace,
            &linux_jdk,
        );

        return Ok((
            OfflinePhaseCommand {
                phase: "warmup",
                command: warmup_cmd,
            },
            OfflinePhaseCommand {
                phase: "offline_isolated",
                command: offline_cmd,
            },
        ));
    }

    if is_macos_label(host_os) && !use_vm && !prober.probe_tool("unshare").available {
        bail!(
            "--vm-offline network isolation on macOS requires `--vm` (Lima Linux VM with `unshare -rn`)"
        );
    }

    let host_gradlew = project_dir.join(gw_name).display().to_string();
    let warmup_cmd = SnapshotCommandSpec {
        program: host_gradlew.clone(),
        args: warmup_args,
        env: Vec::new(),
        cwd: Some(project_dir.to_path_buf()),
    };

    let mut unshare_args = vec![
        "-rn".to_string(),
        "sh".to_string(),
        "-c".to_string(),
        "ip link set lo up 2>/dev/null || true; exec \"$@\"".to_string(),
        "_".to_string(),
        host_gradlew,
    ];
    unshare_args.extend(offline_gradle_args);
    let offline_cmd = SnapshotCommandSpec {
        program: "unshare".to_string(),
        args: unshare_args,
        env: Vec::new(),
        cwd: Some(project_dir.to_path_buf()),
    };

    Ok((
        OfflinePhaseCommand {
            phase: "warmup",
            command: warmup_cmd,
        },
        OfflinePhaseCommand {
            phase: "offline_isolated",
            command: offline_cmd,
        },
    ))
}

fn looks_like_network_access_error(stdout: &str, stderr: &str) -> bool {
    let combined = format!("{stdout}\n{stderr}").to_ascii_lowercase();
    const PATTERNS: &[&str] = &[
        "network is unreachable",
        "no route to host",
        "unknownhostexception",
        "temporary failure in name resolution",
        "no cached version",
        "available for offline mode",
        "could not resolve",
        "connection refused",
        "connectexception",
    ];
    PATTERNS.iter().any(|p| combined.contains(p))
}

/// Execute the two-phase `--vm-offline` build plan (`warmup` then `offline_isolated`)
/// via `runner`, failing explicitly if warmup fails or if the isolated offline
/// build fails / attempts network access.
pub fn execute_offline_build_with<F>(
    warmup: &OfflinePhaseCommand,
    offline: &OfflinePhaseCommand,
    mut runner: F,
) -> Result<GradleInvocationOutput>
where
    F: FnMut(&OfflinePhaseCommand) -> Result<GradleInvocationOutput>,
{
    let warm_out = runner(warmup)?;
    if warm_out.exit_code != 0 {
        bail!(
            "offline-build warmup phase '{}' failed with exit code {}: {}",
            warmup.phase,
            warm_out.exit_code,
            build_error_excerpt(warm_out.stdout.as_bytes(), warm_out.stderr.as_bytes())
        );
    }

    let offline_out = runner(offline)?;
    let net_err = looks_like_network_access_error(&offline_out.stdout, &offline_out.stderr);
    if offline_out.exit_code != 0 || net_err {
        let reason = if net_err {
            "build attempted network access in isolated offline namespace"
        } else {
            "isolated offline build returned non-zero exit code"
        };
        bail!(
            "offline-build isolated phase '{}' failed ({}, exit code {}): {}",
            offline.phase,
            reason,
            offline_out.exit_code,
            build_error_excerpt(offline_out.stdout.as_bytes(), offline_out.stderr.as_bytes())
        );
    }

    Ok(offline_out)
}

// ---------------------------------------------------------------------------
// 3. BuildFS-Style Syscall Trace Auditor (`build syscalls`)
// ---------------------------------------------------------------------------

/// Filesystem syscall operation observed during a traced build.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuildSyscallOp {
    OpenRead,
    OpenWrite,
    Rename,
    Unlink,
}

/// Single parsed filesystem syscall event from `strace`, `dtruss`, or JSON logs.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BuildSyscallEvent {
    pub op: BuildSyscallOp,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dst_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unresolved_dirfd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dst_unresolved_dirfd: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub nofollow_leaf: bool,
    pub raw_line: String,
}

fn has_syscall_flag(expr: &str, flag: &str) -> bool {
    expr.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .any(|tok| tok == flag)
}

fn is_open_nofollow_flags(flags: &str) -> bool {
    has_syscall_flag(flags, "O_PATH") && has_syscall_flag(flags, "O_NOFOLLOW")
}

fn unescape_trace_path(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] != b'\\' {
            out.push(bytes[i]);
            i += 1;
            continue;
        }
        if i + 1 >= bytes.len() {
            out.push(b'\\');
            break;
        }
        let next = bytes[i + 1];
        match next {
            b'0'..=b'7' => {
                let mut val = (next - b'0') as u16;
                let mut consumed = 1usize;
                while consumed < 3 && i + 1 + consumed < bytes.len() {
                    let b = bytes[i + 1 + consumed];
                    if !(b'0'..=b'7').contains(&b) {
                        break;
                    }
                    let next_val = val * 8 + (b - b'0') as u16;
                    if next_val > 0xFF {
                        break;
                    }
                    val = next_val;
                    consumed += 1;
                }
                if val != 0 {
                    out.push(val as u8);
                }
                i += 1 + consumed;
            }
            b'x' => {
                let hex_val = |b: u8| -> Option<u8> {
                    match b {
                        b'0'..=b'9' => Some(b - b'0'),
                        b'a'..=b'f' => Some(b - b'a' + 10),
                        b'A'..=b'F' => Some(b - b'A' + 10),
                        _ => None,
                    }
                };
                if let Some(d1) = bytes.get(i + 2).copied().and_then(hex_val) {
                    let (val, consumed) =
                        if let Some(d2) = bytes.get(i + 3).copied().and_then(hex_val) {
                            ((d1 << 4) | d2, 2usize)
                        } else {
                            (d1, 1usize)
                        };
                    if val != 0 {
                        out.push(val);
                    }
                    i += 2 + consumed;
                } else {
                    out.push(b'\\');
                    out.push(b'x');
                    i += 2;
                }
            }
            b'a' => {
                out.push(0x07);
                i += 2;
            }
            b'b' => {
                out.push(0x08);
                i += 2;
            }
            b'e' => {
                out.push(0x1B);
                i += 2;
            }
            b'f' => {
                out.push(0x0C);
                i += 2;
            }
            b'n' => {
                out.push(b'\n');
                i += 2;
            }
            b'r' => {
                out.push(b'\r');
                i += 2;
            }
            b't' => {
                out.push(b'\t');
                i += 2;
            }
            b'v' => {
                out.push(0x0B);
                i += 2;
            }
            b'\\' => {
                out.push(b'\\');
                i += 2;
            }
            b'"' => {
                out.push(b'"');
                i += 2;
            }
            b'\'' => {
                out.push(b'\'');
                i += 2;
            }
            b'?' => {
                out.push(b'?');
                i += 2;
            }
            other => {
                out.push(b'\\');
                out.push(other);
                i += 2;
            }
        }
    }
    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

fn extract_quoted_strings(arg_slice: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = arg_slice.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            let start = i + 1;
            let mut j = start;
            while j < bytes.len() {
                if bytes[j] == b'\\' {
                    if j + 1 < bytes.len() {
                        j += 2;
                    } else {
                        j += 1;
                        break;
                    }
                    continue;
                }
                if bytes[j] == b'"' {
                    break;
                }
                j += 1;
            }
            out.push(unescape_trace_path(&arg_slice[start..j]));
            i = if j < bytes.len() { j + 1 } else { j };
        } else {
            i += 1;
        }
    }
    out
}

fn is_write_open_flags(flags_str: &str) -> bool {
    let upper = flags_str.to_ascii_uppercase();
    if upper.contains("O_WRONLY")
        || upper.contains("O_RDWR")
        || upper.contains("O_CREAT")
        || upper.contains("O_TRUNC")
        || upper.contains("O_APPEND")
    {
        return true;
    }
    // Support numeric dtruss/hex/octal flags (low 2 bits: 1 = O_WRONLY, 2 = O_RDWR).
    for token in flags_str.split(|c: char| !c.is_ascii_alphanumeric() && c != 'x' && c != 'X') {
        let t = token.trim();
        if t.is_empty() {
            continue;
        }
        let parsed = if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
            u64::from_str_radix(hex, 16).ok()
        } else if t.chars().all(|c| c.is_ascii_digit()) {
            t.parse::<u64>().ok()
        } else {
            None
        };
        if let Some(val) = parsed {
            if (val & 0x3) != 0 {
                return true;
            }
        }
    }
    false
}

fn has_negative_return(after_paren: &str) -> bool {
    let trimmed = after_paren.trim();
    if let Some(rest) = trimmed.strip_prefix('=') {
        let rest_trim = rest.trim_start();
        return rest_trim.starts_with("-1") || rest_trim.starts_with('?');
    }
    false
}

fn split_top_level_args(args_str: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut escape = false;
    let mut brace_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut angle_depth = 0usize;
    let mut prev_ch: Option<char> = None;
    for ch in args_str.chars() {
        if escape {
            cur.push(ch);
            escape = false;
            prev_ch = Some(ch);
            continue;
        }
        if ch == '\\' && in_quotes {
            cur.push(ch);
            escape = true;
            prev_ch = Some(ch);
            continue;
        }
        if ch == '"' {
            in_quotes = !in_quotes;
            cur.push(ch);
            prev_ch = Some(ch);
            continue;
        }
        if !in_quotes {
            match ch {
                '{' => brace_depth += 1,
                '}' => brace_depth = brace_depth.saturating_sub(1),
                '[' => bracket_depth += 1,
                ']' => bracket_depth = bracket_depth.saturating_sub(1),
                '<' if prev_ch.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_') => {
                    angle_depth += 1;
                }
                '>' => angle_depth = angle_depth.saturating_sub(1),
                ',' if brace_depth == 0 && bracket_depth == 0 && angle_depth == 0 => {
                    parts.push(cur.trim().to_string());
                    cur.clear();
                    prev_ch = Some(ch);
                    continue;
                }
                _ => {}
            }
        }
        cur.push(ch);
        prev_ch = Some(ch);
    }
    if !cur.trim().is_empty() {
        parts.push(cur.trim().to_string());
    }
    parts
}

fn extract_first_quoted_string(arg: &str) -> Option<String> {
    extract_quoted_strings(arg).into_iter().next()
}

fn is_trace_abs_path(path: &str) -> bool {
    if cfg!(windows) {
        let bytes = path.as_bytes();
        path.starts_with('/')
            || path.starts_with('\\')
            || (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
    } else {
        path.starts_with('/') || is_windows_origin_path(path)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum PidCwd {
    /// Relative to the traced process's initial working directory (project root when empty).
    RelFromRoot(String),
    /// Explicit absolute working directory set by `chdir("/...")` or `fchdir(fd</...>)`.
    Absolute(String),
    /// Unknown working directory (e.g. unannotated `fchdir(fd)`).
    Unresolved(String),
}

impl Default for PidCwd {
    fn default() -> Self {
        Self::RelFromRoot(String::new())
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct FsCwdState {
    cwd: PidCwd,
    explicitly_set_seq: u64,
    orphan_created: bool,
}

fn compose_orphan_cwd(parent: &PidCwd, child: &PidCwd) -> PidCwd {
    match child {
        PidCwd::Absolute(_) | PidCwd::Unresolved(_) => child.clone(),
        PidCwd::RelFromRoot(rel) if rel.is_empty() => parent.clone(),
        PidCwd::RelFromRoot(rel) => match parent {
            PidCwd::Absolute(abs) => {
                let joined = normalize_preserving_parent_dirs(&Path::new(abs).join(rel));
                PidCwd::Absolute(normalize_slash(&joined.to_string_lossy()))
            }
            PidCwd::RelFromRoot(p_rel) => {
                let base = if p_rel.is_empty() {
                    PathBuf::from(rel)
                } else {
                    Path::new(p_rel).join(rel)
                };
                let norm =
                    normalize_slash(&normalize_preserving_parent_dirs(&base).to_string_lossy());
                let clean = if norm == "." { String::new() } else { norm };
                PidCwd::RelFromRoot(clean)
            }
            PidCwd::Unresolved(reason) => PidCwd::Unresolved(reason.clone()),
        },
    }
}

struct TraceCwdTracker {
    next_fs_id: usize,
    next_seq: u64,
    pid_to_fs: BTreeMap<String, usize>,
    fs_cwds: BTreeMap<usize, FsCwdState>,
}

impl TraceCwdTracker {
    fn new() -> Self {
        Self {
            next_fs_id: 1,
            next_seq: 0,
            pid_to_fs: BTreeMap::new(),
            fs_cwds: BTreeMap::new(),
        }
    }

    fn current_seq(&self) -> u64 {
        self.next_seq
    }

    fn bump_seq(&mut self) -> u64 {
        self.next_seq += 1;
        self.next_seq
    }

    fn has_pid(&self, pid: &str) -> bool {
        self.pid_to_fs.contains_key(pid)
    }

    fn ensure_fs_id(&mut self, pid: &str) -> usize {
        if let Some(&id) = self.pid_to_fs.get(pid) {
            return id;
        }
        let id = self.next_fs_id;
        self.next_fs_id += 1;
        self.pid_to_fs.insert(pid.to_string(), id);
        self.fs_cwds.insert(
            id,
            FsCwdState {
                cwd: PidCwd::default(),
                explicitly_set_seq: 0,
                orphan_created: true,
            },
        );
        id
    }

    fn cwd_for_pid(&mut self, pid: &str) -> PidCwd {
        let id = self.ensure_fs_id(pid);
        self.fs_cwds.get(&id).map(|s| s.cwd.clone()).unwrap_or_default()
    }

    fn set_cwd_for_id(&mut self, id: usize, cwd: PidCwd) {
        let seq = self.bump_seq();
        let orphan_created = self.fs_cwds.get(&id).is_some_and(|s| s.orphan_created);
        self.fs_cwds.insert(
            id,
            FsCwdState {
                cwd,
                explicitly_set_seq: seq,
                orphan_created,
            },
        );
    }

    fn chdir(&mut self, pid: &str, raw_path: &str) {
        if raw_path.is_empty() {
            return;
        }
        let id = self.ensure_fs_id(pid);
        let next = if is_trace_abs_path(raw_path) {
            PidCwd::Absolute(normalize_slash(
                &normalize_preserving_parent_dirs(Path::new(raw_path)).to_string_lossy(),
            ))
        } else {
            match self
                .fs_cwds
                .get(&id)
                .map(|s| s.cwd.clone())
                .unwrap_or_default()
            {
                PidCwd::Absolute(abs) => {
                    let joined =
                        normalize_preserving_parent_dirs(&Path::new(&abs).join(raw_path));
                    PidCwd::Absolute(normalize_slash(&joined.to_string_lossy()))
                }
                PidCwd::RelFromRoot(rel) => {
                    let base = if rel.is_empty() {
                        PathBuf::from(raw_path)
                    } else {
                        Path::new(&rel).join(raw_path)
                    };
                    let norm = normalize_slash(
                        &normalize_preserving_parent_dirs(&base).to_string_lossy(),
                    );
                    let clean = if norm == "." { String::new() } else { norm };
                    PidCwd::RelFromRoot(clean)
                }
                PidCwd::Unresolved(reason) => PidCwd::Unresolved(reason),
            }
        };
        self.set_cwd_for_id(id, next);
    }

    fn fchdir(&mut self, pid: &str, fd_arg: Option<&str>, dir_base: Option<&str>) {
        let id = self.ensure_fs_id(pid);
        if let Some(dir) = dir_base.filter(|s| !s.is_empty()) {
            if is_trace_abs_path(dir) {
                let norm = normalize_slash(
                    &normalize_preserving_parent_dirs(Path::new(dir)).to_string_lossy(),
                );
                self.set_cwd_for_id(id, PidCwd::Absolute(norm));
                return;
            }
        }
        let raw_fd = fd_arg.map(str::trim).unwrap_or("");
        if let Some(annotated) = extract_angle_bracket_path(raw_fd) {
            if is_trace_abs_path(&annotated) {
                let norm = normalize_slash(
                    &normalize_preserving_parent_dirs(Path::new(&annotated)).to_string_lossy(),
                );
                self.set_cwd_for_id(id, PidCwd::Absolute(norm));
                return;
            }
        }
        let label = if raw_fd.is_empty() { "?" } else { raw_fd };
        self.set_cwd_for_id(id, PidCwd::Unresolved(format!("fchdir:{label}")));
    }

    fn inherit_fork(&mut self, parent_pid: &str, child_pid: &str, share_fs: bool) {
        if child_pid.is_empty() || child_pid == parent_pid {
            return;
        }
        let parent_fs_id = self.ensure_fs_id(parent_pid);
        if share_fs {
            self.pid_to_fs.insert(child_pid.to_string(), parent_fs_id);
        } else {
            let parent_cwd = self
                .fs_cwds
                .get(&parent_fs_id)
                .map(|s| s.cwd.clone())
                .unwrap_or_default();
            let child_fs_id = self.next_fs_id;
            self.next_fs_id += 1;
            self.pid_to_fs.insert(child_pid.to_string(), child_fs_id);
            self.fs_cwds.insert(
                child_fs_id,
                FsCwdState {
                    cwd: parent_cwd,
                    explicitly_set_seq: 0,
                    orphan_created: false,
                },
            );
        }
    }

    fn unify_resumed_clone_fs(&mut self, parent_pid: &str, child_pid: &str, clone_start_seq: u64) {
        if child_pid.is_empty() || child_pid == parent_pid {
            return;
        }
        let parent_fs_id = self.ensure_fs_id(parent_pid);
        let Some(&child_fs_id) = self.pid_to_fs.get(child_pid) else {
            self.pid_to_fs.insert(child_pid.to_string(), parent_fs_id);
            return;
        };
        if child_fs_id == parent_fs_id {
            return;
        }

        let parent_state = self.fs_cwds.get(&parent_fs_id).cloned().unwrap_or_default();
        let child_state = self.fs_cwds.get(&child_fs_id).cloned().unwrap_or_default();
        if child_state.explicitly_set_seq > clone_start_seq
            && child_state.explicitly_set_seq > parent_state.explicitly_set_seq
        {
            let resolved_child = if child_state.orphan_created {
                compose_orphan_cwd(&parent_state.cwd, &child_state.cwd)
            } else {
                child_state.cwd
            };
            self.fs_cwds.insert(
                parent_fs_id,
                FsCwdState {
                    cwd: resolved_child,
                    explicitly_set_seq: child_state.explicitly_set_seq,
                    orphan_created: parent_state.orphan_created,
                },
            );
        }

        for fs_id in self.pid_to_fs.values_mut() {
            if *fs_id == child_fs_id {
                *fs_id = parent_fs_id;
            }
        }
        self.fs_cwds.remove(&child_fs_id);
    }

    fn finalize_resumed_fork_without_clone_fs(
        &mut self,
        parent_pid: &str,
        child_pid: &str,
        fork_start_seq: u64,
    ) {
        if child_pid.is_empty() || child_pid == parent_pid {
            return;
        }
        let parent_fs_id = self.ensure_fs_id(parent_pid);
        let Some(&child_fs_id) = self.pid_to_fs.get(child_pid) else {
            self.inherit_fork(parent_pid, child_pid, false);
            return;
        };
        if child_fs_id == parent_fs_id {
            return;
        }
        let child_state = self.fs_cwds.get(&child_fs_id).cloned().unwrap_or_default();
        if !child_state.orphan_created {
            return;
        }
        let parent_cwd = self
            .fs_cwds
            .get(&parent_fs_id)
            .map(|s| s.cwd.clone())
            .unwrap_or_default();
        let next_cwd = if child_state.explicitly_set_seq > fork_start_seq {
            compose_orphan_cwd(&parent_cwd, &child_state.cwd)
        } else {
            parent_cwd
        };
        if let Some(st) = self.fs_cwds.get_mut(&child_fs_id) {
            st.cwd = next_cwd;
            st.orphan_created = false;
        }
    }
}

fn resolve_path_against_cwd(cwd: Option<&PidCwd>, raw_path: String) -> (String, Option<String>) {
    if raw_path.is_empty() || is_trace_abs_path(&raw_path) {
        return (raw_path, None);
    }
    match cwd {
        None => (raw_path, None),
        Some(PidCwd::RelFromRoot(rel)) if rel.is_empty() => (raw_path, None),
        Some(PidCwd::RelFromRoot(rel)) => {
            let joined = normalize_preserving_parent_dirs(&Path::new(rel).join(&raw_path));
            (normalize_slash(&joined.to_string_lossy()), None)
        }
        Some(PidCwd::Absolute(abs)) => {
            let joined = normalize_preserving_parent_dirs(&Path::new(abs).join(&raw_path));
            (normalize_slash(&joined.to_string_lossy()), None)
        }
        Some(PidCwd::Unresolved(reason)) => (raw_path, Some(reason.clone())),
    }
}

fn resolve_dir_base_and_pathname_with_cwd(
    base_dir: Option<&str>,
    dirfd_arg: Option<&str>,
    cwd: Option<&PidCwd>,
    raw_path: String,
) -> (String, Option<String>) {
    if raw_path.is_empty() || is_trace_abs_path(&raw_path) {
        return (raw_path, None);
    }
    if let Some(dir) = base_dir.filter(|s| !s.is_empty()) {
        if is_trace_abs_path(dir) {
            let joined = normalize_preserving_parent_dirs(&Path::new(dir).join(&raw_path));
            return (normalize_slash(&joined.to_string_lossy()), None);
        }
    }
    let Some(raw_fd) = dirfd_arg.map(str::trim).filter(|s| !s.is_empty()) else {
        return resolve_path_against_cwd(cwd, raw_path);
    };
    if let Some(annotated) = extract_angle_bracket_path(raw_fd) {
        if is_trace_abs_path(&annotated) {
            let joined =
                normalize_preserving_parent_dirs(&Path::new(&annotated).join(&raw_path));
            return (normalize_slash(&joined.to_string_lossy()), None);
        }
        return (raw_path, Some(raw_fd.to_string()));
    }
    if raw_fd == "AT_FDCWD" {
        return resolve_path_against_cwd(cwd, raw_path);
    }
    (raw_path, Some(raw_fd.to_string()))
}

fn resolve_dirfd_pathname_with_cwd(
    dirfd_arg: Option<&str>,
    cwd: Option<&PidCwd>,
    raw_path: String,
) -> (String, Option<String>) {
    resolve_dir_base_and_pathname_with_cwd(None, dirfd_arg, cwd, raw_path)
}

fn extract_angle_bracket_path(arg: &str) -> Option<String> {
    let start = arg.find('<')?;
    let rest = &arg[start + 1..];
    let end = rest.rfind('>')?;
    let inner = &rest[..end];
    if inner.is_empty() {
        None
    } else {
        Some(unescape_trace_path(inner))
    }
}

fn extract_return_fd_path(after_paren: &str) -> Option<String> {
    let rest = after_paren.trim().strip_prefix('=')?.trim_start();
    let digit_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digit_len == 0 {
        return None;
    }
    let after_fd = &rest[digit_len..];
    if !after_fd.starts_with('<') {
        return None;
    }
    let trimmed = after_fd.trim_end();
    let candidate = if let Some(dur_idx) = trimmed.rfind(" <") {
        let suffix = &trimmed[dur_idx + 2..];
        if let Some(dur) = suffix.strip_suffix('>') {
            if !dur.is_empty() && dur.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
                trimmed[..dur_idx].trim_end()
            } else {
                trimmed
            }
        } else {
            trimmed
        }
    } else {
        trimmed
    };
    let path = extract_angle_bracket_path(candidate)?;
    if is_trace_abs_path(&path) {
        Some(path)
    } else {
        None
    }
}

fn find_matching_close_paren(s: &str, open_idx: usize) -> Option<usize> {
    let mut in_quotes = false;
    let mut escape = false;
    let mut depth = 0usize;
    for (offset, ch) in s[open_idx..].char_indices() {
        if escape {
            escape = false;
            continue;
        }
        if ch == '\\' && in_quotes {
            escape = true;
            continue;
        }
        if ch == '"' {
            in_quotes = !in_quotes;
            continue;
        }
        if !in_quotes {
            if ch == '(' {
                depth += 1;
            } else if ch == ')' {
                depth -= 1;
                if depth == 0 {
                    return Some(open_idx + offset);
                }
            }
        }
    }
    None
}

fn extract_json_pid_string(obj: &serde_json::Map<String, Value>) -> String {
    match obj.get("pid").or_else(|| obj.get("tid")) {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn json_positive_pid_value(val: Option<&Value>) -> Option<String> {
    match val? {
        Value::Number(n) => n.as_u64().filter(|&v| v > 0).map(|v| v.to_string()),
        Value::String(s) => {
            let trimmed = s.trim();
            trimmed
                .parse::<u64>()
                .ok()
                .filter(|&v| v > 0)
                .map(|_| trimmed.to_string())
        }
        _ => None,
    }
}

fn parse_json_trace_item_with_state(
    item: &Value,
    cwd_tracker: &mut TraceCwdTracker,
) -> Option<BuildSyscallEvent> {
    let obj = item.as_object()?;
    if obj
        .get("ret")
        .or_else(|| obj.get("result"))
        .or_else(|| obj.get("rc"))
        .and_then(|v| v.as_i64())
        .is_some_and(|rc| rc < 0)
    {
        return None;
    }

    let pid_owned = extract_json_pid_string(obj);
    let pid = pid_owned.as_str();
    let raw_op = obj
        .get("op")
        .or_else(|| obj.get("syscall"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let op_lower = raw_op.to_ascii_lowercase();
    match op_lower.as_str() {
        "chdir" => {
            if let Some(p) = obj
                .get("path")
                .or_else(|| obj.get("dirPath"))
                .or_else(|| obj.get("dir_path"))
                .and_then(|v| v.as_str())
            {
                cwd_tracker.chdir(pid, p);
            }
            return None;
        }
        "fchdir" => {
            let dir_base = obj
                .get("dirPath")
                .or_else(|| obj.get("dir_path"))
                .or_else(|| obj.get("path"))
                .and_then(|v| v.as_str());
            let dirfd_arg = obj
                .get("dirfd")
                .or_else(|| obj.get("dirFd"))
                .or_else(|| obj.get("dir_fd"))
                .or_else(|| obj.get("fd"))
                .and_then(|v| v.as_str());
            cwd_tracker.fchdir(pid, dirfd_arg, dir_base);
            return None;
        }
        "clone" | "clone3" | "fork" | "vfork" => {
            if let Some(child_pid) = json_positive_pid_value(
                obj.get("childPid")
                    .or_else(|| obj.get("child_pid"))
                    .or_else(|| obj.get("ret"))
                    .or_else(|| obj.get("result"))
                    .or_else(|| obj.get("rc")),
            ) {
                let flags = obj.get("flags").and_then(|v| v.as_str()).unwrap_or("");
                cwd_tracker.inherit_fork(pid, &child_pid, flags.contains("CLONE_FS"));
            }
            return None;
        }
        _ => {}
    }

    let flags = obj
        .get("flags")
        .or_else(|| obj.get("how").and_then(|h| h.get("flags")))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let op = match op_lower.as_str() {
        "open_read" | "openread" | "read" => BuildSyscallOp::OpenRead,
        "open_write" | "openwrite" | "write" => BuildSyscallOp::OpenWrite,
        "rename" | "renameat" | "renameat2" => BuildSyscallOp::Rename,
        "unlink" | "unlinkat" => BuildSyscallOp::Unlink,
        "open" | "openat" | "openat2" | "open_nocancel" => {
            if !has_syscall_flag(flags, "O_PATH") && is_write_open_flags(flags) {
                BuildSyscallOp::OpenWrite
            } else {
                BuildSyscallOp::OpenRead
            }
        }
        "statx" | "newfstatat" | "fstatat" | "fstatat64" | "getdents64" | "execve" => {
            BuildSyscallOp::OpenRead
        }
        _ => return None,
    };
    let raw_path = obj
        .get("path")
        .or_else(|| obj.get("src"))
        .or_else(|| obj.get("srcPath"))
        .and_then(|v| v.as_str())?;
    let dir_base = obj
        .get("dirPath")
        .or_else(|| obj.get("dir_path"))
        .or_else(|| obj.get("cwd"))
        .and_then(|v| v.as_str());
    let dirfd_arg = obj
        .get("dirfd")
        .or_else(|| obj.get("dirFd"))
        .or_else(|| obj.get("dir_fd"))
        .and_then(|v| v.as_str());
    let cwd = cwd_tracker.cwd_for_pid(pid);
    let (path, unresolved_dirfd) = resolve_dir_base_and_pathname_with_cwd(
        dir_base,
        dirfd_arg,
        Some(&cwd),
        raw_path.to_string(),
    );

    let raw_dst_path = obj
        .get("dstPath")
        .or_else(|| obj.get("dst_path"))
        .or_else(|| obj.get("dst"))
        .and_then(|v| v.as_str());
    let dst_dir_base = obj
        .get("dstDirPath")
        .or_else(|| obj.get("dst_dir_path"))
        .or_else(|| obj.get("cwd"))
        .and_then(|v| v.as_str());
    let dst_dirfd_arg = obj
        .get("dstDirfd")
        .or_else(|| obj.get("dstDirFd"))
        .or_else(|| obj.get("dst_dirfd"))
        .and_then(|v| v.as_str());
    let (dst_path, dst_unresolved_dirfd) = match raw_dst_path {
        Some(raw_dst) => {
            let (resolved_dst, dst_fd) = resolve_dir_base_and_pathname_with_cwd(
                dst_dir_base,
                dst_dirfd_arg,
                Some(&cwd),
                raw_dst.to_string(),
            );
            (Some(resolved_dst), dst_fd)
        }
        None => (None, None),
    };
    let explicit_nofollow = obj
        .get("nofollow")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
        || obj
            .get("nofollowLeaf")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
    let nofollow_leaf = match op_lower.as_str() {
        "statx" | "newfstatat" | "fstatat" | "fstatat64" => {
            has_syscall_flag(flags, "AT_SYMLINK_NOFOLLOW") || explicit_nofollow
        }
        "open" | "openat" | "openat2" | "open_nocancel" => {
            is_open_nofollow_flags(flags) || explicit_nofollow
        }
        _ => false,
    };
    Some(BuildSyscallEvent {
        op,
        path,
        dst_path,
        unresolved_dirfd,
        dst_unresolved_dirfd,
        nofollow_leaf,
        raw_line: serde_json::to_string(item).unwrap_or_default(),
    })
}

fn parse_json_trace_array(raw: &str) -> Option<Vec<BuildSyscallEvent>> {
    let val: Value = serde_json::from_str(raw).ok()?;
    let arr = val.as_array()?;
    let mut cwd_tracker = TraceCwdTracker::new();
    let mut events = Vec::new();
    for item in arr {
        if let Some(ev) = parse_json_trace_item_with_state(item, &mut cwd_tracker) {
            events.push(ev);
        }
    }
    Some(events)
}

fn parse_positive_child_pid(after_paren: &str) -> Option<&str> {
    let trimmed = after_paren.trim();
    let rest = trimmed.strip_prefix('=')?.trim_start();
    let len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if len == 0 {
        return None;
    }
    let pid_str = &rest[..len];
    if pid_str.parse::<u64>().ok().is_some_and(|n| n > 0) {
        Some(pid_str)
    } else {
        None
    }
}

fn parse_trace_line_with_state(
    line: &str,
    pid_key: &str,
    resumed_start_seq: Option<u64>,
    cwd_tracker: &mut TraceCwdTracker,
) -> Option<BuildSyscallEvent> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }

    const SYSCALLS: &[&str] = &[
        "openat2(",
        "openat(",
        "open_nocancel(",
        "open(",
        "renameat2(",
        "renameat(",
        "rename(",
        "unlinkat(",
        "unlink(",
        "statx(",
        "newfstatat(",
        "fstatat64(",
        "fstatat(",
        "getdents64(",
        "execve(",
        "fchdir(",
        "chdir(",
        "clone3(",
        "clone(",
        "vfork(",
        "fork(",
    ];

    let mut matched: Option<(&str, usize)> = None;
    for &sc in SYSCALLS {
        if let Some(pos) = trimmed.find(sc) {
            let valid_boundary = pos == 0
                || !trimmed.as_bytes()[pos - 1].is_ascii_alphanumeric()
                    && trimmed.as_bytes()[pos - 1] != b'_';
            if valid_boundary && matched.is_none_or(|(_, best_pos)| pos < best_pos) {
                matched = Some((sc, pos));
            }
        }
    }
    let (sc_with_paren, pos) = matched?;
    let open_idx = pos + sc_with_paren.len() - 1;
    let close_idx = find_matching_close_paren(trimmed, open_idx)?;
    let after = &trimmed[close_idx + 1..];
    if has_negative_return(after) {
        return None;
    }

    let args_str = &trimmed[open_idx + 1..close_idx];
    let quoted = extract_quoted_strings(args_str);
    let parts = split_top_level_args(args_str);
    let sc_name = sc_with_paren.trim_end_matches('(');

    match sc_name {
        "chdir" => {
            let path = parts
                .first()
                .and_then(|p| extract_first_quoted_string(p))
                .or_else(|| quoted.first().cloned())?;
            cwd_tracker.chdir(pid_key, &path);
            None
        }
        "fchdir" => {
            cwd_tracker.fchdir(pid_key, parts.first().map(String::as_str), None);
            None
        }
        "clone" | "clone3" | "fork" | "vfork" => {
            if let Some(child_pid) = parse_positive_child_pid(after) {
                let share_fs = args_str.contains("CLONE_FS");
                if let Some(start_seq) = resumed_start_seq.filter(|_| cwd_tracker.has_pid(child_pid))
                {
                    if share_fs {
                        cwd_tracker.unify_resumed_clone_fs(pid_key, child_pid, start_seq);
                    } else {
                        cwd_tracker.finalize_resumed_fork_without_clone_fs(
                            pid_key, child_pid, start_seq,
                        );
                    }
                } else {
                    cwd_tracker.inherit_fork(pid_key, child_pid, share_fs);
                }
            }
            None
        }
        "open" | "open_nocancel" => {
            let (path, unresolved_dirfd) = if let Some(fd_path) = extract_return_fd_path(after) {
                (fd_path, None)
            } else {
                let raw_path = parts
                    .first()
                    .and_then(|p| extract_first_quoted_string(p))
                    .or_else(|| quoted.first().cloned())?;
                let cwd = cwd_tracker.cwd_for_pid(pid_key);
                resolve_path_against_cwd(Some(&cwd), raw_path)
            };
            let flags = parts.get(1).map(String::as_str).unwrap_or("");
            let op = if !has_syscall_flag(flags, "O_PATH") && is_write_open_flags(flags) {
                BuildSyscallOp::OpenWrite
            } else {
                BuildSyscallOp::OpenRead
            };
            Some(BuildSyscallEvent {
                op,
                path,
                dst_path: None,
                unresolved_dirfd,
                dst_unresolved_dirfd: None,
                nofollow_leaf: is_open_nofollow_flags(flags),
                raw_line: trimmed.to_string(),
            })
        }
        "openat" => {
            let (path, unresolved_dirfd) = if let Some(fd_path) = extract_return_fd_path(after) {
                (fd_path, None)
            } else {
                let raw_path = parts
                    .get(1)
                    .and_then(|p| extract_first_quoted_string(p))
                    .or_else(|| quoted.first().cloned())?;
                let cwd = cwd_tracker.cwd_for_pid(pid_key);
                resolve_dirfd_pathname_with_cwd(
                    parts.first().map(String::as_str),
                    Some(&cwd),
                    raw_path,
                )
            };
            let flags = parts.get(2).map(String::as_str).unwrap_or("");
            let op = if !has_syscall_flag(flags, "O_PATH") && is_write_open_flags(flags) {
                BuildSyscallOp::OpenWrite
            } else {
                BuildSyscallOp::OpenRead
            };
            Some(BuildSyscallEvent {
                op,
                path,
                dst_path: None,
                unresolved_dirfd,
                dst_unresolved_dirfd: None,
                nofollow_leaf: is_open_nofollow_flags(flags),
                raw_line: trimmed.to_string(),
            })
        }
        "openat2" => {
            let (path, unresolved_dirfd) = if let Some(fd_path) = extract_return_fd_path(after) {
                (fd_path, None)
            } else {
                let raw_path = parts
                    .get(1)
                    .and_then(|p| extract_first_quoted_string(p))
                    .or_else(|| quoted.first().cloned())?;
                let cwd = cwd_tracker.cwd_for_pid(pid_key);
                resolve_dirfd_pathname_with_cwd(
                    parts.first().map(String::as_str),
                    Some(&cwd),
                    raw_path,
                )
            };
            let raw_how = parts.get(2).map(String::as_str).unwrap_or("");
            let flags = if let Some(idx) = raw_how.find("flags=") {
                let after = &raw_how[idx + "flags=".len()..];
                after.split([',', '}']).next().unwrap_or(after).trim()
            } else {
                raw_how
            };
            let op = if !has_syscall_flag(flags, "O_PATH") && is_write_open_flags(flags) {
                BuildSyscallOp::OpenWrite
            } else {
                BuildSyscallOp::OpenRead
            };
            Some(BuildSyscallEvent {
                op,
                path,
                dst_path: None,
                unresolved_dirfd,
                dst_unresolved_dirfd: None,
                nofollow_leaf: is_open_nofollow_flags(flags),
                raw_line: trimmed.to_string(),
            })
        }
        "statx" | "newfstatat" | "fstatat" | "fstatat64" => {
            let dirfd = parts.first().map(String::as_str);
            let raw_path = parts
                .get(1)
                .and_then(|p| extract_first_quoted_string(p))
                .or_else(|| quoted.first().cloned())?;
            if raw_path.is_empty() {
                if args_str.contains("AT_EMPTY_PATH") {
                    if let Some(base) = dirfd.and_then(extract_angle_bracket_path) {
                        if is_trace_abs_path(&base) {
                            return Some(BuildSyscallEvent {
                                op: BuildSyscallOp::OpenRead,
                                path: normalize_slash(
                                    &normalize_preserving_parent_dirs(Path::new(&base))
                                        .to_string_lossy(),
                                ),
                                dst_path: None,
                                unresolved_dirfd: None,
                                dst_unresolved_dirfd: None,
                                nofollow_leaf: false,
                                raw_line: trimmed.to_string(),
                            });
                        }
                    }
                }
                return None;
            }
            let flags_expr = if sc_name == "statx" {
                parts.get(2).map(String::as_str).unwrap_or("")
            } else {
                parts.get(3).map(String::as_str).unwrap_or("")
            };
            let nofollow_leaf = has_syscall_flag(flags_expr, "AT_SYMLINK_NOFOLLOW");
            let cwd = cwd_tracker.cwd_for_pid(pid_key);
            let (path, unresolved_dirfd) =
                resolve_dirfd_pathname_with_cwd(dirfd, Some(&cwd), raw_path);
            Some(BuildSyscallEvent {
                op: BuildSyscallOp::OpenRead,
                path,
                dst_path: None,
                unresolved_dirfd,
                dst_unresolved_dirfd: None,
                nofollow_leaf,
                raw_line: trimmed.to_string(),
            })
        }
        "execve" => {
            let raw_path = parts
                .first()
                .and_then(|p| extract_first_quoted_string(p))
                .or_else(|| quoted.first().cloned())?;
            if raw_path.is_empty() {
                return None;
            }
            let cwd = cwd_tracker.cwd_for_pid(pid_key);
            let (path, unresolved_dirfd) = resolve_path_against_cwd(Some(&cwd), raw_path);
            Some(BuildSyscallEvent {
                op: BuildSyscallOp::OpenRead,
                path,
                dst_path: None,
                unresolved_dirfd,
                dst_unresolved_dirfd: None,
                nofollow_leaf: false,
                raw_line: trimmed.to_string(),
            })
        }
        "getdents64" => {
            let raw_path = parts
                .first()
                .and_then(|p| extract_angle_bracket_path(p))
                .or_else(|| quoted.first().cloned())
                .filter(|p| !p.is_empty())?;
            let cwd = cwd_tracker.cwd_for_pid(pid_key);
            let (path, unresolved_dirfd) = resolve_path_against_cwd(Some(&cwd), raw_path);
            Some(BuildSyscallEvent {
                op: BuildSyscallOp::OpenRead,
                path,
                dst_path: None,
                unresolved_dirfd,
                dst_unresolved_dirfd: None,
                nofollow_leaf: false,
                raw_line: trimmed.to_string(),
            })
        }
        "rename" => {
            let raw_src = parts
                .first()
                .and_then(|p| extract_first_quoted_string(p))
                .or_else(|| quoted.first().cloned())?;
            let raw_dst = parts
                .get(1)
                .and_then(|p| extract_first_quoted_string(p))
                .or_else(|| quoted.get(1).cloned())?;
            let cwd = cwd_tracker.cwd_for_pid(pid_key);
            let (src, unresolved_dirfd) = resolve_path_against_cwd(Some(&cwd), raw_src);
            let (dst, dst_unresolved_dirfd) = resolve_path_against_cwd(Some(&cwd), raw_dst);
            Some(BuildSyscallEvent {
                op: BuildSyscallOp::Rename,
                path: src,
                dst_path: Some(dst),
                unresolved_dirfd,
                dst_unresolved_dirfd,
                nofollow_leaf: false,
                raw_line: trimmed.to_string(),
            })
        }
        "renameat" | "renameat2" => {
            let raw_src = parts
                .get(1)
                .and_then(|p| extract_first_quoted_string(p))
                .or_else(|| quoted.first().cloned())?;
            let raw_dst = parts
                .get(3)
                .and_then(|p| extract_first_quoted_string(p))
                .or_else(|| quoted.get(1).cloned())?;
            let cwd = cwd_tracker.cwd_for_pid(pid_key);
            let (path, unresolved_dirfd) = resolve_dirfd_pathname_with_cwd(
                parts.first().map(String::as_str),
                Some(&cwd),
                raw_src,
            );
            let (dst_resolved, dst_unresolved_dirfd) = resolve_dirfd_pathname_with_cwd(
                parts.get(2).map(String::as_str),
                Some(&cwd),
                raw_dst,
            );
            Some(BuildSyscallEvent {
                op: BuildSyscallOp::Rename,
                path,
                dst_path: Some(dst_resolved),
                unresolved_dirfd,
                dst_unresolved_dirfd,
                nofollow_leaf: false,
                raw_line: trimmed.to_string(),
            })
        }
        "unlink" => {
            let raw_path = parts
                .first()
                .and_then(|p| extract_first_quoted_string(p))
                .or_else(|| quoted.first().cloned())?;
            let cwd = cwd_tracker.cwd_for_pid(pid_key);
            let (path, unresolved_dirfd) = resolve_path_against_cwd(Some(&cwd), raw_path);
            Some(BuildSyscallEvent {
                op: BuildSyscallOp::Unlink,
                path,
                dst_path: None,
                unresolved_dirfd,
                dst_unresolved_dirfd: None,
                nofollow_leaf: false,
                raw_line: trimmed.to_string(),
            })
        }
        "unlinkat" => {
            let raw_path = parts
                .get(1)
                .and_then(|p| extract_first_quoted_string(p))
                .or_else(|| quoted.first().cloned())?;
            let cwd = cwd_tracker.cwd_for_pid(pid_key);
            let (path, unresolved_dirfd) = resolve_dirfd_pathname_with_cwd(
                parts.first().map(String::as_str),
                Some(&cwd),
                raw_path,
            );
            Some(BuildSyscallEvent {
                op: BuildSyscallOp::Unlink,
                path,
                dst_path: None,
                unresolved_dirfd,
                dst_unresolved_dirfd: None,
                nofollow_leaf: false,
                raw_line: trimmed.to_string(),
            })
        }
        _ => None,
    }
}

fn split_strace_pid_and_body(trimmed: &str) -> (&str, &str) {
    if let Some(after_bracket) = trimmed.strip_prefix("[pid") {
        let after_ws = after_bracket.trim_start();
        if let Some((digits, rest)) = after_ws.split_once(']') {
            let digits_trim = digits.trim();
            if !digits_trim.is_empty() && digits_trim.bytes().all(|b| b.is_ascii_digit()) {
                return (digits_trim, rest.trim_start());
            }
        }
    }
    let digit_len = trimmed
        .bytes()
        .take_while(|b| b.is_ascii_digit())
        .count();
    if digit_len > 0
        && trimmed
            .as_bytes()
            .get(digit_len)
            .is_some_and(|b| b.is_ascii_whitespace())
    {
        return (&trimmed[..digit_len], trimmed[digit_len..].trim_start());
    }
    ("", trimmed)
}

fn strip_optional_strace_timestamp(body: &str) -> &str {
    let trimmed = body.trim_start();
    if let Some(ws_idx) = trimmed.find(|c: char| c.is_ascii_whitespace()) {
        let tok = &trimmed[..ws_idx];
        if !tok.is_empty()
            && tok.bytes().any(|b| b.is_ascii_digit())
            && tok.bytes().any(|b| b == b':' || b == b'.')
            && tok
                .bytes()
                .all(|b| b.is_ascii_digit() || b == b':' || b == b'.')
        {
            return trimmed[ws_idx..].trim_start();
        }
    }
    trimmed
}

/// Parse `strace` (`openat`, `openat2`, `open`, `rename`, `renameat`, `renameat2`, `unlink`,
/// `unlinkat`, `statx`, `newfstatat`, `getdents64`, `execve`, `chdir`, `fchdir`, `fork`, `vfork`,
/// `clone`, `clone3`), `dtruss`, or JSON syscall trace arrays into [`BuildSyscallEvent`]s.
pub fn parse_build_syscall_trace(raw: &str) -> Vec<BuildSyscallEvent> {
    let trimmed = raw.trim();
    if trimmed.starts_with('[') {
        if let Some(events) = parse_json_trace_array(trimmed) {
            return events;
        }
    }

    let mut events = Vec::new();
    let mut pending: BTreeMap<String, Vec<(String, String, u64)>> = BTreeMap::new();
    let mut cwd_tracker = TraceCwdTracker::new();

    for line in raw.lines() {
        let line_trim = line.trim();
        if line_trim.is_empty() {
            continue;
        }
        if line_trim.starts_with('{') {
            if let Ok(item) = serde_json::from_str::<Value>(line_trim) {
                if let Some(ev) = parse_json_trace_item_with_state(&item, &mut cwd_tracker) {
                    events.push(ev);
                }
                continue;
            }
        }

        let (pid_key, body) = split_strace_pid_and_body(line_trim);
        let after_ts = strip_optional_strace_timestamp(body);
        if after_ts.starts_with("+++ exited") || after_ts.starts_with("+++ killed") {
            if !pid_key.is_empty() {
                pending.remove(pid_key);
            }
            continue;
        }

        if !pid_key.is_empty() && !cwd_tracker.has_pid(pid_key) {
            let pending_fork_parents: Vec<&str> = pending
                .iter()
                .filter_map(|(parent_pid, stack)| {
                    (parent_pid.as_str() != pid_key
                        && stack.iter().any(|(sc, _, _)| {
                            matches!(sc.as_str(), "vfork" | "fork" | "clone" | "clone3")
                        }))
                    .then_some(parent_pid.as_str())
                })
                .collect();
            if pending_fork_parents.len() == 1 {
                cwd_tracker.inherit_fork(pending_fork_parents[0], pid_key, false);
            }
        }

        if let Some(after_resumed_prefix) = after_ts.strip_prefix("<... ") {
            if let Some((sc_raw, tail)) = after_resumed_prefix.split_once(" resumed>") {
                let sc_name = sc_raw.trim();
                let popped = pending.get_mut(pid_key).and_then(|stack| {
                    stack
                        .iter()
                        .rposition(|(pending_sc, _, _)| pending_sc == sc_name)
                        .map(|idx| stack.remove(idx))
                });
                if let Some((_, mut joined, start_seq)) = popped {
                    joined.push_str(tail);
                    let joined_trim = joined.trim();
                    if let Some(next_prefix) = joined_trim.strip_suffix("<unfinished ...>") {
                        pending
                            .entry(pid_key.to_string())
                            .or_default()
                            .push((sc_name.to_string(), next_prefix.to_string(), start_seq));
                    } else if let Some(ev) = parse_trace_line_with_state(
                        joined_trim,
                        pid_key,
                        Some(start_seq),
                        &mut cwd_tracker,
                    ) {
                        events.push(ev);
                    }
                }
            }
            continue;
        }

        if let Some(prefix) = line_trim.strip_suffix("<unfinished ...>") {
            let (_, prefix_raw_body) = split_strace_pid_and_body(prefix.trim());
            let prefix_body = strip_optional_strace_timestamp(prefix_raw_body);
            let sc_name = prefix_body
                .split('(')
                .next()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("")
                .to_string();
            pending.entry(pid_key.to_string()).or_default().push((
                sc_name,
                prefix.to_string(),
                cwd_tracker.current_seq(),
            ));
            continue;
        }

        if let Some(ev) = parse_trace_line_with_state(line, pid_key, None, &mut cwd_tracker) {
            events.push(ev);
        }
    }
    events
}

/// Configuration for [`audit_build_syscalls`] and [`audit_build_syscalls_from_trace`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditBuildSyscallsConfig {
    pub project_dir: PathBuf,
    #[serde(default)]
    pub tasks: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprints_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub syscall_log: Option<PathBuf>,
    #[serde(default)]
    pub use_vm: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub criu_vm: Option<String>,
    #[serde(default)]
    pub gradle_args: Vec<String>,
}

/// Undeclared file read or write discovered by syscall trace auditing.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BuildSyscallFinding {
    pub kind: String,
    pub path: String,
    pub op: BuildSyscallOp,
    pub suggested_fix: String,
}

/// Audit report summarizing declared vs observed filesystem syscalls.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditBuildSyscallsReport {
    pub project_dir: String,
    pub manifest_source: String,
    pub tracer_mode: String,
    pub total_syscalls_parsed: usize,
    pub declared_inputs_count: usize,
    pub declared_outputs_count: usize,
    pub undeclared_reads: Vec<BuildSyscallFinding>,
    pub undeclared_writes: Vec<BuildSyscallFinding>,
    pub passed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inconclusive_reason: Option<String>,
    pub summary: String,
}

fn collect_declared_path_aliases(
    project_dir: &Path,
    canonical_project: &Path,
    norm_project: &Path,
    raw: &str,
    out: &mut BTreeSet<String>,
) {
    let replaced = if is_windows_origin_path(raw) {
        std::borrow::Cow::Owned(raw.replace('\\', "/"))
    } else {
        std::borrow::Cow::Borrowed(raw)
    };
    if replaced.is_empty() {
        return;
    }
    let p = Path::new(replaced.as_ref());
    let vm_ws = Path::new(DEFAULT_VM_WORKSPACE);

    let insert_clean_rel = |rel: &Path, out: &mut BTreeSet<String>| {
        let lex = lexically_normalize(rel);
        if lex.as_os_str().is_empty()
            || lex.components().any(|c| {
                matches!(
                    c,
                    Component::ParentDir | Component::RootDir | Component::Prefix(_)
                )
            })
        {
            return;
        }
        let s = normalize_slash(&lex.to_string_lossy());
        if !s.is_empty() && s != "." {
            out.insert(s);
        }
    };

    if p.is_absolute() {
        let lex_rel_opt = p
            .strip_prefix(project_dir)
            .ok()
            .or_else(|| p.strip_prefix(canonical_project).ok())
            .or_else(|| {
                if !vm_ws.exists() {
                    p.strip_prefix(vm_ws).ok()
                } else {
                    None
                }
            });

        let resolved_abs = if !vm_ws.exists() {
            if let Ok(vm_rel) = p.strip_prefix(vm_ws) {
                let Some(resolved) = step_path_with_symlinks(
                    canonical_project.to_path_buf(),
                    vm_rel,
                    Some(canonical_project),
                ) else {
                    return;
                };
                resolved
            } else {
                resolve_abs_with_symlinks(p)
            }
        } else {
            resolve_abs_with_symlinks(p)
        };

        let canon_rel = if let Ok(rel) = resolved_abs.strip_prefix(canonical_project) {
            rel
        } else if let Ok(rel) = resolved_abs.strip_prefix(norm_project) {
            rel
        } else {
            return;
        };

        if let Some(lex_rel) = lex_rel_opt {
            if !lex_rel
                .components()
                .any(|c| matches!(c, Component::ParentDir))
            {
                insert_clean_rel(lex_rel, out);
            }
        }
        insert_clean_rel(canon_rel, out);
    } else {
        let Some(resolved) =
            step_path_with_symlinks(canonical_project.to_path_buf(), p, Some(canonical_project))
        else {
            return;
        };
        let canon_rel = if let Ok(rel) = resolved.strip_prefix(canonical_project) {
            rel
        } else if let Ok(rel) = resolved.strip_prefix(norm_project) {
            rel
        } else {
            return;
        };

        if !p.components().any(|c| matches!(c, Component::ParentDir)) {
            insert_clean_rel(p, out);
        }
        insert_clean_rel(canon_rel, out);
        if let Some((parent, leaf)) = split_parent_and_leaf(replaced.as_ref(), p) {
            let parent_resolved = if parent.as_os_str().is_empty() {
                Some(canonical_project.to_path_buf())
            } else {
                step_path_with_symlinks(
                    canonical_project.to_path_buf(),
                    &parent,
                    Some(canonical_project),
                )
            };
            if let Some(rp) = parent_resolved {
                let leaf_resolved = rp.join(leaf);
                if let Ok(rel) = leaf_resolved.strip_prefix(canonical_project) {
                    insert_clean_rel(rel, out);
                } else if let Ok(rel) = leaf_resolved.strip_prefix(norm_project) {
                    insert_clean_rel(rel, out);
                }
            }
        }
    }
}

fn collect_io_paths_from_value(
    val: Option<&Value>,
    project_dir: &Path,
    canonical_project: &Path,
    norm_project: &Path,
    out: &mut BTreeSet<String>,
) {
    let Some(val) = val else {
        return;
    };
    match val {
        Value::Array(items) => {
            for item in items {
                match item {
                    Value::String(s) => {
                        collect_declared_path_aliases(
                            project_dir,
                            canonical_project,
                            norm_project,
                            s,
                            out,
                        );
                    }
                    Value::Object(obj) => {
                        if let Some(p) = obj.get("path").and_then(|v| v.as_str()) {
                            collect_declared_path_aliases(
                                project_dir,
                                canonical_project,
                                norm_project,
                                p,
                                out,
                            );
                        }
                    }
                    _ => {}
                }
            }
        }
        Value::Object(obj) => {
            for k in obj.keys() {
                collect_declared_path_aliases(
                    project_dir,
                    canonical_project,
                    norm_project,
                    k,
                    out,
                );
            }
        }
        _ => {}
    }
}

/// Load declared inputs and outputs from `cache-fingerprints.json` or
/// `task-io-manifest.json` under `project_dir` (or explicit `fingerprints_path`).
///
/// Returns `(manifest_source_path, declared_inputs, declared_outputs)`.
pub fn load_declared_io_from_project(
    project_dir: &Path,
    fingerprints_path: Option<&Path>,
) -> Result<(String, BTreeSet<String>, BTreeSet<String>)> {
    let manifest_path = if let Some(explicit) = fingerprints_path {
        if !explicit.is_file() {
            bail!("manifest file not found: '{}'", explicit.display());
        }
        explicit.to_path_buf()
    } else {
        let candidates = [
            project_dir.join("build/reports/rewind/cache-fingerprints.json"),
            project_dir.join("build/reports/rewind/task-io-manifest.json"),
            project_dir.join(".rewind/task-io-manifest.json"),
        ];
        candidates
            .into_iter()
            .find(|c| c.is_file())
            .ok_or_else(|| {
                anyhow!(
                    "no cache-fingerprints.json or task-io-manifest.json found in '{}'",
                    project_dir.display()
                )
            })?
    };

    let raw = fs::read_to_string(&manifest_path)
        .with_context(|| format!("failed to read '{}'", manifest_path.display()))?;
    let root: Value = serde_json::from_str(&raw)
        .with_context(|| format!("failed to parse JSON '{}'", manifest_path.display()))?;

    let canonical_project =
        fs::canonicalize(project_dir).unwrap_or_else(|_| project_dir.to_path_buf());
    let norm_project = resolve_abs_with_symlinks(project_dir);
    let mut inputs = BTreeSet::new();
    let mut outputs = BTreeSet::new();

    for key in [
        "inputs",
        "inputFiles",
        "input_files",
        "inputDirs",
        "input_dirs",
        "declaredInputs",
        "declared_inputs",
    ] {
        collect_io_paths_from_value(
            root.get(key),
            project_dir,
            &canonical_project,
            &norm_project,
            &mut inputs,
        );
    }
    for key in [
        "outputs",
        "outputFiles",
        "output_files",
        "outputDirs",
        "output_dirs",
        "declaredOutputs",
        "declared_outputs",
    ] {
        collect_io_paths_from_value(
            root.get(key),
            project_dir,
            &canonical_project,
            &norm_project,
            &mut outputs,
        );
    }

    if let Some(tasks_arr) = root.get("tasks").and_then(|v| v.as_array()) {
        for task in tasks_arr {
            let Some(obj) = task.as_object() else {
                continue;
            };
            for key in [
                "inputFiles",
                "input_files",
                "inputDirs",
                "input_dirs",
                "inputs",
                "declaredInputs",
                "declared_inputs",
            ] {
                collect_io_paths_from_value(
                    obj.get(key),
                    project_dir,
                    &canonical_project,
                    &norm_project,
                    &mut inputs,
                );
            }
            for key in [
                "outputFiles",
                "output_files",
                "outputDirs",
                "output_dirs",
                "outputs",
                "declaredOutputs",
                "declared_outputs",
            ] {
                collect_io_paths_from_value(
                    obj.get(key),
                    project_dir,
                    &canonical_project,
                    &norm_project,
                    &mut outputs,
                );
            }
        }
    }

    Ok((manifest_path.display().to_string(), inputs, outputs))
}

fn normalize_preserving_parent_dirs(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

fn lexically_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir) | Some(Component::Prefix(_)) => {}
                Some(Component::ParentDir) | None => {
                    out.push(Component::ParentDir.as_os_str());
                }
                Some(Component::CurDir) => unreachable!(),
            },
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn step_path_with_symlinks(
    mut cur: PathBuf,
    tail: &Path,
    floor: Option<&Path>,
) -> Option<PathBuf> {
    for comp in tail.components() {
        match comp {
            Component::Prefix(p) => {
                if floor.is_some() {
                    return None;
                }
                cur.push(p.as_os_str());
            }
            Component::RootDir => {
                if floor.is_some() {
                    return None;
                }
                cur.push(comp.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if floor.is_some_and(|f| cur == f) {
                    return None;
                }
                match cur.components().next_back() {
                    Some(Component::Normal(_)) => {
                        cur.pop();
                    }
                    Some(Component::RootDir) | Some(Component::Prefix(_)) if floor.is_none() => {}
                    Some(Component::ParentDir) | None if floor.is_none() => {
                        cur.push(Component::ParentDir.as_os_str());
                    }
                    _ => return None,
                }
                if !cur.components().any(|c| matches!(c, Component::ParentDir)) {
                    if let Ok(canon) = fs::canonicalize(&cur) {
                        cur = canon;
                    }
                }
            }
            Component::Normal(seg) => {
                cur.push(seg);
                if !cur.components().any(|c| matches!(c, Component::ParentDir)) {
                    if let Ok(canon) = fs::canonicalize(&cur) {
                        cur = canon;
                    }
                }
            }
        }
    }
    Some(cur)
}

fn resolve_abs_with_symlinks(abs_path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(abs_path) {
        return canon;
    }
    step_path_with_symlinks(PathBuf::new(), abs_path, None)
        .unwrap_or_else(|| abs_path.to_path_buf())
}

fn split_parent_and_leaf<'a>(raw: &str, p: &'a Path) -> Option<(PathBuf, &'a std::ffi::OsStr)> {
    if raw.ends_with('/')
        || (cfg!(windows) && raw.ends_with('\\'))
        || raw == "."
        || raw == ".."
        || raw.ends_with("/.")
        || raw.ends_with("/..")
        || (cfg!(windows) && (raw.ends_with("\\.") || raw.ends_with("\\..")))
    {
        return None;
    }
    let mut comps: Vec<Component<'a>> = p.components().collect();
    let Some(Component::Normal(leaf)) = comps.pop() else {
        return None;
    };
    let parent: PathBuf = comps.into_iter().collect();
    Some((parent, leaf))
}

#[cfg(test)]
fn resolve_trace_path_in_project(
    raw_path: &str,
    project_dir: &Path,
    canonical_project: &Path,
) -> Option<String> {
    resolve_trace_path_in_project_with_leaf_policy(raw_path, project_dir, canonical_project, true)
}

fn resolve_trace_path_in_project_with_leaf_policy(
    raw_path: &str,
    project_dir: &Path,
    canonical_project: &Path,
    follow_leaf_symlink: bool,
) -> Option<String> {
    if raw_path.is_empty() || raw_path == "." {
        return None;
    }
    let normalized_raw = if is_windows_origin_path(raw_path) {
        std::borrow::Cow::Owned(raw_path.replace('\\', "/"))
    } else {
        std::borrow::Cow::Borrowed(raw_path)
    };
    let p = Path::new(normalized_raw.as_ref());
    let vm_ws = Path::new(DEFAULT_VM_WORKSPACE);
    let leaf_split = if !follow_leaf_symlink {
        split_parent_and_leaf(normalized_raw.as_ref(), p)
    } else {
        None
    };

    let rel_str = if p.is_absolute() {
        let resolved_p = if let Some((parent, leaf)) = leaf_split {
            let resolved_parent = if !vm_ws.exists() {
                if parent == vm_ws {
                    canonical_project.to_path_buf()
                } else if let Ok(vm_rel) = parent.strip_prefix(vm_ws) {
                    step_path_with_symlinks(
                        canonical_project.to_path_buf(),
                        vm_rel,
                        Some(canonical_project),
                    )?
                } else {
                    resolve_abs_with_symlinks(&parent)
                }
            } else {
                resolve_abs_with_symlinks(&parent)
            };
            resolved_parent.join(leaf)
        } else if !vm_ws.exists() {
            if let Ok(vm_rel) = p.strip_prefix(vm_ws) {
                step_path_with_symlinks(
                    canonical_project.to_path_buf(),
                    vm_rel,
                    Some(canonical_project),
                )?
            } else {
                resolve_abs_with_symlinks(p)
            }
        } else {
            resolve_abs_with_symlinks(p)
        };
        let norm_proj = resolve_abs_with_symlinks(project_dir);
        if let Ok(rel) = resolved_p.strip_prefix(canonical_project) {
            normalize_slash(&rel.to_string_lossy())
        } else if let Ok(rel) = resolved_p.strip_prefix(&norm_proj) {
            normalize_slash(&rel.to_string_lossy())
        } else if let Ok(rel) = resolved_p.strip_prefix(vm_ws) {
            normalize_slash(&rel.to_string_lossy())
        } else {
            return None;
        }
    } else {
        let resolved_abs = if let Some((parent, leaf)) = leaf_split {
            let parent_abs = if parent.as_os_str().is_empty() {
                canonical_project.to_path_buf()
            } else {
                canonical_project.join(&parent)
            };
            resolve_abs_with_symlinks(&parent_abs).join(leaf)
        } else {
            resolve_abs_with_symlinks(&canonical_project.join(p))
        };
        if let Ok(rel) = resolved_abs.strip_prefix(canonical_project) {
            normalize_slash(&rel.to_string_lossy())
        } else {
            let norm_proj = resolve_abs_with_symlinks(project_dir);
            let Ok(rel) = resolved_abs.strip_prefix(&norm_proj) else {
                return None;
            };
            normalize_slash(&rel.to_string_lossy())
        }
    };

    if rel_str.is_empty()
        || rel_str == "."
        || Path::new(&rel_str)
            .components()
            .any(|c| matches!(c, Component::ParentDir))
    {
        return None;
    }
    Some(rel_str)
}

fn is_gradle_scaffolding_path(rel: &str) -> bool {
    matches!(
        rel,
        "gradlew"
            | "gradlew.bat"
            | "settings.gradle"
            | "settings.gradle.kts"
            | "build.gradle"
            | "build.gradle.kts"
            | "gradle.properties"
            | "gradle/libs.versions.toml"
    ) || rel.starts_with(".gradle/")
        || rel == ".gradle"
        || rel.starts_with(".git/")
        || rel == ".git"
        || rel == ".rewind"
        || rel.starts_with(".rewind/")
        || rel == ".rewind-rt"
        || rel.starts_with(".rewind-rt/")
        || rel == ".rewind-gradle-home"
        || rel.starts_with(".rewind-gradle-home/")
        || rel == ".rewind-jdk-manifest.json"
        || (!rel.contains('/')
            && rel.starts_with(".rewind-syscalls-")
            && rel.ends_with(".strace")
            && rel.len() > ".rewind-syscalls-.strace".len())
        || rel.starts_with("gradle/wrapper/")
        || rel.starts_with("build/reports/rewind/")
}

fn matches_declared_path(declared: &BTreeSet<String>, rel: &str) -> bool {
    if declared.contains(rel) {
        return true;
    }
    declared
        .iter()
        .any(|d| rel == d || rel.starts_with(&format!("{d}/")))
}

/// Audit parsed filesystem syscalls from `trace_raw` against declared task I/O
/// in `cfg.project_dir` (loaded via [`load_declared_io_from_project`]).
pub fn audit_build_syscalls_from_trace(
    cfg: &AuditBuildSyscallsConfig,
    trace_raw: &str,
    tracer_mode: &str,
) -> Result<AuditBuildSyscallsReport> {
    if !cfg.project_dir.is_dir() {
        bail!(
            "project_dir '{}' is not a directory",
            cfg.project_dir.display()
        );
    }

    let (manifest_source, declared_inputs, declared_outputs) =
        load_declared_io_from_project(&cfg.project_dir, cfg.fingerprints_path.as_deref())?;
    let events = parse_build_syscall_trace(trace_raw);
    let canonical_project =
        fs::canonicalize(&cfg.project_dir).unwrap_or_else(|_| cfg.project_dir.clone());

    let mut seen_reads: BTreeSet<(String, BuildSyscallOp)> = BTreeSet::new();
    let mut seen_writes: BTreeSet<(String, BuildSyscallOp)> = BTreeSet::new();
    let mut undeclared_reads = Vec::new();
    let mut undeclared_writes = Vec::new();

    let record_undeclared_write = |raw_path: &str,
                                   unresolved_dirfd: Option<&str>,
                                   op: BuildSyscallOp,
                                   seen_writes: &mut BTreeSet<(String, BuildSyscallOp)>,
                                   undeclared_writes: &mut Vec<BuildSyscallFinding>| {
        if let Some(fd) = unresolved_dirfd {
            let norm_raw = normalize_slash(raw_path);
            if norm_raw.is_empty() {
                return;
            }
            let display_path = format!("<dirfd:{fd}>/{norm_raw}");
            if seen_writes.insert((display_path.clone(), op)) {
                undeclared_writes.push(BuildSyscallFinding {
                    kind: "undeclared_write".to_string(),
                    path: display_path,
                    op,
                    suggested_fix: format!(
                        "Directory-relative write '{norm_raw}' via unresolved dirfd '{fd}' cannot be verified against project root; re-run strace with `-y` or declare the resolved output path with @OutputFile."
                    ),
                });
            }
            return;
        }
        let follow_leaf = !matches!(op, BuildSyscallOp::Rename | BuildSyscallOp::Unlink);
        if let Some(rel) = resolve_trace_path_in_project_with_leaf_policy(
            raw_path,
            &cfg.project_dir,
            &canonical_project,
            follow_leaf,
        ) {
            if is_gradle_scaffolding_path(&rel) {
                return;
            }
            if !matches_declared_path(&declared_outputs, &rel) && seen_writes.insert((rel.clone(), op))
            {
                undeclared_writes.push(BuildSyscallFinding {
                    kind: "undeclared_write".to_string(),
                    path: rel.clone(),
                    op,
                    suggested_fix: format!(
                        "Declare output file '{rel}' with @OutputFile (e.g., outputs.file(\"{rel}\"))."
                    ),
                });
            }
        }
    };

    for ev in &events {
        match ev.op {
            BuildSyscallOp::OpenRead => {
                if let Some(fd) = ev.unresolved_dirfd.as_deref() {
                    let norm_raw = normalize_slash(&ev.path);
                    if !norm_raw.is_empty() {
                        let display_path = format!("<dirfd:{fd}>/{norm_raw}");
                        if seen_reads.insert((display_path.clone(), ev.op)) {
                            undeclared_reads.push(BuildSyscallFinding {
                                kind: "undeclared_read".to_string(),
                                path: display_path,
                                op: ev.op,
                                suggested_fix: format!(
                                    "Directory-relative read '{norm_raw}' via unresolved dirfd '{fd}' cannot be verified against project root; re-run strace with `-y` or declare the resolved input path with @InputFile / @PathSensitive(PathSensitivity.RELATIVE)."
                                ),
                            });
                        }
                    }
                    continue;
                }
                if let Some(rel) = resolve_trace_path_in_project_with_leaf_policy(
                    &ev.path,
                    &cfg.project_dir,
                    &canonical_project,
                    !ev.nofollow_leaf,
                ) {
                    if is_gradle_scaffolding_path(&rel) {
                        continue;
                    }
                    if !matches_declared_path(&declared_inputs, &rel)
                        && !matches_declared_path(&declared_outputs, &rel)
                        && seen_reads.insert((rel.clone(), ev.op))
                    {
                        undeclared_reads.push(BuildSyscallFinding {
                            kind: "undeclared_read".to_string(),
                            path: rel.clone(),
                            op: ev.op,
                            suggested_fix: format!(
                                "Declare input file '{rel}' with @InputFile / @PathSensitive(PathSensitivity.RELATIVE) (e.g., inputs.file(\"{rel}\").withPathSensitivity(PathSensitivity.RELATIVE))."
                            ),
                        });
                    }
                }
            }
            BuildSyscallOp::OpenWrite | BuildSyscallOp::Unlink => {
                record_undeclared_write(
                    &ev.path,
                    ev.unresolved_dirfd.as_deref(),
                    ev.op,
                    &mut seen_writes,
                    &mut undeclared_writes,
                );
            }
            BuildSyscallOp::Rename => {
                record_undeclared_write(
                    &ev.path,
                    ev.unresolved_dirfd.as_deref(),
                    ev.op,
                    &mut seen_writes,
                    &mut undeclared_writes,
                );
                if let Some(dst_raw) = ev.dst_path.as_deref() {
                    record_undeclared_write(
                        dst_raw,
                        ev.dst_unresolved_dirfd.as_deref(),
                        ev.op,
                        &mut seen_writes,
                        &mut undeclared_writes,
                    );
                }
            }
        }
    }

    let inconclusive_reason = if events.is_empty() {
        Some(format!(
            "No usable filesystem syscalls were parsed from trace ({tracer_mode}); trace may be empty, truncated, or unparseable."
        ))
    } else {
        None
    };

    let passed =
        inconclusive_reason.is_none() && undeclared_reads.is_empty() && undeclared_writes.is_empty();
    let summary = if let Some(reason) = &inconclusive_reason {
        format!("Build syscall audit failed/inconclusive: {reason}")
    } else if passed {
        format!(
            "Build syscall audit passed ({} syscall(s) inspected via {}; all project reads/writes declared).",
            events.len(),
            tracer_mode
        )
    } else {
        format!(
            "Build syscall audit found {} undeclared read(s) and {} undeclared write(s) across {} parsed syscall(s) ({}).",
            undeclared_reads.len(),
            undeclared_writes.len(),
            events.len(),
            tracer_mode
        )
    };

    Ok(AuditBuildSyscallsReport {
        project_dir: cfg.project_dir.display().to_string(),
        manifest_source,
        tracer_mode: tracer_mode.to_string(),
        total_syscalls_parsed: events.len(),
        declared_inputs_count: declared_inputs.len(),
        declared_outputs_count: declared_outputs.len(),
        undeclared_reads,
        undeclared_writes,
        passed,
        inconclusive_reason,
        summary,
    })
}

fn finalize_live_syscall_audit(
    cfg: &AuditBuildSyscallsConfig,
    out: &GradleInvocationOutput,
    trace_raw: &str,
    tracer_mode: &str,
) -> Result<AuditBuildSyscallsReport> {
    let mut report = audit_build_syscalls_from_trace(cfg, trace_raw, tracer_mode)?;
    if out.exit_code != 0 {
        let excerpt = build_error_excerpt(out.stdout.as_bytes(), out.stderr.as_bytes());
        let cmd_reason = if excerpt.trim().is_empty() {
            format!("Traced build command exited with status {}.", out.exit_code)
        } else {
            format!(
                "Traced build command exited with status {}: {}",
                out.exit_code, excerpt
            )
        };
        report.passed = false;
        let combined_reason = match report.inconclusive_reason.take() {
            Some(existing) => format!("{cmd_reason} ({existing})"),
            None => cmd_reason,
        };
        report.summary = if report.undeclared_reads.is_empty() && report.undeclared_writes.is_empty()
        {
            format!(
                "Build syscall audit failed/inconclusive: {} ({} syscall(s) parsed via {}).",
                combined_reason, report.total_syscalls_parsed, report.tracer_mode
            )
        } else {
            format!(
                "Build syscall audit failed (traced command exited with status {}) and found {} undeclared read(s) and {} undeclared write(s) across {} parsed syscall(s) ({}).",
                out.exit_code,
                report.undeclared_reads.len(),
                report.undeclared_writes.len(),
                report.total_syscalls_parsed,
                report.tracer_mode
            )
        };
        report.inconclusive_reason = Some(combined_reason);
    }
    Ok(report)
}

const AUDIT_SYSCALL_TRACE_FILTER: &str = "trace=openat,openat2,open,rename,renameat,renameat2,unlink,unlinkat,statx,newfstatat,getdents64,execve,chdir,fchdir,fork,vfork,clone,clone3";

fn build_audit_strace_args(
    trace_output: &Path,
    gradlew_program: &Path,
    gradle_cmd_args: &[String],
) -> Vec<String> {
    let mut strace_args = vec![
        "-f".to_string(),
        "-y".to_string(),
        "-e".to_string(),
        AUDIT_SYSCALL_TRACE_FILTER.to_string(),
        "-o".to_string(),
        trace_output.display().to_string(),
        gradlew_program.display().to_string(),
    ];
    strace_args.extend(gradle_cmd_args.iter().cloned());
    strace_args
}

#[allow(clippy::too_many_arguments)]
fn build_live_audit_strace_command_for_host(
    cfg: &AuditBuildSyscallsConfig,
    gradlew: &Path,
    gradle_cmd_args: &[String],
    trace_rel: &str,
    host_trace_path: &Path,
    prober: &dyn CapabilityProber,
    toolchains_root: &Path,
    host_os: &str,
    host_arch: JdkArch,
) -> Result<SnapshotCommandSpec> {
    if is_macos_label(host_os) {
        let cap = probe_capability_snapshot(prober, host_os, host_arch);
        let runtime = select_macos_vm_runtime_from_probe(&cap).ok_or_else(|| {
            anyhow!(
                "live syscall tracing on macOS requires a Linux VM runtime (Lima); pass `--syscall-log` or install Lima (`brew install lima`)"
            )
        })?;
        let linux_jdk = select_linux_jdk_for_vm(toolchains_root, host_arch, None, None)?;
        let vm_name = cfg
            .criu_vm
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(DEFAULT_CRIU_VM_NAME);
        let vm_trace = Path::new(DEFAULT_VM_WORKSPACE).join(trace_rel);
        let vm_gradlew = Path::new(DEFAULT_VM_WORKSPACE).join("gradlew");
        let inner = SnapshotCommandSpec {
            program: "strace".to_string(),
            args: build_audit_strace_args(&vm_trace, &vm_gradlew, gradle_cmd_args),
            env: Vec::new(),
            cwd: Some(cfg.project_dir.clone()),
        };
        return Ok(build_vm_bridge_command(
            runtime,
            vm_name,
            &inner,
            &cfg.project_dir,
            Path::new(DEFAULT_VM_WORKSPACE),
            &linux_jdk,
        ));
    }

    if !prober.probe_tool("strace").available {
        bail!("`strace` binary not found on Linux host; install `strace` or pass `--syscall-log`");
    }

    Ok(SnapshotCommandSpec {
        program: "strace".to_string(),
        args: build_audit_strace_args(host_trace_path, gradlew, gradle_cmd_args),
        env: Vec::new(),
        cwd: Some(cfg.project_dir.clone()),
    })
}

/// Run `audit-build-syscalls`: reads `cfg.syscall_log` if provided, otherwise
/// invokes `strace -f -y -e trace=openat,openat2,open,rename,renameat,renameat2,unlink,unlinkat,statx,newfstatat,getdents64,execve,chdir,fchdir,fork,vfork,clone,clone3`
/// natively on Linux or inside a bridged Linux VM on macOS.
pub fn audit_build_syscalls(cfg: &AuditBuildSyscallsConfig) -> Result<AuditBuildSyscallsReport> {
    if let Some(log_path) = &cfg.syscall_log {
        let raw = fs::read_to_string(log_path).with_context(|| {
            format!("failed to read syscall log '{}'", log_path.display())
        })?;
        return audit_build_syscalls_from_trace(cfg, &raw, "syscall_log");
    }

    if !cfg.project_dir.is_dir() {
        bail!(
            "project_dir '{}' is not a directory",
            cfg.project_dir.display()
        );
    }
    if cfg.tasks.is_empty() {
        bail!("audit-build-syscalls requires at least one Gradle task when syscall_log is omitted");
    }

    let gradlew = resolve_gradlew(&cfg.project_dir)?;
    let prober = HostCapabilityProber;
    let host_os = host_os_label();
    let host_arch = JdkArch::host_default();

    let mut gradle_cmd_args = cfg.tasks.clone();
    gradle_cmd_args.extend(["--no-daemon".to_string(), "--max-workers=2".to_string()]);
    gradle_cmd_args.extend(cfg.gradle_args.iter().cloned());

    if is_macos_label(host_os) {
        let toolchains_root = crate::jdk_toolchain::default_toolchains_root();
        let trace_rel = format!(".rewind-syscalls-{}.strace", std::process::id());
        let host_trace = cfg.project_dir.join(&trace_rel);
        struct TraceCleanup(PathBuf);
        impl Drop for TraceCleanup {
            fn drop(&mut self) {
                let _ = fs::remove_file(&self.0);
            }
        }
        let _cleanup = TraceCleanup(host_trace.clone());

        let bridged = build_live_audit_strace_command_for_host(
            cfg,
            &gradlew,
            &gradle_cmd_args,
            &trace_rel,
            &host_trace,
            &prober,
            &toolchains_root,
            host_os,
            host_arch,
        )?;
        let out = run_snapshot_command(&bridged)?;
        if !host_trace.is_file() {
            bail!(
                "VM strace did not produce trace file '{}' (exit code {}): {}",
                host_trace.display(),
                out.exit_code,
                build_error_excerpt(out.stdout.as_bytes(), out.stderr.as_bytes())
            );
        }
        let raw = fs::read_to_string(&host_trace)?;
        return finalize_live_syscall_audit(cfg, &out, &raw, "vm_strace");
    }

    let temp = TempDirGuard::new("syscall-trace")?;
    let trace_file = temp.path().join("build.strace");
    let spec = build_live_audit_strace_command_for_host(
        cfg,
        &gradlew,
        &gradle_cmd_args,
        "",
        &trace_file,
        &prober,
        Path::new(""),
        host_os,
        host_arch,
    )?;
    let out = run_snapshot_command(&spec)?;
    if !trace_file.is_file() {
        bail!(
            "strace did not produce trace file '{}' (exit code {}): {}",
            trace_file.display(),
            out.exit_code,
            build_error_excerpt(out.stdout.as_bytes(), out.stderr.as_bytes())
        );
    }
    let raw = fs::read_to_string(&trace_file)?;
    finalize_live_syscall_audit(cfg, &out, &raw, "strace")
}

// ---------------------------------------------------------------------------
// 5. Unit Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jdk_toolchain::{JdkManifest, JdkOs, JdkSpec, JdkVendor, JDK_MANIFEST_FILENAME};
    use crate::snapshot::ToolProbeStatus;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tempfile::tempdir;

    struct MockProber {
        tools: HashMap<String, ToolProbeStatus>,
        lima_instances: Vec<String>,
    }

    impl MockProber {
        fn empty() -> Self {
            Self {
                tools: HashMap::new(),
                lima_instances: Vec::new(),
            }
        }

        fn with_tool(mut self, name: &str) -> Self {
            self.tools.insert(
                name.to_string(),
                ToolProbeStatus {
                    name: name.to_string(),
                    available: true,
                    path: Some(format!("/usr/local/bin/{name}")),
                    version: Some("1.0.0".to_string()),
                    license: None,
                    note: None,
                },
            );
            self
        }

        fn with_lima_instances(mut self, instances: Vec<&str>) -> Self {
            self.lima_instances = instances.into_iter().map(str::to_string).collect();
            self
        }
    }

    impl CapabilityProber for MockProber {
        fn probe_tool(&self, binary: &str) -> ToolProbeStatus {
            self.tools.get(binary).cloned().unwrap_or(ToolProbeStatus {
                name: binary.to_string(),
                available: false,
                path: None,
                version: None,
                license: None,
                note: None,
            })
        }

        fn list_lima_instances(&self) -> Vec<String> {
            self.lima_instances.clone()
        }

        fn probe_cow_fs(&self, _path: &Path) -> bool {
            false
        }
    }

    fn create_mock_cached_jdk(
        toolchains_root: &Path,
        vendor: JdkVendor,
        version: u16,
        os: JdkOs,
        arch: JdkArch,
    ) {
        let spec = JdkSpec::new(vendor, version, os, arch);
        let cache_key = spec.cache_key();
        let root_dir = toolchains_root.join(&cache_key);
        let bin_dir = root_dir.join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::write(bin_dir.join("java"), "#!/bin/sh\necho mock\n").unwrap();
        let manifest = JdkManifest {
            vendor,
            version,
            os,
            arch,
            sha256: "0".repeat(64),
            source_url: format!("https://example.invalid/{cache_key}.tar.gz"),
            fetched_at_utc: "2026-01-01T00:00:00Z".to_string(),
        };
        fs::write(
            root_dir.join(JDK_MANIFEST_FILENAME),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn clone_dir_cow_and_prefix_snapshot_cache_skip_prefix_and_restore_build() {
        let _env_lock = crate::runner::tests::lock_clear_no_cache();
        let src_tmp = tempdir().unwrap();
        let dst_tmp = tempdir().unwrap();
        fs::create_dir_all(src_tmp.path().join("nested/sub")).unwrap();
        fs::write(src_tmp.path().join("nested/a.txt"), "hello-cow").unwrap();
        fs::write(src_tmp.path().join("nested/sub/b.bin"), [1u8, 2, 3, 4]).unwrap();

        let dst_dir = dst_tmp.path().join("cloned/target");
        // Pre-populate stale file at dst to ensure clone_dir_cow replaces cleanly.
        fs::create_dir_all(&dst_dir).unwrap();
        fs::write(dst_dir.join("stale.txt"), "stale").unwrap();

        let outcome = clone_dir_cow(&src_tmp.path().join("nested"), &dst_dir).unwrap();
        if cfg!(target_os = "macos") {
            assert_eq!(outcome.strategy, CowBuildStrategy::ApfsClonefile);
        } else if cfg!(target_os = "linux") {
            assert_eq!(outcome.strategy, CowBuildStrategy::LinuxReflink);
        }
        assert!(!dst_dir.join("stale.txt").exists());
        assert_eq!(fs::read_to_string(dst_dir.join("a.txt")).unwrap(), "hello-cow");
        assert_eq!(fs::read(dst_dir.join("sub/b.bin")).unwrap(), vec![1, 2, 3, 4]);

        // Test BuildPrefixSnapshotCache + evaluate_task_order_with_snapshot_cache.
        let proj = tempdir().unwrap();
        fs::write(proj.path().join("settings.gradle.kts"), "rootProject.name = \"demo\"\n").unwrap();
        let cache_dir = tempdir().unwrap();
        let mut cache = BuildPrefixSnapshotCache::new(cache_dir.path().to_path_buf());
        let mut stats = BuildSnapshotStats::default();

        let order_1 = vec![
            ":compileJava".to_string(),
            ":processResources".to_string(),
            ":jar".to_string(),
            ":test".to_string(),
        ];
        let output_files = vec!["build/out.txt".to_string()];
        let snap_cfg = SnapshotRunConfig {
            mode: SnapshotMode::Vm,
            threshold_steps: Some(1),
            ..Default::default()
        };

        let mut recorded_calls: Vec<(Vec<String>, bool)> = Vec::new();
        let eval_1 = evaluate_task_order_with_snapshot_cache(
            &mut cache,
            &mut stats,
            &AcceleratedEvalRequest {
                project_dir: proj.path(),
                tasks: &order_1,
                gradle_args: &[],
                output_files: &output_files,
                order: &order_1,
                snapshot: &snap_cfg,
            },
            |tasks, clean| {
                recorded_calls.push((tasks.to_vec(), clean));
                if clean {
                    let _ = fs::remove_dir_all(proj.path().join("build"));
                }
                fs::create_dir_all(proj.path().join("build")).unwrap();
                for t in tasks {
                    if t == ":compileJava" {
                        fs::write(proj.path().join("build/compiled.marker"), "ok").unwrap();
                    }
                    if t == ":test" {
                        // Suffix relies on prefix artifact existing!
                        assert!(proj.path().join("build/compiled.marker").is_file());
                        fs::write(proj.path().join("build/out.txt"), "passed").unwrap();
                    }
                }
                Ok(TaskOrderEval {
                    passed: true,
                    output_hashes: hash_output_files(proj.path(), &output_files)?,
                    excerpt: String::new(),
                })
            },
        )
        .unwrap();

        assert!(eval_1.passed);
        assert_eq!(recorded_calls.len(), 2);
        assert_eq!(recorded_calls[0], (vec![":compileJava".into(), ":processResources".into()], true));
        assert_eq!(recorded_calls[1], (vec![":jar".into(), ":test".into()], false));
        assert_eq!(stats.full_runs, 1);
        assert_eq!(stats.cow_clones, 1);
        assert_eq!(stats.prefix_hits, 0);

        // Corrupt project build/ before second evaluation with shared prefix!
        fs::remove_dir_all(proj.path().join("build")).unwrap();
        let order_2 = vec![
            ":compileJava".to_string(),
            ":processResources".to_string(),
            ":test".to_string(),
            ":jar".to_string(),
        ];
        recorded_calls.clear();
        let eval_2 = evaluate_task_order_with_snapshot_cache(
            &mut cache,
            &mut stats,
            &AcceleratedEvalRequest {
                project_dir: proj.path(),
                tasks: &order_2,
                gradle_args: &[],
                output_files: &output_files,
                order: &order_2,
                snapshot: &snap_cfg,
            },
            |tasks, clean| {
                recorded_calls.push((tasks.to_vec(), clean));
                // Must only execute suffix after restoring build/ via CoW!
                assert!(!clean);
                assert!(proj.path().join("build/compiled.marker").is_file());
                fs::write(proj.path().join("build/out.txt"), "suffix-passed").unwrap();
                Ok(TaskOrderEval {
                    passed: true,
                    output_hashes: hash_output_files(proj.path(), &output_files)?,
                    excerpt: String::new(),
                })
            },
        )
        .unwrap();

        assert!(eval_2.passed);
        assert_eq!(recorded_calls, vec![(vec![":test".into(), ":jar".into()], false)]);
        assert_eq!(stats.prefix_hits, 1);
        assert_eq!(stats.suffix_only_runs, 1);
        assert_eq!(stats.cow_clones, 2);

        // Exact full prefix hit (k == order.len()) returns without running tasks.
        fs::remove_dir_all(proj.path().join("build")).unwrap();
        let exact_prefix = vec![":compileJava".to_string(), ":processResources".to_string()];
        let exact_eval = evaluate_task_order_with_snapshot_cache(
            &mut cache,
            &mut stats,
            &AcceleratedEvalRequest {
                project_dir: proj.path(),
                tasks: &exact_prefix,
                gradle_args: &[],
                output_files: &[],
                order: &exact_prefix,
                snapshot: &snap_cfg,
            },
            |_tasks, _clean| panic!("exact prefix hit should not invoke runner"),
        )
        .unwrap();
        assert!(exact_eval.passed);
        assert!(proj.path().join("build/compiled.marker").is_file());
        assert_eq!(stats.prefix_hits, 2);

        // Mode None bypasses snapshot cache completely.
        let none_cfg = SnapshotRunConfig {
            mode: SnapshotMode::None,
            ..Default::default()
        };
        let mut mode_none_called = false;
        let _ = evaluate_task_order_with_snapshot_cache(
            &mut cache,
            &mut stats,
            &AcceleratedEvalRequest {
                project_dir: proj.path(),
                tasks: &order_1,
                gradle_args: &[],
                output_files: &[],
                order: &order_1,
                snapshot: &none_cfg,
            },
            |tasks, clean| {
                mode_none_called = true;
                assert!(clean);
                assert_eq!(tasks, order_1.as_slice());
                Ok(TaskOrderEval {
                    passed: true,
                    output_hashes: BTreeMap::new(),
                    excerpt: String::new(),
                })
            },
        )
        .unwrap();
        assert!(mode_none_called);

        // Check build_gradle_snapshot_args helper.
        assert_eq!(
            build_gradle_snapshot_args(
                &SnapshotRunConfig {
                    mode: SnapshotMode::Criu,
                    ..Default::default()
                },
                Some(2)
            ),
            vec!["--no-daemon"]
        );
        assert_eq!(
            build_gradle_snapshot_args(
                &SnapshotRunConfig {
                    mode: SnapshotMode::Turbo,
                    ..Default::default()
                },
                Some(3)
            ),
            vec!["-Prewind.turboPrefixUntilStep=3"]
        );

        // Prefix failure returns immediately without executing suffix or capturing snapshot.
        let fail_order = vec![":broken".to_string(), ":after".to_string()];
        let mut fail_calls = Vec::new();
        let fail_eval = evaluate_task_order_with_snapshot_cache(
            &mut cache,
            &mut stats,
            &AcceleratedEvalRequest {
                project_dir: proj.path(),
                tasks: &fail_order,
                gradle_args: &[],
                output_files: &[],
                order: &fail_order,
                snapshot: &snap_cfg,
            },
            |tasks, clean| {
                fail_calls.push((tasks.to_vec(), clean));
                Ok(TaskOrderEval {
                    passed: false,
                    output_hashes: BTreeMap::new(),
                    excerpt: "compile failed".to_string(),
                })
            },
        )
        .unwrap();
        assert!(!fail_eval.passed);
        assert_eq!(fail_eval.excerpt, "compile failed");
        assert_eq!(fail_calls, vec![(vec![":broken".into()], true)]);

        // Owned cache drops its backing directory cleanly on Drop.
        let owned_cache = BuildPrefixSnapshotCache::new_temp("owned-prefix-test").unwrap();
        let owned_path = owned_cache.root_dir().to_path_buf();
        fs::create_dir_all(&owned_path).unwrap();
        drop(owned_cache);
        assert!(!owned_path.exists());
    }

    #[test]
    fn full_order_snapshot_without_recorded_eval_runs_the_order_cold() {
        let proj = tempdir().unwrap();
        fs::write(proj.path().join("settings.gradle.kts"), "rootProject.name = \"demo\"\n").unwrap();
        let cache_dir = tempdir().unwrap();
        let mut cache = BuildPrefixSnapshotCache::new(cache_dir.path().to_path_buf());
        let mut stats = BuildSnapshotStats::default();
        let order: Vec<String> = vec![":a".to_string(), ":b".to_string()];
        let build_dir = proj.path().join("build");
        fs::create_dir_all(&build_dir).unwrap();
        fs::write(build_dir.join("state.txt"), "captured").unwrap();
        // A bare capture records no evaluation (cached_eval = None).
        cache.capture_prefix_snapshot(&order, &build_dir, None).unwrap();

        let snap_cfg = SnapshotRunConfig {
            mode: SnapshotMode::Turbo,
            threshold_steps: Some(1),
            ..Default::default()
        };
        let mut calls: Vec<(Vec<String>, bool)> = Vec::new();
        let eval = evaluate_task_order_with_snapshot_cache(
            &mut cache,
            &mut stats,
            &AcceleratedEvalRequest {
                project_dir: proj.path(),
                tasks: &order,
                gradle_args: &[],
                output_files: &[],
                order: &order,
                snapshot: &snap_cfg,
            },
            |tasks, clean| {
                calls.push((tasks.to_vec(), clean));
                Ok(TaskOrderEval {
                    passed: false,
                    output_hashes: BTreeMap::new(),
                    excerpt: "real failure".to_string(),
                })
            },
        )
        .unwrap();
        // Previously reported `passed: true` from the bare snapshot without running anything.
        assert!(!eval.passed);
        assert_eq!(calls, vec![(order.clone(), true)]);
        assert_eq!(stats.full_runs, 1);
        assert_eq!(stats.prefix_hits, 0);
    }

    #[test]
    fn evaluate_task_order_with_snapshot_cache_skips_uncached_short_prefixes() {
        let _env_lock = crate::runner::tests::lock_clear_no_cache();
        let proj = tempdir().unwrap();
        fs::write(proj.path().join("settings.gradle.kts"), "rootProject.name = \"demo\"\n").unwrap();
        let cache_dir = tempdir().unwrap();
        let mut cache = BuildPrefixSnapshotCache::new(cache_dir.path().to_path_buf());
        let mut stats = BuildSnapshotStats::default();
        let default_snap_cfg = SnapshotRunConfig {
            mode: SnapshotMode::Criu,
            threshold_steps: None,
            ..Default::default()
        };

        // 4 tasks -> uncached prefix_len = 2 (< 3) must run as a single combined invocation.
        let short_order: Vec<String> = vec![":a", ":b", ":c", ":d"]
            .into_iter()
            .map(String::from)
            .collect();
        let mut calls: Vec<(Vec<String>, bool)> = Vec::new();
        let res_short = evaluate_task_order_with_snapshot_cache(
            &mut cache,
            &mut stats,
            &AcceleratedEvalRequest {
                project_dir: proj.path(),
                tasks: &short_order,
                gradle_args: &[],
                output_files: &[],
                order: &short_order,
                snapshot: &default_snap_cfg,
            },
            |tasks, clean| {
                calls.push((tasks.to_vec(), clean));
                Ok(TaskOrderEval {
                    passed: true,
                    output_hashes: BTreeMap::new(),
                    excerpt: String::new(),
                })
            },
        )
        .unwrap();
        assert!(res_short.passed);
        assert_eq!(calls, vec![(short_order.clone(), true)]);
        assert_eq!(stats.full_runs, 1);
        assert_eq!(stats.cow_clones, 0);

        // 6 tasks -> uncached prefix_len = 3 (>= 3) splits into prefix + suffix and caches prefix.
        let long_order_1: Vec<String> = vec![":p1", ":p2", ":p3", ":s1", ":s2", ":s3"]
            .into_iter()
            .map(String::from)
            .collect();
        calls.clear();
        let res_long_1 = evaluate_task_order_with_snapshot_cache(
            &mut cache,
            &mut stats,
            &AcceleratedEvalRequest {
                project_dir: proj.path(),
                tasks: &long_order_1,
                gradle_args: &[],
                output_files: &[],
                order: &long_order_1,
                snapshot: &default_snap_cfg,
            },
            |tasks, clean| {
                calls.push((tasks.to_vec(), clean));
                fs::create_dir_all(proj.path().join("build")).unwrap();
                Ok(TaskOrderEval {
                    passed: true,
                    output_hashes: BTreeMap::new(),
                    excerpt: String::new(),
                })
            },
        )
        .unwrap();
        assert!(res_long_1.passed);
        assert_eq!(
            calls,
            vec![
                (vec![":p1".into(), ":p2".into(), ":p3".into()], true),
                (vec![":s1".into(), ":s2".into(), ":s3".into()], false),
            ]
        );
        assert_eq!(stats.cow_clones, 1);

        // Second 6-task order sharing the cached 3-task prefix hits cache.
        let long_order_2: Vec<String> = vec![":p1", ":p2", ":p3", ":s3", ":s2", ":s1"]
            .into_iter()
            .map(String::from)
            .collect();
        calls.clear();
        let _ = evaluate_task_order_with_snapshot_cache(
            &mut cache,
            &mut stats,
            &AcceleratedEvalRequest {
                project_dir: proj.path(),
                tasks: &long_order_2,
                gradle_args: &[],
                output_files: &[],
                order: &long_order_2,
                snapshot: &default_snap_cfg,
            },
            |tasks, clean| {
                calls.push((tasks.to_vec(), clean));
                Ok(TaskOrderEval {
                    passed: true,
                    output_hashes: BTreeMap::new(),
                    excerpt: String::new(),
                })
            },
        )
        .unwrap();
        assert_eq!(calls, vec![(vec![":s3".into(), ":s2".into(), ":s1".into()], false)]);
        assert_eq!(stats.prefix_hits, 1);

        // Pre-cached short prefix (len=2) is still reused even when threshold_steps is None.
        fs::create_dir_all(proj.path().join("build")).unwrap();
        let short_snap = cache
            .capture_prefix_snapshot(&[":a".into(), ":b".into()], &proj.path().join("build"), None)
            .unwrap();
        cache.insert_entry(short_snap, None);
        calls.clear();
        let _ = evaluate_task_order_with_snapshot_cache(
            &mut cache,
            &mut stats,
            &AcceleratedEvalRequest {
                project_dir: proj.path(),
                tasks: &short_order,
                gradle_args: &[],
                output_files: &[],
                order: &short_order,
                snapshot: &default_snap_cfg,
            },
            |tasks, clean| {
                calls.push((tasks.to_vec(), clean));
                Ok(TaskOrderEval {
                    passed: true,
                    output_hashes: BTreeMap::new(),
                    excerpt: String::new(),
                })
            },
        )
        .unwrap();
        assert_eq!(calls, vec![(vec![":c".into(), ":d".into()], false)]);
        assert_eq!(stats.prefix_hits, 2);
    }

    #[test]
    fn vm_verify_inputs_plan_and_vm_offline_plan_with_error_paths() {
        let proj = tempdir().unwrap();
        let tc_root = tempdir().unwrap();
        fs::write(proj.path().join("gradlew"), "#!/bin/sh\nexit 0\n").unwrap();
        fs::write(proj.path().join("settings.gradle"), "").unwrap();
        fs::create_dir_all(proj.path().join("src/main/java")).unwrap();
        fs::write(proj.path().join("src/main/java/App.java"), "class App {}").unwrap();

        create_mock_cached_jdk(
            tc_root.path(),
            JdkVendor::ZuluCrac,
            21,
            JdkOs::Linux,
            JdkArch::Arm64,
        );

        let prober = MockProber::empty()
            .with_tool("limactl")
            .with_lima_instances(vec!["rewind-criu"]);

        let plan = build_vm_verify_inputs_plan_for_host(
            proj.path(),
            ":compileJava",
            &["src/main/java/App.java".to_string()],
            &["--info".to_string()],
            None,
            &prober,
            tc_root.path(),
            "macos",
            JdkArch::Arm64,
        )
        .unwrap();

        assert_eq!(plan.vm_runtime, Some(MacosVmRuntime::Lima));
        assert_eq!(plan.vm_name, DEFAULT_CRIU_VM_NAME);
        assert!(plan.linux_jdk_home.is_some());
        assert_eq!(plan.command.program, "limactl");
        assert!(plan.mounts.iter().any(|m| {
            m.read_only && m.vm_path == Path::new("/workspace/src/main/java/App.java")
        }));
        assert!(plan
            .mounts
            .iter()
            .any(|m| !m.read_only && m.vm_path == Path::new("/workspace/build")));

        // Verify execute_vm_verify_inputs_with builds plan and invokes runner.
        let seen_program = AtomicUsize::new(0);
        let res = execute_vm_verify_inputs_with(
            proj.path(),
            ":compileJava",
            &["src/main/java/App.java".to_string()],
            &[],
            None,
            &prober,
            tc_root.path(),
            |p| {
                if p.mounts.iter().any(|m| !m.read_only) {
                    seen_program.fetch_add(1, Ordering::Relaxed);
                }
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "BUILD SUCCESSFUL".into(),
                    stderr: String::new(),
                })
            },
        );
        // On macOS or Linux with mock prober: on macOS succeeds with Lima; on Linux succeeds natively.
        assert!(res.is_ok());
        assert_eq!(seen_program.load(Ordering::Relaxed), 1);

        // Two-phase --vm-offline plan (macOS Lima + Linux native).
        let (warm_mac, off_mac) = build_vm_offline_plan_for_host(
            proj.path(),
            "gradlew",
            &["test".to_string()],
            true,
            Some("custom-vm"),
            &prober,
            tc_root.path(),
            "macos",
            JdkArch::Arm64,
        )
        .unwrap();
        assert_eq!(warm_mac.phase, "warmup");
        assert_eq!(off_mac.phase, "offline_isolated");
        assert_eq!(warm_mac.command.program, "limactl");
        assert!(warm_mac.command.args.contains(&"--dry-run".to_string()));
        assert!(!warm_mac.command.args.contains(&"--offline".to_string()));
        assert_eq!(off_mac.command.program, "limactl");
        assert!(off_mac.command.args.contains(&"unshare".to_string()));
        assert!(off_mac.command.args.contains(&"-rn".to_string()));
        assert!(off_mac.command.args.contains(&"--offline".to_string()));
        assert!(off_mac.command.args.contains(&"--no-daemon".to_string()));
        assert!(off_mac.command.args.contains(&"--max-workers=2".to_string()));

        let (warm_lin, off_lin) = build_vm_offline_plan_for_host(
            proj.path(),
            "gradlew",
            &["build".to_string()],
            false,
            None,
            &prober,
            tc_root.path(),
            "linux",
            JdkArch::X64,
        )
        .unwrap();
        assert_eq!(off_lin.command.program, "unshare");
        assert!(off_lin.command.args.contains(&"-rn".to_string()));
        assert!(off_lin.command.args.contains(&"--offline".to_string()));
        assert!(warm_lin.command.args.contains(&"--dry-run".to_string()));

        // Execute warmup -> offline order successfully.
        let mut phases = Vec::new();
        let ok_out = execute_offline_build_with(&warm_lin, &off_lin, |p| {
            phases.push(p.phase);
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: format!("ok:{}", p.phase),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert_eq!(phases, vec!["warmup", "offline_isolated"]);
        assert_eq!(ok_out.stdout, "ok:offline_isolated");

        // Warmup failure must abort before running offline phase.
        let mut phases_fail = Vec::new();
        let warm_err = execute_offline_build_with(&warm_lin, &off_lin, |p| {
            phases_fail.push(p.phase);
            Ok(GradleInvocationOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: "Could not resolve dependency".into(),
            })
        })
        .unwrap_err()
        .to_string();
        assert_eq!(phases_fail, vec!["warmup"]);
        assert!(warm_err.contains("warmup"));

        // Offline network error must fail explicitly even if exit_code == 0.
        let net_err = execute_offline_build_with(&warm_lin, &off_lin, |p| {
            if p.phase == "warmup" {
                Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "warmed".into(),
                    stderr: String::new(),
                })
            } else {
                Ok(GradleInvocationOutput {
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: "java.net.UnknownHostException: repo.maven.apache.org".into(),
                })
            }
        })
        .unwrap_err()
        .to_string();
        assert!(net_err.contains("isolated"));
    }

    #[test]
    fn build_syscall_trace_parser_and_auditor_detect_undeclared_reads_and_writes() {
        let proj = tempdir().unwrap();
        let reports_dir = proj.path().join("build/reports/rewind");
        fs::create_dir_all(&reports_dir).unwrap();
        fs::write(
            reports_dir.join("cache-fingerprints.json"),
            serde_json::json!({
                "schemaVersion": "rewind-cache-fingerprints/v1",
                "tasks": [
                    {
                        "taskPath": ":compileJava",
                        "inputFiles": {
                            "src/main/java/App.java": { "sha256": "abc" }
                        },
                        "outputFiles": [
                            "build/classes/App.class"
                        ]
                    }
                ]
            })
            .to_string(),
        )
        .unwrap();

        let cfg = AuditBuildSyscallsConfig {
            project_dir: proj.path().to_path_buf(),
            tasks: vec![":compileJava".to_string()],
            fingerprints_path: None,
            syscall_log: None,
            use_vm: false,
            criu_vm: None,
            gradle_args: Vec::new(),
        };

        // 1. All I/O declared -> passes!
        let clean_trace = format!(
            "101 openat(AT_FDCWD, \"{proj}/src/main/java/App.java\", O_RDONLY) = 3\n\
             101 openat(AT_FDCWD, \"{proj}/build/classes/App.class\", O_WRONLY|O_CREAT|O_TRUNC, 0644) = 4\n\
             101 openat(AT_FDCWD, \"/usr/lib/libc.so.6\", O_RDONLY) = 5\n\
             101 openat(AT_FDCWD, \"{proj}/missing.txt\", O_RDONLY) = -1 ENOENT (No such file)\n",
            proj = proj.path().display()
        );
        let clean_report =
            audit_build_syscalls_from_trace(&cfg, &clean_trace, "strace").unwrap();
        assert!(clean_report.passed);
        assert!(clean_report.undeclared_reads.is_empty());
        assert!(clean_report.undeclared_writes.is_empty());
        assert_eq!(clean_report.total_syscalls_parsed, 3);

        // 2. Undeclared read + openat write + rename + unlink -> all flagged!
        let dirty_trace = format!(
            "102 openat(AT_FDCWD, \"{proj}/src/main/resources/secret.txt\", O_RDONLY) = 3\n\
             102 openat(AT_FDCWD, \"{proj}/build/generated/extra.txt\", O_WRONLY|O_CREAT|O_TRUNC, 0644) = 4\n\
             102 rename(\"{proj}/build/tmp/stage.bin\", \"{proj}/build/dist/renamed.bin\") = 0\n\
             102 unlinkat(AT_FDCWD, \"{proj}/build/stale/deleted.txt\", 0) = 0\n",
            proj = proj.path().display()
        );
        let dirty_report =
            audit_build_syscalls_from_trace(&cfg, &dirty_trace, "strace").unwrap();
        assert!(!dirty_report.passed);
        assert_eq!(dirty_report.undeclared_reads.len(), 1);
        assert_eq!(
            dirty_report.undeclared_reads[0].path,
            "src/main/resources/secret.txt"
        );
        assert!(dirty_report.undeclared_reads[0]
            .suggested_fix
            .contains("@InputFile"));

        assert_eq!(dirty_report.undeclared_writes.len(), 4);
        let write_paths: Vec<&str> = dirty_report
            .undeclared_writes
            .iter()
            .map(|f| f.path.as_str())
            .collect();
        assert!(write_paths.contains(&"build/generated/extra.txt"));
        assert!(write_paths.contains(&"build/tmp/stage.bin"));
        assert!(write_paths.contains(&"build/dist/renamed.bin"));
        assert!(write_paths.contains(&"build/stale/deleted.txt"));
        assert!(dirty_report
            .undeclared_writes
            .iter()
            .all(|f| f.suggested_fix.contains("@OutputFile")));

        // 3. Also verify dtruss & JSON array trace parsing.
        let dtruss_and_rename = r#"
            open("/workspace/src/main/java/App.java\0", 0x0, 0x1B6) = 3 0
            open_nocancel("/workspace/build/dtruss-out.txt\0", 0x601, 0x1B6) = 4 0
            renameat2(AT_FDCWD, "/workspace/a.tmp", AT_FDCWD, "/workspace/b.out", RENAME_NOREPLACE) = 0
        "#;
        let parsed_dtruss = parse_build_syscall_trace(dtruss_and_rename);
        assert_eq!(parsed_dtruss.len(), 3);
        assert_eq!(parsed_dtruss[0].op, BuildSyscallOp::OpenRead);
        assert_eq!(parsed_dtruss[0].path, "/workspace/src/main/java/App.java");
        assert_eq!(parsed_dtruss[1].op, BuildSyscallOp::OpenWrite);
        assert_eq!(parsed_dtruss[1].path, "/workspace/build/dtruss-out.txt");
        assert_eq!(parsed_dtruss[2].op, BuildSyscallOp::Rename);
        assert_eq!(parsed_dtruss[2].dst_path.as_deref(), Some("/workspace/b.out"));

        let json_trace = serde_json::json!([
            { "op": "open_read", "path": "src/main/java/App.java" },
            { "op": "openat", "path": "build/classes/App.class", "flags": "O_WRONLY|O_CREAT" }
        ])
        .to_string();
        let parsed_json = parse_build_syscall_trace(&json_trace);
        assert_eq!(parsed_json.len(), 2);
        let json_report = audit_build_syscalls_from_trace(&cfg, &json_trace, "json").unwrap();
        assert!(json_report.passed);

        // 4. Verify audit_build_syscalls reads from syscall_log file when provided.
        let log_path = proj.path().join("trace.log");
        fs::write(&log_path, &dirty_trace).unwrap();
        let mut cfg_with_log = cfg.clone();
        cfg_with_log.syscall_log = Some(log_path);
        let log_report = audit_build_syscalls(&cfg_with_log).unwrap();
        assert!(!log_report.passed);
        assert_eq!(log_report.tracer_mode, "syscall_log");
        assert_eq!(log_report.undeclared_reads.len(), 1);
        assert_eq!(log_report.undeclared_writes.len(), 4);
    }

    #[test]
    fn turbo_shared_build_cache_initializes_directory_init_script_and_gradle_args() {
        let dir = tempdir().unwrap();
        let mut cache = BuildPrefixSnapshotCache::new(dir.path().to_path_buf());
        let init_script = cache.ensure_shared_build_cache().unwrap().to_path_buf();

        let cache_dir = dir.path().join("local-build-cache");
        assert!(cache_dir.is_dir());
        assert_eq!(init_script, dir.path().join("rewind-local-cache.init.gradle"));
        assert!(init_script.is_file());

        let script_text = fs::read_to_string(&init_script).unwrap();
        assert!(script_text.contains("gradle.settingsEvaluated"));
        assert!(script_text.contains("settings.buildCache"));
        assert!(script_text.contains("enabled = true"));
        assert!(script_text.contains("push = true"));
        assert!(script_text.contains(&cache_dir.to_string_lossy().to_string()));

        // Idempotent second call + argument formatting.
        let args = cache.turbo_cache_gradle_args().unwrap();
        assert_eq!(
            args,
            vec![
                "--build-cache".to_string(),
                "--init-script".to_string(),
                init_script.display().to_string(),
            ]
        );
    }

    #[test]
    fn multiproject_prefix_snapshot_captures_restores_and_prunes_stale_subproject_builds() {
        let proj = tempdir().unwrap();
        let cache_dir = tempdir().unwrap();
        let mut cache = BuildPrefixSnapshotCache::new(cache_dir.path().to_path_buf());

        // Populate root Gradle marker, root build/, sub-a/build/, nested/sub-c/build/, and buildSrc/build/.
        fs::write(proj.path().join("settings.gradle.kts"), "rootProject.name = \"multi\"\n").unwrap();
        fs::create_dir_all(proj.path().join("build")).unwrap();
        fs::write(proj.path().join("build/root.marker"), "root-v1").unwrap();

        fs::create_dir_all(proj.path().join("sub-a/build/libs")).unwrap();
        fs::write(proj.path().join("sub-a/build.gradle.kts"), "// sub-a\n").unwrap();
        fs::write(proj.path().join("sub-a/build/libs/a.jar"), "a-jar-v1").unwrap();

        fs::create_dir_all(proj.path().join("nested/sub-c/build")).unwrap();
        fs::write(proj.path().join("nested/sub-c/build.gradle.kts"), "// sub-c\n").unwrap();
        fs::write(proj.path().join("nested/sub-c/build/c.out"), "c-v1").unwrap();

        fs::create_dir_all(proj.path().join("buildSrc/build")).unwrap();
        fs::write(proj.path().join("buildSrc/build/plugin.jar"), "plugin-v1").unwrap();

        // Ignored directories should never be captured as subproject builds.
        fs::create_dir_all(proj.path().join(".gradle/build")).unwrap();
        fs::write(proj.path().join(".gradle/build/ignored.txt"), "skip").unwrap();
        fs::create_dir_all(proj.path().join("target/build")).unwrap();
        fs::write(proj.path().join("target/build/ignored.txt"), "skip").unwrap();

        let prefix = vec![":sub-a:compileJava".to_string()];
        let snap = cache
            .capture_prefix_snapshot(&prefix, &proj.path().join("build"), None)
            .unwrap();

        assert_eq!(
            snap.subproject_build_snapshots.keys().cloned().collect::<Vec<_>>(),
            vec![
                "buildSrc/build".to_string(),
                "nested/sub-c/build".to_string(),
                "sub-a/build".to_string(),
            ]
        );

        // Mutate existing subproject builds and create a stale sub-b/build after snapshot.
        fs::write(proj.path().join("sub-a/build/libs/a.jar"), "corrupted").unwrap();
        fs::write(proj.path().join("sub-a/build/extra-dirty.txt"), "dirty").unwrap();
        fs::remove_dir_all(proj.path().join("buildSrc/build")).unwrap();
        fs::create_dir_all(proj.path().join("sub-b/build")).unwrap();
        fs::write(proj.path().join("sub-b/build.gradle.kts"), "// sub-b\n").unwrap();
        fs::write(proj.path().join("sub-b/build/stale.txt"), "stale").unwrap();

        cache.restore_prefix_snapshot(&snap, proj.path()).unwrap();

        assert_eq!(
            fs::read_to_string(proj.path().join("build/root.marker")).unwrap(),
            "root-v1"
        );
        assert_eq!(
            fs::read_to_string(proj.path().join("sub-a/build/libs/a.jar")).unwrap(),
            "a-jar-v1"
        );
        assert!(!proj.path().join("sub-a/build/extra-dirty.txt").exists());
        assert_eq!(
            fs::read_to_string(proj.path().join("nested/sub-c/build/c.out")).unwrap(),
            "c-v1"
        );
        assert_eq!(
            fs::read_to_string(proj.path().join("buildSrc/build/plugin.jar")).unwrap(),
            "plugin-v1"
        );
        assert!(
            !proj.path().join("sub-b/build").exists(),
            "stale sub-b/build created after snapshot must be removed on restore"
        );
    }

    #[test]
    fn parse_build_syscall_trace_handles_expanded_linux_syscalls() {
        let trace = r#"
101 openat2(AT_FDCWD, "/workspace/src/Input.java", {flags=O_RDONLY|O_CLOEXEC, resolve=1}, 24) = 3
101 openat2(AT_FDCWD, "/workspace/build/gen.txt", {flags=O_WRONLY|O_CREAT|O_TRUNC, mode=0644}, 24) = 4
101 statx(AT_FDCWD, "/workspace/gradle.properties", AT_STATX_SYNC_AS_STAT, STATX_ALL, {stx_mask=0x7ff}) = 0
101 statx(3, "", AT_EMPTY_PATH, STATX_BASIC_STATS, {stx_mask=0x7ff}) = 0
101 newfstatat(AT_FDCWD, "/workspace/settings.gradle", {st_mode=S_IFREG|0644}, 0) = 0
101 newfstatat(3, "", {st_mode=S_IFREG|0644}, AT_EMPTY_PATH) = 0
101 getdents64(3</workspace/src/main/java>, [{d_ino=1, d_name="App.java"}], 32768) = 48
101 getdents64(4, 0x7f1234, 32768) = 0
101 execve("/usr/bin/javac", ["/usr/bin/javac", "App.java"], 0x7fff) = 0
101 statx(AT_FDCWD, "/workspace/missing.txt", AT_STATX_SYNC_AS_STAT, STATX_ALL, 0x7fff) = -1 ENOENT (No such file or directory)
"#;

        let events = parse_build_syscall_trace(trace);
        assert_eq!(events.len(), 6, "events: {events:#?}");

        assert_eq!(events[0].op, BuildSyscallOp::OpenRead);
        assert_eq!(events[0].path, "/workspace/src/Input.java");

        assert_eq!(events[1].op, BuildSyscallOp::OpenWrite);
        assert_eq!(events[1].path, "/workspace/build/gen.txt");

        assert_eq!(events[2].op, BuildSyscallOp::OpenRead);
        assert_eq!(events[2].path, "/workspace/gradle.properties");

        assert_eq!(events[3].op, BuildSyscallOp::OpenRead);
        assert_eq!(events[3].path, "/workspace/settings.gradle");

        assert_eq!(events[4].op, BuildSyscallOp::OpenRead);
        assert_eq!(events[4].path, "/workspace/src/main/java");

        assert_eq!(events[5].op, BuildSyscallOp::OpenRead);
        assert_eq!(events[5].path, "/usr/bin/javac");

        let json_trace = serde_json::json!([
            { "syscall": "openat2", "path": "build/out.bin", "flags": "O_WRONLY|O_CREAT" },
            { "syscall": "statx", "path": "src/a.txt" },
            { "syscall": "newfstatat", "path": "src/b.txt" },
            { "syscall": "getdents64", "path": "src/dir" },
            { "syscall": "execve", "path": "/bin/sh" }
        ])
        .to_string();
        let json_events = parse_build_syscall_trace(&json_trace);
        assert_eq!(json_events.len(), 5);
        assert_eq!(json_events[0].op, BuildSyscallOp::OpenWrite);
        assert_eq!(json_events[1].op, BuildSyscallOp::OpenRead);
        assert_eq!(json_events[2].op, BuildSyscallOp::OpenRead);
        assert_eq!(json_events[3].op, BuildSyscallOp::OpenRead);
        assert_eq!(json_events[4].op, BuildSyscallOp::OpenRead);
    }

    #[cfg(unix)]
    #[test]
    fn build_snapshot_clone_dir_cow_rejects_equal_and_overlapping_paths_before_removal() {
        use std::os::unix::fs::symlink;

        let dir = TempDirGuard::new("cow-overlap").unwrap();
        let root = dir.path();
        let src = root.join("parent/build");
        let sub = src.join("sub");
        let sibling_keep = root.join("parent/keep.txt");
        fs::create_dir_all(&sub).unwrap();
        fs::write(&sibling_keep, "keep-sibling").unwrap();
        fs::write(src.join("out.txt"), "keep-src").unwrap();

        let src_link = root.join("build_link");
        symlink(&src, &src_link).unwrap();

        let candidates: [PathBuf; 5] = [
            src.join("missing/.."),
            src_link.clone(),
            sub.clone(),
            src_link.join("nested"),
            root.join("parent"),
        ];
        for candidate in &candidates {
            assert!(
                clone_dir_cow(&src, candidate).is_err(),
                "expected overlap/equality error for {}",
                candidate.display()
            );
        }

        assert_eq!(fs::read_to_string(&sibling_keep).unwrap(), "keep-sibling");
        assert_eq!(fs::read_to_string(src.join("out.txt")).unwrap(), "keep-src");
    }

    #[test]
    fn prefix_snapshot_preserves_source_and_protected_build_dirs() {
        let proj = tempdir().unwrap();
        let cache_dir = tempdir().unwrap();
        let mut cache = BuildPrefixSnapshotCache::new(cache_dir.path().to_path_buf());

        // Real Gradle project with root build/, subproject sub-a/build/, source dir src/pkg/build/,
        // subproject source dir sub-a/src/pkg/build/, and a non-Gradle fixtures/non_gradle/build/.
        fs::write(proj.path().join("settings.gradle.kts"), "rootProject.name = \"demo\"\n").unwrap();
        fs::write(proj.path().join("build.gradle.kts"), "").unwrap();
        fs::create_dir_all(proj.path().join("build")).unwrap();
        fs::write(proj.path().join("build/root.marker"), "root-v1").unwrap();

        fs::create_dir_all(proj.path().join("sub-a/build/libs")).unwrap();
        fs::write(proj.path().join("sub-a/build.gradle.kts"), "").unwrap();
        fs::write(proj.path().join("sub-a/build/libs/a.jar"), "a-v1").unwrap();

        fs::create_dir_all(proj.path().join("src/pkg/build")).unwrap();
        fs::write(proj.path().join("src/pkg/build/New.java"), "class New {}").unwrap();
        fs::create_dir_all(proj.path().join("sub-a/src/pkg/build")).unwrap();
        fs::write(proj.path().join("sub-a/src/pkg/build/SubNew.java"), "class SubNew {}").unwrap();
        fs::create_dir_all(proj.path().join("fixtures/non_gradle/build")).unwrap();
        fs::write(proj.path().join("fixtures/non_gradle/build/keep.txt"), "keep-me").unwrap();

        let snap = cache
            .capture_prefix_snapshot(&[":a".to_string()], &proj.path().join("build"), None)
            .unwrap();
        assert_eq!(
            snap.subproject_build_snapshots.keys().cloned().collect::<Vec<_>>(),
            vec!["sub-a/build".to_string()]
        );

        // Mutate tracked build outputs, create new source/non-Gradle files and a stale Gradle subproject build.
        fs::write(proj.path().join("build/root.marker"), "dirty").unwrap();
        fs::write(proj.path().join("sub-a/build/libs/a.jar"), "dirty").unwrap();
        fs::write(proj.path().join("src/pkg/build/After.java"), "class After {}").unwrap();
        fs::write(proj.path().join("fixtures/non_gradle/build/after.txt"), "keep-after").unwrap();
        fs::create_dir_all(proj.path().join("sub-b/build")).unwrap();
        fs::write(proj.path().join("sub-b/build.gradle.kts"), "").unwrap();
        fs::write(proj.path().join("sub-b/build/stale.txt"), "stale").unwrap();
        fs::create_dir_all(proj.path().join("fixtures/other/build")).unwrap();
        fs::write(proj.path().join("fixtures/other/build/keep2.txt"), "keep2").unwrap();

        cache.restore_prefix_snapshot(&snap, proj.path()).unwrap();

        assert_eq!(fs::read_to_string(proj.path().join("build/root.marker")).unwrap(), "root-v1");
        assert_eq!(fs::read_to_string(proj.path().join("sub-a/build/libs/a.jar")).unwrap(), "a-v1");
        assert!(!proj.path().join("sub-b/build").exists());
        assert_eq!(fs::read_to_string(proj.path().join("src/pkg/build/New.java")).unwrap(), "class New {}");
        assert_eq!(fs::read_to_string(proj.path().join("src/pkg/build/After.java")).unwrap(), "class After {}");
        assert_eq!(fs::read_to_string(proj.path().join("sub-a/src/pkg/build/SubNew.java")).unwrap(), "class SubNew {}");
        assert_eq!(fs::read_to_string(proj.path().join("fixtures/non_gradle/build/keep.txt")).unwrap(), "keep-me");
        assert_eq!(fs::read_to_string(proj.path().join("fixtures/non_gradle/build/after.txt")).unwrap(), "keep-after");
        assert_eq!(fs::read_to_string(proj.path().join("fixtures/other/build/keep2.txt")).unwrap(), "keep2");

        // Included build / protected build directory containing build.gradle.kts & src/ must not be wiped on restore.
        let inc_proj = tempdir().unwrap();
        let inc_cache_dir = tempdir().unwrap();
        let mut inc_cache = BuildPrefixSnapshotCache::new(inc_cache_dir.path().to_path_buf());
        fs::write(inc_proj.path().join("settings.gradle.kts"), "includeBuild(\"build\")\n").unwrap();
        fs::create_dir_all(inc_proj.path().join("build/src")).unwrap();
        fs::write(inc_proj.path().join("build/build.gradle.kts"), "plugins {}\n").unwrap();
        fs::write(inc_proj.path().join("build/src/Helper.java"), "class Helper {}").unwrap();
        fs::create_dir_all(inc_proj.path().join("sub-m/build/src")).unwrap();
        fs::write(inc_proj.path().join("sub-m/build.gradle.kts"), "").unwrap();
        fs::write(inc_proj.path().join("sub-m/build/src/SubHelper.java"), "class SubHelper {}").unwrap();

        let inc_snap = inc_cache
            .capture_prefix_snapshot(&[":a".to_string()], &inc_proj.path().join("build"), None)
            .unwrap();
        assert!(inc_snap.subproject_build_snapshots.is_empty());

        fs::write(inc_proj.path().join("build/src/Helper.java"), "class HelperV2 {}").unwrap();
        fs::write(inc_proj.path().join("sub-m/build/src/SubHelper.java"), "class SubHelperV2 {}").unwrap();
        inc_cache.restore_prefix_snapshot(&inc_snap, inc_proj.path()).unwrap();

        assert_eq!(
            fs::read_to_string(inc_proj.path().join("build/build.gradle.kts")).unwrap(),
            "plugins {}\n"
        );
        assert_eq!(
            fs::read_to_string(inc_proj.path().join("build/src/Helper.java")).unwrap(),
            "class HelperV2 {}"
        );
        assert_eq!(
            fs::read_to_string(inc_proj.path().join("sub-m/build/src/SubHelper.java")).unwrap(),
            "class SubHelperV2 {}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn restore_prefix_snapshot_rejects_symlink_ancestor_and_build_dir_without_outside_mutation() {
        use std::os::unix::fs::symlink;

        let proj = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let cache_dir = tempdir().unwrap();
        let mut cache = BuildPrefixSnapshotCache::new(cache_dir.path().to_path_buf());

        fs::write(proj.path().join("settings.gradle.kts"), "rootProject.name = \"demo\"\n").unwrap();
        fs::write(proj.path().join("build.gradle.kts"), "").unwrap();
        fs::create_dir_all(proj.path().join("build")).unwrap();
        fs::write(proj.path().join("build/root.txt"), "v1").unwrap();
        fs::create_dir_all(proj.path().join("sub-a/build")).unwrap();
        fs::write(proj.path().join("sub-a/build.gradle.kts"), "").unwrap();
        fs::write(proj.path().join("sub-a/build/out.txt"), "sub-v1").unwrap();

        let snap = cache
            .capture_prefix_snapshot(&[":sub-a:build".to_string()], &proj.path().join("build"), None)
            .unwrap();

        // Replace `sub-a` with a symlink pointing outside the project root.
        let outside_sub = outside.path().join("victim-sub");
        fs::create_dir_all(outside_sub.join("build")).unwrap();
        fs::write(outside_sub.join("build/keep.txt"), "do-not-delete").unwrap();
        fs::remove_dir_all(proj.path().join("sub-a")).unwrap();
        symlink(&outside_sub, proj.path().join("sub-a")).unwrap();

        let err = cache
            .restore_prefix_snapshot(&snap, proj.path())
            .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("symlink"), "unexpected error: {msg}");
        assert_eq!(
            fs::read_to_string(outside_sub.join("build/keep.txt")).unwrap(),
            "do-not-delete"
        );

        // Also reject root `build` replaced by a symlink pointing outside the project root.
        fs::remove_file(proj.path().join("sub-a")).unwrap();
        fs::create_dir_all(proj.path().join("sub-a/build")).unwrap();
        fs::write(proj.path().join("sub-a/build.gradle.kts"), "").unwrap();
        let outside_build = outside.path().join("victim-root-build");
        fs::create_dir_all(&outside_build).unwrap();
        fs::write(outside_build.join("important.txt"), "keep-root").unwrap();
        fs::remove_dir_all(proj.path().join("build")).unwrap();
        symlink(&outside_build, proj.path().join("build")).unwrap();

        let err_root = cache
            .restore_prefix_snapshot(&snap, proj.path())
            .unwrap_err();
        let msg_root = format!("{err_root:#}");
        assert!(msg_root.contains("symlink"), "unexpected error: {msg_root}");
        assert_eq!(
            fs::read_to_string(outside_build.join("important.txt")).unwrap(),
            "keep-root"
        );
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_rejects_backslash_dir_names_and_traversal_keys() {
        let proj = tempdir().unwrap();
        let cache_dir = tempdir().unwrap();
        let mut cache = BuildPrefixSnapshotCache::new(cache_dir.path().to_path_buf());

        fs::write(proj.path().join("settings.gradle.kts"), "rootProject.name = \"demo\"\n").unwrap();
        fs::write(proj.path().join("build.gradle.kts"), "").unwrap();
        fs::create_dir_all(proj.path().join("build")).unwrap();

        let evil_dir = proj.path().join(r"..\escape");
        fs::create_dir_all(evil_dir.join("build")).unwrap();
        fs::write(evil_dir.join("build.gradle.kts"), "").unwrap();

        let err = cache
            .capture_prefix_snapshot(&[":a".to_string()], &proj.path().join("build"), None)
            .unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("invalid subproject snapshot path component"),
            "{msg}"
        );

        // Restore must also reject crafted snapshot keys with traversal, backslashes, or leading `/`.
        fs::remove_dir_all(&evil_dir).unwrap();
        let valid_snap = cache
            .capture_prefix_snapshot(&[":a".to_string()], &proj.path().join("build"), None)
            .unwrap();
        let fake_sub_src = cache_dir.path().join("fake-sub");
        fs::create_dir_all(&fake_sub_src).unwrap();
        for bad_key in [
            "../outside/build",
            "/tmp/abs/build",
            r"sub\a/build",
            "sub/./build",
            "sub//build",
            "docs",
            "sub/docs",
            "build",
            "src/pkg/build",
        ] {
            assert!(
                validate_snapshot_rel_key(bad_key).is_err(),
                "expected key rejection for {bad_key}"
            );
            let mut bad_snap = valid_snap.clone();
            bad_snap
                .subproject_build_snapshots
                .insert(bad_key.to_string(), fake_sub_src.clone());
            assert!(
                cache.restore_prefix_snapshot(&bad_snap, proj.path()).is_err(),
                "restore_prefix_snapshot must reject key {bad_key}"
            );
        }
    }

    #[test]
    fn o_rust_01_and_02_restore_preserves_deep_nested_included_build_and_preflights_before_mutation() {
        let proj = tempdir().unwrap();
        let cache_dir = tempdir().unwrap();
        let mut cache = BuildPrefixSnapshotCache::new(cache_dir.path().to_path_buf());

        // Real Gradle project with root build/, .gradle/, sub-a/build/, and sub-stale/build/.
        fs::write(proj.path().join("settings.gradle.kts"), "rootProject.name = \"demo\"\n").unwrap();
        fs::write(proj.path().join("build.gradle.kts"), "").unwrap();
        fs::create_dir_all(proj.path().join("build")).unwrap();
        fs::write(proj.path().join("build/root.marker"), "snap-v1").unwrap();
        fs::create_dir_all(proj.path().join(".gradle")).unwrap();
        fs::write(proj.path().join(".gradle/state.bin"), "gradle-v1").unwrap();
        fs::create_dir_all(proj.path().join("sub-a/build")).unwrap();
        fs::write(proj.path().join("sub-a/build.gradle.kts"), "").unwrap();
        fs::write(proj.path().join("sub-a/build/a.txt"), "a-v1").unwrap();
        fs::create_dir_all(proj.path().join("docs")).unwrap();

        let snap = cache
            .capture_prefix_snapshot(
                &[":a".to_string()],
                &proj.path().join("build"),
                Some(&proj.path().join(".gradle")),
            )
            .unwrap();

        // Mutate build/ and .gradle/ and add a stale subproject build.
        fs::write(proj.path().join("build/root.marker"), "live-v2").unwrap();
        fs::write(proj.path().join(".gradle/state.bin"), "live-gradle-v2").unwrap();
        fs::create_dir_all(proj.path().join("sub-stale/build")).unwrap();
        fs::write(proj.path().join("sub-stale/build.gradle.kts"), "").unwrap();
        fs::write(proj.path().join("sub-stale/build/keep.txt"), "keep-stale").unwrap();

        // Crafted snapshot with invalid subproject keys (`docs`, `docs/build`): preflight must
        // reject BEFORE modifying root build/, .gradle/, or sub-stale/build/.
        let fake_src = cache_dir.path().join("fake-sub-build");
        fs::create_dir_all(&fake_src).unwrap();
        for bad_key in ["docs", "docs/build"] {
            let mut crafted = snap.clone();
            crafted
                .subproject_build_snapshots
                .insert(bad_key.to_string(), fake_src.clone());
            assert!(
                cache.restore_prefix_snapshot(&crafted, proj.path()).is_err(),
                "expected preflight rejection for {bad_key}"
            );
            assert_eq!(
                fs::read_to_string(proj.path().join("build/root.marker")).unwrap(),
                "live-v2"
            );
            assert_eq!(
                fs::read_to_string(proj.path().join(".gradle/state.bin")).unwrap(),
                "live-gradle-v2"
            );
            assert_eq!(
                fs::read_to_string(proj.path().join("sub-stale/build/keep.txt")).unwrap(),
                "keep-stale"
            );
        }

        // Deeply nested included build inside `build/tools/sub/settings.gradle` must not be wiped.
        let deep_proj = tempdir().unwrap();
        let deep_cache_dir = tempdir().unwrap();
        let mut deep_cache = BuildPrefixSnapshotCache::new(deep_cache_dir.path().to_path_buf());
        fs::write(deep_proj.path().join("settings.gradle.kts"), "").unwrap();
        fs::create_dir_all(deep_proj.path().join("build/tools/sub")).unwrap();
        fs::write(
            deep_proj.path().join("build/tools/sub/settings.gradle"),
            "rootProject.name = 'nested'\n",
        )
        .unwrap();
        let deep_snap = deep_cache
            .capture_prefix_snapshot(&[":a".to_string()], &deep_proj.path().join("build"), None)
            .unwrap();
        deep_cache
            .restore_prefix_snapshot(&deep_snap, deep_proj.path())
            .unwrap();
        assert!(deep_proj.path().join("build/tools/sub/settings.gradle").is_file());
    }

    #[test]
    fn p_rust_02_restore_prefix_snapshot_requires_gradle_project_and_preserves_unrelated_build_dirs() {
        let src_proj = tempdir().unwrap();
        let cache_dir = tempdir().unwrap();
        let mut cache = BuildPrefixSnapshotCache::new(cache_dir.path().to_path_buf());

        fs::write(src_proj.path().join("settings.gradle.kts"), "rootProject.name = \"src\"\n").unwrap();
        fs::create_dir_all(src_proj.path().join("build")).unwrap();
        fs::write(src_proj.path().join("build/out.txt"), "snap-out").unwrap();
        fs::create_dir_all(src_proj.path().join(".gradle")).unwrap();
        fs::write(src_proj.path().join(".gradle/cache.bin"), "snap-gradle").unwrap();
        // Unrelated `tools/build` without Gradle marker must never be captured.
        fs::create_dir_all(src_proj.path().join("tools/build")).unwrap();
        fs::write(src_proj.path().join("tools/build/tool.bin"), "keep-tool").unwrap();

        let snap = cache
            .capture_prefix_snapshot(
                &[":a".to_string()],
                &src_proj.path().join("build"),
                Some(&src_proj.path().join(".gradle")),
            )
            .unwrap();
        assert!(snap.subproject_build_snapshots.is_empty());

        // 1. Restoring into a non-Gradle directory must fail before modifying `build/`,
        //    `.gradle/`, or `tools/build/`.
        let non_gradle = tempdir().unwrap();
        fs::create_dir_all(non_gradle.path().join("build")).unwrap();
        fs::write(non_gradle.path().join("build/keep.txt"), "keep-root-build").unwrap();
        fs::create_dir_all(non_gradle.path().join(".gradle")).unwrap();
        fs::write(non_gradle.path().join(".gradle/keep.bin"), "keep-dot-gradle").unwrap();
        fs::create_dir_all(non_gradle.path().join("tools/build")).unwrap();
        fs::write(non_gradle.path().join("tools/build/keep.bin"), "keep-tools-build").unwrap();

        let err = cache
            .restore_prefix_snapshot(&snap, non_gradle.path())
            .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("not a real Gradle project"), "{msg}");
        assert_eq!(
            fs::read_to_string(non_gradle.path().join("build/keep.txt")).unwrap(),
            "keep-root-build"
        );
        assert_eq!(
            fs::read_to_string(non_gradle.path().join(".gradle/keep.bin")).unwrap(),
            "keep-dot-gradle"
        );
        assert_eq!(
            fs::read_to_string(non_gradle.path().join("tools/build/keep.bin")).unwrap(),
            "keep-tools-build"
        );

        // 2. Restoring into a real Gradle project also preserves unrelated `tools/build/`
        //    and rejects crafted snapshots targeting `tools/build`.
        let real_gradle = tempdir().unwrap();
        fs::write(real_gradle.path().join("settings.gradle.kts"), "rootProject.name = \"dst\"\n").unwrap();
        fs::create_dir_all(real_gradle.path().join("build")).unwrap();
        fs::write(real_gradle.path().join("build/old.txt"), "stale").unwrap();
        fs::create_dir_all(real_gradle.path().join("tools/build")).unwrap();
        fs::write(real_gradle.path().join("tools/build/keep.bin"), "keep-tools-build").unwrap();

        cache.restore_prefix_snapshot(&snap, real_gradle.path()).unwrap();
        assert_eq!(
            fs::read_to_string(real_gradle.path().join("build/out.txt")).unwrap(),
            "snap-out"
        );
        assert_eq!(
            fs::read_to_string(real_gradle.path().join("tools/build/keep.bin")).unwrap(),
            "keep-tools-build"
        );

        let fake_tools_snap = cache_dir.path().join("fake-tools-build");
        fs::create_dir_all(&fake_tools_snap).unwrap();
        let mut crafted = snap.clone();
        crafted
            .subproject_build_snapshots
            .insert("tools/build".to_string(), fake_tools_snap);
        let err_sub = cache
            .restore_prefix_snapshot(&crafted, real_gradle.path())
            .unwrap_err();
        assert!(
            format!("{err_sub:#}").contains("not a Gradle subproject or buildSrc"),
            "{err_sub:#}"
        );
    }

    #[test]
    fn s_rust_03_restore_prefix_snapshot_rejects_regular_file_and_special_entry_at_destination_leaf() {
        let proj = tempdir().unwrap();
        let cache_dir = tempdir().unwrap();
        let mut cache = BuildPrefixSnapshotCache::new(cache_dir.path().to_path_buf());

        fs::write(proj.path().join("settings.gradle.kts"), "rootProject.name = \"demo\"\n").unwrap();
        fs::create_dir_all(proj.path().join("build")).unwrap();
        fs::write(proj.path().join("build/root.txt"), "snap-root").unwrap();
        fs::create_dir_all(proj.path().join(".gradle")).unwrap();
        fs::write(proj.path().join(".gradle/state.bin"), "snap-gradle").unwrap();
        fs::create_dir_all(proj.path().join("sub-a/build")).unwrap();
        fs::write(proj.path().join("sub-a/build.gradle.kts"), "").unwrap();
        fs::write(proj.path().join("sub-a/build/a.txt"), "snap-sub").unwrap();

        let snap = cache
            .capture_prefix_snapshot(
                &[":a".to_string()],
                &proj.path().join("build"),
                Some(&proj.path().join(".gradle")),
            )
            .unwrap();

        // 1. Replace `.gradle` with a regular file and mutate `build/` + add stale `sub-stale/build/`.
        // Preflight must reject BEFORE removing `.gradle` or mutating `build/` or `sub-stale/build/`.
        fs::write(proj.path().join("build/root.txt"), "live-root").unwrap();
        fs::create_dir_all(proj.path().join("sub-stale/build")).unwrap();
        fs::write(proj.path().join("sub-stale/build.gradle.kts"), "").unwrap();
        fs::write(proj.path().join("sub-stale/build/keep.txt"), "keep-stale").unwrap();
        fs::remove_dir_all(proj.path().join(".gradle")).unwrap();
        fs::write(proj.path().join(".gradle"), "precious-regular-file").unwrap();

        let err_file = cache
            .restore_prefix_snapshot(&snap, proj.path())
            .unwrap_err();
        assert!(
            format!("{err_file:#}").contains("not a directory"),
            "{err_file:#}"
        );
        assert_eq!(
            fs::read_to_string(proj.path().join(".gradle")).unwrap(),
            "precious-regular-file"
        );
        assert_eq!(
            fs::read_to_string(proj.path().join("build/root.txt")).unwrap(),
            "live-root"
        );
        assert_eq!(
            fs::read_to_string(proj.path().join("sub-stale/build/keep.txt")).unwrap(),
            "keep-stale"
        );

        // 2. Replace `sub-a/build` with a regular file: preflight must reject before modifying anything.
        fs::remove_file(proj.path().join(".gradle")).unwrap();
        fs::create_dir_all(proj.path().join(".gradle")).unwrap();
        fs::write(proj.path().join(".gradle/state.bin"), "live-gradle").unwrap();
        fs::remove_dir_all(proj.path().join("sub-a/build")).unwrap();
        fs::write(proj.path().join("sub-a/build"), "regular-sub-build").unwrap();

        let err_sub = cache
            .restore_prefix_snapshot(&snap, proj.path())
            .unwrap_err();
        assert!(
            format!("{err_sub:#}").contains("not a directory"),
            "{err_sub:#}"
        );
        assert_eq!(
            fs::read_to_string(proj.path().join("sub-a/build")).unwrap(),
            "regular-sub-build"
        );
        assert_eq!(
            fs::read_to_string(proj.path().join("build/root.txt")).unwrap(),
            "live-root"
        );
        assert_eq!(
            fs::read_to_string(proj.path().join(".gradle/state.bin")).unwrap(),
            "live-gradle"
        );

        // 3. Unix special entry (FIFO) at `.gradle` must also be rejected during preflight.
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileTypeExt;
            fs::remove_file(proj.path().join("sub-a/build")).unwrap();
            fs::create_dir_all(proj.path().join("sub-a/build")).unwrap();
            fs::remove_dir_all(proj.path().join(".gradle")).unwrap();
            let fifo_path = proj.path().join(".gradle");
            if Command::new("mkfifo")
                .arg(&fifo_path)
                .status()
                .is_ok_and(|s| s.success())
            {
                let err_fifo = cache
                    .restore_prefix_snapshot(&snap, proj.path())
                    .unwrap_err();
                assert!(
                    format!("{err_fifo:#}").contains("not a directory"),
                    "{err_fifo:#}"
                );
                assert!(
                    fs::symlink_metadata(&fifo_path).unwrap().file_type().is_fifo(),
                    "FIFO at .gradle must not be deleted"
                );
                assert_eq!(
                    fs::read_to_string(proj.path().join("build/root.txt")).unwrap(),
                    "live-root"
                );
            }
        }
    }

    #[test]
    fn u_stat_03_snapshot_cache_separates_entries_by_full_request_context() {
        let _env_lock = crate::runner::tests::lock_clear_no_cache();
        let proj_a = tempdir().unwrap();
        let proj_b = tempdir().unwrap();
        for p in [proj_a.path(), proj_b.path()] {
            fs::write(p.join("settings.gradle.kts"), "rootProject.name = \"demo\"\n").unwrap();
            fs::write(p.join("build.gradle.kts"), "").unwrap();
        }
        let cache_dir = tempdir().unwrap();
        let mut cache = BuildPrefixSnapshotCache::new(cache_dir.path().to_path_buf());
        let mut stats = BuildSnapshotStats::default();

        let order_prefix = vec![":p1".to_string(), ":p2".to_string(), ":p3".to_string()];
        let order_1 = vec![
            ":p1".to_string(),
            ":p2".to_string(),
            ":p3".to_string(),
            ":s1".to_string(),
            ":s2".to_string(),
            ":s3".to_string(),
        ];
        let order_2 = vec![
            ":p1".to_string(),
            ":p2".to_string(),
            ":p3".to_string(),
            ":s3".to_string(),
            ":s2".to_string(),
            ":s1".to_string(),
        ];

        let cfg_alpha = SnapshotRunConfig {
            mode: SnapshotMode::Vm,
            threshold_steps: Some(3),
            jdk_vendor: Some("temurin".to_string()),
            jdk_version: Some(17),
            ..Default::default()
        };
        let args_alpha = vec!["-Pmode=alpha".to_string(), "--offline".to_string()];

        // 1. Seed cache under proj_a + args_alpha + cfg_alpha.
        let mut calls: Vec<(Vec<String>, bool)> = Vec::new();
        let eval_1 = evaluate_task_order_with_snapshot_cache(
            &mut cache,
            &mut stats,
            &AcceleratedEvalRequest {
                project_dir: proj_a.path(),
                tasks: &order_1,
                gradle_args: &args_alpha,
                output_files: &[],
                order: &order_1,
                snapshot: &cfg_alpha,
            },
            |tasks, clean| {
                calls.push((tasks.to_vec(), clean));
                fs::create_dir_all(proj_a.path().join("build")).unwrap();
                fs::write(proj_a.path().join("build/mode.txt"), "alpha").unwrap();
                Ok(TaskOrderEval {
                    passed: true,
                    output_hashes: BTreeMap::new(),
                    excerpt: String::new(),
                })
            },
        )
        .unwrap();
        assert!(eval_1.passed);
        assert_eq!(stats.prefix_hits, 0);
        assert_eq!(
            calls,
            vec![
                (vec![":p1".into(), ":p2".into(), ":p3".into()], true),
                (vec![":s1".into(), ":s2".into(), ":s3".into()], false),
            ]
        );

        // 2. Varying Gradle args (`-Pmode=beta`) must NOT hit prefix or exact-prefix cache!
        let args_beta = vec!["-Pmode=beta".to_string(), "--offline".to_string()];
        calls.clear();
        let eval_diff_args = evaluate_task_order_with_snapshot_cache(
            &mut cache,
            &mut stats,
            &AcceleratedEvalRequest {
                project_dir: proj_a.path(),
                tasks: &order_prefix,
                gradle_args: &args_beta,
                output_files: &[],
                order: &order_prefix,
                snapshot: &cfg_alpha,
            },
            |tasks, clean| {
                calls.push((tasks.to_vec(), clean));
                Ok(TaskOrderEval {
                    passed: false,
                    output_hashes: BTreeMap::new(),
                    excerpt: "beta failed".to_string(),
                })
            },
        )
        .unwrap();
        assert!(!eval_diff_args.passed);
        assert_eq!(stats.prefix_hits, 0);
        assert_eq!(calls, vec![(order_prefix.clone(), true)]);

        // 3. Varying project_dir (`proj_b`) must NOT hit cache!
        calls.clear();
        let _ = evaluate_task_order_with_snapshot_cache(
            &mut cache,
            &mut stats,
            &AcceleratedEvalRequest {
                project_dir: proj_b.path(),
                tasks: &order_prefix,
                gradle_args: &args_alpha,
                output_files: &[],
                order: &order_prefix,
                snapshot: &cfg_alpha,
            },
            |tasks, clean| {
                calls.push((tasks.to_vec(), clean));
                Ok(TaskOrderEval {
                    passed: true,
                    output_hashes: BTreeMap::new(),
                    excerpt: String::new(),
                })
            },
        )
        .unwrap();
        assert_eq!(stats.prefix_hits, 0);
        assert_eq!(calls, vec![(order_prefix.clone(), true)]);

        // 4. Varying JDK version / snapshot mode must NOT hit cache!
        let cfg_jdk21 = SnapshotRunConfig {
            jdk_version: Some(21),
            ..cfg_alpha.clone()
        };
        let cfg_turbo = SnapshotRunConfig {
            mode: SnapshotMode::Turbo,
            turbo_prefix_until_step: Some(2),
            ..cfg_alpha.clone()
        };
        for incompatible_cfg in [&cfg_jdk21, &cfg_turbo] {
            calls.clear();
            let _ = evaluate_task_order_with_snapshot_cache(
                &mut cache,
                &mut stats,
                &AcceleratedEvalRequest {
                    project_dir: proj_a.path(),
                    tasks: &order_prefix,
                    gradle_args: &args_alpha,
                    output_files: &[],
                    order: &order_prefix,
                    snapshot: incompatible_cfg,
                },
                |tasks, clean| {
                    calls.push((tasks.to_vec(), clean));
                    Ok(TaskOrderEval {
                        passed: true,
                        output_hashes: BTreeMap::new(),
                        excerpt: String::new(),
                    })
                },
            )
            .unwrap();
            assert_eq!(stats.prefix_hits, 0);
            assert_eq!(calls, vec![(order_prefix.clone(), true)]);
        }

        // 5. Same context (`proj_a` + `args_alpha` + `cfg_alpha`) with a new suffix DOES hit!
        fs::remove_dir_all(proj_a.path().join("build")).unwrap();
        calls.clear();
        let eval_hit = evaluate_task_order_with_snapshot_cache(
            &mut cache,
            &mut stats,
            &AcceleratedEvalRequest {
                project_dir: proj_a.path(),
                tasks: &order_2,
                gradle_args: &args_alpha,
                output_files: &[],
                order: &order_2,
                snapshot: &cfg_alpha,
            },
            |tasks, clean| {
                calls.push((tasks.to_vec(), clean));
                assert!(!clean);
                assert_eq!(
                    fs::read_to_string(proj_a.path().join("build/mode.txt")).unwrap(),
                    "alpha"
                );
                Ok(TaskOrderEval {
                    passed: true,
                    output_hashes: BTreeMap::new(),
                    excerpt: String::new(),
                })
            },
        )
        .unwrap();
        assert!(eval_hit.passed);
        assert_eq!(stats.prefix_hits, 1);
        assert_eq!(
            calls,
            vec![(vec![":s3".into(), ":s2".into(), ":s1".into()], false)]
        );

        // 6. SnapshotCacheContext::matches rejects env_digest mismatches.
        let ctx_a = SnapshotCacheContext {
            project_dir: Some(proj_a.path().to_path_buf()),
            project_input_fingerprint: None,
            tracked_extra_outputs: BTreeSet::new(),
            gradle_args: args_alpha.clone(),
            snapshot_mode: Some(SnapshotMode::Vm),
            criu_vm: None,
            turbo_prefix_until_step: None,
            jdk_vendor: Some("temurin".to_string()),
            jdk_version: Some(17),
            env_digest: [1u8; 32],
        };
        let mut ctx_b = ctx_a.clone();
        ctx_b.env_digest = [2u8; 32];
        assert!(ctx_a.matches(&ctx_a));
        assert!(!ctx_a.matches(&ctx_b));
    }

    #[test]
    fn u_stat_05_rejoins_multithreaded_strace_unfinished_and_resumed_lines() {
        let trace = "\
101 openat(AT_FDCWD, \"/ws/src/HiddenA.java\", O_RDONLY <unfinished ...>
102 openat(AT_FDCWD, \"/ws/build/dirtyA.bin\", O_WRONLY|O_CREAT|O_TRUNC, <unfinished ...>
[pid 202] 12:00:01.000100 statx(AT_FDCWD, \"/ws/src/StatInput.txt\", AT_STATX_SYNC_AS_STAT, <unfinished ...>
303 12:00:01.000200 openat(AT_FDCWD, \"/ws/src/ShouldIgnoreMiss.txt\", O_RDONLY <unfinished ...>
404 openat(AT_FDCWD, \"/ws/src/Interrupted.txt\", O_RDONLY <unfinished ...>
102 <... openat resumed> 0644) = 5
101 <... openat resumed> ) = 4
[pid 202] 12:00:01.000300 <... statx resumed> STATX_ALL, {stx_mask=0x7ff}) = 0
303 12:00:01.000400 <... openat resumed> ) = -1 ENOENT (No such file or directory)
404 openat(AT_FDCWD, \"/ws/src/SignalHandlerRead.txt\", O_RDONLY) = 6
404 <... openat resumed> ) = ? ERESTARTSYS (To be restarted)
505 renameat2(AT_FDCWD, \"/ws/build/src.bin\", AT_FDCWD, <unfinished ...>
606 unlinkat(AT_FDCWD, <unfinished ...>
606 <... unlinkat resumed> \"/ws/build/removed.bin\", 0) = 0
505 <... renameat2 resumed> \"/ws/build/dst.bin\", RENAME_NOREPLACE) = 0
";
        let events = parse_build_syscall_trace(trace);
        let paths: Vec<(BuildSyscallOp, &str, Option<&str>)> = events
            .iter()
            .map(|e| (e.op, e.path.as_str(), e.dst_path.as_deref()))
            .collect();

        assert_eq!(
            paths,
            vec![
                (BuildSyscallOp::OpenWrite, "/ws/build/dirtyA.bin", None),
                (BuildSyscallOp::OpenRead, "/ws/src/HiddenA.java", None),
                (BuildSyscallOp::OpenRead, "/ws/src/StatInput.txt", None),
                (BuildSyscallOp::OpenRead, "/ws/src/SignalHandlerRead.txt", None),
                (BuildSyscallOp::Unlink, "/ws/build/removed.bin", None),
                (
                    BuildSyscallOp::Rename,
                    "/ws/build/src.bin",
                    Some("/ws/build/dst.bin"),
                ),
            ],
            "parsed events: {events:#?}"
        );

        let proj = tempdir().unwrap();
        fs::create_dir_all(proj.path().join("build/reports/rewind")).unwrap();
        fs::write(
            proj.path().join("build/reports/rewind/task-io-manifest.json"),
            r#"{"tasks": [{"taskPath": ":app", "inputFiles": ["src/Main.java"], "outputFiles": ["build/declared.out"]}]}"#,
        )
        .unwrap();
        let proj_str = proj.path().display().to_string();
        let mt_audit_trace = format!(
            "\
701 openat(AT_FDCWD, \"{proj_str}/src/Undeclared.java\", O_RDONLY <unfinished ...>
702 openat(AT_FDCWD, \"{proj_str}/build/declared.out\", O_WRONLY|O_CREAT, 0644) = 3
703 renameat(AT_FDCWD, \"{proj_str}/build/undeclared_src.dat\", AT_FDCWD, \"{proj_str}/build/declared.out\" <unfinished ...>
701 <... openat resumed> ) = 4
703 <... renameat resumed> ) = 0
"
        );
        let cfg = AuditBuildSyscallsConfig {
            project_dir: proj.path().to_path_buf(),
            tasks: vec![":app".to_string()],
            fingerprints_path: None,
            syscall_log: None,
            use_vm: false,
            criu_vm: None,
            gradle_args: Vec::new(),
        };
        let rep = audit_build_syscalls_from_trace(&cfg, &mt_audit_trace, "syscall_log").unwrap();
        assert!(!rep.passed);
        assert_eq!(rep.undeclared_reads.len(), 1);
        assert_eq!(rep.undeclared_reads[0].path, "src/Undeclared.java");
        assert_eq!(rep.undeclared_writes.len(), 1);
        assert_eq!(rep.undeclared_writes[0].path, "build/undeclared_src.dat");
    }

    #[test]
    fn u_stat_06_rename_validates_both_source_and_destination_as_writes() {
        let proj = tempdir().unwrap();
        fs::create_dir_all(proj.path().join("build/reports/rewind")).unwrap();
        fs::write(
            proj.path().join("build/reports/rewind/task-io-manifest.json"),
            r#"{
                "tasks": [{
                    "taskPath": ":pack",
                    "inputFiles": ["src/keep.dat"],
                    "outputFiles": ["build/declared/stage.bin", "build/declared/final.bin"]
                }]
            }"#,
        )
        .unwrap();

        let p = proj.path().display().to_string();
        let cfg = AuditBuildSyscallsConfig {
            project_dir: proj.path().to_path_buf(),
            tasks: vec![":pack".to_string()],
            fingerprints_path: None,
            syscall_log: None,
            use_vm: false,
            criu_vm: None,
            gradle_args: Vec::new(),
        };

        // 1. Renaming an undeclared (or input-only!) source into a declared output MUST fail.
        let trace_undeclared_src = format!(
            "\
10 rename(\"{p}/src/keep.dat\", \"{p}/build/declared/final.bin\") = 0
10 renameat(AT_FDCWD, \"{p}/build/undeclared_tmp.dat\", AT_FDCWD, \"{p}/build/declared/stage.bin\") = 0
"
        );
        let rep_src =
            audit_build_syscalls_from_trace(&cfg, &trace_undeclared_src, "syscall_log").unwrap();
        assert!(!rep_src.passed);
        let src_writes: Vec<&str> = rep_src
            .undeclared_writes
            .iter()
            .map(|f| f.path.as_str())
            .collect();
        assert_eq!(src_writes, vec!["src/keep.dat", "build/undeclared_tmp.dat"]);
        assert!(rep_src
            .undeclared_writes
            .iter()
            .all(|f| f.op == BuildSyscallOp::Rename));

        // 2. Renaming a declared output to an undeclared destination MUST fail on dst.
        let trace_undeclared_dst = format!(
            "10 renameat2(AT_FDCWD, \"{p}/build/declared/stage.bin\", AT_FDCWD, \"{p}/build/undeclared_out.bin\", 0) = 0\n"
        );
        let rep_dst =
            audit_build_syscalls_from_trace(&cfg, &trace_undeclared_dst, "syscall_log").unwrap();
        assert!(!rep_dst.passed);
        assert_eq!(rep_dst.undeclared_writes.len(), 1);
        assert_eq!(rep_dst.undeclared_writes[0].path, "build/undeclared_out.bin");
        assert_eq!(rep_dst.undeclared_writes[0].op, BuildSyscallOp::Rename);

        // 3. Renaming between two declared outputs passes cleanly.
        let trace_ok = format!(
            "10 renameat2(AT_FDCWD, \"{p}/build/declared/stage.bin\", AT_FDCWD, \"{p}/build/declared/final.bin\", 0) = 0\n"
        );
        let rep_ok = audit_build_syscalls_from_trace(&cfg, &trace_ok, "syscall_log").unwrap();
        assert!(rep_ok.passed, "expected pass, got {rep_ok:#?}");
        assert!(rep_ok.undeclared_writes.is_empty());
    }

    #[test]
    fn v_stat_02_source_or_build_script_change_invalidates_snapshot_cache() {
        let _env_lock = crate::runner::tests::lock_clear_no_cache();
        let proj = tempdir().unwrap();
        fs::write(proj.path().join("settings.gradle.kts"), "rootProject.name = \"v02\"\n").unwrap();
        fs::write(proj.path().join("build.gradle.kts"), "// v1\n").unwrap();
        fs::write(proj.path().join("gradle.properties"), "org.gradle.caching=true\n").unwrap();
        fs::create_dir_all(proj.path().join("src/main/java")).unwrap();
        fs::write(proj.path().join("src/main/java/App.java"), "class App { int x = 1; }\n").unwrap();

        let cache_dir = tempdir().unwrap();
        let mut cache = BuildPrefixSnapshotCache::new(cache_dir.path().to_path_buf());
        let mut stats = BuildSnapshotStats::default();
        let snap_cfg = SnapshotRunConfig {
            mode: SnapshotMode::Vm,
            threshold_steps: Some(1),
            ..Default::default()
        };

        let eval_runner = |proj_root: &Path, calls: &mut Vec<(Vec<String>, bool)>, tasks: &[String], clean: bool| -> Result<TaskOrderEval> {
            calls.push((tasks.to_vec(), clean));
            fs::create_dir_all(proj_root.join("build")).unwrap();
            let src = fs::read_to_string(proj_root.join("src/main/java/App.java")).unwrap();
            let script = fs::read_to_string(proj_root.join("build.gradle.kts")).unwrap();
            let props = fs::read_to_string(proj_root.join("gradle.properties")).unwrap();
            fs::write(
                proj_root.join("build/compiled.txt"),
                format!("{src}|{script}|{props}"),
            )
            .unwrap();
            let passed = !src.contains("BROKEN") && !script.contains("BROKEN");
            Ok(TaskOrderEval {
                passed,
                output_hashes: BTreeMap::new(),
                excerpt: String::new(),
            })
        };

        // 1. Seed snapshot cache with [:p1, :s1].
        let mut calls = Vec::new();
        let order_1 = vec![":p1".to_string(), ":s1".to_string()];
        let r1 = evaluate_task_order_with_snapshot_cache(
            &mut cache,
            &mut stats,
            &AcceleratedEvalRequest {
                project_dir: proj.path(),
                tasks: &order_1,
                gradle_args: &[],
                output_files: &["build/compiled.txt".to_string()],
                order: &order_1,
                snapshot: &snap_cfg,
            },
            |t, c| eval_runner(proj.path(), &mut calls, t, c),
        )
        .unwrap();
        assert!(r1.passed);
        assert_eq!(stats.prefix_hits, 0);
        assert_eq!(calls, vec![(vec![":p1".into()], true), (vec![":s1".into()], false)]);

        // 2. Unchanged workspace -> prefix [:p1] hits cache cleanly.
        calls.clear();
        let order_2 = vec![":p1".to_string(), ":s2".to_string()];
        let r2 = evaluate_task_order_with_snapshot_cache(
            &mut cache,
            &mut stats,
            &AcceleratedEvalRequest {
                project_dir: proj.path(),
                tasks: &order_2,
                gradle_args: &[],
                output_files: &["build/compiled.txt".to_string()],
                order: &order_2,
                snapshot: &snap_cfg,
            },
            |t, c| eval_runner(proj.path(), &mut calls, t, c),
        )
        .unwrap();
        assert!(r2.passed);
        assert_eq!(stats.prefix_hits, 1);
        assert_eq!(calls, vec![(vec![":s2".into()], false)]);

        // 3. Edit source file -> cached prefix [:p1] MUST be invalidated on both suffix and exact evaluation!
        fs::write(
            proj.path().join("src/main/java/App.java"),
            "class App { BROKEN }\n",
        )
        .unwrap();
        calls.clear();
        let exact_prefix = vec![":p1".to_string()];
        let r_after_src_edit = evaluate_task_order_with_snapshot_cache(
            &mut cache,
            &mut stats,
            &AcceleratedEvalRequest {
                project_dir: proj.path(),
                tasks: &exact_prefix,
                gradle_args: &[],
                output_files: &["build/compiled.txt".to_string()],
                order: &exact_prefix,
                snapshot: &snap_cfg,
            },
            |t, c| eval_runner(proj.path(), &mut calls, t, c),
        )
        .unwrap();
        assert!(
            !r_after_src_edit.passed,
            "edited source must invalidate cached prefix instead of returning stale pass"
        );
        assert_eq!(stats.prefix_hits, 1);
        assert_eq!(calls, vec![(vec![":p1".into()], true)]);

        // 4. Fix source so :p1 passes, seed v2 prefix, then edit build.gradle.kts -> must invalidate!
        fs::write(proj.path().join("src/main/java/App.java"), "class App { int x = 2; }\n").unwrap();
        let r_v2 = evaluate_task_order_with_snapshot_cache(
            &mut cache,
            &mut stats,
            &AcceleratedEvalRequest {
                project_dir: proj.path(),
                tasks: &order_1,
                gradle_args: &[],
                output_files: &["build/compiled.txt".to_string()],
                order: &order_1,
                snapshot: &snap_cfg,
            },
            |t, c| eval_runner(proj.path(), &mut calls, t, c),
        )
        .unwrap();
        assert!(r_v2.passed);

        fs::write(proj.path().join("build.gradle.kts"), "// BROKEN\n").unwrap();
        calls.clear();
        let r_after_script_edit = evaluate_task_order_with_snapshot_cache(
            &mut cache,
            &mut stats,
            &AcceleratedEvalRequest {
                project_dir: proj.path(),
                tasks: &exact_prefix,
                gradle_args: &[],
                output_files: &["build/compiled.txt".to_string()],
                order: &exact_prefix,
                snapshot: &snap_cfg,
            },
            |t, c| eval_runner(proj.path(), &mut calls, t, c),
        )
        .unwrap();
        assert!(
            !r_after_script_edit.passed,
            "edited build script must invalidate cached prefix instead of returning stale pass"
        );
        assert_eq!(calls, vec![(vec![":p1".into()], true)]);
    }

    #[test]
    fn v_stat_03_prefix_snapshot_captures_and_restores_extra_outputs_outside_build_dir() {
        let _env_lock = crate::runner::tests::lock_clear_no_cache();
        let proj = tempdir().unwrap();
        fs::write(proj.path().join("settings.gradle.kts"), "rootProject.name = \"v03\"\n").unwrap();
        fs::write(proj.path().join("build.gradle.kts"), "").unwrap();

        let cache_dir = tempdir().unwrap();
        let mut cache = BuildPrefixSnapshotCache::new(cache_dir.path().to_path_buf());
        let mut stats = BuildSnapshotStats::default();
        let snap_cfg = SnapshotRunConfig {
            mode: SnapshotMode::Vm,
            threshold_steps: Some(1),
            ..Default::default()
        };

        // Case A: prefix writes `generated.txt` and `dist/item.bin`, then suffix overwrites them.
        let output_files = vec![
            "build/a.txt".to_string(),
            "generated.txt".to_string(),
            "dist".to_string(),
        ];
        let order_1 = vec![":p1".to_string(), ":s1".to_string()];
        let expected_prefix_gen_hash = format!("sha256:{}", hex::encode(Sha256::digest(b"prefix-gen")));

        let r1 = evaluate_task_order_with_snapshot_cache(
            &mut cache,
            &mut stats,
            &AcceleratedEvalRequest {
                project_dir: proj.path(),
                tasks: &order_1,
                gradle_args: &[],
                output_files: &output_files,
                order: &order_1,
                snapshot: &snap_cfg,
            },
            |tasks, _clean| {
                fs::create_dir_all(proj.path().join("build")).unwrap();
                fs::create_dir_all(proj.path().join("dist")).unwrap();
                if tasks == [":p1"] {
                    fs::write(proj.path().join("build/a.txt"), "prefix-build").unwrap();
                    fs::write(proj.path().join("generated.txt"), "prefix-gen").unwrap();
                    fs::write(proj.path().join("dist/item.bin"), "prefix-dir").unwrap();
                } else {
                    fs::write(proj.path().join("generated.txt"), "suffix-gen").unwrap();
                    fs::write(proj.path().join("dist/item.bin"), "suffix-dir").unwrap();
                    fs::write(proj.path().join("dist/extra.bin"), "from-suffix").unwrap();
                }
                Ok(TaskOrderEval {
                    passed: true,
                    output_hashes: hash_output_files(proj.path(), &output_files).unwrap(),
                    excerpt: String::new(),
                })
            },
        )
        .unwrap();
        assert!(r1.passed);
        assert_eq!(fs::read_to_string(proj.path().join("generated.txt")).unwrap(), "suffix-gen");

        // Exact cache hit on [:p1] MUST restore `generated.txt` and `dist/` before hashing outputs!
        let exact_prefix = vec![":p1".to_string()];
        let r_exact = evaluate_task_order_with_snapshot_cache(
            &mut cache,
            &mut stats,
            &AcceleratedEvalRequest {
                project_dir: proj.path(),
                tasks: &exact_prefix,
                gradle_args: &[],
                output_files: &output_files,
                order: &exact_prefix,
                snapshot: &snap_cfg,
            },
            |_tasks, _clean| {
                panic!("exact prefix hit should not execute tasks");
            },
        )
        .unwrap();
        assert!(r_exact.passed);
        assert_eq!(stats.prefix_hits, 1);
        assert_eq!(
            r_exact.output_hashes.get("generated.txt"),
            Some(&expected_prefix_gen_hash),
            "exact hit must hash restored prefix generated.txt, not stale suffix output"
        );
        assert_eq!(
            fs::read_to_string(proj.path().join("generated.txt")).unwrap(),
            "prefix-gen"
        );
        assert_eq!(
            fs::read_to_string(proj.path().join("dist/item.bin")).unwrap(),
            "prefix-dir"
        );
        assert!(
            !proj.path().join("dist/extra.bin").exists(),
            "suffix-only file inside dist/ must be removed when prefix snapshot is restored"
        );

        // Case B: suffix creates an extra output that was absent after prefix; next suffix run MUST not see it.
        let proj_b = tempdir().unwrap();
        fs::write(proj_b.path().join("settings.gradle.kts"), "rootProject.name = \"v03b\"\n").unwrap();
        fs::write(proj_b.path().join("build.gradle.kts"), "").unwrap();
        let cache_b_dir = tempdir().unwrap();
        let mut cache_b = BuildPrefixSnapshotCache::new(cache_b_dir.path().to_path_buf());
        let mut stats_b = BuildSnapshotStats::default();
        let absent_out = vec!["root_after_only.txt".to_string()];

        evaluate_task_order_with_snapshot_cache(
            &mut cache_b,
            &mut stats_b,
            &AcceleratedEvalRequest {
                project_dir: proj_b.path(),
                tasks: &order_1,
                gradle_args: &[],
                output_files: &absent_out,
                order: &order_1,
                snapshot: &snap_cfg,
            },
            |tasks, _clean| {
                fs::create_dir_all(proj_b.path().join("build")).unwrap();
                if tasks == [":s1"] {
                    fs::write(proj_b.path().join("root_after_only.txt"), "stale-from-s1").unwrap();
                }
                Ok(TaskOrderEval {
                    passed: true,
                    output_hashes: BTreeMap::new(),
                    excerpt: String::new(),
                })
            },
        )
        .unwrap();
        assert!(proj_b.path().join("root_after_only.txt").exists());

        let order_2 = vec![":p1".to_string(), ":s2".to_string()];
        let mut saw_stale_during_s2 = true;
        evaluate_task_order_with_snapshot_cache(
            &mut cache_b,
            &mut stats_b,
            &AcceleratedEvalRequest {
                project_dir: proj_b.path(),
                tasks: &order_2,
                gradle_args: &[],
                output_files: &absent_out,
                order: &order_2,
                snapshot: &snap_cfg,
            },
            |tasks, _clean| {
                assert_eq!(tasks, [":s2"]);
                saw_stale_during_s2 = proj_b.path().join("root_after_only.txt").exists();
                Ok(TaskOrderEval {
                    passed: true,
                    output_hashes: BTreeMap::new(),
                    excerpt: String::new(),
                })
            },
        )
        .unwrap();
        assert_eq!(stats_b.prefix_hits, 1);
        assert!(
            !saw_stale_during_s2,
            "absent extra output created by prior suffix run must be removed on prefix restore"
        );
    }

    #[test]
    fn v_stat_04_syscall_audit_fails_on_empty_trace_and_nonzero_traced_command() {
        let proj = tempdir().unwrap();
        fs::create_dir_all(proj.path().join("build/reports/rewind")).unwrap();
        fs::write(
            proj.path().join("build/reports/rewind/task-io-manifest.json"),
            r#"{"tasks": [{"taskPath": ":app", "inputFiles": ["src/App.java"], "outputFiles": ["build/App.class"]}]}"#,
        )
        .unwrap();

        let cfg = AuditBuildSyscallsConfig {
            project_dir: proj.path().to_path_buf(),
            tasks: vec![":app".to_string()],
            fingerprints_path: None,
            syscall_log: None,
            use_vm: false,
            criu_vm: None,
            gradle_args: Vec::new(),
        };

        // 1. Empty, whitespace, unparseable, empty JSON, and negative-return-only traces MUST fail!
        let bad_traces = [
            "",
            "   \n\t\n",
            "strace: process 123 attached\n+++ exited with 0 +++\n",
            "[]",
            "101 openat(AT_FDCWD, \"/tmp/none\", O_RDONLY) = -1 ENOENT (No such file or directory)\n",
        ];
        for raw in bad_traces {
            let rep = audit_build_syscalls_from_trace(&cfg, raw, "strace").unwrap();
            assert_eq!(rep.total_syscalls_parsed, 0, "trace: {raw}");
            assert!(!rep.passed, "zero parsed syscalls must never pass: {rep:#?}");
            assert!(
                rep.inconclusive_reason.is_some(),
                "expected inconclusive_reason for empty trace: {rep:#?}"
            );
        }

        // 2. Nonzero exit code from traced command MUST fail audit even if captured trace had declared I/O!
        let clean_trace = format!(
            "101 openat(AT_FDCWD, \"{p}/src/App.java\", O_RDONLY) = 3\n\
             101 openat(AT_FDCWD, \"{p}/build/App.class\", O_WRONLY|O_CREAT, 0644) = 4\n",
            p = proj.path().display()
        );
        let ok_out = GradleInvocationOutput {
            exit_code: 0,
            stdout: String::new(),
            stderr: String::new(),
        };
        let ok_rep = finalize_live_syscall_audit(&cfg, &ok_out, &clean_trace, "strace").unwrap();
        assert!(ok_rep.passed);
        assert!(ok_rep.inconclusive_reason.is_none());

        let fail_out = GradleInvocationOutput {
            exit_code: 1,
            stdout: String::new(),
            stderr: "FAILURE: Build failed with an exception.".to_string(),
        };
        let fail_rep = finalize_live_syscall_audit(&cfg, &fail_out, &clean_trace, "strace").unwrap();
        assert_eq!(fail_rep.total_syscalls_parsed, 2);
        assert!(
            !fail_rep.passed,
            "nonzero traced command must fail audit: {fail_rep:#?}"
        );
        assert!(
            fail_rep
                .inconclusive_reason
                .as_deref()
                .is_some_and(|r| r.contains("exit") && r.contains("1")),
            "expected exit code reason in {fail_rep:#?}"
        );
    }

    #[test]
    fn v_stat_05_syscall_audit_resolves_annotated_dirfd_and_flags_unresolved_relative_fds() {
        let proj = tempdir().unwrap();
        fs::create_dir_all(proj.path().join("build/reports/rewind")).unwrap();
        fs::write(
            proj.path().join("build/reports/rewind/task-io-manifest.json"),
            r#"{
                "tasks": [{
                    "taskPath": ":app",
                    "inputFiles": ["src/main/java/App.java"],
                    "outputFiles": ["build/classes/App.class", "build/out/final.bin"]
                }]
            }"#,
        )
        .unwrap();

        let p = proj.path().display().to_string();
        let cfg = AuditBuildSyscallsConfig {
            project_dir: proj.path().to_path_buf(),
            tasks: vec![":app".to_string()],
            fingerprints_path: None,
            syscall_log: None,
            use_vm: false,
            criu_vm: None,
            gradle_args: Vec::new(),
        };

        // 1. strace `-y` dirfd annotations resolve relative paths (including `..`), catching hidden I/O
        //    across openat, openat2, fstatat, newfstatat, unlinkat, renameat, and renameat2.
        let resolved_trace = format!(
            "\
10 openat(3<{p}/src/main/java>, \"App.java\", O_RDONLY) = 4
10 openat(3<{p}/sub>, \"../src/secret.env\", O_RDONLY) = 5
10 openat2(3<{p}/config>, \"token.json\", {{flags=O_RDONLY, resolve=0}}, 24) = 6
10 fstatat(3<{p}/extra>, \"meta.yml\", {{st_mode=S_IFREG|0644}}, 0) = 0
10 newfstatat(3<{p}/extra>, \"newer.yml\", {{st_mode=S_IFREG|0644}}, 0) = 0
10 unlinkat(4<{p}/build/tmp>, \"gone.dat\", 0) = 0
10 renameat(4<{p}/build/tmp>, \"part.bin\", 5<{p}/build/out>, \"final.bin\") = 0
10 renameat2(5<{p}/build/out>, \"final.bin\", 4<{p}/build/untracked>, \"escaped.bin\", 0) = 0
"
        );
        let rep = audit_build_syscalls_from_trace(&cfg, &resolved_trace, "strace").unwrap();
        assert!(!rep.passed);
        let read_paths: Vec<&str> = rep.undeclared_reads.iter().map(|f| f.path.as_str()).collect();
        let write_paths: Vec<&str> = rep.undeclared_writes.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(
            read_paths,
            vec!["src/secret.env", "config/token.json", "extra/meta.yml", "extra/newer.yml"]
        );
        assert_eq!(
            write_paths,
            vec!["build/tmp/gone.dat", "build/tmp/part.bin", "build/untracked/escaped.bin"]
        );

        // 2. Unresolved non-AT_FDCWD dirfd with a relative path MUST be flagged conservatively
        //    even if the raw relative path happens to match a declared path string!
        let unresolved_trace = format!(
            "\
20 openat(5, \"src/main/java/App.java\", O_RDONLY) = 6
20 renameat2(AT_FDCWD, \"{p}/build/classes/App.class\", 7, \"build/out/final.bin\", 0) = 0
20 openat(9, \"/usr/lib/libc.so.6\", O_RDONLY) = 10
"
        );
        let rep_unresolved =
            audit_build_syscalls_from_trace(&cfg, &unresolved_trace, "strace").unwrap();
        assert!(!rep_unresolved.passed);
        assert_eq!(rep_unresolved.undeclared_reads.len(), 1);
        assert_eq!(
            rep_unresolved.undeclared_reads[0].path,
            "<dirfd:5>/src/main/java/App.java"
        );
        assert_eq!(rep_unresolved.undeclared_writes.len(), 1);
        assert_eq!(
            rep_unresolved.undeclared_writes[0].path,
            "<dirfd:7>/build/out/final.bin"
        );

        // 3. JSON trace with dirPath / unresolved dirfd behaves consistently.
        let json_trace = serde_json::json!([
            { "op": "openat", "dirPath": format!("{p}/sub"), "path": "hidden.txt", "flags": "O_RDONLY" },
            { "op": "fstatat", "dirfd": "8", "path": "src/main/java/App.java" }
        ])
        .to_string();
        let rep_json = audit_build_syscalls_from_trace(&cfg, &json_trace, "json").unwrap();
        assert!(!rep_json.passed);
        let json_reads: Vec<&str> = rep_json
            .undeclared_reads
            .iter()
            .map(|f| f.path.as_str())
            .collect();
        assert_eq!(json_reads, vec!["sub/hidden.txt", "<dirfd:8>/src/main/java/App.java"]);
    }

    #[cfg(unix)]
    #[test]
    fn w_stat_01_symlinked_input_file_and_dir_changes_invalidate_snapshot_cache() {
        use std::os::unix::fs::symlink;
        let _env_lock = crate::runner::tests::lock_clear_no_cache();

        let outside = tempdir().unwrap();
        let ext_file = outside.path().join("rules.conf");
        let ext_dir_a = outside.path().join("ext_a");
        let ext_dir_b = outside.path().join("ext_b");
        fs::create_dir_all(ext_dir_a.join("nested")).unwrap();
        fs::create_dir_all(&ext_dir_b).unwrap();
        fs::write(&ext_file, "mode=safe\n").unwrap();
        fs::write(ext_dir_a.join("nested/policy.toml"), "allow=true\n").unwrap();
        fs::write(ext_dir_b.join("extra.toml"), "x=1\n").unwrap();
        // Mutual directory cycle + self-cycle inside external symlinked dir, plus dangling link.
        symlink(&ext_dir_b, ext_dir_a.join("to_b")).unwrap();
        symlink(&ext_dir_a, ext_dir_b.join("to_a")).unwrap();
        symlink(&ext_dir_a, ext_dir_a.join("self_loop")).unwrap();

        let proj = tempdir().unwrap();
        fs::write(proj.path().join("settings.gradle.kts"), "rootProject.name = \"w01\"\n").unwrap();
        fs::write(proj.path().join("build.gradle.kts"), "// ok\n").unwrap();
        fs::create_dir_all(proj.path().join("config")).unwrap();
        symlink(&ext_file, proj.path().join("config/rules.conf")).unwrap();
        symlink(&ext_dir_a, proj.path().join("ext_conf")).unwrap();
        symlink(outside.path().join("missing.conf"), proj.path().join("dangling.conf")).unwrap();
        symlink(proj.path(), proj.path().join("config/root_loop")).unwrap();

        let cache_dir = tempdir().unwrap();
        let mut cache = BuildPrefixSnapshotCache::new(cache_dir.path().to_path_buf());
        let mut stats = BuildSnapshotStats::default();
        let snap_cfg = SnapshotRunConfig {
            mode: SnapshotMode::Vm,
            threshold_steps: Some(1),
            ..Default::default()
        };

        let run_eval = |proj_root: &Path, calls: &mut Vec<(Vec<String>, bool)>, tasks: &[String], clean: bool| -> Result<TaskOrderEval> {
            calls.push((tasks.to_vec(), clean));
            fs::create_dir_all(proj_root.join("build")).unwrap();
            let rules = fs::read_to_string(proj_root.join("config/rules.conf")).unwrap();
            let policy = fs::read_to_string(proj_root.join("ext_conf/nested/policy.toml")).unwrap();
            let passed = !rules.contains("BROKEN") && !policy.contains("BROKEN");
            fs::write(proj_root.join("build/out.txt"), format!("{rules}|{policy}")).unwrap();
            Ok(TaskOrderEval {
                passed,
                output_hashes: BTreeMap::new(),
                excerpt: String::new(),
            })
        };

        // 1. Seed snapshot cache with [:p1, :s1].
        let mut calls = Vec::new();
        let order_1 = vec![":p1".to_string(), ":s1".to_string()];
        let r1 = evaluate_task_order_with_snapshot_cache(
            &mut cache,
            &mut stats,
            &AcceleratedEvalRequest {
                project_dir: proj.path(),
                tasks: &order_1,
                gradle_args: &[],
                output_files: &["build/out.txt".to_string()],
                order: &order_1,
                snapshot: &snap_cfg,
            },
            |t, c| run_eval(proj.path(), &mut calls, t, c),
        )
        .unwrap();
        assert!(r1.passed);
        assert_eq!(calls, vec![(vec![":p1".into()], true), (vec![":s1".into()], false)]);

        // 2. Unchanged external symlink targets -> prefix [:p1] hits cache cleanly.
        calls.clear();
        let order_2 = vec![":p1".to_string(), ":s2".to_string()];
        let r2 = evaluate_task_order_with_snapshot_cache(
            &mut cache,
            &mut stats,
            &AcceleratedEvalRequest {
                project_dir: proj.path(),
                tasks: &order_2,
                gradle_args: &[],
                output_files: &["build/out.txt".to_string()],
                order: &order_2,
                snapshot: &snap_cfg,
            },
            |t, c| run_eval(proj.path(), &mut calls, t, c),
        )
        .unwrap();
        assert!(r2.passed);
        assert_eq!(stats.prefix_hits, 1);
        assert_eq!(calls, vec![(vec![":s2".into()], false)]);

        // 3. Mutate the external symlinked file WITHOUT changing the symlink path -> MUST invalidate!
        fs::write(&ext_file, "mode=BROKEN\n").unwrap();
        calls.clear();
        let exact_prefix = vec![":p1".to_string()];
        let r_file_edit = evaluate_task_order_with_snapshot_cache(
            &mut cache,
            &mut stats,
            &AcceleratedEvalRequest {
                project_dir: proj.path(),
                tasks: &exact_prefix,
                gradle_args: &[],
                output_files: &["build/out.txt".to_string()],
                order: &exact_prefix,
                snapshot: &snap_cfg,
            },
            |t, c| run_eval(proj.path(), &mut calls, t, c),
        )
        .unwrap();
        assert!(
            !r_file_edit.passed,
            "modifying external symlinked file must invalidate cached snapshot"
        );
        assert_eq!(stats.prefix_hits, 1);
        assert_eq!(calls, vec![(vec![":p1".into()], true)]);

        // 4. Restore file, re-seed v2, then mutate file inside symlinked external directory -> MUST invalidate!
        fs::write(&ext_file, "mode=safe\n").unwrap();
        let r_reseed = evaluate_task_order_with_snapshot_cache(
            &mut cache,
            &mut stats,
            &AcceleratedEvalRequest {
                project_dir: proj.path(),
                tasks: &order_1,
                gradle_args: &[],
                output_files: &["build/out.txt".to_string()],
                order: &order_1,
                snapshot: &snap_cfg,
            },
            |t, c| run_eval(proj.path(), &mut calls, t, c),
        )
        .unwrap();
        assert!(r_reseed.passed);

        fs::write(ext_dir_a.join("nested/policy.toml"), "allow=BROKEN\n").unwrap();
        calls.clear();
        let r_dir_edit = evaluate_task_order_with_snapshot_cache(
            &mut cache,
            &mut stats,
            &AcceleratedEvalRequest {
                project_dir: proj.path(),
                tasks: &exact_prefix,
                gradle_args: &[],
                output_files: &["build/out.txt".to_string()],
                order: &exact_prefix,
                snapshot: &snap_cfg,
            },
            |t, c| run_eval(proj.path(), &mut calls, t, c),
        )
        .unwrap();
        assert!(
            !r_dir_edit.passed,
            "modifying file inside external symlinked dir must invalidate cached snapshot"
        );
        assert_eq!(calls, vec![(vec![":p1".into()], true)]);
    }

    #[test]
    fn x_stat_02_env_var_change_invalidates_snapshot_cache_while_ignoring_ephemeral_vars() {
        let _env_lock = crate::runner::tests::lock_clear_no_cache();

        struct EnvRestoreGuard<'a> {
            saved: Vec<(&'a str, Option<std::ffi::OsString>)>,
        }
        impl Drop for EnvRestoreGuard<'_> {
            fn drop(&mut self) {
                for (k, v) in self.saved.drain(..) {
                    match v {
                        Some(val) => std::env::set_var(k, val),
                        None => std::env::remove_var(k),
                    }
                }
            }
        }
        let keys = ["BUILD_FLAVOR", "PWD", "OLDPWD", "SHLVL", "_"];
        let _restore = EnvRestoreGuard {
            saved: keys.iter().map(|&k| (k, std::env::var_os(k))).collect(),
        };

        let proj = tempdir().unwrap();
        fs::write(proj.path().join("settings.gradle.kts"), "rootProject.name = \"x02\"\n").unwrap();
        fs::write(proj.path().join("build.gradle.kts"), "// ok\n").unwrap();

        let cache_dir = tempdir().unwrap();
        let mut cache = BuildPrefixSnapshotCache::new(cache_dir.path().to_path_buf());
        let mut stats = BuildSnapshotStats::default();
        let snap_cfg = SnapshotRunConfig {
            mode: SnapshotMode::Vm,
            threshold_steps: Some(1),
            ..Default::default()
        };

        let run_eval = |proj_root: &Path, calls: &mut Vec<(Vec<String>, bool)>, tasks: &[String], clean: bool| -> Result<TaskOrderEval> {
            calls.push((tasks.to_vec(), clean));
            fs::create_dir_all(proj_root.join("build")).unwrap();
            let flavor = std::env::var("BUILD_FLAVOR").unwrap_or_else(|_| "unset".to_string());
            let passed = flavor != "pro";
            fs::write(proj_root.join("build/flavor.txt"), &flavor).unwrap();
            Ok(TaskOrderEval {
                passed,
                output_hashes: BTreeMap::new(),
                excerpt: String::new(),
            })
        };

        // 1. Seed prefix [:p1] under BUILD_FLAVOR=free -> passes and caches prefix.
        std::env::set_var("BUILD_FLAVOR", "free");
        let mut calls = Vec::new();
        let order_1 = vec![":p1".to_string(), ":s1".to_string()];
        let r1 = evaluate_task_order_with_snapshot_cache(
            &mut cache,
            &mut stats,
            &AcceleratedEvalRequest {
                project_dir: proj.path(),
                tasks: &order_1,
                gradle_args: &[],
                output_files: &["build/flavor.txt".to_string()],
                order: &order_1,
                snapshot: &snap_cfg,
            },
            |t, c| run_eval(proj.path(), &mut calls, t, c),
        )
        .unwrap();
        assert!(r1.passed);
        assert_eq!(stats.prefix_hits, 0);
        assert_eq!(calls, vec![(vec![":p1".into()], true), (vec![":s1".into()], false)]);

        // 2. Changing benign ephemeral shell vars (PWD, OLDPWD, SHLVL, _) MUST still hit cache!
        std::env::set_var("PWD", "/tmp/other-pwd");
        std::env::set_var("OLDPWD", "/tmp/other-oldpwd");
        std::env::set_var("SHLVL", "99");
        std::env::set_var("_", "/usr/bin/env");
        calls.clear();
        let order_2 = vec![":p1".to_string(), ":s2".to_string()];
        let r_ephemeral = evaluate_task_order_with_snapshot_cache(
            &mut cache,
            &mut stats,
            &AcceleratedEvalRequest {
                project_dir: proj.path(),
                tasks: &order_2,
                gradle_args: &[],
                output_files: &["build/flavor.txt".to_string()],
                order: &order_2,
                snapshot: &snap_cfg,
            },
            |t, c| run_eval(proj.path(), &mut calls, t, c),
        )
        .unwrap();
        assert!(r_ephemeral.passed);
        assert_eq!(stats.prefix_hits, 1);
        assert_eq!(calls, vec![(vec![":s2".into()], false)]);

        // 3. Changing BUILD_FLAVOR=pro MUST invalidate BOTH suffix hits and exact cached prefix reuse!
        std::env::set_var("BUILD_FLAVOR", "pro");
        calls.clear();
        let exact_prefix = vec![":p1".to_string()];
        let r_exact_pro = evaluate_task_order_with_snapshot_cache(
            &mut cache,
            &mut stats,
            &AcceleratedEvalRequest {
                project_dir: proj.path(),
                tasks: &exact_prefix,
                gradle_args: &[],
                output_files: &["build/flavor.txt".to_string()],
                order: &exact_prefix,
                snapshot: &snap_cfg,
            },
            |t, c| run_eval(proj.path(), &mut calls, t, c),
        )
        .unwrap();
        assert!(
            !r_exact_pro.passed,
            "changing BUILD_FLAVOR must invalidate exact cached prefix outcome"
        );
        assert_eq!(stats.prefix_hits, 1);
        assert_eq!(calls, vec![(vec![":p1".into()], true)]);

        calls.clear();
        let r_split_pro = evaluate_task_order_with_snapshot_cache(
            &mut cache,
            &mut stats,
            &AcceleratedEvalRequest {
                project_dir: proj.path(),
                tasks: &order_2,
                gradle_args: &[],
                output_files: &["build/flavor.txt".to_string()],
                order: &order_2,
                snapshot: &snap_cfg,
            },
            |t, c| run_eval(proj.path(), &mut calls, t, c),
        )
        .unwrap();
        assert!(
            !r_split_pro.passed,
            "changing BUILD_FLAVOR must invalidate split prefix restore"
        );
        assert_eq!(stats.prefix_hits, 1);
        assert_eq!(calls, vec![(vec![":p1".into()], true)]);

        // 4. Unsetting BUILD_FLAVOR also produces a distinct digest from BUILD_FLAVOR=free and pro.
        let d_pro = compute_snapshot_env_digest();
        std::env::remove_var("BUILD_FLAVOR");
        let d_unset = compute_snapshot_env_digest();
        assert_ne!(d_pro, d_unset);
    }

    #[test]
    fn y_stat_01_root_log_input_file_invalidates_snapshot_cache_while_rewind_logs_are_ignored() {
        let _env_lock = crate::runner::tests::lock_clear_no_cache();
        let proj = tempdir().unwrap();
        fs::write(proj.path().join("settings.gradle.kts"), "rootProject.name = \"y01\"\n").unwrap();
        fs::write(proj.path().join("build.gradle.kts"), "// ok\n").unwrap();
        fs::write(proj.path().join("input.log"), "mode=pass\n").unwrap();
        fs::write(proj.path().join("rewind-agent.log"), "diag-1\n").unwrap();
        fs::write(proj.path().join(".rewind-syscalls-1234.strace"), "scratch-1\n").unwrap();

        let cache_dir = tempdir().unwrap();
        let mut cache = BuildPrefixSnapshotCache::new(cache_dir.path().to_path_buf());
        let mut stats = BuildSnapshotStats::default();
        let snap_cfg = SnapshotRunConfig {
            mode: SnapshotMode::Vm,
            threshold_steps: Some(1),
            ..Default::default()
        };

        let eval_runner = |proj_root: &Path, calls: &mut Vec<(Vec<String>, bool)>, tasks: &[String], clean: bool| -> Result<TaskOrderEval> {
            calls.push((tasks.to_vec(), clean));
            fs::create_dir_all(proj_root.join("build")).unwrap();
            let input_log = fs::read_to_string(proj_root.join("input.log")).unwrap_or_default();
            let passed = !input_log.contains("FAIL");
            fs::write(proj_root.join("build/result.txt"), &input_log).unwrap();
            Ok(TaskOrderEval {
                passed,
                output_hashes: BTreeMap::new(),
                excerpt: if passed {
                    String::new()
                } else {
                    "input.log triggered failure".to_string()
                },
            })
        };

        // 1. Seed prefix [:p1] with input.log = mode=pass.
        let mut calls = Vec::new();
        let order_1 = vec![":p1".to_string(), ":s1".to_string()];
        let r1 = evaluate_task_order_with_snapshot_cache(
            &mut cache,
            &mut stats,
            &AcceleratedEvalRequest {
                project_dir: proj.path(),
                tasks: &order_1,
                gradle_args: &[],
                output_files: &["build/result.txt".to_string()],
                order: &order_1,
                snapshot: &snap_cfg,
            },
            |t, c| eval_runner(proj.path(), &mut calls, t, c),
        )
        .unwrap();
        assert!(r1.passed);
        assert_eq!(stats.prefix_hits, 0);

        // 2. Updating Rewind's own internal log/scratch files MUST NOT invalidate snapshot cache.
        fs::write(proj.path().join("rewind-agent.log"), "diag-2\n").unwrap();
        fs::write(proj.path().join(".rewind-syscalls-1234.strace"), "scratch-2\n").unwrap();
        calls.clear();
        let order_2 = vec![":p1".to_string(), ":s2".to_string()];
        let r_internal = evaluate_task_order_with_snapshot_cache(
            &mut cache,
            &mut stats,
            &AcceleratedEvalRequest {
                project_dir: proj.path(),
                tasks: &order_2,
                gradle_args: &[],
                output_files: &["build/result.txt".to_string()],
                order: &order_2,
                snapshot: &snap_cfg,
            },
            |t, c| eval_runner(proj.path(), &mut calls, t, c),
        )
        .unwrap();
        assert!(r_internal.passed);
        assert_eq!(stats.prefix_hits, 1);
        assert_eq!(calls, vec![(vec![":s2".into()], false)]);

        // 3. Updating root-level user `input.log` MUST invalidate both exact-prefix and split hits!
        fs::write(proj.path().join("input.log"), "mode=FAIL\n").unwrap();
        calls.clear();
        let exact_prefix = vec![":p1".to_string()];
        let r_exact = evaluate_task_order_with_snapshot_cache(
            &mut cache,
            &mut stats,
            &AcceleratedEvalRequest {
                project_dir: proj.path(),
                tasks: &exact_prefix,
                gradle_args: &[],
                output_files: &["build/result.txt".to_string()],
                order: &exact_prefix,
                snapshot: &snap_cfg,
            },
            |t, c| eval_runner(proj.path(), &mut calls, t, c),
        )
        .unwrap();
        assert!(
            !r_exact.passed,
            "mutating root input.log must invalidate exact cached prefix instead of returning false pass"
        );
        assert_eq!(stats.prefix_hits, 1);
        assert_eq!(calls, vec![(vec![":p1".into()], true)]);

        calls.clear();
        let r_split = evaluate_task_order_with_snapshot_cache(
            &mut cache,
            &mut stats,
            &AcceleratedEvalRequest {
                project_dir: proj.path(),
                tasks: &order_2,
                gradle_args: &[],
                output_files: &["build/result.txt".to_string()],
                order: &order_2,
                snapshot: &snap_cfg,
            },
            |t, c| eval_runner(proj.path(), &mut calls, t, c),
        )
        .unwrap();
        assert!(
            !r_split.passed,
            "mutating root input.log must invalidate split prefix restore"
        );
        assert_eq!(stats.prefix_hits, 1);
        assert_eq!(calls, vec![(vec![":p1".into()], true)]);
    }

    #[test]
    fn y_stat_03_syscall_audit_tracks_per_pid_chdir_fchdir_and_fork_inheritance() {
        let proj = tempdir().unwrap();
        fs::create_dir_all(proj.path().join("build/reports/rewind")).unwrap();
        fs::write(
            proj.path().join("build/reports/rewind/task-io-manifest.json"),
            r#"{
                "tasks": [{
                    "taskPath": ":app",
                    "inputFiles": ["src/main/java/App.java"],
                    "outputFiles": ["build/classes/App.class"]
                }]
            }"#,
        )
        .unwrap();

        let p = proj.path().display().to_string();
        let cfg = AuditBuildSyscallsConfig {
            project_dir: proj.path().to_path_buf(),
            tasks: vec![":app".to_string()],
            fingerprints_path: None,
            syscall_log: None,
            use_vm: false,
            criu_vm: None,
            gradle_args: Vec::new(),
        };

        // 1. Absolute `chdir` into a subdir + relative `AT_FDCWD` read, relative `chdir` + `..`
        //    traversal back into project root, and `clone` CWD inheritance across PIDs.
        let chdir_trace = format!(
            "\
10 chdir(\"{p}/sub\") = 0
10 openat(AT_FDCWD, \"secret.txt\", O_RDONLY) = 3
10 openat(AT_FDCWD, \"../src/undeclared_via_dotdot.txt\", O_RDONLY) = 4
10 clone(child_stack=NULL, flags=CLONE_CHILD_CLEARTID|SIGCHLD, child_tidptr=0x7f00) = 11
11 openat(AT_FDCWD, \"child_secret.txt\", O_RDONLY) = 5
11 chdir(\"/outside/other\") = 0
11 openat(AT_FDCWD, \"build.gradle\", O_RDONLY) = 6
10 chdir(\"nested\") = 0
10 open(\"deep_secret.txt\", O_RDONLY) = 7
"
        );
        let rep = audit_build_syscalls_from_trace(&cfg, &chdir_trace, "strace").unwrap();
        assert!(!rep.passed);
        let reads: Vec<&str> = rep.undeclared_reads.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(
            reads,
            vec![
                "sub/secret.txt",
                "src/undeclared_via_dotdot.txt",
                "sub/child_secret.txt",
                "sub/nested/deep_secret.txt",
            ],
            "unexpected undeclared_reads: {reads:?}"
        );

        // 2. Relative `chdir` from project root + `..` traversal must resolve inside project_dir
        //    and NOT drop `..` into outside paths.
        let rel_chdir_trace = "\
20 chdir(\"sub\") = 0
20 openat(AT_FDCWD, \"../rel_secret.txt\", O_RDONLY) = 3
20 openat(AT_FDCWD, \"../../outside/not_in_proj.txt\", O_RDONLY) = 4
20 openat(AT_FDCWD, \"src/main/java/App.java\", O_RDONLY) = 5
";
        let rep_rel = audit_build_syscalls_from_trace(&cfg, rel_chdir_trace, "strace").unwrap();
        assert!(!rep_rel.passed);
        let rel_reads: Vec<&str> = rep_rel
            .undeclared_reads
            .iter()
            .map(|f| f.path.as_str())
            .collect();
        assert_eq!(
            rel_reads,
            vec!["rel_secret.txt", "sub/src/main/java/App.java"]
        );

        // 3. Unresolved `fchdir(5)` marks CWD unknown so even relative reads matching declared
        //    paths are flagged conservatively, whereas annotated `fchdir(5</proj/sub>)` resolves.
        let fchdir_unresolved = "\
30 fchdir(5) = 0
30 openat(AT_FDCWD, \"src/main/java/App.java\", O_RDONLY) = 6
30 openat(AT_FDCWD, \"build.gradle\", O_RDONLY) = 7
";
        let rep_fchdir_bad =
            audit_build_syscalls_from_trace(&cfg, fchdir_unresolved, "strace").unwrap();
        assert!(!rep_fchdir_bad.passed);
        let bad_reads: Vec<&str> = rep_fchdir_bad
            .undeclared_reads
            .iter()
            .map(|f| f.path.as_str())
            .collect();
        assert_eq!(
            bad_reads,
            vec![
                "<dirfd:fchdir:5>/src/main/java/App.java",
                "<dirfd:fchdir:5>/build.gradle",
            ]
        );

        let fchdir_resolved = format!(
            "\
40 fchdir(5<{p}/src/main/java>) = 0
40 openat(AT_FDCWD, \"App.java\", O_RDONLY) = 6
"
        );
        let rep_fchdir_ok =
            audit_build_syscalls_from_trace(&cfg, &fchdir_resolved, "strace").unwrap();
        assert!(
            rep_fchdir_ok.passed,
            "annotated fchdir to src/main/java reading declared App.java should pass: {rep_fchdir_ok:?}"
        );

        // 4. Unfinished vfork where child updates its own CWD before vfork resumes, plus NDJSON chdir.
        let vfork_trace = format!(
            "\
50 chdir(\"{p}/sub\") = 0
50 vfork( <unfinished ...>
51 chdir(\"{p}/child_dir\") = 0
51 openat(AT_FDCWD, \"vfork_secret.txt\", O_RDONLY) = 3
50 <... vfork resumed> ) = 51
51 openat(AT_FDCWD, \"after_resume.txt\", O_RDONLY) = 4
"
        );
        let rep_vfork = audit_build_syscalls_from_trace(&cfg, &vfork_trace, "strace").unwrap();
        let vfork_reads: Vec<&str> = rep_vfork
            .undeclared_reads
            .iter()
            .map(|f| f.path.as_str())
            .collect();
        assert_eq!(
            vfork_reads,
            vec!["child_dir/vfork_secret.txt", "child_dir/after_resume.txt"]
        );

        let ndjson_trace = format!(
            "{{\"op\":\"chdir\",\"pid\":60,\"path\":\"{p}/sub\"}}\n\
             {{\"op\":\"openat\",\"pid\":60,\"dirfd\":\"AT_FDCWD\",\"path\":\"ndjson_secret.txt\",\"flags\":\"O_RDONLY\"}}\n"
        );
        let rep_ndjson = audit_build_syscalls_from_trace(&cfg, &ndjson_trace, "json").unwrap();
        assert_eq!(rep_ndjson.undeclared_reads.len(), 1);
        assert_eq!(rep_ndjson.undeclared_reads[0].path, "sub/ndjson_secret.txt");
    }

    #[test]
    fn z_stat_01_turbo_split_and_cache_hit_confirm_unsplit_before_accepting_pass() {
        let _env_lock = crate::runner::tests::lock_clear_no_cache();
        let proj = tempdir().unwrap();
        fs::write(proj.path().join("settings.gradle.kts"), "rootProject.name = \"z01\"\n").unwrap();
        fs::write(proj.path().join("build.gradle.kts"), "// ok\n").unwrap();

        let cache_dir = tempdir().unwrap();
        let mut cache = BuildPrefixSnapshotCache::new(cache_dir.path().to_path_buf());
        let mut stats = BuildSnapshotStats::default();
        let turbo_cfg = SnapshotRunConfig {
            mode: SnapshotMode::Turbo,
            threshold_steps: Some(1),
            ..Default::default()
        };

        // Invocation-local failure: `:setBad` only breaks `:check` when both run in the same
        // Gradle invocation (no files in `build/` carry the failure across split invocations).
        let eval_invocation_local = |proj_root: &Path, calls: &mut Vec<(Vec<String>, bool)>, tasks: &[String], clean: bool| -> Result<TaskOrderEval> {
            calls.push((tasks.to_vec(), clean));
            fs::create_dir_all(proj_root.join("build")).unwrap();
            let sb = tasks.iter().position(|t| t == ":setBad");
            let ck = tasks.iter().position(|t| t == ":check");
            let failed_in_same_invocation =
                matches!((sb, ck), (Some(si), Some(ci)) if si < ci);
            Ok(TaskOrderEval {
                passed: !failed_in_same_invocation,
                output_hashes: BTreeMap::new(),
                excerpt: if failed_in_same_invocation {
                    "Execution failed for task ':check': invocation-local state poisoned".to_string()
                } else {
                    String::new()
                },
            })
        };

        // 1. Uncached split: `:setBad` is in prefix and `:check` is in suffix, so split passes,
        //    but Turbo must confirm the full unsplit order and catch the genuine failure.
        let uncached_fail_order = vec![
            ":setBad".to_string(),
            ":mid".to_string(),
            ":other".to_string(),
            ":check".to_string(),
        ];
        let mut calls = Vec::new();
        let res_uncached = evaluate_task_order_with_snapshot_cache(
            &mut cache,
            &mut stats,
            &AcceleratedEvalRequest {
                project_dir: proj.path(),
                tasks: &uncached_fail_order,
                gradle_args: &[],
                output_files: &[],
                order: &uncached_fail_order,
                snapshot: &turbo_cfg,
            },
            |t, c| eval_invocation_local(proj.path(), &mut calls, t, c),
        )
        .unwrap();
        assert!(
            !res_uncached.passed,
            "uncached Turbo split pass must be confirmed unsplit and catch invocation-local failure"
        );
        assert_eq!(
            calls,
            vec![
                (vec![":setBad".into(), ":mid".into()], true),
                (vec![":other".into(), ":check".into()], false),
                (uncached_fail_order.clone(), true),
            ]
        );

        // 2. Cache-hit suffix: seed prefix `[":setBad", ":mid"]` via a passing order, then run a
        //    failing order sharing that prefix; suffix `[":check", ":other"]` passes alone, so
        //    Turbo must confirm unsplit and catch `:setBad` -> `:check` failure.
        let cached_hit_fail_order = vec![
            ":setBad".to_string(),
            ":mid".to_string(),
            ":check".to_string(),
            ":other".to_string(),
        ];
        calls.clear();
        let res_cached = evaluate_task_order_with_snapshot_cache(
            &mut cache,
            &mut stats,
            &AcceleratedEvalRequest {
                project_dir: proj.path(),
                tasks: &cached_hit_fail_order,
                gradle_args: &[],
                output_files: &[],
                order: &cached_hit_fail_order,
                snapshot: &turbo_cfg,
            },
            |t, c| eval_invocation_local(proj.path(), &mut calls, t, c),
        )
        .unwrap();
        assert!(
            !res_cached.passed,
            "cache-hit suffix pass under Turbo must be confirmed unsplit and catch failure"
        );
        assert_eq!(
            calls,
            vec![
                (vec![":check".into(), ":other".into()], false),
                (cached_hit_fail_order.clone(), true),
            ]
        );

        // 3. Budget edge case: with only 1 run remaining on a cache-hit, Turbo skips the split
        //    suffix and spends that 1 run on an authoritative unsplit full-order evaluation.
        let mut rem_one = 1usize;
        calls.clear();
        let res_budget_one = evaluate_task_order_with_snapshot_cache_budgeted(
            &mut cache,
            &mut stats,
            &AcceleratedEvalRequest {
                project_dir: proj.path(),
                tasks: &cached_hit_fail_order,
                gradle_args: &[],
                output_files: &[],
                order: &cached_hit_fail_order,
                snapshot: &turbo_cfg,
            },
            &mut rem_one,
            |t, c| eval_invocation_local(proj.path(), &mut calls, t, c),
        )
        .unwrap()
        .expect("1 remaining run should perform unsplit evaluation");
        assert!(!res_budget_one.passed);
        assert_eq!(rem_one, 0);
        assert_eq!(calls, vec![(cached_hit_fail_order.clone(), true)]);

        // 4. Bisection under Turbo must NOT return `failing_order_passed` when prefix+suffix
        //    splitting hides invocation-local state between `:setBad` and `:check`.
        let passing_order = vec![
            ":check".to_string(),
            ":mid".to_string(),
            ":other".to_string(),
            ":setBad".to_string(),
        ];
        let failing_order = vec![
            ":setBad".to_string(),
            ":mid".to_string(),
            ":other".to_string(),
            ":check".to_string(),
        ];
        let bisect_cfg = crate::bisect_tasks::BisectTasksConfig {
            project_dir: proj.path().display().to_string(),
            tasks: passing_order.clone(),
            passing_order: Some(passing_order.clone()),
            failing_order: Some(failing_order.clone()),
            max_runs: 40,
            snapshot: turbo_cfg,
            ..Default::default()
        };
        let report = crate::bisect_tasks::run_bisect_tasks_with_eval_and_snapshots(
            proj.path(),
            &passing_order,
            &failing_order,
            &bisect_cfg,
            |tasks, _clean| {
                fs::create_dir_all(proj.path().join("build")).unwrap();
                let sb = tasks.iter().position(|t| t == ":setBad");
                let ck = tasks.iter().position(|t| t == ":check");
                let failed = matches!((sb, ck), (Some(si), Some(ci)) if si < ci);
                Ok(TaskOrderEval {
                    passed: !failed,
                    output_hashes: BTreeMap::new(),
                    excerpt: if failed {
                        "Execution failed for task ':check': invocation-local state".to_string()
                    } else {
                        String::new()
                    },
                })
            },
        )
        .unwrap();
        assert_ne!(
            report.status, "failing_order_passed",
            "bisection must not conceal invocation-local failure as failing_order_passed: {report:?}"
        );
        assert_eq!(report.status, "found_critical_pair");
        let pair = report.critical_pair.expect("expected isolated critical pair");
        assert_eq!(pair.producer_before_in_pass, ":check");
        assert_eq!(pair.consumer_after_in_pass, ":setBad");
    }

    #[test]
    fn z_stat_02_live_syscall_audit_filters_include_chdir_fchdir_and_fork_family() {
        let proj = tempdir().unwrap();
        fs::write(proj.path().join("settings.gradle.kts"), "rootProject.name = \"z02\"\n").unwrap();
        let gradlew = proj.path().join("gradlew");
        fs::write(&gradlew, "#!/bin/sh\nexit 0\n").unwrap();
        fs::create_dir_all(proj.path().join("build/reports/rewind")).unwrap();
        fs::write(
            proj.path().join("build/reports/rewind/task-io-manifest.json"),
            r#"{
                "tasks": [{
                    "taskPath": ":app",
                    "inputFiles": ["src/main/java/App.java"],
                    "outputFiles": ["build/classes/App.class"]
                }]
            }"#,
        )
        .unwrap();

        let tc_root = tempdir().unwrap();
        create_mock_cached_jdk(
            tc_root.path(),
            JdkVendor::Temurin,
            17,
            JdkOs::Linux,
            JdkArch::Arm64,
        );
        let prober = MockProber::empty()
            .with_tool("strace")
            .with_tool("limactl")
            .with_lima_instances(vec![DEFAULT_CRIU_VM_NAME]);
        let cfg = AuditBuildSyscallsConfig {
            project_dir: proj.path().to_path_buf(),
            tasks: vec![":app".to_string()],
            fingerprints_path: None,
            syscall_log: None,
            use_vm: true,
            criu_vm: None,
            gradle_args: Vec::new(),
        };
        let gradle_cmd_args = vec![
            ":app".to_string(),
            "--no-daemon".to_string(),
            "--max-workers=2".to_string(),
        ];

        // 1. Both Linux native strace and macOS/VM bridged strace must include chdir/fchdir/fork/vfork/clone/clone3.
        let linux_cmd = build_live_audit_strace_command_for_host(
            &cfg,
            &gradlew,
            &gradle_cmd_args,
            "",
            &proj.path().join("linux.strace"),
            &prober,
            tc_root.path(),
            "linux",
            JdkArch::Arm64,
        )
        .unwrap();
        assert_eq!(linux_cmd.program, "strace");
        let linux_trace_arg = linux_cmd
            .args
            .iter()
            .find(|a| a.starts_with("trace="))
            .expect("expected trace= filter on Linux strace command");

        let mac_cmd = build_live_audit_strace_command_for_host(
            &cfg,
            &gradlew,
            &gradle_cmd_args,
            ".rewind-syscalls-test.strace",
            &proj.path().join(".rewind-syscalls-test.strace"),
            &prober,
            tc_root.path(),
            "macos",
            JdkArch::Arm64,
        )
        .unwrap();
        assert_eq!(mac_cmd.program, "limactl");
        let mac_joined = mac_cmd.args.join(" ");
        assert!(
            mac_joined.contains("strace") && mac_joined.contains("trace="),
            "expected strace trace= filter inside macOS VM bridge command: {mac_joined}"
        );

        for sc in ["chdir", "fchdir", "fork", "vfork", "clone", "clone3"] {
            assert!(
                linux_trace_arg.split(',').any(|entry| entry.trim_start_matches("trace=") == sc),
                "Linux trace filter missing `{sc}`: {linux_trace_arg}"
            );
            assert!(
                mac_joined.contains(sc),
                "macOS/VM bridged trace filter missing `{sc}`: {mac_joined}"
            );
        }

        // 2. Verify traces containing fork/vfork/clone/clone3 + chdir/fchdir resolve relative I/O.
        let p = proj.path().display().to_string();
        let trace = format!(
            "\
100 chdir(\"{p}/sub\") = 0
100 fork() = 101
101 openat(AT_FDCWD, \"fork_read.txt\", O_RDONLY) = 3
100 vfork() = 102
102 openat(AT_FDCWD, \"vfork_read.txt\", O_RDONLY) = 3
100 clone3({{flags=CLONE_VM|CLONE_FS|CLONE_FILES, exit_signal=0}}, 88) = 103
103 fchdir(4<{p}/sub/deep>) = 0
100 openat(AT_FDCWD, \"clone3_shared.txt\", O_RDONLY) = 3
"
        );
        let rep = audit_build_syscalls_from_trace(&cfg, &trace, "strace").unwrap();
        assert!(!rep.passed);
        let reads: Vec<&str> = rep.undeclared_reads.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(
            reads,
            vec![
                "sub/fork_read.txt",
                "sub/vfork_read.txt",
                "sub/deep/clone3_shared.txt",
            ]
        );
    }

    #[test]
    fn z_stat_03_resumed_clone_with_clone_fs_unifies_shared_cwd_with_provisional_child() {
        let proj = tempdir().unwrap();
        fs::create_dir_all(proj.path().join("build/reports/rewind")).unwrap();
        fs::write(
            proj.path().join("build/reports/rewind/task-io-manifest.json"),
            r#"{
                "tasks": [{
                    "taskPath": ":app",
                    "inputFiles": ["src/main/java/App.java"],
                    "outputFiles": ["build/classes/App.class"]
                }]
            }"#,
        )
        .unwrap();

        let p = proj.path().display().to_string();
        let cfg = AuditBuildSyscallsConfig {
            project_dir: proj.path().to_path_buf(),
            tasks: vec![":app".to_string()],
            fingerprints_path: None,
            syscall_log: None,
            use_vm: false,
            criu_vm: None,
            gradle_args: Vec::new(),
        };

        // 1. Parent 10 starts `clone(..., CLONE_FS) <unfinished ...>`, child 11 provisionally appears
        //    and runs `chdir` BEFORE `10 <... clone resumed> ) = 11`. Resuming must unify 10 & 11's
        //    CWD cell, propagating 11's chdir to 10 AND linking future chdirs in both directions.
        let clone_fs_trace = format!(
            "\
10 chdir(\"{p}/initial\") = 0
10 clone(child_stack=0x7f00, flags=CLONE_VM|CLONE_FS|CLONE_FILES|SIGCHLD <unfinished ...>
11 chdir(\"{p}/child_shared\") = 0
11 openat(AT_FDCWD, \"from_child_before_resume.txt\", O_RDONLY) = 3
10 <... clone resumed> ) = 11
10 openat(AT_FDCWD, \"from_parent_after_resume.txt\", O_RDONLY) = 4
10 chdir(\"{p}/parent_updated\") = 0
11 openat(AT_FDCWD, \"from_child_after_parent_chdir.txt\", O_RDONLY) = 5
"
        );
        let rep = audit_build_syscalls_from_trace(&cfg, &clone_fs_trace, "strace").unwrap();
        assert!(!rep.passed);
        let reads: Vec<&str> = rep.undeclared_reads.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(
            reads,
            vec![
                "child_shared/from_child_before_resume.txt",
                "child_shared/from_parent_after_resume.txt",
                "parent_updated/from_child_after_parent_chdir.txt",
            ],
            "unexpected undeclared_reads: {reads:?}"
        );

        // 2. Concurrent pending fork (`pending_fork_parents.len() == 2`) + `clone3` where `CLONE_FS`
        //    only appears on the `resumed` line and child executes a relative `chdir` + grandchild `CLONE_FS`.
        let split_flags_clone3 = format!(
            "\
20 chdir(\"{p}/base\") = 0
30 chdir(\"{p}/other_dir\") = 0
20 clone3( <unfinished ...>
30 fork( <unfinished ...>
21 chdir(\"rel_sub\") = 0
21 clone(child_stack=0x7f10, flags=CLONE_VM|CLONE_FS) = 22
20 <... clone3 resumed> {{flags=CLONE_VM|CLONE_FS|CLONE_FILES}}, 88) = 21
30 <... fork resumed> ) = 31
20 openat(AT_FDCWD, \"parent_sees_rel_sub.txt\", O_RDONLY) = 3
20 chdir(\"deeper\") = 0
22 openat(AT_FDCWD, \"grandchild_sees_deeper.txt\", O_RDONLY) = 4
30 openat(AT_FDCWD, \"other_parent_file.txt\", O_RDONLY) = 5
"
        );
        let rep_clone3 =
            audit_build_syscalls_from_trace(&cfg, &split_flags_clone3, "strace").unwrap();
        let reads_clone3: Vec<&str> = rep_clone3
            .undeclared_reads
            .iter()
            .map(|f| f.path.as_str())
            .collect();
        assert_eq!(
            reads_clone3,
            vec![
                "base/rel_sub/parent_sees_rel_sub.txt",
                "base/rel_sub/deeper/grandchild_sees_deeper.txt",
                "other_dir/other_parent_file.txt",
            ],
            "unexpected clone3 reads: {reads_clone3:?}"
        );

        // 3. Resumed clone WITHOUT `CLONE_FS` must keep parent and child CWDs isolated.
        let no_clone_fs = format!(
            "\
40 chdir(\"{p}/parent_only\") = 0
40 clone(child_stack=NULL, flags=CLONE_CHILD_CLEARTID|SIGCHLD <unfinished ...>
41 chdir(\"{p}/child_only\") = 0
40 <... clone resumed> ) = 41
40 openat(AT_FDCWD, \"p.txt\", O_RDONLY) = 3
41 openat(AT_FDCWD, \"c.txt\", O_RDONLY) = 4
"
        );
        let rep_isolated = audit_build_syscalls_from_trace(&cfg, &no_clone_fs, "strace").unwrap();
        let reads_isolated: Vec<&str> = rep_isolated
            .undeclared_reads
            .iter()
            .map(|f| f.path.as_str())
            .collect();
        assert_eq!(
            reads_isolated,
            vec!["parent_only/p.txt", "child_only/c.txt"]
        );

        // 4. Existing CLONE_FS sibling updates parent's shared cell MORE RECENTLY than child 51's
        //    chdir -> parent's shared cell keeps the newer sibling CWD and child 51 gets it too.
        let sibling_newer = format!(
            "\
50 clone(child_stack=0x7f00, flags=CLONE_VM|CLONE_FS) = 49
50 clone(child_stack=0x7f20, flags=CLONE_VM|CLONE_FS <unfinished ...>
51 chdir(\"{p}/older_child\") = 0
49 chdir(\"{p}/newer_sibling\") = 0
50 <... clone resumed> ) = 51
50 openat(AT_FDCWD, \"p_newer.txt\", O_RDONLY) = 3
51 openat(AT_FDCWD, \"c_newer.txt\", O_RDONLY) = 4
"
        );
        let rep_sibling = audit_build_syscalls_from_trace(&cfg, &sibling_newer, "strace").unwrap();
        let reads_sibling: Vec<&str> = rep_sibling
            .undeclared_reads
            .iter()
            .map(|f| f.path.as_str())
            .collect();
        assert_eq!(
            reads_sibling,
            vec!["newer_sibling/p_newer.txt", "newer_sibling/c_newer.txt"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn aa_stat_04_syscall_audit_prefers_strace_y_return_fd_and_canonicalizes_symlinks_before_dotdot()
    {
        use std::os::unix::fs::symlink;

        let proj = tempdir().unwrap();
        fs::create_dir_all(proj.path().join("build/reports/rewind")).unwrap();
        fs::create_dir_all(proj.path().join("src/declared")).unwrap();
        fs::create_dir_all(proj.path().join("secret/sub")).unwrap();
        fs::write(proj.path().join("src/declared/ok.txt"), "ok\n").unwrap();
        fs::write(proj.path().join("secret/data.txt"), "top-secret\n").unwrap();
        symlink(
            proj.path().join("secret/sub"),
            proj.path().join("src/declared/link"),
        )
        .unwrap();

        fs::write(
            proj.path().join("build/reports/rewind/task-io-manifest.json"),
            r#"{
                "tasks": [{
                    "taskPath": ":app",
                    "inputFiles": ["src/declared"],
                    "outputFiles": ["build/classes/App.class"]
                }]
            }"#,
        )
        .unwrap();

        let p = proj.path().display().to_string();
        let cfg = AuditBuildSyscallsConfig {
            project_dir: proj.path().to_path_buf(),
            tasks: vec![":app".to_string()],
            fingerprints_path: None,
            syscall_log: None,
            use_vm: false,
            criu_vm: None,
            gradle_args: Vec::new(),
        };

        // 1. `strace -y` return fd path annotation (`= 3<...>`) is preferred for open/openat/openat2
        //    (including with `-T` duration suffix and unresolved dirfd).
        let trace_with_y = format!(
            "\
10 openat(AT_FDCWD, \"{p}/src/declared/link/../data.txt\", O_RDONLY) = 3<{p}/secret/data.txt>
10 open(\"{p}/src/declared/alias.txt\", O_RDONLY) = 4<{p}/secret/via_open.txt> <0.000014>
10 openat2(5, \"relative_via_unresolved_dirfd.txt\", {{flags=O_RDONLY}}, 24) = 6<{p}/secret/via_openat2.txt>
"
        );
        let rep_y = audit_build_syscalls_from_trace(&cfg, &trace_with_y, "strace").unwrap();
        assert!(!rep_y.passed);
        let reads_y: Vec<&str> = rep_y.undeclared_reads.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(
            reads_y,
            vec![
                "secret/data.txt",
                "secret/via_open.txt",
                "secret/via_openat2.txt",
            ],
            "unexpected reads with strace -y return fd paths: {reads_y:?}"
        );

        // 2. Without return fd `-y` annotations (including `newfstatat`, relative `openat`,
        //    `chdir` + `..`, annotated dirfd + `..`, and non-existent target leaf), intermediate
        //    symlinks must be canonicalized BEFORE collapsing `..`!
        let trace_without_y = format!(
            "\
20 openat(AT_FDCWD, \"{p}/src/declared/link/../data.txt\", O_RDONLY) = 3
20 openat(AT_FDCWD, \"src/declared/link/../missing_after_traversal.txt\", O_RDONLY) = 4
20 newfstatat(AT_FDCWD, \"/workspace/src/declared/link/../stat_data.txt\", {{st_mode=S_IFREG|0644}}, 0) = 0
20 openat(7<{p}/src/declared/link>, \"../via_dirfd.txt\", O_RDONLY) = 5
20 chdir(\"{p}/src/declared/link\") = 0
20 openat(AT_FDCWD, \"../via_chdir.txt\", O_RDONLY) = 6
"
        );
        let rep_no_y = audit_build_syscalls_from_trace(&cfg, &trace_without_y, "strace").unwrap();
        assert!(!rep_no_y.passed);
        let reads_no_y: Vec<&str> = rep_no_y
            .undeclared_reads
            .iter()
            .map(|f| f.path.as_str())
            .collect();
        assert_eq!(
            reads_no_y,
            vec![
                "secret/data.txt",
                "secret/missing_after_traversal.txt",
                "secret/stat_data.txt",
                "secret/via_dirfd.txt",
                "secret/via_chdir.txt",
            ],
            "symlink + `..` traversal must resolve to secret/* rather than false-clean src/declared/*: {reads_no_y:?}"
        );

        // 3. Legitimate read inside declared directory still passes cleanly.
        let trace_ok = format!(
            "30 openat(AT_FDCWD, \"{p}/src/declared/ok.txt\", O_RDONLY) = 3<{p}/src/declared/ok.txt>\n"
        );
        let rep_ok = audit_build_syscalls_from_trace(&cfg, &trace_ok, "strace").unwrap();
        assert!(rep_ok.passed, "declared read should pass: {rep_ok:#?}");
    }

    #[test]
    fn ab_stat_08_loads_input_dirs_and_input_dirs_snake_case_at_root_and_task_scope() {
        let proj = tempdir().unwrap();
        fs::create_dir_all(proj.path().join("build/reports/rewind")).unwrap();
        fs::write(
            proj.path().join("build/reports/rewind/task-io-manifest.json"),
            r#"{
                "inputDirs": ["root-camel"],
                "input_dirs": ["root-snake"],
                "tasks": [{
                    "taskPath": ":app",
                    "inputDirs": ["task-camel"],
                    "input_dirs": ["task-snake"],
                    "outputFiles": ["build/out.txt"]
                }]
            }"#,
        )
        .unwrap();

        let p = proj.path().display().to_string();
        let cfg = AuditBuildSyscallsConfig {
            project_dir: proj.path().to_path_buf(),
            tasks: vec![":app".to_string()],
            fingerprints_path: None,
            syscall_log: None,
            use_vm: false,
            criu_vm: None,
            gradle_args: Vec::new(),
        };

        let trace_ok = format!(
            "\
10 openat(AT_FDCWD, \"{p}/root-camel/a.txt\", O_RDONLY) = 3
10 openat(AT_FDCWD, \"{p}/root-snake/sub/b.txt\", O_RDONLY) = 4
10 openat(AT_FDCWD, \"{p}/task-camel/c.txt\", O_RDONLY) = 5
10 openat(AT_FDCWD, \"{p}/task-snake/d.txt\", O_RDONLY) = 6
10 openat(AT_FDCWD, \"{p}/build/out.txt\", O_WRONLY|O_CREAT, 0644) = 7
"
        );
        let ok_rep = audit_build_syscalls_from_trace(&cfg, &trace_ok, "strace").unwrap();
        assert!(ok_rep.passed, "inputDirs descendants must pass: {ok_rep:#?}");

        let trace_undecl = format!(
            "\
10 openat(AT_FDCWD, \"{p}/root-camel/a.txt\", O_RDONLY) = 3
10 openat(AT_FDCWD, \"{p}/undeclared-dir/x.txt\", O_RDONLY) = 4
"
        );
        let bad_rep = audit_build_syscalls_from_trace(&cfg, &trace_undecl, "strace").unwrap();
        assert!(!bad_rep.passed);
        assert_eq!(bad_rep.undeclared_reads.len(), 1);
        assert_eq!(bad_rep.undeclared_reads[0].path, "undeclared-dir/x.txt");
    }

    #[test]
    fn ab_stat_09_extract_quoted_strings_preserves_utf8_multibyte_paths() {
        let extracted =
            extract_quoted_strings(r#"AT_FDCWD, "src/café.txt", "src/日本語/\"quoted\"\\file\0", O_RDONLY"#);
        assert_eq!(
            extracted,
            vec![
                "src/café.txt".to_string(),
                r#"src/日本語/"quoted"\file"#.to_string()
            ]
        );

        let proj = tempdir().unwrap();
        fs::create_dir_all(proj.path().join("build/reports/rewind")).unwrap();
        fs::write(
            proj.path().join("build/reports/rewind/task-io-manifest.json"),
            r#"{"tasks": [{"taskPath": ":app", "inputFiles": ["src/café.txt"]}]}"#,
        )
        .unwrap();

        let p = proj.path().display().to_string();
        let trace = format!(
            "\
10 openat(AT_FDCWD, \"{p}/src/café.txt\", O_RDONLY) = 3
10 openat(AT_FDCWD, \"{p}/src/naïve.txt\", O_RDONLY) = 4
"
        );
        let cfg = AuditBuildSyscallsConfig {
            project_dir: proj.path().to_path_buf(),
            tasks: vec![":app".to_string()],
            fingerprints_path: None,
            syscall_log: None,
            use_vm: false,
            criu_vm: None,
            gradle_args: Vec::new(),
        };
        let rep = audit_build_syscalls_from_trace(&cfg, &trace, "strace").unwrap();
        assert!(!rep.passed);
        let reads: Vec<&str> = rep.undeclared_reads.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(reads, vec!["src/naïve.txt"]);
    }

    #[cfg(unix)]
    #[test]
    fn ab_stat_10_declared_paths_index_both_lexical_and_contained_canonical_symlink_aliases() {
        use std::os::unix::fs::symlink;

        let outside = tempdir().unwrap();
        fs::write(outside.path().join("secret.txt"), "secret\n").unwrap();

        let proj = tempdir().unwrap();
        fs::create_dir_all(proj.path().join("build/reports/rewind")).unwrap();
        fs::create_dir_all(proj.path().join("real_inputs")).unwrap();
        fs::create_dir_all(proj.path().join("real_out")).unwrap();
        fs::write(proj.path().join("real_inputs/data.txt"), "data\n").unwrap();

        symlink(
            proj.path().join("real_inputs"),
            proj.path().join("linked_inputs"),
        )
        .unwrap();
        symlink(
            proj.path().join("real_inputs/data.txt"),
            proj.path().join("alias_file.txt"),
        )
        .unwrap();
        symlink(proj.path().join("real_out"), proj.path().join("linked_out")).unwrap();
        symlink(outside.path(), proj.path().join("escaping_link")).unwrap();

        fs::write(
            proj.path().join("build/reports/rewind/task-io-manifest.json"),
            r#"{
                "tasks": [{
                    "taskPath": ":app",
                    "inputDirs": ["linked_inputs"],
                    "inputFiles": ["alias_file.txt", "escaping_link/secret.txt", "../outside.txt"],
                    "outputDirs": ["linked_out"]
                }]
            }"#,
        )
        .unwrap();

        let (_, declared_inputs, declared_outputs) =
            load_declared_io_from_project(proj.path(), None).unwrap();
        assert!(declared_inputs.contains("linked_inputs"));
        assert!(declared_inputs.contains("real_inputs"));
        assert!(declared_inputs.contains("alias_file.txt"));
        assert!(declared_inputs.contains("real_inputs/data.txt"));
        assert!(!declared_inputs.iter().any(|p| p.contains("secret.txt") || p.contains("escaping_link") || p.contains("outside.txt")));
        assert!(declared_outputs.contains("linked_out"));
        assert!(declared_outputs.contains("real_out"));

        let p = proj.path().display().to_string();
        let canon_p = fs::canonicalize(proj.path()).unwrap().display().to_string();
        let trace = format!(
            "\
10 openat(AT_FDCWD, \"{p}/linked_inputs/data.txt\", O_RDONLY) = 3<{canon_p}/real_inputs/data.txt>
10 openat(AT_FDCWD, \"{p}/alias_file.txt\", O_RDONLY) = 4<{canon_p}/real_inputs/data.txt>
10 openat(AT_FDCWD, \"{p}/linked_out/gen.txt\", O_WRONLY|O_CREAT, 0644) = 5<{canon_p}/real_out/gen.txt>
"
        );
        let cfg = AuditBuildSyscallsConfig {
            project_dir: proj.path().to_path_buf(),
            tasks: vec![":app".to_string()],
            fingerprints_path: None,
            syscall_log: None,
            use_vm: false,
            criu_vm: None,
            gradle_args: Vec::new(),
        };
        let rep = audit_build_syscalls_from_trace(&cfg, &trace, "strace").unwrap();
        assert!(
            rep.passed,
            "canonicalized syscall paths matching declared symlink aliases must pass: {rep:#?}"
        );
    }

    #[test]
    fn ab_stat_11_resolve_trace_path_audits_double_dot_prefixed_filenames() {
        let proj = tempdir().unwrap();
        let canon = fs::canonicalize(proj.path()).unwrap();

        assert_eq!(
            resolve_trace_path_in_project("..local-config", proj.path(), &canon),
            Some("..local-config".to_string())
        );
        assert_eq!(
            resolve_trace_path_in_project(
                &proj.path().join("sub/..env").to_string_lossy(),
                proj.path(),
                &canon
            ),
            Some("sub/..env".to_string())
        );
        assert_eq!(
            resolve_trace_path_in_project("..", proj.path(), &canon),
            None
        );
        assert_eq!(
            resolve_trace_path_in_project("../outside.txt", proj.path(), &canon),
            None
        );

        fs::create_dir_all(proj.path().join("build/reports/rewind")).unwrap();
        fs::write(
            proj.path().join("build/reports/rewind/task-io-manifest.json"),
            r#"{"tasks": [{"taskPath": ":app", "inputFiles": ["src/Main.java"]}]}"#,
        )
        .unwrap();

        let p = proj.path().display().to_string();
        let trace = format!(
            "\
10 openat(AT_FDCWD, \"{p}/..local-config\", O_RDONLY) = 3
10 openat(AT_FDCWD, \"{p}/sub/..env\", O_WRONLY|O_CREAT, 0644) = 4
"
        );
        let cfg = AuditBuildSyscallsConfig {
            project_dir: proj.path().to_path_buf(),
            tasks: vec![":app".to_string()],
            fingerprints_path: None,
            syscall_log: None,
            use_vm: false,
            criu_vm: None,
            gradle_args: Vec::new(),
        };
        let rep = audit_build_syscalls_from_trace(&cfg, &trace, "strace").unwrap();
        assert!(!rep.passed);
        assert_eq!(rep.undeclared_reads.len(), 1);
        assert_eq!(rep.undeclared_reads[0].path, "..local-config");
        assert_eq!(rep.undeclared_writes.len(), 1);
        assert_eq!(rep.undeclared_writes[0].path, "sub/..env");
    }

    #[test]
    fn ac_stat_01_snapshot_fingerprints_user_dot_rewind_prefixed_files() {
        let _env_lock = crate::runner::tests::lock_clear_no_cache();
        let proj = tempdir().unwrap();
        fs::create_dir_all(proj.path().join("config")).unwrap();
        fs::create_dir_all(proj.path().join(".rewind/runs")).unwrap();
        fs::create_dir_all(proj.path().join(".rewind-rt/runs")).unwrap();
        fs::create_dir_all(proj.path().join(".rewind-gradle-home/init.d")).unwrap();
        fs::write(proj.path().join("build.gradle.kts"), "// ok\n").unwrap();
        fs::write(proj.path().join("config/.rewind-policy"), "allow=v1\n").unwrap();
        fs::write(proj.path().join(".rewind-policy"), "root=v1\n").unwrap();
        fs::write(proj.path().join("config/.rewind-jdk-manifest.json"), "{\"v\":1}").unwrap();
        fs::write(proj.path().join("config/.rewind-syscalls-1.strace"), "user=1\n").unwrap();
        fs::write(proj.path().join(".rewind-jdk-manifest.json"), "{\"internal\":1}").unwrap();
        fs::write(proj.path().join(".rewind-syscalls-999.strace"), "internal=1\n").unwrap();
        fs::write(proj.path().join(".rewind/runs/r.json"), "1").unwrap();
        fs::write(proj.path().join(".rewind-rt/runs/r.json"), "1").unwrap();
        fs::write(proj.path().join(".rewind-gradle-home/init.d/i.gradle"), "1").unwrap();

        let excluded = BTreeSet::new();
        let fp_initial = compute_project_input_fingerprint(proj.path(), &excluded).unwrap();

        // Mutating exact verifier-owned artifacts must NOT change the input fingerprint.
        fs::write(proj.path().join(".rewind-jdk-manifest.json"), "{\"internal\":2}").unwrap();
        fs::write(proj.path().join(".rewind-syscalls-999.strace"), "internal=2\n").unwrap();
        fs::write(proj.path().join(".rewind/runs/r.json"), "2").unwrap();
        fs::write(proj.path().join(".rewind-rt/runs/r.json"), "2").unwrap();
        fs::write(proj.path().join(".rewind-gradle-home/init.d/i.gradle"), "2").unwrap();
        assert_eq!(
            compute_project_input_fingerprint(proj.path(), &excluded).unwrap(),
            fp_initial,
            "verifier-owned artifacts must remain excluded from snapshot fingerprint"
        );

        // Mutating any user-owned `.rewind*` file (root or nested) MUST change the fingerprint.
        for user_file in [
            "config/.rewind-policy",
            ".rewind-policy",
            "config/.rewind-jdk-manifest.json",
            "config/.rewind-syscalls-1.strace",
        ] {
            let before = compute_project_input_fingerprint(proj.path(), &excluded).unwrap();
            let path = proj.path().join(user_file);
            let mut contents = fs::read_to_string(&path).unwrap();
            contents.push_str("# mutated\n");
            fs::write(&path, contents).unwrap();
            let after = compute_project_input_fingerprint(proj.path(), &excluded).unwrap();
            assert_ne!(
                before, after,
                "user file '{user_file}' must participate in snapshot input fingerprint"
            );
        }

        // Also ensure syscall audit does NOT treat `config/.rewind-policy` or `.rewind-policy` as scaffolding.
        assert!(!is_gradle_scaffolding_path("config/.rewind-policy"));
        assert!(!is_gradle_scaffolding_path(".rewind-policy"));
        assert!(is_gradle_scaffolding_path(".rewind/task-io-manifest.json"));
        assert!(is_gradle_scaffolding_path(".rewind-syscalls-42.strace"));
    }

    #[test]
    fn ac_stat_07_decodes_strace_octal_hex_and_c_escapes_before_utf8() {
        let extracted = extract_quoted_strings(
            r#""caf\303\251.txt", "\x63\x61\x66\xc3\xa9.txt", "\040spaced\t\n\"q\"\\b\0", "lit\\0""#,
        );
        assert_eq!(
            extracted,
            vec![
                "café.txt".to_string(),
                "café.txt".to_string(),
                " spaced\t\n\"q\"\\b".to_string(),
                "lit\\0".to_string(),
            ]
        );
        assert_eq!(
            extract_angle_bracket_path("3</proj/caf\\303\\251.txt>").as_deref(),
            Some("/proj/café.txt")
        );
        assert_eq!(
            extract_angle_bracket_path("4</proj/\\x6e\\x61\\xc3\\xafve\\040dir>").as_deref(),
            Some("/proj/naïve dir")
        );

        let proj = tempdir().unwrap();
        fs::create_dir_all(proj.path().join("build/reports/rewind")).unwrap();
        fs::write(
            proj.path().join("build/reports/rewind/task-io-manifest.json"),
            r#"{
                "tasks": [{
                    "taskPath": ":app",
                    "inputFiles": ["café.txt", "sub café/declared.txt"]
                }]
            }"#,
        )
        .unwrap();

        let p = proj.path().display().to_string();
        let trace = format!(
            "\
10 openat(AT_FDCWD, \"{p}/caf\\303\\251.txt\", O_RDONLY) = 3
10 openat(AT_FDCWD, \"{p}/na\\303\\257ve.txt\", O_RDONLY) = 4
10 openat(5<{p}/sub\\040caf\\303\\251>, \"declared.txt\", O_RDONLY) = 6
10 openat(AT_FDCWD, \"alias.txt\", O_RDONLY) = 7<{p}/y_caf\\303\\251.txt> <0.000010>
10 fchdir(8<{p}/sub\\x20caf\\xc3\\xa9>) = 0
10 openat(AT_FDCWD, \"undecl_via_fchdir.txt\", O_RDONLY) = 9
"
        );
        let cfg = AuditBuildSyscallsConfig {
            project_dir: proj.path().to_path_buf(),
            tasks: vec![":app".to_string()],
            fingerprints_path: None,
            syscall_log: None,
            use_vm: false,
            criu_vm: None,
            gradle_args: Vec::new(),
        };
        let rep = audit_build_syscalls_from_trace(&cfg, &trace, "strace").unwrap();
        assert!(!rep.passed);
        let reads: Vec<&str> = rep.undeclared_reads.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(
            reads,
            vec![
                "naïve.txt",
                "y_café.txt",
                "sub café/undecl_via_fchdir.txt",
            ],
            "unexpected undeclared_reads: {reads:?}"
        );
    }

    #[test]
    fn ac_stat_08_preserves_leading_and_trailing_whitespace_in_filenames() {
        let proj = tempdir().unwrap();
        fs::create_dir_all(proj.path().join("build/reports/rewind")).unwrap();
        fs::create_dir_all(proj.path().join("dir ")).unwrap();
        fs::write(proj.path().join("config"), "no-space\n").unwrap();
        fs::write(proj.path().join("config "), "trailing-space\n").unwrap();
        fs::write(proj.path().join("dir /in.txt"), "ok\n").unwrap();
        fs::write(
            proj.path().join("build/reports/rewind/task-io-manifest.json"),
            r#"{
                "tasks": [{
                    "taskPath": ":app",
                    "inputFiles": ["config", "dir /in.txt", " exact "]
                }]
            }"#,
        )
        .unwrap();

        let (_, declared_inputs, _) = load_declared_io_from_project(proj.path(), None).unwrap();
        assert!(declared_inputs.contains("config"));
        assert!(declared_inputs.contains("dir /in.txt"));
        assert!(declared_inputs.contains(" exact "));
        assert!(!declared_inputs.contains("exact"));

        let p = proj.path().display().to_string();
        let cfg = AuditBuildSyscallsConfig {
            project_dir: proj.path().to_path_buf(),
            tasks: vec![":app".to_string()],
            fingerprints_path: None,
            syscall_log: None,
            use_vm: false,
            criu_vm: None,
            gradle_args: Vec::new(),
        };

        // `"config"` (declared) vs `"config "` (undeclared) and `" exact "` (declared) vs `"exact"` (undeclared).
        // Also tests `-y` return fd `= 4<.../config >`, dirfd `5<.../dir >`, `chdir("dir ")`, and unresolved dirfd.
        let trace = format!(
            "\
10 openat(AT_FDCWD, \"{p}/config\", O_RDONLY) = 3
10 openat(AT_FDCWD, \"{p}/config \", O_RDONLY) = 4<{p}/config >
10 openat(AT_FDCWD, \"{p}/ exact \", O_RDONLY) = 5
10 openat(AT_FDCWD, \"{p}/exact\", O_RDONLY) = 6
10 openat(7<{p}/dir >, \"in.txt\", O_RDONLY) = 8
10 chdir(\"{p}/dir \") = 0
10 openat(AT_FDCWD, \"missing \", O_RDONLY) = 9
10 openat(10, \"unresolved \", O_RDONLY) = 11
"
        );
        let rep = audit_build_syscalls_from_trace(&cfg, &trace, "strace").unwrap();
        assert!(!rep.passed);
        let reads: Vec<&str> = rep.undeclared_reads.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(
            reads,
            vec![
                "config ",
                "exact",
                "dir /missing ",
                "<dirfd:10>/unresolved ",
            ],
            "filename whitespace must be preserved throughout audit: {reads:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn ad_stat_03_unix_preserves_literal_backslashes_in_syscall_auditing() {
        assert_eq!(normalize_slash("config\\input.txt"), "config\\input.txt");
        assert_eq!(normalize_slash("./config\\input.txt"), "config\\input.txt");
        assert_eq!(
            normalize_slash("C:\\proj\\config\\input.txt"),
            "C:/proj/config/input.txt"
        );
        assert_eq!(
            normalize_slash("\\\\server\\share\\config\\input.txt"),
            "//server/share/config/input.txt"
        );
        assert!(!is_trace_abs_path("\\rel-backslash.txt"));
        assert!(is_trace_abs_path("C:\\proj\\a.txt"));
        assert!(is_trace_abs_path("\\\\server\\share\\a.txt"));

        let proj = tempdir().unwrap();
        fs::create_dir_all(proj.path().join("build/reports/rewind")).unwrap();
        fs::create_dir_all(proj.path().join("config")).unwrap();
        fs::write(proj.path().join("config/input.txt"), "slash\n").unwrap();
        fs::write(proj.path().join("config\\input.txt"), "backslash\n").unwrap();
        fs::write(
            proj.path().join("build/reports/rewind/task-io-manifest.json"),
            r#"{
                "tasks": [{
                    "taskPath": ":app",
                    "inputFiles": ["config/input.txt"],
                    "outputFiles": ["out/result.txt"]
                }]
            }"#,
        )
        .unwrap();

        let p = proj.path().display().to_string();
        let cfg = AuditBuildSyscallsConfig {
            project_dir: proj.path().to_path_buf(),
            tasks: vec![":app".to_string()],
            fingerprints_path: None,
            syscall_log: None,
            use_vm: false,
            criu_vm: None,
            gradle_args: Vec::new(),
        };

        // Reading `config/input.txt` is declared, while reading literal `config\input.txt`
        // (and writing literal `out\result.txt` or `\\leading.txt`) MUST be flagged.
        let trace = format!(
            "\
10 openat(AT_FDCWD, \"{p}/config/input.txt\", O_RDONLY) = 3
10 openat(AT_FDCWD, \"{p}/config\\\\input.txt\", O_RDONLY) = 4
10 openat(AT_FDCWD, \"config\\\\input.txt\", O_RDONLY) = 5
10 openat(AT_FDCWD, \"\\\\leading.txt\", O_RDONLY) = 6
10 openat(AT_FDCWD, \"{p}/out\\\\result.txt\", O_WRONLY|O_CREAT, 0644) = 7
"
        );
        let rep = audit_build_syscalls_from_trace(&cfg, &trace, "strace").unwrap();
        assert!(!rep.passed, "{rep:#?}");
        let reads: Vec<&str> = rep.undeclared_reads.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(reads, vec!["config\\input.txt", "\\leading.txt"]);
        let writes: Vec<&str> = rep.undeclared_writes.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(writes, vec!["out\\result.txt"]);
    }

    #[cfg(unix)]
    #[test]
    fn ad_stat_04_rename_and_unlink_preserve_leaf_symlink_names() {
        use std::os::unix::fs::symlink;

        let proj = tempdir().unwrap();
        fs::create_dir_all(proj.path().join("build/reports/rewind")).unwrap();
        fs::create_dir_all(proj.path().join("outputs")).unwrap();
        fs::write(proj.path().join("outputs/target.txt"), "ok\n").unwrap();
        fs::create_dir_all(proj.path().join("real_out")).unwrap();
        symlink(proj.path().join("real_out"), proj.path().join("linked_out")).unwrap();
        symlink(
            proj.path().join("outputs/target.txt"),
            proj.path().join("outputs/staged-link"),
        )
        .unwrap();
        // Simulate post-rename state where `unexpected-link` exists as a symlink to `outputs/target.txt`,
        // plus an undeclared `unlink-alias` symlink pointing to `outputs/target.txt`.
        symlink(
            proj.path().join("outputs/target.txt"),
            proj.path().join("unexpected-link"),
        )
        .unwrap();
        symlink(
            proj.path().join("outputs/target.txt"),
            proj.path().join("unlink-alias"),
        )
        .unwrap();
        symlink(
            proj.path().join("outputs/target.txt"),
            proj.path().join("unexpected-renameat"),
        )
        .unwrap();
        symlink(
            proj.path().join("outputs/target.txt"),
            proj.path().join("unexpected-renameat2"),
        )
        .unwrap();

        fs::write(
            proj.path().join("build/reports/rewind/task-io-manifest.json"),
            r#"{
                "tasks": [{
                    "taskPath": ":app",
                    "outputDirs": ["outputs", "linked_out"]
                }]
            }"#,
        )
        .unwrap();

        let p = proj.path().display().to_string();
        let cfg = AuditBuildSyscallsConfig {
            project_dir: proj.path().to_path_buf(),
            tasks: vec![":app".to_string()],
            fingerprints_path: None,
            syscall_log: None,
            use_vm: false,
            criu_vm: None,
            gradle_args: Vec::new(),
        };

        let trace = format!(
            "\
10 rename(\"{p}/outputs/staged-link\", \"{p}/unexpected-link\") = 0
10 renameat(AT_FDCWD, \"{p}/outputs/staged-link\", AT_FDCWD, \"{p}/unexpected-renameat\") = 0
10 renameat2(AT_FDCWD, \"{p}/linked_out/staged-in-linked\", AT_FDCWD, \"{p}/unexpected-renameat2\", 0) = 0
10 unlink(\"{p}/unlink-alias\") = 0
10 unlinkat(AT_FDCWD, \"{p}/unlinkat-alias\", 0) = 0
"
        );
        let rep = audit_build_syscalls_from_trace(&cfg, &trace, "strace").unwrap();
        assert!(!rep.passed, "{rep:#?}");
        let writes: Vec<&str> = rep.undeclared_writes.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(
            writes,
            vec![
                "unexpected-link",
                "unexpected-renameat",
                "unexpected-renameat2",
                "unlink-alias",
                "unlinkat-alias",
            ],
            "expected all undeclared rename/unlink leaf names to be caught: {writes:?}"
        );

        // Also ensure unlinking an undeclared symlink pointing to a declared output file
        // (when only `outputs/target.txt` is declared, not `outputs/staged-link`) is caught.
        fs::write(
            proj.path().join("build/reports/rewind/task-io-manifest.json"),
            r#"{
                "tasks": [{
                    "taskPath": ":app",
                    "outputFiles": ["outputs/target.txt"]
                }]
            }"#,
        )
        .unwrap();
        let trace_leaf_only = format!(
            "10 unlinkat(AT_FDCWD, \"{p}/outputs/staged-link\", 0) = 0\n"
        );
        let rep_leaf = audit_build_syscalls_from_trace(&cfg, &trace_leaf_only, "strace").unwrap();
        assert!(!rep_leaf.passed, "{rep_leaf:#?}");
        assert_eq!(
            rep_leaf
                .undeclared_writes
                .iter()
                .map(|f| f.path.as_str())
                .collect::<Vec<_>>(),
            vec!["outputs/staged-link"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn ad_stat_08_snapshot_input_hashing_does_not_exclude_unix_backslash_filenames() {
        let proj = tempdir().unwrap();
        fs::create_dir_all(proj.path().join("generated")).unwrap();
        fs::write(proj.path().join("generated/result.txt"), "excluded-v1\n").unwrap();
        fs::write(proj.path().join("generated\\result.txt"), "input-v1\n").unwrap();

        let excluded = collect_tracked_extra_outputs(
            proj.path(),
            &["generated/result.txt".to_string()],
        )
        .unwrap();
        assert!(excluded.contains("generated/result.txt"));

        let fp1 = compute_project_input_fingerprint(proj.path(), &excluded).unwrap();

        // Mutating excluded `generated/result.txt` must NOT change the input fingerprint.
        fs::write(proj.path().join("generated/result.txt"), "excluded-v2\n").unwrap();
        let fp2 = compute_project_input_fingerprint(proj.path(), &excluded).unwrap();
        assert_eq!(fp1, fp2);

        // Mutating literal `generated\result.txt` MUST change the input fingerprint.
        fs::write(proj.path().join("generated\\result.txt"), "input-v2\n").unwrap();
        let fp3 = compute_project_input_fingerprint(proj.path(), &excluded).unwrap();
        assert_ne!(fp1, fp3);
    }

    #[cfg(unix)]
    #[test]
    fn ae_stat_07_snapshot_path_components_never_conflate_unix_backslash_with_nested_dir() {
        let proj_single = tempdir().unwrap();
        fs::write(proj_single.path().join("C:\\input"), "payload\n").unwrap();

        let proj_nested = tempdir().unwrap();
        fs::create_dir_all(proj_nested.path().join("C:")).unwrap();
        fs::write(proj_nested.path().join("C:/input"), "payload\n").unwrap();

        let excluded = BTreeSet::new();
        let fp_single = compute_project_input_fingerprint(proj_single.path(), &excluded).unwrap();
        let fp_nested = compute_project_input_fingerprint(proj_nested.path(), &excluded).unwrap();
        assert_ne!(
            fp_single, fp_nested,
            "single Unix file named 'C:\\input' must not collide with directory 'C:' + 'input'"
        );
    }

    #[cfg(unix)]
    #[test]
    fn ae_stat_06_statx_and_newfstatat_preserve_at_symlink_nofollow_leaf() {
        use std::os::unix::fs::symlink;

        let proj = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let outside_target = outside.path().join("outside-target.txt");
        fs::write(&outside_target, "outside\n").unwrap();

        fs::create_dir_all(proj.path().join("inputs")).unwrap();
        fs::write(proj.path().join("inputs/declared.txt"), "declared\n").unwrap();
        // Two in-project symlinks:
        // 1. Points to an outside file (lstat / nofollow reads the in-project link path itself).
        symlink(&outside_target, proj.path().join("inputs/link-out.txt")).unwrap();
        // 2. Points to a declared in-project target (`declared.txt`), while the symlink path itself
        //    (`link-to-declared.txt`) is undeclared.
        symlink(
            proj.path().join("inputs/declared.txt"),
            proj.path().join("inputs/link-to-declared.txt"),
        )
        .unwrap();

        fs::create_dir_all(proj.path().join("build/reports/rewind")).unwrap();
        fs::write(
            proj.path().join("build/reports/rewind/task-io-manifest.json"),
            r#"{
                "tasks": [{
                    "taskPath": ":app",
                    "inputFiles": ["inputs/declared.txt"]
                }]
            }"#,
        )
        .unwrap();

        let p = proj.path().display().to_string();
        let trace = format!(
            "\
10 newfstatat(AT_FDCWD, \"{p}/inputs/link-out.txt\", {{st_mode=S_IFLNK|0777}}, AT_SYMLINK_NOFOLLOW) = 0
10 statx(AT_FDCWD, \"{p}/inputs/link-to-declared.txt\", AT_STATX_SYNC_AS_STAT|AT_SYMLINK_NOFOLLOW, STATX_ALL, {{stx_mask=STATX_BASIC_STATS}}) = 0
10 newfstatat(AT_FDCWD, \"{p}/inputs/link-to-declared.txt\", {{st_mode=S_IFREG|0644}}, 0) = 0
"
        );
        let parsed = parse_build_syscall_trace(&trace);
        assert_eq!(parsed.len(), 3);
        assert!(parsed[0].nofollow_leaf);
        assert!(parsed[1].nofollow_leaf);
        assert!(!parsed[2].nofollow_leaf);

        let cfg = AuditBuildSyscallsConfig {
            project_dir: proj.path().to_path_buf(),
            tasks: vec![":app".to_string()],
            fingerprints_path: None,
            syscall_log: None,
            use_vm: false,
            criu_vm: None,
            gradle_args: Vec::new(),
        };
        let rep = audit_build_syscalls_from_trace(&cfg, &trace, "strace").unwrap();
        assert!(!rep.passed, "{rep:#?}");
        let reads: Vec<&str> = rep.undeclared_reads.iter().map(|f| f.path.as_str()).collect();
        assert!(
            reads.contains(&"inputs/link-out.txt"),
            "expected nofollow outside-pointing symlink read to be flagged: {reads:?}"
        );
        assert!(
            reads.contains(&"inputs/link-to-declared.txt"),
            "expected nofollow symlink-to-declared-target read to be flagged: {reads:?}"
        );

        // JSON trace items also respect AT_SYMLINK_NOFOLLOW.
        let json_trace = serde_json::json!([
            {
                "op": "statx",
                "path": format!("{p}/inputs/link-out.txt"),
                "flags": "AT_SYMLINK_NOFOLLOW"
            }
        ])
        .to_string();
        let json_rep = audit_build_syscalls_from_trace(&cfg, &json_trace, "json").unwrap();
        assert!(!json_rep.passed);
        assert_eq!(
            json_rep
                .undeclared_reads
                .iter()
                .map(|f| f.path.as_str())
                .collect::<Vec<_>>(),
            vec!["inputs/link-out.txt"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn af_stat_04_symlink_target_hashing_preserves_dot_and_slash_variants() {
        use std::os::unix::fs::symlink;

        let make_proj = |target: &str| {
            let proj = tempdir().unwrap();
            fs::create_dir_all(proj.path().join("config")).unwrap();
            fs::write(proj.path().join("config/rules.txt"), "rules\n").unwrap();
            symlink(target, proj.path().join("link-rules")).unwrap();
            proj
        };

        let p_plain = make_proj("config/rules.txt");
        let p_dot = make_proj("config/./rules.txt");
        let p_double_slash = make_proj("config//rules.txt");

        let excluded = BTreeSet::new();
        let fp_plain = compute_project_input_fingerprint(p_plain.path(), &excluded).unwrap();
        let fp_dot = compute_project_input_fingerprint(p_dot.path(), &excluded).unwrap();
        let fp_double_slash =
            compute_project_input_fingerprint(p_double_slash.path(), &excluded).unwrap();

        assert_ne!(
            fp_plain, fp_dot,
            "symlink targets 'config/rules.txt' and 'config/./rules.txt' must stay distinct"
        );
        assert_ne!(
            fp_plain, fp_double_slash,
            "symlink targets 'config/rules.txt' and 'config//rules.txt' must stay distinct"
        );
        assert_ne!(fp_dot, fp_double_slash);
    }

    #[cfg(unix)]
    #[test]
    fn af_stat_05_open_flags_derive_nofollow_leaf_across_text_and_json() {
        use std::os::unix::fs::symlink;

        let proj = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let outside_target = outside.path().join("outside.txt");
        fs::write(&outside_target, "outside\n").unwrap();

        fs::create_dir_all(proj.path().join("inputs")).unwrap();
        fs::write(proj.path().join("inputs/declared.txt"), "declared\n").unwrap();
        symlink(&outside_target, proj.path().join("inputs/link-open.txt")).unwrap();
        symlink(&outside_target, proj.path().join("inputs/link-openat.txt")).unwrap();
        symlink(&outside_target, proj.path().join("inputs/link-openat2.txt")).unwrap();
        symlink(
            proj.path().join("inputs/declared.txt"),
            proj.path().join("inputs/link-to-declared.txt"),
        )
        .unwrap();

        fs::create_dir_all(proj.path().join("build/reports/rewind")).unwrap();
        fs::write(
            proj.path().join("build/reports/rewind/task-io-manifest.json"),
            r#"{
                "tasks": [{
                    "taskPath": ":app",
                    "inputFiles": ["inputs/declared.txt"]
                }]
            }"#,
        )
        .unwrap();

        let p = proj.path().display().to_string();
        let text_trace = format!(
            "\
10 open(\"{p}/inputs/link-open.txt\", O_PATH|O_NOFOLLOW) = 3
10 openat(AT_FDCWD, \"{p}/inputs/link-openat.txt\", O_RDONLY|O_PATH|O_NOFOLLOW) = 4
10 openat2(AT_FDCWD, \"{p}/inputs/link-openat2.txt\", {{flags=O_PATH|O_NOFOLLOW|O_CLOEXEC, resolve=0}}, 24) = 5
10 openat(AT_FDCWD, \"{p}/inputs/link-to-declared.txt\", O_PATH|O_NOFOLLOW) = 6
10 openat(AT_FDCWD, \"{p}/inputs/link-to-declared.txt\", O_PATH) = 7
"
        );
        let parsed = parse_build_syscall_trace(&text_trace);
        assert_eq!(parsed.len(), 5);
        assert!(parsed[0].nofollow_leaf);
        assert!(parsed[1].nofollow_leaf);
        assert!(parsed[2].nofollow_leaf);
        assert!(parsed[3].nofollow_leaf);
        assert!(!parsed[4].nofollow_leaf);

        let cfg = AuditBuildSyscallsConfig {
            project_dir: proj.path().to_path_buf(),
            tasks: vec![":app".to_string()],
            fingerprints_path: None,
            syscall_log: None,
            use_vm: false,
            criu_vm: None,
            gradle_args: Vec::new(),
        };
        let rep_text = audit_build_syscalls_from_trace(&cfg, &text_trace, "strace").unwrap();
        assert!(!rep_text.passed);
        let text_reads: Vec<&str> = rep_text
            .undeclared_reads
            .iter()
            .map(|f| f.path.as_str())
            .collect();
        assert_eq!(
            text_reads,
            vec![
                "inputs/link-open.txt",
                "inputs/link-openat.txt",
                "inputs/link-openat2.txt",
                "inputs/link-to-declared.txt",
            ]
        );

        let json_trace = serde_json::json!([
            { "op": "open", "path": format!("{p}/inputs/link-open.txt"), "flags": "O_PATH|O_NOFOLLOW" },
            { "op": "openat", "path": format!("{p}/inputs/link-openat.txt"), "flags": "O_RDONLY|O_PATH|O_NOFOLLOW" },
            { "op": "openat2", "path": format!("{p}/inputs/link-openat2.txt"), "flags": "O_PATH|O_NOFOLLOW" },
            { "op": "openat", "path": format!("{p}/inputs/link-to-declared.txt"), "flags": "O_PATH" }
        ])
        .to_string();
        let rep_json = audit_build_syscalls_from_trace(&cfg, &json_trace, "json").unwrap();
        assert!(!rep_json.passed);
        let json_reads: Vec<&str> = rep_json
            .undeclared_reads
            .iter()
            .map(|f| f.path.as_str())
            .collect();
        assert_eq!(
            json_reads,
            vec![
                "inputs/link-open.txt",
                "inputs/link-openat.txt",
                "inputs/link-openat2.txt",
            ]
        );
    }

    #[test]
    fn ag_stat_01_turbo_confirms_split_failures_unsplit_and_respects_budget() {
        let _env_lock = crate::runner::tests::lock_clear_no_cache();
        let proj = tempdir().unwrap();
        fs::write(proj.path().join("settings.gradle.kts"), "rootProject.name = \"ag01\"\n").unwrap();
        fs::write(proj.path().join("build.gradle.kts"), "// ok\n").unwrap();

        let turbo_cfg = SnapshotRunConfig {
            mode: SnapshotMode::Turbo,
            threshold_steps: Some(1),
            ..Default::default()
        };

        // Case 1: Uncached split prefix failure `[":a", ":b"]` MUST still be confirmed against full
        // unsplit order `[":a", ":b", ":c", ":d"]` under Turbo (spurious split fail -> real unsplit pass).
        let cache_dir1 = tempdir().unwrap();
        let mut cache1 = BuildPrefixSnapshotCache::new(cache_dir1.path().to_path_buf());
        let mut stats1 = BuildSnapshotStats::default();
        let full_order1 = vec![
            ":a".to_string(),
            ":b".to_string(),
            ":c".to_string(),
            ":d".to_string(),
        ];
        let mut calls1 = Vec::new();
        let eval1 = evaluate_task_order_with_snapshot_cache(
            &mut cache1,
            &mut stats1,
            &AcceleratedEvalRequest {
                project_dir: proj.path(),
                tasks: &full_order1,
                gradle_args: &[],
                output_files: &[],
                order: &full_order1,
                snapshot: &turbo_cfg,
            },
            |tasks, clean| {
                calls1.push((tasks.to_vec(), clean));
                let is_prefix_only = tasks.len() == 2 && tasks == [":a", ":b"];
                Ok(TaskOrderEval {
                    passed: !is_prefix_only,
                    output_hashes: BTreeMap::new(),
                    excerpt: if is_prefix_only {
                        "Execution failed for task ':b': split-only failure".to_string()
                    } else {
                        String::new()
                    },
                })
            },
        )
        .unwrap();
        assert!(
            eval1.passed,
            "Turbo must confirm uncached split prefix failure unsplit and observe real pass"
        );
        assert_eq!(
            calls1,
            vec![
                (vec![":a".into(), ":b".into()], true),
                (full_order1.clone(), true),
            ]
        );

        // Case 2: Uncached split suffix failure AND cache-hit suffix failure MUST both be confirmed
        // against the full unsplit order under Turbo.
        let cache_dir2 = tempdir().unwrap();
        let mut cache2 = BuildPrefixSnapshotCache::new(cache_dir2.path().to_path_buf());
        let mut stats2 = BuildSnapshotStats::default();
        let seed_order = vec![
            ":prep".to_string(),
            ":mid".to_string(),
            ":ok1".to_string(),
            ":ok2".to_string(),
        ];
        let mut calls2 = Vec::new();
        let eval_uncached_suffix_fail = evaluate_task_order_with_snapshot_cache(
            &mut cache2,
            &mut stats2,
            &AcceleratedEvalRequest {
                project_dir: proj.path(),
                tasks: &seed_order,
                gradle_args: &[],
                output_files: &[],
                order: &seed_order,
                snapshot: &turbo_cfg,
            },
            |tasks, clean| {
                calls2.push((tasks.to_vec(), clean));
                let split_suffix_only = !clean;
                Ok(TaskOrderEval {
                    passed: !split_suffix_only,
                    output_hashes: BTreeMap::new(),
                    excerpt: if split_suffix_only {
                        "Execution failed for task ':ok2': lost invocation-local state".to_string()
                    } else {
                        String::new()
                    },
                })
            },
        )
        .unwrap();
        assert!(
            eval_uncached_suffix_fail.passed,
            "Turbo must confirm uncached split suffix failure unsplit"
        );
        assert_eq!(
            calls2,
            vec![
                (vec![":prep".into(), ":mid".into()], true),
                (vec![":ok1".into(), ":ok2".into()], false),
                (seed_order.clone(), true),
            ]
        );

        // Now reuse the cached `[":prep", ":mid"]` prefix on a different order whose suffix fails
        // in split mode only; Turbo must confirm unsplit and accept the unsplit pass.
        let hit_order = vec![
            ":prep".to_string(),
            ":mid".to_string(),
            ":ok2".to_string(),
            ":ok1".to_string(),
        ];
        calls2.clear();
        let eval_cache_hit_suffix_fail = evaluate_task_order_with_snapshot_cache(
            &mut cache2,
            &mut stats2,
            &AcceleratedEvalRequest {
                project_dir: proj.path(),
                tasks: &hit_order,
                gradle_args: &[],
                output_files: &[],
                order: &hit_order,
                snapshot: &turbo_cfg,
            },
            |tasks, clean| {
                calls2.push((tasks.to_vec(), clean));
                let split_suffix_only = !clean;
                Ok(TaskOrderEval {
                    passed: !split_suffix_only,
                    output_hashes: BTreeMap::new(),
                    excerpt: if split_suffix_only {
                        "Execution failed for task ':ok1': lost invocation-local state".to_string()
                    } else {
                        String::new()
                    },
                })
            },
        )
        .unwrap();
        assert!(
            eval_cache_hit_suffix_fail.passed,
            "Turbo must confirm cache-hit suffix failure unsplit"
        );
        assert_eq!(
            calls2,
            vec![
                (vec![":ok2".into(), ":ok1".into()], false),
                (hit_order.clone(), true),
            ]
        );

        // Case 3: Genuine failure occurring only unsplit (`split` fails differently or passes):
        // confirmation returns the genuine unsplit failure, never stale split status.
        let mut calls3 = Vec::new();
        let eval_real_fail = evaluate_task_order_with_snapshot_cache(
            &mut cache2,
            &mut stats2,
            &AcceleratedEvalRequest {
                project_dir: proj.path(),
                tasks: &hit_order,
                gradle_args: &[],
                output_files: &[],
                order: &hit_order,
                snapshot: &turbo_cfg,
            },
            |tasks, clean| {
                calls3.push((tasks.to_vec(), clean));
                Ok(TaskOrderEval {
                    passed: false,
                    output_hashes: BTreeMap::new(),
                    excerpt: if !clean {
                        "split-suffix-error".to_string()
                    } else {
                        "unsplit-real-error".to_string()
                    },
                })
            },
        )
        .unwrap();
        assert!(!eval_real_fail.passed);
        assert_eq!(eval_real_fail.excerpt, "unsplit-real-error");

        // Case 4: Budget constraints under Turbo:
        // - Budget = 1 on cache-hit skips split+confirm (`min_cache_hit_suffix_budget = 2`) and runs full unsplit once.
        // - Budget = 2 on uncached split skips split+confirm (`min_split_budget = 3`) and runs full unsplit once.
        let mut rem_cache_1 = 1usize;
        calls3.clear();
        let res_b1 = evaluate_task_order_with_snapshot_cache_budgeted(
            &mut cache2,
            &mut stats2,
            &AcceleratedEvalRequest {
                project_dir: proj.path(),
                tasks: &hit_order,
                gradle_args: &[],
                output_files: &[],
                order: &hit_order,
                snapshot: &turbo_cfg,
            },
            &mut rem_cache_1,
            |tasks, clean| {
                calls3.push((tasks.to_vec(), clean));
                Ok(TaskOrderEval {
                    passed: clean,
                    output_hashes: BTreeMap::new(),
                    excerpt: String::new(),
                })
            },
        )
        .unwrap()
        .expect("budget=1 on cache-hit runs unsplit directly instead of unconfirmed suffix");
        assert!(res_b1.passed);
        assert_eq!(rem_cache_1, 0);
        assert_eq!(calls3, vec![(hit_order.clone(), true)]);

        let uncached_order2 = vec![
            ":x1".to_string(),
            ":x2".to_string(),
            ":x3".to_string(),
            ":x4".to_string(),
        ];
        let mut rem_uncached_2 = 2usize;
        calls3.clear();
        let res_b2 = evaluate_task_order_with_snapshot_cache_budgeted(
            &mut cache2,
            &mut stats2,
            &AcceleratedEvalRequest {
                project_dir: proj.path(),
                tasks: &uncached_order2,
                gradle_args: &[],
                output_files: &[],
                order: &uncached_order2,
                snapshot: &turbo_cfg,
            },
            &mut rem_uncached_2,
            |tasks, clean| {
                calls3.push((tasks.to_vec(), clean));
                Ok(TaskOrderEval {
                    passed: clean && tasks.len() == 4,
                    output_hashes: BTreeMap::new(),
                    excerpt: String::new(),
                })
            },
        )
        .unwrap()
        .expect("budget=2 on uncached split runs unsplit directly instead of unconfirmed split");
        assert!(res_b2.passed);
        assert_eq!(rem_uncached_2, 1);
        assert_eq!(calls3, vec![(uncached_order2, true)]);

        // Budget = 0 must return `Ok(None)` (inconclusive/budget exhausted).
        let mut rem_zero = 0usize;
        let res_b0 = evaluate_task_order_with_snapshot_cache_budgeted(
            &mut cache2,
            &mut stats2,
            &AcceleratedEvalRequest {
                project_dir: proj.path(),
                tasks: &hit_order,
                gradle_args: &[],
                output_files: &[],
                order: &hit_order,
                snapshot: &turbo_cfg,
            },
            &mut rem_zero,
            |_, _| -> Result<TaskOrderEval> { unreachable!("budget 0 must not invoke runner") },
        )
        .unwrap();
        assert!(res_b0.is_none());
    }

    #[test]
    fn ag_stat_02_root_build_absent_present_excluded_states() {
        let _env_lock = crate::runner::tests::lock_clear_no_cache();
        let proj = tempdir().unwrap();
        fs::write(proj.path().join("settings.gradle.kts"), "rootProject.name = \"ag02\"\n").unwrap();
        fs::write(proj.path().join("build.gradle.kts"), "// ok\n").unwrap();

        let cache_dir = tempdir().unwrap();
        let mut cache = BuildPrefixSnapshotCache::new(cache_dir.path().to_path_buf());
        let build_dir = proj.path().join("build");
        assert!(!build_dir.exists());

        // 1. Capture when root `build/` is absent: must record Absent and NOT create `slot/build`,
        //    and restoring must remove any stale `build/` created after capture instead of leaving an
        //    empty `build/` dir behind.
        let prefix_absent = vec![":help".to_string()];
        let out_files = vec!["build".to_string()];
        let ctx_absent = SnapshotCacheContext::from_manual_capture(&build_dir);
        let snap_absent = cache
            .capture_prefix_snapshot_with_context(
                &prefix_absent,
                &build_dir,
                None,
                &out_files,
                ctx_absent,
                Some(TaskOrderEval {
                    passed: true,
                    output_hashes: BTreeMap::new(),
                    excerpt: String::new(),
                }),
            )
            .unwrap();
        assert_eq!(snap_absent.root_build_state, RootBuildSnapshotState::Absent);
        assert!(
            !snap_absent.build_snapshot_dir.exists(),
            "absent root build dir must not create an empty snapshot dir"
        );

        // Create a stale `build/` directory, then restore `snap_absent`: stale `build/` must be removed.
        fs::create_dir_all(build_dir.join("stale")).unwrap();
        fs::write(build_dir.join("stale/file.txt"), "stale").unwrap();
        cache.restore_prefix_snapshot(&snap_absent, proj.path()).unwrap();
        assert!(
            !build_dir.exists(),
            "restoring Absent snapshot must remove stale build/ and not materialize an empty dir"
        );

        // Exact cache-hit lookup on `evaluate_task_order_with_snapshot_cache` with `output_files = ["build"]`
        // must report `"missing"` instead of `"sha256-tree:..."`.
        let mut stats = BuildSnapshotStats::default();
        let criu_cfg = SnapshotRunConfig {
            mode: SnapshotMode::Criu,
            threshold_steps: Some(1),
            ..Default::default()
        };
        let cache_hit_eval = evaluate_task_order_with_snapshot_cache(
            &mut cache,
            &mut stats,
            &AcceleratedEvalRequest {
                project_dir: proj.path(),
                tasks: &prefix_absent,
                gradle_args: &[],
                output_files: &out_files,
                order: &prefix_absent,
                snapshot: &criu_cfg,
            },
            |_, _| -> Result<TaskOrderEval> {
                unreachable!("exact prefix hit with cached_eval should reuse cached result")
            },
        )
        .unwrap();
        assert!(cache_hit_eval.passed);
        assert_eq!(
            cache_hit_eval.output_hashes.get("build").map(String::as_str),
            Some("missing")
        );
        assert!(!build_dir.exists());

        // Preflight safety: if `build` is replaced by a regular file (or symlink on Unix), restoring
        // Absent must fail validation without deleting it.
        fs::write(&build_dir, "not a directory").unwrap();
        let non_dir_err = cache.restore_prefix_snapshot(&snap_absent, proj.path());
        assert!(
            non_dir_err.is_err(),
            "restoring Absent over non-dir root build must fail preflight"
        );
        assert!(build_dir.is_file());
        fs::remove_file(&build_dir).unwrap();

        // 2. Capture when root `build/` IS an empty existing directory: must record Present and
        //    re-materialize the empty directory on restore even after deletion.
        fs::create_dir_all(&build_dir).unwrap();
        let snap_present = cache
            .capture_prefix_snapshot(&[":emptyBuild".to_string()], &build_dir, None)
            .unwrap();
        assert_eq!(snap_present.root_build_state, RootBuildSnapshotState::Present);
        assert!(snap_present.build_snapshot_dir.is_dir());
        fs::remove_dir_all(&build_dir).unwrap();
        cache.restore_prefix_snapshot(&snap_present, proj.path()).unwrap();
        assert!(
            build_dir.is_dir(),
            "Present empty build/ must materialize on restore"
        );

        // 3. Capture when root `build/` is protected/excluded (contains nested `settings.gradle`):
        //    must record Excluded, leave protected directory untouched on restore.
        fs::write(build_dir.join("settings.gradle"), "// protected nested project\n").unwrap();
        let snap_excluded = cache
            .capture_prefix_snapshot(&[":protectedBuild".to_string()], &build_dir, None)
            .unwrap();
        assert_eq!(snap_excluded.root_build_state, RootBuildSnapshotState::Excluded);
        assert!(!snap_excluded.build_snapshot_dir.exists());
        cache.restore_prefix_snapshot(&snap_excluded, proj.path()).unwrap();
        assert!(build_dir.join("settings.gradle").is_file());
    }

    #[test]
    fn ah_stat_03_missing_or_wrong_type_snapshot_component_fails_preflight_and_invalidates_exact_hit() {
        let proj = tempdir().unwrap();
        fs::write(proj.path().join("settings.gradle.kts"), "rootProject.name = \"ah03\"\n").unwrap();
        fs::write(proj.path().join("build.gradle.kts"), "// root\n").unwrap();
        fs::create_dir_all(proj.path().join("subprojects/app")).unwrap();
        fs::write(proj.path().join("subprojects/app/build.gradle.kts"), "// app\n").unwrap();

        let cache_dir = tempdir().unwrap();
        let mut cache = BuildPrefixSnapshotCache::new(cache_dir.path().to_path_buf());
        let build_dir = proj.path().join("build");
        let gradle_dir = proj.path().join(".gradle");
        let sub_build = proj.path().join("subprojects/app/build");

        // Capture a full snapshot with root `build/`, `.gradle/`, and `subprojects/app/build/`.
        fs::create_dir_all(&build_dir).unwrap();
        fs::write(build_dir.join("root.txt"), "clean-root").unwrap();
        fs::create_dir_all(&gradle_dir).unwrap();
        fs::write(gradle_dir.join("state.bin"), "clean-gradle").unwrap();
        fs::create_dir_all(&sub_build).unwrap();
        fs::write(sub_build.join("out.txt"), "clean-sub").unwrap();

        let order = vec![":app:assemble".to_string()];
        let out_files = vec!["subprojects/app/build/out.txt".to_string()];
        let criu_cfg = SnapshotRunConfig {
            mode: SnapshotMode::Criu,
            threshold_steps: Some(1),
            ..Default::default()
        };
        let req = AcceleratedEvalRequest {
            project_dir: proj.path(),
            tasks: &order,
            gradle_args: &[],
            output_files: &out_files,
            order: &order,
            snapshot: &criu_cfg,
        };
        let req_ctx = SnapshotCacheContext::from_request(&req).unwrap();
        let snap = cache
            .capture_prefix_snapshot_with_context(
                &order,
                &build_dir,
                Some(&gradle_dir),
                &out_files,
                req_ctx,
                Some(TaskOrderEval {
                    passed: true,
                    output_hashes: BTreeMap::from([(
                        "subprojects/app/build/out.txt".to_string(),
                        "sha256:clean".to_string(),
                    )]),
                    excerpt: String::new(),
                }),
            )
            .unwrap();

        // 1. Corrupt working tree with stale outputs, and delete the captured subproject snapshot dir.
        fs::write(build_dir.join("root.txt"), "stale-root").unwrap();
        fs::write(gradle_dir.join("state.bin"), "stale-gradle").unwrap();
        fs::write(sub_build.join("out.txt"), "stale-sub").unwrap();
        let sub_snap_dir = snap
            .subproject_build_snapshots
            .get("subprojects/app/build")
            .expect("subproject snapshot captured")
            .clone();
        fs::remove_dir_all(&sub_snap_dir).unwrap();

        // Direct restore_prefix_snapshot must fail preflight BEFORE touching working-tree files.
        let restore_err = cache.restore_prefix_snapshot(&snap, proj.path()).unwrap_err();
        assert!(
            format!("{restore_err:#}").contains("subprojects/app/build"),
            "unexpected restore error: {restore_err:#}"
        );
        assert_eq!(fs::read_to_string(build_dir.join("root.txt")).unwrap(), "stale-root");
        assert_eq!(fs::read_to_string(gradle_dir.join("state.bin")).unwrap(), "stale-gradle");
        assert_eq!(fs::read_to_string(sub_build.join("out.txt")).unwrap(), "stale-sub");

        // Exact-hit evaluation must invalidate the broken cache entry and fall back to cold eval.
        let mut stats = BuildSnapshotStats::default();
        let mut cold_runs = 0usize;
        let eval = evaluate_task_order_with_snapshot_cache(
            &mut cache,
            &mut stats,
            &req,
            |tasks, reset_clean| {
                cold_runs += 1;
                assert!(reset_clean, "broken snapshot entry must fall back to clean cold eval");
                assert_eq!(tasks, order.as_slice());
                fs::write(sub_build.join("out.txt"), "rebuilt-clean-sub")?;
                Ok(TaskOrderEval {
                    passed: true,
                    output_hashes: hash_output_files(proj.path(), &out_files)?,
                    excerpt: String::new(),
                })
            },
        )
        .unwrap();
        assert!(eval.passed);
        assert_eq!(cold_runs, 1);
        assert_eq!(stats.prefix_hits, 0);
        assert_eq!(stats.full_runs, 1);
        assert!(
            cache.longest_prefix_match(&order, 1).is_none(),
            "broken cache entry must be invalidated from cache"
        );

        // 2. Replacing `.gradle` snapshot dir with a regular file must also fail preflight
        //    before mutating working tree and invalidate any cache entry referencing it.
        fs::write(build_dir.join("root.txt"), "clean-root-2").unwrap();
        fs::write(sub_build.join("out.txt"), "clean-sub-2").unwrap();
        let snap2 = cache
            .capture_prefix_snapshot_with_context(
                &order,
                &build_dir,
                Some(&gradle_dir),
                &out_files,
                SnapshotCacheContext::from_request(&req).unwrap(),
                Some(TaskOrderEval {
                    passed: true,
                    output_hashes: BTreeMap::new(),
                    excerpt: String::new(),
                }),
            )
            .unwrap();
        let gradle_snap_path = snap2.gradle_snapshot_dir.clone().unwrap();
        fs::remove_dir_all(&gradle_snap_path).unwrap();
        fs::write(&gradle_snap_path, "not-a-dir").unwrap();
        fs::write(build_dir.join("root.txt"), "stale-root-2").unwrap();
        fs::write(gradle_dir.join("state.bin"), "stale-gradle-2").unwrap();

        let gradle_err = cache.restore_prefix_snapshot(&snap2, proj.path()).unwrap_err();
        assert!(
            format!("{gradle_err:#}").contains(".gradle")
                && format!("{gradle_err:#}").contains("unexpected type"),
            "unexpected error: {gradle_err:#}"
        );
        assert_eq!(fs::read_to_string(build_dir.join("root.txt")).unwrap(), "stale-root-2");

        let mut stats2 = BuildSnapshotStats::default();
        let mut cold_runs2 = 0usize;
        let _ = evaluate_task_order_with_snapshot_cache(
            &mut cache,
            &mut stats2,
            &req,
            |_, reset_clean| {
                cold_runs2 += 1;
                assert!(reset_clean);
                Ok(TaskOrderEval {
                    passed: true,
                    output_hashes: BTreeMap::new(),
                    excerpt: String::new(),
                })
            },
        )
        .unwrap();
        assert_eq!(cold_runs2, 1);
        assert_eq!(stats2.prefix_hits, 0);
    }
}
