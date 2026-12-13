//! Capsule (`rewind-capsule/v1`) and synchronization sketch (`rewind-sync-sketch/v1`)
//! schema types, discovery, deterministic classpath hashing, and environment comparison.

use anyhow::{bail, Context, Result};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;
use walkdir::{DirEntry, WalkDir};

/// Capsule trust boundary for `rewind repro` (F-TRUST-01): a capsule is data.
pub mod trust;

pub const CAPSULE_SCHEMA_VERSION: &str = "rewind-capsule/v1";
pub const SYNC_SKETCH_SCHEMA_VERSION: &str = "rewind-sync-sketch/v1";

const MAX_DIR_HASH_FILES: usize = 4096;
const CAPSULE_REL_PATH: &str = "build/reports/rewind/capsule-v1.json";
const SKIP_DISCOVERY_DIRS: &[&str] = &[".git", ".gradle", "target", "node_modules", ".venv", "build"];

/// Exception entry in task or test failure chains.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapsuleExceptionEntry {
    #[serde(default)]
    pub r#type: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
}

/// Host environment snapshot captured by `RewindProfileBuildService`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapsuleHostInfo {
    pub os: String,
    #[serde(default)]
    pub os_version: Option<String>,
    #[serde(default)]
    pub arch: Option<String>,
    #[serde(default)]
    pub available_processors: Option<u32>,
    #[serde(default)]
    pub jvm_version: Option<String>,
    #[serde(default)]
    pub host_load_average: Option<f64>,
}

/// Git repository state captured at failure time.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapsuleGitState {
    pub available: bool,
    #[serde(default)]
    pub head_sha: Option<String>,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub dirty: Option<bool>,
}

/// Executed Gradle task telemetry record.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapsuleTaskRecord {
    pub order: u64,
    pub task_path: String,
    pub start_ms: u64,
    pub duration_ms: u64,
    pub outcome: String,
    #[serde(default)]
    pub failure_summary: Option<String>,
    #[serde(default)]
    pub exception_chain: Vec<CapsuleExceptionEntry>,
}

/// Classpath element metadata recorded for a Gradle `Test` launch.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapsuleClasspathEntry {
    pub path: String,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default)]
    pub size_bytes: Option<u64>,
}

/// Forked JVM launch configuration for a Gradle `Test` task.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapsuleTestLaunch {
    pub task_path: String,
    #[serde(default)]
    pub jdk_version: Option<String>,
    #[serde(default)]
    pub jdk_home: Option<String>,
    #[serde(default)]
    pub executable: Option<String>,
    #[serde(default)]
    pub jvm_args: Vec<String>,
    #[serde(default)]
    pub classpath: Vec<CapsuleClasspathEntry>,
    #[serde(default)]
    pub system_properties: BTreeMap<String, String>,
    #[serde(default)]
    pub env_vars: BTreeMap<String, String>,
    #[serde(default)]
    pub working_dir: Option<String>,
    #[serde(default)]
    pub max_parallel_forks: Option<u32>,
    #[serde(default)]
    pub fork_every: Option<u64>,
}

/// Individual test execution record in `CapsuleV1`.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapsuleTestRun {
    pub order: u64,
    pub task_path: String,
    #[serde(default)]
    pub class_name: Option<String>,
    pub method_name: String,
    #[serde(default)]
    pub display_name: String,
    pub outcome: String,
    #[serde(default)]
    pub start_ms: u64,
    #[serde(default)]
    pub duration_ms: u64,
    #[serde(default)]
    pub fork: Option<String>,
    #[serde(default)]
    pub failure_message: Option<String>,
    #[serde(default)]
    pub failure_stack: Vec<String>,
    #[serde(default)]
    pub exception_chain: Vec<CapsuleExceptionEntry>,
}

/// Task, suite, or test failure summary entry.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapsuleFailure {
    pub kind: String,
    pub task_path: String,
    #[serde(default)]
    pub class_name: Option<String>,
    #[serde(default)]
    pub method_name: Option<String>,
    #[serde(default)]
    pub fork: Option<String>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub exception_chain: Vec<CapsuleExceptionEntry>,
}

/// Ring-buffer truncation counters recorded when capacity limits are exceeded.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapsuleTruncation {
    #[serde(default)]
    pub tasks_dropped: u64,
    #[serde(default)]
    pub test_launches_dropped: u64,
    #[serde(default)]
    pub test_runs_dropped: u64,
    #[serde(default)]
    pub failures_dropped: u64,
}

/// Tier 0 failure capsule (`rewind-capsule/v1`) emitted by `RewindProfileBuildService`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapsuleV1 {
    pub schema_version: String,
    pub created_at: String,
    #[serde(default)]
    pub profile_tier: Option<String>,
    #[serde(default)]
    pub requested_tasks: Vec<String>,
    #[serde(default)]
    pub build_outcome: Option<String>,
    pub host: CapsuleHostInfo,
    #[serde(default)]
    pub git: Option<CapsuleGitState>,
    #[serde(default)]
    pub tasks: Vec<CapsuleTaskRecord>,
    #[serde(default)]
    pub test_launches: Vec<CapsuleTestLaunch>,
    #[serde(default)]
    pub test_runs: Vec<CapsuleTestRun>,
    #[serde(default)]
    pub failures: Vec<CapsuleFailure>,
    #[serde(default)]
    pub tier1_events_path: Option<String>,
    #[serde(default)]
    pub tier2_sketch_path: Option<String>,
    #[serde(default)]
    pub truncation: Option<CapsuleTruncation>,
}

impl CapsuleV1 {
    /// Parse a `CapsuleV1` from raw JSON and verify `schemaVersion == "rewind-capsule/v1"`.
    /// Also adapts `rewind-bazel-capsule/v1` capsules emitted by `rewind bazel-wrap`.
    pub fn from_json_str(raw: &str) -> Result<Self> {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) {
            if val.get("schemaVersion").and_then(|v| v.as_str())
                == Some(crate::bazel_wrap::BAZEL_CAPSULE_SCHEMA_VERSION)
            {
                let bz: crate::bazel_wrap::BazelCapsuleV1 = serde_json::from_value(val)
                    .context("failed to parse rewind-bazel-capsule/v1 JSON")?;
                let target_label = bz
                    .test_target
                    .clone()
                    .unwrap_or_else(|| bz.program.clone());
                let mut failures = Vec::new();
                if bz.exit_code != 0 {
                    let msg = if !bz.stderr_excerpt.trim().is_empty() {
                        bz.stderr_excerpt.clone()
                    } else if !bz.stdout_excerpt.trim().is_empty() {
                        bz.stdout_excerpt.clone()
                    } else {
                        format!("Bazel test '{}' exited with code {}", target_label, bz.exit_code)
                    };
                    failures.push(CapsuleFailure {
                        kind: "bazel_test".to_string(),
                        task_path: target_label.clone(),
                        class_name: Some(target_label.clone()),
                        method_name: None,
                        fork: None,
                        summary: Some(msg.clone()),
                        exception_chain: vec![CapsuleExceptionEntry {
                            r#type: Some(format!("BazelExitCode({})", bz.exit_code)),
                            message: Some(msg),
                        }],
                    });
                }
                return Ok(Self {
                    schema_version: CAPSULE_SCHEMA_VERSION.to_string(),
                    created_at: bz.timestamp_utc,
                    profile_tier: Some("bazel-wrap".to_string()),
                    requested_tasks: vec![target_label.clone()],
                    build_outcome: Some(if bz.exit_code == 0 {
                        "PASSED".to_string()
                    } else {
                        "FAILED".to_string()
                    }),
                    host: CapsuleHostInfo::default(),
                    git: None,
                    tasks: Vec::new(),
                    test_launches: Vec::new(),
                    test_runs: vec![CapsuleTestRun {
                        order: 0,
                        task_path: target_label.clone(),
                        class_name: Some(target_label.clone()),
                        method_name: target_label.clone(),
                        display_name: target_label,
                        outcome: if bz.exit_code == 0 {
                            "PASSED".to_string()
                        } else {
                            "FAILED".to_string()
                        },
                        start_ms: 0,
                        duration_ms: 0,
                        fork: None,
                        failure_message: failures.first().and_then(|f| f.summary.clone()),
                        failure_stack: Vec::new(),
                        exception_chain: failures
                            .first()
                            .map(|f| f.exception_chain.clone())
                            .unwrap_or_default(),
                    }],
                    failures,
                    tier1_events_path: None,
                    tier2_sketch_path: None,
                    truncation: None,
                });
            }
        }
        let capsule: Self =
            serde_json::from_str(raw).context("failed to parse rewind-capsule/v1 JSON")?;
        if capsule.schema_version != CAPSULE_SCHEMA_VERSION {
            bail!(
                "unsupported capsule schemaVersion '{}', expected '{}'",
                capsule.schema_version,
                CAPSULE_SCHEMA_VERSION
            );
        }
        Ok(capsule)
    }

    /// Read and validate a `CapsuleV1` JSON file from disk.
    pub fn read_from_file(path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(path)
            .with_context(|| format!("failed to read capsule file {}", path.display()))?;
        Self::from_json_str(&raw)
            .with_context(|| format!("invalid capsule file {}", path.display()))
    }
}

