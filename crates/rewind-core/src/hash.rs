use crate::schema::{
    PerturbationConfig, RuntimeKind, DEFAULT_LOCALE, DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS,
};
use anyhow::{Context, Result};
use rayon::prelude::*;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime};

/// Prefix applied to `inputs_hash` when an input tree contains an unresolvable/cyclic symlink
/// or unexpanded classpath wildcard whose contents cannot be safely cached.
pub const UNCACHEABLE_INPUTS_HASH_PREFIX: &str = "uncacheable:";

/// Returns `true` when `inputs_hash` came from incomplete/uncacheable input discovery.
pub fn is_uncacheable_inputs_hash(inputs_hash: &str) -> bool {
    inputs_hash.starts_with(UNCACHEABLE_INPUTS_HASH_PREFIX)
}

const MAX_SYMLINK_DIR_HOPS: usize = 256;
pub const MAX_PYTHON_PROJECT_DATA_FILES: usize = 8192;
pub const MAX_PYTHON_PROJECT_DATA_BYTES: u64 = 128 * 1024 * 1024;

const PYTHON_EXCLUDED_DIRS: &[&str] = &[
    ".venv",
    "venv",
    ".tox",
    ".nox",
    ".rewind",
    ".rewind-rt",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".hypothesis",
    ".git",
    ".hg",
    ".svn",
    "node_modules",
];

const MAX_TARGET_PY_SCAN_DEPTH: usize = 16;
const MAX_TARGET_PY_SCAN_ENTRIES: usize = 4096;

fn is_pycache_dir_name(name: &OsStr) -> bool {
    name == OsStr::new("__pycache__")
}

fn is_in_pycache_dir(path: &Path) -> bool {
    path.parent()
        .and_then(|p| p.file_name())
        .is_some_and(|n| n == OsStr::new("__pycache__"))
}

fn is_pycache_bytecode_ext(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("pyc") || ext.eq_ignore_ascii_case("pyo"))
}

fn is_python_source_bytecode_or_native_ext(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            ext.eq_ignore_ascii_case("py")
                || ext.eq_ignore_ascii_case("pyc")
                || ext.eq_ignore_ascii_case("so")
                || ext.eq_ignore_ascii_case("pyd")
                || ext.eq_ignore_ascii_case("dylib")
                || ext.eq_ignore_ascii_case("dll")
        })
}

fn target_contains_python_files_bounded(
    immediate_subdirs: Vec<PathBuf>,
    root_canon: Option<PathBuf>,
) -> bool {
    if immediate_subdirs.is_empty() {
        return false;
    }
    let mut visited_dirs: HashSet<PathBuf> = HashSet::new();
    if let Some(canon) = root_canon {
        visited_dirs.insert(canon);
    }
    let mut queue: VecDeque<(PathBuf, usize)> = VecDeque::new();
    for sub in immediate_subdirs {
        match fs::canonicalize(&sub) {
            Ok(canon) => {
                if visited_dirs.insert(canon) {
                    queue.push_back((sub, 1));
                }
            }
            // Conservatively treat unresolvable subdirectories as inconclusive.
            Err(_) => return true,
        }
    }
    let mut scanned_entries = 0usize;
    while let Some((cur, depth)) = queue.pop_front() {
        let Ok(rd) = fs::read_dir(&cur) else {
            // Conservatively avoid skipping when a subdirectory cannot be inspected.
            return true;
        };
        for item in rd {
            let Ok(entry) = item else {
                return true;
            };
            scanned_entries += 1;
            if scanned_entries > MAX_TARGET_PY_SCAN_ENTRIES {
                return true;
            }
            let p = entry.path();
            if p.is_file() {
                if is_python_source_bytecode_or_native_ext(&p) {
                    return true;
                }
            } else if p.is_dir() {
                if depth >= MAX_TARGET_PY_SCAN_DEPTH {
                    return true;
                }
                match fs::canonicalize(&p) {
                    Ok(canon) => {
                        if visited_dirs.insert(canon) {
                            queue.push_back((p, depth + 1));
                        }
                    }
                    Err(_) => return true,
                }
            }
        }
    }
    false
}

/// Returns `true` only when `dir` is a Cargo/Rust `target` build directory (has Cargo build
/// markers `CACHEDIR.TAG`, `debug`, `release`, `.rustc_info.json`, or `.cargo-lock` and contains
/// no `.py`/`.pyc`/native Python extension files in immediate or nested subdirectories).
pub fn should_skip_python_target_dir(dir: &Path) -> bool {
    if dir.file_name() != Some(OsStr::new("target")) {
        return false;
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return false;
    };
    let mut has_cargo_marker = false;
    let mut immediate_subdirs = Vec::new();
    for item in rd {
        let Ok(entry) = item else {
            return false;
        };
        let p = entry.path();
        let name = entry.file_name();
        if name == OsStr::new("CACHEDIR.TAG") && p.is_file() {
            has_cargo_marker = true;
        } else if (name == OsStr::new("debug") || name == OsStr::new("release")) && p.is_dir() {
            has_cargo_marker = true;
            immediate_subdirs.push(p);
        } else if (name == OsStr::new(".rustc_info.json") || name == OsStr::new(".cargo-lock"))
            && p.is_file()
        {
            has_cargo_marker = true;
        } else if p.is_file() && is_python_source_bytecode_or_native_ext(&p) {
            return false;
        } else if p.is_dir() {
            immediate_subdirs.push(p);
        }
    }
    has_cargo_marker
        && !target_contains_python_files_bounded(immediate_subdirs, fs::canonicalize(dir).ok())
}

fn hash_open_file_sha256(file: File) -> Result<[u8; 32]> {
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().into())
}

pub fn hash_file_sha256(path: &Path) -> Result<[u8; 32]> {
    let file =
        File::open(path).with_context(|| format!("failed to open {} for hashing", path.display()))?;
    hash_open_file_sha256(file)
}

pub fn hash_file_sha256_and_exec_bits(path: &Path) -> Result<([u8; 32], u32)> {
    let file =
        File::open(path).with_context(|| format!("failed to open {} for hashing", path.display()))?;
    #[cfg(unix)]
    let exec_bits = {
        use std::os::unix::fs::PermissionsExt;
        file.metadata()
            .with_context(|| format!("failed to stat {} for hashing", path.display()))?
            .permissions()
            .mode()
            & 0o111
    };
    #[cfg(not(unix))]
    let exec_bits = 0u32;
    let digest = hash_open_file_sha256(file)?;
    Ok((digest, exec_bits))
}

enum HashedManifestEntry {
    File([u8; 32], u32),
    Unreadable,
}

#[cfg(test)]
fn hash_python_manifest_files(
    entries: Vec<(String, PathBuf)>,
) -> Result<Vec<(String, [u8; 32], u32)>> {
    entries
        .into_par_iter()
        .map(|(rel, path)| {
            let (digest, exec_bits) = hash_file_sha256_and_exec_bits(&path)?;
            Ok((rel, digest, exec_bits))
        })
        .collect()
}

fn hash_python_manifest_files_or_unreadable(
    entries: Vec<(String, PathBuf)>,
) -> (Vec<(String, HashedManifestEntry)>, bool) {
    let results: Vec<(String, HashedManifestEntry)> = entries
        .into_par_iter()
        .map(|(rel, path)| match hash_file_sha256_and_exec_bits(&path) {
            Ok((digest, exec_bits)) => (rel, HashedManifestEntry::File(digest, exec_bits)),
            Err(_) => (rel, HashedManifestEntry::Unreadable),
        })
        .collect();
    let any_unreadable = results
        .iter()
        .any(|(_, entry)| matches!(entry, HashedManifestEntry::Unreadable));
    (results, any_unreadable)
}

pub fn hash_file_sha256_hex(path: &Path) -> Result<String> {
    Ok(hex::encode(hash_file_sha256(path)?))
}

fn encode_os_str_bytes_lossless(bytes: &[u8], escape_slash: bool) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        let should_escape =
            b == b'%' || b == b'\0' || (escape_slash && b == b'/') || b < 0x20 || b >= 0x7f;
        if should_escape {
            let _ = write!(out, "%{b:02x}");
        } else {
            out.push(b as char);
        }
    }
    out
}

fn encode_path_component_lossless(s: &OsStr) -> String {
    encode_os_str_bytes_lossless(s.as_encoded_bytes(), true)
}

pub fn encode_path_lossless(path: &Path) -> String {
    encode_os_str_bytes_lossless(path.as_os_str().as_encoded_bytes(), false)
}

pub fn to_posix_relative(root: &Path, path: &Path) -> String {
    let rel = path.strip_prefix(root).unwrap_or(path);
    rel.components()
        .map(|c| encode_path_component_lossless(c.as_os_str()))
        .collect::<Vec<_>>()
        .join("/")
}

fn feed_common_header(
    hasher: &mut Sha256,
    runtime: RuntimeKind,
    runtime_version: &str,
    target: &str,
    max_steps: u64,
    timeout_virtual_ns: u64,
    virtual_cpus: u32,
    timezone: &str,
    locale: &str,
) {
    hasher.update(b"rewind-inputs-v1\0");
    hasher.update(runtime.to_string().as_bytes());
    hasher.update(b"\0");
    hasher.update(runtime_version.as_bytes());
    hasher.update(b"\0");
    hasher.update(target.as_bytes());
    hasher.update(b"\0");
    hasher.update(max_steps.to_le_bytes());
    hasher.update(b"\0");
    hasher.update(timeout_virtual_ns.to_le_bytes());
    hasher.update(b"\0");
    hasher.update(b"host\0");
    hasher.update(virtual_cpus.to_le_bytes());
    hasher.update(b"\0");
    hasher.update(timezone.as_bytes());
    hasher.update(b"\0");
    hasher.update(locale.as_bytes());
    hasher.update(b"\0");
}

/// Feed non-default perturbation settings into the inputs hash stream.
/// Feeds nothing when `perturbations.is_default()` is true so legacy `inputsHash` is preserved.
pub fn feed_perturbations(hasher: &mut Sha256, perturbations: &PerturbationConfig) {
    if perturbations.is_default() {
        return;
    }
    hasher.update(b"perturbations-v1\0");
    hasher.update([u8::from(perturbations.clock_chaos)]);
    hasher.update(b"\0");
    match perturbations.clock_epoch {
        Some(epoch) => {
            hasher.update(b"1:");
            hasher.update(epoch.as_str().as_bytes());
        }
        None => hasher.update(b"0"),
    }
    hasher.update(b"\0");
    hasher.update([u8::from(perturbations.listdir_shuffle)]);
    hasher.update(b"\0");
    hasher.update([u8::from(perturbations.hermetic_fs)]);
    hasher.update(b"\0");
    hasher.update([u8::from(perturbations.fail_on_unhermetic_fs)]);
    hasher.update(b"\0");
    hasher.update([u8::from(perturbations.scrub_env)]);
    hasher.update(b"\0");
    hasher.update([u8::from(perturbations.gc_chaos)]);
    hasher.update(b"\0");
    match perturbations.test_order_seed {
        Some(seed) => {
            hasher.update(b"1:");
            hasher.update(seed.to_le_bytes());
        }
        None => hasher.update(b"0"),
    }
    hasher.update(b"\0");
    hasher.update([u8::from(perturbations.check_state_leak)]);
    hasher.update(b"\0");
    hasher.update([u8::from(perturbations.detect_subprocess)]);
    hasher.update(b"\0");
    if perturbations.detect_lock_cycles
        || perturbations.detect_races
        || perturbations.check_resource_leaks
        || perturbations.cancel_chaos
        || perturbations.seed_entropy
    {
        hasher.update(b"perturbations-v2\0");
        hasher.update([u8::from(perturbations.detect_lock_cycles)]);
        hasher.update(b"\0");
        hasher.update([u8::from(perturbations.detect_races)]);
        hasher.update(b"\0");
        hasher.update([u8::from(perturbations.check_resource_leaks)]);
        hasher.update(b"\0");
        hasher.update([u8::from(perturbations.cancel_chaos)]);
        hasher.update(b"\0");
        hasher.update([u8::from(perturbations.seed_entropy)]);
        hasher.update(b"\0");
    }
    if perturbations.spurious_wakeups
        || perturbations.stale_reads
        || perturbations.timeout_chaos
        || perturbations.interrupt_chaos
    {
        hasher.update(b"perturbations-v3\0");
        hasher.update([u8::from(perturbations.spurious_wakeups)]);
        hasher.update(b"\0");
        hasher.update([u8::from(perturbations.stale_reads)]);
        hasher.update(b"\0");
        hasher.update([u8::from(perturbations.timeout_chaos)]);
        hasher.update(b"\0");
        hasher.update([u8::from(perturbations.interrupt_chaos)]);
        hasher.update(b"\0");
    }
    if perturbations.collection_shuffle
        || perturbations.check_static_mutation
        || perturbations.detect_port_leaks
        || perturbations.detect_check_then_act
        || perturbations.detect_fragile_asserts
        || perturbations.shuffle_classpath
    {
        hasher.update(b"perturbations-v4\0");
        hasher.update([u8::from(perturbations.collection_shuffle)]);
        hasher.update(b"\0");
        hasher.update([u8::from(perturbations.check_static_mutation)]);
        hasher.update(b"\0");
        hasher.update([u8::from(perturbations.detect_port_leaks)]);
        hasher.update(b"\0");
        hasher.update([u8::from(perturbations.detect_check_then_act)]);
        hasher.update(b"\0");
        hasher.update([u8::from(perturbations.detect_fragile_asserts)]);
        hasher.update(b"\0");
        hasher.update([u8::from(perturbations.shuffle_classpath)]);
        hasher.update(b"\0");
    }
    if perturbations.step_cost_ns.is_some()
        || perturbations.sleep_jitter_pct.is_some()
        || perturbations.fail_on_unmanaged
    {
        hasher.update(b"perturbations-v5\0");
        match perturbations.step_cost_ns {
            Some(cost) => {
                hasher.update(b"1:");
                hasher.update(cost.to_le_bytes());
            }
            None => hasher.update(b"0"),
        }
        hasher.update(b"\0");
        match perturbations.sleep_jitter_pct {
            Some(pct) => {
                hasher.update(b"1:");
                hasher.update(pct.to_le_bytes());
            }
            None => hasher.update(b"0"),
        }
        hasher.update(b"\0");
        hasher.update([u8::from(perturbations.fail_on_unmanaged)]);
        hasher.update(b"\0");
    }
    if perturbations.unmanaged_policy.is_some()
        || perturbations.executor_descriptors.is_some()
        || perturbations.queue_delay_max_ms.is_some()
        || !perturbations.fault_specs.is_empty()
    {
        hasher.update(b"perturbations-v6\0");
        match perturbations.unmanaged_policy {
            Some(policy) => {
                let bytes = policy.as_str().as_bytes();
                hasher.update(b"1:");
                hasher.update((bytes.len() as u64).to_le_bytes());
                hasher.update(bytes);
            }
            None => hasher.update(b"0"),
        }
        hasher.update(b"\0");
        match perturbations.executor_descriptors.as_deref() {
            Some(path) => {
                let bytes = path.as_bytes();
                hasher.update(b"1:");
                hasher.update((bytes.len() as u64).to_le_bytes());
                hasher.update(bytes);
            }
            None => hasher.update(b"0"),
        }
        hasher.update(b"\0");
        match perturbations.queue_delay_max_ms {
            Some(max_ms) => {
                hasher.update(b"1:");
                hasher.update(max_ms.to_le_bytes());
            }
            None => hasher.update(b"0"),
        }
        hasher.update(b"\0");
        hasher.update((perturbations.fault_specs.len() as u64).to_le_bytes());
        hasher.update(b"\0");
        for rule in &perturbations.fault_specs {
            let canonical = serde_json::to_vec(rule).unwrap_or_default();
            hasher.update((canonical.len() as u64).to_le_bytes());
            hasher.update(&canonical);
            hasher.update(b"\0");
        }
    }
    if perturbations.sql_row_shuffle
        || perturbations.detect_fs_case_mismatch
        || perturbations.check_obstruction_freedom
        || perturbations.tz_chaos
        || perturbations.locale_chaos
        || perturbations.fs_chaos
        || perturbations.dns_chaos
        || perturbations.net_record
        || perturbations.net_replay
        || perturbations.propagate_children
    {
        hasher.update(b"perturbations-v7\0");
        for flag in [
            perturbations.sql_row_shuffle,
            perturbations.detect_fs_case_mismatch,
            perturbations.check_obstruction_freedom,
            perturbations.tz_chaos,
            perturbations.locale_chaos,
            perturbations.fs_chaos,
            perturbations.dns_chaos,
            perturbations.net_record,
            perturbations.net_replay,
            perturbations.propagate_children,
        ] {
            hasher.update([u8::from(flag)]);
            hasher.update(b"\0");
        }
    }
    if perturbations.sleep_scale_factor.is_some() || perturbations.sleep_scale_site.is_some() {
        hasher.update(b"perturbations-v8\0");
        for value in [
            perturbations.sleep_scale_factor.as_deref(),
            perturbations.sleep_scale_site.as_deref(),
        ] {
            match value {
                Some(v) => {
                    hasher.update(b"1:");
                    hasher.update((v.len() as u64).to_le_bytes());
                    hasher.update(v.as_bytes());
                }
                None => hasher.update(b"0"),
            }
            hasher.update(b"\0");
        }
    }
}

fn feed_executor_descriptors_file(
    hasher: &mut Sha256,
    perturbations: &PerturbationConfig,
) -> Result<()> {
    if let Some(path_str) = perturbations.executor_descriptors.as_deref() {
        let path = Path::new(path_str);
        if path.is_file() {
            let digest = hash_file_sha256(path)?;
            hasher.update(b"executor-descriptors-file\0");
            hasher.update(digest);
            hasher.update(b"\0");
        }
    }
    Ok(())
}

fn is_excluded_py_name(name: &OsStr) -> bool {
    name.to_str()
        .is_some_and(|s| PYTHON_EXCLUDED_DIRS.contains(&s))
}

pub fn is_excluded_python_dir_name(name: &OsStr) -> bool {
    is_excluded_py_name(name)
}

/// Returns `true` when `entry_canon` equals `root_canon` or lies beneath `root_canon` without
/// traversing any directory skipped by Python project/workspace walkers (such as `.tox`, `.venv`,
/// `node_modules`, or Cargo `target/`).
pub fn is_covered_by_python_dir_walk(root_canon: &Path, entry_canon: &Path) -> bool {
    let Ok(rel) = entry_canon.strip_prefix(root_canon) else {
        return false;
    };
    let mut cur = root_canon.to_path_buf();
    for comp in rel.components() {
        let std::path::Component::Normal(name) = comp else {
            continue;
        };
        cur.push(name);
        if is_excluded_py_name(name) || should_skip_python_target_dir(&cur) {
            return false;
        }
    }
    true
}

#[derive(Clone, Copy)]
struct DataFileCap {
    max_files: usize,
    max_bytes: u64,
}

#[derive(Default)]
struct TreeWalkOutput {
    files: Vec<(String, PathBuf)>,
    dirs: Vec<String>,
    symlink_entries: Vec<(String, String)>,
    uncacheable: bool,
    data_cap: Option<DataFileCap>,
    data_files: usize,
    data_bytes: u64,
}

impl TreeWalkOutput {
    fn with_python_project_cap(max_files: usize, max_bytes: u64) -> Self {
        Self {
            data_cap: Some(DataFileCap {
                max_files,
                max_bytes,
            }),
            ..Self::default()
        }
    }

    fn record_collected_file(&mut self, path: &Path, len: u64) -> bool {
        let Some(cap) = self.data_cap else {
            return true;
        };
        if is_python_core_project_file(path) {
            return true;
        }
        self.data_files = self.data_files.saturating_add(1);
        self.data_bytes = self.data_bytes.saturating_add(len);
        if self.data_files > cap.max_files || self.data_bytes > cap.max_bytes {
            self.uncacheable = true;
            return false;
        }
        true
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum TreeWalkFilter {
    PythonProject,
    PythonExtraRoot,
    PythonpathRoot { skip_top_rewindpy: bool },
    AllFiles,
}

impl TreeWalkFilter {
    fn is_python_tree(self) -> bool {
        matches!(
            self,
            TreeWalkFilter::PythonProject
                | TreeWalkFilter::PythonExtraRoot
                | TreeWalkFilter::PythonpathRoot { .. }
        )
    }
}

/// Output of collecting an external `PYTHONPATH` directory tree using Rewind's canonical
/// Python exclusion, lossless path encoding, directory tracking, and data-cap rules.
#[derive(Default)]
pub struct PythonpathTreeWalk {
    pub files: Vec<(String, PathBuf)>,
    pub dirs: Vec<String>,
    pub symlink_entries: Vec<(String, String)>,
    pub uncacheable: bool,
}

/// Walk an external `PYTHONPATH` directory root for fingerprinting (`rewindpy-cli`), sharing
/// `rewind_core::hash`'s lossless path encoding, sorted directory-entry tracking, `__pycache__`
/// filtering, Cargo `target/` skipping, and project data-file caps.
///
/// Only the top-level `<root>/rewindpy` directory is skipped (when `rewindpy_sources_digest()`
/// already tracks it); nested directories named `rewindpy` (e.g. `vendor/rewindpy/`) and regular
/// files named `rewindpy` are collected.
pub fn collect_pythonpath_tree(
    root: &Path,
    max_data_files: usize,
    max_data_bytes: u64,
) -> PythonpathTreeWalk {
    collect_pythonpath_tree_with_skip_top_rewindpy(root, true, max_data_files, max_data_bytes)
}

/// Variant of [`collect_pythonpath_tree`] allowing the caller to skip only the exact top-level
/// `<root>/rewindpy` package directory when it is already covered by `rewindpy_sources_digest()`,
/// or walk all `rewindpy` directories (`skip_top_rewindpy = false`).
pub fn collect_pythonpath_tree_with_skip_top_rewindpy(
    root: &Path,
    skip_top_rewindpy: bool,
    max_data_files: usize,
    max_data_bytes: u64,
) -> PythonpathTreeWalk {
    let mut out = TreeWalkOutput::with_python_project_cap(max_data_files, max_data_bytes);
    let mut ancestors = Vec::new();
    if let Ok(canon) = fs::canonicalize(root) {
        ancestors.push(canon);
    }
    let mut followed_symlinks = 0usize;
    if collect_tree_recursive(
        root,
        root,
        "",
        TreeWalkFilter::PythonpathRoot { skip_top_rewindpy },
        None,
        &mut ancestors,
        &mut followed_symlinks,
        &mut out,
    )
    .is_err()
    {
        out.uncacheable = true;
    }
    out.files.sort_by(|a, b| a.0.cmp(&b.0));
    out.files.dedup_by(|a, b| a.0 == b.0);
    out.dirs.sort();
    out.dirs.dedup();
    out.symlink_entries.sort();
    out.symlink_entries.dedup();
    PythonpathTreeWalk {
        files: out.files,
        dirs: out.dirs,
        symlink_entries: out.symlink_entries,
        uncacheable: out.uncacheable,
    }
}

fn is_python_config_filename(path: &Path) -> bool {
    path.file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|n| {
            matches!(
                n,
                "pytest.ini"
                    | ".pytest.ini"
                    | "pytest.toml"
                    | ".pytest.toml"
                    | "setup.cfg"
                    | "tox.ini"
            )
        })
}

/// Returns `true` for Python source files (`.py`), directly importable sourceless bytecode
/// (`.pyc` outside `__pycache__`), and compiled native extension libraries
/// (`.so`, `.pyd`, `.dylib`, `.dll`) loaded directly from project, workspace, or `PYTHONPATH`
/// directories.
pub fn is_python_source_or_native_extension(path: &Path) -> bool {
    let in_pycache = path
        .parent()
        .and_then(|p| p.file_name())
        .is_some_and(|n| n == OsStr::new("__pycache__"));
    path.extension()
        .and_then(|s| s.to_str())
        .is_some_and(|ext| {
            ext == "py"
                || (!in_pycache && ext.eq_ignore_ascii_case("pyc"))
                || ext.eq_ignore_ascii_case("so")
                || ext.eq_ignore_ascii_case("pyd")
                || ext.eq_ignore_ascii_case("dylib")
                || ext.eq_ignore_ascii_case("dll")
        })
}

fn candidate_py_source_paths_for_pycache_file(
    pycache_dir: &Path,
    file_name: &str,
) -> Vec<PathBuf> {
    let Some(pkg_dir) = pycache_dir.parent() else {
        return Vec::new();
    };
    let mut cands = Vec::new();
    if let Some((first_part, _)) = file_name.split_once('.') {
        if !first_part.is_empty() {
            cands.push(pkg_dir.join(format!("{first_part}.py")));
        }
    }
    if let Some(stem_no_ext) = file_name
        .strip_suffix(".pyc")
        .or_else(|| file_name.strip_suffix(".PYC"))
        .or_else(|| file_name.strip_suffix(".pyo"))
        .or_else(|| file_name.strip_suffix(".PYO"))
    {
        let without_opt = match stem_no_ext.rsplit_once('.') {
            Some((prefix, last)) if last.starts_with("opt-") => prefix,
            _ => stem_no_ext,
        };
        if let Some((mod_stem, _tag)) = without_opt.rsplit_once('.') {
            if !mod_stem.is_empty() {
                let cand = pkg_dir.join(format!("{mod_stem}.py"));
                if !cands.contains(&cand) {
                    cands.push(cand);
                }
            }
        }
    }
    cands
}

fn py_source_mtime_and_size_u32(meta: &fs::Metadata) -> (u32, u32) {
    #[cfg(unix)]
    let mtime_u32 = {
        use std::os::unix::fs::MetadataExt;
        meta.mtime() as u32
    };
    #[cfg(not(unix))]
    let mtime_u32 = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs() as u32);
    (mtime_u32, meta.len() as u32)
}

/// Returns `true` when `path` is a `.pyc`/`.pyo` file directly inside `__pycache__/`
/// with a valid CPython bytecode header matching a sibling `.py` source file.
fn is_active_pycache_bytecode(path: &Path) -> bool {
    let Some(pycache_dir) = path.parent() else {
        return false;
    };
    if pycache_dir.file_name() != Some(OsStr::new("__pycache__")) {
        return false;
    }
    let is_pyc_ext = is_pycache_bytecode_ext(path);
    if !is_pyc_ext {
        return false;
    }
    let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let mut hdr = [0u8; 16];
    if file.read_exact(&mut hdr).is_err() {
        return false;
    }
    if hdr[2] != b'\r' || hdr[3] != b'\n' {
        return false;
    }
    let flags = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
    let hdr_mtime = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
    let hdr_size = u32::from_le_bytes([hdr[12], hdr[13], hdr[14], hdr[15]]);
    let is_hash_based = (flags & 0x1) != 0;

    for py_path in candidate_py_source_paths_for_pycache_file(pycache_dir, file_name) {
        if let Ok(meta) = fs::metadata(&py_path) {
            if !meta.is_file() {
                continue;
            }
            if is_hash_based {
                return true;
            }
            let (py_mtime_u32, py_size_u32) = py_source_mtime_and_size_u32(&meta);
            if flags == 0 && hdr_mtime == py_mtime_u32 && hdr_size == py_size_u32 {
                return true;
            }
            if flags == py_mtime_u32 && hdr_mtime == py_size_u32 {
                return true;
            }
        }
    }
    false
}

pub fn is_python_core_project_file(path: &Path) -> bool {
    is_python_source_or_native_extension(path)
        || is_active_pycache_bytecode(path)
        || is_python_config_filename(path)
        || path
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|n| n == "pyproject.toml" || n == "uv.lock")
}

pub fn is_ignored_python_project_file(path: &Path) -> bool {
    if path.file_name().is_some_and(|n| n == OsStr::new(".DS_Store")) {
        return true;
    }
    if is_in_pycache_dir(path) && is_pycache_bytecode_ext(path) {
        return !is_active_pycache_bytecode(path);
    }
    false
}

fn should_collect_file(path: &Path, filter: TreeWalkFilter) -> bool {
    match filter {
        TreeWalkFilter::PythonProject
        | TreeWalkFilter::PythonExtraRoot
        | TreeWalkFilter::PythonpathRoot { .. } => !is_ignored_python_project_file(path),
        TreeWalkFilter::AllFiles => true,
    }
}

fn is_skipped_python_dir(
    name: &OsStr,
    path: &Path,
    dir: &Path,
    root: &Path,
    filter: TreeWalkFilter,
) -> bool {
    if !filter.is_python_tree() {
        return false;
    }
    let skip_top_rewindpy = matches!(
        filter,
        TreeWalkFilter::PythonpathRoot {
            skip_top_rewindpy: true
        }
    ) && dir == root
        && name == OsStr::new("rewindpy");
    is_excluded_py_name(name) || skip_top_rewindpy || should_skip_python_target_dir(path)
}

fn collect_tree_recursive(
    root: &Path,
    dir: &Path,
    label_prefix: &str,
    filter: TreeWalkFilter,
    skip_subtree_canon: Option<&Path>,
    ancestors: &mut Vec<PathBuf>,
    followed_symlinks: &mut usize,
    out: &mut TreeWalkOutput,
) -> Result<()> {
    let mut entries: Vec<fs::DirEntry> = match fs::read_dir(dir) {
        Ok(rd) => {
            let mut collected = Vec::new();
            for item in rd {
                match item {
                    Ok(e) => collected.push(e),
                    Err(_) => out.uncacheable = true,
                }
            }
            collected
        }
        Err(_) => {
            out.uncacheable = true;
            return Ok(());
        }
    };
    entries.sort_by_key(|e| e.file_name());

    let in_pycache_dir =
        filter.is_python_tree() && dir.file_name().is_some_and(is_pycache_dir_name);

    for entry in entries {
        let name = entry.file_name();
        let path = entry.path();
        let rel = to_posix_relative(root, &path);
        let labelled_rel = if label_prefix.is_empty() {
            rel.clone()
        } else {
            format!("{label_prefix}{rel}")
        };
        let ft = match entry.file_type() {
            Ok(ft) => ft,
            Err(_) => {
                out.uncacheable = true;
                continue;
            }
        };

        if ft.is_symlink() {
            let target_str = fs::read_link(&path)
                .map(|p| encode_path_lossless(&p))
                .unwrap_or_else(|e| format!("<unreadable:{e}>"));
            match fs::metadata(&path) {
                Ok(meta) if meta.is_file() => {
                    if should_collect_file(&path, filter) {
                        out.symlink_entries
                            .push((labelled_rel.clone(), format!("file:{target_str}")));
                        if out.record_collected_file(&path, meta.len()) {
                            out.files.push((labelled_rel, path));
                        }
                    }
                }
                Ok(meta) if meta.is_dir() => {
                    if is_skipped_python_dir(&name, &path, dir, root, filter) {
                        continue;
                    }
                    let Ok(canon) = fs::canonicalize(&path) else {
                        out.symlink_entries
                            .push((labelled_rel, format!("unresolved-dir:{target_str}")));
                        out.uncacheable = true;
                        continue;
                    };
                    if skip_subtree_canon.is_some_and(|skip| canon == skip || canon.starts_with(skip)) {
                        continue;
                    }
                    if ancestors.contains(&canon) {
                        out.symlink_entries
                            .push((labelled_rel, format!("cycle:{target_str}")));
                        out.uncacheable = true;
                        continue;
                    }
                    if *followed_symlinks >= MAX_SYMLINK_DIR_HOPS {
                        out.symlink_entries
                            .push((labelled_rel, format!("symlink-limit:{target_str}")));
                        out.uncacheable = true;
                        continue;
                    }
                    let is_py_pycache = filter.is_python_tree() && is_pycache_dir_name(&name);
                    if !is_py_pycache {
                        out.symlink_entries
                            .push((labelled_rel, format!("dir:{target_str}")));
                    }
                    *followed_symlinks += 1;
                    ancestors.push(canon);
                    collect_tree_recursive(
                        root,
                        &path,
                        label_prefix,
                        filter,
                        skip_subtree_canon,
                        ancestors,
                        followed_symlinks,
                        out,
                    )?;
                    ancestors.pop();
                }
                Ok(_) => {
                    out.symlink_entries
                        .push((labelled_rel, format!("special:{target_str}")));
                    out.uncacheable = true;
                }
                Err(_) => {
                    // Skip broken symlinks inside excluded Python dirs (e.g. .venv) or disposable bytecode in __pycache__.
                    if (in_pycache_dir && is_pycache_bytecode_ext(&path))
                        || (filter.is_python_tree()
                            && (is_excluded_py_name(&name)
                                || (matches!(
                                    filter,
                                    TreeWalkFilter::PythonpathRoot {
                                        skip_top_rewindpy: true
                                    }
                                ) && dir == root
                                    && name == OsStr::new("rewindpy"))
                                || is_pycache_dir_name(&name)))
                    {
                        continue;
                    }
                    out.symlink_entries
                        .push((labelled_rel, format!("unresolved:{target_str}")));
                    out.uncacheable = true;
                }
            }
        } else if ft.is_dir() {
            if is_skipped_python_dir(&name, &path, dir, root, filter) {
                continue;
            }
            if let Some(skip) = skip_subtree_canon {
                if let Ok(canon) = fs::canonicalize(&path) {
                    if canon == skip {
                        continue;
                    }
                }
            }
            let is_py_pycache = filter.is_python_tree() && is_pycache_dir_name(&name);
            if !is_py_pycache {
                out.dirs.push(labelled_rel);
            }
            let pushed = if let Ok(canon) = fs::canonicalize(&path) {
                ancestors.push(canon);
                true
            } else {
                false
            };
            collect_tree_recursive(
                root,
                &path,
                label_prefix,
                filter,
                skip_subtree_canon,
                ancestors,
                followed_symlinks,
                out,
            )?;
            if pushed {
                ancestors.pop();
            }
        } else if ft.is_file() && should_collect_file(&path, filter) {
            if out.data_cap.is_some() && !is_python_core_project_file(&path) {
                match entry.metadata() {
                    Ok(meta) => {
                        if out.record_collected_file(&path, meta.len()) {
                            out.files.push((labelled_rel, path));
                        }
                    }
                    Err(_) => {
                        out.uncacheable = true;
                    }
                }
            } else {
                out.files.push((labelled_rel, path));
            }
        }
    }

    Ok(())
}

fn collect_root_manifest_file(
    project_root: &Path,
    name: &str,
    out: &mut TreeWalkOutput,
) {
    let candidate = project_root.join(name);
    let Ok(lmeta) = fs::symlink_metadata(&candidate) else {
        return;
    };
    if lmeta.file_type().is_symlink() {
        let target_str = fs::read_link(&candidate)
            .map(|p| encode_path_lossless(&p))
            .unwrap_or_else(|e| format!("<unreadable:{e}>"));
        match fs::metadata(&candidate) {
            Ok(rmeta) if rmeta.is_file() => {
                out.symlink_entries
                    .push((name.to_string(), format!("file:{target_str}")));
                out.files.push((name.to_string(), candidate));
            }
            _ => {
                out.symlink_entries
                    .push((name.to_string(), format!("unresolved:{target_str}")));
                out.uncacheable = true;
            }
        }
    } else if lmeta.is_file() {
        out.files.push((name.to_string(), candidate));
    }
}

pub fn hash_python_inputs(
    project_root: &Path,
    runtime_version: &str,
    target: &str,
    max_steps: u64,
    timeout_virtual_ns: u64,
    extra_args: &[String],
) -> Result<String> {
    hash_python_inputs_with_host(
        project_root,
        runtime_version,
        target,
        max_steps,
        timeout_virtual_ns,
        extra_args,
        DEFAULT_VIRTUAL_CPUS,
        DEFAULT_TIMEZONE,
        DEFAULT_LOCALE,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn hash_python_inputs_with_host(
    project_root: &Path,
    runtime_version: &str,
    target: &str,
    max_steps: u64,
    timeout_virtual_ns: u64,
    extra_args: &[String],
    virtual_cpus: u32,
    timezone: &str,
    locale: &str,
) -> Result<String> {
    hash_python_inputs_with_config(
        project_root,
        runtime_version,
        target,
        max_steps,
        timeout_virtual_ns,
        extra_args,
        virtual_cpus,
        timezone,
        locale,
        &PerturbationConfig::default(),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn hash_python_inputs_with_config(
    project_root: &Path,
    runtime_version: &str,
    target: &str,
    max_steps: u64,
    timeout_virtual_ns: u64,
    extra_args: &[String],
    virtual_cpus: u32,
    timezone: &str,
    locale: &str,
    perturbations: &PerturbationConfig,
) -> Result<String> {
    hash_python_inputs_with_workspace(
        project_root,
        &[],
        runtime_version,
        target,
        max_steps,
        timeout_virtual_ns,
        extra_args,
        virtual_cpus,
        timezone,
        locale,
        perturbations,
    )
}

fn split_nodeid_parts(target: &str) -> (&str, Option<&str>) {
    let mut depth = 0usize;
    let bytes = target.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'[' => {
                depth += 1;
                i += 1;
            }
            b']' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b':' if depth == 0 && bytes.get(i + 1) == Some(&b':') => {
                return (&target[..i], Some(&target[i + 2..]));
            }
            _ => {
                i += 1;
            }
        }
    }
    (target, None)
}

fn split_nodeid_file_part(target: &str) -> &str {
    split_nodeid_parts(target).0
}

fn has_unbracketed_whitespace(s: &str) -> bool {
    let mut depth = 0usize;
    for ch in s.chars() {
        match ch {
            '[' => depth += 1,
            ']' => depth = depth.saturating_sub(1),
            _ if depth == 0 && ch.is_whitespace() => return true,
            _ => {}
        }
    }
    false
}

fn split_cli_tokens_for_hash(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut chars = input.chars();

    while let Some(c) = chars.next() {
        match quote {
            Some('\'') => {
                if c == '\'' {
                    quote = None;
                } else {
                    current.push(c);
                }
                in_token = true;
            }
            Some('"') => {
                if c == '"' {
                    quote = None;
                } else if c == '\\' {
                    if let Some(next) = chars.next() {
                        current.push(next);
                    }
                } else {
                    current.push(c);
                }
                in_token = true;
            }
            None => {
                if c.is_whitespace() {
                    if in_token {
                        tokens.push(std::mem::take(&mut current));
                        in_token = false;
                    }
                } else if c == '\'' || c == '"' {
                    quote = Some(c);
                    in_token = true;
                } else if c == '\\' {
                    if let Some(next) = chars.next() {
                        current.push(next);
                    }
                    in_token = true;
                } else {
                    current.push(c);
                    in_token = true;
                }
            }
            _ => unreachable!(),
        }
    }
    if in_token {
        tokens.push(current);
    }
    tokens
}

fn is_python_launcher_token(token: &str) -> bool {
    let base = Path::new(token)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let lower = base.to_ascii_lowercase();
    let stem = lower.strip_suffix(".exe").unwrap_or(&lower);
    if stem == "python" || stem == "python3" {
        return true;
    }
    if let Some(suffix) = stem.strip_prefix("python") {
        return !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit() || b == b'.');
    }
    false
}

fn flag_takes_separate_value_for_hash(flag: &str) -> bool {
    matches!(
        flag,
        "-k" | "-m"
            | "-c"
            | "-o"
            | "-W"
            | "-p"
            | "-n"
            | "-t"
            | "--rootdir"
            | "--confcutdir"
            | "--maxfail"
            | "--tb"
            | "--junitxml"
            | "--junit-xml"
            | "--capture"
            | "--durations"
            | "--basetemp"
            | "--ignore"
            | "--ignore-glob"
            | "--deselect"
            | "--pattern"
            | "--start-directory"
            | "--top-level-directory"
    )
}

fn resolve_target_path(project_root: &Path, raw: &str) -> PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        project_root.join(p)
    }
}

/// Effective external `script.parent()` import directory prepended to `sys.path` when running a
/// Python script target (`rewindpy.worker`), when not already covered by `project_root`'s walk.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ExternalScriptImportDir {
    None,
    Dir(PathBuf),
    Uncacheable,
}

fn split_script_args_for_hash(project_root: &Path, target: &str) -> Vec<String> {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if !trimmed.starts_with('-') {
        let file_part = split_nodeid_file_part(trimmed);
        if !file_part.is_empty()
            && fs::symlink_metadata(resolve_target_path(project_root, file_part)).is_ok()
            && !has_unbracketed_whitespace(&trimmed[file_part.len()..])
        {
            return vec![trimmed.to_string()];
        }
    }
    split_cli_tokens_for_hash(trimmed)
}

fn is_python_module_invocation(raw_args: &[String]) -> bool {
    let args = if raw_args.len() >= 2
        && is_python_launcher_token(&raw_args[0])
        && raw_args[1].starts_with("-m")
    {
        &raw_args[1..]
    } else {
        raw_args
    };
    matches!(
        args.first().map(String::as_str),
        Some(a) if a == "-m" || (a.starts_with("-m") && a.len() > 2)
    )
}

fn is_pytest_style_filename(arg: &str) -> bool {
    let name = Path::new(arg)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    name.ends_with(".py") && (name.starts_with("test_") || name.ends_with("_test.py"))
}

pub fn resolve_external_python_script_import_dir(
    project_root: &Path,
    target: &str,
    target_kind: Option<&str>,
) -> ExternalScriptImportDir {
    let explicit_script = match target_kind {
        Some("script") => true,
        Some(_) => return ExternalScriptImportDir::None,
        None => false,
    };
    let raw_args = split_script_args_for_hash(project_root, target);
    if raw_args.is_empty() || is_python_module_invocation(&raw_args) {
        return ExternalScriptImportDir::None;
    }
    let argv0 = raw_args[0].as_str();
    if !explicit_script {
        if raw_args.len() > 1
            || argv0.starts_with('-')
            || split_nodeid_parts(argv0).1.is_some()
            || is_pytest_style_filename(argv0)
        {
            return ExternalScriptImportDir::None;
        }
    } else if argv0.starts_with('-') {
        return ExternalScriptImportDir::None;
    }

    let script_cand = resolve_target_path(project_root, argv0);
    match fs::symlink_metadata(&script_cand) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return ExternalScriptImportDir::None;
        }
        Err(_) => return ExternalScriptImportDir::Uncacheable,
    }
    let Ok(canon_script) = fs::canonicalize(&script_cand) else {
        return ExternalScriptImportDir::Uncacheable;
    };
    if canon_script.is_dir() {
        return ExternalScriptImportDir::None;
    }
    if !canon_script.is_file() {
        return ExternalScriptImportDir::Uncacheable;
    }
    let Some(script_parent) = canon_script.parent() else {
        return ExternalScriptImportDir::None;
    };
    if let Ok(proj_canon) = fs::canonicalize(project_root) {
        if is_covered_by_python_dir_walk(&proj_canon, script_parent) {
            return ExternalScriptImportDir::None;
        }
    }
    ExternalScriptImportDir::Dir(script_parent.to_path_buf())
}

fn extract_python_target_paths(project_root: &Path, target: &str) -> Vec<PathBuf> {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let tokens = split_cli_tokens_for_hash(trimmed);
    // Only take the whole-string shortcut when `trimmed` is a single token or an unquoted
    // single file path / pytest nodeid containing spaces (never when extra args follow `::`).
    let (direct_fp, direct_rest) = split_nodeid_parts(trimmed);
    let allow_single_target_shortcut = tokens.len() <= 1
        || direct_rest.is_none_or(|rest| !has_unbracketed_whitespace(rest));
    if allow_single_target_shortcut && !direct_fp.is_empty() {
        let direct_cand = resolve_target_path(project_root, direct_fp);
        if fs::symlink_metadata(&direct_cand).is_ok() {
            return vec![direct_cand];
        }
    }

    let slice: &[String] = if tokens.len() >= 2 && is_python_launcher_token(&tokens[0]) {
        &tokens[1..]
    } else {
        &tokens
    };

    let mut out = Vec::new();
    let mut i = 0usize;
    while i < slice.len() {
        let tok = slice[i].trim();
        i += 1;
        if tok.is_empty() || tok == "--" {
            continue;
        }
        if tok == "-c" {
            if let Some(cfg_val) = slice.get(i) {
                let cfg_path = resolve_target_path(project_root, cfg_val.trim());
                if fs::symlink_metadata(&cfg_path).is_ok() {
                    out.push(cfg_path);
                }
                i += 1;
            }
            continue;
        }
        if let Some(cfg_val) = tok.strip_prefix("-c=") {
            let cfg_path = resolve_target_path(project_root, cfg_val.trim());
            if fs::symlink_metadata(&cfg_path).is_ok() {
                out.push(cfg_path);
            }
            continue;
        }
        if tok.starts_with('-') {
            if !tok.contains('=') && flag_takes_separate_value_for_hash(tok) && i < slice.len() {
                i += 1;
            }
            continue;
        }
        let fp = split_nodeid_file_part(tok);
        if !fp.is_empty() {
            out.push(resolve_target_path(project_root, fp));
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
pub fn hash_python_inputs_with_workspace(
    project_root: &Path,
    extra_roots: &[PathBuf],
    runtime_version: &str,
    target: &str,
    max_steps: u64,
    timeout_virtual_ns: u64,
    extra_args: &[String],
    virtual_cpus: u32,
    timezone: &str,
    locale: &str,
    perturbations: &PerturbationConfig,
) -> Result<String> {
    hash_python_inputs_with_workspace_and_data_cap(
        project_root,
        extra_roots,
        runtime_version,
        target,
        max_steps,
        timeout_virtual_ns,
        extra_args,
        virtual_cpus,
        timezone,
        locale,
        perturbations,
        MAX_PYTHON_PROJECT_DATA_FILES,
        MAX_PYTHON_PROJECT_DATA_BYTES,
    )
}

#[allow(clippy::too_many_arguments)]
fn hash_python_inputs_with_workspace_and_data_cap(
    project_root: &Path,
    extra_roots: &[PathBuf],
    runtime_version: &str,
    target: &str,
    max_steps: u64,
    timeout_virtual_ns: u64,
    extra_args: &[String],
    virtual_cpus: u32,
    timezone: &str,
    locale: &str,
    perturbations: &PerturbationConfig,
    max_data_files: usize,
    max_data_bytes: u64,
) -> Result<String> {
    let mut tree = TreeWalkOutput::with_python_project_cap(max_data_files, max_data_bytes);
    collect_root_manifest_file(project_root, "pyproject.toml", &mut tree);
    collect_root_manifest_file(project_root, "uv.lock", &mut tree);
    collect_root_manifest_file(project_root, "pytest.ini", &mut tree);
    collect_root_manifest_file(project_root, ".pytest.ini", &mut tree);
    collect_root_manifest_file(project_root, "pytest.toml", &mut tree);
    collect_root_manifest_file(project_root, ".pytest.toml", &mut tree);
    collect_root_manifest_file(project_root, "setup.cfg", &mut tree);
    collect_root_manifest_file(project_root, "tox.ini", &mut tree);

    let canon_project_root = fs::canonicalize(project_root).ok();
    let mut ancestors = Vec::new();
    if let Some(ref canon) = canon_project_root {
        ancestors.push(canon.clone());
    }
    let mut followed_symlinks = 0usize;
    if project_root.exists() {
        collect_tree_recursive(
            project_root,
            project_root,
            "",
            TreeWalkFilter::PythonProject,
            None,
            &mut ancestors,
            &mut followed_symlinks,
            &mut tree,
        )?;
    }

    // Collect normalized workspace/PYTHONPATH sibling roots and any external script import
    // directory (`script.parent()`) outside `project_root`'s walk.
    let mut filtered_extra_roots: Vec<PathBuf> = Vec::new();
    let mut seen_extra_canon: HashSet<PathBuf> = HashSet::new();
    let mut extra_tree = TreeWalkOutput::default();
    let mut push_extra_root = |root: &Path| {
        let lmeta = match fs::symlink_metadata(root) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(_) => {
                extra_tree.uncacheable = true;
                return;
            }
        };
        let Ok(canon) = fs::canonicalize(root) else {
            extra_tree.uncacheable = true;
            return;
        };
        if !canon.is_dir() {
            if lmeta.file_type().is_symlink() {
                extra_tree.uncacheable = true;
            }
            return;
        }
        if let Some(ref proj_canon) = canon_project_root {
            if is_covered_by_python_dir_walk(proj_canon, &canon) {
                return;
            }
        }
        if seen_extra_canon.insert(canon.clone()) {
            filtered_extra_roots.push(canon);
        }
    };
    for root in extra_roots {
        push_extra_root(root);
    }
    let target_kind_hint = extra_args
        .first()
        .map(String::as_str)
        .filter(|k| matches!(*k, "script" | "pytest" | "unittest"));
    match resolve_external_python_script_import_dir(project_root, target, target_kind_hint) {
        ExternalScriptImportDir::Dir(script_parent) => push_extra_root(&script_parent),
        ExternalScriptImportDir::Uncacheable => extra_tree.uncacheable = true,
        ExternalScriptImportDir::None => {}
    }
    filtered_extra_roots.sort();
    if !filtered_extra_roots.is_empty() {
        let mut seen_extra_files: HashSet<PathBuf> = HashSet::new();
        for (idx, extra_root) in filtered_extra_roots.iter().enumerate() {
            let mut sub_tree = TreeWalkOutput::with_python_project_cap(max_data_files, max_data_bytes);
            let mut sub_ancestors = vec![extra_root.clone()];
            let mut sub_followed = 0usize;
            let prefix = format!("ws:{idx}:");
            collect_tree_recursive(
                extra_root,
                extra_root,
                &prefix,
                TreeWalkFilter::PythonExtraRoot,
                canon_project_root.as_deref(),
                &mut sub_ancestors,
                &mut sub_followed,
                &mut sub_tree,
            )?;
            extra_tree.uncacheable |= sub_tree.uncacheable;
            extra_tree.dirs.extend(sub_tree.dirs);
            extra_tree.symlink_entries.extend(sub_tree.symlink_entries);
            for (rel, path) in sub_tree.files {
                let canon_file = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
                if seen_extra_files.insert(canon_file) {
                    extra_tree.files.push((rel, path));
                }
            }
        }
    }

    // Independently resolve and hash any target file(s) / directories referenced by `target`
    // that were not already collected from `project_root` or `extra_roots` (for example,
    // external scripts outside `project_root` or non-`.py` executable script targets).
    let mut seen_hashed_canon: HashSet<PathBuf> = tree
        .files
        .iter()
        .chain(extra_tree.files.iter())
        .map(|(_, path)| fs::canonicalize(path).unwrap_or_else(|_| path.clone()))
        .collect();
    let mut covered_roots: Vec<PathBuf> = Vec::new();
    if let Some(ref proj_canon) = canon_project_root {
        covered_roots.push(proj_canon.clone());
    }
    covered_roots.extend(filtered_extra_roots.iter().cloned());
    let mut seen_target_dirs: HashSet<PathBuf> = HashSet::new();
    let mut seen_ancestor_dirs: HashSet<PathBuf> = HashSet::new();
    let mut target_tree = TreeWalkOutput::default();

    for (pos, cand) in extract_python_target_paths(project_root, target)
        .into_iter()
        .enumerate()
    {
        let lmeta = match fs::symlink_metadata(&cand) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => {
                target_tree.uncacheable = true;
                continue;
            }
        };
        let mut target_exists = false;
        if lmeta.file_type().is_symlink() {
            let target_str = fs::read_link(&cand)
                .map(|p| encode_path_lossless(&p))
                .unwrap_or_else(|e| format!("<unreadable:{e}>"));
            let label = format!("target:{pos}:{}", encode_path_lossless(&cand));
            match fs::metadata(&cand) {
                Ok(rmeta) if rmeta.is_file() => {
                    target_exists = true;
                    let canon = fs::canonicalize(&cand).unwrap_or_else(|_| cand.clone());
                    if seen_hashed_canon.insert(canon) {
                        target_tree
                            .symlink_entries
                            .push((label.clone(), format!("file:{target_str}")));
                        target_tree.files.push((label, cand.clone()));
                    }
                }
                Ok(rmeta) if rmeta.is_dir() => {
                    target_exists = true;
                    let canon = fs::canonicalize(&cand).unwrap_or_else(|_| cand.clone());
                    if covered_roots
                        .iter()
                        .all(|r| !is_covered_by_python_dir_walk(r, &canon))
                        && seen_target_dirs.insert(canon.clone())
                    {
                        target_tree
                            .symlink_entries
                            .push((label, format!("dir:{target_str}")));
                        let mut sub_tree =
                            TreeWalkOutput::with_python_project_cap(max_data_files, max_data_bytes);
                        let mut sub_ancestors = vec![canon];
                        let mut sub_followed = 0usize;
                        let prefix = format!("targetdir:{pos}:");
                        collect_tree_recursive(
                            &cand,
                            &cand,
                            &prefix,
                            TreeWalkFilter::PythonProject,
                            canon_project_root.as_deref(),
                            &mut sub_ancestors,
                            &mut sub_followed,
                            &mut sub_tree,
                        )?;
                        target_tree.uncacheable |= sub_tree.uncacheable;
                        target_tree.dirs.extend(sub_tree.dirs);
                        target_tree.symlink_entries.extend(sub_tree.symlink_entries);
                        for (rel, path) in sub_tree.files {
                            let canon_file =
                                fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
                            if seen_hashed_canon.insert(canon_file) {
                                target_tree.files.push((rel, path));
                            }
                        }
                    }
                }
                _ => {
                    target_tree
                        .symlink_entries
                        .push((label, format!("unresolved:{target_str}")));
                    target_tree.uncacheable = true;
                }
            }
        } else if lmeta.is_file() {
            target_exists = true;
            let canon = fs::canonicalize(&cand).unwrap_or_else(|_| cand.clone());
            if seen_hashed_canon.insert(canon) {
                let label = format!("target:{pos}:{}", to_posix_relative(project_root, &cand));
                target_tree.files.push((label, cand.clone()));
            }
        } else if lmeta.is_dir() {
            target_exists = true;
            let canon = fs::canonicalize(&cand).unwrap_or_else(|_| cand.clone());
            if covered_roots
                .iter()
                .all(|r| !is_covered_by_python_dir_walk(r, &canon))
                && seen_target_dirs.insert(canon.clone())
            {
                let mut sub_tree =
                    TreeWalkOutput::with_python_project_cap(max_data_files, max_data_bytes);
                let mut sub_ancestors = vec![canon];
                let mut sub_followed = 0usize;
                let prefix = format!("targetdir:{pos}:");
                collect_tree_recursive(
                    &cand,
                    &cand,
                    &prefix,
                    TreeWalkFilter::PythonProject,
                    canon_project_root.as_deref(),
                    &mut sub_ancestors,
                    &mut sub_followed,
                    &mut sub_tree,
                )?;
                target_tree.uncacheable |= sub_tree.uncacheable;
                target_tree.dirs.extend(sub_tree.dirs);
                target_tree.symlink_entries.extend(sub_tree.symlink_entries);
                for (rel, path) in sub_tree.files {
                    let canon_file = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
                    if seen_hashed_canon.insert(canon_file) {
                        target_tree.files.push((rel, path));
                    }
                }
            }
        }

        if target_exists {
            collect_external_target_pytest_ancestors(
                pos,
                &cand,
                canon_project_root.as_deref(),
                &mut seen_ancestor_dirs,
                &mut seen_hashed_canon,
                &mut target_tree,
            );
        }
    }

    let mut files = tree.files;
    files.sort_by(|a, b| a.0.cmp(&b.0));
    files.dedup_by(|a, b| a.0 == b.0);

    let mut dirs = tree.dirs;
    dirs.sort();
    dirs.dedup();

    let mut extra_files = extra_tree.files;
    extra_files.sort_by(|a, b| a.0.cmp(&b.0));
    extra_files.dedup_by(|a, b| a.0 == b.0);

    let mut extra_dirs = extra_tree.dirs;
    extra_dirs.sort();
    extra_dirs.dedup();

    let mut target_files = target_tree.files;
    target_files.sort_by(|a, b| a.0.cmp(&b.0));
    target_files.dedup_by(|a, b| a.0 == b.0);

    let mut target_dirs = target_tree.dirs;
    target_dirs.sort();
    target_dirs.dedup();

    let mut symlink_entries = tree.symlink_entries;
    symlink_entries.extend(extra_tree.symlink_entries);
    symlink_entries.extend(target_tree.symlink_entries);
    symlink_entries.sort();
    symlink_entries.dedup();

    let (hashed_files, unreadable_files) = hash_python_manifest_files_or_unreadable(files);
    let (hashed_extra_files, unreadable_extra) =
        hash_python_manifest_files_or_unreadable(extra_files);
    let (hashed_target_files, unreadable_target) =
        hash_python_manifest_files_or_unreadable(target_files);

    let uncacheable = tree.uncacheable
        || extra_tree.uncacheable
        || target_tree.uncacheable
        || unreadable_files
        || unreadable_extra
        || unreadable_target;

    let mut hasher = Sha256::new();
    feed_common_header(
        &mut hasher,
        RuntimeKind::Python,
        runtime_version,
        target,
        max_steps,
        timeout_virtual_ns,
        virtual_cpus,
        timezone,
        locale,
    );
    for arg in extra_args {
        hasher.update(b"arg\0");
        hasher.update(arg.as_bytes());
        hasher.update(b"\0");
    }
    feed_perturbations(&mut hasher, perturbations);
    feed_executor_descriptors_file(&mut hasher, perturbations)?;
    for (tag, entries) in [
        (&b"file\0"[..], hashed_files),
        (&b"wsfile\0"[..], hashed_extra_files),
        (&b"targetfile\0"[..], hashed_target_files),
    ] {
        for (rel, entry) in entries {
            hasher.update(tag);
            hasher.update(rel.as_bytes());
            hasher.update(b"\0");
            match entry {
                HashedManifestEntry::File(digest, exec_bits) => {
                    hasher.update(digest);
                    hasher.update(exec_bits.to_le_bytes());
                }
                HashedManifestEntry::Unreadable => {
                    hasher.update(b"unreadable\0");
                }
            }
        }
    }
    for (tag, dir_entries) in [
        (&b"dir\0"[..], dirs),
        (&b"wsdir\0"[..], extra_dirs),
        (&b"targetdir\0"[..], target_dirs),
    ] {
        for rel in dir_entries {
            hasher.update(tag);
            hasher.update(rel.as_bytes());
            hasher.update(b"\0");
        }
    }
    for (rel, target_info) in symlink_entries {
        hasher.update(b"symlink\0");
        hasher.update(rel.as_bytes());
        hasher.update(b"\0");
        hasher.update(target_info.as_bytes());
        hasher.update(b"\0");
    }
    if uncacheable {
        hasher.update(b"uncacheable\0");
    }

    let digest_hex = format!("sha256:{}", hex::encode(hasher.finalize()));
    if uncacheable {
        Ok(format!("{UNCACHEABLE_INPUTS_HASH_PREFIX}{digest_hex}"))
    } else {
        Ok(digest_hex)
    }
}

const EXTERNAL_PYTEST_ANCESTOR_FILES: &[&str] = &[
    "conftest.py",
    "pytest.ini",
    ".pytest.ini",
    "pytest.toml",
    ".pytest.toml",
    "pyproject.toml",
    "setup.cfg",
    "tox.ini",
];

fn collect_external_target_pytest_ancestors(
    pos: usize,
    cand: &Path,
    canon_project_root: Option<&Path>,
    seen_ancestor_dirs: &mut HashSet<PathBuf>,
    seen_hashed_canon: &mut HashSet<PathBuf>,
    target_tree: &mut TreeWalkOutput,
) {
    let cand_norm = lexical_normalize_path(if cand.is_relative() {
        std::env::current_dir()
            .map(|cwd| cwd.join(cand))
            .unwrap_or_else(|_| cand.to_path_buf())
    } else {
        cand.to_path_buf()
    });
    let cand_canon = fs::canonicalize(cand).unwrap_or_else(|_| cand_norm.clone());
    if canon_project_root.is_some_and(|proj_c| is_covered_by_python_dir_walk(proj_c, &cand_canon))
    {
        return;
    }

    let mut parent_chains: Vec<PathBuf> = Vec::new();
    if let Some(p) = cand_norm.parent().filter(|p| !p.as_os_str().is_empty()) {
        parent_chains.push(p.to_path_buf());
    }
    if let Some(p) = cand_canon.parent().filter(|p| !p.as_os_str().is_empty()) {
        if !parent_chains.iter().any(|existing| existing == p) {
            parent_chains.push(p.to_path_buf());
        }
    }

    for (chain_idx, start_dir) in parent_chains.into_iter().enumerate() {
        for (depth, dir) in start_dir.ancestors().enumerate() {
            if dir.as_os_str().is_empty() {
                continue;
            }
            let dir_canon = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
            if canon_project_root.is_some_and(|proj_c| dir_canon == proj_c) {
                break;
            }
            if !seen_ancestor_dirs.insert(dir_canon) {
                continue;
            }
            for &filename in EXTERNAL_PYTEST_ANCESTOR_FILES {
                let path = dir.join(filename);
                match fs::symlink_metadata(&path) {
                    Ok(lmeta) if lmeta.file_type().is_symlink() => {
                        let target_str = fs::read_link(&path)
                            .map(|p| encode_path_lossless(&p))
                            .unwrap_or_else(|e| format!("<unreadable:{e}>"));
                        let label = format!("target_ancestor:{pos}:{chain_idx}:{depth}:{filename}");
                        match fs::metadata(&path) {
                            Ok(rmeta) if rmeta.is_file() => {
                                let canon = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
                                if seen_hashed_canon.insert(canon) {
                                    target_tree
                                        .symlink_entries
                                        .push((label.clone(), format!("file:{target_str}")));
                                    target_tree.files.push((label, path));
                                }
                            }
                            _ => {
                                target_tree
                                    .symlink_entries
                                    .push((label, format!("unresolved:{target_str}")));
                                target_tree.uncacheable = true;
                            }
                        }
                    }
                    Ok(lmeta) if lmeta.is_file() => {
                        let canon = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
                        if seen_hashed_canon.insert(canon) {
                            let label =
                                format!("target_ancestor:{pos}:{chain_idx}:{depth}:{filename}");
                            target_tree.files.push((label, path));
                        }
                    }
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => {
                        target_tree.uncacheable = true;
                    }
                }
            }
        }
    }
}

fn lexical_normalize_path(path: PathBuf) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    let mut has_root = false;
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => {
                out.push(comp.as_os_str());
                has_root = true;
            }
            Component::CurDir => {}
            Component::ParentDir => {
                let can_pop = matches!(out.components().next_back(), Some(Component::Normal(_)));
                if can_pop {
                    out.pop();
                } else if !has_root {
                    out.push("..");
                }
            }
            Component::Normal(s) => out.push(s),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

fn percent_decode_utf8(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                decoded.push(((h << 4) | l) as u8);
                i += 3;
                continue;
            }
        }
        decoded.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(decoded).ok()
}

fn normalize_decoded_file_url_path(#[allow(unused_mut)] mut s: String) -> PathBuf {
    #[cfg(windows)]
    if s.starts_with('/') && s.as_bytes().get(2) == Some(&b':') {
        s.remove(0);
    }
    PathBuf::from(s)
}

const ZIP_EOCD_SIG: u32 = 0x0605_4b50;
const ZIP64_EOCD_LOCATOR_SIG: u32 = 0x0706_4b50;
const ZIP64_EOCD_SIG: u32 = 0x0606_4b50;
const ZIP_CD_SIG: u32 = 0x0201_4b50;
const ZIP_LFH_SIG: u32 = 0x0403_4b50;
const MAX_JAR_CD_BYTES: u64 = 64 * 1024 * 1024;
const MAX_JAR_MANIFEST_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug, Eq, PartialEq)]
enum JarManifestRead {
    Found(Vec<u8>),
    Absent,
    CorruptOrUnsupported,
}

fn read_u16_le_slice(data: &[u8], offset: usize) -> Option<u16> {
    let bytes: [u8; 2] = data.get(offset..offset + 2)?.try_into().ok()?;
    Some(u16::from_le_bytes(bytes))
}

fn read_u32_le_slice(data: &[u8], offset: usize) -> Option<u32> {
    let bytes: [u8; 4] = data.get(offset..offset + 4)?.try_into().ok()?;
    Some(u32::from_le_bytes(bytes))
}

fn read_u64_le_slice(data: &[u8], offset: usize) -> Option<u64> {
    let bytes: [u8; 8] = data.get(offset..offset + 8)?.try_into().ok()?;
    Some(u64::from_le_bytes(bytes))
}

fn apply_zip64_extra_fields(
    extra: &[u8],
    uncompressed_size: &mut u64,
    compressed_size: &mut u64,
    local_header_offset: &mut u64,
) {
    let mut pos = 0usize;
    while pos + 4 <= extra.len() {
        let tag = u16::from_le_bytes([extra[pos], extra[pos + 1]]);
        let size = u16::from_le_bytes([extra[pos + 2], extra[pos + 3]]) as usize;
        pos += 4;
        if pos + size > extra.len() {
            break;
        }
        if tag == 0x0001 {
            let field = &extra[pos..pos + size];
            let mut fpos = 0usize;
            if *uncompressed_size == u64::from(u32::MAX) && fpos + 8 <= field.len() {
                if let Some(v) = read_u64_le_slice(field, fpos) {
                    *uncompressed_size = v;
                }
                fpos += 8;
            }
            if *compressed_size == u64::from(u32::MAX) && fpos + 8 <= field.len() {
                if let Some(v) = read_u64_le_slice(field, fpos) {
                    *compressed_size = v;
                }
                fpos += 8;
            }
            if *local_header_offset == u64::from(u32::MAX) && fpos + 8 <= field.len() {
                if let Some(v) = read_u64_le_slice(field, fpos) {
                    *local_header_offset = v;
                }
            }
            break;
        }
        pos += size;
    }
}

/// Selectively reads `META-INF/MANIFEST.MF` from a JAR/ZIP without inflating other entries.
/// Non-ZIP stub files (e.g. minimal dummy bytes in tests) return `Ok(JarManifestRead::Absent)`,
/// while I/O errors return `Err(...)`.
fn read_jar_manifest_bytes(jar_path: &Path) -> std::io::Result<JarManifestRead> {
    let mut file = File::open(jar_path)?;
    let file_len = file.metadata()?.len();
    if file_len < 22 {
        return Ok(JarManifestRead::Absent);
    }

    let tail_len = usize::try_from(file_len.min(22 + 65_535)).unwrap_or(22 + 65_535);
    let tail_start = file_len - tail_len as u64;
    file.seek(SeekFrom::Start(tail_start))?;
    let mut tail = vec![0u8; tail_len];
    file.read_exact(&mut tail)?;

    let mut eocd_rel = None;
    let mut pos = tail.len() - 22;
    loop {
        if read_u32_le_slice(&tail, pos) == Some(ZIP_EOCD_SIG) {
            if let Some(comment_len) = read_u16_le_slice(&tail, pos + 20) {
                if pos + 22 + usize::from(comment_len) == tail.len() {
                    eocd_rel = Some(pos);
                    break;
                }
            }
        }
        if pos == 0 {
            break;
        }
        pos -= 1;
    }
    let Some(eocd_pos) = eocd_rel else {
        return Ok(JarManifestRead::Absent);
    };

    let Some(cd_size_raw) = read_u32_le_slice(&tail, eocd_pos + 12) else {
        return Ok(JarManifestRead::Absent);
    };
    let Some(cd_offset_raw) = read_u32_le_slice(&tail, eocd_pos + 16) else {
        return Ok(JarManifestRead::Absent);
    };
    let mut cd_size = u64::from(cd_size_raw);
    let mut cd_offset = u64::from(cd_offset_raw);

    let eocd_file_off = tail_start + eocd_pos as u64;
    if eocd_file_off >= 20 {
        let mut loc = [0u8; 20];
        file.seek(SeekFrom::Start(eocd_file_off - 20))?;
        file.read_exact(&mut loc)?;
        if read_u32_le_slice(&loc, 0) == Some(ZIP64_EOCD_LOCATOR_SIG) {
            if let Some(z64_off) = read_u64_le_slice(&loc, 8) {
                if z64_off.checked_add(56).is_some_and(|end| end <= file_len) {
                    let mut z64 = [0u8; 56];
                    file.seek(SeekFrom::Start(z64_off))?;
                    file.read_exact(&mut z64)?;
                    if read_u32_le_slice(&z64, 0) == Some(ZIP64_EOCD_SIG) {
                        if cd_size == u64::from(u32::MAX) {
                            if let Some(v) = read_u64_le_slice(&z64, 40) {
                                cd_size = v;
                            }
                        }
                        if cd_offset == u64::from(u32::MAX) {
                            if let Some(v) = read_u64_le_slice(&z64, 48) {
                                cd_offset = v;
                            }
                        }
                    }
                }
            }
        }
    }

    if cd_size > MAX_JAR_CD_BYTES
        || cd_offset
            .checked_add(cd_size)
            .is_none_or(|end| end > file_len)
    {
        return Ok(JarManifestRead::CorruptOrUnsupported);
    }

    let cd_len = usize::try_from(cd_size).unwrap_or(usize::MAX);
    let mut cd_buf = vec![0u8; cd_len];
    file.seek(SeekFrom::Start(cd_offset))?;
    file.read_exact(&mut cd_buf)?;

    struct ManifestCdEntry {
        compression_method: u16,
        crc32: u32,
        compressed_size: u64,
        uncompressed_size: u64,
        local_header_offset: u64,
    }

    let mut last_manifest: Option<ManifestCdEntry> = None;
    let mut cd_pos = 0usize;
    while cd_pos < cd_buf.len() {
        if cd_pos + 46 > cd_buf.len()
            || read_u32_le_slice(&cd_buf, cd_pos) != Some(ZIP_CD_SIG)
        {
            return Ok(JarManifestRead::CorruptOrUnsupported);
        }
        let compression_method = read_u16_le_slice(&cd_buf, cd_pos + 10).unwrap_or(u16::MAX);
        let crc32 = read_u32_le_slice(&cd_buf, cd_pos + 16).unwrap_or(0);
        let mut compressed_size = u64::from(read_u32_le_slice(&cd_buf, cd_pos + 20).unwrap_or(0));
        let mut uncompressed_size =
            u64::from(read_u32_le_slice(&cd_buf, cd_pos + 24).unwrap_or(0));
        let name_len = usize::from(read_u16_le_slice(&cd_buf, cd_pos + 28).unwrap_or(0));
        let extra_len = usize::from(read_u16_le_slice(&cd_buf, cd_pos + 30).unwrap_or(0));
        let comment_len = usize::from(read_u16_le_slice(&cd_buf, cd_pos + 32).unwrap_or(0));
        let mut local_header_offset =
            u64::from(read_u32_le_slice(&cd_buf, cd_pos + 42).unwrap_or(0));

        let name_start = cd_pos + 46;
        let extra_start = name_start + name_len;
        let comment_start = extra_start + extra_len;
        let next_pos = comment_start + comment_len;
        if next_pos > cd_buf.len() {
            return Ok(JarManifestRead::CorruptOrUnsupported);
        }

        if cd_buf[name_start..extra_start].eq_ignore_ascii_case(b"META-INF/MANIFEST.MF") {
            apply_zip64_extra_fields(
                &cd_buf[extra_start..comment_start],
                &mut uncompressed_size,
                &mut compressed_size,
                &mut local_header_offset,
            );
            last_manifest = Some(ManifestCdEntry {
                compression_method,
                crc32,
                compressed_size,
                uncompressed_size,
                local_header_offset,
            });
        }

        cd_pos = next_pos;
    }

    let Some(cand) = last_manifest else {
        return Ok(JarManifestRead::Absent);
    };

    if cand.compressed_size > MAX_JAR_MANIFEST_BYTES
        || cand.uncompressed_size > MAX_JAR_MANIFEST_BYTES
        || cand
            .local_header_offset
            .checked_add(30)
            .is_none_or(|end| end > file_len)
    {
        return Ok(JarManifestRead::CorruptOrUnsupported);
    }
    let mut lfh = [0u8; 30];
    file.seek(SeekFrom::Start(cand.local_header_offset))?;
    file.read_exact(&mut lfh)?;
    if read_u32_le_slice(&lfh, 0) != Some(ZIP_LFH_SIG) {
        return Ok(JarManifestRead::CorruptOrUnsupported);
    }
    let lfh_name_len = u64::from(read_u16_le_slice(&lfh, 26).unwrap_or(0));
    let lfh_extra_len = u64::from(read_u16_le_slice(&lfh, 28).unwrap_or(0));
    let Some(payload_start) = cand
        .local_header_offset
        .checked_add(30)
        .and_then(|v| v.checked_add(lfh_name_len))
        .and_then(|v| v.checked_add(lfh_extra_len))
    else {
        return Ok(JarManifestRead::CorruptOrUnsupported);
    };
    if payload_start
        .checked_add(cand.compressed_size)
        .is_none_or(|end| end > file_len)
    {
        return Ok(JarManifestRead::CorruptOrUnsupported);
    }
    let mut payload = vec![0u8; cand.compressed_size as usize];
    file.seek(SeekFrom::Start(payload_start))?;
    file.read_exact(&mut payload)?;

    Ok(match cand.compression_method {
        0 => {
            if payload.len() as u64 != cand.uncompressed_size
                || crate::artifact_diff::crc32_ieee(&payload) != cand.crc32
            {
                JarManifestRead::CorruptOrUnsupported
            } else {
                JarManifestRead::Found(payload)
            }
        }
        8 => match crate::artifact_diff::inflate_raw(&payload) {
            Ok(inflated)
                if inflated.len() as u64 == cand.uncompressed_size
                    && crate::artifact_diff::crc32_ieee(&inflated) == cand.crc32 =>
            {
                JarManifestRead::Found(inflated)
            }
            _ => JarManifestRead::CorruptOrUnsupported,
        },
        _ => JarManifestRead::CorruptOrUnsupported,
    })
}

fn split_manifest_byte_lines(bytes: &[u8]) -> Vec<&[u8]> {
    let mut lines = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\r' {
            lines.push(&bytes[start..i]);
            if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                i += 2;
            } else {
                i += 1;
            }
            start = i;
        } else if bytes[i] == b'\n' {
            lines.push(&bytes[start..i]);
            i += 1;
            start = i;
        } else {
            i += 1;
        }
    }
    if start < bytes.len() {
        lines.push(&bytes[start..]);
    }
    lines
}

fn parse_manifest_classpath_entries(
    manifest_bytes: &[u8],
    include_class_path: bool,
    include_boot_class_path: bool,
) -> (Vec<String>, bool) {
    // Unfold `\r\n ` / `\n ` / `\r ` continuation lines at the byte level BEFORE decoding UTF-8
    // so multi-byte UTF-8 characters split at 72-byte manifest wraps reassemble losslessly.
    let mut logical_lines: Vec<Vec<u8>> = Vec::new();
    let mut saw_header = false;
    let mut uncacheable = false;
    for raw_line in split_manifest_byte_lines(manifest_bytes) {
        if let Some(cont) = raw_line.strip_prefix(b" ") {
            if let Some(last) = logical_lines.last_mut() {
                last.extend_from_slice(cont);
            } else {
                uncacheable = true;
                saw_header = true;
                logical_lines.push(raw_line.to_vec());
            }
            continue;
        }
        if raw_line.iter().all(|b| b.is_ascii_whitespace()) {
            if saw_header {
                break;
            }
            continue;
        }
        saw_header = true;
        logical_lines.push(raw_line.to_vec());
    }

    let mut entries = Vec::new();
    for line in logical_lines {
        let Some(colon_idx) = line.iter().position(|&b| b == b':') else {
            if std::str::from_utf8(&line).is_err() {
                uncacheable = true;
            }
            continue;
        };
        let Ok(name) = std::str::from_utf8(&line[..colon_idx]) else {
            uncacheable = true;
            continue;
        };
        let header = name.trim();
        let matched = (include_class_path && header.eq_ignore_ascii_case("Class-Path"))
            || (include_boot_class_path && header.eq_ignore_ascii_case("Boot-Class-Path"));
        if !matched {
            continue;
        }
        let Ok(val) = std::str::from_utf8(&line[colon_idx + 1..]) else {
            uncacheable = true;
            continue;
        };
        if val.contains('\0') {
            uncacheable = true;
            continue;
        }
        for token in val.split_whitespace() {
            if token.chars().any(char::is_control) {
                uncacheable = true;
                continue;
            }
            if !token.is_empty() {
                entries.push(token.to_string());
            }
        }
    }
    (entries, uncacheable)
}

enum ManifestClasspathTarget {
    Local(PathBuf),
    UncacheableRemoteOrInvalid,
}

fn manifest_jar_parent_dir(jar_path: &Path) -> &Path {
    jar_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn resolve_manifest_classpath_targets(
    jar_path: &Path,
    canon_jar_path: &Path,
    raw_token: &str,
) -> Vec<ManifestClasspathTarget> {
    let canon_target = resolve_manifest_classpath_entry(canon_jar_path, raw_token);
    let raw_parent = manifest_jar_parent_dir(jar_path);
    let canon_parent = manifest_jar_parent_dir(canon_jar_path);
    let resolved_raw_parent = fs::canonicalize(raw_parent)
        .unwrap_or_else(|_| lexical_normalize_path(raw_parent.to_path_buf()));
    let resolved_canon_parent = fs::canonicalize(canon_parent)
        .unwrap_or_else(|_| lexical_normalize_path(canon_parent.to_path_buf()));
    if resolved_raw_parent == resolved_canon_parent {
        return vec![canon_target];
    }

    let link_target = resolve_manifest_classpath_entry(jar_path, raw_token);
    match (&canon_target, &link_target) {
        (ManifestClasspathTarget::Local(a), ManifestClasspathTarget::Local(b)) if a == b => {
            vec![canon_target]
        }
        (
            ManifestClasspathTarget::UncacheableRemoteOrInvalid,
            ManifestClasspathTarget::UncacheableRemoteOrInvalid,
        ) => vec![canon_target],
        _ => vec![canon_target, link_target],
    }
}

fn resolve_manifest_classpath_entry(jar_path: &Path, raw_token: &str) -> ManifestClasspathTarget {
    let jar_parent = manifest_jar_parent_dir(jar_path);

    if raw_token
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file:"))
    {
        let rest = &raw_token[5..];
        let path_part = rest.split(['?', '#']).next().unwrap_or(rest);
        if let Some(after_host) = path_part
            .strip_prefix("//localhost")
            .or_else(|| path_part.strip_prefix("//"))
        {
            if after_host.is_empty() {
                return ManifestClasspathTarget::UncacheableRemoteOrInvalid;
            }
            let Some(decoded) = percent_decode_utf8(after_host) else {
                return ManifestClasspathTarget::UncacheableRemoteOrInvalid;
            };
            return ManifestClasspathTarget::Local(lexical_normalize_path(
                normalize_decoded_file_url_path(decoded),
            ));
        }
        if path_part.starts_with('/') {
            let Some(decoded) = percent_decode_utf8(path_part) else {
                return ManifestClasspathTarget::UncacheableRemoteOrInvalid;
            };
            return ManifestClasspathTarget::Local(lexical_normalize_path(
                normalize_decoded_file_url_path(decoded),
            ));
        }
        let Some(decoded) = percent_decode_utf8(path_part) else {
            return ManifestClasspathTarget::UncacheableRemoteOrInvalid;
        };
        if decoded.is_empty() {
            return ManifestClasspathTarget::UncacheableRemoteOrInvalid;
        }
        return ManifestClasspathTarget::Local(lexical_normalize_path(jar_parent.join(decoded)));
    }

    if let Some(colon_idx) = raw_token.find(':') {
        let before_colon = &raw_token[..colon_idx];
        let is_win_drive = colon_idx == 1 && before_colon.as_bytes()[0].is_ascii_alphabetic();
        if !is_win_drive
            && !before_colon.is_empty()
            && !before_colon.contains(['/', '?', '#'])
            && before_colon
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
        {
            return ManifestClasspathTarget::UncacheableRemoteOrInvalid;
        }
    }

    let path_part = raw_token.split(['?', '#']).next().unwrap_or(raw_token);
    let Some(decoded) = percent_decode_utf8(path_part) else {
        return ManifestClasspathTarget::UncacheableRemoteOrInvalid;
    };
    if decoded.is_empty() {
        return ManifestClasspathTarget::UncacheableRemoteOrInvalid;
    }
    let cand = Path::new(&decoded);
    let joined = if cand.is_absolute() {
        cand.to_path_buf()
    } else {
        jar_parent.join(cand)
    };
    ManifestClasspathTarget::Local(lexical_normalize_path(joined))
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum JvmExternalFileHashState {
    Hashed([u8; 32], u32),
    Missing,
    Unreadable,
    NonFile,
}

/// Tokenize a Java `@argfile` according to JEP 223 rules (whitespace splitting, `#` comments at
/// token boundaries, single/double quotes, and backslash escapes inside quotes).
pub fn parse_java_argfile_tokens(content: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut chars = content.chars().peekable();

    while let Some(c) = chars.next() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                } else if c == '\\' {
                    match chars.next() {
                        Some('n') => current.push('\n'),
                        Some('r') => current.push('\r'),
                        Some('t') => current.push('\t'),
                        Some('f') => current.push('\x0c'),
                        Some('\r') => {
                            if chars.peek() == Some(&'\n') {
                                chars.next();
                            }
                            while chars.peek().is_some_and(|ch| matches!(ch, ' ' | '\t')) {
                                chars.next();
                            }
                        }
                        Some('\n') => {
                            while chars.peek().is_some_and(|ch| matches!(ch, ' ' | '\t')) {
                                chars.next();
                            }
                        }
                        Some(other) => current.push(other),
                        None => {}
                    }
                } else {
                    current.push(c);
                }
                in_token = true;
            }
            None => {
                if c.is_whitespace() {
                    if in_token {
                        tokens.push(std::mem::take(&mut current));
                        in_token = false;
                    }
                } else if !in_token && c == '#' {
                    for next in chars.by_ref() {
                        if next == '\n' || next == '\r' {
                            break;
                        }
                    }
                } else if c == '\'' || c == '"' {
                    quote = Some(c);
                    in_token = true;
                } else {
                    current.push(c);
                    in_token = true;
                }
            }
        }
    }
    if in_token {
        tokens.push(current);
    }
    tokens
}

/// Tokenize HotSpot option environment variables (`JAVA_TOOL_OPTIONS`, `_JAVA_OPTIONS`,
/// `JDK_JAVA_OPTIONS`): whitespace-delimited with single/double quote grouping and literal `\`.
pub fn parse_java_env_options_tokens(value: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;

    for c in value.chars() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                } else {
                    current.push(c);
                }
                in_token = true;
            }
            None => {
                if c.is_whitespace() {
                    if in_token {
                        tokens.push(std::mem::take(&mut current));
                        in_token = false;
                    }
                } else if c == '\'' || c == '"' {
                    quote = Some(c);
                    in_token = true;
                } else {
                    current.push(c);
                    in_token = true;
                }
            }
        }
    }
    if in_token {
        tokens.push(current);
    }
    tokens
}

/// Returns `Some(lib_path)` when `arg` is a `-agentpath:<path>[=opts]` option with a non-empty path.
pub fn agentpath_lib_path(arg: &str) -> Option<&Path> {
    let rest = arg.strip_prefix("-agentpath:")?;
    let path_str = rest.split_once('=').map_or(rest, |(p, _)| p);
    if path_str.is_empty() {
        None
    } else {
        Some(Path::new(path_str))
    }
}

/// Returns `Some(path)` when `arg` is `-XX:VMOptionsFile=<path>` with a non-empty path.
pub fn vm_options_file_path(arg: &str) -> Option<&Path> {
    let raw = arg.strip_prefix("-XX:VMOptionsFile=")?;
    if raw.trim().is_empty() {
        None
    } else {
        Some(Path::new(raw))
    }
}

/// Returns `Some(path)` when `arg` is `-XX:Flags=<path>` with a non-empty path.
pub fn xx_flags_file_path(arg: &str) -> Option<&Path> {
    let raw = arg.strip_prefix("-XX:Flags=")?;
    if raw.trim().is_empty() {
        None
    } else {
        Some(Path::new(raw))
    }
}

/// Returns `Some(entries)` when `arg` is `-Xbootclasspath:...`, `-Xbootclasspath/a:...`, or
/// `-Xbootclasspath/p:...`. An empty path list returns `Some(Vec::new())` so callers can treat
/// empty bootclasspath specs consistently with empty `-javaagent:` values.
pub fn bootclasspath_entries(arg: &str) -> Option<Vec<PathBuf>> {
    let rest = arg
        .strip_prefix("-Xbootclasspath/a:")
        .or_else(|| arg.strip_prefix("-Xbootclasspath/p:"))
        .or_else(|| arg.strip_prefix("-Xbootclasspath:"))?;
    let entries = std::env::split_paths(rest)
        .filter(|p| !p.as_os_str().is_empty())
        .collect();
    Some(entries)
}

#[derive(Default)]
pub(crate) struct JvmTokensExternalAudit {
    pub records: Vec<(String, String, JvmExternalFileHashState)>,
    pub symlink_entries: Vec<(String, String)>,
    pub javaagent_jars: Vec<PathBuf>,
    pub uncacheable: bool,
    pub saw_class_summary_arg: bool,
}

fn resolve_jvm_token_path(raw: &Path, base_dir: Option<&Path>) -> PathBuf {
    if raw.is_relative() {
        if let Some(base) = base_dir.filter(|b| !b.as_os_str().is_empty()) {
            return base.join(raw);
        }
    }
    raw.to_path_buf()
}

fn inspect_external_file_state(
    file_path: &Path,
    symlink_label: String,
    symlink_entries: &mut Vec<(String, String)>,
    uncacheable: &mut bool,
    allow_missing_without_uncacheable: bool,
) -> JvmExternalFileHashState {
    match fs::symlink_metadata(file_path) {
        Ok(lmeta) if lmeta.file_type().is_symlink() => {
            let target_str = fs::read_link(file_path)
                .map(|p| encode_path_lossless(&p))
                .unwrap_or_else(|e| format!("<unreadable:{e}>"));
            match fs::metadata(file_path) {
                Ok(rm) if rm.is_file() => {
                    symlink_entries.push((symlink_label, format!("file:{target_str}")));
                    match hash_file_sha256_and_exec_bits(file_path) {
                        Ok((digest, exec_bits)) => {
                            JvmExternalFileHashState::Hashed(digest, exec_bits)
                        }
                        Err(_) => {
                            *uncacheable = true;
                            JvmExternalFileHashState::Unreadable
                        }
                    }
                }
                _ => {
                    symlink_entries.push((symlink_label, format!("unresolved:{target_str}")));
                    *uncacheable = true;
                    JvmExternalFileHashState::Missing
                }
            }
        }
        Ok(lmeta) if lmeta.is_file() => match hash_file_sha256_and_exec_bits(file_path) {
            Ok((digest, exec_bits)) => JvmExternalFileHashState::Hashed(digest, exec_bits),
            Err(_) => {
                *uncacheable = true;
                JvmExternalFileHashState::Unreadable
            }
        },
        Ok(_) => {
            *uncacheable = true;
            JvmExternalFileHashState::NonFile
        }
        Err(e) => {
            if !allow_missing_without_uncacheable || e.kind() != std::io::ErrorKind::NotFound {
                *uncacheable = true;
            }
            JvmExternalFileHashState::Missing
        }
    }
}

fn inspect_file_or_dir_into_audit(
    resolved: &Path,
    label_prefix: &str,
    mark_missing_uncacheable: bool,
    audit: &mut JvmTokensExternalAudit,
) {
    let path_str = encode_path_lossless(resolved);
    let walk_dir = |dir_path: &Path, prefix: String, audit: &mut JvmTokensExternalAudit| {
        let mut dir_tree = TreeWalkOutput::default();
        let mut ancestors = Vec::new();
        if let Ok(canon) = fs::canonicalize(dir_path) {
            ancestors.push(canon);
        }
        let mut followed = 0usize;
        if collect_tree_recursive(
            dir_path,
            dir_path,
            &prefix,
            TreeWalkFilter::AllFiles,
            None,
            &mut ancestors,
            &mut followed,
            &mut dir_tree,
        )
        .is_err()
        {
            audit.uncacheable = true;
            audit.records.push((
                format!("{label_prefix}:dir_unreadable"),
                path_str.clone(),
                JvmExternalFileHashState::Unreadable,
            ));
            return;
        }
        audit.uncacheable |= dir_tree.uncacheable;
        audit.symlink_entries.extend(dir_tree.symlink_entries);
        dir_tree.dirs.sort();
        dir_tree.dirs.dedup();
        for dir_rel in dir_tree.dirs {
            audit.records.push((
                format!("{label_prefix}:dir_subdir:{dir_rel}"),
                dir_rel,
                JvmExternalFileHashState::NonFile,
            ));
        }
        dir_tree.files.sort_by(|a, b| a.0.cmp(&b.0));
        if dir_tree.files.is_empty() {
            audit.records.push((
                format!("{label_prefix}:dir_empty"),
                path_str.clone(),
                JvmExternalFileHashState::NonFile,
            ));
            return;
        }
        let hashed: Vec<(String, PathBuf, Result<([u8; 32], u32)>)> = dir_tree
            .files
            .into_par_iter()
            .map(|(rel, p)| {
                let res = hash_file_sha256_and_exec_bits(&p);
                (rel, p, res)
            })
            .collect();
        for (rel, p, res) in hashed {
            match res {
                Ok((digest, exec_bits)) => audit.records.push((
                    format!("{label_prefix}:dir_file:{rel}"),
                    encode_path_lossless(&p),
                    JvmExternalFileHashState::Hashed(digest, exec_bits),
                )),
                Err(_) => {
                    audit.uncacheable = true;
                    audit.records.push((
                        format!("{label_prefix}:dir_file:{rel}"),
                        encode_path_lossless(&p),
                        JvmExternalFileHashState::Unreadable,
                    ));
                }
            }
        }
    };

    match fs::symlink_metadata(resolved) {
        Ok(lmeta) if lmeta.file_type().is_symlink() => {
            let target_str = fs::read_link(resolved)
                .map(|p| encode_path_lossless(&p))
                .unwrap_or_else(|e| format!("<unreadable:{e}>"));
            match fs::metadata(resolved) {
                Ok(rm) if rm.is_file() => {
                    audit
                        .symlink_entries
                        .push((format!("{label_prefix}:symlink"), format!("file:{target_str}")));
                    let state = match hash_file_sha256_and_exec_bits(resolved) {
                        Ok((d, exec_bits)) => JvmExternalFileHashState::Hashed(d, exec_bits),
                        Err(_) => {
                            audit.uncacheable = true;
                            JvmExternalFileHashState::Unreadable
                        }
                    };
                    audit
                        .records
                        .push((format!("{label_prefix}:file"), path_str, state));
                }
                Ok(rm) if rm.is_dir() => {
                    audit
                        .symlink_entries
                        .push((format!("{label_prefix}:symlink"), format!("dir:{target_str}")));
                    walk_dir(resolved, format!("{label_prefix}:dir:"), audit);
                }
                _ => {
                    audit.symlink_entries.push((
                        format!("{label_prefix}:symlink"),
                        format!("unresolved:{target_str}"),
                    ));
                    audit.uncacheable = true;
                    audit.records.push((
                        format!("{label_prefix}:broken_symlink"),
                        path_str,
                        JvmExternalFileHashState::Missing,
                    ));
                }
            }
        }
        Ok(lmeta) if lmeta.is_file() => {
            let state = match hash_file_sha256_and_exec_bits(resolved) {
                Ok((d, exec_bits)) => JvmExternalFileHashState::Hashed(d, exec_bits),
                Err(_) => {
                    audit.uncacheable = true;
                    JvmExternalFileHashState::Unreadable
                }
            };
            audit
                .records
                .push((format!("{label_prefix}:file"), path_str, state));
        }
        Ok(lmeta) if lmeta.is_dir() => {
            walk_dir(resolved, format!("{label_prefix}:dir:"), audit);
        }
        Ok(_) => {
            audit.uncacheable = true;
            audit.records.push((
                format!("{label_prefix}:nonfile"),
                path_str,
                JvmExternalFileHashState::NonFile,
            ));
        }
        Err(e) => {
            if mark_missing_uncacheable || e.kind() != std::io::ErrorKind::NotFound {
                audit.uncacheable = true;
            }
            audit.records.push((
                format!("{label_prefix}:missing"),
                path_str,
                JvmExternalFileHashState::Missing,
            ));
        }
    }
}

const MAX_JVM_ARGFILE_EXPANSION_DEPTH: usize = 64;

fn split_jvm_path_list(val: &str) -> Vec<PathBuf> {
    std::env::split_paths(val)
        .filter(|p| !p.as_os_str().is_empty())
        .collect()
}

fn inline_module_path_arg(arg: &str) -> Option<(&'static str, Vec<PathBuf>)> {
    let (kind, rest) = arg
        .strip_prefix("--module-path=")
        .map(|v| ("module_path", v))
        .or_else(|| {
            arg.strip_prefix("--upgrade-module-path=")
                .map(|v| ("upgrade_module_path", v))
        })?;
    Some((kind, split_jvm_path_list(rest)))
}

fn two_token_module_path_kind(arg: &str) -> Option<&'static str> {
    match arg {
        "--module-path" | "-p" => Some("module_path"),
        "--upgrade-module-path" => Some("upgrade_module_path"),
        _ => None,
    }
}

fn split_patch_module_spec(spec: &str) -> Option<(&str, Vec<PathBuf>)> {
    let (module, paths) = spec.split_once('=')?;
    let module = module.trim();
    if module.is_empty() {
        return None;
    }
    Some((module, split_jvm_path_list(paths)))
}

fn inspect_patch_module_spec_into_audit(
    spec: &str,
    raw_token: &str,
    label_prefix: &str,
    base_dir: Option<&Path>,
    allow_missing_without_uncacheable: bool,
    audit: &mut JvmTokensExternalAudit,
) {
    let Some((module, pm_entries)) = split_patch_module_spec(spec) else {
        if !allow_missing_without_uncacheable {
            audit.uncacheable = true;
        }
        audit.records.push((
            format!("{label_prefix}:invalid"),
            raw_token.to_string(),
            JvmExternalFileHashState::Missing,
        ));
        return;
    };
    if pm_entries.is_empty() {
        if !allow_missing_without_uncacheable {
            audit.uncacheable = true;
        }
        audit.records.push((
            format!("{label_prefix}:empty"),
            raw_token.to_string(),
            JvmExternalFileHashState::Missing,
        ));
        return;
    }
    for (midx, raw_entry) in pm_entries.iter().enumerate() {
        let resolved = resolve_jvm_token_path(raw_entry, base_dir);
        inspect_file_or_dir_into_audit(
            &resolved,
            &format!("{label_prefix}:{module}:{midx}"),
            !allow_missing_without_uncacheable,
            audit,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn inspect_jvm_options_file_into_audit(
    resolved_file: &Path,
    kind_tag: &str,
    nested_scope_tag: &str,
    scope_prefix: &str,
    idx: usize,
    base_dir: Option<&Path>,
    ignore_rewind_cp_argfile: bool,
    allow_missing_without_uncacheable: bool,
    active_argfiles: &mut Vec<PathBuf>,
    expanded_argfiles: &mut HashSet<PathBuf>,
    audit: &mut JvmTokensExternalAudit,
) {
    let path_str = encode_path_lossless(resolved_file);
    let label = format!("{scope_prefix}:{idx}:{kind_tag}");
    let state = inspect_external_file_state(
        resolved_file,
        format!("{label}:{path_str}"),
        &mut audit.symlink_entries,
        &mut audit.uncacheable,
        allow_missing_without_uncacheable,
    );
    audit.records.push((label.clone(), path_str.clone(), state));

    if matches!(state, JvmExternalFileHashState::Hashed(..)) {
        let canon = fs::canonicalize(resolved_file)
            .unwrap_or_else(|_| lexical_normalize_path(resolved_file.to_path_buf()));
        if active_argfiles.contains(&canon) {
            audit.uncacheable = true;
            audit.records.push((
                format!("{label}:cycle"),
                path_str,
                JvmExternalFileHashState::Unreadable,
            ));
            return;
        }
        if active_argfiles.len() >= MAX_JVM_ARGFILE_EXPANSION_DEPTH {
            audit.uncacheable = true;
            audit.records.push((
                format!("{label}:depth_limit"),
                path_str,
                JvmExternalFileHashState::Unreadable,
            ));
            return;
        }
        if expanded_argfiles.insert(canon.clone()) {
            match fs::read(resolved_file) {
                Ok(bytes) => {
                    let nested = parse_java_argfile_tokens(&String::from_utf8_lossy(&bytes));
                    active_argfiles.push(canon);
                    inspect_jvm_tokens_recursive(
                        &nested,
                        &format!("{scope_prefix}:{idx}:{nested_scope_tag}"),
                        base_dir,
                        ignore_rewind_cp_argfile,
                        allow_missing_without_uncacheable,
                        active_argfiles,
                        expanded_argfiles,
                        audit,
                    );
                    active_argfiles.pop();
                }
                Err(_) => {
                    audit.uncacheable = true;
                    audit.records.push((
                        format!("{label}:unreadable"),
                        path_str,
                        JvmExternalFileHashState::Unreadable,
                    ));
                }
            }
        }
    }
}

fn inspect_jvm_tokens_recursive(
    tokens: &[String],
    scope_prefix: &str,
    base_dir: Option<&Path>,
    ignore_rewind_cp_argfile: bool,
    allow_missing_without_uncacheable: bool,
    active_argfiles: &mut Vec<PathBuf>,
    expanded_argfiles: &mut HashSet<PathBuf>,
    audit: &mut JvmTokensExternalAudit,
) {
    let mut idx = 0usize;
    while idx < tokens.len() {
        let arg = &tokens[idx];
        let is_user_argfile = if ignore_rewind_cp_argfile {
            crate::runner::non_rewind_argfile_path(arg).map(|p| resolve_jvm_token_path(p, base_dir))
        } else {
            arg.strip_prefix('@')
                .filter(|s| !s.is_empty())
                .map(|s| resolve_jvm_token_path(Path::new(s), base_dir))
        };

        if let Some(resolved_argfile) = is_user_argfile {
            inspect_jvm_options_file_into_audit(
                &resolved_argfile,
                "argfile",
                "@",
                scope_prefix,
                idx,
                base_dir,
                ignore_rewind_cp_argfile,
                allow_missing_without_uncacheable,
                active_argfiles,
                expanded_argfiles,
                audit,
            );
            idx += 1;
        } else if arg.starts_with("-XX:VMOptionsFile=") {
            let Some(vm_opts_path) = vm_options_file_path(arg) else {
                if !allow_missing_without_uncacheable {
                    audit.uncacheable = true;
                }
                audit.records.push((
                    format!("{scope_prefix}:{idx}:vm_options_file"),
                    String::new(),
                    JvmExternalFileHashState::Missing,
                ));
                idx += 1;
                continue;
            };
            let resolved = resolve_jvm_token_path(vm_opts_path, base_dir);
            inspect_jvm_options_file_into_audit(
                &resolved,
                "vm_options_file",
                "vmopts",
                scope_prefix,
                idx,
                base_dir,
                ignore_rewind_cp_argfile,
                allow_missing_without_uncacheable,
                active_argfiles,
                expanded_argfiles,
                audit,
            );
            idx += 1;
        } else if arg.starts_with("-XX:Flags=") {
            let Some(flags_path) = xx_flags_file_path(arg) else {
                if !allow_missing_without_uncacheable {
                    audit.uncacheable = true;
                }
                audit.records.push((
                    format!("{scope_prefix}:{idx}:xx_flags_file"),
                    String::new(),
                    JvmExternalFileHashState::Missing,
                ));
                idx += 1;
                continue;
            };
            let resolved = resolve_jvm_token_path(flags_path, base_dir);
            let path_str = encode_path_lossless(&resolved);
            let state = inspect_external_file_state(
                &resolved,
                format!("{scope_prefix}:{idx}:xx_flags_file:{path_str}"),
                &mut audit.symlink_entries,
                &mut audit.uncacheable,
                allow_missing_without_uncacheable,
            );
            audit.records.push((
                format!("{scope_prefix}:{idx}:xx_flags_file"),
                path_str,
                state,
            ));
            idx += 1;
        } else if arg.starts_with("-javaagent:") {
            let Some(jar_path) = crate::runner::javaagent_jar_path(arg) else {
                if !allow_missing_without_uncacheable {
                    audit.uncacheable = true;
                }
                audit.records.push((
                    format!("{scope_prefix}:{idx}:javaagent"),
                    String::new(),
                    JvmExternalFileHashState::Missing,
                ));
                idx += 1;
                continue;
            };
            let resolved = resolve_jvm_token_path(jar_path, base_dir);
            let path_str = encode_path_lossless(&resolved);
            let state = inspect_external_file_state(
                &resolved,
                format!("{scope_prefix}:{idx}:javaagent:{path_str}"),
                &mut audit.symlink_entries,
                &mut audit.uncacheable,
                allow_missing_without_uncacheable,
            );
            let is_hashed = matches!(state, JvmExternalFileHashState::Hashed(..));
            audit
                .records
                .push((format!("{scope_prefix}:{idx}:javaagent"), path_str, state));
            if is_hashed {
                audit.javaagent_jars.push(resolved);
            }
            idx += 1;
        } else if arg.starts_with("-agentpath:") {
            let Some(lib_path) = agentpath_lib_path(arg) else {
                if !allow_missing_without_uncacheable {
                    audit.uncacheable = true;
                }
                audit.records.push((
                    format!("{scope_prefix}:{idx}:agentpath"),
                    String::new(),
                    JvmExternalFileHashState::Missing,
                ));
                idx += 1;
                continue;
            };
            let resolved = resolve_jvm_token_path(lib_path, base_dir);
            let path_str = encode_path_lossless(&resolved);
            let state = inspect_external_file_state(
                &resolved,
                format!("{scope_prefix}:{idx}:agentpath:{path_str}"),
                &mut audit.symlink_entries,
                &mut audit.uncacheable,
                allow_missing_without_uncacheable,
            );
            audit
                .records
                .push((format!("{scope_prefix}:{idx}:agentpath"), path_str, state));
            idx += 1;
        } else if let Some(bcp_entries) = bootclasspath_entries(arg) {
            if bcp_entries.is_empty() {
                if !allow_missing_without_uncacheable {
                    audit.uncacheable = true;
                }
                audit.records.push((
                    format!("{scope_prefix}:{idx}:bootclasspath:empty"),
                    arg.clone(),
                    JvmExternalFileHashState::Missing,
                ));
            } else {
                for (bidx, raw_entry) in bcp_entries.iter().enumerate() {
                    let resolved = resolve_jvm_token_path(raw_entry, base_dir);
                    inspect_file_or_dir_into_audit(
                        &resolved,
                        &format!("{scope_prefix}:{idx}:bootclasspath:{bidx}"),
                        !allow_missing_without_uncacheable,
                        audit,
                    );
                }
            }
            idx += 1;
        } else if let Some((kind, mp_entries)) = inline_module_path_arg(arg) {
            if mp_entries.is_empty() {
                if !allow_missing_without_uncacheable {
                    audit.uncacheable = true;
                }
                audit.records.push((
                    format!("{scope_prefix}:{idx}:{kind}:empty"),
                    arg.clone(),
                    JvmExternalFileHashState::Missing,
                ));
            } else {
                for (midx, raw_entry) in mp_entries.iter().enumerate() {
                    let resolved = resolve_jvm_token_path(raw_entry, base_dir);
                    inspect_file_or_dir_into_audit(
                        &resolved,
                        &format!("{scope_prefix}:{idx}:{kind}:{midx}"),
                        !allow_missing_without_uncacheable,
                        audit,
                    );
                }
            }
            idx += 1;
        } else if let Some(kind) = two_token_module_path_kind(arg) {
            if let Some(raw_val) = tokens.get(idx + 1) {
                let mp_entries = split_jvm_path_list(raw_val);
                if mp_entries.is_empty() {
                    if !allow_missing_without_uncacheable {
                        audit.uncacheable = true;
                    }
                    audit.records.push((
                        format!("{scope_prefix}:{idx}:{kind}:empty"),
                        raw_val.clone(),
                        JvmExternalFileHashState::Missing,
                    ));
                } else {
                    for (midx, raw_entry) in mp_entries.iter().enumerate() {
                        let resolved = resolve_jvm_token_path(raw_entry, base_dir);
                        inspect_file_or_dir_into_audit(
                            &resolved,
                            &format!("{scope_prefix}:{idx}:{kind}:{midx}"),
                            !allow_missing_without_uncacheable,
                            audit,
                        );
                    }
                }
                idx += 2;
            } else {
                if !allow_missing_without_uncacheable {
                    audit.uncacheable = true;
                }
                audit.records.push((
                    format!("{scope_prefix}:{idx}:{kind}:missing_value"),
                    arg.clone(),
                    JvmExternalFileHashState::Missing,
                ));
                idx += 1;
            }
        } else if let Some(rest) = arg.strip_prefix("--patch-module=") {
            inspect_patch_module_spec_into_audit(
                rest,
                arg,
                &format!("{scope_prefix}:{idx}:patch_module"),
                base_dir,
                allow_missing_without_uncacheable,
                audit,
            );
            idx += 1;
        } else if arg == "--patch-module" {
            if let Some(raw_val) = tokens.get(idx + 1) {
                inspect_patch_module_spec_into_audit(
                    raw_val,
                    raw_val,
                    &format!("{scope_prefix}:{idx}:patch_module"),
                    base_dir,
                    allow_missing_without_uncacheable,
                    audit,
                );
                idx += 2;
            } else {
                if !allow_missing_without_uncacheable {
                    audit.uncacheable = true;
                }
                audit.records.push((
                    format!("{scope_prefix}:{idx}:patch_module:missing_value"),
                    arg.clone(),
                    JvmExternalFileHashState::Missing,
                ));
                idx += 1;
            }
        } else if arg.starts_with("-Drewind.classSummaryFile=") {
            audit.saw_class_summary_arg = true;
            let Some(summary_path) = crate::runner::class_summary_file_path(arg) else {
                if !allow_missing_without_uncacheable {
                    audit.uncacheable = true;
                }
                audit.records.push((
                    format!("{scope_prefix}:{idx}:classSummaryFile"),
                    String::new(),
                    JvmExternalFileHashState::Missing,
                ));
                idx += 1;
                continue;
            };
            let resolved = resolve_jvm_token_path(summary_path, base_dir);
            let path_str = encode_path_lossless(&resolved);
            let state = inspect_external_file_state(
                &resolved,
                format!("{scope_prefix}:{idx}:classSummaryFile:{path_str}"),
                &mut audit.symlink_entries,
                &mut audit.uncacheable,
                allow_missing_without_uncacheable,
            );
            audit.records.push((
                format!("{scope_prefix}:{idx}:classSummaryFile"),
                path_str,
                state,
            ));
            idx += 1;
        } else {
            idx += 1;
        }
    }
}

fn expand_jar_manifest_classpath_into_audit(
    mut jar_queue: VecDeque<(PathBuf, bool)>,
    label_prefix: &str,
    audit: &mut JvmTokensExternalAudit,
) {
    let mut visited_cp_jars: HashSet<PathBuf> = HashSet::new();
    let mut visited_boot_jars: HashSet<PathBuf> = HashSet::new();
    let mut seen_manifest_targets: HashSet<PathBuf> = HashSet::new();
    let mut manifest_dep_seq = 0usize;
    while let Some((jar_path, is_javaagent)) = jar_queue.pop_front() {
        let jar_key = fs::canonicalize(&jar_path)
            .unwrap_or_else(|_| lexical_normalize_path(jar_path.clone()));
        let need_cp = !visited_cp_jars.contains(&jar_key);
        let need_boot = is_javaagent && !visited_boot_jars.contains(&jar_key);
        if !need_cp && !need_boot {
            continue;
        }
        visited_cp_jars.insert(jar_key.clone());
        if need_boot {
            visited_boot_jars.insert(jar_key.clone());
        }
        if visited_cp_jars.len() > 4096 {
            audit.uncacheable = true;
            break;
        }
        let manifest_bytes = match read_jar_manifest_bytes(&jar_path) {
            Ok(JarManifestRead::Found(bytes)) => bytes,
            Ok(JarManifestRead::Absent) => continue,
            Ok(JarManifestRead::CorruptOrUnsupported) | Err(_) => {
                audit.uncacheable = true;
                continue;
            }
        };
        let (cp_tokens, manifest_uncacheable) =
            parse_manifest_classpath_entries(&manifest_bytes, need_cp, need_boot);
        if manifest_uncacheable {
            audit.uncacheable = true;
        }
        for token in cp_tokens {
            for target in resolve_manifest_classpath_targets(&jar_path, &jar_key, &token) {
                let seq = manifest_dep_seq;
                manifest_dep_seq += 1;
                match target {
                    ManifestClasspathTarget::UncacheableRemoteOrInvalid => {
                        audit.uncacheable = true;
                        audit.records.push((
                            format!("{label_prefix}:{seq}:invalid"),
                            token.clone(),
                            JvmExternalFileHashState::Unreadable,
                        ));
                    }
                    ManifestClasspathTarget::Local(dep_path) => {
                        let target_key =
                            fs::canonicalize(&dep_path).unwrap_or_else(|_| dep_path.clone());
                        if !seen_manifest_targets.insert(target_key) {
                            continue;
                        }
                        let before = audit.records.len();
                        inspect_file_or_dir_into_audit(
                            &dep_path,
                            &format!("{label_prefix}:{seq}"),
                            false,
                            audit,
                        );
                        let is_existing_file = audit.records[before..]
                            .iter()
                            .any(|(tag, _, state)| {
                                tag.ends_with(":file")
                                    && !matches!(state, JvmExternalFileHashState::Missing)
                            });
                        if is_existing_file {
                            jar_queue.push_back((dep_path, false));
                        }
                    }
                }
            }
        }
    }
}

fn inspect_jvm_tokens_external_inputs_inner(
    tokens: &[String],
    base_dir: Option<&Path>,
    ignore_rewind_cp_argfile: bool,
    allow_missing_without_uncacheable: bool,
    expand_javaagent_manifests: bool,
) -> JvmTokensExternalAudit {
    let mut active = Vec::new();
    let mut expanded = HashSet::new();
    let mut audit = JvmTokensExternalAudit::default();
    inspect_jvm_tokens_recursive(
        tokens,
        "jvmarg",
        base_dir,
        ignore_rewind_cp_argfile,
        allow_missing_without_uncacheable,
        &mut active,
        &mut expanded,
        &mut audit,
    );
    if expand_javaagent_manifests && !audit.javaagent_jars.is_empty() {
        let queue: VecDeque<(PathBuf, bool)> = audit
            .javaagent_jars
            .iter()
            .cloned()
            .map(|p| (p, true))
            .collect();
        expand_jar_manifest_classpath_into_audit(queue, "agent_manifest", &mut audit);
    }
    audit
}

pub(crate) fn inspect_jvm_tokens_external_inputs(
    tokens: &[String],
    base_dir: Option<&Path>,
    ignore_rewind_cp_argfile: bool,
    allow_missing_without_uncacheable: bool,
) -> JvmTokensExternalAudit {
    inspect_jvm_tokens_external_inputs_inner(
        tokens,
        base_dir,
        ignore_rewind_cp_argfile,
        allow_missing_without_uncacheable,
        true,
    )
}

pub(crate) fn feed_jvm_audit_into_hasher(hasher: &mut Sha256, audit: &JvmTokensExternalAudit) {
    for (tag, path_str, state) in &audit.records {
        hasher.update(b"jvm_ext\0");
        hasher.update(tag.as_bytes());
        hasher.update(b"\0");
        hasher.update(path_str.as_bytes());
        hasher.update(b"\0");
        match state {
            JvmExternalFileHashState::Hashed(d, exec_bits) => {
                hasher.update(b"1:");
                hasher.update(d);
                hasher.update(exec_bits.to_le_bytes());
            }
            JvmExternalFileHashState::Missing => hasher.update(b"0:missing"),
            JvmExternalFileHashState::Unreadable => hasher.update(b"0:unreadable"),
            JvmExternalFileHashState::NonFile => hasher.update(b"0:nonfile"),
        }
        hasher.update(b"\0");
    }
}

fn is_java_classpath_wildcard(entry: &Path) -> bool {
    entry == Path::new("*") || entry.file_name() == Some(OsStr::new("*"))
}

fn java_classpath_wildcard_dir(entry: &Path) -> PathBuf {
    entry
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn is_java_wildcard_jar(path: &Path) -> bool {
    path.extension()
        .and_then(|s| s.to_str())
        .is_some_and(|ext| matches!(ext, "jar" | "JAR"))
}

pub fn hash_jvm_inputs(
    agent_jar: &Path,
    classpath_entries: &[PathBuf],
    runtime_version: &str,
    target: &str,
    max_steps: u64,
    timeout_virtual_ns: u64,
    jvm_args: &[String],
) -> Result<String> {
    hash_jvm_inputs_with_host(
        agent_jar,
        classpath_entries,
        runtime_version,
        target,
        max_steps,
        timeout_virtual_ns,
        jvm_args,
        DEFAULT_VIRTUAL_CPUS,
        DEFAULT_TIMEZONE,
        DEFAULT_LOCALE,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn hash_jvm_inputs_with_host(
    agent_jar: &Path,
    classpath_entries: &[PathBuf],
    runtime_version: &str,
    target: &str,
    max_steps: u64,
    timeout_virtual_ns: u64,
    jvm_args: &[String],
    virtual_cpus: u32,
    timezone: &str,
    locale: &str,
) -> Result<String> {
    hash_jvm_inputs_with_config(
        agent_jar,
        classpath_entries,
        runtime_version,
        target,
        max_steps,
        timeout_virtual_ns,
        jvm_args,
        virtual_cpus,
        timezone,
        locale,
        &PerturbationConfig::default(),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn hash_jvm_inputs_with_config(
    agent_jar: &Path,
    classpath_entries: &[PathBuf],
    runtime_version: &str,
    target: &str,
    max_steps: u64,
    timeout_virtual_ns: u64,
    jvm_args: &[String],
    virtual_cpus: u32,
    timezone: &str,
    locale: &str,
    perturbations: &PerturbationConfig,
) -> Result<String> {
    hash_jvm_inputs_with_config_in(
        agent_jar,
        classpath_entries,
        runtime_version,
        target,
        max_steps,
        timeout_virtual_ns,
        jvm_args,
        virtual_cpus,
        timezone,
        locale,
        perturbations,
        None,
    )
}

/// Same as [`hash_jvm_inputs_with_config`], resolving relative JVM input tokens (such as
/// `-javaagent:`, `-agentpath:`, `-Xbootclasspath*`, `-XX:VMOptionsFile=`, `-XX:Flags=`, and
/// nested `@argfile` references) against `work_dir` when provided.
#[allow(clippy::too_many_arguments)]
pub fn hash_jvm_inputs_with_config_in(
    agent_jar: &Path,
    classpath_entries: &[PathBuf],
    runtime_version: &str,
    target: &str,
    max_steps: u64,
    timeout_virtual_ns: u64,
    jvm_args: &[String],
    virtual_cpus: u32,
    timezone: &str,
    locale: &str,
    perturbations: &PerturbationConfig,
    work_dir: Option<&Path>,
) -> Result<String> {
    let (agent_digest, agent_exec_bits) = hash_file_sha256_and_exec_bits(agent_jar)
        .with_context(|| format!("failed to hash agent jar {}", agent_jar.display()))?;

    let mut items: Vec<(String, Option<PathBuf>)> = Vec::new();
    let mut cp_dirs: Vec<String> = Vec::new();
    let mut classpath_jar_queue: VecDeque<PathBuf> = VecDeque::new();
    let mut symlink_entries: Vec<(String, String)> = Vec::new();
    let mut uncacheable = false;

    for (idx, entry) in classpath_entries.iter().enumerate() {
        if is_java_classpath_wildcard(entry) {
            let dir = java_classpath_wildcard_dir(entry);
            if fs::symlink_metadata(&dir).is_ok_and(|m| m.file_type().is_symlink()) {
                let target_str = fs::read_link(&dir)
                    .map(|p| encode_path_lossless(&p))
                    .unwrap_or_else(|e| format!("<unreadable:{e}>"));
                symlink_entries.push((format!("cp:{idx}:wildcard_dir"), target_str));
            }
            if !dir.is_dir() {
                items.push((
                    format!("cp:{idx}:wildcard_unexpanded:{}", encode_path_lossless(entry)),
                    None,
                ));
                uncacheable = true;
                continue;
            }
            let Ok(rd) = fs::read_dir(&dir) else {
                items.push((
                    format!("cp:{idx}:wildcard_unexpanded:{}", encode_path_lossless(entry)),
                    None,
                ));
                uncacheable = true;
                continue;
            };
            let mut jars: Vec<(String, PathBuf)> = Vec::new();
            for sub in rd {
                let Ok(sub) = sub else {
                    uncacheable = true;
                    continue;
                };
                let sub_path = sub.path();
                if !is_java_wildcard_jar(&sub_path) {
                    continue;
                }
                let jar_name = encode_path_component_lossless(&sub.file_name());
                let Ok(ft) = sub.file_type() else {
                    uncacheable = true;
                    continue;
                };
                if ft.is_symlink() {
                    let target_str = fs::read_link(&sub_path)
                        .map(|p| encode_path_lossless(&p))
                        .unwrap_or_else(|e| format!("<unreadable:{e}>"));
                    match fs::metadata(&sub_path) {
                        Ok(rm) if rm.is_file() => {
                            symlink_entries.push((
                                format!("cp:{idx}:wildcard_symlink:{jar_name}"),
                                format!("file:{target_str}"),
                            ));
                            jars.push((jar_name, sub_path));
                        }
                        _ => {
                            symlink_entries.push((
                                format!("cp:{idx}:wildcard_symlink:{jar_name}"),
                                format!("unresolved:{target_str}"),
                            ));
                            uncacheable = true;
                        }
                    }
                } else if ft.is_file() {
                    jars.push((jar_name, sub_path));
                }
            }
            jars.sort_by(|a, b| a.0.cmp(&b.0));
            if jars.is_empty() {
                items.push((
                    format!("cp:{idx}:wildcard_empty:{}", encode_path_lossless(entry)),
                    None,
                ));
            } else {
                for (jar_name, jar_path) in jars {
                    classpath_jar_queue.push_back(jar_path.clone());
                    items.push((format!("cp:{idx}:wildcard:{jar_name}"), Some(jar_path)));
                }
            }
            continue;
        }

        let lmeta = fs::symlink_metadata(entry);
        let is_entry_symlink = lmeta
            .as_ref()
            .is_ok_and(|m| m.file_type().is_symlink());
        if is_entry_symlink {
            let target_str = fs::read_link(entry)
                .map(|p| encode_path_lossless(&p))
                .unwrap_or_else(|e| format!("<unreadable:{e}>"));
            let name = entry
                .file_name()
                .map(encode_path_component_lossless)
                .unwrap_or_else(|| encode_path_lossless(entry));
            match fs::metadata(entry) {
                Ok(rm) if rm.is_file() => {
                    symlink_entries.push((format!("cp:{idx}:entry:{name}"), format!("file:{target_str}")));
                    classpath_jar_queue.push_back(entry.clone());
                    items.push((format!("cp:{idx}:file:{name}"), Some(entry.clone())));
                }
                Ok(rm) if rm.is_dir() => {
                    symlink_entries.push((format!("cp:{idx}:entry:{name}"), format!("dir:{target_str}")));
                    let mut dir_tree = TreeWalkOutput::default();
                    let mut ancestors = Vec::new();
                    if let Ok(canon) = fs::canonicalize(entry) {
                        ancestors.push(canon);
                    }
                    let mut followed = 0usize;
                    collect_tree_recursive(
                        entry,
                        entry,
                        &format!("cp:{idx}:dir:"),
                        TreeWalkFilter::AllFiles,
                        None,
                        &mut ancestors,
                        &mut followed,
                        &mut dir_tree,
                    )?;
                    uncacheable |= dir_tree.uncacheable;
                    symlink_entries.extend(dir_tree.symlink_entries);
                    dir_tree.files.sort_by(|a, b| a.0.cmp(&b.0));
                    for (label, path) in dir_tree.files {
                        items.push((label, Some(path)));
                    }
                    dir_tree.dirs.sort();
                    dir_tree.dirs.dedup();
                    cp_dirs.extend(dir_tree.dirs);
                }
                _ => {
                    symlink_entries.push((format!("cp:{idx}:entry:{name}"), format!("unresolved:{target_str}")));
                    items.push((
                        format!("cp:{idx}:broken_symlink:{}", encode_path_lossless(entry)),
                        None,
                    ));
                    uncacheable = true;
                }
            }
            continue;
        }

        if entry.is_file() {
            let name = entry
                .file_name()
                .map(encode_path_component_lossless)
                .unwrap_or_else(|| encode_path_lossless(entry));
            classpath_jar_queue.push_back(entry.clone());
            items.push((format!("cp:{idx}:file:{name}"), Some(entry.clone())));
        } else if entry.is_dir() {
            let mut dir_tree = TreeWalkOutput::default();
            let mut ancestors = Vec::new();
            if let Ok(canon) = fs::canonicalize(entry) {
                ancestors.push(canon);
            }
            let mut followed = 0usize;
            collect_tree_recursive(
                entry,
                entry,
                &format!("cp:{idx}:dir:"),
                TreeWalkFilter::AllFiles,
                None,
                &mut ancestors,
                &mut followed,
                &mut dir_tree,
            )?;
            uncacheable |= dir_tree.uncacheable;
            symlink_entries.extend(dir_tree.symlink_entries);
            dir_tree.files.sort_by(|a, b| a.0.cmp(&b.0));
            for (label, path) in dir_tree.files {
                items.push((label, Some(path)));
            }
            dir_tree.dirs.sort();
            dir_tree.dirs.dedup();
            cp_dirs.extend(dir_tree.dirs);
        } else {
            items.push((
                format!("cp:{idx}:missing:{}", encode_path_lossless(entry)),
                None,
            ));
        }
    }

    let hashed_items: Result<Vec<(String, Option<([u8; 32], u32)>)>> = items
        .into_par_iter()
        .map(|(label, path_opt)| match path_opt {
            Some(path) if path.is_file() => Ok((label, Some(hash_file_sha256_and_exec_bits(&path)?))),
            _ => Ok((label, None)),
        })
        .collect();
    let hashed_items = hashed_items?;

    let jvm_audit =
        inspect_jvm_tokens_external_inputs_inner(jvm_args, work_dir, true, false, false);
    uncacheable |= jvm_audit.uncacheable;
    symlink_entries.extend(jvm_audit.symlink_entries.iter().cloned());

    // Recursively expand JAR `META-INF/MANIFEST.MF` `Class-Path` (and `Boot-Class-Path` on
    // Java agent JARs) dependencies across classpath, primary agent JAR, and any `-javaagent:`
    // JARs (including inside `@argfile`s and `-XX:VMOptionsFile=`).
    let mut manifest_queue: VecDeque<(PathBuf, bool)> = VecDeque::new();
    manifest_queue.push_back((agent_jar.to_path_buf(), true));
    for agent_dep in &jvm_audit.javaagent_jars {
        manifest_queue.push_back((agent_dep.clone(), true));
    }
    for cp_jar in classpath_jar_queue {
        manifest_queue.push_back((cp_jar, false));
    }
    let mut manifest_audit = JvmTokensExternalAudit::default();
    expand_jar_manifest_classpath_into_audit(
        manifest_queue,
        "cp_manifest",
        &mut manifest_audit,
    );
    uncacheable |= manifest_audit.uncacheable;
    symlink_entries.extend(manifest_audit.symlink_entries.iter().cloned());

    symlink_entries.sort();
    symlink_entries.dedup();

    let mut hasher = Sha256::new();
    feed_common_header(
        &mut hasher,
        RuntimeKind::Jvm,
        runtime_version,
        target,
        max_steps,
        timeout_virtual_ns,
        virtual_cpus,
        timezone,
        locale,
    );
    hasher.update(b"agent\0");
    hasher.update(agent_digest);
    hasher.update(agent_exec_bits.to_le_bytes());
    for arg in jvm_args {
        hasher.update(b"jvmarg\0");
        hasher.update(arg.as_bytes());
        hasher.update(b"\0");
    }
    feed_jvm_audit_into_hasher(&mut hasher, &jvm_audit);
    if !manifest_audit.records.is_empty() {
        feed_jvm_audit_into_hasher(&mut hasher, &manifest_audit);
    }
    feed_perturbations(&mut hasher, perturbations);
    feed_executor_descriptors_file(&mut hasher, perturbations)?;
    for (label, digest) in hashed_items {
        hasher.update(label.as_bytes());
        hasher.update(b"\0");
        if let Some((d, exec_bits)) = digest {
            hasher.update(d);
            hasher.update(exec_bits.to_le_bytes());
        }
    }
    for dir_label in cp_dirs {
        hasher.update(b"cpdir\0");
        hasher.update(dir_label.as_bytes());
        hasher.update(b"\0");
    }
    for (label, target_info) in symlink_entries {
        hasher.update(b"symlink\0");
        hasher.update(label.as_bytes());
        hasher.update(b"\0");
        hasher.update(target_info.as_bytes());
        hasher.update(b"\0");
    }
    if uncacheable {
        hasher.update(b"uncacheable\0");
    }

    let digest_hex = format!("sha256:{}", hex::encode(hasher.finalize()));
    if uncacheable {
        Ok(format!("{UNCACHEABLE_INPUTS_HASH_PREFIX}{digest_hex}"))
    } else {
        Ok(digest_hex)
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PythonVenvSitePackagesDigest {
    pub digest: String,
    pub uncacheable: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct VenvFileStatKey {
    len: u64,
    modified: SystemTime,
    #[cfg(unix)]
    ctime_sec: i64,
    #[cfg(unix)]
    ctime_nsec: i64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    exec_bits: u32,
}

const VENV_RACY_WINDOW: Duration = Duration::from_secs(3);
const MAX_VENV_STAT_CACHE_ENTRIES: usize = 32_768;

fn racy_clean_venv_stat_key(meta: &fs::Metadata, now: SystemTime) -> Option<VenvFileStatKey> {
    let modified = meta.modified().ok()?;
    let mod_age = now.duration_since(modified).ok()?;
    if mod_age < VENV_RACY_WINDOW {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let ctime_sec = meta.ctime();
        let ctime_nsec = meta.ctime_nsec();
        if ctime_sec < 0 || ctime_nsec < 0 {
            return None;
        }
        let ctime = SystemTime::UNIX_EPOCH
            .checked_add(Duration::new(ctime_sec as u64, ctime_nsec as u32))?;
        let ctime_age = now.duration_since(ctime).ok()?;
        if ctime_age < VENV_RACY_WINDOW {
            return None;
        }
        Some(VenvFileStatKey {
            len: meta.len(),
            modified,
            ctime_sec,
            ctime_nsec,
            ino: meta.ino(),
            exec_bits: meta.permissions().mode() & 0o111,
        })
    }
    #[cfg(not(unix))]
    {
        let _ = (meta, modified);
        None
    }
}

fn hash_venv_file_racy_clean(path: &Path) -> Result<([u8; 32], u32)> {
    static VENV_FILE_HASH_CACHE: OnceLock<Mutex<HashMap<PathBuf, (VenvFileStatKey, [u8; 32])>>> =
        OnceLock::new();

    let meta_opt = fs::metadata(path).ok();
    let cache_key = meta_opt
        .as_ref()
        .and_then(|meta| racy_clean_venv_stat_key(meta, SystemTime::now()));
    if let Some(ref key) = cache_key {
        let cache = VENV_FILE_HASH_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((cached_key, digest)) = guard.get(path) {
            if cached_key == key {
                #[cfg(unix)]
                let exec_bits = key.exec_bits;
                #[cfg(not(unix))]
                let exec_bits = 0u32;
                return Ok((*digest, exec_bits));
            }
        }
    }

    let (digest, exec_bits) = hash_file_sha256_and_exec_bits(path)?;

    if let Some(key) = cache_key {
        let cache = VENV_FILE_HASH_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= MAX_VENV_STAT_CACHE_ENTRIES && !guard.contains_key(path) {
            guard.clear();
        }
        guard.insert(path.to_path_buf(), (key, digest));
    }
    Ok((digest, exec_bits))
}

fn decode_file_url_path(url: &str) -> Option<PathBuf> {
    let rest = url
        .strip_prefix("file://localhost")
        .or_else(|| url.strip_prefix("file://"))?;
    let path_part = rest.split(['?', '#']).next().unwrap_or(rest);
    if path_part.is_empty() {
        return None;
    }
    let s = percent_decode_utf8(path_part)?;
    Some(normalize_decoded_file_url_path(s))
}

fn is_skipped_venv_dir_name(name: &OsStr) -> bool {
    name.to_str().is_some_and(|s| {
        matches!(
            s,
            ".git"
                | ".rewind"
                | ".rewind-rt"
                | ".pytest_cache"
                | ".mypy_cache"
                | ".ruff_cache"
        )
    })
}

fn is_skipped_venv_file(path: &Path) -> bool {
    if path.file_name().is_some_and(|n| n == OsStr::new(".DS_Store")) {
        return true;
    }
    if is_in_pycache_dir(path) && is_pycache_bytecode_ext(path) {
        return !is_active_pycache_bytecode(path);
    }
    false
}

fn is_editable_core_file(path: &Path) -> bool {
    if path.file_name().is_some_and(|n| n == OsStr::new(".DS_Store")) {
        return false;
    }
    if is_active_pycache_bytecode(path) {
        return true;
    }
    if is_python_config_filename(path)
        || path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| matches!(n, "pyproject.toml" | "setup.py" | "uv.lock"))
    {
        return true;
    }
    let in_pycache = path
        .parent()
        .and_then(|p| p.file_name())
        .is_some_and(|n| n == OsStr::new("__pycache__"));
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            (!in_pycache && ext.eq_ignore_ascii_case("pyc"))
                || matches!(
                    ext.to_ascii_lowercase().as_str(),
                    "py" | "pyi" | "pyx" | "pxd" | "so" | "pyd" | "dylib" | "dll" | "sl" | "pth" | "whl" | "zip" | "egg"
                )
        })
}

#[derive(Default)]
struct VenvWalkOutput {
    files: Vec<(String, PathBuf)>,
    dirs: Vec<String>,
    symlink_entries: Vec<(String, String)>,
    pth_files: Vec<PathBuf>,
    egg_link_files: Vec<PathBuf>,
    direct_url_files: Vec<PathBuf>,
    uncacheable: bool,
    data_cap: Option<DataFileCap>,
    data_files: usize,
    data_bytes: u64,
}

impl VenvWalkOutput {
    fn record_editable_file(&mut self, path: &Path, len: u64) -> bool {
        let Some(cap) = self.data_cap else {
            return true;
        };
        if is_editable_core_file(path) {
            return true;
        }
        self.data_files = self.data_files.saturating_add(1);
        self.data_bytes = self.data_bytes.saturating_add(len);
        if self.data_files > cap.max_files || self.data_bytes > cap.max_bytes {
            self.uncacheable = true;
            return false;
        }
        true
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_venv_tree_recursive(
    root: &Path,
    dir: &Path,
    label_prefix: &str,
    editable_mode: bool,
    ancestors: &mut Vec<PathBuf>,
    followed_symlinks: &mut usize,
    out: &mut VenvWalkOutput,
) {
    let mut entries: Vec<fs::DirEntry> = match fs::read_dir(dir) {
        Ok(rd) => {
            let mut v = Vec::new();
            for item in rd {
                match item {
                    Ok(e) => v.push(e),
                    Err(_) => out.uncacheable = true,
                }
            }
            v
        }
        Err(_) => {
            out.uncacheable = true;
            return;
        }
    };
    entries.sort_by_key(|e| e.file_name());

    let in_pycache_dir = dir.file_name().is_some_and(is_pycache_dir_name);

    for entry in entries {
        let name = entry.file_name();
        let path = entry.path();
        let rel = to_posix_relative(root, &path);
        let labelled_rel = format!("{label_prefix}{rel}");
        let Ok(ft) = entry.file_type() else {
            out.uncacheable = true;
            continue;
        };

        let record_special_meta = |p: &Path, out: &mut VenvWalkOutput| {
            if !editable_mode {
                let ext = p.extension().and_then(|e| e.to_str());
                if ext == Some("pth") {
                    out.pth_files.push(p.to_path_buf());
                } else if ext == Some("egg-link") {
                    out.egg_link_files.push(p.to_path_buf());
                } else if p.file_name() == Some(OsStr::new("direct_url.json"))
                    && p.parent().is_some_and(|par| {
                        par.extension().and_then(|e| e.to_str()) == Some("dist-info")
                    })
                {
                    out.direct_url_files.push(p.to_path_buf());
                }
            }
        };

        let skip_dir = |name: &OsStr, path: &Path| -> bool {
            if editable_mode {
                is_excluded_py_name(name) || should_skip_python_target_dir(path)
            } else {
                is_skipped_venv_dir_name(name)
            }
        };

        if ft.is_symlink() {
            let target_str = fs::read_link(&path)
                .map(|p| encode_path_lossless(&p))
                .unwrap_or_else(|e| format!("<unreadable:{e}>"));
            match fs::metadata(&path) {
                Ok(meta) if meta.is_file() => {
                    let include = if editable_mode {
                        !is_ignored_python_project_file(&path)
                    } else {
                        !is_skipped_venv_file(&path)
                    };
                    if include {
                        out.symlink_entries
                            .push((labelled_rel.clone(), format!("file:{target_str}")));
                        if !editable_mode || out.record_editable_file(&path, meta.len()) {
                            out.files.push((labelled_rel, path.clone()));
                            record_special_meta(&path, out);
                        }
                    }
                }
                Ok(meta) if meta.is_dir() => {
                    if skip_dir(&name, &path) {
                        continue;
                    }
                    let Ok(canon) = fs::canonicalize(&path) else {
                        out.symlink_entries
                            .push((labelled_rel, format!("unresolved:{target_str}")));
                        out.uncacheable = true;
                        continue;
                    };
                    if ancestors.contains(&canon) {
                        out.symlink_entries
                            .push((labelled_rel, format!("cycle:{target_str}")));
                        out.uncacheable = true;
                        continue;
                    }
                    if *followed_symlinks >= MAX_SYMLINK_DIR_HOPS {
                        out.symlink_entries
                            .push((labelled_rel, format!("hop_limit:{target_str}")));
                        out.uncacheable = true;
                        continue;
                    }
                    *followed_symlinks += 1;
                    if !is_pycache_dir_name(&name) {
                        out.symlink_entries
                            .push((labelled_rel, format!("dir:{target_str}")));
                    }
                    ancestors.push(canon);
                    collect_venv_tree_recursive(
                        root,
                        &path,
                        label_prefix,
                        editable_mode,
                        ancestors,
                        followed_symlinks,
                        out,
                    );
                    ancestors.pop();
                }
                Ok(_) => {
                    out.symlink_entries
                        .push((labelled_rel, format!("special:{target_str}")));
                    out.uncacheable = true;
                }
                Err(_) => {
                    if (in_pycache_dir && is_pycache_bytecode_ext(&path))
                        || is_pycache_dir_name(&name)
                        || (editable_mode && is_excluded_py_name(&name))
                    {
                        continue;
                    }
                    out.symlink_entries
                        .push((labelled_rel, format!("unresolved:{target_str}")));
                    out.uncacheable = true;
                }
            }
        } else if ft.is_dir() {
            if skip_dir(&name, &path) {
                continue;
            }
            if !is_pycache_dir_name(&name) {
                out.dirs.push(labelled_rel);
            }
            let pushed = match fs::canonicalize(&path) {
                Ok(canon) => {
                    ancestors.push(canon);
                    true
                }
                Err(_) => {
                    out.uncacheable = true;
                    false
                }
            };
            collect_venv_tree_recursive(
                root,
                &path,
                label_prefix,
                editable_mode,
                ancestors,
                followed_symlinks,
                out,
            );
            if pushed {
                ancestors.pop();
            }
        } else if ft.is_file() {
            let include = if editable_mode {
                !is_ignored_python_project_file(&path)
            } else {
                !is_skipped_venv_file(&path)
            };
            if include {
                let allowed = if editable_mode
                    && out.data_cap.is_some()
                    && !is_editable_core_file(&path)
                {
                    match entry.metadata() {
                        Ok(meta) => out.record_editable_file(&path, meta.len()),
                        Err(_) => {
                            out.uncacheable = true;
                            false
                        }
                    }
                } else {
                    true
                };
                if allowed {
                    out.files.push((labelled_rel, path.clone()));
                    record_special_meta(&path, out);
                }
            }
        }
    }
}

fn parse_python_string_literal(input: &str) -> Option<(String, &str)> {
    let quote = *input.as_bytes().first()?;
    if quote != b'\'' && quote != b'"' {
        return None;
    }
    let mut out = String::new();
    let mut iter = input[1..].char_indices();
    while let Some((idx, ch)) = iter.next() {
        if ch == '\\' {
            let (_, esc) = iter.next()?;
            match esc {
                '\\' => out.push('\\'),
                '\'' => out.push('\''),
                '"' => out.push('"'),
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                other => {
                    out.push('\\');
                    out.push(other);
                }
            }
        } else if ch as u32 == quote as u32 {
            let end_byte = 1 + idx + ch.len_utf8();
            return Some((out, &input[end_byte..]));
        } else {
            out.push(ch);
        }
    }
    None
}

fn skip_python_ws_and_comments(mut s: &str) -> &str {
    loop {
        s = s.trim_start();
        if let Some(rest) = s.strip_prefix('#') {
            match rest.find('\n') {
                Some(pos) => s = &rest[pos + 1..],
                None => return "",
            }
        } else {
            return s;
        }
    }
}

fn parse_static_python_string_dict(text: &str, var_name: &str) -> Option<Vec<String>> {
    let mut search_from = 0usize;
    let mut found_body: Option<&str> = None;
    while let Some(rel_idx) = text[search_from..].find(var_name) {
        let abs_idx = search_from + rel_idx;
        let line_start = text[..abs_idx].rfind('\n').map_or(0, |p| p + 1);
        let prefix = text[line_start..abs_idx].trim();
        let after = &text[abs_idx + var_name.len()..];
        let trimmed_after = after.trim_start();
        if prefix.is_empty()
            && (trimmed_after.starts_with('=') || trimmed_after.starts_with(':'))
        {
            let eq_idx = after.find('=')?;
            if after[eq_idx + 1..].starts_with('=') {
                search_from = abs_idx + var_name.len();
                continue;
            }
            let rhs = skip_python_ws_and_comments(&after[eq_idx + 1..]);
            if !rhs.starts_with('{') {
                return None;
            }
            found_body = Some(&rhs[1..]);
            break;
        }
        search_from = abs_idx + var_name.len();
    }

    let Some(mut cur) = found_body else {
        return Some(Vec::new());
    };
    if text[text.len() - cur.len()..].lines().any(|l| {
        let t = l.trim_start();
        t.starts_with(var_name) && t[var_name.len()..].trim_start().starts_with(['=', ':'])
    }) {
        return None;
    }

    let mut values = Vec::new();
    loop {
        cur = skip_python_ws_and_comments(cur);
        if cur.starts_with('}') {
            return Some(values);
        }
        let (_, after_key) = parse_python_string_literal(cur)?;
        let after_key = skip_python_ws_and_comments(after_key);
        let after_colon = after_key.strip_prefix(':')?;
        let after_colon = skip_python_ws_and_comments(after_colon);
        let (val, after_val) = parse_python_string_literal(after_colon)?;
        if val.is_empty() {
            return None;
        }
        values.push(val);
        cur = skip_python_ws_and_comments(after_val);
        if let Some(rest) = cur.strip_prefix(',') {
            cur = rest;
        } else if cur.starts_with('}') {
            return Some(values);
        } else {
            return None;
        }
    }
}

fn resolve_static_editable_finder_targets(sp_root: &Path, trimmed_line: &str) -> Option<Vec<PathBuf>> {
    let after_import = trimmed_line.strip_prefix("import")?;
    if !after_import.starts_with([' ', '\t']) {
        return None;
    }
    let stmt = after_import.trim();
    let (left, right) = stmt.split_once(';')?;
    let mod_name = left.trim();
    if !mod_name.starts_with("__editable__")
        || !mod_name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return None;
    }
    let call_part = right.split('#').next().unwrap_or(right).trim();
    let expected_call = format!("{mod_name}.install()");
    if call_part != expected_call {
        return None;
    }

    let finder_path = sp_root.join(format!("{mod_name}.py"));
    let lmeta = fs::symlink_metadata(&finder_path).ok()?;
    if lmeta.file_type().is_symlink() && !fs::metadata(&finder_path).is_ok_and(|m| m.is_file()) {
        return None;
    }
    if !lmeta.file_type().is_symlink() && !lmeta.is_file() {
        return None;
    }
    let finder_src = fs::read_to_string(&finder_path).ok()?;
    let finder_src = finder_src.strip_prefix('\u{FEFF}').unwrap_or(&finder_src);
    if finder_src.contains("sys.path.")
        || finder_src.contains("addsitedir")
        || finder_src.contains("exec(")
        || finder_src.contains("eval(")
    {
        return None;
    }
    if !finder_src.contains("def install(") || !finder_src.contains("sys.meta_path") {
        return None;
    }
    let mapping = parse_static_python_string_dict(&finder_src, "MAPPING")?;
    let namespaces = parse_static_python_string_dict(&finder_src, "NAMESPACES")?;
    if mapping.is_empty() && namespaces.is_empty() {
        return None;
    }

    let mut targets = Vec::new();
    for raw in mapping.into_iter().chain(namespaces) {
        let p = Path::new(&raw);
        let resolved = if p.is_relative() {
            sp_root.join(p)
        } else {
            p.to_path_buf()
        };
        if resolved.file_name() == Some(OsStr::new("__init__.py")) {
            if let Some(parent) = resolved.parent() {
                targets.push(parent.to_path_buf());
            }
        }
        targets.push(resolved);
    }
    Some(targets)
}

/// Fast, deterministic digest of installed `site-packages` distributions, `.pth`/`.egg-link`
/// files, `*.dist-info/{METADATA,RECORD,direct_url.json}`, and external editable install targets
/// under `venv_dir` for invalidating Python worker pass-cache fingerprints.
pub fn hash_python_venv_site_packages_digest(
    venv_dir: Option<&Path>,
    project_root: Option<&Path>,
    excluded_roots: &[PathBuf],
) -> PythonVenvSitePackagesDigest {
    hash_python_site_packages_digest(venv_dir, &[], project_root, excluded_roots)
}

/// Fast, deterministic digest of installed `site-packages` (venv, system site-packages, and/or
/// user-site) distributions, `.pth`/`.egg-link` files,
/// `*.dist-info/{METADATA,RECORD,direct_url.json}`, and external editable install targets for
/// invalidating Python worker pass-cache fingerprints.
pub fn hash_python_site_packages_digest(
    venv_dir: Option<&Path>,
    extra_site_dirs: &[PathBuf],
    project_root: Option<&Path>,
    excluded_roots: &[PathBuf],
) -> PythonVenvSitePackagesDigest {
    hash_python_site_packages_digest_with_data_cap(
        venv_dir,
        extra_site_dirs,
        project_root,
        excluded_roots,
        MAX_PYTHON_PROJECT_DATA_FILES,
        MAX_PYTHON_PROJECT_DATA_BYTES,
    )
}

fn hash_python_site_packages_digest_with_data_cap(
    venv_dir: Option<&Path>,
    extra_site_dirs: &[PathBuf],
    project_root: Option<&Path>,
    excluded_roots: &[PathBuf],
    max_data_files: usize,
    max_data_bytes: u64,
) -> PythonVenvSitePackagesDigest {
    let mut out = VenvWalkOutput::default();
    let mut sp_candidates: Vec<PathBuf> = Vec::new();

    if let Some(venv) = venv_dir {
        let mut venv_exists = true;
        match fs::symlink_metadata(venv) {
            Ok(lmeta) if lmeta.file_type().is_symlink() => {
                if !fs::metadata(venv).is_ok_and(|m| m.is_dir()) {
                    return PythonVenvSitePackagesDigest {
                        digest: "venv:broken".to_string(),
                        uncacheable: true,
                    };
                }
            }
            Ok(lmeta) if lmeta.is_dir() => {}
            Ok(_) => {
                return PythonVenvSitePackagesDigest {
                    digest: "venv:nondir".to_string(),
                    uncacheable: true,
                };
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if extra_site_dirs.is_empty() {
                    return PythonVenvSitePackagesDigest::default();
                }
                venv_exists = false;
            }
            Err(_) => {
                return PythonVenvSitePackagesDigest {
                    digest: "venv:unreadable".to_string(),
                    uncacheable: true,
                };
            }
        }

        if venv_exists {
            let cfg_path = venv.join("pyvenv.cfg");
            match fs::symlink_metadata(&cfg_path) {
                Ok(lmeta) if lmeta.file_type().is_symlink() => {
                    let target_str = fs::read_link(&cfg_path)
                        .map(|p| encode_path_lossless(&p))
                        .unwrap_or_else(|e| format!("<unreadable:{e}>"));
                    if fs::metadata(&cfg_path).is_ok_and(|m| m.is_file()) {
                        out.symlink_entries
                            .push(("pyvenv.cfg".to_string(), format!("file:{target_str}")));
                        out.files.push(("pyvenv.cfg".to_string(), cfg_path));
                    } else {
                        out.symlink_entries
                            .push(("pyvenv.cfg".to_string(), format!("unresolved:{target_str}")));
                        out.uncacheable = true;
                    }
                }
                Ok(lmeta) if lmeta.is_file() => {
                    out.files.push(("pyvenv.cfg".to_string(), cfg_path));
                }
                Ok(_) => out.uncacheable = true,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => out.uncacheable = true,
            }

            for sp_name in ["site-packages", "dist-packages"] {
                sp_candidates.push(venv.join(sp_name));
            }
            for lib_name in ["lib", "lib64", "Lib"] {
                let lib_dir = venv.join(lib_name);
                for sp_name in ["site-packages", "dist-packages"] {
                    sp_candidates.push(lib_dir.join(sp_name));
                }
                match fs::symlink_metadata(&lib_dir) {
                    Ok(_) => match fs::read_dir(&lib_dir) {
                        Ok(rd) => {
                            for entry in rd {
                                let Ok(entry) = entry else {
                                    out.uncacheable = true;
                                    continue;
                                };
                                let fname = entry.file_name();
                                let fname_bytes = fname.as_encoded_bytes();
                                if fname_bytes.starts_with(b"python") || fname_bytes.starts_with(b"pypy") {
                                    for sp_name in ["site-packages", "dist-packages"] {
                                        sp_candidates.push(entry.path().join(sp_name));
                                    }
                                }
                            }
                        }
                        Err(_) => out.uncacheable = true,
                    },
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => out.uncacheable = true,
                }
            }
        }
    } else if extra_site_dirs.is_empty() {
        return PythonVenvSitePackagesDigest::default();
    }

    sp_candidates.extend(extra_site_dirs.iter().cloned());

    let mut seen_sp: HashSet<PathBuf> = HashSet::new();
    let mut sp_roots: Vec<PathBuf> = Vec::new();
    for cand in sp_candidates {
        let lmeta = match fs::symlink_metadata(&cand) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => {
                out.uncacheable = true;
                continue;
            }
        };
        if lmeta.file_type().is_symlink() {
            let target_str = fs::read_link(&cand)
                .map(|p| encode_path_lossless(&p))
                .unwrap_or_else(|e| format!("<unreadable:{e}>"));
            if !fs::metadata(&cand).is_ok_and(|m| m.is_dir()) {
                out.symlink_entries.push((
                    format!("sp_root:{}", encode_path_lossless(&cand)),
                    format!("unresolved:{target_str}"),
                ));
                out.uncacheable = true;
                continue;
            }
            out.symlink_entries.push((
                format!("sp_root:{}", encode_path_lossless(&cand)),
                format!("dir:{target_str}"),
            ));
        } else if !lmeta.is_dir() {
            out.uncacheable = true;
            continue;
        }
        match fs::canonicalize(&cand) {
            Ok(canon) if seen_sp.insert(canon.clone()) => sp_roots.push(canon),
            Ok(_) => {}
            Err(_) => out.uncacheable = true,
        }
    }
    sp_roots.sort();

    if sp_roots.is_empty() && out.files.is_empty() && out.symlink_entries.is_empty() && !out.uncacheable {
        return PythonVenvSitePackagesDigest::default();
    }

    let mut sp_root_for_meta: Vec<(PathBuf, PathBuf)> = Vec::new();
    for (idx, sp_root) in sp_roots.iter().enumerate() {
        let before_pth = out.pth_files.len();
        let before_egg = out.egg_link_files.len();
        let mut ancestors = vec![sp_root.clone()];
        let mut followed = 0usize;
        collect_venv_tree_recursive(
            sp_root,
            sp_root,
            &format!("sp:{idx}:"),
            false,
            &mut ancestors,
            &mut followed,
            &mut out,
        );
        for p in &out.pth_files[before_pth..] {
            sp_root_for_meta.push((sp_root.clone(), p.clone()));
        }
        for p in &out.egg_link_files[before_egg..] {
            sp_root_for_meta.push((sp_root.clone(), p.clone()));
        }
    }

    // Collect editable install targets from `.pth`, `.egg-link`, and `*.dist-info/direct_url.json`.
    let mut raw_editable_targets: Vec<PathBuf> = Vec::new();
    for (sp_root, pth_path) in &sp_root_for_meta {
        let Ok(text) = fs::read_to_string(pth_path) else {
            out.uncacheable = true;
            continue;
        };
        let text = text.strip_prefix('\u{FEFF}').unwrap_or(&text);
        let is_egg_link = pth_path.extension().and_then(|e| e.to_str()) == Some("egg-link");
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if !is_egg_link && (trimmed.starts_with("import ") || trimmed.starts_with("import\t")) {
                if let Some(targets) = resolve_static_editable_finder_targets(sp_root, trimmed) {
                    raw_editable_targets.extend(targets);
                } else {
                    out.uncacheable = true;
                }
                continue;
            }
            let p = Path::new(trimmed);
            raw_editable_targets.push(if p.is_relative() {
                sp_root.join(p)
            } else {
                p.to_path_buf()
            });
            if is_egg_link {
                break;
            }
        }
    }
    for direct_url_path in &out.direct_url_files {
        let Ok(text) = fs::read_to_string(direct_url_path) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        let is_editable = val
            .get("dir_info")
            .and_then(|d| d.get("editable"))
            .and_then(|e| e.as_bool())
            .unwrap_or(false);
        if is_editable {
            if let Some(url_str) = val.get("url").and_then(|u| u.as_str()) {
                if let Some(path) = decode_file_url_path(url_str) {
                    raw_editable_targets.push(path);
                }
            }
        }
    }

    let proj_canon = project_root.and_then(|p| fs::canonicalize(p).ok());
    let mut walk_covered_roots: Vec<PathBuf> = Vec::new();
    if let Some(ref p) = proj_canon {
        walk_covered_roots.push(p.clone());
    }
    for ex in excluded_roots {
        if let Ok(c) = fs::canonicalize(ex) {
            if !walk_covered_roots.contains(&c) {
                walk_covered_roots.push(c);
            }
        }
    }
    let is_target_covered = |canon: &Path| -> bool {
        sp_roots
            .iter()
            .any(|r| canon == r || canon.starts_with(r))
            || walk_covered_roots
                .iter()
                .any(|r| is_covered_by_python_dir_walk(r, canon))
    };

    let mut seen_editable_dirs: HashSet<PathBuf> = HashSet::new();
    let mut editable_dirs: Vec<PathBuf> = Vec::new();
    let mut seen_editable_files: HashSet<PathBuf> = HashSet::new();
    let mut editable_files: Vec<(String, PathBuf)> = Vec::new();

    for target in raw_editable_targets {
        let lmeta = match fs::symlink_metadata(&target) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => {
                out.uncacheable = true;
                continue;
            }
        };
        if lmeta.file_type().is_symlink() {
            let target_str = fs::read_link(&target)
                .map(|p| encode_path_lossless(&p))
                .unwrap_or_else(|e| format!("<unreadable:{e}>"));
            let label = format!("ed_link:{}", encode_path_lossless(&target));
            match fs::metadata(&target) {
                Ok(rm) if rm.is_dir() => match fs::canonicalize(&target) {
                    Ok(canon) => {
                        if !is_target_covered(&canon)
                            && seen_editable_dirs.insert(canon.clone())
                        {
                            out.symlink_entries.push((label, format!("dir:{target_str}")));
                            editable_dirs.push(canon);
                        }
                    }
                    Err(_) => {
                        out.symlink_entries
                            .push((label, format!("unresolved:{target_str}")));
                        out.uncacheable = true;
                    }
                },
                Ok(rm) if rm.is_file() => match fs::canonicalize(&target) {
                    Ok(canon) => {
                        if !is_target_covered(&canon)
                            && seen_editable_files.insert(canon.clone())
                        {
                            out.symlink_entries
                                .push((label.clone(), format!("file:{target_str}")));
                            editable_files.push((label, canon));
                        }
                    }
                    Err(_) => out.uncacheable = true,
                },
                _ => {
                    out.symlink_entries
                        .push((label, format!("unresolved:{target_str}")));
                    out.uncacheable = true;
                }
            }
        } else if lmeta.is_dir() {
            match fs::canonicalize(&target) {
                Ok(canon) => {
                    if !is_target_covered(&canon)
                        && seen_editable_dirs.insert(canon.clone())
                    {
                        editable_dirs.push(canon);
                    }
                }
                Err(_) => out.uncacheable = true,
            }
        } else if lmeta.is_file() {
            match fs::canonicalize(&target) {
                Ok(canon) => {
                    if !is_target_covered(&canon)
                        && seen_editable_files.insert(canon.clone())
                    {
                        editable_files.push((
                            format!("ed_file:{}", encode_path_lossless(&target)),
                            canon,
                        ));
                    }
                }
                Err(_) => out.uncacheable = true,
            }
        }
    }

    editable_dirs.sort();
    out.data_cap = Some(DataFileCap {
        max_files: max_data_files,
        max_bytes: max_data_bytes,
    });
    for (idx, ed_root) in editable_dirs.iter().enumerate() {
        out.data_files = 0;
        out.data_bytes = 0;
        let mut ancestors = vec![ed_root.clone()];
        let mut followed = 0usize;
        collect_venv_tree_recursive(
            ed_root,
            ed_root,
            &format!("ed:{idx}:"),
            true,
            &mut ancestors,
            &mut followed,
            &mut out,
        );
    }
    out.data_cap = None;
    out.files.extend(editable_files);

    let mut files = out.files;
    files.sort_by(|a, b| a.0.cmp(&b.0));
    files.dedup_by(|a, b| a.0 == b.0);

    let mut dirs = out.dirs;
    dirs.sort();
    dirs.dedup();

    let mut symlink_entries = out.symlink_entries;
    symlink_entries.sort();
    symlink_entries.dedup();

    let hashed_files: Vec<(String, Option<([u8; 32], u32)>)> = files
        .into_par_iter()
        .map(|(label, path)| match hash_venv_file_racy_clean(&path) {
            Ok(d) => (label, Some(d)),
            Err(_) => (label, None),
        })
        .collect();

    let mut uncacheable = out.uncacheable;
    let mut hasher = Sha256::new();
    hasher.update(b"rewind-py-venv-v1\0");
    for sp in &sp_roots {
        hasher.update(b"sp_root\0");
        hasher.update(encode_path_lossless(sp).as_bytes());
        hasher.update(b"\0");
    }
    for ed in &editable_dirs {
        hasher.update(b"ed_root\0");
        hasher.update(encode_path_lossless(ed).as_bytes());
        hasher.update(b"\0");
    }
    for (label, digest_opt) in hashed_files {
        hasher.update(b"f\0");
        hasher.update(label.as_bytes());
        hasher.update(b"\0");
        if let Some((d, exec_bits)) = digest_opt {
            hasher.update(b"1:");
            hasher.update(d);
            hasher.update(exec_bits.to_le_bytes());
        } else {
            uncacheable = true;
            hasher.update(b"0:unreadable");
        }
        hasher.update(b"\0");
    }
    for dir_rel in dirs {
        hasher.update(b"d\0");
        hasher.update(dir_rel.as_bytes());
        hasher.update(b"\0");
    }
    for (label, info) in symlink_entries {
        hasher.update(b"s\0");
        hasher.update(label.as_bytes());
        hasher.update(b"\0");
        hasher.update(info.as_bytes());
        hasher.update(b"\0");
    }
    if uncacheable {
        hasher.update(b"uncacheable\0");
    }

    PythonVenvSitePackagesDigest {
        digest: format!("sha256:{}", hex::encode(hasher.finalize())),
        uncacheable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn python_inputs_hash_changes_on_uv_lock_and_source_mutation_and_ignores_venv() {
        let dir = tempdir().unwrap();
        let root = dir.path();

        fs::write(root.join("pyproject.toml"), "[project]\nname = \"demo\"\n").unwrap();
        fs::write(root.join("uv.lock"), "version = 1\n").unwrap();
        fs::create_dir_all(root.join("tests")).unwrap();
        fs::write(root.join("tests/test_a.py"), "def test_a(): assert True\n").unwrap();
        fs::create_dir_all(root.join(".venv/lib")).unwrap();
        fs::write(root.join(".venv/lib/ignored.py"), "x = 1\n").unwrap();
        fs::create_dir_all(root.join(".rewind-rt/runs")).unwrap();
        fs::write(root.join(".rewind-rt/runs/ignored.py"), "x = 2\n").unwrap();

        let h1 = hash_python_inputs(root, "3.12.0", "tests/test_a.py", 1000, 30_000, &[]).unwrap();
        let h1_repeat =
            hash_python_inputs(root, "3.12.0", "tests/test_a.py", 1000, 30_000, &[]).unwrap();
        assert_eq!(h1, h1_repeat);

        // Excluded directories do not affect inputsHash
        fs::write(root.join(".venv/lib/ignored.py"), "x = 999\n").unwrap();
        let h_venv =
            hash_python_inputs(root, "3.12.0", "tests/test_a.py", 1000, 30_000, &[]).unwrap();
        assert_eq!(h1, h_venv);

        // Mutating uv.lock alters inputsHash
        fs::write(root.join("uv.lock"), "version = 2\n").unwrap();
        let h2 = hash_python_inputs(root, "3.12.0", "tests/test_a.py", 1000, 30_000, &[]).unwrap();
        assert_ne!(h1, h2);

        // Mutating .py alters inputsHash
        fs::write(root.join("tests/test_a.py"), "def test_a(): assert False\n").unwrap();
        let h3 = hash_python_inputs(root, "3.12.0", "tests/test_a.py", 1000, 30_000, &[]).unwrap();
        assert_ne!(h2, h3);
    }

    #[test]
    fn jvm_inputs_hash_changes_on_class_and_agent_mutation() {
        let dir = tempdir().unwrap();
        let root = dir.path();

        let agent = root.join("rewind-agent.jar");
        let classes = root.join("classes");
        fs::create_dir_all(&classes).unwrap();
        fs::write(&agent, b"jar-bytes-1").unwrap();
        fs::write(classes.join("Counter.class"), b"class-v1").unwrap();

        let h1 = hash_jvm_inputs(
            &agent,
            std::slice::from_ref(&classes),
            "17.0.5",
            "CounterTest#test",
            1000,
            30_000,
            &[],
        )
        .unwrap();

        fs::write(classes.join("Counter.class"), b"class-v2").unwrap();
        let h2 = hash_jvm_inputs(
            &agent,
            std::slice::from_ref(&classes),
            "17.0.5",
            "CounterTest#test",
            1000,
            30_000,
            &[],
        )
        .unwrap();
        assert_ne!(h1, h2);

        fs::write(&agent, b"jar-bytes-2").unwrap();
        let h3 = hash_jvm_inputs(
            &agent,
            std::slice::from_ref(&classes),
            "17.0.5",
            "CounterTest#test",
            1000,
            30_000,
            &[],
        )
        .unwrap();
        assert_ne!(h2, h3);

        let h_cpus = hash_jvm_inputs_with_host(
            &agent,
            std::slice::from_ref(&classes),
            "17.0.5",
            "CounterTest#test",
            1000,
            30_000,
            &[],
            8,
            "UTC",
            "ROOT",
        )
        .unwrap();
        assert_ne!(h3, h_cpus);

        let h_tz = hash_jvm_inputs_with_host(
            &agent,
            std::slice::from_ref(&classes),
            "17.0.5",
            "CounterTest#test",
            1000,
            30_000,
            &[],
            4,
            "Asia/Tokyo",
            "ROOT",
        )
        .unwrap();
        assert_ne!(h3, h_tz);

        let h_loc = hash_jvm_inputs_with_host(
            &agent,
            std::slice::from_ref(&classes),
            "17.0.5",
            "CounterTest#test",
            1000,
            30_000,
            &[],
            4,
            "UTC",
            "en_US",
        )
        .unwrap();
        assert_ne!(h3, h_loc);
    }

    #[test]
    fn perturbation_config_preserves_legacy_hash_when_default_and_changes_on_each_flag() {
        use crate::fault_spec::parse_inline_fault_rule;
        use crate::schema::{ClockEpoch, UnmanagedPolicy};

        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("pyproject.toml"), "[project]\nname = \"demo\"\n").unwrap();
        fs::create_dir_all(root.join("tests")).unwrap();
        fs::write(root.join("tests/test_a.py"), "def test_a(): assert True\n").unwrap();

        let py_legacy =
            hash_python_inputs(root, "3.12.0", "tests/test_a.py", 1000, 30_000, &[]).unwrap();
        let py_default_cfg = hash_python_inputs_with_config(
            root,
            "3.12.0",
            "tests/test_a.py",
            1000,
            30_000,
            &[],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &PerturbationConfig::default(),
        )
        .unwrap();
        assert_eq!(py_legacy, py_default_cfg);

        let agent = root.join("rewind-agent.jar");
        let classes = root.join("classes");
        fs::create_dir_all(&classes).unwrap();
        fs::write(&agent, b"jar-bytes").unwrap();
        fs::write(classes.join("Counter.class"), b"class-v1").unwrap();

        let jvm_legacy = hash_jvm_inputs(
            &agent,
            std::slice::from_ref(&classes),
            "17.0.5",
            "CounterTest#test",
            1000,
            30_000,
            &[],
        )
        .unwrap();
        let jvm_default_cfg = hash_jvm_inputs_with_config(
            &agent,
            std::slice::from_ref(&classes),
            "17.0.5",
            "CounterTest#test",
            1000,
            30_000,
            &[],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &PerturbationConfig::default(),
        )
        .unwrap();
        assert_eq!(jvm_legacy, jvm_default_cfg);

        let variants: Vec<(&str, PerturbationConfig)> = vec![
            (
                "clock_chaos",
                PerturbationConfig {
                    clock_chaos: true,
                    ..Default::default()
                },
            ),
            (
                "clock_epoch",
                PerturbationConfig {
                    clock_epoch: Some(ClockEpoch::Midnight),
                    ..Default::default()
                },
            ),
            (
                "listdir_shuffle",
                PerturbationConfig {
                    listdir_shuffle: true,
                    ..Default::default()
                },
            ),
            (
                "hermetic_fs",
                PerturbationConfig {
                    hermetic_fs: true,
                    ..Default::default()
                },
            ),
            (
                "fail_on_unhermetic_fs",
                PerturbationConfig {
                    fail_on_unhermetic_fs: true,
                    ..Default::default()
                },
            ),
            (
                "scrub_env",
                PerturbationConfig {
                    scrub_env: true,
                    ..Default::default()
                },
            ),
            (
                "gc_chaos",
                PerturbationConfig {
                    gc_chaos: true,
                    ..Default::default()
                },
            ),
            (
                "test_order_seed",
                PerturbationConfig {
                    test_order_seed: Some(0),
                    ..Default::default()
                },
            ),
            (
                "check_state_leak",
                PerturbationConfig {
                    check_state_leak: true,
                    ..Default::default()
                },
            ),
            (
                "detect_subprocess",
                PerturbationConfig {
                    detect_subprocess: true,
                    ..Default::default()
                },
            ),
            (
                "detect_lock_cycles",
                PerturbationConfig {
                    detect_lock_cycles: true,
                    ..Default::default()
                },
            ),
            (
                "detect_races",
                PerturbationConfig {
                    detect_races: true,
                    ..Default::default()
                },
            ),
            (
                "check_resource_leaks",
                PerturbationConfig {
                    check_resource_leaks: true,
                    ..Default::default()
                },
            ),
            (
                "cancel_chaos",
                PerturbationConfig {
                    cancel_chaos: true,
                    ..Default::default()
                },
            ),
            (
                "seed_entropy",
                PerturbationConfig {
                    seed_entropy: true,
                    ..Default::default()
                },
            ),
            (
                "spurious_wakeups",
                PerturbationConfig {
                    spurious_wakeups: true,
                    ..Default::default()
                },
            ),
            (
                "stale_reads",
                PerturbationConfig {
                    stale_reads: true,
                    ..Default::default()
                },
            ),
            (
                "timeout_chaos",
                PerturbationConfig {
                    timeout_chaos: true,
                    ..Default::default()
                },
            ),
            (
                "interrupt_chaos",
                PerturbationConfig {
                    interrupt_chaos: true,
                    ..Default::default()
                },
            ),
            (
                "collection_shuffle",
                PerturbationConfig {
                    collection_shuffle: true,
                    ..Default::default()
                },
            ),
            (
                "check_static_mutation",
                PerturbationConfig {
                    check_static_mutation: true,
                    ..Default::default()
                },
            ),
            (
                "detect_port_leaks",
                PerturbationConfig {
                    detect_port_leaks: true,
                    ..Default::default()
                },
            ),
            (
                "detect_check_then_act",
                PerturbationConfig {
                    detect_check_then_act: true,
                    ..Default::default()
                },
            ),
            (
                "detect_fragile_asserts",
                PerturbationConfig {
                    detect_fragile_asserts: true,
                    ..Default::default()
                },
            ),
            (
                "shuffle_classpath",
                PerturbationConfig {
                    shuffle_classpath: true,
                    ..Default::default()
                },
            ),
            (
                "step_cost_ns",
                PerturbationConfig {
                    step_cost_ns: Some(0),
                    ..Default::default()
                },
            ),
            (
                "step_cost_ns_nonzero",
                PerturbationConfig {
                    step_cost_ns: Some(1_000_000),
                    ..Default::default()
                },
            ),
            (
                "sleep_jitter_pct",
                PerturbationConfig {
                    sleep_jitter_pct: Some(0),
                    ..Default::default()
                },
            ),
            (
                "sleep_jitter_pct_nonzero",
                PerturbationConfig {
                    sleep_jitter_pct: Some(25),
                    ..Default::default()
                },
            ),
            (
                "fail_on_unmanaged",
                PerturbationConfig {
                    fail_on_unmanaged: true,
                    ..Default::default()
                },
            ),
            (
                "unmanaged_policy_adopt",
                PerturbationConfig {
                    unmanaged_policy: Some(UnmanagedPolicy::Adopt),
                    ..Default::default()
                },
            ),
            (
                "unmanaged_policy_ignore",
                PerturbationConfig {
                    unmanaged_policy: Some(UnmanagedPolicy::Ignore),
                    ..Default::default()
                },
            ),
            (
                "executor_descriptors",
                PerturbationConfig {
                    executor_descriptors: Some("nonexistent-executors.json".to_string()),
                    ..Default::default()
                },
            ),
            (
                "queue_delay_max_ms_zero",
                PerturbationConfig {
                    queue_delay_max_ms: Some(0),
                    ..Default::default()
                },
            ),
            (
                "queue_delay_max_ms_nonzero",
                PerturbationConfig {
                    queue_delay_max_ms: Some(250),
                    ..Default::default()
                },
            ),
            (
                "fault_specs",
                PerturbationConfig {
                    fault_specs: vec![parse_inline_fault_rule(
                        "http:api.example.com:/v1/orders:1=stream_reset",
                    )
                    .unwrap()],
                    ..Default::default()
                },
            ),
            (
                "sleep_scale_starve",
                PerturbationConfig {
                    sleep_scale_factor: Some("starve".to_string()),
                    ..Default::default()
                },
            ),
            (
                "sleep_scale_starve_site",
                PerturbationConfig {
                    sleep_scale_factor: Some("starve".to_string()),
                    sleep_scale_site: Some("A.java:3".to_string()),
                    ..Default::default()
                },
            ),
        ];

        let mut seen_py = std::collections::HashSet::from([py_default_cfg]);
        let mut seen_jvm = std::collections::HashSet::from([jvm_default_cfg]);

        for (label, cfg) in variants {
            let hp = hash_python_inputs_with_config(
                root,
                "3.12.0",
                "tests/test_a.py",
                1000,
                30_000,
                &[],
                DEFAULT_VIRTUAL_CPUS,
                DEFAULT_TIMEZONE,
                DEFAULT_LOCALE,
                &cfg,
            )
            .unwrap();
            assert!(
                seen_py.insert(hp),
                "python inputsHash collision or unchanged for {label}"
            );

            let hj = hash_jvm_inputs_with_config(
                &agent,
                std::slice::from_ref(&classes),
                "17.0.5",
                "CounterTest#test",
                1000,
                30_000,
                &[],
                DEFAULT_VIRTUAL_CPUS,
                DEFAULT_TIMEZONE,
                DEFAULT_LOCALE,
                &cfg,
            )
            .unwrap();
            assert!(
                seen_jvm.insert(hj),
                "jvm inputsHash collision or unchanged for {label}"
            );
        }

        // Verify v1-only and v2-only configs match direct perturbations-v1 / perturbations-v2
        // hashing without appending perturbations-v3.
        let v1_only = PerturbationConfig {
            clock_chaos: true,
            clock_epoch: Some(ClockEpoch::Midnight),
            test_order_seed: Some(7),
            ..Default::default()
        };
        let mut actual_v1 = Sha256::new();
        feed_perturbations(&mut actual_v1, &v1_only);
        let mut expected_v1 = Sha256::new();
        expected_v1.update(b"perturbations-v1\0\x01\01:midnight\0\x00\0\x00\0\x00\0\x00\0\x00\01:");
        expected_v1.update(7u64.to_le_bytes());
        expected_v1.update(b"\0\x00\0\x00\0");
        assert_eq!(actual_v1.finalize(), expected_v1.finalize());

        let v2_only = PerturbationConfig {
            detect_lock_cycles: true,
            seed_entropy: true,
            ..Default::default()
        };
        let mut actual_v2 = Sha256::new();
        feed_perturbations(&mut actual_v2, &v2_only);
        let mut expected_v2 = Sha256::new();
        expected_v2.update(
            b"perturbations-v1\0\x00\00\0\x00\0\x00\0\x00\0\x00\0\x00\00\0\x00\0\x00\0\
              perturbations-v2\0\x01\0\x00\0\x00\0\x00\0\x01\0",
        );
        assert_eq!(actual_v2.finalize(), expected_v2.finalize());

        // Verify v3-only config does not append perturbations-v4.
        let v3_only = PerturbationConfig {
            spurious_wakeups: true,
            interrupt_chaos: true,
            ..Default::default()
        };
        let mut actual_v3 = Sha256::new();
        feed_perturbations(&mut actual_v3, &v3_only);
        let mut expected_v3 = Sha256::new();
        expected_v3.update(
            b"perturbations-v1\0\x00\00\0\x00\0\x00\0\x00\0\x00\0\x00\00\0\x00\0\x00\0\
              perturbations-v3\0\x01\0\x00\0\x00\0\x01\0",
        );
        assert_eq!(actual_v3.finalize(), expected_v3.finalize());

        // Verify v5-only config does not append perturbations-v6.
        let v5_only = PerturbationConfig {
            fail_on_unmanaged: true,
            ..Default::default()
        };
        let mut actual_v5 = Sha256::new();
        feed_perturbations(&mut actual_v5, &v5_only);
        let mut expected_v5 = Sha256::new();
        expected_v5.update(
            b"perturbations-v1\0\x00\00\0\x00\0\x00\0\x00\0\x00\0\x00\00\0\x00\0\x00\0\
              perturbations-v5\00\00\0\x01\0",
        );
        assert_eq!(actual_v5.finalize(), expected_v5.finalize());

        // Verify executor_descriptors file contents mutate inputsHash for both Python and JVM.
        let exec_file = root.join("executors.json");
        fs::write(&exec_file, br#"{"executors":["pool-a"]}"#).unwrap();
        let exec_cfg = PerturbationConfig {
            executor_descriptors: Some(exec_file.to_string_lossy().into_owned()),
            ..Default::default()
        };
        let py_exec_v1 = hash_python_inputs_with_config(
            root,
            "3.12.0",
            "tests/test_a.py",
            1000,
            30_000,
            &[],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &exec_cfg,
        )
        .unwrap();
        let jvm_exec_v1 = hash_jvm_inputs_with_config(
            &agent,
            std::slice::from_ref(&classes),
            "17.0.5",
            "CounterTest#test",
            1000,
            30_000,
            &[],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &exec_cfg,
        )
        .unwrap();

        fs::write(&exec_file, br#"{"executors":["pool-b"]}"#).unwrap();
        let py_exec_v2 = hash_python_inputs_with_config(
            root,
            "3.12.0",
            "tests/test_a.py",
            1000,
            30_000,
            &[],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &exec_cfg,
        )
        .unwrap();
        let jvm_exec_v2 = hash_jvm_inputs_with_config(
            &agent,
            std::slice::from_ref(&classes),
            "17.0.5",
            "CounterTest#test",
            1000,
            30_000,
            &[],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &exec_cfg,
        )
        .unwrap();

        assert_ne!(py_exec_v1, py_exec_v2);
        assert_ne!(jvm_exec_v1, jvm_exec_v2);
    }

    #[test]
    fn hash_python_inputs_with_workspace_tracks_sibling_workspace_packages() {
        let dir = tempdir().unwrap();
        let ws = dir.path();
        let app_root = ws.join("packages/app");
        let shared_root = ws.join("packages/shared");
        let unrelated = ws.join("packages/unrelated");

        fs::create_dir_all(app_root.join("tests")).unwrap();
        fs::create_dir_all(shared_root.join("src/shared")).unwrap();
        fs::create_dir_all(unrelated.join("src/unrelated")).unwrap();

        fs::write(ws.join("pyproject.toml"), "[tool.uv.workspace]\nmembers = [\"packages/*\"]\n").unwrap();
        fs::write(ws.join("uv.lock"), "version = 1\n").unwrap();
        fs::write(app_root.join("pyproject.toml"), "[project]\nname = \"app\"\n").unwrap();
        fs::write(app_root.join("tests/test_app.py"), "from shared import val\ndef test_a(): assert val() == 1\n").unwrap();
        fs::write(shared_root.join("src/shared/util.py"), "def val(): return 1\n").unwrap();
        fs::write(unrelated.join("src/unrelated/other.py"), "X = 1\n").unwrap();

        let extra_roots = vec![ws.to_path_buf(), shared_root.clone()];
        let h_no_ws = hash_python_inputs_with_config(
            &app_root,
            "3.12.0",
            "tests/test_app.py",
            1000,
            30_000,
            &[],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &PerturbationConfig::default(),
        )
        .unwrap();
        let h1 = hash_python_inputs_with_workspace(
            &app_root,
            &extra_roots,
            "3.12.0",
            "tests/test_app.py",
            1000,
            30_000,
            &[],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &PerturbationConfig::default(),
        )
        .unwrap();
        assert_ne!(h1, h_no_ws);

        // Editing sibling workspace package invalidates workspace inputsHash.
        fs::write(shared_root.join("src/shared/util.py"), "def val(): return 2\n").unwrap();
        let h2 = hash_python_inputs_with_workspace(
            &app_root,
            &extra_roots,
            "3.12.0",
            "tests/test_app.py",
            1000,
            30_000,
            &[],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &PerturbationConfig::default(),
        )
        .unwrap();
        assert_ne!(h1, h2);
        // Primary app-only hash didn't move when only shared_root changed.
        assert_eq!(
            h_no_ws,
            hash_python_inputs_with_config(
                &app_root,
                "3.12.0",
                "tests/test_app.py",
                1000,
                30_000,
                &[],
                DEFAULT_VIRTUAL_CPUS,
                DEFAULT_TIMEZONE,
                DEFAULT_LOCALE,
                &PerturbationConfig::default(),
            )
            .unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    fn python_and_jvm_inputs_hash_handles_symlinks_and_marks_broken_or_cyclic_uncacheable() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let py_proj = dir.path().join("py_proj");
        let ext = dir.path().join("external_src");
        fs::create_dir_all(py_proj.join("tests")).unwrap();
        fs::create_dir_all(&ext).unwrap();
        fs::write(ext.join("linked.py"), "X = 1\n").unwrap();
        symlink(ext.join("linked.py"), py_proj.join("tests/test_linked.py")).unwrap();

        let py_cfg = PerturbationConfig::default();
        let py_h1 = hash_python_inputs_with_config(
            &py_proj,
            "3.12.0",
            "tests/test_linked.py",
            1000,
            30_000,
            &[],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &py_cfg,
        )
        .unwrap();
        assert!(!is_uncacheable_inputs_hash(&py_h1));

        // Mutating symlink target bytes must change Python inputsHash.
        fs::write(ext.join("linked.py"), "X = 2\n").unwrap();
        let py_h2 = hash_python_inputs_with_config(
            &py_proj,
            "3.12.0",
            "tests/test_linked.py",
            1000,
            30_000,
            &[],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &py_cfg,
        )
        .unwrap();
        assert_ne!(py_h1, py_h2);

        // Broken symlink in excluded `.venv` does NOT make project uncacheable.
        fs::create_dir_all(py_proj.join(".venv")).unwrap();
        symlink(ext.join("nonexistent_venv.py"), py_proj.join(".venv/broken.py")).unwrap();
        let py_h2_venv = hash_python_inputs_with_config(
            &py_proj,
            "3.12.0",
            "tests/test_linked.py",
            1000,
            30_000,
            &[],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &py_cfg,
        )
        .unwrap();
        assert_eq!(py_h2, py_h2_venv);

        // Broken `.py` symlink inside project marks hash uncacheable.
        symlink(ext.join("missing.py"), py_proj.join("tests/dangling.py")).unwrap();
        let py_broken = hash_python_inputs_with_config(
            &py_proj,
            "3.12.0",
            "tests/test_linked.py",
            1000,
            30_000,
            &[],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &py_cfg,
        )
        .unwrap();
        assert!(is_uncacheable_inputs_hash(&py_broken));
        fs::remove_file(py_proj.join("tests/dangling.py")).unwrap();

        // Cyclic directory symlink terminates without hanging and marks uncacheable.
        symlink(&py_proj, py_proj.join("tests/loop_dir")).unwrap();
        let py_cycle = hash_python_inputs_with_config(
            &py_proj,
            "3.12.0",
            "tests/test_linked.py",
            1000,
            30_000,
            &[],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &py_cfg,
        )
        .unwrap();
        assert!(is_uncacheable_inputs_hash(&py_cycle));

        // JVM symlinked .class inside classpath dir + broken symlink.
        let agent = dir.path().join("agent.jar");
        fs::write(&agent, b"PK\x03\x04agent").unwrap();
        let cp_dir = dir.path().join("classes");
        fs::create_dir_all(&cp_dir).unwrap();
        let ext_class = ext.join("App.class");
        fs::write(&ext_class, b"\xCA\xFE\xBA\xBEv1").unwrap();
        symlink(&ext_class, cp_dir.join("App.class")).unwrap();

        let j_h1 = hash_jvm_inputs_with_config(
            &agent,
            std::slice::from_ref(&cp_dir),
            "21.0.1",
            "App#test",
            1000,
            30_000,
            &[],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &PerturbationConfig::default(),
        )
        .unwrap();
        assert!(!is_uncacheable_inputs_hash(&j_h1));

        fs::write(&ext_class, b"\xCA\xFE\xBA\xBEv2").unwrap();
        let j_h2 = hash_jvm_inputs_with_config(
            &agent,
            std::slice::from_ref(&cp_dir),
            "21.0.1",
            "App#test",
            1000,
            30_000,
            &[],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &PerturbationConfig::default(),
        )
        .unwrap();
        assert_ne!(j_h1, j_h2);

        symlink(ext.join("missing.class"), cp_dir.join("Broken.class")).unwrap();
        let j_broken = hash_jvm_inputs_with_config(
            &agent,
            std::slice::from_ref(&cp_dir),
            "21.0.1",
            "App#test",
            1000,
            30_000,
            &[],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &PerturbationConfig::default(),
        )
        .unwrap();
        assert!(is_uncacheable_inputs_hash(&j_broken));
    }

    #[test]
    fn hash_jvm_inputs_expands_classpath_wildcards_and_marks_missing_wildcard_uncacheable() {
        let dir = tempdir().unwrap();
        let agent = dir.path().join("agent.jar");
        fs::write(&agent, b"PK\x03\x04agent").unwrap();

        let lib = dir.path().join("lib");
        fs::create_dir_all(lib.join("nested")).unwrap();
        fs::write(lib.join("a.jar"), b"jar-a-v1").unwrap();
        fs::write(lib.join("b.JAR"), b"jar-b-v1").unwrap();
        fs::write(lib.join("notes.txt"), b"ignored-txt-v1").unwrap();
        fs::write(lib.join("nested/c.jar"), b"ignored-nested-jar-v1").unwrap();

        let wildcard_cp = lib.join("*");
        let h1 = hash_jvm_inputs_with_config(
            &agent,
            std::slice::from_ref(&wildcard_cp),
            "21.0.1",
            "App#test",
            1000,
            30_000,
            &[],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &PerturbationConfig::default(),
        )
        .unwrap();
        assert!(!is_uncacheable_inputs_hash(&h1));

        // Non-JAR and nested JAR files are excluded by Java wildcard classpath rules.
        fs::write(lib.join("notes.txt"), b"ignored-txt-v2").unwrap();
        fs::write(lib.join("nested/c.jar"), b"ignored-nested-jar-v2").unwrap();
        let h_ignored = hash_jvm_inputs_with_config(
            &agent,
            std::slice::from_ref(&wildcard_cp),
            "21.0.1",
            "App#test",
            1000,
            30_000,
            &[],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &PerturbationConfig::default(),
        )
        .unwrap();
        assert_eq!(h1, h_ignored);

        // Mutating `.jar` or `.JAR` or adding a new jar changes inputsHash.
        fs::write(lib.join("a.jar"), b"jar-a-v2").unwrap();
        let h2 = hash_jvm_inputs_with_config(
            &agent,
            std::slice::from_ref(&wildcard_cp),
            "21.0.1",
            "App#test",
            1000,
            30_000,
            &[],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &PerturbationConfig::default(),
        )
        .unwrap();
        assert_ne!(h1, h2);

        fs::write(lib.join("b.JAR"), b"jar-b-v2").unwrap();
        let h3 = hash_jvm_inputs_with_config(
            &agent,
            std::slice::from_ref(&wildcard_cp),
            "21.0.1",
            "App#test",
            1000,
            30_000,
            &[],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &PerturbationConfig::default(),
        )
        .unwrap();
        assert_ne!(h2, h3);

        fs::write(lib.join("added.jar"), b"jar-added").unwrap();
        let h4 = hash_jvm_inputs_with_config(
            &agent,
            std::slice::from_ref(&wildcard_cp),
            "21.0.1",
            "App#test",
            1000,
            30_000,
            &[],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &PerturbationConfig::default(),
        )
        .unwrap();
        assert_ne!(h3, h4);

        let missing_wildcard = dir.path().join("does-not-exist/*");
        let h_missing = hash_jvm_inputs_with_config(
            &agent,
            std::slice::from_ref(&missing_wildcard),
            "21.0.1",
            "App#test",
            1000,
            30_000,
            &[],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &PerturbationConfig::default(),
        )
        .unwrap();
        assert!(is_uncacheable_inputs_hash(&h_missing));
    }

    #[test]
    fn o_rust_06_hash_python_inputs_hashes_external_target_files_and_nodeids() {
        let dir = tempdir().unwrap();
        let proj = dir.path().join("proj");
        let ext = dir.path().join("outside");
        fs::create_dir_all(&proj).unwrap();
        fs::create_dir_all(ext.join("sub_suite")).unwrap();
        fs::write(proj.join("pyproject.toml"), "[project]\nname = \"demo\"\n").unwrap();

        let ext_script = ext.join("run_external.py");
        fs::write(&ext_script, "print('v1')\n").unwrap();
        let ext_test = ext.join("test_ext.py");
        fs::write(&ext_test, "def test_it(): assert 1 == 1\n").unwrap();
        let ext_plain = ext.join("tool_script");
        fs::write(&ext_plain, "#!/usr/bin/env python3\nx = 1\n").unwrap();
        let ext_dir_py = ext.join("sub_suite/test_dir.py");
        fs::write(&ext_dir_py, "def test_d(): assert True\n").unwrap();

        let cfg = PerturbationConfig::default();
        let hash_of = |target: &str| {
            hash_python_inputs_with_workspace(
                &proj,
                &[],
                "3.12.0",
                target,
                1000,
                30_000,
                &[],
                DEFAULT_VIRTUAL_CPUS,
                DEFAULT_TIMEZONE,
                DEFAULT_LOCALE,
                &cfg,
            )
            .unwrap()
        };

        // 1. Absolute external script outside project_root
        let h_script_1 = hash_of(&ext_script.to_string_lossy());
        fs::write(&ext_script, "print('v2')\n").unwrap();
        let h_script_2 = hash_of(&ext_script.to_string_lossy());
        assert_ne!(h_script_1, h_script_2);

        // 2. Relative external escape (`../outside/run_external.py`)
        let h_rel_1 = hash_of("../outside/run_external.py");
        fs::write(&ext_script, "print('v3')\n").unwrap();
        let h_rel_2 = hash_of("../outside/run_external.py");
        assert_ne!(h_rel_1, h_rel_2);

        // 3. External pytest nodeid with extra args (`.../test_ext.py::test_it[a::b] -q`)
        let nodeid_target = format!("{}::test_it[a::b] -q", ext_test.display());
        let h_node_1 = hash_of(&nodeid_target);
        fs::write(&ext_test, "def test_it(): assert 1 == 2\n").unwrap();
        let h_node_2 = hash_of(&nodeid_target);
        assert_ne!(h_node_1, h_node_2);

        // 4. Extensionless external script
        let h_plain_1 = hash_of(&ext_plain.to_string_lossy());
        fs::write(&ext_plain, "#!/usr/bin/env python3\nx = 2\n").unwrap();
        let h_plain_2 = hash_of(&ext_plain.to_string_lossy());
        assert_ne!(h_plain_1, h_plain_2);

        // 5. External directory target
        let dir_target = ext.join("sub_suite").to_string_lossy().into_owned();
        let h_dir_1 = hash_of(&dir_target);
        fs::write(&ext_dir_py, "def test_d(): assert False\n").unwrap();
        let h_dir_2 = hash_of(&dir_target);
        assert_ne!(h_dir_1, h_dir_2);
    }

    #[test]
    fn o_rust_07_hash_python_inputs_includes_pytest_ini_setup_cfg_and_tox_ini() {
        let dir = tempdir().unwrap();
        let ws = dir.path();
        let proj = ws.join("app");
        fs::create_dir_all(proj.join("tests")).unwrap();
        fs::write(proj.join("pyproject.toml"), "[project]\nname = \"app\"\n").unwrap();
        fs::write(proj.join("tests/test_a.py"), "def test_a(): assert True\n").unwrap();

        let cfg = PerturbationConfig::default();
        let hash_ws = || {
            hash_python_inputs_with_workspace(
                &proj,
                std::slice::from_ref(&ws.to_path_buf()),
                "3.12.0",
                "tests/test_a.py",
                1000,
                30_000,
                &[],
                DEFAULT_VIRTUAL_CPUS,
                DEFAULT_TIMEZONE,
                DEFAULT_LOCALE,
                &cfg,
            )
            .unwrap()
        };

        let base = hash_ws();

        fs::write(proj.join("pytest.ini"), "[pytest]\naddopts = -q\n").unwrap();
        let with_ini = hash_ws();
        assert_ne!(base, with_ini);
        fs::write(proj.join("pytest.ini"), "[pytest]\naddopts = -v\n").unwrap();
        let edited_ini = hash_ws();
        assert_ne!(with_ini, edited_ini);

        fs::write(proj.join("setup.cfg"), "[tool:pytest]\ntestpaths = tests\n").unwrap();
        let with_cfg = hash_ws();
        assert_ne!(edited_ini, with_cfg);
        fs::write(proj.join("setup.cfg"), "[tool:pytest]\ntestpaths = unit\n").unwrap();
        let edited_cfg = hash_ws();
        assert_ne!(with_cfg, edited_cfg);

        fs::write(ws.join("tox.ini"), "[pytest]\nxfail_strict = false\n").unwrap();
        let with_tox = hash_ws();
        assert_ne!(edited_cfg, with_tox);
        fs::write(ws.join("tox.ini"), "[pytest]\nxfail_strict = true\n").unwrap();
        let edited_tox = hash_ws();
        assert_ne!(with_tox, edited_tox);

        // Nested pytest.ini inside tests/ also affects hash.
        fs::write(proj.join("tests/pytest.ini"), "[pytest]\nmarkers = slow\n").unwrap();
        let nested_ini = hash_ws();
        assert_ne!(edited_tox, nested_ini);
    }

    #[test]
    fn p_rust_01_hash_python_inputs_tracks_secondary_targets_and_trailing_c_after_nodeid() {
        let dir = tempdir().unwrap();
        let proj = dir.path().join("proj");
        let outside = dir.path().join("outside");
        fs::create_dir_all(proj.join("tests")).unwrap();
        fs::create_dir_all(proj.join("dir with spaces")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(proj.join("pyproject.toml"), "[project]\nname = \"demo\"\n").unwrap();
        fs::write(
            proj.join("tests/test_a.py"),
            "def test_one(): assert True\n",
        )
        .unwrap();
        let spaced_test = proj.join("dir with spaces/test_space.py");
        fs::write(&spaced_test, "def test_s(): assert True\n").unwrap();

        let ext_test_b = outside.join("test_b.py");
        fs::write(&ext_test_b, "def test_two(): assert 1 == 1\n").unwrap();
        let ext_cfg = outside.join("custom_pytest.ini");
        fs::write(&ext_cfg, "[pytest]\naddopts = -q\n").unwrap();

        let cfg = PerturbationConfig::default();
        let hash_of = |target: &str| {
            hash_python_inputs_with_workspace(
                &proj,
                &[],
                "3.12.0",
                target,
                1000,
                30_000,
                &[],
                DEFAULT_VIRTUAL_CPUS,
                DEFAULT_TIMEZONE,
                DEFAULT_LOCALE,
                &cfg,
            )
            .unwrap()
        };

        // 1. Node ID followed by second external target must hash the second target.
        let multi_target = format!("tests/test_a.py::test_one {}", ext_test_b.display());
        let h_multi_1 = hash_of(&multi_target);
        fs::write(&ext_test_b, "def test_two(): assert 1 == 2\n").unwrap();
        let h_multi_2 = hash_of(&multi_target);
        assert_ne!(
            h_multi_1, h_multi_2,
            "mutating second external target after existing nodeid must invalidate inputsHash"
        );

        // 2. Node ID (including bracketed params) followed by `-c <external_ini>` and `-c=<external_ini>`.
        let trailing_c = format!(
            "tests/test_a.py::test_one[a::b] -c {}",
            ext_cfg.display()
        );
        let h_cfg_1 = hash_of(&trailing_c);
        fs::write(&ext_cfg, "[pytest]\naddopts = -v\n").unwrap();
        let h_cfg_2 = hash_of(&trailing_c);
        assert_ne!(
            h_cfg_1, h_cfg_2,
            "mutating trailing -c config after existing nodeid must invalidate inputsHash"
        );

        let trailing_c_eq = format!("tests/test_a.py::test_one -c={}", ext_cfg.display());
        let h_cfg_eq_1 = hash_of(&trailing_c_eq);
        fs::write(&ext_cfg, "[pytest]\naddopts = -x\n").unwrap();
        let h_cfg_eq_2 = hash_of(&trailing_c_eq);
        assert_ne!(h_cfg_eq_1, h_cfg_eq_2);

        // 3. Single unquoted nodeid with spaces in path and inside `[...]` still resolves via shortcut.
        let extracted_spaced =
            extract_python_target_paths(&proj, "dir with spaces/test_space.py::test_s[a b]");
        assert_eq!(extracted_spaced, vec![spaced_test]);

        // 4. Quoted nodeid with spaces followed by external target resolves both targets.
        let extracted_both = extract_python_target_paths(
            &proj,
            &format!(
                "'dir with spaces/test_space.py::test_s' {}",
                ext_test_b.display()
            ),
        );
        assert_eq!(
            extracted_both,
            vec![proj.join("dir with spaces/test_space.py"), ext_test_b]
        );
    }

    #[test]
    fn q_rust_01_hash_python_inputs_includes_dot_pytest_ini_and_nested_pyproject_toml() {
        let dir = tempdir().unwrap();
        let proj = dir.path().join("proj");
        fs::create_dir_all(proj.join("tests/nested")).unwrap();
        fs::create_dir_all(proj.join("subpkg")).unwrap();
        fs::create_dir_all(proj.join(".venv/site-packages/pkg")).unwrap();
        fs::write(proj.join("pyproject.toml"), "[project]\nname = \"demo\"\n").unwrap();
        fs::write(proj.join("tests/test_a.py"), "def test_a(): assert True\n").unwrap();
        fs::write(proj.join(".venv/site-packages/pkg/pyproject.toml"), "[project]\nname=\"ignored\"\n").unwrap();
        fs::write(proj.join(".venv/site-packages/pkg/.pytest.ini"), "[pytest]\naddopts=-x\n").unwrap();

        let cfg = PerturbationConfig::default();
        let hash_proj = || {
            hash_python_inputs_with_workspace(
                &proj,
                &[],
                "3.12.0",
                "tests/test_a.py",
                1000,
                30_000,
                &[],
                DEFAULT_VIRTUAL_CPUS,
                DEFAULT_TIMEZONE,
                DEFAULT_LOCALE,
                &cfg,
            )
            .unwrap()
        };

        let base = hash_proj();

        // Excluded `.venv` config files must not affect hash.
        fs::write(proj.join(".venv/site-packages/pkg/pyproject.toml"), "[project]\nname=\"changed\"\n").unwrap();
        fs::write(proj.join(".venv/site-packages/pkg/.pytest.ini"), "[pytest]\naddopts=-q\n").unwrap();
        assert_eq!(base, hash_proj());

        // Root `.pytest.ini` creation and mutation must invalidate inputsHash.
        fs::write(proj.join(".pytest.ini"), "[pytest]\naddopts = -q\n").unwrap();
        let with_root_dot_ini = hash_proj();
        assert_ne!(base, with_root_dot_ini);
        fs::write(proj.join(".pytest.ini"), "[pytest]\naddopts = -v\n").unwrap();
        let edited_root_dot_ini = hash_proj();
        assert_ne!(with_root_dot_ini, edited_root_dot_ini);

        // Nested `.pytest.ini` must invalidate inputsHash.
        fs::write(proj.join("tests/nested/.pytest.ini"), "[pytest]\nmarkers = slow\n").unwrap();
        let with_nested_dot_ini = hash_proj();
        assert_ne!(edited_root_dot_ini, with_nested_dot_ini);
        fs::write(proj.join("tests/nested/.pytest.ini"), "[pytest]\nmarkers = fast\n").unwrap();
        let edited_nested_dot_ini = hash_proj();
        assert_ne!(with_nested_dot_ini, edited_nested_dot_ini);

        // Nested `pyproject.toml` inside primary `project_root` must invalidate inputsHash.
        fs::write(proj.join("subpkg/pyproject.toml"), "[tool.pytest.ini_options]\naddopts = \"-ra\"\n").unwrap();
        let with_nested_pyproject = hash_proj();
        assert_ne!(edited_nested_dot_ini, with_nested_pyproject);
        fs::write(proj.join("subpkg/pyproject.toml"), "[tool.pytest.ini_options]\naddopts = \"-x\"\n").unwrap();
        let edited_nested_pyproject = hash_proj();
        assert_ne!(with_nested_pyproject, edited_nested_pyproject);
    }

    #[test]
    fn q_rust_02_hash_jvm_inputs_hashes_non_rewind_argfile_and_marks_missing_uncacheable() {
        let dir = tempdir().unwrap();
        let agent = dir.path().join("agent.jar");
        let classes = dir.path().join("classes");
        fs::create_dir_all(&classes).unwrap();
        fs::write(&agent, b"PK\x03\x04agent").unwrap();
        fs::write(classes.join("App.class"), b"\xCA\xFE\xBA\xBE").unwrap();

        let argfile = dir.path().join("options.args");
        fs::write(&argfile, "-Xmx256m\n-Dmode=alpha\n").unwrap();
        let jvm_args = vec![format!("@{}", argfile.display())];

        let hash_with = |args: &[String]| {
            hash_jvm_inputs_with_config(
                &agent,
                std::slice::from_ref(&classes),
                "21.0.5",
                "App#test",
                1000,
                30_000,
                args,
                DEFAULT_VIRTUAL_CPUS,
                DEFAULT_TIMEZONE,
                DEFAULT_LOCALE,
                &PerturbationConfig::default(),
            )
            .unwrap()
        };

        let h1 = hash_with(&jvm_args);
        assert!(!is_uncacheable_inputs_hash(&h1));

        // Mutating argfile contents changes inputsHash.
        fs::write(&argfile, "-Xmx512m\n-Dmode=beta\n").unwrap();
        let h2 = hash_with(&jvm_args);
        assert!(!is_uncacheable_inputs_hash(&h2));
        assert_ne!(h1, h2);

        // Missing argfile marks inputsHash uncacheable.
        let missing_args = vec![format!("@{}", dir.path().join("missing.args").display())];
        let h_missing = hash_with(&missing_args);
        assert!(is_uncacheable_inputs_hash(&h_missing));

        // Directory passed as @argfile marks inputsHash uncacheable.
        let dir_args = vec![format!("@{}", classes.display())];
        let h_dir = hash_with(&dir_args);
        assert!(is_uncacheable_inputs_hash(&h_dir));

        // Broken symlink @argfile marks inputsHash uncacheable; valid symlink hashes target.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let link_path = dir.path().join("linked.args");
            symlink(&argfile, &link_path).unwrap();
            let link_args = vec![format!("@{}", link_path.display())];
            let h_link_1 = hash_with(&link_args);
            assert!(!is_uncacheable_inputs_hash(&h_link_1));
            fs::write(&argfile, "-Xmx1g\n").unwrap();
            let h_link_2 = hash_with(&link_args);
            assert_ne!(h_link_1, h_link_2);

            let broken_link = dir.path().join("broken.args");
            symlink(dir.path().join("nonexistent.args"), &broken_link).unwrap();
            let h_broken = hash_with(&[format!("@{}", broken_link.display())]);
            assert!(is_uncacheable_inputs_hash(&h_broken));
        }

        // Only genuine readable Rewind `-cp "..."\n` argfiles are ignored by user-argfile hashing;
        // missing or user-supplied `@rewind-*.args` files must be hashed or marked uncacheable.
        let missing_rewind_arg = vec![format!(
            "@{}",
            dir.path().join("rewind-123-0-abcd000011112222.args").display()
        )];
        let h_missing_rewind = hash_with(&missing_rewind_arg);
        assert!(is_uncacheable_inputs_hash(&h_missing_rewind));

        let real_rewind_path = dir.path().join("rewind-123-0-abcd000011112222.args");
        fs::write(&real_rewind_path, "-cp \"/opt/a.jar:/opt/b.jar\"\n").unwrap();
        let h_real_rewind = hash_with(&missing_rewind_arg);
        assert!(!is_uncacheable_inputs_hash(&h_real_rewind));

        let custom_rewind_path = dir.path().join("rewind-custom.args");
        fs::write(&custom_rewind_path, "-Xmx256m\n").unwrap();
        let custom_rewind_arg = vec![format!("@{}", custom_rewind_path.display())];
        let h_custom_1 = hash_with(&custom_rewind_arg);
        assert!(!is_uncacheable_inputs_hash(&h_custom_1));
        fs::write(&custom_rewind_path, "-Xmx512m\n").unwrap();
        let h_custom_2 = hash_with(&custom_rewind_arg);
        assert_ne!(h_custom_1, h_custom_2);

        fs::write(&custom_rewind_path, "-cp \"a.jar\" -Dfoo=\"bar\"\n").unwrap();
        let h_multi_1 = hash_with(&custom_rewind_arg);
        assert!(!is_uncacheable_inputs_hash(&h_multi_1));
        fs::write(&custom_rewind_path, "-cp \"a.jar\" -Dfoo=\"baz\"\n").unwrap();
        let h_multi_2 = hash_with(&custom_rewind_arg);
        assert_ne!(h_multi_1, h_multi_2);
    }

    #[test]
    fn s_rust_02_hash_jvm_inputs_hashes_javaagent_jar_and_marks_missing_uncacheable() {
        let dir = tempdir().unwrap();
        let agent = dir.path().join("agent.jar");
        let classes = dir.path().join("classes");
        fs::create_dir_all(&classes).unwrap();
        fs::write(&agent, b"PK\x03\x04agent").unwrap();
        fs::write(classes.join("App.class"), b"\xCA\xFE\xBA\xBE").unwrap();

        let extra_agent = dir.path().join("extra-agent.jar");
        fs::write(&extra_agent, b"PK\x03\x04extra-v1").unwrap();

        let hash_with = |args: &[String]| {
            hash_jvm_inputs_with_config(
                &agent,
                std::slice::from_ref(&classes),
                "21.0.5",
                "App#test",
                1000,
                30_000,
                args,
                DEFAULT_VIRTUAL_CPUS,
                DEFAULT_TIMEZONE,
                DEFAULT_LOCALE,
                &PerturbationConfig::default(),
            )
            .unwrap()
        };

        let arg_with_opts = vec![format!("-javaagent:{}=mode=fast,k=v", extra_agent.display())];
        let h1 = hash_with(&arg_with_opts);
        assert!(!is_uncacheable_inputs_hash(&h1));

        // Mutating the additional -javaagent JAR bytes invalidates inputs_hash even with =opts.
        fs::write(&extra_agent, b"PK\x03\x04extra-v2").unwrap();
        let h2 = hash_with(&arg_with_opts);
        assert!(!is_uncacheable_inputs_hash(&h2));
        assert_ne!(h1, h2);

        // Changing options suffix also changes inputs_hash.
        let arg_diff_opts = vec![format!("-javaagent:{}=mode=slow,k=v", extra_agent.display())];
        let h3 = hash_with(&arg_diff_opts);
        assert_ne!(h2, h3);

        // Missing or directory or empty -javaagent JAR marks uncacheable.
        let missing = vec![format!(
            "-javaagent:{}=opt=1",
            dir.path().join("missing-agent.jar").display()
        )];
        assert!(is_uncacheable_inputs_hash(&hash_with(&missing)));
        assert!(is_uncacheable_inputs_hash(&hash_with(&[format!(
            "-javaagent:{}",
            classes.display()
        )])));
        assert!(is_uncacheable_inputs_hash(&hash_with(&["-javaagent:=opt".to_string()])));

        #[cfg(unix)]
        {
            use std::os::unix::fs::{symlink, PermissionsExt};
            let link_agent = dir.path().join("linked-agent.jar");
            symlink(&extra_agent, &link_agent).unwrap();
            let link_args = vec![format!("-javaagent:{}=opt", link_agent.display())];
            let hl1 = hash_with(&link_args);
            assert!(!is_uncacheable_inputs_hash(&hl1));
            fs::write(&extra_agent, b"PK\x03\x04extra-v3").unwrap();
            let hl2 = hash_with(&link_args);
            assert_ne!(hl1, hl2);

            let broken = dir.path().join("broken-agent.jar");
            symlink(dir.path().join("nope.jar"), &broken).unwrap();
            assert!(is_uncacheable_inputs_hash(&hash_with(&[format!(
                "-javaagent:{}",
                broken.display()
            )])));

            let locked = dir.path().join("locked-agent.jar");
            fs::write(&locked, b"PK\x03\x04locked").unwrap();
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
            if fs::read(&locked).is_err() {
                assert!(is_uncacheable_inputs_hash(&hash_with(&[format!(
                    "-javaagent:{}",
                    locked.display()
                )])));
            }
            let _ = fs::set_permissions(&locked, fs::Permissions::from_mode(0o644));
        }
    }

    #[test]
    fn s_rust_01_hash_python_venv_site_packages_digest_tracks_dist_pth_editable_and_exts() {
        let dir = tempdir().unwrap();
        let proj = dir.path().join("proj");
        let venv = proj.join(".venv");
        let sp = venv.join("lib/python3.12/site-packages");
        let dist_info = sp.join("demo_pkg-1.0.0.dist-info");
        let pkg_dir = sp.join("demo_pkg");
        let editable_src = dir.path().join("editable_dep/src/edpkg");

        fs::create_dir_all(&proj).unwrap();
        fs::create_dir_all(&dist_info).unwrap();
        fs::create_dir_all(&pkg_dir).unwrap();
        fs::create_dir_all(&editable_src).unwrap();

        fs::write(venv.join("pyvenv.cfg"), "home = /usr/bin\n").unwrap();
        fs::write(dist_info.join("METADATA"), "Name: demo-pkg\nVersion: 1.0.0\n").unwrap();
        fs::write(dist_info.join("RECORD"), "demo_pkg/__init__.py,sha256=abc,10\n").unwrap();
        fs::write(
            dist_info.join("direct_url.json"),
            format!(
                "{{\"dir_info\": {{\"editable\": true}}, \"url\": \"file://{}\"}}",
                dir.path().join("editable_dep").display()
            ),
        )
        .unwrap();
        fs::write(pkg_dir.join("__init__.py"), "VAL = 1\n").unwrap();
        fs::write(pkg_dir.join("_native.so"), b"ELF-v1").unwrap();
        fs::write(editable_src.join("__init__.py"), "ED = 1\n").unwrap();

        let pth_target = dir.path().join("pth_dep");
        fs::create_dir_all(&pth_target).unwrap();
        fs::write(pth_target.join("helper.py"), "H = 1\n").unwrap();
        fs::write(
            sp.join("custom.pth"),
            format!("# comment\n{}\n", pth_target.display()),
        )
        .unwrap();

        let d1 = hash_python_venv_site_packages_digest(Some(&venv), Some(&proj), &[]);
        assert!(!d1.uncacheable);
        assert!(!d1.digest.is_empty());
        assert_eq!(
            d1,
            hash_python_venv_site_packages_digest(Some(&venv), Some(&proj), &[])
        );

        // Runtime __pycache__/.pyc generation must NOT perturb the digest.
        fs::create_dir_all(pkg_dir.join("__pycache__")).unwrap();
        fs::write(pkg_dir.join("__pycache__/__init__.cpython-312.pyc"), b"pyc1").unwrap();
        assert_eq!(
            d1,
            hash_python_venv_site_packages_digest(Some(&venv), Some(&proj), &[])
        );

        // Mutating METADATA, RECORD, .py, .so, .pth, and editable targets each change the digest.
        fs::write(dist_info.join("METADATA"), "Name: demo-pkg\nVersion: 2.0.0\n").unwrap();
        let d2 = hash_python_venv_site_packages_digest(Some(&venv), Some(&proj), &[]);
        assert_ne!(d1, d2);

        fs::write(dist_info.join("RECORD"), "demo_pkg/__init__.py,sha256=def,10\n").unwrap();
        let d3 = hash_python_venv_site_packages_digest(Some(&venv), Some(&proj), &[]);
        assert_ne!(d2, d3);

        // Same-length rapid mutation of installed .py and .so must still invalidate.
        fs::write(pkg_dir.join("__init__.py"), "VAL = 2\n").unwrap();
        let d4 = hash_python_venv_site_packages_digest(Some(&venv), Some(&proj), &[]);
        assert_ne!(d3, d4);

        fs::write(pkg_dir.join("_native.so"), b"ELF-v2").unwrap();
        let d5 = hash_python_venv_site_packages_digest(Some(&venv), Some(&proj), &[]);
        assert_ne!(d4, d5);

        fs::write(editable_src.join("__init__.py"), "ED = 2\n").unwrap();
        let d6 = hash_python_venv_site_packages_digest(Some(&venv), Some(&proj), &[]);
        assert_ne!(d5, d6);

        fs::write(pth_target.join("helper.py"), "H = 2\n").unwrap();
        let d7 = hash_python_venv_site_packages_digest(Some(&venv), Some(&proj), &[]);
        assert_ne!(d6, d7);

        // Broken symlink inside site-packages marks uncacheable.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(dir.path().join("nonexistent.py"), sp.join("broken.py")).unwrap();
            let d_broken = hash_python_venv_site_packages_digest(Some(&venv), Some(&proj), &[]);
            assert!(d_broken.uncacheable);
        }
    }

    #[test]
    fn t_rust_01_hash_jvm_inputs_hashes_class_summary_file_and_marks_missing_uncacheable() {
        let dir = tempdir().unwrap();
        let agent = dir.path().join("agent.jar");
        let classes = dir.path().join("classes");
        fs::create_dir_all(&classes).unwrap();
        fs::write(&agent, b"PK\x03\x04agent").unwrap();
        fs::write(classes.join("App.class"), b"\xCA\xFE\xBA\xBE").unwrap();

        let summary_file = dir.path().join("summaries.bin");
        fs::write(&summary_file, b"SUMMARY-v1").unwrap();

        let hash_with = |args: &[String]| {
            hash_jvm_inputs_with_config(
                &agent,
                std::slice::from_ref(&classes),
                "21.0.5",
                "App#test",
                1000,
                30_000,
                args,
                DEFAULT_VIRTUAL_CPUS,
                DEFAULT_TIMEZONE,
                DEFAULT_LOCALE,
                &PerturbationConfig::default(),
            )
            .unwrap()
        };

        let arg = vec![format!("-Drewind.classSummaryFile={}", summary_file.display())];
        let h1 = hash_with(&arg);
        assert!(!is_uncacheable_inputs_hash(&h1));

        // Mutating classSummaryFile bytes must invalidate inputs_hash even with identical path.
        fs::write(&summary_file, b"SUMMARY-v2").unwrap();
        let h2 = hash_with(&arg);
        assert!(!is_uncacheable_inputs_hash(&h2));
        assert_ne!(h1, h2);

        // Missing, directory, or empty value marks uncacheable.
        assert!(is_uncacheable_inputs_hash(&hash_with(&[format!(
            "-Drewind.classSummaryFile={}",
            dir.path().join("missing-summary.bin").display()
        )])));
        assert!(is_uncacheable_inputs_hash(&hash_with(&[format!(
            "-Drewind.classSummaryFile={}",
            classes.display()
        )])));
        assert!(is_uncacheable_inputs_hash(&hash_with(&[
            "-Drewind.classSummaryFile=".to_string()
        ])));

        #[cfg(unix)]
        {
            use std::os::unix::fs::{symlink, PermissionsExt};
            let link_summary = dir.path().join("linked-summary.bin");
            symlink(&summary_file, &link_summary).unwrap();
            let link_args = vec![format!("-Drewind.classSummaryFile={}", link_summary.display())];
            let hl1 = hash_with(&link_args);
            assert!(!is_uncacheable_inputs_hash(&hl1));
            fs::write(&summary_file, b"SUMMARY-v3").unwrap();
            let hl2 = hash_with(&link_args);
            assert_ne!(hl1, hl2);

            let broken = dir.path().join("broken-summary.bin");
            symlink(dir.path().join("nope.bin"), &broken).unwrap();
            assert!(is_uncacheable_inputs_hash(&hash_with(&[format!(
                "-Drewind.classSummaryFile={}",
                broken.display()
            )])));

            let locked = dir.path().join("locked-summary.bin");
            fs::write(&locked, b"SUMMARY-LOCKED").unwrap();
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
            if fs::read(&locked).is_err() {
                assert!(is_uncacheable_inputs_hash(&hash_with(&[format!(
                    "-Drewind.classSummaryFile={}",
                    locked.display()
                )])));
            }
            let _ = fs::set_permissions(&locked, fs::Permissions::from_mode(0o644));
        }
    }

    #[test]
    fn t_rust_02_hash_python_inputs_tracks_native_extensions_in_project_and_workspace() {
        let dir = tempdir().unwrap();
        let proj = dir.path().join("app");
        let ws_ext = dir.path().join("native_ws");
        let target_ext = dir.path().join("ext_suite");
        fs::create_dir_all(proj.join("pkg")).unwrap();
        fs::create_dir_all(ws_ext.join("c_mod")).unwrap();
        fs::create_dir_all(&target_ext).unwrap();

        fs::write(proj.join("pkg/__init__.py"), "VAL = 1\n").unwrap();
        fs::write(proj.join("pkg/_fast.so"), b"SO-v1").unwrap();
        fs::write(proj.join("pkg/_win.pyd"), b"PYD-v1").unwrap();
        fs::write(ws_ext.join("c_mod/_mac.dylib"), b"DYLIB-v1").unwrap();
        fs::write(ws_ext.join("c_mod/_win.dll"), b"DLL-v1").unwrap();
        fs::write(target_ext.join("test_ext.py"), "def test_ext(): pass\n").unwrap();
        fs::write(target_ext.join("_target.so"), b"TARGET-SO-v1").unwrap();

        let hash_now = || {
            hash_python_inputs_with_workspace(
                &proj,
                std::slice::from_ref(&ws_ext),
                "3.12.0",
                target_ext.to_str().unwrap(),
                1000,
                30_000,
                &[],
                DEFAULT_VIRTUAL_CPUS,
                DEFAULT_TIMEZONE,
                DEFAULT_LOCALE,
                &PerturbationConfig::default(),
            )
            .unwrap()
        };

        let h0 = hash_now();
        assert!(!is_uncacheable_inputs_hash(&h0));

        fs::write(proj.join("pkg/_fast.so"), b"SO-v2").unwrap();
        let h1 = hash_now();
        assert_ne!(h0, h1, "rebuilding .so in project_root must change inputs_hash");

        fs::write(proj.join("pkg/_win.pyd"), b"PYD-v2").unwrap();
        let h2 = hash_now();
        assert_ne!(h1, h2, "rebuilding .pyd in project_root must change inputs_hash");

        fs::write(ws_ext.join("c_mod/_mac.dylib"), b"DYLIB-v2").unwrap();
        let h3 = hash_now();
        assert_ne!(h2, h3, "rebuilding .dylib in workspace extra_root must change inputs_hash");

        fs::write(ws_ext.join("c_mod/_win.dll"), b"DLL-v2").unwrap();
        let h4 = hash_now();
        assert_ne!(h3, h4, "rebuilding .dll in workspace extra_root must change inputs_hash");

        fs::write(target_ext.join("_target.so"), b"TARGET-SO-v2").unwrap();
        let h5 = hash_now();
        assert_ne!(h4, h5, "rebuilding .so in external target dir must change inputs_hash");
    }

    fn build_test_jar(entries: &[(&str, &[u8], bool)]) -> Vec<u8> {
        struct CdMeta {
            name: Vec<u8>,
            method: u16,
            crc: u32,
            comp_size: u32,
            uncomp_size: u32,
            offset: u32,
        }
        let mut out = Vec::new();
        let mut cds = Vec::new();
        for (name, data, deflate_stored_block) in entries {
            let name_bytes = name.as_bytes();
            let crc = crate::artifact_diff::crc32_ieee(data);
            let uncomp_size = data.len() as u32;
            let (method, payload) = if *deflate_stored_block {
                let mut buf = Vec::with_capacity(5 + data.len());
                let len = data.len() as u16;
                buf.push(0x01); // BFINAL=1, BTYPE=00 (stored DEFLATE block)
                buf.extend_from_slice(&len.to_le_bytes());
                buf.extend_from_slice(&(!len).to_le_bytes());
                buf.extend_from_slice(data);
                (8u16, buf)
            } else {
                (0u16, data.to_vec())
            };
            let comp_size = payload.len() as u32;
            let offset = out.len() as u32;
            out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&method.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&comp_size.to_le_bytes());
            out.extend_from_slice(&uncomp_size.to_le_bytes());
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(&payload);
            cds.push(CdMeta {
                name: name_bytes.to_vec(),
                method,
                crc,
                comp_size,
                uncomp_size,
                offset,
            });
        }
        let cd_offset = out.len() as u32;
        for cd in &cds {
            out.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&cd.method.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&cd.crc.to_le_bytes());
            out.extend_from_slice(&cd.comp_size.to_le_bytes());
            out.extend_from_slice(&cd.uncomp_size.to_le_bytes());
            out.extend_from_slice(&(cd.name.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&cd.offset.to_le_bytes());
            out.extend_from_slice(&cd.name);
        }
        let cd_size = (out.len() as u32) - cd_offset;
        let count = cds.len() as u16;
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
    fn u_rust_01_hash_jvm_inputs_expands_manifest_class_path_recursively_with_cycles() {
        let dir = tempdir().unwrap();
        let agent = dir.path().join("agent.jar");
        fs::write(&agent, b"PK\x03\x04agent").unwrap();

        let cp_dir = dir.path().join("cp");
        let libs_dir = cp_dir.join("libs");
        let sub_dir = libs_dir.join("nested");
        let res_dir = cp_dir.join("res");
        fs::create_dir_all(&sub_dir).unwrap();
        fs::create_dir_all(&res_dir).unwrap();

        let dep_spaced = libs_dir.join("my dep.jar");
        let dep_trans = sub_dir.join("transitive.jar");
        let dep_cycle = libs_dir.join("cycle.jar");
        let res_cfg = res_dir.join("cfg.properties");
        fs::write(&res_cfg, b"mode=v1\n").unwrap();

        // Cycle: transitive.jar -> ../cycle.jar -> ../cp/main.jar (back to root JAR!)
        let main_jar = cp_dir.join("main.jar");
        fs::write(
            &dep_cycle,
            build_test_jar(&[(
                "META-INF/MANIFEST.MF",
                b"Manifest-Version: 1.0\r\nClass-Path: ../main.jar\r\n",
                false,
            )]),
        )
        .unwrap();
        fs::write(
            &dep_trans,
            build_test_jar(&[
                (
                    "META-INF/MANIFEST.MF",
                    b"Manifest-Version: 1.0\nClass-Path: ../cycle.jar\n",
                    true,
                ),
                ("T.class", b"t-v1", false),
            ]),
        )
        .unwrap();
        // my dep.jar references nested/transitive.jar relative to `libs/`!
        fs::write(
            &dep_spaced,
            build_test_jar(&[
                (
                    "META-INF/MANIFEST.MF",
                    b"Manifest-Version: 1.0\r\nClass-Path: nested/transitive.jar\r\n",
                    false,
                ),
                ("S.class", b"s-v1", false),
            ]),
        )
        .unwrap();

        // RFC-style 72-byte continuation splitting `libs/my%20dep.jar` and `res/` across lines.
        let main_manifest = concat!(
            "Manifest-Version: 1.0\r\n",
            "Class-Path: libs/m\r\n",
            " y%20dep.jar \r\n",
            " res/\r\n",
            "Main-Class: com.example.Main\r\n",
        );
        fs::write(
            &main_jar,
            build_test_jar(&[("META-INF/MANIFEST.MF", main_manifest.as_bytes(), true)]),
        )
        .unwrap();

        let hash_main = || {
            hash_jvm_inputs_with_config(
                &agent,
                std::slice::from_ref(&main_jar),
                "21.0.5",
                "com.example.Main#test",
                1000,
                30_000,
                &[],
                DEFAULT_VIRTUAL_CPUS,
                DEFAULT_TIMEZONE,
                DEFAULT_LOCALE,
                &PerturbationConfig::default(),
            )
            .unwrap()
        };

        let h1 = hash_main();
        assert!(
            !is_uncacheable_inputs_hash(&h1),
            "valid manifest Class-Path with cycle must terminate cleanly and stay cacheable: {h1}"
        );
        assert_eq!(h1, hash_main());

        // Mutating URL-encoded manifest dep changes inputs_hash.
        fs::write(
            &dep_spaced,
            build_test_jar(&[
                (
                    "META-INF/MANIFEST.MF",
                    b"Manifest-Version: 1.0\r\nClass-Path: nested/transitive.jar\r\n",
                    false,
                ),
                ("S.class", b"s-v2", false),
            ]),
        )
        .unwrap();
        let h2 = hash_main();
        assert_ne!(h1, h2);

        // Mutating transitive JAR referenced by `my dep.jar` changes inputs_hash.
        fs::write(
            &dep_trans,
            build_test_jar(&[
                (
                    "META-INF/MANIFEST.MF",
                    b"Manifest-Version: 1.0\nClass-Path: ../cycle.jar\n",
                    true,
                ),
                ("T.class", b"t-v2", false),
            ]),
        )
        .unwrap();
        let h3 = hash_main();
        assert_ne!(h2, h3);

        // Mutating file inside directory referenced by manifest Class-Path changes inputs_hash.
        fs::write(&res_cfg, b"mode=v2\n").unwrap();
        let h4 = hash_main();
        assert_ne!(h3, h4);

        // Unreadable manifest Class-Path target marks inputs_hash uncacheable.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dep_trans, fs::Permissions::from_mode(0o000)).unwrap();
            if fs::read(&dep_trans).is_err() {
                let h_locked = hash_main();
                assert!(
                    is_uncacheable_inputs_hash(&h_locked),
                    "unreadable manifest Class-Path JAR must mark uncacheable: {h_locked}"
                );
            }
            let _ = fs::set_permissions(&dep_trans, fs::Permissions::from_mode(0o644));
        }

        // Absent optional Class-Path entry stays cacheable, and creating it later invalidates.
        let opt_jar = cp_dir.join("optional.jar");
        fs::write(
            &main_jar,
            build_test_jar(&[(
                "META-INF/MANIFEST.MF",
                b"Manifest-Version: 1.0\r\nClass-Path: optional.jar\r\n",
                false,
            )]),
        )
        .unwrap();
        let h_opt_absent = hash_main();
        assert!(!is_uncacheable_inputs_hash(&h_opt_absent));
        fs::write(&opt_jar, b"PK\x03\x04opt-created").unwrap();
        let h_opt_present = hash_main();
        assert_ne!(h_opt_absent, h_opt_present);
    }

    #[test]
    fn u_rust_02_hash_jvm_inputs_tracks_xbootclasspath_files_and_dirs() {
        let dir = tempdir().unwrap();
        let agent = dir.path().join("agent.jar");
        let classes = dir.path().join("classes");
        let boot_dir = dir.path().join("boot_classes");
        fs::create_dir_all(&classes).unwrap();
        fs::create_dir_all(&boot_dir).unwrap();
        fs::write(&agent, b"PK\x03\x04agent").unwrap();
        fs::write(classes.join("App.class"), b"\xCA\xFE\xBA\xBE").unwrap();

        let boot_a = dir.path().join("boot-a.jar");
        let boot_p = dir.path().join("boot-p.jar");
        let boot_dir_file = boot_dir.join("Patch.class");
        fs::write(&boot_a, b"PK\x03\x04boot-a-v1").unwrap();
        fs::write(&boot_p, b"PK\x03\x04boot-p-v1").unwrap();
        fs::write(&boot_dir_file, b"patch-v1").unwrap();

        let hash_with = |args: &[String]| {
            hash_jvm_inputs_with_config(
                &agent,
                std::slice::from_ref(&classes),
                "21.0.5",
                "App#test",
                1000,
                30_000,
                args,
                DEFAULT_VIRTUAL_CPUS,
                DEFAULT_TIMEZONE,
                DEFAULT_LOCALE,
                &PerturbationConfig::default(),
            )
            .unwrap()
        };

        let joined_a = std::env::join_paths([&boot_a, &boot_dir])
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let args = vec![
            format!("-Xbootclasspath/a:{joined_a}"),
            format!("-Xbootclasspath/p:{}", boot_p.display()),
        ];

        let h1 = hash_with(&args);
        assert!(!is_uncacheable_inputs_hash(&h1));

        fs::write(&boot_a, b"PK\x03\x04boot-a-v2").unwrap();
        let h2 = hash_with(&args);
        assert_ne!(h1, h2);

        fs::write(&boot_dir_file, b"patch-v2").unwrap();
        let h3 = hash_with(&args);
        assert_ne!(h2, h3);

        fs::write(&boot_p, b"PK\x03\x04boot-p-v2").unwrap();
        let h4 = hash_with(&args);
        assert_ne!(h3, h4);

        let full_args = vec![format!("-Xbootclasspath:{}", boot_a.display())];
        let hf1 = hash_with(&full_args);
        assert!(!is_uncacheable_inputs_hash(&hf1));
        fs::write(&boot_a, b"PK\x03\x04boot-a-v3").unwrap();
        assert_ne!(hf1, hash_with(&full_args));

        // Missing or empty bootclasspath marks uncacheable.
        assert!(is_uncacheable_inputs_hash(&hash_with(&[format!(
            "-Xbootclasspath/a:{}",
            dir.path().join("missing-boot.jar").display()
        )])));
        assert!(is_uncacheable_inputs_hash(&hash_with(&[
            "-Xbootclasspath/a:".to_string()
        ])));
    }

    #[test]
    fn u_rust_03_hash_jvm_inputs_expands_argfiles_recursively_for_agents_and_bootclasspath() {
        let dir = tempdir().unwrap();
        let work_dir = dir.path().join("subproject");
        let agent = dir.path().join("agent.jar");
        let classes = work_dir.join("classes");
        let agents_dir = work_dir.join("agents");
        let boot_dir = work_dir.join("boot");
        fs::create_dir_all(&classes).unwrap();
        fs::create_dir_all(&agents_dir).unwrap();
        fs::create_dir_all(&boot_dir).unwrap();
        fs::write(&agent, b"PK\x03\x04agent").unwrap();
        fs::write(classes.join("App.class"), b"\xCA\xFE\xBA\xBE").unwrap();

        let java_agent = agents_dir.join("my agent.jar");
        let native_agent = agents_dir.join("native.so");
        let boot_jar = boot_dir.join("patch.jar");
        fs::write(&java_agent, b"PK\x03\x04javaagent-v1").unwrap();
        fs::write(&native_agent, b"ELF-v1").unwrap();
        fs::write(&boot_jar, b"PK\x03\x04boot-v1").unwrap();

        let inner_args = work_dir.join("inner.args");
        fs::write(
            &inner_args,
            concat!(
                "# nested options\n",
                "-javaagent:\"agents/my agent.jar\"=opt=1\n",
                "-agentpath:agents/native.so=dbg\n",
                "-Xbootclasspath/a:boot/patch.jar\n",
            ),
        )
        .unwrap();

        let outer_args = work_dir.join("outer.args");
        fs::write(&outer_args, "-Xmx256m\n@inner.args\n").unwrap();

        let hash_in = |args: &[String]| {
            hash_jvm_inputs_with_config_in(
                &agent,
                std::slice::from_ref(&classes),
                "21.0.5",
                "App#test",
                1000,
                30_000,
                args,
                DEFAULT_VIRTUAL_CPUS,
                DEFAULT_TIMEZONE,
                DEFAULT_LOCALE,
                &PerturbationConfig::default(),
                Some(&work_dir),
            )
            .unwrap()
        };

        let jvm_args = vec![format!("@{}", outer_args.display())];
        let h1 = hash_in(&jvm_args);
        assert!(!is_uncacheable_inputs_hash(&h1));

        // Mutating -javaagent inside nested @inner.args invalidates without touching argfiles.
        fs::write(&java_agent, b"PK\x03\x04javaagent-v2").unwrap();
        let h2 = hash_in(&jvm_args);
        assert_ne!(h1, h2);

        // Mutating -agentpath inside nested @inner.args invalidates.
        fs::write(&native_agent, b"ELF-v2").unwrap();
        let h3 = hash_in(&jvm_args);
        assert_ne!(h2, h3);

        // Mutating -Xbootclasspath/a inside nested @inner.args invalidates.
        fs::write(&boot_jar, b"PK\x03\x04boot-v2").unwrap();
        let h4 = hash_in(&jvm_args);
        assert_ne!(h3, h4);

        // Cyclic @argfiles terminate cleanly and mark uncacheable.
        let cyc_a = work_dir.join("cyc_a.args");
        let cyc_b = work_dir.join("cyc_b.args");
        fs::write(&cyc_a, "@cyc_b.args\n").unwrap();
        fs::write(&cyc_b, "@cyc_a.args\n").unwrap();
        let h_cycle = hash_in(&[format!("@{}", cyc_a.display())]);
        assert!(is_uncacheable_inputs_hash(&h_cycle));
    }

    #[test]
    fn u_rust_05_hash_python_inputs_includes_target_packages_and_skips_cargo_target() {
        let dir = tempdir().unwrap();
        let py_proj = dir.path().join("py_proj");
        fs::create_dir_all(py_proj.join("target")).unwrap();
        fs::create_dir_all(py_proj.join("pkg/target")).unwrap();
        fs::create_dir_all(py_proj.join("tests")).unwrap();
        fs::write(py_proj.join("pyproject.toml"), "[project]\nname = \"demo\"\n").unwrap();
        fs::write(py_proj.join("target/__init__.py"), "VAL = 1\n").unwrap();
        fs::write(py_proj.join("pkg/target/helper.py"), "H = 1\n").unwrap();
        fs::write(py_proj.join("tests/test_t.py"), "def test_t(): pass\n").unwrap();

        let hash_py = || {
            hash_python_inputs(
                &py_proj,
                "3.12.0",
                "tests/test_t.py",
                1000,
                30_000,
                &[],
            )
            .unwrap()
        };

        let h1 = hash_py();
        fs::write(py_proj.join("target/__init__.py"), "VAL = 2\n").unwrap();
        let h2 = hash_py();
        assert_ne!(h1, h2, "editing Python package named `target` must invalidate hash");

        fs::write(py_proj.join("pkg/target/helper.py"), "H = 2\n").unwrap();
        let h3 = hash_py();
        assert_ne!(h2, h3, "editing nested `pkg/target` Python module must invalidate hash");

        // Rust build dir (`Cargo.toml` sibling + `CACHEDIR.TAG` without Python files) is skipped.
        let rust_py_proj = dir.path().join("rust_py");
        fs::create_dir_all(rust_py_proj.join("target/debug/build")).unwrap();
        fs::create_dir_all(rust_py_proj.join("tests")).unwrap();
        fs::write(rust_py_proj.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        fs::write(rust_py_proj.join("pyproject.toml"), "[project]\nname = \"x\"\n").unwrap();
        fs::write(rust_py_proj.join("target/CACHEDIR.TAG"), "Signature: 8a477f597d28d172789f06886806bc55\n").unwrap();
        fs::write(rust_py_proj.join("target/debug/build/artifact.rlib"), b"RLIB-1").unwrap();
        fs::write(rust_py_proj.join("tests/test_r.py"), "def test_r(): pass\n").unwrap();

        let hr1 = hash_python_inputs(&rust_py_proj, "3.12.0", "tests/test_r.py", 1000, 30_000, &[]).unwrap();
        fs::write(rust_py_proj.join("target/debug/build/artifact.rlib"), b"RLIB-2").unwrap();
        let hr2 = hash_python_inputs(&rust_py_proj, "3.12.0", "tests/test_r.py", 1000, 30_000, &[]).unwrap();
        assert_eq!(hr1, hr2, "Cargo build `target/` directory without Python files should remain skipped");
    }

    #[test]
    fn u_rust_06_hash_python_inputs_includes_sourceless_pyc_outside_pycache() {
        let dir = tempdir().unwrap();
        let proj = dir.path().join("proj");
        let ws = dir.path().join("ws");
        fs::create_dir_all(proj.join("pkg/__pycache__")).unwrap();
        fs::create_dir_all(ws.join("lib")).unwrap();
        fs::write(proj.join("pyproject.toml"), "[project]\nname = \"demo\"\n").unwrap();
        fs::write(proj.join("pkg/__init__.py"), "").unwrap();
        fs::write(proj.join("pkg/compiled.pyc"), b"PYC-v1").unwrap();
        fs::write(proj.join("pkg/__pycache__/ignored.cpython-312.pyc"), b"CACHE-v1").unwrap();
        fs::write(ws.join("lib/ws_mod.pyc"), b"WS-PYC-v1").unwrap();

        let hash_now = || {
            hash_python_inputs_with_workspace(
                &proj,
                std::slice::from_ref(&ws),
                "3.12.0",
                ".",
                1000,
                30_000,
                &[],
                DEFAULT_VIRTUAL_CPUS,
                DEFAULT_TIMEZONE,
                DEFAULT_LOCALE,
                &PerturbationConfig::default(),
            )
            .unwrap()
        };

        let h1 = hash_now();
        // __pycache__ .pyc remains ignored.
        fs::write(proj.join("pkg/__pycache__/ignored.cpython-312.pyc"), b"CACHE-v2").unwrap();
        assert_eq!(h1, hash_now());

        // Sourceless .pyc outside __pycache__ in project_root invalidates hash.
        fs::write(proj.join("pkg/compiled.pyc"), b"PYC-v2").unwrap();
        let h2 = hash_now();
        assert_ne!(h1, h2);

        // Sourceless .pyc outside __pycache__ in workspace root invalidates hash.
        fs::write(ws.join("lib/ws_mod.pyc"), b"WS-PYC-v2").unwrap();
        let h3 = hash_now();
        assert_ne!(h2, h3);
    }

    #[test]
    fn u_rust_07_hash_python_inputs_includes_pytest_toml_and_dot_pytest_toml() {
        let dir = tempdir().unwrap();
        let proj = dir.path().join("proj");
        let ws = dir.path().join("ws");
        fs::create_dir_all(proj.join("tests/nested")).unwrap();
        fs::create_dir_all(&ws).unwrap();
        fs::write(proj.join("pyproject.toml"), "[project]\nname = \"demo\"\n").unwrap();
        fs::write(proj.join("tests/test_a.py"), "def test_a(): pass\n").unwrap();

        let hash_now = || {
            hash_python_inputs_with_workspace(
                &proj,
                std::slice::from_ref(&ws),
                "3.12.0",
                "tests/test_a.py",
                1000,
                30_000,
                &[],
                DEFAULT_VIRTUAL_CPUS,
                DEFAULT_TIMEZONE,
                DEFAULT_LOCALE,
                &PerturbationConfig::default(),
            )
            .unwrap()
        };

        let h0 = hash_now();

        fs::write(proj.join("pytest.toml"), "[pytest]\naddopts = [\"-q\"]\n").unwrap();
        let h1 = hash_now();
        assert_ne!(h0, h1);

        fs::write(proj.join("pytest.toml"), "[pytest]\naddopts = [\"-v\"]\n").unwrap();
        let h2 = hash_now();
        assert_ne!(h1, h2);

        fs::write(proj.join(".pytest.toml"), "[pytest]\nxfail_strict = false\n").unwrap();
        let h3 = hash_now();
        assert_ne!(h2, h3);

        fs::write(proj.join(".pytest.toml"), "[pytest]\nxfail_strict = true\n").unwrap();
        let h4 = hash_now();
        assert_ne!(h3, h4);

        fs::write(proj.join("tests/nested/pytest.toml"), "[pytest]\naddopts = [\"-x\"]\n").unwrap();
        let h5 = hash_now();
        assert_ne!(h4, h5);

        fs::write(ws.join(".pytest.toml"), "[pytest]\naddopts = [\"-ra\"]\n").unwrap();
        let h6 = hash_now();
        assert_ne!(h5, h6);
    }

    #[test]
    fn v_rust_03_hash_jvm_inputs_tracks_module_path_and_upgrade_module_path_including_argfiles() {
        let dir = tempdir().unwrap();
        let work_dir = dir.path().join("proj");
        let agent = dir.path().join("rewind-agent.jar");
        let classes = work_dir.join("classes");
        let mods_dir = work_dir.join("mods");
        let p_dir = work_dir.join("pmods");
        let up_dir = work_dir.join("up");
        let arg_dir = work_dir.join("argmods");
        for d in [&classes, &mods_dir, &p_dir, &up_dir, &arg_dir] {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(&agent, b"PK\x03\x04agent").unwrap();
        fs::write(classes.join("Main.class"), b"main").unwrap();

        let mod_jar = mods_dir.join("app.jar");
        let mod_exploded = mods_dir.join("exploded/module-info.class");
        let p_jar = p_dir.join("dep.jar");
        let up_jar = up_dir.join("patch.jar");
        let arg_jar = arg_dir.join("from-argfile.jar");
        fs::create_dir_all(mod_exploded.parent().unwrap()).unwrap();
        fs::write(&mod_jar, b"PK\x03\x04mod-v1").unwrap();
        fs::write(&mod_exploded, b"cls-v1").unwrap();
        fs::write(&p_jar, b"PK\x03\x04p-v1").unwrap();
        fs::write(&up_jar, b"PK\x03\x04up-v1").unwrap();
        fs::write(&arg_jar, b"PK\x03\x04arg-v1").unwrap();

        let argfile = work_dir.join("mods.args");
        fs::write(
            &argfile,
            "--upgrade-module-path=argmods/from-argfile.jar\n",
        )
        .unwrap();

        let mp_pair = std::env::join_paths(["mods/app.jar", "mods/exploded"])
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let jvm_args = vec![
            format!("--module-path={mp_pair}"),
            "-p".to_string(),
            "pmods".to_string(),
            "--upgrade-module-path".to_string(),
            "up/patch.jar".to_string(),
            "@mods.args".to_string(),
        ];

        let hash_now = |args: &[String]| {
            hash_jvm_inputs_with_config_in(
                &agent,
                std::slice::from_ref(&classes),
                "21.0.5",
                "MainTest#t",
                1000,
                30_000,
                args,
                DEFAULT_VIRTUAL_CPUS,
                DEFAULT_TIMEZONE,
                DEFAULT_LOCALE,
                &PerturbationConfig::default(),
                Some(&work_dir),
            )
            .unwrap()
        };

        let h1 = hash_now(&jvm_args);
        assert!(!is_uncacheable_inputs_hash(&h1));

        fs::write(&mod_jar, b"PK\x03\x04mod-v2").unwrap();
        let h2 = hash_now(&jvm_args);
        assert_ne!(h1, h2);

        fs::write(&mod_exploded, b"cls-v2").unwrap();
        let h3 = hash_now(&jvm_args);
        assert_ne!(h2, h3);

        fs::write(&p_jar, b"PK\x03\x04p-v2").unwrap();
        let h4 = hash_now(&jvm_args);
        assert_ne!(h3, h4);

        fs::write(&up_jar, b"PK\x03\x04up-v2").unwrap();
        let h5 = hash_now(&jvm_args);
        assert_ne!(h4, h5);

        fs::write(&arg_jar, b"PK\x03\x04arg-v2").unwrap();
        let h6 = hash_now(&jvm_args);
        assert_ne!(h5, h6);

        // Missing module-path target marks uncacheable.
        fs::remove_file(&p_jar).unwrap();
        let missing_args = vec!["-p".to_string(), "pmods/dep.jar".to_string()];
        assert!(is_uncacheable_inputs_hash(&hash_now(&missing_args)));
    }

    #[test]
    fn v_rust_04_hash_python_inputs_tracks_project_data_excludes_ignored_dirs_and_caps_oversized_data() {
        let dir = tempdir().unwrap();
        let proj = dir.path().join("proj");
        fs::create_dir_all(proj.join("fixtures")).unwrap();
        fs::create_dir_all(proj.join("tests")).unwrap();
        fs::create_dir_all(proj.join(".git/objects")).unwrap();
        fs::create_dir_all(proj.join(".venv/lib")).unwrap();
        fs::create_dir_all(proj.join("pkg/__pycache__")).unwrap();
        fs::create_dir_all(proj.join(".pytest_cache/v")).unwrap();
        fs::create_dir_all(proj.join(".rewind/runs")).unwrap();
        fs::create_dir_all(proj.join(".rewind-rt/runs")).unwrap();
        fs::create_dir_all(proj.join("target/debug")).unwrap();
        fs::write(proj.join("Cargo.toml"), "[package]\nname = \"ext\"\n").unwrap();
        fs::write(
            proj.join("target/CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55\n",
        )
        .unwrap();
        fs::write(proj.join("pyproject.toml"), "[project]\nname = \"demo\"\n").unwrap();
        fs::write(proj.join("tests/test_data.py"), "def test_d(): pass\n").unwrap();
        fs::write(proj.join("data.json"), "{\"v\":1}\n").unwrap();
        fs::write(proj.join("fixtures/config.yaml"), "mode: a\n").unwrap();
        fs::write(proj.join(".git/objects/obj.json"), "git-v1").unwrap();
        fs::write(proj.join(".venv/lib/meta.json"), "venv-v1").unwrap();
        fs::write(proj.join("pkg/__pycache__/x.pyc"), b"pyc-v1").unwrap();
        fs::write(proj.join(".pytest_cache/v/state.json"), "pc-v1").unwrap();
        fs::write(proj.join(".rewind/runs/r.json"), "rw-v1").unwrap();
        fs::write(proj.join(".rewind-rt/runs/r.json"), "rt-v1").unwrap();
        fs::write(proj.join("target/debug/out.json"), "rust-v1").unwrap();

        let hash_now = || {
            hash_python_inputs(
                &proj,
                "3.12.0",
                "tests/test_data.py",
                1000,
                30_000,
                &[],
            )
            .unwrap()
        };

        let h1 = hash_now();
        assert!(!is_uncacheable_inputs_hash(&h1));

        // Ignored directories do not change inputs_hash.
        fs::write(proj.join(".git/objects/obj.json"), "git-v2").unwrap();
        fs::write(proj.join(".venv/lib/meta.json"), "venv-v2").unwrap();
        fs::write(proj.join("pkg/__pycache__/x.pyc"), b"pyc-v2").unwrap();
        fs::write(proj.join(".pytest_cache/v/state.json"), "pc-v2").unwrap();
        fs::write(proj.join(".rewind/runs/r.json"), "rw-v2").unwrap();
        fs::write(proj.join(".rewind-rt/runs/r.json"), "rt-v2").unwrap();
        fs::write(proj.join("target/debug/out.json"), "rust-v2").unwrap();
        fs::write(proj.join(".DS_Store"), b"finder-junk").unwrap();
        assert_eq!(h1, hash_now());

        // Same-length mutation of project data.json and nested fixture data invalidates inputs_hash.
        fs::write(proj.join("data.json"), "{\"v\":2}\n").unwrap();
        let h2 = hash_now();
        assert_ne!(h1, h2);

        fs::write(proj.join("fixtures/config.yaml"), "mode: b\n").unwrap();
        let h3 = hash_now();
        assert_ne!(h2, h3);

        // Count cap marks uncacheable.
        let h_count_cap = hash_python_inputs_with_workspace_and_data_cap(
            &proj,
            &[],
            "3.12.0",
            "tests/test_data.py",
            1000,
            30_000,
            &[],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &PerturbationConfig::default(),
            1,
            MAX_PYTHON_PROJECT_DATA_BYTES,
        )
        .unwrap();
        assert!(is_uncacheable_inputs_hash(&h_count_cap));

        // Sparse oversized data file exceeding default size cap marks uncacheable without reading it.
        let huge = fs::File::create(proj.join("fixtures/huge.bin")).unwrap();
        huge.set_len(MAX_PYTHON_PROJECT_DATA_BYTES + 1).unwrap();
        let h_size_cap = hash_now();
        assert!(is_uncacheable_inputs_hash(&h_size_cap));
    }

    #[test]
    fn v_rust_05_hash_python_venv_site_packages_digest_tracks_standalone_pyc_outside_pycache() {
        let dir = tempdir().unwrap();
        let proj = dir.path().join("proj");
        let venv = proj.join(".venv");
        let sp = venv.join("lib/python3.12/site-packages");
        let pkg = sp.join("pkg");
        fs::create_dir_all(&proj).unwrap();
        fs::create_dir_all(pkg.join("__pycache__")).unwrap();
        fs::write(venv.join("pyvenv.cfg"), "home = /usr/bin\n").unwrap();
        fs::write(sp.join("top_sourceless.pyc"), b"TOP-PYC-v1").unwrap();
        fs::write(pkg.join("sub_sourceless.pyc"), b"PKG-PYC-v1").unwrap();
        fs::write(pkg.join("__pycache__/cached.cpython-312.pyc"), b"CACHE-v1").unwrap();

        let d1 = hash_python_venv_site_packages_digest(Some(&venv), Some(&proj), &[]);
        assert!(!d1.uncacheable);

        // __pycache__ .pyc remains ignored.
        fs::write(pkg.join("__pycache__/cached.cpython-312.pyc"), b"CACHE-v2").unwrap();
        assert_eq!(
            d1,
            hash_python_venv_site_packages_digest(Some(&venv), Some(&proj), &[])
        );

        // Top-level standalone .pyc invalidates digest.
        fs::write(sp.join("top_sourceless.pyc"), b"TOP-PYC-v2").unwrap();
        let d2 = hash_python_venv_site_packages_digest(Some(&venv), Some(&proj), &[]);
        assert_ne!(d1, d2);

        // Package-level standalone .pyc outside __pycache__ invalidates digest.
        fs::write(pkg.join("sub_sourceless.pyc"), b"PKG-PYC-v2").unwrap();
        let d3 = hash_python_venv_site_packages_digest(Some(&venv), Some(&proj), &[]);
        assert_ne!(d2, d3);
    }

    #[test]
    fn v_rust_06_hash_python_venv_site_packages_digest_handles_executable_pth_lines() {
        let dir = tempdir().unwrap();
        let proj = dir.path().join("proj");
        let venv = proj.join(".venv");
        let sp = venv.join("lib/python3.12/site-packages");
        let ext = dir.path().join("ext_pkg");
        fs::create_dir_all(&proj).unwrap();
        fs::create_dir_all(&sp).unwrap();
        fs::create_dir_all(ext.join("ed")).unwrap();
        fs::write(venv.join("pyvenv.cfg"), "home = /usr/bin\n").unwrap();
        fs::write(ext.join("ed/__init__.py"), "VAL = 1\n").unwrap();
        fs::write(ext.join("ed/helper.py"), "H = 1\n").unwrap();

        // 1. Known static setuptools editable finder (`MAPPING` literal) resolves cleanly and stays cacheable.
        fs::write(
            sp.join("__editable__.ed-1.0.pth"),
            "import __editable___ed_1_0_finder; __editable___ed_1_0_finder.install()\n",
        )
        .unwrap();
        fs::write(
            sp.join("__editable___ed_1_0_finder.py"),
            format!(
                "import sys\nMAPPING = {{\"ed\": \"{}\"}}\nNAMESPACES = {{}}\ndef install():\n    sys.meta_path.append(None)\n",
                ext.join("ed/__init__.py").display()
            ),
        )
        .unwrap();

        let d_static = hash_python_venv_site_packages_digest(Some(&venv), Some(&proj), &[]);
        assert!(!d_static.uncacheable);

        // Mutating a submodule in the resolved static finder target invalidates the venv digest.
        fs::write(ext.join("ed/helper.py"), "H = 2\n").unwrap();
        let d_static2 = hash_python_venv_site_packages_digest(Some(&venv), Some(&proj), &[]);
        assert!(!d_static2.uncacheable);
        assert_ne!(d_static, d_static2);

        // 2. Arbitrary executable `import ` / `import\t` `.pth` lines mark venv digest uncacheable.
        fs::write(
            sp.join("dynamic_hook.pth"),
            "import sys; sys.path.insert(0, '/tmp/runtime_injected')\n",
        )
        .unwrap();
        let d_exec_space = hash_python_venv_site_packages_digest(Some(&venv), Some(&proj), &[]);
        assert!(d_exec_space.uncacheable);

        fs::remove_file(sp.join("dynamic_hook.pth")).unwrap();
        fs::write(
            sp.join("tab_hook.pth"),
            "import\tos; os.environ['X'] = '1'\n",
        )
        .unwrap();
        let d_exec_tab = hash_python_venv_site_packages_digest(Some(&venv), Some(&proj), &[]);
        assert!(d_exec_tab.uncacheable);
    }

    #[test]
    fn w_rust_01_hash_jvm_inputs_tracks_patch_module_inline_two_token_and_argfile() {
        let dir = tempdir().unwrap();
        let work_dir = dir.path().join("proj");
        let agent = dir.path().join("rewind-agent.jar");
        let classes = work_dir.join("classes");
        let patch_dir = work_dir.join("patches/dir");
        let patch_jar1 = work_dir.join("patches/base.jar");
        let patch_jar2 = work_dir.join("patches/sql.jar");
        let patch_jar3 = work_dir.join("patches/xml.jar");
        for p in [&classes, &patch_dir] {
            fs::create_dir_all(p).unwrap();
        }
        fs::write(&agent, b"PK\x03\x04agent").unwrap();
        fs::write(classes.join("Main.class"), b"main").unwrap();
        let patch_dir_cls = patch_dir.join("java/lang/Helper.class");
        fs::create_dir_all(patch_dir_cls.parent().unwrap()).unwrap();
        fs::write(&patch_dir_cls, b"helper-v1").unwrap();
        fs::write(&patch_jar1, b"PK\x03\x04base-v1").unwrap();
        fs::write(&patch_jar2, b"PK\x03\x04sql-v1").unwrap();
        fs::write(&patch_jar3, b"PK\x03\x04xml-v1").unwrap();

        let argfile = work_dir.join("patch.args");
        fs::write(&argfile, "--patch-module java.xml=patches/xml.jar\n").unwrap();

        let base_pair = std::env::join_paths(["patches/base.jar", "patches/dir"])
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let jvm_args = vec![
            format!("--patch-module=java.base={base_pair}"),
            "--patch-module".to_string(),
            "java.sql=patches/sql.jar".to_string(),
            "@patch.args".to_string(),
        ];

        let hash_now = |args: &[String]| {
            hash_jvm_inputs_with_config_in(
                &agent,
                std::slice::from_ref(&classes),
                "21.0.5",
                "MainTest#t",
                1000,
                30_000,
                args,
                DEFAULT_VIRTUAL_CPUS,
                DEFAULT_TIMEZONE,
                DEFAULT_LOCALE,
                &PerturbationConfig::default(),
                Some(&work_dir),
            )
            .unwrap()
        };

        let h1 = hash_now(&jvm_args);
        assert!(!is_uncacheable_inputs_hash(&h1));

        fs::write(&patch_jar1, b"PK\x03\x04base-v2").unwrap();
        let h2 = hash_now(&jvm_args);
        assert_ne!(h1, h2);

        fs::write(&patch_dir_cls, b"helper-v2").unwrap();
        let h3 = hash_now(&jvm_args);
        assert_ne!(h2, h3);

        fs::write(&patch_jar2, b"PK\x03\x04sql-v2").unwrap();
        let h4 = hash_now(&jvm_args);
        assert_ne!(h3, h4);

        fs::write(&patch_jar3, b"PK\x03\x04xml-v2").unwrap();
        let h5 = hash_now(&jvm_args);
        assert_ne!(h4, h5);

        // Missing or malformed --patch-module target marks uncacheable.
        fs::remove_file(&patch_jar2).unwrap();
        let missing_args = vec![
            "--patch-module".to_string(),
            "java.sql=patches/sql.jar".to_string(),
        ];
        assert!(is_uncacheable_inputs_hash(&hash_now(&missing_args)));
        assert!(is_uncacheable_inputs_hash(&hash_now(&[
            "--patch-module=invalid_no_equals".to_string()
        ])));
        assert!(is_uncacheable_inputs_hash(&hash_now(&[
            "--patch-module=java.base=".to_string()
        ])));
    }

    #[test]
    fn w_rust_02_hash_jvm_inputs_expands_javaagent_manifest_class_path_and_cycles() {
        let dir = tempdir().unwrap();
        let work_dir = dir.path().join("proj");
        let agents_dir = work_dir.join("agents");
        let libs_dir = agents_dir.join("libs");
        let res_dir = agents_dir.join("res");
        let classes = work_dir.join("classes");
        for d in [&libs_dir, &res_dir, &classes] {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(classes.join("Main.class"), b"main").unwrap();

        let primary_agent = dir.path().join("rewind-agent.jar");
        let primary_dep = dir.path().join("primary-dep.jar");
        let top_agent = agents_dir.join("top-agent.jar");
        let top_dep = libs_dir.join("top-dep.jar");
        let top_trans = libs_dir.join("top-trans.jar");
        let arg_agent = agents_dir.join("arg-agent.jar");
        let arg_dep = libs_dir.join("arg-dep.jar");
        let res_cfg = res_dir.join("agent.properties");
        fs::write(&res_cfg, b"flag=1\n").unwrap();

        fs::write(
            &primary_dep,
            build_test_jar(&[("P.class", b"p-v1", false)]),
        )
        .unwrap();
        fs::write(
            &primary_agent,
            build_test_jar(&[(
                "META-INF/MANIFEST.MF",
                b"Manifest-Version: 1.0\r\nClass-Path: primary-dep.jar\r\n",
                false,
            )]),
        )
        .unwrap();
        // Cycle: top-trans.jar -> ../top-agent.jar
        fs::write(
            &top_trans,
            build_test_jar(&[
                (
                    "META-INF/MANIFEST.MF",
                    b"Manifest-Version: 1.0\r\nClass-Path: ../top-agent.jar\r\n",
                    false,
                ),
                ("T.class", b"t-v1", false),
            ]),
        )
        .unwrap();
        fs::write(
            &top_dep,
            build_test_jar(&[(
                "META-INF/MANIFEST.MF",
                b"Manifest-Version: 1.0\r\nClass-Path: top-trans.jar\r\n",
                true,
            )]),
        )
        .unwrap();
        fs::write(
            &top_agent,
            build_test_jar(&[(
                "META-INF/MANIFEST.MF",
                b"Manifest-Version: 1.0\r\nClass-Path: libs/top-dep.jar res/\r\n",
                true,
            )]),
        )
        .unwrap();
        fs::write(&arg_dep, build_test_jar(&[("A.class", b"a-v1", false)])).unwrap();
        fs::write(
            &arg_agent,
            build_test_jar(&[(
                "META-INF/MANIFEST.MF",
                b"Manifest-Version: 1.0\r\nClass-Path: libs/arg-dep.jar\r\n",
                false,
            )]),
        )
        .unwrap();

        let argfile = work_dir.join("agents.args");
        fs::write(&argfile, "-javaagent:agents/arg-agent.jar=mode=1\n").unwrap();

        let jvm_args = vec![
            "-javaagent:agents/top-agent.jar=fast=true".to_string(),
            "@agents.args".to_string(),
        ];

        let hash_now = || {
            hash_jvm_inputs_with_config_in(
                &primary_agent,
                std::slice::from_ref(&classes),
                "21.0.5",
                "MainTest#t",
                1000,
                30_000,
                &jvm_args,
                DEFAULT_VIRTUAL_CPUS,
                DEFAULT_TIMEZONE,
                DEFAULT_LOCALE,
                &PerturbationConfig::default(),
                Some(&work_dir),
            )
            .unwrap()
        };

        let h1 = hash_now();
        assert!(!is_uncacheable_inputs_hash(&h1));

        // Transitive Class-Path JAR of top-level -javaagent invalidates inputs_hash.
        fs::write(
            &top_trans,
            build_test_jar(&[
                (
                    "META-INF/MANIFEST.MF",
                    b"Manifest-Version: 1.0\r\nClass-Path: ../top-agent.jar\r\n",
                    false,
                ),
                ("T.class", b"t-v2", false),
            ]),
        )
        .unwrap();
        let h2 = hash_now();
        assert_ne!(h1, h2);

        // Directory Class-Path entry of top-level -javaagent invalidates inputs_hash.
        fs::write(&res_cfg, b"flag=2\n").unwrap();
        let h3 = hash_now();
        assert_ne!(h2, h3);

        // Class-Path JAR of @argfile -javaagent invalidates inputs_hash.
        fs::write(&arg_dep, build_test_jar(&[("A.class", b"a-v2", false)])).unwrap();
        let h4 = hash_now();
        assert_ne!(h3, h4);

        // Class-Path JAR of primary agent_jar invalidates inputs_hash.
        fs::write(
            &primary_dep,
            build_test_jar(&[("P.class", b"p-v2", false)]),
        )
        .unwrap();
        let h5 = hash_now();
        assert_ne!(h4, h5);

        // Unreadable agent Class-Path target marks uncacheable.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&arg_dep, fs::Permissions::from_mode(0o000)).unwrap();
            if fs::read(&arg_dep).is_err() {
                assert!(is_uncacheable_inputs_hash(&hash_now()));
            }
            let _ = fs::set_permissions(&arg_dep, fs::Permissions::from_mode(0o644));
        }
    }

    #[test]
    fn w_rust_03_hash_python_site_packages_digest_tracks_extra_user_site_and_unreadable() {
        let dir = tempdir().unwrap();
        let proj = dir.path().join("proj");
        let venv = proj.join(".venv");
        let venv_sp = venv.join("lib/python3.12/site-packages");
        let user_sp = dir.path().join("userbase/lib/python3.12/site-packages");
        let user_pkg = user_sp.join("userpkg");
        let ext_ed = dir.path().join("ext_editable");
        for d in [&proj, &venv_sp, &user_pkg, &ext_ed] {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(
            venv.join("pyvenv.cfg"),
            "home = /usr/bin\ninclude-system-site-packages = true\n",
        )
        .unwrap();
        fs::write(venv_sp.join("venv_mod.py"), "V = 1\n").unwrap();
        fs::write(user_pkg.join("__init__.py"), "U = 1\n").unwrap();
        fs::write(ext_ed.join("ed_mod.py"), "E = 1\n").unwrap();
        fs::write(
            user_sp.join("ed.pth"),
            format!("{}\n", ext_ed.display()),
        )
        .unwrap();

        // Without venv: user-site still produces deterministic digest and tracks edits & editable .pth.
        let d1 = hash_python_site_packages_digest(
            None,
            std::slice::from_ref(&user_sp),
            Some(&proj),
            &[],
        );
        assert!(!d1.uncacheable);
        assert!(!d1.digest.is_empty());

        fs::write(user_pkg.join("__init__.py"), "U = 2\n").unwrap();
        let d2 = hash_python_site_packages_digest(
            None,
            std::slice::from_ref(&user_sp),
            Some(&proj),
            &[],
        );
        assert_ne!(d1, d2);

        fs::write(ext_ed.join("ed_mod.py"), "E = 2\n").unwrap();
        let d3 = hash_python_site_packages_digest(
            None,
            std::slice::from_ref(&user_sp),
            Some(&proj),
            &[],
        );
        assert_ne!(d2, d3);

        // With venv + user-site combined: mutating either invalidates.
        let dv1 = hash_python_site_packages_digest(
            Some(&venv),
            std::slice::from_ref(&user_sp),
            Some(&proj),
            &[],
        );
        assert!(!dv1.uncacheable);
        fs::write(venv_sp.join("venv_mod.py"), "V = 2\n").unwrap();
        let dv2 = hash_python_site_packages_digest(
            Some(&venv),
            std::slice::from_ref(&user_sp),
            Some(&proj),
            &[],
        );
        assert_ne!(dv1, dv2);

        // Non-directory / unreadable user-site marks uncacheable.
        let bad_file_sp = dir.path().join("not_a_dir");
        fs::write(&bad_file_sp, "x").unwrap();
        let d_nondir = hash_python_site_packages_digest(None, &[bad_file_sp], Some(&proj), &[]);
        assert!(d_nondir.uncacheable);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&user_sp, fs::Permissions::from_mode(0o000)).unwrap();
            if fs::read_dir(&user_sp).is_err() {
                let d_locked = hash_python_site_packages_digest(
                    None,
                    std::slice::from_ref(&user_sp),
                    Some(&proj),
                    &[],
                );
                assert!(d_locked.uncacheable);
            }
            let _ = fs::set_permissions(&user_sp, fs::Permissions::from_mode(0o755));
        }
    }

    #[test]
    fn w_rust_04_hash_python_inputs_tracks_external_workspace_data_and_respects_caps() {
        let dir = tempdir().unwrap();
        let ws = dir.path().join("ws");
        let proj = ws.join("packages/app");
        let shared = ws.join("packages/shared");
        for d in [
            proj.join("tests"),
            shared.join("pkg/data"),
            shared.join(".venv/lib"),
            shared.join(".git/objects"),
            shared.join("pkg/__pycache__"),
            shared.join(".pytest_cache/v"),
            shared.join("node_modules/x"),
            shared.join("target/debug"),
        ] {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(proj.join("pyproject.toml"), "[project]\nname = \"app\"\n").unwrap();
        fs::write(proj.join("tests/test_app.py"), "def test_a(): pass\n").unwrap();
        fs::write(shared.join("Cargo.toml"), "[package]\nname = \"s\"\n").unwrap();
        fs::write(
            shared.join("target/CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55\n",
        )
        .unwrap();
        fs::write(shared.join("pkg/__init__.py"), "V = 1\n").unwrap();
        fs::write(shared.join("pkg/data/schema.json"), "{\"v\":1}\n").unwrap();
        fs::write(shared.join("pkg/data/cfg.yaml"), "mode: a\n").unwrap();
        fs::write(shared.join(".venv/lib/ignored.json"), "v1").unwrap();
        fs::write(shared.join(".git/objects/obj.json"), "g1").unwrap();
        fs::write(shared.join("pkg/__pycache__/m.pyc"), b"p1").unwrap();
        fs::write(shared.join(".pytest_cache/v/state.json"), "c1").unwrap();
        fs::write(shared.join("node_modules/x/pkg.json"), "n1").unwrap();
        fs::write(shared.join("target/debug/out.json"), "r1").unwrap();

        let extra_roots = vec![shared.clone()];
        let hash_now = || {
            hash_python_inputs_with_workspace(
                &proj,
                &extra_roots,
                "3.12.0",
                "tests/test_app.py",
                1000,
                30_000,
                &[],
                DEFAULT_VIRTUAL_CPUS,
                DEFAULT_TIMEZONE,
                DEFAULT_LOCALE,
                &PerturbationConfig::default(),
            )
            .unwrap()
        };

        let h1 = hash_now();
        assert!(!is_uncacheable_inputs_hash(&h1));

        // Excluded dirs and .DS_Store inside external workspace root remain ignored.
        fs::write(shared.join(".venv/lib/ignored.json"), "v2").unwrap();
        fs::write(shared.join(".git/objects/obj.json"), "g2").unwrap();
        fs::write(shared.join("pkg/__pycache__/m.pyc"), b"p2").unwrap();
        fs::write(shared.join(".pytest_cache/v/state.json"), "c2").unwrap();
        fs::write(shared.join("node_modules/x/pkg.json"), "n2").unwrap();
        fs::write(shared.join("target/debug/out.json"), "r2").unwrap();
        fs::write(shared.join(".DS_Store"), b"junk").unwrap();
        assert_eq!(h1, hash_now());

        // Mutating package data inside external workspace root invalidates inputs_hash.
        fs::write(shared.join("pkg/data/schema.json"), "{\"v\":2}\n").unwrap();
        let h2 = hash_now();
        assert_ne!(h1, h2);

        fs::write(shared.join("pkg/data/cfg.yaml"), "mode: b\n").unwrap();
        let h3 = hash_now();
        assert_ne!(h2, h3);

        // Count cap marks external workspace root uncacheable.
        let h_count_cap = hash_python_inputs_with_workspace_and_data_cap(
            &proj,
            &extra_roots,
            "3.12.0",
            "tests/test_app.py",
            1000,
            30_000,
            &[],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &PerturbationConfig::default(),
            1,
            MAX_PYTHON_PROJECT_DATA_BYTES,
        )
        .unwrap();
        assert!(is_uncacheable_inputs_hash(&h_count_cap));

        // Sparse oversized data file exceeding size cap marks uncacheable without reading.
        let huge = fs::File::create(shared.join("pkg/data/huge.bin")).unwrap();
        huge.set_len(MAX_PYTHON_PROJECT_DATA_BYTES + 1).unwrap();
        assert!(is_uncacheable_inputs_hash(&hash_now()));
    }

    #[test]
    fn x_rust_01_hash_jvm_inputs_tracks_vm_options_file_and_nested_flags() {
        let dir = tempdir().unwrap();
        let work_dir = dir.path().join("proj");
        let classes = work_dir.join("classes");
        let conf_dir = work_dir.join("conf");
        let agents_dir = work_dir.join("agents");
        let boot_dir = work_dir.join("boot");
        for d in [&classes, &conf_dir, &agents_dir, &boot_dir] {
            fs::create_dir_all(d).unwrap();
        }
        let agent = dir.path().join("rewind-agent.jar");
        fs::write(&agent, b"PK\x03\x04agent").unwrap();
        fs::write(classes.join("Main.class"), b"main").unwrap();

        let vm_agent = agents_dir.join("vm-agent.jar");
        let nested_boot = boot_dir.join("nested-boot.jar");
        fs::write(&vm_agent, b"PK\x03\x04vmagent-v1").unwrap();
        fs::write(&nested_boot, b"PK\x03\x04boot-v1").unwrap();

        let nested_vmopts = conf_dir.join("nested.vmopts");
        fs::write(
            &nested_vmopts,
            format!("-Xbootclasspath/a:boot/nested-boot.jar\n"),
        )
        .unwrap();

        let base_vmopts = conf_dir.join("base.vmopts");
        fs::write(
            &base_vmopts,
            "# vm options\n-Xmx128m\n-javaagent:agents/vm-agent.jar=fast=1\n",
        )
        .unwrap();

        let argfile = work_dir.join("opts.args");
        fs::write(&argfile, "-XX:VMOptionsFile=conf/nested.vmopts\n").unwrap();

        let hash_now = |args: &[String]| {
            hash_jvm_inputs_with_config_in(
                &agent,
                std::slice::from_ref(&classes),
                "21.0.5",
                "MainTest#t",
                1000,
                30_000,
                args,
                DEFAULT_VIRTUAL_CPUS,
                DEFAULT_TIMEZONE,
                DEFAULT_LOCALE,
                &PerturbationConfig::default(),
                Some(&work_dir),
            )
            .unwrap()
        };

        let jvm_args = vec![
            "-XX:VMOptionsFile=conf/base.vmopts".to_string(),
            "@opts.args".to_string(),
        ];
        let h1 = hash_now(&jvm_args);
        assert!(!is_uncacheable_inputs_hash(&h1));

        // Same-length mutation of base.vmopts invalidates inputs_hash.
        fs::write(
            &base_vmopts,
            "# vm options\n-Xmx256m\n-javaagent:agents/vm-agent.jar=fast=1\n",
        )
        .unwrap();
        let h2 = hash_now(&jvm_args);
        assert_ne!(h1, h2);

        // Mutating -javaagent JAR referenced inside VMOptionsFile invalidates inputs_hash.
        fs::write(&vm_agent, b"PK\x03\x04vmagent-v2").unwrap();
        let h3 = hash_now(&jvm_args);
        assert_ne!(h2, h3);

        // Mutating nested -Xbootclasspath/a JAR inside -XX:VMOptionsFile within @argfile invalidates.
        fs::write(&nested_boot, b"PK\x03\x04boot-v2").unwrap();
        let h4 = hash_now(&jvm_args);
        assert_ne!(h3, h4);

        // Missing, empty, or cyclic -XX:VMOptionsFile= marks uncacheable.
        assert!(is_uncacheable_inputs_hash(&hash_now(&[
            "-XX:VMOptionsFile=conf/missing.vmopts".to_string()
        ])));
        assert!(is_uncacheable_inputs_hash(&hash_now(&[
            "-XX:VMOptionsFile=".to_string()
        ])));
        let cyc_a = conf_dir.join("cyc_a.vmopts");
        let cyc_b = conf_dir.join("cyc_b.vmopts");
        fs::write(&cyc_a, "-XX:VMOptionsFile=conf/cyc_b.vmopts\n").unwrap();
        fs::write(&cyc_b, "-XX:VMOptionsFile=conf/cyc_a.vmopts\n").unwrap();
        assert!(is_uncacheable_inputs_hash(&hash_now(&[
            "-XX:VMOptionsFile=conf/cyc_a.vmopts".to_string()
        ])));
    }

    #[test]
    fn x_rust_02_hash_jvm_inputs_expands_javaagent_boot_class_path() {
        let dir = tempdir().unwrap();
        let work_dir = dir.path().join("proj");
        let agents_dir = work_dir.join("agents");
        let boot_libs = agents_dir.join("bootlibs");
        let boot_res = agents_dir.join("bootres");
        let classes = work_dir.join("classes");
        for d in [&boot_libs, &boot_res, &classes] {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(classes.join("Main.class"), b"main").unwrap();

        let primary_agent = dir.path().join("rewind-agent.jar");
        let primary_boot = dir.path().join("primary-boot.jar");
        let extra_agent = agents_dir.join("my-agent.jar");
        let agent_boot = boot_libs.join("agent-boot.jar");
        let boot_res_file = boot_res.join("boot.cfg");
        let arg_agent = agents_dir.join("arg-agent.jar");
        let arg_boot = boot_libs.join("arg-boot.jar");
        let cp_only_jar = work_dir.join("cp-only.jar");
        let cp_only_boot = work_dir.join("ignored-cp-boot.jar");

        fs::write(&primary_boot, build_test_jar(&[("PB.class", b"pb-v1", false)])).unwrap();
        fs::write(
            &primary_agent,
            build_test_jar(&[(
                "META-INF/MANIFEST.MF",
                b"Manifest-Version: 1.0\r\nBoot-Class-Path: primary-boot.jar\r\n",
                false,
            )]),
        )
        .unwrap();
        fs::write(&agent_boot, build_test_jar(&[("AB.class", b"ab-v1", false)])).unwrap();
        fs::write(&boot_res_file, b"cfg=1\n").unwrap();
        fs::write(
            &extra_agent,
            build_test_jar(&[(
                "META-INF/MANIFEST.MF",
                b"Manifest-Version: 1.0\r\nBoot-Class-Path: bootlibs/agent-boot.jar bootres/\r\n",
                true,
            )]),
        )
        .unwrap();
        fs::write(&arg_boot, build_test_jar(&[("GB.class", b"gb-v1", false)])).unwrap();
        fs::write(
            &arg_agent,
            build_test_jar(&[(
                "META-INF/MANIFEST.MF",
                b"Manifest-Version: 1.0\r\nBoot-Class-Path: bootlibs/arg-boot.jar\r\n",
                false,
            )]),
        )
        .unwrap();
        fs::write(&cp_only_boot, build_test_jar(&[("IB.class", b"ib-v1", false)])).unwrap();
        fs::write(
            &cp_only_jar,
            build_test_jar(&[(
                "META-INF/MANIFEST.MF",
                b"Manifest-Version: 1.0\r\nBoot-Class-Path: ignored-cp-boot.jar\r\n",
                false,
            )]),
        )
        .unwrap();

        let argfile = work_dir.join("agents.args");
        fs::write(&argfile, "-javaagent:agents/arg-agent.jar=opt=1\n").unwrap();

        // Include `extra_agent` on classpath TOO to verify Boot-Class-Path still expands when
        // the same JAR appears on both `-cp` and `-javaagent:`.
        let cp = vec![classes.clone(), cp_only_jar.clone(), extra_agent.clone()];
        let jvm_args = vec![
            "-javaagent:agents/my-agent.jar=fast=true".to_string(),
            "@agents.args".to_string(),
        ];

        let hash_now = || {
            hash_jvm_inputs_with_config_in(
                &primary_agent,
                &cp,
                "21.0.5",
                "MainTest#t",
                1000,
                30_000,
                &jvm_args,
                DEFAULT_VIRTUAL_CPUS,
                DEFAULT_TIMEZONE,
                DEFAULT_LOCALE,
                &PerturbationConfig::default(),
                Some(&work_dir),
            )
            .unwrap()
        };

        let h1 = hash_now();
        assert!(!is_uncacheable_inputs_hash(&h1));

        // Non-agent -cp JAR's Boot-Class-Path is ignored by the JVM.
        fs::write(&cp_only_boot, build_test_jar(&[("IB.class", b"ib-v2", false)])).unwrap();
        assert_eq!(h1, hash_now());

        // Primary agent_jar Boot-Class-Path invalidates.
        fs::write(&primary_boot, build_test_jar(&[("PB.class", b"pb-v2", false)])).unwrap();
        let h2 = hash_now();
        assert_ne!(h1, h2);

        // -javaagent Boot-Class-Path JAR (even when also on -cp) invalidates.
        fs::write(&agent_boot, build_test_jar(&[("AB.class", b"ab-v2", false)])).unwrap();
        let h3 = hash_now();
        assert_ne!(h2, h3);

        // -javaagent Boot-Class-Path directory invalidates.
        fs::write(&boot_res_file, b"cfg=2\n").unwrap();
        let h4 = hash_now();
        assert_ne!(h3, h4);

        // -javaagent inside @argfile Boot-Class-Path JAR invalidates.
        fs::write(&arg_boot, build_test_jar(&[("GB.class", b"gb-v2", false)])).unwrap();
        let h5 = hash_now();
        assert_ne!(h4, h5);

        // Absent optional Boot-Class-Path entry remains cacheable; creating it invalidates.
        let opt_boot = boot_libs.join("optional-boot.jar");
        fs::write(
            &arg_agent,
            build_test_jar(&[(
                "META-INF/MANIFEST.MF",
                b"Manifest-Version: 1.0\r\nBoot-Class-Path: bootlibs/optional-boot.jar\r\n",
                false,
            )]),
        )
        .unwrap();
        let h_opt_absent = hash_now();
        assert!(!is_uncacheable_inputs_hash(&h_opt_absent));
        fs::write(&opt_boot, b"PK\x03\x04opt-boot").unwrap();
        assert_ne!(h_opt_absent, hash_now());

        // Unreadable Boot-Class-Path target marks uncacheable.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&opt_boot, fs::Permissions::from_mode(0o000)).unwrap();
            if fs::read(&opt_boot).is_err() {
                assert!(is_uncacheable_inputs_hash(&hash_now()));
            }
            let _ = fs::set_permissions(&opt_boot, fs::Permissions::from_mode(0o644));
        }
    }

    #[test]
    fn x_rust_03_hash_python_inputs_includes_extra_root_inside_excluded_project_dir() {
        let dir = tempdir().unwrap();
        let proj = dir.path().join("proj");
        let venv = proj.join(".venv");
        let sp = venv.join("lib/python3.12/site-packages");
        let tox_extra = proj.join(".tox/extra");
        let tox_unreferenced = proj.join(".tox/unreferenced");
        let node_extra = proj.join("node_modules/py_helper");
        let tox_editable = proj.join(".tox/ed_pkg");
        for d in [
            proj.join("tests"),
            sp.clone(),
            tox_extra.clone(),
            tox_unreferenced.clone(),
            node_extra.clone(),
            tox_editable.clone(),
        ] {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(proj.join("pyproject.toml"), "[project]\nname = \"demo\"\n").unwrap();
        fs::write(proj.join("tests/test_a.py"), "def test_a(): pass\n").unwrap();
        fs::write(tox_extra.join("helper.py"), "VAL = 1\n").unwrap();
        fs::write(tox_unreferenced.join("ignored.py"), "IGN = 1\n").unwrap();
        fs::write(node_extra.join("nm_mod.py"), "NM = 1\n").unwrap();
        fs::write(venv.join("pyvenv.cfg"), "home = /usr/bin\n").unwrap();
        fs::write(tox_editable.join("ed.py"), "ED = 1\n").unwrap();
        fs::write(
            sp.join("tox_ed.pth"),
            format!("{}\n", tox_editable.display()),
        )
        .unwrap();

        let extra_roots = vec![tox_extra.clone(), node_extra.clone()];
        let hash_now = || {
            hash_python_inputs_with_workspace(
                &proj,
                &extra_roots,
                "3.12.0",
                "tests/test_a.py",
                1000,
                30_000,
                &[],
                DEFAULT_VIRTUAL_CPUS,
                DEFAULT_TIMEZONE,
                DEFAULT_LOCALE,
                &PerturbationConfig::default(),
            )
            .unwrap()
        };

        let h1 = hash_now();
        assert!(!is_uncacheable_inputs_hash(&h1));

        // Unreferenced excluded subdir stays ignored.
        fs::write(tox_unreferenced.join("ignored.py"), "IGN = 2\n").unwrap();
        assert_eq!(h1, hash_now());

        // Explicit extra_root inside `.tox/` invalidates hash.
        fs::write(tox_extra.join("helper.py"), "VAL = 2\n").unwrap();
        let h2 = hash_now();
        assert_ne!(h1, h2);

        // Explicit extra_root inside `node_modules/` invalidates hash.
        fs::write(node_extra.join("nm_mod.py"), "NM = 2\n").unwrap();
        let h3 = hash_now();
        assert_ne!(h2, h3);

        // Editable `.pth` target inside excluded `.tox/` is not skipped by `proj` coverage check.
        let vd1 = hash_python_venv_site_packages_digest(Some(&venv), Some(&proj), &[proj.clone()]);
        assert!(!vd1.uncacheable);
        fs::write(tox_editable.join("ed.py"), "ED = 2\n").unwrap();
        let vd2 = hash_python_venv_site_packages_digest(Some(&venv), Some(&proj), &[proj.clone()]);
        assert_ne!(vd1, vd2);
    }

    #[test]
    fn x_rust_04_hash_python_inputs_tracks_external_target_ancestor_conftest_and_pytest_configs() {
        let dir = tempdir().unwrap();
        let outer = dir.path().join("outer");
        let proj = outer.join("proj");
        let ext_root = dir.path().join("ext_suite");
        let ext_mid = ext_root.join("group");
        let ext_leaf = ext_mid.join("sub");
        let ext_dir_target = ext_mid.join("suite_dir");
        for d in [proj.join("tests"), ext_leaf.clone(), ext_dir_target.clone()] {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(proj.join("pyproject.toml"), "[project]\nname = \"demo\"\n").unwrap();
        fs::write(proj.join("tests/test_in.py"), "def test_in(): pass\n").unwrap();
        fs::write(outer.join("conftest.py"), "OUTER = 1\n").unwrap();

        let ext_test = ext_leaf.join("test_ext.py");
        let ext_dir_test = ext_dir_target.join("test_dir.py");
        let leaf_conftest = ext_leaf.join("conftest.py");
        let mid_conftest = ext_mid.join("conftest.py");
        let root_ini = ext_root.join("pytest.ini");
        let root_pyproject = ext_root.join("pyproject.toml");
        let root_toml = ext_root.join("pytest.toml");
        fs::write(&ext_test, "def test_ext(fix): assert fix == 1\n").unwrap();
        fs::write(&ext_dir_test, "def test_d(fix): assert fix == 1\n").unwrap();
        fs::write(&leaf_conftest, "LEAF = 1\n").unwrap();
        fs::write(&mid_conftest, "MID = 1\n").unwrap();
        fs::write(&root_ini, "[pytest]\naddopts = -q\n").unwrap();
        fs::write(&root_pyproject, "[tool.pytest.ini_options]\nminversion = \"7.0\"\n").unwrap();
        fs::write(&root_toml, "[pytest]\nxfail_strict = false\n").unwrap();

        let hash_of = |target: &str| {
            hash_python_inputs_with_workspace(
                &proj,
                &[],
                "3.12.0",
                target,
                1000,
                30_000,
                &[],
                DEFAULT_VIRTUAL_CPUS,
                DEFAULT_TIMEZONE,
                DEFAULT_LOCALE,
                &PerturbationConfig::default(),
            )
            .unwrap()
        };

        // In-project target does not walk ancestors above `project_root`.
        let h_in_1 = hash_of("tests/test_in.py");
        fs::write(outer.join("conftest.py"), "OUTER = 2\n").unwrap();
        assert_eq!(h_in_1, hash_of("tests/test_in.py"));

        // External target file hashes parent and ancestor conftest.py + pytest configs.
        let ext_target_rel = "../".repeat(2) + "ext_suite/group/sub/test_ext.py::test_ext";
        let h1 = hash_of(&ext_target_rel);
        assert!(!is_uncacheable_inputs_hash(&h1));

        fs::write(&leaf_conftest, "LEAF = 2\n").unwrap();
        let h2 = hash_of(&ext_target_rel);
        assert_ne!(h1, h2);

        fs::write(&mid_conftest, "MID = 2\n").unwrap();
        let h3 = hash_of(&ext_target_rel);
        assert_ne!(h2, h3);

        fs::write(&root_ini, "[pytest]\naddopts = -v\n").unwrap();
        let h4 = hash_of(&ext_target_rel);
        assert_ne!(h3, h4);

        fs::write(&root_pyproject, "[tool.pytest.ini_options]\nminversion = \"8.0\"\n").unwrap();
        let h5 = hash_of(&ext_target_rel);
        assert_ne!(h4, h5);

        fs::write(&root_toml, "[pytest]\nxfail_strict = true\n").unwrap();
        let h6 = hash_of(&ext_target_rel);
        assert_ne!(h5, h6);

        // Creating a new ancestor conftest.py invalidates.
        let root_conftest = ext_root.join("conftest.py");
        fs::write(&root_conftest, "ROOT = 1\n").unwrap();
        let h7 = hash_of(&ext_target_rel);
        assert_ne!(h6, h7);

        // External directory target also tracks ancestor conftest.py in parent dir.
        let dir_target = ext_dir_target.to_string_lossy().into_owned();
        let hd1 = hash_of(&dir_target);
        fs::write(&mid_conftest, "MID = 3\n").unwrap();
        assert_ne!(hd1, hash_of(&dir_target));

        // Broken symlink at ancestor conftest.py marks uncacheable.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            fs::remove_file(&root_conftest).unwrap();
            symlink(ext_root.join("missing_conftest.py"), &root_conftest).unwrap();
            assert!(is_uncacheable_inputs_hash(&hash_of(&ext_target_rel)));
        }
    }

    #[test]
    fn y_rust_01_hash_python_site_packages_digest_tracks_editable_data_and_respects_caps() {
        let dir = tempdir().unwrap();
        let proj = dir.path().join("proj");
        let venv = proj.join(".venv");
        let sp = venv.join("lib/python3.12/site-packages");
        let ed_pth_root = dir.path().join("ed_pth");
        let ed_direct_root = dir.path().join("ed_direct");
        let dist_info = sp.join("ed_direct-1.0.0.dist-info");

        for d in [
            proj.clone(),
            dist_info.clone(),
            ed_pth_root.join("pkg/data"),
            ed_pth_root.join("pkg/__pycache__"),
            ed_pth_root.join(".venv/lib"),
            ed_pth_root.join(".git/objects"),
            ed_pth_root.join(".hypothesis/cache"),
            ed_pth_root.join("node_modules/x"),
            ed_pth_root.join("cargo_sub/target/debug"),
            ed_pth_root.join("pkg/target"),
            ed_direct_root.join("dmod/assets"),
        ] {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(venv.join("pyvenv.cfg"), "home = /usr/bin\n").unwrap();
        fs::write(sp.join("ed.pth"), format!("{}\n", ed_pth_root.display())).unwrap();
        fs::write(
            dist_info.join("METADATA"),
            "Name: ed-direct\nVersion: 1.0.0\n",
        )
        .unwrap();
        fs::write(
            dist_info.join("direct_url.json"),
            format!(
                "{{\"dir_info\": {{\"editable\": true}}, \"url\": \"file://{}\"}}",
                ed_direct_root.display()
            ),
        )
        .unwrap();

        fs::write(ed_pth_root.join("pkg/__init__.py"), "V = 1\n").unwrap();
        fs::write(ed_pth_root.join("pkg/a.py"), "A = 1\n").unwrap();
        fs::write(ed_pth_root.join("pkg/b.py"), "B = 1\n").unwrap();
        let value_json = ed_pth_root.join("pkg/data/value.json");
        fs::write(&value_json, "{\"n\":1}\n").unwrap();
        let target_json = ed_pth_root.join("pkg/target/cfg.json");
        fs::write(&target_json, "{\"t\":1}\n").unwrap();

        fs::write(ed_pth_root.join("pkg/__pycache__/x.pyc"), b"p1").unwrap();
        fs::write(ed_pth_root.join(".venv/lib/x.json"), "v1").unwrap();
        fs::write(ed_pth_root.join(".git/objects/x.json"), "g1").unwrap();
        fs::write(ed_pth_root.join(".hypothesis/cache/x.json"), "h1").unwrap();
        fs::write(ed_pth_root.join("node_modules/x/x.json"), "n1").unwrap();
        fs::write(ed_pth_root.join("cargo_sub/Cargo.toml"), "[package]\nname=\"c\"\n").unwrap();
        fs::write(
            ed_pth_root.join("cargo_sub/target/CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55\n",
        )
        .unwrap();
        fs::write(ed_pth_root.join("cargo_sub/target/debug/out.json"), "r1").unwrap();

        let direct_json = ed_direct_root.join("dmod/assets/info.json");
        fs::write(ed_direct_root.join("dmod/__init__.py"), "D = 1\n").unwrap();
        fs::write(&direct_json, "{\"d\":1}\n").unwrap();

        let digest_now = || hash_python_venv_site_packages_digest(Some(&venv), Some(&proj), &[]);
        let d1 = digest_now();
        assert!(!d1.uncacheable);

        // Ignored dirs and .DS_Store inside editable target remain ignored.
        fs::write(ed_pth_root.join("pkg/__pycache__/x.pyc"), b"p2").unwrap();
        fs::write(ed_pth_root.join(".venv/lib/x.json"), "v2").unwrap();
        fs::write(ed_pth_root.join(".git/objects/x.json"), "g2").unwrap();
        fs::write(ed_pth_root.join(".hypothesis/cache/x.json"), "h2").unwrap();
        fs::write(ed_pth_root.join("node_modules/x/x.json"), "n2").unwrap();
        fs::write(ed_pth_root.join("cargo_sub/target/debug/out.json"), "r2").unwrap();
        fs::write(ed_pth_root.join(".DS_Store"), b"junk").unwrap();
        assert_eq!(d1, digest_now());

        // Same-length mutation of value.json inside editable `.pth` package invalidates digest.
        fs::write(&value_json, "{\"n\":2}\n").unwrap();
        let d2 = digest_now();
        assert_ne!(d1, d2);

        // Python package directory named `target` inside editable package invalidates digest.
        fs::write(&target_json, "{\"t\":2}\n").unwrap();
        let d3 = digest_now();
        assert_ne!(d2, d3);

        // Package data inside editable `direct_url.json` target invalidates digest.
        fs::write(&direct_json, "{\"d\":2}\n").unwrap();
        let d4 = digest_now();
        assert_ne!(d3, d4);

        // Symlinked data file inside editable package invalidates digest.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let real_yaml = dir.path().join("real_cfg.yaml");
            fs::write(&real_yaml, "mode: a\n").unwrap();
            symlink(&real_yaml, ed_pth_root.join("pkg/data/linked.yaml")).unwrap();
            let dl1 = digest_now();
            assert!(!dl1.uncacheable);
            fs::write(&real_yaml, "mode: b\n").unwrap();
            let dl2 = digest_now();
            assert_ne!(dl1, dl2);
        }

        // Data file count cap excludes core `.py` files and marks > max_files uncacheable.
        let d_cap = hash_python_site_packages_digest_with_data_cap(
            Some(&venv),
            &[],
            Some(&proj),
            &[],
            1,
            MAX_PYTHON_PROJECT_DATA_BYTES,
        );
        assert!(d_cap.uncacheable);

        // Sparse oversized data file exceeding size cap marks uncacheable without reading.
        let huge = fs::File::create(ed_pth_root.join("pkg/data/huge.bin")).unwrap();
        huge.set_len(MAX_PYTHON_PROJECT_DATA_BYTES + 1).unwrap();
        assert!(digest_now().uncacheable);
    }

    #[test]
    fn y_rust_03_hash_jvm_inputs_tracks_xx_flags_file() {
        let dir = tempdir().unwrap();
        let work_dir = dir.path().join("proj");
        let classes = work_dir.join("classes");
        let conf_dir = work_dir.join("conf");
        for d in [&classes, &conf_dir] {
            fs::create_dir_all(d).unwrap();
        }
        let agent = dir.path().join("rewind-agent.jar");
        fs::write(&agent, b"PK\x03\x04agent").unwrap();
        fs::write(classes.join("Main.class"), b"main").unwrap();

        let direct_flags = conf_dir.join("app.flags");
        let argfile_flags = conf_dir.join("arg.flags");
        let vmopts_flags = conf_dir.join("vm.flags");
        fs::write(&direct_flags, "+UseSerialGC\n-UsePerfData\n").unwrap();
        fs::write(&argfile_flags, "TieredStopAtLevel=1\n").unwrap();
        fs::write(&vmopts_flags, "+PrintGC\n").unwrap();

        let argfile = work_dir.join("opts.args");
        fs::write(&argfile, "-XX:Flags=conf/arg.flags\n").unwrap();
        let vmopts = conf_dir.join("app.vmopts");
        fs::write(&vmopts, "-XX:Flags=conf/vm.flags\n").unwrap();

        let hash_now = |args: &[String]| {
            hash_jvm_inputs_with_config_in(
                &agent,
                std::slice::from_ref(&classes),
                "21.0.5",
                "MainTest#t",
                1000,
                30_000,
                args,
                DEFAULT_VIRTUAL_CPUS,
                DEFAULT_TIMEZONE,
                DEFAULT_LOCALE,
                &PerturbationConfig::default(),
                Some(&work_dir),
            )
            .unwrap()
        };

        let jvm_args = vec![
            "-XX:Flags=conf/app.flags".to_string(),
            "@opts.args".to_string(),
            "-XX:VMOptionsFile=conf/app.vmopts".to_string(),
        ];
        let h1 = hash_now(&jvm_args);
        assert!(!is_uncacheable_inputs_hash(&h1));

        // Same-length mutation of direct -XX:Flags= file invalidates inputs_hash.
        fs::write(&direct_flags, "+UseSerialGC\n+UsePerfData\n").unwrap();
        let h2 = hash_now(&jvm_args);
        assert_ne!(h1, h2);

        // Mutating -XX:Flags= inside @argfile invalidates inputs_hash.
        fs::write(&argfile_flags, "TieredStopAtLevel=2\n").unwrap();
        let h3 = hash_now(&jvm_args);
        assert_ne!(h2, h3);

        // Mutating -XX:Flags= inside -XX:VMOptionsFile= invalidates inputs_hash.
        fs::write(&vmopts_flags, "-PrintGC\n").unwrap();
        let h4 = hash_now(&jvm_args);
        assert_ne!(h3, h4);

        // Missing, empty, or directory -XX:Flags= marks uncacheable.
        assert!(is_uncacheable_inputs_hash(&hash_now(&[
            "-XX:Flags=conf/missing.flags".to_string()
        ])));
        assert!(is_uncacheable_inputs_hash(&hash_now(&[
            "-XX:Flags=".to_string()
        ])));
        assert!(is_uncacheable_inputs_hash(&hash_now(&[
            "-XX:Flags=conf".to_string()
        ])));

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let real_flags = dir.path().join("real.flags");
            fs::write(&real_flags, "+UseG1GC\n").unwrap();
            let linked_flags = conf_dir.join("linked.flags");
            symlink(&real_flags, &linked_flags).unwrap();
            let link_args = vec!["-XX:Flags=conf/linked.flags".to_string()];
            let hl1 = hash_now(&link_args);
            assert!(!is_uncacheable_inputs_hash(&hl1));
            fs::write(&real_flags, "-UseG1GC\n").unwrap();
            assert_ne!(hl1, hash_now(&link_args));

            fs::remove_file(&real_flags).unwrap();
            assert!(is_uncacheable_inputs_hash(&hash_now(&link_args)));
        }
    }

    #[cfg(unix)]
    #[test]
    fn z_rust_01_hash_jvm_inputs_resolves_symlinked_jar_manifest_against_canonical_parent() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let work_dir = dir.path().join("proj");
        let classes = work_dir.join("classes");
        let real_dir = dir.path().join("store/real_libs");
        let real_res = real_dir.join("res");
        let link_dir = work_dir.join("links");
        let real_agent_dir = dir.path().join("store/real_agents");
        let link_agent_dir = work_dir.join("agent_links");
        let nested_real_dir = dir.path().join("store/nested_real");
        let nested_link_dir = work_dir.join("nested_links");

        for d in [
            &classes,
            &real_res,
            &link_dir,
            &real_agent_dir,
            &link_agent_dir,
            &nested_real_dir,
            &nested_link_dir,
        ] {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(classes.join("Main.class"), b"main").unwrap();

        let primary_agent = dir.path().join("rewind-agent.jar");
        fs::write(&primary_agent, b"PK\x03\x04agent").unwrap();

        // Real classpath JAR referenced via symlink in `link_dir/app.jar`, with cycle back to symlink.
        let real_app = real_dir.join("real-app.jar");
        let link_app = link_dir.join("app.jar");
        let real_dep = real_dir.join("dep.jar");
        let real_trans = real_dir.join("trans.jar");
        let real_cfg = real_res.join("cfg.properties");
        fs::write(&real_cfg, b"mode=v1\n").unwrap();
        fs::write(
            &real_trans,
            build_test_jar(&[
                (
                    "META-INF/MANIFEST.MF",
                    format!("Manifest-Version: 1.0\r\nClass-Path: {}\r\n", link_app.display())
                        .as_bytes(),
                    false,
                ),
                ("Trans.class", b"trans-v1", false),
            ]),
        )
        .unwrap();
        fs::write(
            &real_dep,
            build_test_jar(&[
                (
                    "META-INF/MANIFEST.MF",
                    b"Manifest-Version: 1.0\r\nClass-Path: trans.jar\r\n",
                    false,
                ),
                ("Dep.class", b"dep-v1", false),
            ]),
        )
        .unwrap();

        // Also test nested symlinked Class-Path JAR: top.jar -> nested_links/mid.jar -> nested_real/mid.jar.
        let real_mid = nested_real_dir.join("mid.jar");
        let link_mid = nested_link_dir.join("mid.jar");
        let real_leaf = nested_real_dir.join("leaf.jar");
        let link_leaf = nested_link_dir.join("leaf.jar");
        fs::write(&real_leaf, build_test_jar(&[("RL.class", b"rl-v1", false)])).unwrap();
        fs::write(&link_leaf, build_test_jar(&[("LL.class", b"ll-v1", false)])).unwrap();
        fs::write(
            &real_mid,
            build_test_jar(&[(
                "META-INF/MANIFEST.MF",
                b"Manifest-Version: 1.0\r\nClass-Path: leaf.jar\r\n",
                false,
            )]),
        )
        .unwrap();
        symlink(&real_mid, &link_mid).unwrap();

        let top_jar = work_dir.join("top.jar");
        fs::write(
            &top_jar,
            build_test_jar(&[(
                "META-INF/MANIFEST.MF",
                b"Manifest-Version: 1.0\r\nClass-Path: nested_links/mid.jar\r\n",
                false,
            )]),
        )
        .unwrap();

        fs::write(
            &real_app,
            build_test_jar(&[(
                "META-INF/MANIFEST.MF",
                b"Manifest-Version: 1.0\r\nClass-Path: dep.jar res/\r\n",
                true,
            )]),
        )
        .unwrap();
        symlink(&real_app, &link_app).unwrap();

        // Symlinked -javaagent JAR with Boot-Class-Path and Class-Path relative to physical agent JAR.
        let real_agent = real_agent_dir.join("real-agent.jar");
        let link_agent = link_agent_dir.join("agent.jar");
        let real_boot_dep = real_agent_dir.join("boot-dep.jar");
        let real_agent_cp = real_agent_dir.join("agent-cp.jar");
        fs::write(&real_boot_dep, build_test_jar(&[("BD.class", b"bd-v1", false)])).unwrap();
        fs::write(&real_agent_cp, build_test_jar(&[("AC.class", b"ac-v1", false)])).unwrap();
        fs::write(
            &real_agent,
            build_test_jar(&[(
                "META-INF/MANIFEST.MF",
                b"Manifest-Version: 1.0\r\nBoot-Class-Path: boot-dep.jar\r\nClass-Path: agent-cp.jar\r\n",
                false,
            )]),
        )
        .unwrap();
        symlink(&real_agent, &link_agent).unwrap();

        let cp = vec![classes.clone(), link_app.clone(), top_jar.clone()];
        let jvm_args = vec!["-javaagent:agent_links/agent.jar=opt=1".to_string()];

        let hash_now = || {
            hash_jvm_inputs_with_config_in(
                &primary_agent,
                &cp,
                "21.0.5",
                "MainTest#t",
                1000,
                30_000,
                &jvm_args,
                DEFAULT_VIRTUAL_CPUS,
                DEFAULT_TIMEZONE,
                DEFAULT_LOCALE,
                &PerturbationConfig::default(),
                Some(&work_dir),
            )
            .unwrap()
        };

        let h1 = hash_now();
        assert!(!is_uncacheable_inputs_hash(&h1));

        // Direct Class-Path JAR resolved against physical JAR parent invalidates.
        fs::write(
            &real_dep,
            build_test_jar(&[
                (
                    "META-INF/MANIFEST.MF",
                    b"Manifest-Version: 1.0\r\nClass-Path: trans.jar\r\n",
                    false,
                ),
                ("Dep.class", b"dep-v2", false),
            ]),
        )
        .unwrap();
        let h2 = hash_now();
        assert_ne!(h1, h2);

        // Transitive Class-Path JAR off symlinked JAR invalidates.
        fs::write(
            &real_trans,
            build_test_jar(&[
                (
                    "META-INF/MANIFEST.MF",
                    format!("Manifest-Version: 1.0\r\nClass-Path: {}\r\n", link_app.display())
                        .as_bytes(),
                    false,
                ),
                ("Trans.class", b"trans-v2", false),
            ]),
        )
        .unwrap();
        let h3 = hash_now();
        assert_ne!(h2, h3);

        // Directory Class-Path entry resolved against physical JAR parent invalidates.
        fs::write(&real_cfg, b"mode=v2\n").unwrap();
        let h4 = hash_now();
        assert_ne!(h3, h4);

        // Symlinked -javaagent Boot-Class-Path and Class-Path resolved against physical JAR parent invalidate.
        fs::write(&real_boot_dep, build_test_jar(&[("BD.class", b"bd-v2", false)])).unwrap();
        let h5 = hash_now();
        assert_ne!(h4, h5);

        fs::write(&real_agent_cp, build_test_jar(&[("AC.class", b"ac-v2", false)])).unwrap();
        let h6 = hash_now();
        assert_ne!(h5, h6);

        // Nested symlinked Class-Path JAR invalidates on both physical and symlink parent targets.
        fs::write(&real_leaf, build_test_jar(&[("RL.class", b"rl-v2", false)])).unwrap();
        let h7 = hash_now();
        assert_ne!(h6, h7);

        fs::write(&link_leaf, build_test_jar(&[("LL.class", b"ll-v2", false)])).unwrap();
        let h8 = hash_now();
        assert_ne!(h7, h8);
    }

    #[test]
    fn z_rust_02_hash_python_site_packages_digest_handles_utf8_bom_in_pth_files() {
        let dir = tempdir().unwrap();
        let proj = dir.path().join("proj");
        let venv = proj.join(".venv");
        let sp = venv.join("lib/python3.12/site-packages");
        let ext_abs = dir.path().join("ext_bom_abs");
        let ext_comment = dir.path().join("ext_bom_comment");
        let ext_finder = dir.path().join("ext_bom_finder/bompkg");
        let rel_pkg = sp.join("rel_bom_pkg");
        for d in [&proj, &ext_abs, &ext_comment, &ext_finder, &rel_pkg] {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(venv.join("pyvenv.cfg"), "home = /usr/bin\n").unwrap();
        fs::write(ext_abs.join("mod_abs.py"), "ABS = 1\n").unwrap();
        fs::write(ext_comment.join("mod_cmt.py"), "CMT = 1\n").unwrap();
        fs::write(ext_finder.join("__init__.py"), "FINDER = 1\n").unwrap();
        fs::write(rel_pkg.join("mod_rel.py"), "REL = 1\n").unwrap();

        // 1. UTF-8 BOM before an absolute path in `.pth`.
        fs::write(
            sp.join("bom_abs.pth"),
            format!("\u{FEFF}{}\n", ext_abs.display()),
        )
        .unwrap();
        // 2. UTF-8 BOM before a relative path in `.pth`.
        fs::write(sp.join("bom_rel.pth"), "\u{FEFF}rel_bom_pkg\n").unwrap();
        // 3. UTF-8 BOM before a `#` comment followed by an absolute path.
        fs::write(
            sp.join("bom_comment.pth"),
            format!("\u{FEFF}# comment on BOM line\n{}\n", ext_comment.display()),
        )
        .unwrap();
        // 4. UTF-8 BOM before a static setuptools editable finder `import ` line.
        fs::write(
            sp.join("__editable__.bompkg-1.0.pth"),
            "\u{FEFF}import __editable___bompkg_1_0_finder; __editable___bompkg_1_0_finder.install()\n",
        )
        .unwrap();
        fs::write(
            sp.join("__editable___bompkg_1_0_finder.py"),
            format!(
                "\u{FEFF}import sys\nMAPPING = {{\"bompkg\": \"{}\"}}\nNAMESPACES = {{}}\ndef install():\n    sys.meta_path.append(None)\n",
                ext_finder.join("__init__.py").display()
            ),
        )
        .unwrap();

        let digest_now = || hash_python_venv_site_packages_digest(Some(&venv), Some(&proj), &[]);
        let d1 = digest_now();
        assert!(!d1.uncacheable);

        fs::write(ext_abs.join("mod_abs.py"), "ABS = 2\n").unwrap();
        let d2 = digest_now();
        assert_ne!(d1, d2, "BOM-prefixed absolute .pth path must be tracked");

        fs::write(rel_pkg.join("mod_rel.py"), "REL = 2\n").unwrap();
        let d3 = digest_now();
        assert_ne!(d2, d3, "BOM-prefixed relative .pth path must be tracked");

        fs::write(ext_comment.join("mod_cmt.py"), "CMT = 2\n").unwrap();
        let d4 = digest_now();
        assert_ne!(d3, d4, "BOM-prefixed comment line must not swallow following path");

        fs::write(ext_finder.join("__init__.py"), "FINDER = 2\n").unwrap();
        let d5 = digest_now();
        assert_ne!(d4, d5, "BOM-prefixed static editable finder must resolve");

        // 5. UTF-8 BOM before an arbitrary executable `import ` line must mark uncacheable.
        fs::write(
            sp.join("bom_exec.pth"),
            "\u{FEFF}import sys; sys.path.insert(0, '/tmp/bom_injected')\n",
        )
        .unwrap();
        assert!(
            digest_now().uncacheable,
            "BOM-prefixed arbitrary `import ` .pth line must mark uncacheable"
        );
    }

    #[test]
    fn z_rust_03_hash_python_inputs_tracks_empty_namespace_package_directories() {
        let dir = tempdir().unwrap();
        let proj = dir.path().join("proj");
        let ws = dir.path().join("ws");
        let ext_target = dir.path().join("ext_target");
        let venv = proj.join(".venv");
        let sp = venv.join("lib/python3.12/site-packages");
        let ed_root = dir.path().join("editable_ns");
        for d in [
            proj.join("tests"),
            ws.clone(),
            ext_target.clone(),
            sp.clone(),
            ed_root.clone(),
        ] {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(proj.join("pyproject.toml"), "[project]\nname = \"demo\"\n").unwrap();
        fs::write(proj.join("tests/test_ns.py"), "def test_ns(): pass\n").unwrap();
        fs::write(proj.join("Cargo.toml"), "[package]\nname = \"c\"\n").unwrap();
        fs::write(ext_target.join("test_ext.py"), "def test_e(): pass\n").unwrap();
        fs::write(venv.join("pyvenv.cfg"), "home = /usr/bin\n").unwrap();
        fs::write(sp.join("ed.pth"), format!("{}\n", ed_root.display())).unwrap();

        let hash_now = || {
            hash_python_inputs_with_workspace(
                &proj,
                std::slice::from_ref(&ws),
                "3.12.0",
                ext_target.to_str().unwrap(),
                1000,
                30_000,
                &[],
                DEFAULT_VIRTUAL_CPUS,
                DEFAULT_TIMEZONE,
                DEFAULT_LOCALE,
                &PerturbationConfig::default(),
            )
            .unwrap()
        };

        let h0 = hash_now();
        assert!(!is_uncacheable_inputs_hash(&h0));

        // Empty dirs inside excluded dirs (.venv, .git, Cargo target) and empty __pycache__ itself stay ignored.
        fs::create_dir_all(proj.join(".venv/empty_ignored")).unwrap();
        fs::create_dir_all(proj.join("tests/__pycache__")).unwrap();
        fs::create_dir_all(proj.join(".git/empty_ignored")).unwrap();
        fs::create_dir_all(proj.join("target/debug/empty_ignored")).unwrap();
        fs::write(
            proj.join("target/CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55\n",
        )
        .unwrap();
        assert_eq!(h0, hash_now());

        // Creating and removing an empty namespace package directory in project_root invalidates.
        let proj_ns = proj.join("empty_ns");
        let proj_sub_ns = proj_ns.join("sub_ns");
        fs::create_dir(&proj_ns).unwrap();
        let h1 = hash_now();
        assert_ne!(h0, h1);

        fs::create_dir(&proj_sub_ns).unwrap();
        let h2 = hash_now();
        assert_ne!(h1, h2);

        fs::remove_dir(&proj_sub_ns).unwrap();
        fs::remove_dir(&proj_ns).unwrap();
        assert_eq!(h0, hash_now());

        // Creating and removing an empty namespace package directory in extra_roots invalidates.
        let ws_ns = ws.join("ws_empty_ns");
        fs::create_dir(&ws_ns).unwrap();
        let h_ws = hash_now();
        assert_ne!(h0, h_ws);
        fs::remove_dir(&ws_ns).unwrap();
        assert_eq!(h0, hash_now());

        // Creating and removing an empty namespace package directory in external target dir invalidates.
        let target_ns = ext_target.join("target_empty_ns");
        fs::create_dir(&target_ns).unwrap();
        let h_target = hash_now();
        assert_ne!(h0, h_target);
        fs::remove_dir(&target_ns).unwrap();
        assert_eq!(h0, hash_now());

        // Empty namespace package directories in site-packages & editable targets invalidate venv digest,
        // while empty __pycache__ remains ignored.
        let d0 = hash_python_venv_site_packages_digest(Some(&venv), Some(&proj), &[]);
        fs::create_dir_all(sp.join("__pycache__")).unwrap();
        assert_eq!(
            d0,
            hash_python_venv_site_packages_digest(Some(&venv), Some(&proj), &[])
        );

        let sp_ns = sp.join("sp_empty_ns");
        fs::create_dir(&sp_ns).unwrap();
        let d1 = hash_python_venv_site_packages_digest(Some(&venv), Some(&proj), &[]);
        assert_ne!(d0, d1);
        fs::remove_dir(&sp_ns).unwrap();

        let ed_ns = ed_root.join("ed_empty_ns");
        fs::create_dir(&ed_ns).unwrap();
        let d2 = hash_python_venv_site_packages_digest(Some(&venv), Some(&proj), &[]);
        assert_ne!(d0, d2);
        fs::remove_dir(&ed_ns).unwrap();
        assert_eq!(
            d0,
            hash_python_venv_site_packages_digest(Some(&venv), Some(&proj), &[])
        );
    }

    #[cfg(unix)]
    #[test]
    fn z_rust_04_hash_python_inputs_tracks_executable_mode_bits_on_unix() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let dir = tempdir().unwrap();
        let proj = dir.path().join("proj");
        let ws = dir.path().join("ws");
        let ext = dir.path().join("ext");
        let venv = proj.join(".venv");
        let sp = venv.join("lib/python3.12/site-packages");
        let ed_root = dir.path().join("ed_exec");
        for d in [
            proj.join("tests"),
            proj.join("bin"),
            ws.clone(),
            ext.clone(),
            sp.clone(),
            ed_root.clone(),
        ] {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(proj.join("pyproject.toml"), "[project]\nname = \"demo\"\n").unwrap();
        fs::write(proj.join("tests/test_exec.py"), "def test_x(): pass\n").unwrap();

        let proj_script = proj.join("bin/tool.sh");
        let ws_script = ws.join("ws_tool.sh");
        let ext_script = ext.join("target_script");
        let real_linked_script = dir.path().join("real_linked.sh");
        let proj_linked_script = proj.join("bin/linked.sh");
        let sp_script = sp.join("sp_helper.sh");
        let ed_script = ed_root.join("ed_helper.sh");

        for p in [
            &proj_script,
            &ws_script,
            &ext_script,
            &real_linked_script,
            &sp_script,
            &ed_script,
        ] {
            fs::write(p, "#!/bin/sh\necho ok\n").unwrap();
            fs::set_permissions(p, fs::Permissions::from_mode(0o644)).unwrap();
        }
        symlink(&real_linked_script, &proj_linked_script).unwrap();
        fs::write(venv.join("pyvenv.cfg"), "home = /usr/bin\n").unwrap();
        fs::write(sp.join("ed.pth"), format!("{}\n", ed_root.display())).unwrap();

        let hash_now = || {
            hash_python_inputs_with_workspace(
                &proj,
                std::slice::from_ref(&ws),
                "3.12.0",
                ext_script.to_str().unwrap(),
                1000,
                30_000,
                &[],
                DEFAULT_VIRTUAL_CPUS,
                DEFAULT_TIMEZONE,
                DEFAULT_LOCALE,
                &PerturbationConfig::default(),
            )
            .unwrap()
        };

        let h0 = hash_now();
        assert!(!is_uncacheable_inputs_hash(&h0));

        // Project file 0644 -> 0755 -> 0644.
        fs::set_permissions(&proj_script, fs::Permissions::from_mode(0o755)).unwrap();
        let h1 = hash_now();
        assert_ne!(h0, h1);
        fs::set_permissions(&proj_script, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(h0, hash_now());

        // Non-executable permission bit differences (0644 vs 0640) do not perturb exec bits.
        fs::set_permissions(&proj_script, fs::Permissions::from_mode(0o640)).unwrap();
        assert_eq!(h0, hash_now());
        fs::set_permissions(&proj_script, fs::Permissions::from_mode(0o644)).unwrap();

        // Workspace extra root file 0644 -> 0755.
        fs::set_permissions(&ws_script, fs::Permissions::from_mode(0o755)).unwrap();
        let h2 = hash_now();
        assert_ne!(h0, h2);
        fs::set_permissions(&ws_script, fs::Permissions::from_mode(0o644)).unwrap();

        // External target script 0644 -> 0755.
        fs::set_permissions(&ext_script, fs::Permissions::from_mode(0o755)).unwrap();
        let h3 = hash_now();
        assert_ne!(h0, h3);
        fs::set_permissions(&ext_script, fs::Permissions::from_mode(0o644)).unwrap();

        // Symlinked file target 0644 -> 0755.
        fs::set_permissions(&real_linked_script, fs::Permissions::from_mode(0o755)).unwrap();
        let h4 = hash_now();
        assert_ne!(h0, h4);
        fs::set_permissions(&real_linked_script, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(h0, hash_now());

        // Site-packages & editable files 0644 -> 0755 -> 0644.
        let d0 = hash_python_venv_site_packages_digest(Some(&venv), Some(&proj), &[]);
        fs::set_permissions(&sp_script, fs::Permissions::from_mode(0o755)).unwrap();
        let d1 = hash_python_venv_site_packages_digest(Some(&venv), Some(&proj), &[]);
        assert_ne!(d0, d1);
        fs::set_permissions(&sp_script, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            d0,
            hash_python_venv_site_packages_digest(Some(&venv), Some(&proj), &[])
        );

        fs::set_permissions(&ed_script, fs::Permissions::from_mode(0o755)).unwrap();
        let d2 = hash_python_venv_site_packages_digest(Some(&venv), Some(&proj), &[]);
        assert_ne!(d0, d2);
    }

    #[test]
    fn aa_rust_01_should_skip_python_target_dir_requires_markers_and_no_nested_python() {
        let dir = tempdir().unwrap();

        // 1. Mixed Rust+Python repo with `Cargo.toml` sibling but nested Python files under
        //    `target/subpkg/mod.py` (no `CACHEDIR.TAG`) must NOT be skipped.
        let mixed_proj = dir.path().join("mixed_proj");
        fs::create_dir_all(mixed_proj.join("target/subpkg/nested")).unwrap();
        fs::create_dir_all(mixed_proj.join("tests")).unwrap();
        fs::write(mixed_proj.join("Cargo.toml"), "[package]\nname = \"m\"\n").unwrap();
        fs::write(mixed_proj.join("pyproject.toml"), "[project]\nname = \"m\"\n").unwrap();
        fs::write(mixed_proj.join("target/subpkg/nested/helper.py"), "VAL = 1\n").unwrap();
        fs::write(mixed_proj.join("tests/test_m.py"), "def test_m(): pass\n").unwrap();
        assert!(!should_skip_python_target_dir(&mixed_proj.join("target")));

        let hash_mixed = || {
            hash_python_inputs(
                &mixed_proj,
                "3.12.0",
                "tests/test_m.py",
                1000,
                30_000,
                &[],
            )
            .unwrap()
        };
        let hm1 = hash_mixed();
        fs::write(mixed_proj.join("target/subpkg/nested/helper.py"), "VAL = 2\n").unwrap();
        let hm2 = hash_mixed();
        assert_ne!(
            hm1, hm2,
            "mutating Python source in nested `target/subpkg/nested/helper.py` must invalidate hash"
        );

        // 2. Even if `target/debug` exists without `CACHEDIR.TAG`, nested `.py` or `.pyc` prevents skipping.
        let debug_with_py = dir.path().join("debug_with_py");
        fs::create_dir_all(debug_with_py.join("target/debug")).unwrap();
        fs::create_dir_all(debug_with_py.join("target/pkg")).unwrap();
        fs::write(debug_with_py.join("Cargo.toml"), "[package]\nname = \"d\"\n").unwrap();
        fs::write(debug_with_py.join("target/pkg/compiled.pyc"), b"PYC").unwrap();
        assert!(!should_skip_python_target_dir(&debug_with_py.join("target")));

        // 3. Cargo `target/` with Cargo build markers (`debug`/`release`/`.rustc_info.json`/`.cargo-lock`)
        //    and NO Python files is skipped even without `CACHEDIR.TAG`.
        let cargo_markers = dir.path().join("cargo_markers");
        fs::create_dir_all(cargo_markers.join("target/debug/deps")).unwrap();
        fs::write(cargo_markers.join("target/.cargo-lock"), "").unwrap();
        fs::write(cargo_markers.join("target/debug/deps/libfoo.rlib"), b"ELF").unwrap();
        assert!(should_skip_python_target_dir(&cargo_markers.join("target")));

        let rustc_only = dir.path().join("rustc_only");
        fs::create_dir_all(rustc_only.join("target")).unwrap();
        fs::write(rustc_only.join("target/.rustc_info.json"), "{}").unwrap();
        assert!(should_skip_python_target_dir(&rustc_only.join("target")));

        // 4. Empty `target/` beside `Cargo.toml` without `CACHEDIR.TAG` or Cargo build markers is NOT skipped.
        let unbuilt = dir.path().join("unbuilt");
        fs::create_dir_all(unbuilt.join("target/ns_pkg")).unwrap();
        fs::write(unbuilt.join("Cargo.toml"), "[package]\nname = \"u\"\n").unwrap();
        assert!(!should_skip_python_target_dir(&unbuilt.join("target")));
    }

    #[test]
    fn aa_rust_02_hash_python_inputs_invalidates_when_active_pycache_bytecode_removed_or_changed() {
        let dir = tempdir().unwrap();
        let proj = dir.path().join("proj");
        let pkg = proj.join("pkg");
        let pycache = pkg.join("__pycache__");
        fs::create_dir_all(&pycache).unwrap();

        let helper_py = pkg.join("helper.py");
        fs::write(&helper_py, "def value():\n    return 1\n").unwrap();
        let meta = fs::metadata(&helper_py).unwrap();
        let (mtime_u32, size_u32) = py_source_mtime_and_size_u32(&meta);

        // Craft a timestamp-valid PEP 552 `.pyc` header whose bytecode payload differs from `helper.py`.
        let make_pyc = |payload: &[u8]| {
            let mut bytes = Vec::with_capacity(16 + payload.len());
            bytes.extend_from_slice(&[0xcb, 0x0d, 0x0d, 0x0a]); // Python 3.12 magic ending in \r\n
            bytes.extend_from_slice(&0u32.to_le_bytes()); // flags = 0 (timestamp-based)
            bytes.extend_from_slice(&mtime_u32.to_le_bytes());
            bytes.extend_from_slice(&size_u32.to_le_bytes());
            bytes.extend_from_slice(payload);
            bytes
        };

        let pyc_path = pycache.join("helper.cpython-312.pyc");
        fs::write(&pyc_path, make_pyc(b"BYTECODE-RETURN-999")).unwrap();

        let hash_now = || {
            hash_python_inputs(
                &proj,
                "3.12.0",
                "pkg/helper.py",
                1000,
                30_000,
                &[],
            )
            .unwrap()
        };

        let h_with_pyc = hash_now();
        assert!(!is_uncacheable_inputs_hash(&h_with_pyc));

        // Mutating active bytecode inside __pycache__ invalidates inputs_hash.
        fs::write(&pyc_path, make_pyc(b"BYTECODE-RETURN-777")).unwrap();
        let h_mutated_pyc = hash_now();
        assert_ne!(h_with_pyc, h_mutated_pyc);

        // Removing __pycache__ invalidates inputs_hash (AA-RUST-02).
        fs::remove_dir_all(&pycache).unwrap();
        let h_without_pyc = hash_now();
        assert_ne!(h_mutated_pyc, h_without_pyc);
        assert_ne!(h_with_pyc, h_without_pyc);

        // Hash-based PEP 552 `.pyc` inside __pycache__ is also tracked and invalidates on removal.
        fs::create_dir_all(&pycache).unwrap();
        let mut hash_pyc = Vec::new();
        hash_pyc.extend_from_slice(&[0xcb, 0x0d, 0x0d, 0x0a]);
        hash_pyc.extend_from_slice(&1u32.to_le_bytes()); // flags = 1 (unchecked hash-based)
        hash_pyc.extend_from_slice(&[0x11; 8]);
        hash_pyc.extend_from_slice(b"HASH-BYTECODE");
        fs::write(&pyc_path, hash_pyc).unwrap();
        let h_hash_pyc = hash_now();
        assert_ne!(h_without_pyc, h_hash_pyc);

        fs::remove_dir_all(&pycache).unwrap();
        assert_eq!(h_without_pyc, hash_now());
    }

    #[test]
    fn aa_rust_03_hash_jvm_inputs_tracks_empty_classpath_resource_directories() {
        let dir = tempdir().unwrap();
        let agent = dir.path().join("rewind-agent.jar");
        let classes = dir.path().join("classes");
        let empty_res = classes.join("required");
        let nested_res = empty_res.join("nested");
        fs::create_dir_all(&classes).unwrap();
        fs::write(&agent, b"PK\x03\x04agent").unwrap();
        fs::write(classes.join("Main.class"), b"\xCA\xFE\xBA\xBE").unwrap();

        let hash_now = |cp: &[PathBuf]| {
            hash_jvm_inputs_with_config(
                &agent,
                cp,
                "21.0.5",
                "MainTest#t",
                1000,
                30_000,
                &[],
                DEFAULT_VIRTUAL_CPUS,
                DEFAULT_TIMEZONE,
                DEFAULT_LOCALE,
                &PerturbationConfig::default(),
            )
            .unwrap()
        };

        let h0 = hash_now(std::slice::from_ref(&classes));
        assert!(!is_uncacheable_inputs_hash(&h0));

        // Creating an empty resource directory on classpath invalidates inputs_hash.
        fs::create_dir(&empty_res).unwrap();
        let h1 = hash_now(std::slice::from_ref(&classes));
        assert_ne!(h0, h1);

        // Creating a nested empty resource directory invalidates further.
        fs::create_dir(&nested_res).unwrap();
        let h2 = hash_now(std::slice::from_ref(&classes));
        assert_ne!(h1, h2);

        // Removing the resource directories restores the original hash.
        fs::remove_dir(&nested_res).unwrap();
        fs::remove_dir(&empty_res).unwrap();
        assert_eq!(h0, hash_now(std::slice::from_ref(&classes)));

        // Symlinked classpath root directory also tracks empty resource subdirectories.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let linked_classes = dir.path().join("linked_classes");
            symlink(&classes, &linked_classes).unwrap();
            let hl0 = hash_now(std::slice::from_ref(&linked_classes));
            fs::create_dir(&empty_res).unwrap();
            let hl1 = hash_now(std::slice::from_ref(&linked_classes));
            assert_ne!(hl0, hl1);
            fs::remove_dir(&empty_res).unwrap();
            assert_eq!(hl0, hash_now(std::slice::from_ref(&linked_classes)));
        }
    }

    #[cfg(unix)]
    #[test]
    fn aa_rust_04_hash_jvm_inputs_tracks_classpath_executable_mode_bits_on_unix() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let agent = dir.path().join("rewind-agent.jar");
        let classes = dir.path().join("classes");
        let helper = classes.join("helper");
        let standalone = dir.path().join("tool.jar");
        fs::create_dir_all(&classes).unwrap();
        fs::write(&agent, b"PK\x03\x04agent").unwrap();
        fs::write(classes.join("Main.class"), b"\xCA\xFE\xBA\xBE").unwrap();
        fs::write(&helper, "#!/bin/sh\necho ok\n").unwrap();
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(&standalone, b"PK\x03\x04jar").unwrap();
        fs::set_permissions(&standalone, fs::Permissions::from_mode(0o644)).unwrap();

        let cp = vec![classes.clone(), standalone.clone()];
        let hash_now = || {
            hash_jvm_inputs_with_config(
                &agent,
                &cp,
                "21.0.5",
                "MainTest#t",
                1000,
                30_000,
                &[],
                DEFAULT_VIRTUAL_CPUS,
                DEFAULT_TIMEZONE,
                DEFAULT_LOCALE,
                &PerturbationConfig::default(),
            )
            .unwrap()
        };

        let h0 = hash_now();
        assert!(!is_uncacheable_inputs_hash(&h0));

        // `chmod -x classes/helper` invalidates JVM inputs_hash.
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o644)).unwrap();
        let h1 = hash_now();
        assert_ne!(h0, h1);

        // Restoring executable bits restores the hash.
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(h0, hash_now());

        // Non-executable permission changes (0755 -> 0711, or 0644 -> 0640) do not perturb exec bits.
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o711)).unwrap();
        assert_eq!(h0, hash_now());
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o755)).unwrap();

        fs::set_permissions(&standalone, fs::Permissions::from_mode(0o640)).unwrap();
        assert_eq!(h0, hash_now());
        fs::set_permissions(&standalone, fs::Permissions::from_mode(0o644)).unwrap();

        // Direct classpath file executable bit changes also invalidate.
        fs::set_permissions(&standalone, fs::Permissions::from_mode(0o755)).unwrap();
        let h2 = hash_now();
        assert_ne!(h0, h2);
    }

    #[test]
    fn ab_rust_01_target_bounded_scan_treats_budget_exhaustion_as_inconclusive() {
        let dir = tempdir().unwrap();

        // 1. Entry budget exhaustion (> MAX_TARGET_PY_SCAN_ENTRIES) retains `target/` in hash walk.
        let entry_proj = dir.path().join("entry_budget");
        let deps_dir = entry_proj.join("target/debug/deps");
        let hidden_pkg = entry_proj.join("target/zzz_pkg");
        fs::create_dir_all(&deps_dir).unwrap();
        fs::create_dir_all(&hidden_pkg).unwrap();
        fs::create_dir_all(entry_proj.join("tests")).unwrap();
        fs::write(entry_proj.join("Cargo.toml"), "[package]\nname = \"e\"\n").unwrap();
        fs::write(entry_proj.join("pyproject.toml"), "[project]\nname = \"e\"\n").unwrap();
        fs::write(entry_proj.join("tests/test_e.py"), "def test_e(): pass\n").unwrap();
        for i in 0..=MAX_TARGET_PY_SCAN_ENTRIES {
            fs::write(deps_dir.join(format!("obj_{i:05}.o")), b"O").unwrap();
        }
        let hidden_py = hidden_pkg.join("hidden.py");
        fs::write(&hidden_py, "VAL = 1\n").unwrap();

        assert!(
            !should_skip_python_target_dir(&entry_proj.join("target")),
            "exhausting entry budget must treat target scan as inconclusive and retain directory"
        );
        let h1 = hash_python_inputs(&entry_proj, "3.12.0", "tests/test_e.py", 1000, 30_000, &[])
            .unwrap();
        fs::write(&hidden_py, "VAL = 2\n").unwrap();
        let h2 = hash_python_inputs(&entry_proj, "3.12.0", "tests/test_e.py", 1000, 30_000, &[])
            .unwrap();
        assert_ne!(h1, h2);

        // 2. Depth budget exhaustion (>= MAX_TARGET_PY_SCAN_DEPTH) retains `target/` in hash walk.
        let depth_proj = dir.path().join("depth_budget");
        let mut cur = depth_proj.join("target/debug");
        fs::create_dir_all(&cur).unwrap();
        for lvl in 2..=MAX_TARGET_PY_SCAN_DEPTH + 1 {
            cur = cur.join(format!("d{lvl}"));
        }
        fs::create_dir_all(&cur).unwrap();
        fs::create_dir_all(depth_proj.join("tests")).unwrap();
        fs::write(depth_proj.join("Cargo.toml"), "[package]\nname = \"d\"\n").unwrap();
        fs::write(depth_proj.join("pyproject.toml"), "[project]\nname = \"d\"\n").unwrap();
        fs::write(depth_proj.join("tests/test_d.py"), "def test_d(): pass\n").unwrap();
        let deep_py = cur.join("deep.py");
        fs::write(&deep_py, "DEEP = 1\n").unwrap();

        assert!(
            !should_skip_python_target_dir(&depth_proj.join("target")),
            "exhausting depth budget must treat target scan as inconclusive and retain directory"
        );
        let d1 = hash_python_inputs(&depth_proj, "3.12.0", "tests/test_d.py", 1000, 30_000, &[])
            .unwrap();
        fs::write(&deep_py, "DEEP = 2\n").unwrap();
        let d2 = hash_python_inputs(&depth_proj, "3.12.0", "tests/test_d.py", 1000, 30_000, &[])
            .unwrap();
        assert_ne!(d1, d2);
    }

    #[test]
    fn ab_rust_02_cachedir_tag_target_checks_nested_python_files() {
        let dir = tempdir().unwrap();

        // `target/CACHEDIR.TAG` with nested `.py` or `.pyc` must NOT be skipped.
        let nested_py = dir.path().join("cachedir_with_nested_py");
        fs::create_dir_all(nested_py.join("target/subpkg")).unwrap();
        fs::create_dir_all(nested_py.join("tests")).unwrap();
        fs::write(nested_py.join("pyproject.toml"), "[project]\nname = \"p\"\n").unwrap();
        fs::write(
            nested_py.join("target/CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55\n",
        )
        .unwrap();
        let mod_py = nested_py.join("target/subpkg/mod.py");
        fs::write(&mod_py, "X = 1\n").unwrap();
        fs::write(nested_py.join("tests/test_t.py"), "def test_t(): pass\n").unwrap();

        assert!(!should_skip_python_target_dir(&nested_py.join("target")));
        let h1 = hash_python_inputs(&nested_py, "3.12.0", "tests/test_t.py", 1000, 30_000, &[])
            .unwrap();
        fs::write(&mod_py, "X = 2\n").unwrap();
        let h2 = hash_python_inputs(&nested_py, "3.12.0", "tests/test_t.py", 1000, 30_000, &[])
            .unwrap();
        assert_ne!(h1, h2);

        let nested_pyc = dir.path().join("cachedir_with_nested_pyc");
        fs::create_dir_all(nested_pyc.join("target/debug/pkg")).unwrap();
        fs::write(
            nested_pyc.join("target/CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55\n",
        )
        .unwrap();
        fs::write(nested_pyc.join("target/debug/pkg/compiled.pyc"), b"PYC").unwrap();
        assert!(!should_skip_python_target_dir(&nested_pyc.join("target")));

        // `target/CACHEDIR.TAG` without Python files in immediate or nested dirs IS skipped.
        let pure_rust = dir.path().join("cachedir_no_py");
        fs::create_dir_all(pure_rust.join("target/debug/deps")).unwrap();
        fs::write(
            pure_rust.join("target/CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55\n",
        )
        .unwrap();
        fs::write(pure_rust.join("target/debug/deps/libfoo.rlib"), b"ELF").unwrap();
        assert!(should_skip_python_target_dir(&pure_rust.join("target")));
    }

    #[test]
    fn ab_rust_03_pycache_excludes_only_disposable_bytecode_and_tracks_py_and_subdirs() {
        let dir = tempdir().unwrap();
        let proj = dir.path().join("proj");
        let venv = proj.join(".venv");
        let sp = venv.join("lib/python3.12/site-packages");
        let ed_root = dir.path().join("ed_root");
        for d in [
            proj.join("pkg/__pycache__/subpkg"),
            sp.join("vpkg/__pycache__/vsub"),
            ed_root.join("epkg/__pycache__/esub"),
        ] {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(proj.join("pyproject.toml"), "[project]\nname = \"demo\"\n").unwrap();
        fs::write(venv.join("pyvenv.cfg"), "home = /usr/bin\n").unwrap();
        fs::write(sp.join("ed.pth"), format!("{}\n", ed_root.display())).unwrap();

        let proj_py = proj.join("pkg/__pycache__/source_mod.py");
        let proj_sub_py = proj.join("pkg/__pycache__/subpkg/mod.py");
        let proj_pyc = proj.join("pkg/__pycache__/stale.cpython-312.pyc");
        let proj_pyo = proj.join("pkg/__pycache__/stale.cpython-312.pyo");
        fs::write(&proj_py, "A = 1\n").unwrap();
        fs::write(&proj_sub_py, "B = 1\n").unwrap();
        fs::write(&proj_pyc, b"PYC-1").unwrap();
        fs::write(&proj_pyo, b"PYO-1").unwrap();

        let sp_py = sp.join("vpkg/__pycache__/vmod.py");
        let sp_sub_py = sp.join("vpkg/__pycache__/vsub/mod.py");
        let sp_pyc = sp.join("vpkg/__pycache__/stale.cpython-312.pyc");
        let sp_pyo = sp.join("vpkg/__pycache__/stale.cpython-312.pyo");
        fs::write(&sp_py, "VA = 1\n").unwrap();
        fs::write(&sp_sub_py, "VB = 1\n").unwrap();
        fs::write(&sp_pyc, b"VPYC-1").unwrap();
        fs::write(&sp_pyo, b"VPYO-1").unwrap();

        let ed_py = ed_root.join("epkg/__pycache__/emod.py");
        let ed_sub_py = ed_root.join("epkg/__pycache__/esub/mod.py");
        let ed_pyc = ed_root.join("epkg/__pycache__/stale.cpython-312.pyc");
        let ed_pyo = ed_root.join("epkg/__pycache__/stale.cpython-312.pyo");
        fs::write(&ed_py, "EA = 1\n").unwrap();
        fs::write(&ed_sub_py, "EB = 1\n").unwrap();
        fs::write(&ed_pyc, b"EPYC-1").unwrap();
        fs::write(&ed_pyo, b"EPYO-1").unwrap();

        let hash_now = || {
            hash_python_inputs(&proj, "3.12.0", "pkg/__pycache__/source_mod.py", 1000, 30_000, &[])
                .unwrap()
        };
        let venv_now = || hash_python_venv_site_packages_digest(Some(&venv), Some(&proj), &[]);

        let h0 = hash_now();
        let d0 = venv_now();

        // Disposable `.pyc`/`.pyo` inside `__pycache__/` stay ignored.
        fs::write(&proj_pyc, b"PYC-2").unwrap();
        fs::write(&proj_pyo, b"PYO-2").unwrap();
        assert_eq!(h0, hash_now());

        fs::write(&sp_pyc, b"VPYC-2").unwrap();
        fs::write(&sp_pyo, b"VPYO-2").unwrap();
        fs::write(&ed_pyc, b"EPYC-2").unwrap();
        fs::write(&ed_pyo, b"EPYO-2").unwrap();
        assert_eq!(d0, venv_now());

        // Ordinary `.py` directly inside `__pycache__/` and `.py` inside `__pycache__/subdir/` invalidate.
        fs::write(&proj_py, "A = 2\n").unwrap();
        let h1 = hash_now();
        assert_ne!(h0, h1);

        fs::write(&proj_sub_py, "B = 2\n").unwrap();
        let h2 = hash_now();
        assert_ne!(h1, h2);

        // Empty importable namespace subdir under `__pycache__/` also invalidates.
        let empty_sub = proj.join("pkg/__pycache__/empty_ns");
        fs::create_dir(&empty_sub).unwrap();
        let h3 = hash_now();
        assert_ne!(h2, h3);

        // Same for venv site-packages and editable targets.
        fs::write(&sp_py, "VA = 2\n").unwrap();
        let d1 = venv_now();
        assert_ne!(d0, d1);

        fs::write(&sp_sub_py, "VB = 2\n").unwrap();
        let d2 = venv_now();
        assert_ne!(d1, d2);

        let sp_empty_sub = sp.join("vpkg/__pycache__/empty_ns");
        fs::create_dir(&sp_empty_sub).unwrap();
        let d3 = venv_now();
        assert_ne!(d2, d3);

        fs::write(&ed_py, "EA = 2\n").unwrap();
        let d4 = venv_now();
        assert_ne!(d3, d4);

        fs::write(&ed_sub_py, "EB = 2\n").unwrap();
        let d5 = venv_now();
        assert_ne!(d4, d5);
    }

    #[cfg(unix)]
    #[test]
    fn ab_rust_04_lossless_path_encoding_distinguishes_non_utf8_bytes() {
        use std::collections::HashSet;
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let proj = dir.path().join("proj");
        fs::create_dir_all(proj.join("tests")).unwrap();
        fs::write(proj.join("pyproject.toml"), "[project]\nname = \"demo\"\n").unwrap();
        fs::write(proj.join("tests/test_a.py"), "def test_a(): pass\n").unwrap();

        let p_ff = proj.join(OsStr::from_bytes(b"data-\xff"));
        let p_fe = proj.join(OsStr::from_bytes(b"data-\xfe"));
        let p_pct = proj.join("data-%ff");

        // 1. Path encoding helpers always preserve raw platform bytes losslessly on all Unix OSes
        //    (including macOS APFS, which rejects creating raw non-UTF-8 filenames via EILSEQ).
        let r_ff = to_posix_relative(&proj, &p_ff);
        let r_fe = to_posix_relative(&proj, &p_fe);
        let r_pct = to_posix_relative(&proj, &p_pct);
        assert_eq!(HashSet::from([&r_ff, &r_fe, &r_pct]).len(), 3);
        assert_ne!(encode_path_lossless(&p_ff), encode_path_lossless(&p_fe));
        assert_ne!(encode_path_lossless(&p_ff), encode_path_lossless(&p_pct));

        // 2. End-to-end Python manifest hashing with distinct non-UTF-8 relative keys.
        let real_a = proj.join("a.txt");
        let real_b = proj.join("b.txt");
        fs::write(&real_a, b"ONE").unwrap();
        fs::write(&real_b, b"TWO").unwrap();
        let hashed_1 = hash_python_manifest_files(vec![
            (r_ff.clone(), real_a.clone()),
            (r_fe.clone(), real_b.clone()),
        ])
        .unwrap();
        let hashed_2 = hash_python_manifest_files(vec![
            (r_ff.clone(), real_b.clone()),
            (r_fe.clone(), real_a.clone()),
        ])
        .unwrap();
        assert_ne!(hashed_1, hashed_2);

        // 3. On filesystems that allow raw non-UTF-8 filenames (e.g., Linux ext4/tmpfs),
        //    exercise full tree walks for Python inputs, symlinks, JVM resources, and venv digest.
        if fs::write(&p_ff, b"ONE").is_ok() && fs::write(&p_fe, b"TWO").is_ok() {
            fs::write(&p_pct, b"THREE").unwrap();
            let hash_py = || {
                hash_python_inputs(&proj, "3.12.0", "tests/test_a.py", 1000, 30_000, &[]).unwrap()
            };
            let h_init = hash_py();
            fs::write(&p_ff, b"TWO").unwrap();
            fs::write(&p_fe, b"ONE").unwrap();
            let h_swapped = hash_py();
            assert_ne!(h_init, h_swapped);

            fs::write(&p_ff, b"THREE").unwrap();
            fs::write(&p_pct, b"TWO").unwrap();
            let h_pct_swapped = hash_py();
            assert_ne!(h_swapped, h_pct_swapped);
        }

        let link_dir = dir.path().join("link_proj");
        fs::create_dir_all(&link_dir).unwrap();
        let link_path = link_dir.join("sym");
        if symlink(OsStr::from_bytes(b"target-\xff"), &link_path).is_ok() {
            let h_sym_ff = hash_python_inputs(&link_dir, "3.12.0", ".", 1000, 30_000, &[]).unwrap();
            fs::remove_file(&link_path).unwrap();
            symlink(OsStr::from_bytes(b"target-\xfe"), &link_path).unwrap();
            let h_sym_fe = hash_python_inputs(&link_dir, "3.12.0", ".", 1000, 30_000, &[]).unwrap();
            assert_ne!(h_sym_ff, h_sym_fe);
        }

        // 4. End-to-end JVM classpath hashing distinguishes non-UTF-8 raw path bytes even on macOS.
        let agent = dir.path().join("agent.jar");
        fs::write(&agent, b"PK\x03\x04agent").unwrap();
        let hash_jvm = |cp: &[PathBuf]| {
            hash_jvm_inputs_with_config(
                &agent,
                cp,
                "21.0.5",
                "MainTest#t",
                1000,
                30_000,
                &[],
                DEFAULT_VIRTUAL_CPUS,
                DEFAULT_TIMEZONE,
                DEFAULT_LOCALE,
                &PerturbationConfig::default(),
            )
            .unwrap()
        };

        let missing_ff = dir.path().join(OsStr::from_bytes(b"missing-\xff.jar"));
        let missing_fe = dir.path().join(OsStr::from_bytes(b"missing-\xfe.jar"));
        let missing_pct = dir.path().join("missing-%ff.jar");
        let hj_ff = hash_jvm(&[missing_ff]);
        let hj_fe = hash_jvm(&[missing_fe]);
        let hj_pct = hash_jvm(&[missing_pct]);
        assert_ne!(hj_ff, hj_fe);
        assert_ne!(hj_ff, hj_pct);

        let wild_ff = dir.path().join(OsStr::from_bytes(b"wild-\xff")).join("*");
        let wild_fe = dir.path().join(OsStr::from_bytes(b"wild-\xfe")).join("*");
        assert_ne!(hash_jvm(&[wild_ff]), hash_jvm(&[wild_fe]));

        let classes = dir.path().join("classes");
        fs::create_dir_all(&classes).unwrap();
        let res_ff = classes.join(OsStr::from_bytes(b"res-\xff.txt"));
        let res_fe = classes.join(OsStr::from_bytes(b"res-\xfe.txt"));
        if fs::write(&res_ff, b"A").is_ok() && fs::write(&res_fe, b"B").is_ok() {
            let hj1 = hash_jvm(std::slice::from_ref(&classes));
            fs::write(&res_ff, b"B").unwrap();
            fs::write(&res_fe, b"A").unwrap();
            let hj2 = hash_jvm(std::slice::from_ref(&classes));
            assert_ne!(hj1, hj2);
        }

        // 5. Venv site-packages digest distinguishes non-UTF-8 paths on filesystems allowing raw bytes.
        let venv = dir.path().join("venv_raw");
        let sp = venv.join("lib/python3.12/site-packages");
        fs::create_dir_all(&sp).unwrap();
        fs::write(venv.join("pyvenv.cfg"), "home = /usr/bin\n").unwrap();
        let sp_ff = sp.join(OsStr::from_bytes(b"mod-\xff.py"));
        let sp_fe = sp.join(OsStr::from_bytes(b"mod-\xfe.py"));
        if fs::write(&sp_ff, b"X = 1\n").is_ok() && fs::write(&sp_fe, b"X = 2\n").is_ok() {
            let vd1 = hash_python_venv_site_packages_digest(Some(&venv), None, &[]);
            fs::write(&sp_ff, b"X = 2\n").unwrap();
            fs::write(&sp_fe, b"X = 1\n").unwrap();
            let vd2 = hash_python_venv_site_packages_digest(Some(&venv), None, &[]);
            assert_ne!(vd1, vd2);
        }
    }

    #[test]
    fn ac_rust_05_target_scan_includes_native_python_extensions() {
        let dir = tempdir().unwrap();

        for ext in ["so", "pyd", "dylib", "dll", "SO", "Dylib"] {
            let case_dir = dir.path().join(format!("native_{ext}"));
            let target_dir = case_dir.join("target");
            fs::create_dir_all(target_dir.join("debug/pkg")).unwrap();
            fs::create_dir_all(case_dir.join("tests")).unwrap();
            fs::write(case_dir.join("Cargo.toml"), "[package]\nname = \"n\"\n").unwrap();
            fs::write(case_dir.join("pyproject.toml"), "[project]\nname = \"n\"\n").unwrap();
            fs::write(
                target_dir.join("CACHEDIR.TAG"),
                "Signature: 8a477f597d28d172789f06886806bc55\n",
            )
            .unwrap();
            fs::write(case_dir.join("tests/test_n.py"), "def test_n(): pass\n").unwrap();
            let native_file = target_dir.join(format!("debug/pkg/_native.{ext}"));
            fs::write(&native_file, b"BIN-1").unwrap();

            assert!(
                !should_skip_python_target_dir(&target_dir),
                "target/ containing native extension .{ext} must NOT be skipped"
            );
            let h1 = hash_python_inputs(&case_dir, "3.12.0", "tests/test_n.py", 1000, 30_000, &[])
                .unwrap();
            fs::write(&native_file, b"BIN-2").unwrap();
            let h2 = hash_python_inputs(&case_dir, "3.12.0", "tests/test_n.py", 1000, 30_000, &[])
                .unwrap();
            assert_ne!(
                h1, h2,
                "mutating native extension .{ext} inside target/ must invalidate inputsHash"
            );
        }

        // Immediate native extension directly under `target/` also prevents skipping.
        let top_dir = dir.path().join("native_top");
        fs::create_dir_all(top_dir.join("target")).unwrap();
        fs::write(
            top_dir.join("target/CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55\n",
        )
        .unwrap();
        fs::write(top_dir.join("target/_mod.so"), b"SO").unwrap();
        assert!(!should_skip_python_target_dir(&top_dir.join("target")));
    }

    #[test]
    fn ac_rust_06_07_08_collect_pythonpath_tree_tracks_empty_dirs_and_lossless_paths() {
        let dir = tempdir().unwrap();
        let ext = dir.path().join("ext");
        fs::create_dir_all(ext.join("ns_pkg")).unwrap();
        fs::create_dir_all(ext.join("pkg/__pycache__")).unwrap();
        fs::write(ext.join("pkg/__init__.py"), "X = 1\n").unwrap();
        fs::write(ext.join("pkg/__pycache__/ignored.cpython-312.pyc"), b"PYC").unwrap();

        let w1 = collect_pythonpath_tree(&ext, MAX_PYTHON_PROJECT_DATA_FILES, MAX_PYTHON_PROJECT_DATA_BYTES);
        assert!(!w1.uncacheable);
        assert!(w1.dirs.contains(&"ns_pkg".to_string()));
        assert!(!w1.dirs.iter().any(|d| d.ends_with("__pycache__")));

        // Empty namespace subdir inside `__pycache__` is tracked.
        fs::create_dir_all(ext.join("pkg/__pycache__/empty_ns")).unwrap();
        let w2 = collect_pythonpath_tree(&ext, MAX_PYTHON_PROJECT_DATA_FILES, MAX_PYTHON_PROJECT_DATA_BYTES);
        assert!(w2.dirs.contains(&"pkg/__pycache__/empty_ns".to_string()));

        // `rewindpy` inside external PYTHONPATH tree is skipped (tracked by rewindpy_sources_digest).
        fs::create_dir_all(ext.join("rewindpy")).unwrap();
        fs::write(ext.join("rewindpy/__init__.py"), "R = 1\n").unwrap();
        let w3 = collect_pythonpath_tree(&ext, MAX_PYTHON_PROJECT_DATA_FILES, MAX_PYTHON_PROJECT_DATA_BYTES);
        assert!(!w3.dirs.iter().any(|d| d == "rewindpy"));
        assert!(!w3.files.iter().any(|(rel, _)| rel.starts_with("rewindpy/")));

        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let raw_dir = ext.join(OsStr::from_bytes(b"ns_\xff"));
            if fs::create_dir_all(&raw_dir).is_ok() {
                let w_raw = collect_pythonpath_tree(
                    &ext,
                    MAX_PYTHON_PROJECT_DATA_FILES,
                    MAX_PYTHON_PROJECT_DATA_BYTES,
                );
                assert!(w_raw.dirs.contains(&"ns_%ff".to_string()));
            }
        }
    }

    #[test]
    fn ad_rust_04_collect_pythonpath_tree_keeps_nested_rewindpy_and_regular_files() {
        let dir = tempdir().unwrap();
        let ext = dir.path().join("ext");
        fs::create_dir_all(ext.join("rewindpy")).unwrap();
        fs::write(ext.join("rewindpy/__init__.py"), "TOP = 1\n").unwrap();
        fs::create_dir_all(ext.join("vendor/rewindpy/sub")).unwrap();
        fs::write(ext.join("vendor/rewindpy/__init__.py"), "NESTED = 1\n").unwrap();
        fs::write(ext.join("vendor/rewindpy/sub/mod.py"), "SUB = 1\n").unwrap();
        fs::create_dir_all(ext.join("bin")).unwrap();
        fs::write(ext.join("bin/rewindpy"), "data\n").unwrap();

        // Default `collect_pythonpath_tree` skips only top-level `ext/rewindpy`, keeping
        // nested `vendor/rewindpy/` and regular files named `rewindpy`.
        let walked_skip_top =
            collect_pythonpath_tree(&ext, MAX_PYTHON_PROJECT_DATA_FILES, MAX_PYTHON_PROJECT_DATA_BYTES);
        assert!(!walked_skip_top.dirs.iter().any(|d| d == "rewindpy"));
        assert!(!walked_skip_top
            .files
            .iter()
            .any(|(rel, _)| rel.starts_with("rewindpy/")));
        assert!(walked_skip_top
            .dirs
            .iter()
            .any(|d| d == "vendor/rewindpy"));
        assert!(walked_skip_top
            .files
            .iter()
            .any(|(rel, _)| rel == "vendor/rewindpy/__init__.py"));
        assert!(walked_skip_top
            .files
            .iter()
            .any(|(rel, _)| rel == "vendor/rewindpy/sub/mod.py"));
        assert!(walked_skip_top
            .files
            .iter()
            .any(|(rel, _)| rel == "bin/rewindpy"));

        // With `skip_top_rewindpy = false` (e.g. ambient PYTHONPATH root not tracked by
        // `rewindpy_sources_digest`), top-level `ext/rewindpy/` is also collected.
        let walked_all = collect_pythonpath_tree_with_skip_top_rewindpy(
            &ext,
            false,
            MAX_PYTHON_PROJECT_DATA_FILES,
            MAX_PYTHON_PROJECT_DATA_BYTES,
        );
        assert!(walked_all.dirs.iter().any(|d| d == "rewindpy"));
        assert!(walked_all
            .files
            .iter()
            .any(|(rel, _)| rel == "rewindpy/__init__.py"));
        assert!(walked_all
            .files
            .iter()
            .any(|(rel, _)| rel == "vendor/rewindpy/__init__.py"));
    }

    #[test]
    fn af_rust_04_hash_python_inputs_tracks_external_script_parent_and_propagates_uncacheable() {
        let dir = tempdir().unwrap();
        let proj = dir.path().join("proj");
        let ext_script_dir = dir.path().join("ext_scripts");
        let ext_pkg = ext_script_dir.join("helpers");
        fs::create_dir_all(proj.join("tests")).unwrap();
        fs::create_dir_all(&ext_pkg).unwrap();
        fs::write(proj.join("pyproject.toml"), "[project]\nname = \"demo\"\n").unwrap();
        fs::write(proj.join("tests/test_ok.py"), "def test_ok(): pass\n").unwrap();

        let script = ext_script_dir.join("run_job.py");
        let sibling_mod = ext_script_dir.join("sibling_mod.py");
        let nested_mod = ext_pkg.join("__init__.py");
        let data_file = ext_pkg.join("cfg.json");
        fs::write(&script, "import sibling_mod\n").unwrap();
        fs::write(&sibling_mod, "VAL = 1\n").unwrap();
        fs::write(&nested_mod, "PKG = 1\n").unwrap();
        fs::write(&data_file, "{\"mode\":1}\n").unwrap();

        let cfg = PerturbationConfig::default();
        let hash_script = |t: &str, args: &[String], max_files: usize, max_bytes: u64| {
            hash_python_inputs_with_workspace_and_data_cap(
                &proj,
                &[],
                "3.12.0",
                t,
                1000,
                30_000,
                args,
                DEFAULT_VIRTUAL_CPUS,
                DEFAULT_TIMEZONE,
                DEFAULT_LOCALE,
                &cfg,
                max_files,
                max_bytes,
            )
            .unwrap()
        };

        let script_args = vec!["script".to_string(), "shared_op".to_string()];
        let h0 = hash_script(
            &script.to_string_lossy(),
            &script_args,
            MAX_PYTHON_PROJECT_DATA_FILES,
            MAX_PYTHON_PROJECT_DATA_BYTES,
        );
        assert!(!is_uncacheable_inputs_hash(&h0));

        // 1. Mutating sibling helper module in `script.parent()` invalidates `inputs_hash`.
        fs::write(&sibling_mod, "VAL = 2\n").unwrap();
        let h1 = hash_script(
            &script.to_string_lossy(),
            &script_args,
            MAX_PYTHON_PROJECT_DATA_FILES,
            MAX_PYTHON_PROJECT_DATA_BYTES,
        );
        assert_ne!(h0, h1);

        // 2. Mutating nested package & package data in `script.parent()` invalidates `inputs_hash`.
        fs::write(&nested_mod, "PKG = 2\n").unwrap();
        let h2 = hash_script(
            &script.to_string_lossy(),
            &script_args,
            MAX_PYTHON_PROJECT_DATA_FILES,
            MAX_PYTHON_PROJECT_DATA_BYTES,
        );
        assert_ne!(h1, h2);

        fs::write(&data_file, "{\"mode\":2}\n").unwrap();
        let h3 = hash_script(
            &script.to_string_lossy(),
            &script_args,
            MAX_PYTHON_PROJECT_DATA_FILES,
            MAX_PYTHON_PROJECT_DATA_BYTES,
        );
        assert_ne!(h2, h3);

        // 3. `extra_args` with `"pytest"` does NOT walk `script.parent()` for sibling module edits.
        let pytest_args = vec!["pytest".to_string(), "shared_op".to_string()];
        let hp0 = hash_script(
            &script.to_string_lossy(),
            &pytest_args,
            MAX_PYTHON_PROJECT_DATA_FILES,
            MAX_PYTHON_PROJECT_DATA_BYTES,
        );
        fs::write(&sibling_mod, "VAL = 3\n").unwrap();
        let hp1 = hash_script(
            &script.to_string_lossy(),
            &pytest_args,
            MAX_PYTHON_PROJECT_DATA_FILES,
            MAX_PYTHON_PROJECT_DATA_BYTES,
        );
        assert_eq!(hp0, hp1);

        // 4. `-m` module invocations do NOT walk external script parent dirs.
        assert_eq!(
            resolve_external_python_script_import_dir(&proj, "-m helpers.run", Some("script")),
            ExternalScriptImportDir::None
        );

        // 5. Data-file count cap and size cap inside `script.parent()` mark `inputs_hash` uncacheable.
        fs::write(ext_pkg.join("extra.txt"), "x").unwrap();
        let h_count_cap = hash_script(
            &script.to_string_lossy(),
            &script_args,
            1,
            MAX_PYTHON_PROJECT_DATA_BYTES,
        );
        assert!(is_uncacheable_inputs_hash(&h_count_cap));

        let h_size_cap = hash_script(
            &script.to_string_lossy(),
            &script_args,
            MAX_PYTHON_PROJECT_DATA_FILES,
            1,
        );
        assert!(is_uncacheable_inputs_hash(&h_size_cap));

        // 6. Broken symlink and unreadable file inside `script.parent()` mark `inputs_hash` uncacheable.
        #[cfg(unix)]
        {
            use std::os::unix::fs::{symlink, PermissionsExt};

            let broken = ext_script_dir.join("broken_helper.py");
            symlink(ext_script_dir.join("missing.py"), &broken).unwrap();
            let h_broken = hash_script(
                &script.to_string_lossy(),
                &script_args,
                MAX_PYTHON_PROJECT_DATA_FILES,
                MAX_PYTHON_PROJECT_DATA_BYTES,
            );
            assert!(is_uncacheable_inputs_hash(&h_broken));
            fs::remove_file(&broken).unwrap();

            fs::set_permissions(&sibling_mod, fs::Permissions::from_mode(0o000)).unwrap();
            if fs::read(&sibling_mod).is_err() {
                let h_unreadable = hash_script(
                    &script.to_string_lossy(),
                    &script_args,
                    MAX_PYTHON_PROJECT_DATA_FILES,
                    MAX_PYTHON_PROJECT_DATA_BYTES,
                );
                assert!(is_uncacheable_inputs_hash(&h_unreadable));
            }
            fs::set_permissions(&sibling_mod, fs::Permissions::from_mode(0o644)).unwrap();
        }
    }

    #[test]
    fn ag_stat_04_manifest_unfolds_continuation_bytes_before_utf8_decode() {
        // 1. Multi-byte UTF-8 split across `\r\n `, `\n `, and `\r ` continuation lines unfolds cleanly.
        let mut raw_mf = Vec::new();
        raw_mf.extend_from_slice(b"Manifest-Version: 1.0\r\nClass-Path: dep-\xc3");
        raw_mf.extend_from_slice(b"\r\n \xa9-\xe4\xb8");
        raw_mf.extend_from_slice(b"\n \xad-\xf0\x9f");
        raw_mf.extend_from_slice(b"\r \x98\x80.jar\r\nBoot-Class-Path: boot-\xc3");
        raw_mf.extend_from_slice(b"\r\n \xa9.jar\r\n\r\nName: PerEntry\r\n");

        let (both, uncacheable) = parse_manifest_classpath_entries(&raw_mf, true, true);
        assert!(!uncacheable);
        assert_eq!(both, vec!["dep-é-中-😀.jar", "boot-é.jar"]);

        // 2. End-to-end JAR manifest expansion tracks dependencies whose UTF-8 names were wrapped
        //    mid-sequence across `\r\n ` continuations and detects mutations inside them.
        let dir = tempdir().unwrap();
        let agent = dir.path().join("agent.jar");
        fs::write(&agent, build_test_jar(&[("Agent.class", b"a", false)])).unwrap();

        let dep_jar = dir.path().join("dep-é中.jar");
        fs::write(&dep_jar, build_test_jar(&[("Dep.class", b"v1", false)])).unwrap();
        let main_jar = dir.path().join("main.jar");
        let mut wrapped_mf = Vec::new();
        wrapped_mf.extend_from_slice(b"Manifest-Version: 1.0\r\nClass-Path: dep-\xc3");
        wrapped_mf.extend_from_slice(b"\r\n \xa9\xe4");
        raw_push_utf8_cont(&mut wrapped_mf, b"\xb8\xad.jar\r\n");
        fs::write(
            &main_jar,
            build_test_jar(&[("META-INF/MANIFEST.MF", &wrapped_mf, false)]),
        )
        .unwrap();

        let hash_cp = || {
            hash_jvm_inputs_with_config(
                &agent,
                std::slice::from_ref(&main_jar),
                "21.0.5",
                "MainTest#t",
                1000,
                30_000,
                &[],
                DEFAULT_VIRTUAL_CPUS,
                DEFAULT_TIMEZONE,
                DEFAULT_LOCALE,
                &PerturbationConfig::default(),
            )
            .unwrap()
        };

        let h1 = hash_cp();
        assert!(!is_uncacheable_inputs_hash(&h1));

        fs::write(&dep_jar, build_test_jar(&[("Dep.class", b"v2", false)])).unwrap();
        let h2 = hash_cp();
        assert!(
            !is_uncacheable_inputs_hash(&h2),
            "valid split UTF-8 manifest path must stay cacheable"
        );
        assert_ne!(
            h1, h2,
            "mutation to JAR named via wrapped UTF-8 Class-Path must invalidate inputs_hash"
        );

        // 3. Invalid UTF-8 bytes or control characters mark manifest uncacheable and propagate.
        let (_, bad_utf8) =
            parse_manifest_classpath_entries(b"Manifest-Version: 1.0\r\nClass-Path: \xff\xfe.jar\r\n", true, false);
        assert!(bad_utf8);

        let (_, bad_ctrl) =
            parse_manifest_classpath_entries(b"Manifest-Version: 1.0\r\nClass-Path: a\x07b.jar\r\n", true, false);
        assert!(bad_ctrl);

        let (_, stray_cont) =
            parse_manifest_classpath_entries(b" stray-continuation.jar\r\nManifest-Version: 1.0\r\n", true, false);
        assert!(stray_cont);

        let bad_jar = dir.path().join("bad-utf8.jar");
        fs::write(
            &bad_jar,
            build_test_jar(&[(
                "META-INF/MANIFEST.MF",
                b"Manifest-Version: 1.0\r\nClass-Path: bad-\xff.jar\r\n",
                false,
            )]),
        )
        .unwrap();
        let h_bad = hash_jvm_inputs_with_config(
            &agent,
            &[bad_jar],
            "21.0.5",
            "MainTest#t",
            1000,
            30_000,
            &[],
            DEFAULT_VIRTUAL_CPUS,
            DEFAULT_TIMEZONE,
            DEFAULT_LOCALE,
            &PerturbationConfig::default(),
        )
        .unwrap();
        assert!(is_uncacheable_inputs_hash(&h_bad));

        fn raw_push_utf8_cont(dst: &mut Vec<u8>, suffix: &[u8]) {
            dst.extend_from_slice(b"\r\n ");
            dst.extend_from_slice(suffix);
        }
    }

    #[test]
    fn ah_stat_05_read_jar_manifest_bytes_uses_last_matching_entry_like_jvm_and_scanners() {
        let dir = tempdir().unwrap();
        let agent = dir.path().join("agent.jar");
        fs::write(&agent, build_test_jar(&[("Agent.class", b"a", false)])).unwrap();

        let first_dep = dir.path().join("first.jar");
        let last_dep = dir.path().join("last.jar");
        fs::write(&first_dep, build_test_jar(&[("First.class", b"f1", false)])).unwrap();
        fs::write(&last_dep, build_test_jar(&[("Last.class", b"l1", false)])).unwrap();

        let dup_mf_jar = dir.path().join("dup-mf.jar");
        let first_mf = b"Manifest-Version: 1.0\r\nClass-Path: first.jar\r\n";
        let last_mf = b"Manifest-Version: 1.0\r\nClass-Path: last.jar\r\n";
        fs::write(
            &dup_mf_jar,
            build_test_jar(&[
                ("META-INF/MANIFEST.MF", first_mf, false),
                ("meta-inf/manifest.mf", last_mf, true),
            ]),
        )
        .unwrap();

        let read_res = read_jar_manifest_bytes(&dup_mf_jar).unwrap();
        assert_eq!(read_res, JarManifestRead::Found(last_mf.to_vec()));

        let hash_cp = || {
            hash_jvm_inputs_with_config(
                &agent,
                std::slice::from_ref(&dup_mf_jar),
                "21.0.5",
                "MainTest#t",
                1000,
                30_000,
                &[],
                DEFAULT_VIRTUAL_CPUS,
                DEFAULT_TIMEZONE,
                DEFAULT_LOCALE,
                &PerturbationConfig::default(),
            )
            .unwrap()
        };

        let h1 = hash_cp();
        assert!(!is_uncacheable_inputs_hash(&h1));

        // Mutating the shadowed first manifest's Class-Path target must NOT affect inputs_hash,
        // while mutating the winning last manifest's Class-Path target MUST invalidate it.
        fs::write(&first_dep, build_test_jar(&[("First.class", b"f2", false)])).unwrap();
        assert_eq!(h1, hash_cp());

        fs::write(&last_dep, build_test_jar(&[("Last.class", b"l2", false)])).unwrap();
        let h2 = hash_cp();
        assert_ne!(h1, h2);
    }
}