/// Human-readable list of the capsule formats [`load_capsule_file`] accepts.
pub const ACCEPTED_CAPSULE_FORMATS: &str = "rewind-capsule/v1 JSON (Gradle profile capsule), \
rewind-bazel-capsule/v1 JSON (`rewind bazel-wrap`), rewind-capsule-v2 binary (magic RWCAP002, \
`rewind import-failure --out-capsule`)";

/// A capsule decoded by [`load_capsule_file`], tagged with the on-disk format it came from.
#[derive(Clone, Debug, PartialEq)]
pub enum LoadedCapsule {
    /// `rewind-capsule/v1` JSON with recorded test launches.
    V1(CapsuleV1),
    /// `rewind-bazel-capsule/v1` JSON written by `rewind bazel-wrap`.
    Bazel(crate::bazel_wrap::BazelCapsuleV1),
    /// Binary `RWCAP002` capsule: an imported failure anchor without launch inputs.
    V2(crate::capsule_v2::CapsuleV2),
}

impl LoadedCapsule {
    /// Stable format identifier (`rewind-capsule/v1`, `rewind-bazel-capsule/v1`, `rewind-capsule-v2`).
    pub fn format_name(&self) -> &'static str {
        match self {
            LoadedCapsule::V1(_) => CAPSULE_SCHEMA_VERSION,
            LoadedCapsule::Bazel(_) => crate::bazel_wrap::BAZEL_CAPSULE_SCHEMA_VERSION,
            LoadedCapsule::V2(_) => "rewind-capsule-v2",
        }
    }
}

/// Read a capsule of any supported format, sniffing the `RWCAP002` binary magic before JSON.
pub fn load_capsule_file(path: &Path) -> Result<LoadedCapsule> {
    let bytes =
        fs::read(path).with_context(|| format!("failed to read capsule file {}", path.display()))?;
    decode_capsule_bytes(&bytes).with_context(|| format!("invalid capsule file {}", path.display()))
}

/// Decode capsule bytes: binary `RWCAP002` (validated header, slabs, and SHA-256 footer) or JSON
/// dispatched on `schemaVersion`. Unknown input yields an error listing the accepted formats.
pub fn decode_capsule_bytes(bytes: &[u8]) -> Result<LoadedCapsule> {
    use crate::capsule_v2::{CapsuleV2, CAPSULE_V2_MAGIC};
    let magic_prefix = &bytes[..bytes.len().min(CAPSULE_V2_MAGIC.len())];
    if magic_prefix.len() >= 4 && CAPSULE_V2_MAGIC.starts_with(magic_prefix) {
        return CapsuleV2::decode_binary(bytes)
            .map(LoadedCapsule::V2)
            .map_err(|e| {
                anyhow::anyhow!(
                    "corrupt or truncated rewind-capsule-v2 binary (magic RWCAP002, {} bytes): {e:#}",
                    bytes.len()
                )
            });
    }
    let unrecognized = |why: &str| {
        anyhow::anyhow!("unrecognized capsule format ({why}); accepted formats: {ACCEPTED_CAPSULE_FORMATS}")
    };
    let text = std::str::from_utf8(bytes)
        .map_err(|_| unrecognized("binary data without the RWCAP002 magic header"))?;
    let text = text.trim_start_matches('\u{feff}');
    let val: serde_json::Value = serde_json::from_str(text)
        .map_err(|e| unrecognized(&format!("not a JSON document: {e}")))?;
    match val.get("schemaVersion").and_then(|v| v.as_str()) {
        Some(CAPSULE_SCHEMA_VERSION) => serde_json::from_value(val)
            .map(LoadedCapsule::V1)
            .context("failed to parse rewind-capsule/v1 JSON"),
        Some(crate::bazel_wrap::BAZEL_CAPSULE_SCHEMA_VERSION) => serde_json::from_value(val)
            .map(LoadedCapsule::Bazel)
            .context("failed to parse rewind-bazel-capsule/v1 JSON"),
        Some(other) => Err(unrecognized(&format!("unsupported schemaVersion '{other}'"))),
        None => Err(unrecognized("JSON without a schemaVersion field")),
    }
}

fn is_skipped_discovery_dir(entry: &DirEntry) -> bool {
    if entry.depth() == 0 || !entry.file_type().is_dir() {
        return false;
    }
    entry
        .file_name()
        .to_str()
        .is_some_and(|name| SKIP_DISCOVERY_DIRS.contains(&name))
}

/// Find the newest capsule (`build/reports/rewind/capsule-v1.json`, `.rewind/capsules/**/capsule-v2.bin`,
/// `.rewind/capsule-v2.bin`, or `$REWIND_CAPSULE_DIR`) under `dir` or its subprojects.
///
/// Walks directories up to depth 5 while skipping `.git`, `.gradle`, `target`, `node_modules`,
/// `.venv`, and `build` internals for `capsule-v1.json`, also scans `.rewind/capsules` and
/// `$REWIND_CAPSULE_DIR` for `capsule-v2.bin` / `capsule-v1.json`, then sorts matches by
/// `modified()` descending (tie-breaking deterministically by path).
pub fn find_latest_capsule(dir: &Path) -> Result<Option<PathBuf>> {
    let env_dir = std::env::var_os("REWIND_CAPSULE_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    find_latest_capsule_with_env(dir, env_dir.as_deref())
}

/// Internal helper for [`find_latest_capsule`] accepting an explicit `$REWIND_CAPSULE_DIR` override
/// so unit tests can exercise env discovery without mutating process environment variables.
pub fn find_latest_capsule_with_env(
    dir: &Path,
    env_capsule_dir: Option<&Path>,
) -> Result<Option<PathBuf>> {
    let mut candidates: BTreeSet<PathBuf> = BTreeSet::new();

    if dir.exists() {
        let root_candidate = dir.join(CAPSULE_REL_PATH);
        if root_candidate.is_file() {
            candidates.insert(root_candidate);
        }

        let walker = WalkDir::new(dir)
            .max_depth(5)
            .into_iter()
            .filter_entry(|e| !is_skipped_discovery_dir(e));

        for entry in walker {
            let entry = match entry {
                Ok(e) => e,
                Err(_) => continue,
            };
            if entry.file_type().is_dir() {
                let candidate = entry.path().join(CAPSULE_REL_PATH);
                if candidate.is_file() {
                    candidates.insert(candidate);
                }
            }
        }

        // Discover `.rewind/capsule-v2.bin` and `.rewind/capsules/**/capsule-v2.bin`.
        let rewind_dir = dir.join(".rewind");
        let rewind_v2 = rewind_dir.join("capsule-v2.bin");
        if rewind_v2.is_file() {
            candidates.insert(rewind_v2);
        }
        let capsules_dir = rewind_dir.join("capsules");
        if capsules_dir.is_dir() {
            for entry in WalkDir::new(&capsules_dir).max_depth(5) {
                let entry = match entry {
                    Ok(e) => e,
                    Err(_) => continue,
                };
                if entry.file_type().is_file()
                    && entry.file_name().to_str() == Some("capsule-v2.bin")
                {
                    candidates.insert(entry.into_path());
                }
            }
        }
    }

    if let Some(env_path) = env_capsule_dir.filter(|p| !p.as_os_str().is_empty()) {
        if env_path.is_file() {
            candidates.insert(env_path.to_path_buf());
        } else if env_path.is_dir() {
            for entry in WalkDir::new(env_path).max_depth(5) {
                let entry = match entry {
                    Ok(e) => e,
                    Err(_) => continue,
                };
                if entry.file_type().is_file()
                    && matches!(
                        entry.file_name().to_str(),
                        Some("capsule-v2.bin") | Some("capsule-v1.json")
                    )
                {
                    candidates.insert(entry.into_path());
                }
            }
        }
    }

    if candidates.is_empty() {
        return Ok(None);
    }

    let mut ranked: Vec<(SystemTime, PathBuf)> = candidates
        .into_iter()
        .map(|path| {
            let mtime = fs::metadata(&path)
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            (mtime, path)
        })
        .collect();

    ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    Ok(ranked.into_iter().next().map(|(_, p)| p))
}

/// Normalize OS names across JVM (`"Mac OS X"`), Rust (`"macos"`), and uname (`"Darwin"`).
pub fn normalize_os_name(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return String::new();
    }
    if lower == "mac os x"
        || lower == "macos"
        || lower == "mac os"
        || lower == "darwin"
        || lower.starts_with("mac")
    {
        "macos".to_string()
    } else if lower == "linux" || lower.starts_with("linux") {
        "linux".to_string()
    } else if lower.starts_with("windows") || lower == "win32" {
        "windows".to_string()
    } else {
        lower
    }
}

fn sha256_file_into(path: &Path, hasher: &mut Sha256) -> Result<()> {
    let file =
        File::open(path).with_context(|| format!("failed to open {} for hashing", path.display()))?;
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(())
}

fn hash_directory_deterministic(dir: &Path) -> Result<String> {
    let root = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let mut rel_files: Vec<(String, PathBuf)> = Vec::new();
    for entry in WalkDir::new(&root) {
        let entry = entry?;
        if entry.file_type().is_file() {
            let rel = entry
                .path()
                .strip_prefix(&root)
                .unwrap_or_else(|_| entry.path())
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/")
                .replace('\\', "/");
            rel_files.push((rel, entry.path().to_path_buf()));
        }
    }
    rel_files.sort_by(|a, b| a.0.cmp(&b.0));

    let total = rel_files.len();
    let truncated = total > MAX_DIR_HASH_FILES;
    let bounded = if truncated {
        &rel_files[..MAX_DIR_HASH_FILES]
    } else {
        &rel_files[..]
    };

    let mut hasher = Sha256::new();
    for (rel, path) in bounded {
        let len = fs::metadata(path)
            .with_context(|| format!("failed to stat {}", path.display()))?
            .len();
        hasher.update(rel.as_bytes());
        hasher.update([0u8]);
        hasher.update(len.to_string().as_bytes());
        hasher.update([0u8]);
        sha256_file_into(path, &mut hasher)?;
        hasher.update([0u8]);
    }
    if truncated {
        hasher.update(format!("truncated:{total}").as_bytes());
    }

    Ok(format!("sha256:{}", hex::encode(hasher.finalize())))
}

/// Compute a deterministic content hash for a classpath entry (file or directory).
///
/// Mirrors `RewindProfileBuildService.computeClasspathEntrySha256` and
/// `hashDirectoryDeterministic`, returning `Ok(None)` when `path` does not exist.
pub fn hash_classpath_entry(path: &Path) -> Result<Option<String>> {
    if !path.exists() {
        return Ok(None);
    }
    if path.is_file() {
        use std::sync::{Mutex, OnceLock};
        type Key = (PathBuf, u64, SystemTime);
        static HASHES: OnceLock<Mutex<HashMap<Key, String>>> = OnceLock::new();
        let cache = HASHES.get_or_init(Default::default);
        let meta = path.metadata()?;
        let key = (path.canonicalize()?, meta.len(), meta.modified()?);
        if let Some(hash) = cache.lock().unwrap().get(&key) {
            return Ok(Some(hash.clone()));
        }
        let mut hasher = Sha256::new();
        sha256_file_into(path, &mut hasher)?;
        let hash = format!("sha256:{}", hex::encode(hasher.finalize()));
        let mut hashes = cache.lock().unwrap();
        if hashes.len() >= 16384 {
            hashes.clear();
        }
        hashes.insert(key, hash.clone());
        return Ok(Some(hash));
    }
    if path.is_dir() {
        return hash_directory_deterministic(path).map(Some);
    }
    Ok(None)
}

/// Local host and JDK/classpath snapshot used to validate capsule portability.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalEnvSnapshot {
    pub os: String,
    #[serde(default)]
    pub available_processors: Option<u32>,
    #[serde(default)]
    pub jdk_version: Option<String>,
    /// Optional precomputed classpath hashes keyed by path (for testing or caching).
    #[serde(default)]
    pub classpath_hashes: BTreeMap<String, Option<String>>,
}

impl LocalEnvSnapshot {
    /// Probe the current machine's OS, CPU count, and JDK version (matching capsule launcher if present).
    pub fn detect_for_capsule(capsule: &CapsuleV1) -> Self {
        let os = normalize_os_name(std::env::consts::OS);
        let available_processors = std::thread::available_parallelism()
            .ok()
            .map(|n| n.get() as u32);
        let jdk_version = detect_local_jdk_version(capsule);
        Self {
            os,
            available_processors,
            jdk_version,
            classpath_hashes: BTreeMap::new(),
        }
    }
}

/// Version of a capsule-named JDK, read only from `<home>/release`: a capsule is data, so the
/// binaries it names are never executed (F-TRUST-01).
fn capsule_named_jdk_release_version(capsule: &CapsuleV1) -> Option<String> {
    capsule.test_launches.iter().find_map(|launch| {
        let from_home = launch
            .jdk_home
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from);
        let from_exe = launch
            .executable
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .and_then(|exe| PathBuf::from(exe).canonicalize().ok())
            .and_then(|bin| bin.parent().and_then(Path::parent).map(Path::to_path_buf));
        from_home
            .into_iter()
            .chain(from_exe)
            .find_map(|home| release_version(&home))
    })
}

/// The locally resolved `java` (JAVA_HOME, else PATH); never a capsule-named binary.
fn detect_java_executable() -> PathBuf {
    if let Ok(java_home) = std::env::var("JAVA_HOME") {
        let bin = PathBuf::from(java_home)
            .join("bin")
            .join(if cfg!(windows) { "java.exe" } else { "java" });
        if bin.is_file() {
            return bin;
        }
    }
    PathBuf::from("java")
}

fn parse_java_version_output(text: &str) -> Option<String> {
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(first_quote) = trimmed.find('"') {
            let rest = &trimmed[first_quote + 1..];
            if let Some(second_quote) = rest.find('"') {
                let ver = rest[..second_quote].trim();
                if !ver.is_empty() {
                    return Some(ver.to_string());
                }
            }
        }
    }
    None
}

pub fn release_version(home: &Path) -> Option<String> {
    let text = fs::read_to_string(home.join("release")).ok()?;
    ["JAVA_VERSION=", "IMPLEMENTOR_VERSION="]
        .into_iter()
        .find_map(|key| {
            text.lines().find_map(|line| {
                let value = line.trim().strip_prefix(key)?.trim().trim_matches('"');
                (!value.is_empty()).then(|| value.to_owned())
            })
        })
}

fn detect_local_jdk_version(capsule: &CapsuleV1) -> Option<String> {
    if let Some(version) = capsule_named_jdk_release_version(capsule) {
        return Some(version);
    }
    let java_bin = detect_java_executable();
    let resolved = if java_bin == Path::new("java") {
        std::env::var_os("PATH").and_then(|paths| {
            std::env::split_paths(&paths)
                .map(|dir| dir.join("java"))
                .find(|p| p.is_file())
        })
    } else {
        Some(java_bin.clone())
    };
    if let Some(bin) = resolved.and_then(|p| p.canonicalize().ok()) {
        if let Some(version) = bin
            .parent()
            .and_then(Path::parent)
            .and_then(release_version)
        {
            return Some(version);
        }
    }
    let output = Command::new(java_bin).arg("-version").output().ok()?;
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );
    parse_java_version_output(&combined)
}

fn extract_jdk_major(version: &str) -> Option<&str> {
    let trimmed = version.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix("1.") {
        return rest.split(['.', '_', '-', '+']).next().filter(|s| !s.is_empty());
    }
    trimmed
        .split(['.', '_', '-', '+'])
        .next()
        .filter(|s| !s.is_empty())
}

fn is_major_only_version(version: &str) -> bool {
    let trimmed = version.trim();
    !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit())
}

fn jdk_versions_compatible(capsule_jdk: &str, local_jdk: &str) -> bool {
    let cap = capsule_jdk.trim();
    let loc = local_jdk.trim();
    if cap.is_empty() || loc.is_empty() {
        return true;
    }
    if cap == loc {
        return true;
    }
    if is_major_only_version(cap) || is_major_only_version(loc) {
        return extract_jdk_major(cap) == extract_jdk_major(loc);
    }
    false
}

/// Result of comparing a capsule's recorded host, JDK, and classpath against a local machine.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapsuleEnvComparison {
    pub matches: bool,
    pub mismatches: Vec<String>,
    pub warnings: Vec<String>,
    pub capsule_os: String,
    pub local_os: String,
    pub capsule_jdk: Option<String>,
    pub local_jdk: Option<String>,
    pub capsule_cpus: Option<u32>,
    pub local_cpus: Option<u32>,
    pub classpath_checked: usize,
    pub classpath_missing: Vec<String>,
    pub classpath_mismatched: Vec<String>,
}

/// Compare a capsule's environment against the current local machine (including classpath SHA-256).
pub fn compare_capsule_env(capsule: &CapsuleV1) -> CapsuleEnvComparison {
    let local = LocalEnvSnapshot::detect_for_capsule(capsule);
    compare_capsule_env_with_local(capsule, &local, true)
}

/// Compare a capsule's JDK, OS, CPU count, and optionally every classpath entry SHA-256
/// against an explicit `LocalEnvSnapshot`.
pub fn compare_capsule_env_with_local(
    capsule: &CapsuleV1,
    local: &LocalEnvSnapshot,
    check_local_classpath: bool,
) -> CapsuleEnvComparison {
    let mut mismatches = Vec::new();
    let mut warnings = Vec::new();

    let capsule_os = normalize_os_name(&capsule.host.os);
    let local_os = normalize_os_name(&local.os);
    if !capsule_os.is_empty() && !local_os.is_empty() && capsule_os != local_os {
        mismatches.push(format!(
            "osMismatch: capsule={} ({}), local={}",
            capsule_os, capsule.host.os, local_os
        ));
    }

    let capsule_cpus = capsule.host.available_processors;
    let local_cpus = local.available_processors;
    if let (Some(c), Some(l)) = (capsule_cpus, local_cpus) {
        if c != l {
            mismatches.push(format!("cpuMismatch: capsule={c}, local={l}"));
        }
    }

    let capsule_jdk = capsule
        .test_launches
        .iter()
        .find_map(|l| l.jdk_version.as_ref().filter(|s| !s.trim().is_empty()))
        .cloned()
        .or_else(|| {
            capsule
                .host
                .jvm_version
                .as_ref()
                .filter(|s| !s.trim().is_empty())
                .cloned()
        });
    let local_jdk = local
        .jdk_version
        .as_ref()
        .filter(|s| !s.trim().is_empty())
        .cloned();

    match (&capsule_jdk, &local_jdk) {
        (Some(cap), Some(loc)) => {
            if !jdk_versions_compatible(cap, loc) {
                mismatches.push(format!("jdkMismatch: capsule={cap}, local={loc}"));
            }
        }
        (Some(cap), None) => {
            warnings.push(format!(
                "local JDK version unavailable to compare against capsule JDK {cap}"
            ));
        }
        _ => {}
    }

    let mut classpath_checked = 0usize;
    let mut classpath_missing = Vec::new();
    let mut classpath_mismatched = Vec::new();

    if check_local_classpath {
        let mut seen = BTreeSet::new();
        let entries: Vec<_> = capsule
            .test_launches
            .iter()
            .flat_map(|launch| &launch.classpath)
            .filter(|entry| seen.insert((&entry.path, &entry.sha256)))
            .collect();
        let hashes: Vec<_> = entries
            .par_iter()
            .map(|entry| {
                local
                    .classpath_hashes
                    .get(&entry.path)
                    .cloned()
                    .unwrap_or_else(|| hash_classpath_entry(Path::new(&entry.path)).ok().flatten())
            })
            .collect();
        for (entry, local_hash) in entries.into_iter().zip(hashes) {
            classpath_checked += 1;
            match local_hash {
                None => {
                    let recorded_missing = entry
                        .kind
                        .as_deref()
                        .is_some_and(|k| k.eq_ignore_ascii_case("missing"))
                        || (entry.sha256.as_deref().is_none_or(str::is_empty)
                            && entry.size_bytes.unwrap_or(0) == 0);
                    if !recorded_missing {
                        classpath_missing.push(entry.path.clone());
                        mismatches.push(format!("classpathMissing: {}", entry.path));
                    }
                }
                Some(loc_sha) => {
                    if let Some(cap_sha) = entry.sha256.as_deref() {
                        if loc_sha != cap_sha {
                            classpath_mismatched.push(entry.path.clone());
                            mismatches.push(format!(
                                "classpathHashMismatch: {} (capsule={}, local={})",
                                entry.path, cap_sha, loc_sha
                            ));
                        }
                    } else {
                        classpath_mismatched.push(entry.path.clone());
                        mismatches.push(format!(
                            "classpathHashMismatch: {} (capsule=missing, local={})",
                            entry.path, loc_sha
                        ));
                    }
                }
            }
        }
    }

    CapsuleEnvComparison {
        matches: mismatches.is_empty(),
        mismatches,
        warnings,
        capsule_os,
        local_os,
        capsule_jdk,
        local_jdk,
        capsule_cpus,
        local_cpus,
        classpath_checked,
        classpath_missing,
        classpath_mismatched,
    }
}

/// Synchronization sketch event kind captured in Tier 2 ring buffers.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum SyncSketchEventKind {
    ThreadStart,
    ThreadEnd,
    LockAcquire,
    LockRelease,
    ExecutorEnqueue,
    ExecutorDequeue,
    FutureRegister,
    FutureComplete,
}

/// Bounded synchronization event recorded in `SyncSketchV1`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncSketchEvent {
    pub seq: u64,
    #[serde(default)]
    pub logical_clock: u64,
    pub tid: String,
    pub kind: SyncSketchEventKind,
    #[serde(default)]
    pub resource: Option<String>,
    #[serde(default)]
    pub loc: Option<String>,
    #[serde(default)]
    pub peer_tid: Option<String>,
    #[serde(default)]
    pub task_id: Option<String>,
    #[serde(default)]
    pub detail: Option<String>,
}

/// Happens-before or lock-nesting ordering edge recorded or derived from a `SyncSketchV1`.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncSketchOrderingEdge {
    pub from_seq: u64,
    pub to_seq: u64,
    pub from_tid: String,
    pub to_tid: String,
    #[serde(default)]
    pub from_loc: Option<String>,
    #[serde(default)]
    pub to_loc: Option<String>,
    #[serde(default)]
    pub resource: Option<String>,
    pub edge_kind: String,
}

/// Tier 2 synchronization sketch (`rewind-sync-sketch/v1`) used to guide schedule search.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncSketchV1 {
    pub schema_version: String,
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default)]
    pub failure_seq: Option<u64>,
    #[serde(default)]
    pub window_size: Option<u64>,
    #[serde(default)]
    pub dropped_events: u64,
    #[serde(default)]
    pub events: Vec<SyncSketchEvent>,
    #[serde(default)]
    pub edges: Vec<SyncSketchOrderingEdge>,
}

impl SyncSketchV1 {
    /// Parse a `SyncSketchV1` from raw JSON and verify `schemaVersion == "rewind-sync-sketch/v1"`.
    pub fn from_json_str(raw: &str) -> Result<Self> {
        let sketch: Self =
            serde_json::from_str(raw).context("failed to parse rewind-sync-sketch/v1 JSON")?;
        if sketch.schema_version != SYNC_SKETCH_SCHEMA_VERSION {
            bail!(
                "unsupported sync sketch schemaVersion '{}', expected '{}'",
                sketch.schema_version,
                SYNC_SKETCH_SCHEMA_VERSION
            );
        }
        Ok(sketch)
    }

    /// Read and validate a `SyncSketchV1` JSON file from disk.
    pub fn read_from_file(path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(path)
            .with_context(|| format!("failed to read sync sketch file {}", path.display()))?;
        Self::from_json_str(&raw)
            .with_context(|| format!("invalid sync sketch file {}", path.display()))
    }

    pub(crate) fn anchor_seq(&self) -> u64 {
        self.failure_seq
            .unwrap_or_else(|| self.events.iter().map(|e| e.seq).max().unwrap_or(0))
    }

    pub(crate) fn effective_window(&self, window: usize) -> u64 {
        if window > 0 {
            window as u64
        } else {
            self.window_size.unwrap_or(64)
        }
    }

    /// Return sketch events whose `seq` lies within `window` of `failure_seq`.
    pub fn near_failure_events(&self, window: usize) -> Vec<&SyncSketchEvent> {
        let anchor = self.anchor_seq();
        let win = self.effective_window(window);
        let mut near: Vec<&SyncSketchEvent> = self
            .events
            .iter()
            .filter(|ev| ev.seq.abs_diff(anchor) <= win)
            .collect();
        near.sort_by_key(|ev| ev.seq);
        near
    }

    /// Collect sorted unique `loc` and `resource` sites from events and edges near `failure_seq`.
    pub fn near_failure_sites(&self, window: usize) -> Vec<String> {
        let anchor = self.anchor_seq();
        let win = self.effective_window(window);
        let mut sites: BTreeSet<String> = BTreeSet::new();

        for ev in self.near_failure_events(window) {
            if let Some(loc) = ev.loc.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                sites.insert(loc.to_string());
            }
            if let Some(res) = ev
                .resource
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                sites.insert(res.to_string());
            }
        }

        for edge in &self.edges {
            if edge.from_seq.abs_diff(anchor) <= win || edge.to_seq.abs_diff(anchor) <= win {
                if let Some(loc) = edge
                    .from_loc
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    sites.insert(loc.to_string());
                }
                if let Some(loc) = edge
                    .to_loc
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    sites.insert(loc.to_string());
                }
                if let Some(res) = edge
                    .resource
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    sites.insert(res.to_string());
                }
            }
        }

        sites.into_iter().collect()
    }

    /// Derive ordering edges from `events` (lock handoffs, lock nesting, executor/future
    /// handoffs, and thread starts), merged deterministically with any pre-recorded `edges`.
    pub fn derive_ordering_edges(&self) -> Vec<SyncSketchOrderingEdge> {
        let mut ordered_events: Vec<&SyncSketchEvent> = self.events.iter().collect();
        ordered_events.sort_by_key(|e| (e.seq, e.logical_clock));

        let mut derived: BTreeSet<SyncSketchOrderingEdge> = self.edges.iter().cloned().collect();
        let mut last_release: HashMap<String, &SyncSketchEvent> = HashMap::new();
        let mut held_locks: HashMap<String, Vec<(String, &SyncSketchEvent)>> = HashMap::new();
        let mut enqueued: HashMap<String, &SyncSketchEvent> = HashMap::new();
        let mut registered: HashMap<String, &SyncSketchEvent> = HashMap::new();
        let mut thread_ends: HashMap<String, &SyncSketchEvent> = HashMap::new();

        for ev in ordered_events {
            let res_key = ev
                .resource
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let task_key = ev
                .task_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or(res_key);

            match ev.kind {
                SyncSketchEventKind::LockAcquire => {
                    if let Some(res) = res_key {
                        if let Some(rel) = last_release.get(res) {
                            if rel.tid != ev.tid {
                                derived.insert(SyncSketchOrderingEdge {
                                    from_seq: rel.seq,
                                    to_seq: ev.seq,
                                    from_tid: rel.tid.clone(),
                                    to_tid: ev.tid.clone(),
                                    from_loc: rel.loc.clone(),
                                    to_loc: ev.loc.clone(),
                                    resource: Some(res.to_string()),
                                    edge_kind: "lock_handoff".to_string(),
                                });
                            }
                        }
                        let stack = held_locks.entry(ev.tid.clone()).or_default();
                        for (first_lock, first_ev) in stack.iter() {
                            if first_lock != res {
                                derived.insert(SyncSketchOrderingEdge {
                                    from_seq: first_ev.seq,
                                    to_seq: ev.seq,
                                    from_tid: first_ev.tid.clone(),
                                    to_tid: ev.tid.clone(),
                                    from_loc: first_ev.loc.clone(),
                                    to_loc: ev.loc.clone(),
                                    resource: Some(format!("{first_lock}->{res}")),
                                    edge_kind: "lock_order".to_string(),
                                });
                            }
                        }
                        stack.push((res.to_string(), ev));
                    }
                }
                SyncSketchEventKind::LockRelease => {
                    if let Some(res) = res_key {
                        last_release.insert(res.to_string(), ev);
                        if let Some(stack) = held_locks.get_mut(&ev.tid) {
                            if let Some(pos) = stack.iter().rposition(|(l, _)| l == res) {
                                stack.remove(pos);
                            }
                        }
                    }
                }
                SyncSketchEventKind::ExecutorEnqueue => {
                    if let Some(key) = task_key {
                        enqueued.insert(key.to_string(), ev);
                    }
                }
                SyncSketchEventKind::ExecutorDequeue => {
                    if let Some(key) = task_key {
                        if let Some(enq) = enqueued.get(key) {
                            if enq.tid != ev.tid {
                                derived.insert(SyncSketchOrderingEdge {
                                    from_seq: enq.seq,
                                    to_seq: ev.seq,
                                    from_tid: enq.tid.clone(),
                                    to_tid: ev.tid.clone(),
                                    from_loc: enq.loc.clone(),
                                    to_loc: ev.loc.clone(),
                                    resource: Some(key.to_string()),
                                    edge_kind: "executor_handoff".to_string(),
                                });
                            }
                        }
                    }
                }
                SyncSketchEventKind::FutureRegister => {
                    if let Some(key) = task_key {
                        registered.insert(key.to_string(), ev);
                    }
                }
                SyncSketchEventKind::FutureComplete => {
                    if let Some(key) = task_key {
                        if let Some(reg) = registered.get(key) {
                            if reg.tid != ev.tid {
                                derived.insert(SyncSketchOrderingEdge {
                                    from_seq: reg.seq,
                                    to_seq: ev.seq,
                                    from_tid: reg.tid.clone(),
                                    to_tid: ev.tid.clone(),
                                    from_loc: reg.loc.clone(),
                                    to_loc: ev.loc.clone(),
                                    resource: Some(key.to_string()),
                                    edge_kind: "future_handoff".to_string(),
                                });
                            }
                        }
                    }
                }
                SyncSketchEventKind::ThreadStart => {
                    if let Some(peer) = ev
                        .peer_tid
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty() && *s != ev.tid)
                    {
                        derived.insert(SyncSketchOrderingEdge {
                            from_seq: ev.seq,
                            to_seq: ev.seq,
                            from_tid: peer.to_string(),
                            to_tid: ev.tid.clone(),
                            from_loc: ev.loc.clone(),
                            to_loc: ev.loc.clone(),
                            resource: ev.resource.clone(),
                            edge_kind: "thread_start".to_string(),
                        });
                    }
                }
                SyncSketchEventKind::ThreadEnd => {
                    thread_ends.insert(ev.tid.clone(), ev);
                    if let Some(peer) = ev
                        .peer_tid
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty() && *s != ev.tid)
                    {
                        derived.insert(SyncSketchOrderingEdge {
                            from_seq: ev.seq,
                            to_seq: ev.seq,
                            from_tid: ev.tid.clone(),
                            to_tid: peer.to_string(),
                            from_loc: ev.loc.clone(),
                            to_loc: None,
                            resource: ev.resource.clone(),
                            edge_kind: "thread_join".to_string(),
                        });
                    }
                }
            }
        }

        let _ = thread_ends;
        derived.into_iter().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;
    use std::time::Duration;
    use tempfile::tempdir;

    #[test]
    fn parses_exact_capsule_v1_schema_and_rejects_invalid_version() {
        let raw = r#"{
          "schemaVersion": "rewind-capsule/v1",
          "createdAt": "2026-12-11T04:00:00Z",
          "profileTier": "tier0",
          "requestedTasks": [":test"],
          "buildOutcome": "FAILED",
          "host": {
            "os": "Mac OS X",
            "osVersion": "14.5",
            "arch": "aarch64",
            "availableProcessors": 8,
            "jvmVersion": "17.0.5",
            "hostLoadAverage": 2.15
          },
          "git": {
            "available": true,
            "headSha": "deadbeef",
            "branch": "main",
            "dirty": false
          },
          "tasks": [
            {
              "order": 0,
              "taskPath": ":test",
              "startMs": 1000,
              "durationMs": 450,
              "outcome": "FAILED",
              "failureSummary": "Test failed",
              "exceptionChain": [{"type": "java.lang.AssertionError", "message": "boom"}]
            }
          ],
          "testLaunches": [
            {
              "taskPath": ":test",
              "jdkVersion": "17",
              "jdkHome": "/Library/Java/17",
              "executable": "/Library/Java/17/bin/java",
              "jvmArgs": ["-Xmx512m", "-Dapi.token=sha256:abcd"],
              "classpath": [
                {"path": "/tmp/app.jar", "kind": "file", "sha256": "sha256:1234", "sizeBytes": 42}
              ],
              "systemProperties": {"user.timezone": "UTC", "db.password": "sha256:9999"},
              "envVars": {"HOME": "sha256:8888"},
              "workingDir": "/repo",
              "maxParallelForks": 1,
              "forkEvery": 0
            }
          ],
          "testRuns": [
            {
              "order": 0,
              "taskPath": ":test",
              "className": "com.example.RaceTest",
              "methodName": "testRace",
              "displayName": "testRace()",
              "outcome": "FAILED",
              "startMs": 1100,
              "durationMs": 30,
              "fork": "Gradle Test Executor 1",
              "failureMessage": "expected 2 but got 1",
              "failureStack": ["com.example.RaceTest.testRace(RaceTest.java:42)"],
              "exceptionChain": [{"type": "org.opentest4j.AssertionFailedError", "message": "expected 2"}]
            }
          ],
          "failures": [
            {
              "kind": "test_failure",
              "taskPath": ":test",
              "className": "com.example.RaceTest",
              "methodName": "testRace",
              "fork": "Gradle Test Executor 1",
              "summary": "expected 2 but got 1",
              "exceptionChain": [{"type": "org.opentest4j.AssertionFailedError", "message": "expected 2"}]
            }
          ],
          "tier1EventsPath": null,
          "tier2SketchPath": "build/reports/rewind/sync-sketch-v1.json",
          "truncation": {
            "tasksDropped": 0,
            "testLaunchesDropped": 0,
            "testRunsDropped": 0,
            "failuresDropped": 0
          }
        }"#;

        let capsule = CapsuleV1::from_json_str(raw).unwrap();
        assert_eq!(capsule.schema_version, CAPSULE_SCHEMA_VERSION);
        assert_eq!(capsule.host.available_processors, Some(8));
        assert_eq!(capsule.test_launches.len(), 1);
        assert_eq!(capsule.test_launches[0].classpath[0].size_bytes, Some(42));
        assert_eq!(capsule.test_runs[0].method_name, "testRace");
        assert_eq!(
            capsule.tier2_sketch_path.as_deref(),
            Some("build/reports/rewind/sync-sketch-v1.json")
        );

        let wrong = raw.replace("rewind-capsule/v1", "rewind-capsule/v99");
        assert!(CapsuleV1::from_json_str(&wrong).is_err());
    }

    #[test]
    fn find_latest_capsule_walks_subprojects_skips_ignored_and_picks_newest() {
        let dir = tempdir().unwrap();
        let root = dir.path();

        // Ignored directories should never be returned even if newer.
        let ignored = root.join(".git/build/reports/rewind");
        fs::create_dir_all(&ignored).unwrap();
        fs::write(ignored.join("capsule-v1.json"), "{}").unwrap();

        let root_cap = root.join("build/reports/rewind/capsule-v1.json");
        fs::create_dir_all(root_cap.parent().unwrap()).unwrap();
        fs::write(&root_cap, "{}").unwrap();

        thread::sleep(Duration::from_millis(25));

        let sub_cap = root.join("services/api/build/reports/rewind/capsule-v1.json");
        fs::create_dir_all(sub_cap.parent().unwrap()).unwrap();
        fs::write(&sub_cap, "{}").unwrap();

        let latest = find_latest_capsule(root).unwrap();
        assert_eq!(latest, Some(sub_cap));
    }

    #[test]
    fn find_latest_capsule_discovers_v2_capsules_and_env_dir_by_mtime() {
        let dir = tempdir().unwrap();
        let root = dir.path();

        let v1_cap = root.join("build/reports/rewind/capsule-v1.json");
        fs::create_dir_all(v1_cap.parent().unwrap()).unwrap();
        fs::write(&v1_cap, "{}").unwrap();
        assert_eq!(
            find_latest_capsule_with_env(root, None).unwrap(),
            Some(v1_cap.clone())
        );

        thread::sleep(Duration::from_millis(25));

        let v2_cap = root.join(".rewind/capsules/cap-123/capsule-v2.bin");
        fs::create_dir_all(v2_cap.parent().unwrap()).unwrap();
        fs::write(&v2_cap, b"RWCAP002").unwrap();
        assert_eq!(
            find_latest_capsule_with_env(root, None).unwrap(),
            Some(v2_cap.clone())
        );

        thread::sleep(Duration::from_millis(25));

        // Newer v1 beats older v2 by mtime.
        fs::write(&v1_cap, "{\"updated\":true}").unwrap();
        assert_eq!(
            find_latest_capsule_with_env(root, None).unwrap(),
            Some(v1_cap)
        );

        thread::sleep(Duration::from_millis(25));

        // Explicit env capsule dir overrides when newer.
        let env_dir = tempdir().unwrap();
        let env_v2 = env_dir.path().join("nested/capsule-v2.bin");
        fs::create_dir_all(env_v2.parent().unwrap()).unwrap();
        fs::write(&env_v2, b"RWCAP002").unwrap();
        assert_eq!(
            find_latest_capsule_with_env(root, Some(env_dir.path())).unwrap(),
            Some(env_v2.clone())
        );

        // Also supports pointing directly to a capsule file.
        assert_eq!(
            find_latest_capsule_with_env(&root.join("missing"), Some(&env_v2)).unwrap(),
            Some(env_v2)
        );
    }

    #[test]
    fn normalize_os_name_handles_variants() {
        assert_eq!(normalize_os_name("Mac OS X"), "macos");
        assert_eq!(normalize_os_name("macos"), "macos");
        assert_eq!(normalize_os_name("Darwin"), "macos");
        assert_eq!(normalize_os_name("Linux"), "linux");
        assert_eq!(normalize_os_name("Windows 11"), "windows");
        assert_eq!(normalize_os_name(" FreeBSD "), "freebsd");
    }

    #[test]
    fn hash_classpath_entry_hashes_files_dirs_and_missing() {
        let dir = tempdir().unwrap();
        let file_path = dir.path().join("lib.jar");
        fs::write(&file_path, b"jar-bytes").unwrap();
        let h_file = hash_classpath_entry(&file_path).unwrap().unwrap();
        assert!(h_file.starts_with("sha256:"));

        let classes_dir = dir.path().join("classes");
        fs::create_dir_all(classes_dir.join("com/example")).unwrap();
        fs::write(classes_dir.join("com/example/B.class"), b"bbb").unwrap();
        fs::write(classes_dir.join("com/example/A.class"), b"aaaa").unwrap();

        let mut expected = Sha256::new();
        expected.update(b"com/example/A.class\04\0aaaa\0");
        expected.update(b"com/example/B.class\03\0bbb\0");
        let expected_str = format!("sha256:{}", hex::encode(expected.finalize()));
        assert_eq!(
            hash_classpath_entry(&classes_dir).unwrap().as_deref(),
            Some(expected_str.as_str())
        );

        assert_eq!(
            hash_classpath_entry(&dir.path().join("nonexistent.jar")).unwrap(),
            None
        );
    }

    #[test]
    fn compare_capsule_env_checks_os_jdk_cpus_and_every_classpath_entry() {
        let dir = tempdir().unwrap();
        let jar1 = dir.path().join("a.jar");
        let jar2 = dir.path().join("b.jar");
        let jar_missing = dir.path().join("missing.jar");
        fs::write(&jar1, b"local-a").unwrap();
        fs::write(&jar2, b"local-b").unwrap();

        let jar1_hash = hash_classpath_entry(&jar1).unwrap().unwrap();
        let capsule = CapsuleV1 {
            schema_version: CAPSULE_SCHEMA_VERSION.to_string(),
            created_at: "2026-12-11T00:00:00Z".to_string(),
            profile_tier: Some("tier0".to_string()),
            requested_tasks: vec![":test".to_string()],
            build_outcome: Some("FAILED".to_string()),
            host: CapsuleHostInfo {
                os: "Mac OS X".to_string(),
                os_version: None,
                arch: None,
                available_processors: Some(8),
                jvm_version: Some("17.0.5".to_string()),
                host_load_average: None,
            },
            git: None,
            tasks: vec![],
            test_launches: vec![CapsuleTestLaunch {
                task_path: ":test".to_string(),
                jdk_version: Some("17".to_string()),
                classpath: vec![
                    CapsuleClasspathEntry {
                        path: jar1.display().to_string(),
                        kind: Some("file".to_string()),
                        sha256: Some(jar1_hash),
                        size_bytes: Some(7),
                    },
                    CapsuleClasspathEntry {
                        path: jar2.display().to_string(),
                        kind: Some("file".to_string()),
                        sha256: Some("sha256:deadbeef".to_string()),
                        size_bytes: Some(7),
                    },
                    CapsuleClasspathEntry {
                        path: jar_missing.display().to_string(),
                        kind: Some("file".to_string()),
                        sha256: Some("sha256:cafebabe".to_string()),
                        size_bytes: Some(10),
                    },
                ],
                ..Default::default()
            }],
            test_runs: vec![],
            failures: vec![],
            tier1_events_path: None,
            tier2_sketch_path: None,
            truncation: None,
        };

        // Matching OS (normalized), major-only "17" vs "17.0.9", matching CPUs, but 2 classpath mismatches
        let local = LocalEnvSnapshot {
            os: "darwin".to_string(),
            available_processors: Some(8),
            jdk_version: Some("17.0.9".to_string()),
            classpath_hashes: BTreeMap::new(),
        };
        let cmp = compare_capsule_env_with_local(&capsule, &local, true);
        assert!(!cmp.matches);
        assert_eq!(cmp.classpath_checked, 3);
        assert_eq!(cmp.classpath_missing, vec![jar_missing.display().to_string()]);
        assert_eq!(cmp.classpath_mismatched, vec![jar2.display().to_string()]);
        assert!(cmp.mismatches.iter().any(|m| m.starts_with("classpathHashMismatch:")));
        assert!(cmp.mismatches.iter().any(|m| m.starts_with("classpathMissing:")));
        assert!(!cmp.mismatches.iter().any(|m| m.starts_with("osMismatch:")));
        assert!(!cmp.mismatches.iter().any(|m| m.starts_with("jdkMismatch:")));

        // Patch mismatch ("17.0.5" vs "17.0.12") and OS/CPU mismatch
        let mut exact_jdk_capsule = capsule.clone();
        exact_jdk_capsule.test_launches[0].jdk_version = Some("17.0.5".to_string());
        let other_local = LocalEnvSnapshot {
            os: "linux".to_string(),
            available_processors: Some(4),
            jdk_version: Some("17.0.12".to_string()),
            classpath_hashes: BTreeMap::new(),
        };
        let cmp2 = compare_capsule_env_with_local(&exact_jdk_capsule, &other_local, false);
        assert!(!cmp2.matches);
        assert!(cmp2.mismatches.iter().any(|m| m.starts_with("osMismatch:")));
        assert!(cmp2.mismatches.iter().any(|m| m.starts_with("cpuMismatch:")));
        assert!(cmp2.mismatches.iter().any(|m| m.starts_with("jdkMismatch:")));
    }

    #[test]
    fn compare_capsule_env_ignores_recorded_missing_classpath_entries() {
        let dir = tempdir().unwrap();
        let jar1 = dir.path().join("a.jar");
        fs::write(&jar1, b"local-a").unwrap();
        let jar1_hash = hash_classpath_entry(&jar1).unwrap().unwrap();
        let no_source_resources = dir.path().join("build/resources/main");
        let empty_missing_dir = dir.path().join("build/generated/missing");

        let capsule = CapsuleV1 {
            schema_version: CAPSULE_SCHEMA_VERSION.to_string(),
            created_at: "2026-12-11T00:00:00Z".to_string(),
            profile_tier: Some("tier0".to_string()),
            requested_tasks: vec![":test".to_string()],
            build_outcome: Some("FAILED".to_string()),
            host: CapsuleHostInfo {
                os: "linux".to_string(),
                os_version: None,
                arch: None,
                available_processors: Some(4),
                jvm_version: Some("17.0.5".to_string()),
                host_load_average: None,
            },
            git: None,
            tasks: vec![],
            test_launches: vec![CapsuleTestLaunch {
                task_path: ":test".to_string(),
                jdk_version: Some("17".to_string()),
                classpath: vec![
                    CapsuleClasspathEntry {
                        path: jar1.display().to_string(),
                        kind: Some("file".to_string()),
                        sha256: Some(jar1_hash),
                        size_bytes: Some(7),
                    },
                    CapsuleClasspathEntry {
                        path: no_source_resources.display().to_string(),
                        kind: Some("missing".to_string()),
                        sha256: None,
                        size_bytes: None,
                    },
                    CapsuleClasspathEntry {
                        path: empty_missing_dir.display().to_string(),
                        kind: Some("directory".to_string()),
                        sha256: Some(String::new()),
                        size_bytes: Some(0),
                    },
                ],
                ..Default::default()
            }],
            test_runs: vec![],
            failures: vec![],
            tier1_events_path: None,
            tier2_sketch_path: None,
            truncation: None,
        };
        let local = LocalEnvSnapshot {
            os: "linux".to_string(),
            available_processors: Some(4),
            jdk_version: Some("17.0.9".to_string()),
            classpath_hashes: BTreeMap::new(),
        };
        let cmp = compare_capsule_env_with_local(&capsule, &local, true);
        assert!(cmp.matches, "expected match, got mismatches={:?}", cmp.mismatches);
        assert!(cmp.classpath_missing.is_empty());
        assert!(cmp.mismatches.is_empty());
    }

    #[test]
    fn sync_sketch_derives_edges_and_extracts_near_failure_sites() {
        let raw = r#"{
          "schemaVersion": "rewind-sync-sketch/v1",
          "target": "com.example.RaceTest#testRace",
          "failureSeq": 100,
          "windowSize": 20,
          "droppedEvents": 3,
          "events": [
            {"seq": 10, "logicalClock": 1, "tid": "T0", "kind": "LOCK_ACQUIRE", "resource": "OLD_LOCK", "loc": "Old.java:5"},
            {"seq": 85, "logicalClock": 8, "tid": "T0", "kind": "LOCK_ACQUIRE", "resource": "M1", "loc": "A.java:10"},
            {"seq": 86, "logicalClock": 9, "tid": "T0", "kind": "LOCK_ACQUIRE", "resource": "M2", "loc": "A.java:11"},
            {"seq": 87, "logicalClock": 10, "tid": "T0", "kind": "LOCK_RELEASE", "resource": "M2", "loc": "A.java:12"},
            {"seq": 88, "logicalClock": 11, "tid": "T0", "kind": "LOCK_RELEASE", "resource": "M1", "loc": "A.java:13"},
            {"seq": 90, "logicalClock": 12, "tid": "T1", "kind": "LOCK_ACQUIRE", "resource": "M1", "loc": "B.java:20"},
            {"seq": 92, "logicalClock": 13, "tid": "T0", "kind": "EXECUTOR_ENQUEUE", "resource": "pool-1", "loc": "A.java:30", "taskId": "task-7"},
            {"seq": 95, "logicalClock": 14, "tid": "T2", "kind": "EXECUTOR_DEQUEUE", "resource": "pool-1", "loc": "Worker.java:40", "taskId": "task-7"}
          ],
          "edges": []
        }"#;

        let sketch = SyncSketchV1::from_json_str(raw).unwrap();
        assert_eq!(sketch.near_failure_events(20).len(), 7);
        let sites = sketch.near_failure_sites(20);
        assert!(sites.contains(&"A.java:10".to_string()));
        assert!(sites.contains(&"B.java:20".to_string()));
        assert!(sites.contains(&"M1".to_string()));
        assert!(!sites.contains(&"Old.java:5".to_string()));

        let edges = sketch.derive_ordering_edges();
        assert!(edges
            .iter()
            .any(|e| e.edge_kind == "lock_order" && e.resource.as_deref() == Some("M1->M2")));
        assert!(edges
            .iter()
            .any(|e| e.edge_kind == "lock_handoff" && e.resource.as_deref() == Some("M1")));
        assert!(edges
            .iter()
            .any(|e| e.edge_kind == "executor_handoff" && e.resource.as_deref() == Some("task-7")));
    }

    #[test]
    fn release_and_classpath_cache() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("release");
        fs::write(&file, "IMPLEMENTOR_VERSION=vendor\nJAVA_VERSION=\"21.0.2\"").unwrap();
        assert_eq!(release_version(dir.path()).as_deref(), Some("21.0.2"));
        let hash = hash_classpath_entry(&file).unwrap().unwrap();
        assert_eq!(hash_classpath_entry(&file).unwrap().unwrap(), hash);
        fs::write(&file, "IMPLEMENTOR_VERSION=17").unwrap();
        assert_eq!(release_version(dir.path()).as_deref(), Some("17"));
        assert_ne!(hash_classpath_entry(&file).unwrap().unwrap(), hash);
    }

    #[test]
    fn load_capsule_file_round_trips_all_formats_and_names_formats_on_bad_input() {
        use crate::capsule_v2::{CapsuleV2, FailureAnchor};
        let dir = tempdir().unwrap();
        let load = |name: &str, bytes: &[u8]| {
            let p = dir.path().join(name);
            fs::write(&p, bytes).unwrap();
            load_capsule_file(&p)
        };

        let v1 = r#"{"schemaVersion":"rewind-capsule/v1","createdAt":"t","host":{"os":"Linux"}}"#;
        match load("v1.json", v1.as_bytes()).unwrap() {
            LoadedCapsule::V1(c) => {
                assert_eq!(c, CapsuleV1::from_json_str(v1).unwrap());
                assert_eq!(c.host.os, "Linux");
            }
            other => panic!("expected V1, got {}", other.format_name()),
        }

        let bazel = serde_json::json!({
            "schemaVersion": "rewind-bazel-capsule/v1", "timestampUtc": "t",
            "testTarget": "//pkg:test", "testWorkspace": null, "runtime": "jvm", "seed": 1,
            "strategy": "pct", "exitCode": 1, "program": "java", "args": [], "injectedArgs": [],
            "envKeys": [], "redactedEnv": {}, "stdoutExcerpt": "", "stderrExcerpt": "boom",
            "reproduceCommand": "bazel test //pkg:test"
        });
        match load("bz.json", bazel.to_string().as_bytes()).unwrap() {
            LoadedCapsule::Bazel(b) => assert_eq!(b.test_target.as_deref(), Some("//pkg:test")),
            other => panic!("expected Bazel, got {}", other.format_name()),
        }

        let v2 = CapsuleV2 {
            failure_anchor: FailureAnchor {
                target_id: "com.acme.FooTest#bar".into(),
                exception_class: "java.lang.AssertionError".into(),
                message: "boom".into(),
                stack_frames: vec!["com.acme.FooTest.bar(FooTest.java:9)".into()],
                ..Default::default()
            },
            ..Default::default()
        };
        let encoded = v2.encode_binary();
        let loaded = load("v2.bin", &encoded[..]).unwrap();
        assert_eq!(loaded.format_name(), "rewind-capsule-v2");
        assert_eq!(loaded, LoadedCapsule::V2(v2));

        let mut bad = vec![
            ("truncated.bin", encoded[..encoded.len() - 7].to_vec(), "rewind-capsule-v2"),
            ("magic-only.bin", b"RWCAP0".to_vec(), "truncated"),
            ("schema.json", br#"{"schemaVersion":"rewind-capsule/v9"}"#.to_vec(), "rewind-capsule/v9"),
            ("noschema.json", br#"{"host":{}}"#.to_vec(), "schemaVersion"),
            ("garbage.bin", vec![0xff, 0xfe, 0x00, 0x81, 0x9c, 0x01, 0x02, 0x03, 0x04], "RWCAP002"),
            ("text.txt", b"AssertionError: boom".to_vec(), "not a JSON document"),
        ];
        let mut corrupt = encoded.clone();
        corrupt[40] ^= 0x5a;
        bad.push(("corrupt.bin", corrupt, "SHA-256 footer mismatch"));
        for (name, bytes, needle) in bad {
            let err = format!("{:#}", load(name, &bytes[..]).unwrap_err());
            assert!(err.contains(needle), "{name}: {err}");
            assert!(!err.to_ascii_lowercase().contains("utf-8"), "{name}: {err}");
            assert!(
                err.contains("accepted formats") || err.contains("RWCAP002"),
                "{name} must name the formats: {err}"
            );
        }
    }
}
