/// Gradle failure parsing shared by `diagnose` and `why-failed` (deepest concrete cause,
/// console failure blocks, compiler errors, worker exits).
pub mod failure;

use crate::prng::SplitMix64;
use anyhow::{bail, Context, Result};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Instant;

#[derive(Clone, Debug, Deserialize)]
pub struct GradleCheckBuildParams {
    pub project_dir: String,
    pub tasks: Vec<String>,
    #[serde(default = "default_seeds")]
    pub seeds: u64,
    #[serde(default)]
    pub base_seed: u64,
    #[serde(default)]
    pub gradle_args: Vec<String>,
    #[serde(default)]
    pub output_files: Vec<String>,
    #[serde(default)]
    pub stop_on_conflict: Option<bool>,
    #[serde(default)]
    pub pairwise: bool,
    #[serde(default)]
    pub parallel_clones: bool,
    #[serde(default)]
    pub jobs: Option<usize>,
    #[serde(default)]
    pub snapshot: crate::snapshot::SnapshotRunConfig,
    #[serde(default)]
    pub vm_offline: bool,
    #[serde(default)]
    pub targeted: bool,
}

/// How check-build provides the task-order plugin and treats stale outputs. The default injects
/// the rewind init script found by [`resolve_rewind_gradle_init_script`] when the build does not
/// apply `dev.rewind.jvm`, and cleans outputs left by earlier seeds. Deserializes from the same
/// arguments object as [`GradleCheckBuildParams`].
#[derive(Clone, Debug, Default, Deserialize)]
pub struct CheckBuildOptions {
    /// Explicit rewind init script (`rewind-init.gradle.kts`) injected with `-I` so the build
    /// records `task-order.txt` without applying `dev.rewind.jvm` itself.
    #[serde(default)]
    pub init_script: Option<String>,
    /// Never inject a rewind init script (rely on the build applying `dev.rewind.jvm`).
    #[serde(default)]
    pub no_init_script: bool,
    /// Init script used only when neither `init_script`, the build itself, nor
    /// [`resolve_rewind_gradle_init_script`] provides the plugin (the CLI extracts its embedded copy).
    #[serde(skip)]
    pub init_script_fallback: Option<String>,
    /// Keep outputs left by earlier seeds (do not pass `-Prewind.cleanStaleOutputs=true`).
    #[serde(default)]
    pub keep_stale_outputs: bool,
}

impl Default for GradleCheckBuildParams {
    fn default() -> Self {
        Self {
            project_dir: String::new(),
            tasks: Vec::new(),
            seeds: default_seeds(),
            base_seed: 0,
            gradle_args: Vec::new(),
            output_files: Vec::new(),
            stop_on_conflict: None,
            pairwise: false,
            parallel_clones: false,
            jobs: None,
            snapshot: crate::snapshot::SnapshotRunConfig::default(),
            vm_offline: false,
            targeted: false,
        }
    }
}

fn default_seeds() -> u64 {
    10
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct ConflictingTaskPair {
    pub earlier_in_pass: String,
    pub later_in_pass: String,
    pub pass_count: usize,
    pub fail_count: usize,
    /// Paths both tasks touch, from the plugin's overlap audit (`hermeticity-report.json`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub shared_paths: Vec<String>,
    /// Overlap kind from that audit, e.g. `write_write_overlap`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overlap_kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overlap_remediation: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct GradleFailureSummary {
    pub seed: u64,
    pub exit_code: i32,
    pub duration_ms: u64,
    pub task_order: Vec<String>,
    pub error_excerpt: String,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub output_hashes: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct GradlePassingSummary {
    pub seed: u64,
    pub exit_code: i32,
    pub duration_ms: u64,
    pub task_order: Vec<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub output_hashes: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct GradleCheckBuildReport {
    pub total_seeds: usize,
    pub passed: usize,
    pub failed: usize,
    pub output_variants: usize,
    pub unique_task_orders: usize,
    pub total_duration_ms: u64,
    pub first_failure: Option<GradleFailureSummary>,
    pub first_passing: Option<GradlePassingSummary>,
    pub conflicting_task_pairs: Vec<ConflictingTaskPair>,
    pub diagnosis: String,
    /// Machine-readable verdict; `not_verified` and `harness_error` mean nothing was verified.
    pub status: CheckBuildStatus,
    /// True iff at least one seed recorded a task order (`task-order.txt`).
    pub task_order_verified: bool,
    /// Where the task-order plugin came from: `build`, `init_script:<path>`, or `none`.
    pub plugin_source: String,
    /// Run without the rewind init script and `-Prewind.*` properties, made when every seed
    /// failed without recording a task order.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub control_run: Option<GradleControlRun>,
    /// Largest number of stale declared outputs the plugin deleted before one seed
    /// (`# rewind cleanedStaleOutputs=<n>` in `task-order.txt`); `None` when no seed reported it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stale_outputs_cleaned: Option<u64>,
    /// Requested `output_files` that no passing seed produced (nothing was compared for them).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub missing_outputs: Vec<String>,
    /// Content-level explanation of each output path that had more than one variant.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub output_diffs: Vec<OutputDiffExplanation>,
}

/// Why two saved variants of one `output_files` path differ (from `artifact_diff`).
#[derive(Clone, Debug, Serialize)]
pub struct OutputDiffExplanation {
    pub path: String,
    /// Saved copy of the first variant (under `<project>/.rewind/check-build/variants/`).
    pub variant_a: String,
    /// Saved copy of the first variant that differs from `variant_a`.
    pub variant_b: String,
    pub seeds_a: Vec<u64>,
    pub seeds_b: Vec<u64>,
    /// True when two seeds with the identical task order produced different bytes for `path`.
    pub same_order_differs: bool,
    pub categories: Vec<String>,
    pub entries: Vec<OutputDiffEntry>,
    pub remediations: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct OutputDiffEntry {
    pub path: String,
    pub kind: String,
    pub detail: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckBuildStatus {
    /// Every seed passed with a recorded task order and at most one output variant.
    Clean,
    /// Pass/fail or output variants separate along task order.
    OrderDependent,
    /// Outputs differ between seeds that ran the identical task order.
    NondeterministicOutput,
    /// Every seed failed (and, when a control run was made, the build fails without rewind too).
    AllFailed,
    /// No seed recorded a task order: no permutation was verified.
    NotVerified,
    /// The build passes without rewind but fails with the injected init script.
    HarnessError,
}

impl CheckBuildStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Clean => "clean",
            Self::OrderDependent => "order_dependent",
            Self::NondeterministicOutput => "nondeterministic_output",
            Self::AllFailed => "all_failed",
            Self::NotVerified => "not_verified",
            Self::HarnessError => "harness_error",
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct GradleControlRun {
    pub exit_code: i32,
    pub duration_ms: u64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error_excerpt: String,
}

#[derive(Clone, Debug)]
pub struct SeedBuildOutcome {
    pub seed: u64,
    pub exit_code: i32,
    pub duration_ms: u64,
    pub task_order: Vec<String>,
    pub error_excerpt: String,
    pub output_hashes: BTreeMap<String, String>,
}

/// Parse `build/reports/rewind/task-order.txt`, skipping comments (`#`) and blank lines.
/// Each line is `<taskPath>` or `<taskPath>\t<result>`.
pub fn parse_task_order_text(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(|line| line.split_whitespace().next())
        .map(ToString::to_string)
        .collect()
}

/// Value of a `# rewind <key>=<value>` header token in `task-order.txt`, if present.
pub fn parse_task_order_header_value<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines()
        .map(str::trim)
        .filter_map(|line| line.strip_prefix('#'))
        .flat_map(str::split_whitespace)
        .find_map(|tok| {
            tok.strip_prefix(key)
                .and_then(|rest| rest.strip_prefix('='))
        })
}

/// `cleanedStaleOutputs` reported by the plugin when `-Prewind.cleanStaleOutputs=true` was honoured.
pub fn parse_task_order_cleaned_stale_outputs(text: &str) -> Option<u64> {
    parse_task_order_header_value(text, "cleanedStaleOutputs").and_then(|v| v.parse().ok())
}

enum DirTreeEntry {
    Dir,
    Symlink(Vec<u8>),
    File { digest: [u8; 32], exec_bits: u32 },
    Other,
}

/// Hash of a directory tree: sorted component paths, entry type tags (dir/symlink/file),
/// raw symlink targets, regular-file content digests, and executable bits (no timestamps).
fn hash_output_dir_tree(root: &Path) -> Result<String> {
    let mut collected: Vec<(Vec<Vec<u8>>, DirTreeEntry)> = Vec::new();
    let mut stack: Vec<(PathBuf, Vec<Vec<u8>>)> = vec![(root.to_path_buf(), Vec::new())];
    while let Some((dir, prefix)) = stack.pop() {
        let entries =
            fs::read_dir(&dir).with_context(|| format!("failed to list {}", dir.display()))?;
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            let ft = entry.file_type()?;
            let mut rel_comps = prefix.clone();
            rel_comps.push(entry.file_name().as_encoded_bytes().to_vec());
            if ft.is_dir() {
                collected.push((rel_comps.clone(), DirTreeEntry::Dir));
                stack.push((path, rel_comps));
            } else if ft.is_symlink() {
                let target = fs::read_link(&path)
                    .with_context(|| format!("failed to read symlink {}", path.display()))?;
                let raw_target = target.as_os_str().as_encoded_bytes().to_vec();
                collected.push((rel_comps, DirTreeEntry::Symlink(raw_target)));
            } else if ft.is_file() {
                let (digest, exec_bits) = crate::hash::hash_file_sha256_and_exec_bits(&path)?;
                collected.push((rel_comps, DirTreeEntry::File { digest, exec_bits }));
            } else {
                collected.push((rel_comps, DirTreeEntry::Other));
            }
        }
    }
    collected.sort_by(|a, b| a.0.cmp(&b.0));

    let mut hasher = Sha256::new();
    hasher.update(b"rewind-dir-tree-v2\0");
    for (comps, kind) in collected {
        let count = u32::try_from(comps.len()).unwrap_or(u32::MAX);
        hasher.update(count.to_le_bytes());
        for comp in &comps {
            hasher.update((comp.len() as u64).to_le_bytes());
            hasher.update(comp);
        }
        match kind {
            DirTreeEntry::Dir => {
                hasher.update(b"D\0");
            }
            DirTreeEntry::Symlink(raw_target) => {
                hasher.update(b"L\0");
                hasher.update((raw_target.len() as u64).to_le_bytes());
                hasher.update(&raw_target);
            }
            DirTreeEntry::File { digest, exec_bits } => {
                hasher.update(b"F\0");
                hasher.update(exec_bits.to_le_bytes());
                hasher.update(digest);
            }
            DirTreeEntry::Other => {
                hasher.update(b"O\0");
            }
        }
    }
    Ok(format!("sha256-tree:{}", hex::encode(hasher.finalize())))
}

/// Resolve a user-supplied output path relative to `root`, rejecting empty strings,
/// absolute paths, parent traversal (`..`), and symlinks escaping `root`.
fn validate_relative_output_path(root: &Path, rel: &str) -> Result<PathBuf> {
    if rel.trim().is_empty() {
        bail!("output_files entry must not be empty");
    }
    let rel_path = Path::new(rel);
    if rel_path.is_absolute() {
        bail!("output_files entry '{rel}' must be a relative path within the project directory");
    }
    for comp in rel_path.components() {
        match comp {
            Component::Normal(_) | Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!(
                    "output_files entry '{rel}' must stay within the project directory (path traversal is not allowed)"
                );
            }
        }
    }
    let joined = root.join(rel_path);
    if joined.exists() || fs::symlink_metadata(&joined).is_ok() {
        let canon_root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let canon_joined = fs::canonicalize(&joined).with_context(|| {
            format!(
                "output_files entry '{}' could not be resolved within '{}'",
                rel,
                root.display()
            )
        })?;
        if !canon_joined.starts_with(&canon_root) {
            bail!(
                "output_files entry '{rel}' resolves outside project directory '{}'",
                canon_root.display()
            );
        }
    }
    Ok(joined)
}

/// Hash each requested output: `sha256:<hex>` (or `sha256:<hex>:exec=<oct>` when
/// executable) for a regular file, `sha256-symlink:<hex>` for a symlink, `sha256-tree:<hex>` for
/// a directory (an empty directory is a value), `missing` when the path does not exist.
pub(crate) fn hash_output_files(project_dir: &Path, output_files: &[String]) -> Result<BTreeMap<String, String>> {
    let mut hashes = BTreeMap::new();
    for rel in output_files {
        let p = validate_relative_output_path(project_dir, rel)?;
        let val = match fs::symlink_metadata(&p) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => "missing".to_string(),
            Err(e) => {
                return Err(e).with_context(|| format!("failed to inspect output {}", p.display()));
            }
            Ok(meta) if meta.file_type().is_symlink() => {
                let target = fs::read_link(&p)
                    .with_context(|| format!("failed to read output symlink {}", p.display()))?;
                let raw = target.as_os_str().as_encoded_bytes();
                let mut hasher = Sha256::new();
                hasher.update(b"rewind-symlink-v1\0");
                hasher.update((raw.len() as u64).to_le_bytes());
                hasher.update(raw);
                format!("sha256-symlink:{}", hex::encode(hasher.finalize()))
            }
            Ok(meta) if meta.is_file() => {
                let (digest, exec_bits) = crate::hash::hash_file_sha256_and_exec_bits(&p)?;
                let hex_digest = hex::encode(digest);
                if exec_bits != 0 {
                    format!("sha256:{hex_digest}:exec={exec_bits:03o}")
                } else {
                    format!("sha256:{hex_digest}")
                }
            }
            Ok(meta) if meta.is_dir() => hash_output_dir_tree(&p)?,
            Ok(_) => bail!("unsupported non-regular output entry {}", p.display()),
        };
        hashes.insert(rel.clone(), val);
    }
    Ok(hashes)
}

/// Returns `true` when a Gradle log line is generic summary/help boilerplate that carries no
/// task- or cause-specific failure identity.
pub(crate) fn is_gradle_boilerplate_line(line: &str) -> bool {
    let collapsed = line.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return true;
    }
    let without_bullet = collapsed
        .trim_start_matches(['>', '*'])
        .trim_start();

    if collapsed == "BUILD FAILED"
        || collapsed.starts_with("BUILD FAILED in ")
        || collapsed == "BUILD SUCCESSFUL"
        || collapsed.starts_with("BUILD SUCCESSFUL in ")
        || collapsed == "FAILURE: Build failed with an exception."
        || matches!(
            collapsed.as_str(),
            "* Where:" | "* What went wrong:" | "* Try:" | "* Exception is:"
        )
    {
        return true;
    }

    if without_bullet.starts_with("Run with --stacktrace")
        || without_bullet.starts_with("Run with --info")
        || without_bullet.starts_with("Run with --debug")
        || without_bullet.starts_with("Run with --scan")
        || without_bullet.starts_with("Get more help at ")
        || without_bullet.starts_with("See https://docs.gradle.org/")
        || without_bullet.starts_with("For more on this, please refer to https://docs.gradle.org/")
    {
        return true;
    }

    if collapsed.starts_with("Deprecated Gradle features were used in this build")
        || collapsed.starts_with("You can use '--warning-mode all'")
        || collapsed.starts_with("Starting a Gradle Daemon")
        || collapsed.starts_with("Daemon will be stopped at the end of the build")
        || collapsed.starts_with("To honour the JVM settings for this build")
        || collapsed.starts_with("[rewind-diagnose] Failure report:")
        || collapsed == "Reusing configuration cache."
        || collapsed == "Configuration cache entry stored."
        || collapsed == "Configuration cache entry reused."
        || collapsed.starts_with("Calculating task graph as ")
        || collapsed == "0 problems were found storing the configuration cache."
        || collapsed == "0 problems were found reusing the configuration cache."
    {
        return true;
    }

    if let Some((first, rest)) = collapsed.split_once(' ') {
        if !first.is_empty()
            && first.bytes().all(|b| b.is_ascii_digit())
            && (rest.starts_with("actionable task:") || rest.starts_with("actionable tasks:"))
        {
            return true;
        }
    }

    false
}

/// Normalize a Gradle build failure excerpt after stripping summary/boilerplate lines.
/// Returns `None` when no substantive failure lines remain.
pub(crate) fn normalize_build_failure_identity(excerpt: &str) -> Option<String> {
    let normalized_lines: Vec<String> = excerpt
        .lines()
        .filter(|line| !is_gradle_boilerplate_line(line))
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|line| !line.is_empty())
        .collect();
    if normalized_lines.is_empty() {
        None
    } else {
        Some(normalized_lines.join("\n"))
    }
}

fn tail_excerpt_from_lines(lines: &[&str]) -> String {
    let tail = if lines.len() > 40 {
        &lines[lines.len() - 40..]
    } else {
        lines
    };
    let joined = tail.join("\n");
    tail_on_char_boundary(&joined, 2000).to_string()
}

pub(crate) fn build_error_excerpt(stdout: &[u8], stderr: &[u8]) -> String {
    let err_str = String::from_utf8_lossy(stderr);
    let out_str = String::from_utf8_lossy(stdout);
    let err_substantive: Vec<&str> = err_str
        .lines()
        .filter(|l| !is_gradle_boilerplate_line(l))
        .collect();
    if !err_substantive.is_empty() {
        return tail_excerpt_from_lines(&err_substantive);
    }
    let out_substantive: Vec<&str> = out_str
        .lines()
        .filter(|l| !is_gradle_boilerplate_line(l))
        .collect();
    if !out_substantive.is_empty() {
        return tail_excerpt_from_lines(&out_substantive);
    }

    let raw_source = if !err_str.trim().is_empty() {
        err_str.as_ref()
    } else {
        out_str.as_ref()
    };
    let raw_lines: Vec<&str> = raw_source.lines().collect();
    tail_excerpt_from_lines(&raw_lines)
}

/// Last `max_bytes` bytes of `s`, moved forward to the next UTF-8 character boundary.
fn tail_on_char_boundary(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut start = s.len() - max_bytes;
    while !s.is_char_boundary(start) {
        start += 1;
    }
    &s[start..]
}

const REWIND_INIT_SCRIPT_NAME: &str = "rewind-init.gradle.kts";

/// Plugin jar locations `rewind-init.gradle.kts` tries, relative to its own directory.
const INIT_SCRIPT_RELATIVE_PLUGIN_JARS: [&str; 3] = [
    "../lib/rewind-gradle-plugin.jar",
    "../libs/rewind-gradle-plugin-0.1.0.jar",
    "../../../build/libs/rewind-gradle-plugin-0.1.0.jar",
];

/// Inputs of [`resolve_rewind_gradle_init_script_with`], normally read from the environment.
#[derive(Clone, Debug, Default)]
pub struct InitScriptLookupRoots {
    /// `REWIND_GRADLE_INIT_SCRIPT`.
    pub env_init_script: Option<PathBuf>,
    /// `REWIND_HOME`.
    pub rewind_home: Option<PathBuf>,
    /// `HOME` (the `~/.rewind` install).
    pub user_home: Option<PathBuf>,
    /// The running executable.
    pub current_exe: Option<PathBuf>,
    /// `REWIND_PLUGIN_JAR`, which the init script honours before its relative lookups.
    pub plugin_jar_env: Option<PathBuf>,
}

impl InitScriptLookupRoots {
    pub fn from_env() -> Self {
        let env_path = |key: &str| {
            std::env::var_os(key)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        };
        Self {
            env_init_script: env_path("REWIND_GRADLE_INIT_SCRIPT"),
            rewind_home: env_path("REWIND_HOME"),
            user_home: env_path("HOME"),
            current_exe: std::env::current_exe().ok(),
            plugin_jar_env: env_path("REWIND_PLUGIN_JAR"),
        }
    }
}

/// The `dev.rewind.jvm` plugin jar that `script` (a `rewind-init.gradle.kts`) would load, if any.
fn init_script_plugin_jar(script: &Path, roots: &InitScriptLookupRoots) -> Option<PathBuf> {
    if let Some(jar) = roots.plugin_jar_env.as_ref().filter(|j| j.is_file()) {
        return Some(jar.clone());
    }
    let dir = script.parent()?;
    for rel in INIT_SCRIPT_RELATIVE_PLUGIN_JARS {
        let jar = dir.join(rel);
        if jar.is_file() {
            return Some(jar);
        }
    }
    let home = roots
        .rewind_home
        .clone()
        .or_else(|| roots.user_home.as_ref().map(|h| h.join(".rewind")))?;
    Some(home.join("lib/rewind-gradle-plugin.jar")).filter(|j| j.is_file())
}

/// Locate a `rewind-init.gradle.kts` whose plugin jar is present, in this order:
/// `REWIND_GRADLE_INIT_SCRIPT`; `$REWIND_HOME/gradle/`; `~/.rewind/gradle/`; `<exe_dir>/../gradle/`;
/// `<exe_dir>/../libexec/gradle/`; `<exe_dir>/gradle/`; a rewind source tree above the executable
/// (`java/rewind-gradle-plugin/src/main/resources/`, jar in `java/rewind-gradle-plugin/build/libs/`).
pub fn resolve_rewind_gradle_init_script() -> Option<PathBuf> {
    resolve_rewind_gradle_init_script_with(&InitScriptLookupRoots::from_env()).0
}

/// Like [`resolve_rewind_gradle_init_script`] with explicit roots; also returns every
/// candidate looked at, in order.
pub fn resolve_rewind_gradle_init_script_with(
    roots: &InitScriptLookupRoots,
) -> (Option<PathBuf>, Vec<PathBuf>) {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(p) = &roots.env_init_script {
        candidates.push(p.clone());
    }
    if let Some(h) = &roots.rewind_home {
        candidates.push(h.join("gradle").join(REWIND_INIT_SCRIPT_NAME));
    }
    if let Some(h) = &roots.user_home {
        candidates.push(h.join(".rewind/gradle").join(REWIND_INIT_SCRIPT_NAME));
    }
    if let Some(exe_dir) = roots.current_exe.as_deref().and_then(Path::parent) {
        candidates.push(exe_dir.join("../gradle").join(REWIND_INIT_SCRIPT_NAME));
        candidates.push(exe_dir.join("../libexec/gradle").join(REWIND_INIT_SCRIPT_NAME));
        candidates.push(exe_dir.join("gradle").join(REWIND_INIT_SCRIPT_NAME));
        for anc in exe_dir.ancestors().take(8) {
            let src = anc
                .join("java/rewind-gradle-plugin/src/main/resources")
                .join(REWIND_INIT_SCRIPT_NAME);
            if src.is_file() {
                candidates.push(src);
                break;
            }
        }
    }
    let found = candidates
        .iter()
        .find(|c| c.is_file() && init_script_plugin_jar(c, roots).is_some())
        .map(|c| fs::canonicalize(c).unwrap_or_else(|_| c.clone()));
    (found, candidates)
}

/// How check-build makes the task-order plugin (`dev.rewind.jvm`) present in the build.
#[derive(Clone, Debug, PartialEq, Eq)]
enum PluginProvision {
    /// The build applies `dev.rewind.jvm` itself.
    Build,
    /// The user's `gradle_args` already pass a `rewind-init` script.
    UserInitScript(PathBuf),
    /// check-build adds `-I <script>`.
    Injected(PathBuf),
    /// Injection disabled (`no_init_script`).
    Disabled,
    /// No `settings.gradle[.kts]` / `build.gradle[.kts]` in the project directory: an init script
    /// is only injected when asked for explicitly.
    NotGradleProject,
    /// No usable init script was found; the candidates looked at.
    NotFound(Vec<PathBuf>),
}

impl PluginProvision {
    fn source_label(&self) -> String {
        match self {
            Self::Build => "build".to_string(),
            Self::UserInitScript(p) | Self::Injected(p) => format!("init_script:{}", p.display()),
            Self::Disabled | Self::NotGradleProject | Self::NotFound(_) => "none".to_string(),
        }
    }
}

/// The `rewind-init` script named by `-I`/`--init-script` in user Gradle args, if any.
fn user_rewind_init_script(gradle_args: &[String]) -> Option<PathBuf> {
    let mut iter = gradle_args.iter();
    while let Some(arg) = iter.next() {
        let value = if arg == "-I" || arg == "--init-script" {
            iter.next().map(String::as_str)
        } else if let Some(v) = arg.strip_prefix("--init-script=") {
            Some(v)
        } else {
            arg.strip_prefix("-I").filter(|v| !v.is_empty())
        };
        if let Some(v) = value {
            let name = Path::new(v).file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name.contains("rewind-init") {
                return Some(PathBuf::from(v));
            }
        }
    }
    None
}

const PLUGIN_SCAN_FILE_CAP: usize = 200;
const PLUGIN_SCAN_MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;

fn file_mentions_rewind_plugin(path: &Path) -> bool {
    match fs::metadata(path) {
        Ok(m) if m.is_file() && m.len() <= PLUGIN_SCAN_MAX_FILE_BYTES => {}
        _ => return false,
    }
    fs::read_to_string(path).is_ok_and(|s| s.contains("dev.rewind.jvm"))
}

fn is_build_logic_output_root(logic_root: &Path, dir: &Path) -> bool {
    let Some(name) = dir.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if !matches!(name, "build" | "target") {
        return false;
    }
    let Some(parent) = dir.parent() else {
        return false;
    };
    let Ok(rel_parent) = parent.strip_prefix(logic_root) else {
        return false;
    };
    if rel_parent
        .components()
        .any(|c| c.as_os_str() == std::ffi::OsStr::new("src"))
    {
        return false;
    }
    if parent == logic_root {
        return true;
    }
    ["build.gradle", "build.gradle.kts", "settings.gradle", "settings.gradle.kts", "pom.xml"]
        .iter()
        .any(|f| parent.join(f).is_file())
        || parent.join("src").is_dir()
}

fn is_gradle_lockfile_path(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    name == "gradle.lockfile"
        || (name
            .strip_suffix(".lockfile")
            .is_some_and(|stem| !stem.is_empty())
            && path
                .parent()
                .is_some_and(|p| p.ends_with("gradle/dependency-locks")))
}

fn is_common_local_libs_jar(root: &Path, path: &Path) -> bool {
    if !crate::classpath_audit::is_classpath_archive_path(path) {
        return false;
    }
    let Ok(rel) = path.strip_prefix(root) else {
        return false;
    };
    let Some(rel_parent) = rel.parent() else {
        return false;
    };
    if rel_parent.components().any(|c| {
        matches!(
            c.as_os_str().to_str(),
            Some(
                "build"
                    | "target"
                    | ".git"
                    | ".gradle"
                    | ".rewind"
                    | ".rewind-rt"
                    | ".rewind-gradle-home"
                    | "node_modules"
            )
        )
    }) {
        return false;
    }
    rel_parent
        .components()
        .any(|c| c.as_os_str() == std::ffi::OsStr::new("libs"))
        || rel_parent
            .file_name()
            .is_some_and(|n| n == std::ffi::OsStr::new("lib"))
}

/// Bounded text scan for the literal `dev.rewind.jvm` in the build's root settings/build files,
/// `gradle/libs.versions.toml`, first-level subproject build files, and `buildSrc/` / `build-logic/`.
fn build_applies_rewind_plugin(project_dir: &Path) -> bool {
    let build_files = [
        "settings.gradle",
        "settings.gradle.kts",
        "build.gradle",
        "build.gradle.kts",
    ];
    if build_files
        .iter()
        .chain(std::iter::once(&"gradle/libs.versions.toml"))
        .any(|f| file_mentions_rewind_plugin(&project_dir.join(f)))
    {
        return true;
    }
    let mut scanned = 0usize;
    if let Ok(entries) = fs::read_dir(project_dir) {
        let mut dirs: Vec<PathBuf> = entries
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .filter(|e| {
                let n = e.file_name();
                let n = n.to_string_lossy();
                !n.starts_with('.') && n != "build" && n != "buildSrc" && n != "build-logic"
            })
            .map(|e| e.path())
            .collect();
        dirs.sort();
        for dir in dirs {
            for f in ["build.gradle", "build.gradle.kts"] {
                let p = dir.join(f);
                if p.is_file() {
                    scanned += 1;
                    if file_mentions_rewind_plugin(&p) {
                        return true;
                    }
                }
            }
            if scanned >= PLUGIN_SCAN_FILE_CAP {
                break;
            }
        }
    }
    for logic in ["buildSrc", "build-logic"] {
        let logic_root = project_dir.join(logic);
        let mut stack = vec![(logic_root.clone(), 0usize)];
        let mut files = 0usize;
        while let Some((dir, depth)) = stack.pop() {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.filter_map(|e| e.ok()) {
                let path = entry.path();
                let name = entry.file_name().to_string_lossy().into_owned();
                let Ok(ft) = entry.file_type() else {
                    continue;
                };
                if ft.is_dir() {
                    if depth < 8
                        && !name.starts_with('.')
                        && !is_build_logic_output_root(&logic_root, &path)
                    {
                        stack.push((path, depth + 1));
                    }
                } else if ft.is_file()
                    && [".gradle", ".kts", ".groovy", ".kt", ".java", ".toml"]
                        .iter()
                        .any(|ext| name.ends_with(ext))
                {
                    files += 1;
                    if file_mentions_rewind_plugin(&path) {
                        return true;
                    }
                    if files >= PLUGIN_SCAN_FILE_CAP {
                        stack.clear();
                        break;
                    }
                }
            }
        }
    }
    false
}

fn absolute_path(p: &Path) -> PathBuf {
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(p))
            .unwrap_or_else(|_| p.to_path_buf())
    }
}

/// Decide once per check-build call how the task-order plugin is provided.
fn decide_plugin_provision(
    project_dir: &Path,
    params: &GradleCheckBuildParams,
    options: &CheckBuildOptions,
    roots: &InitScriptLookupRoots,
) -> Result<PluginProvision> {
    if let Some(p) = user_rewind_init_script(&params.gradle_args) {
        return Ok(PluginProvision::UserInitScript(p));
    }
    if let Some(explicit) = options.init_script.as_deref().filter(|s| !s.trim().is_empty()) {
        let p = absolute_path(Path::new(explicit));
        if !p.is_file() {
            bail!("init script '{}' does not exist", p.display());
        }
        return Ok(PluginProvision::Injected(p));
    }
    if build_applies_rewind_plugin(project_dir) {
        return Ok(PluginProvision::Build);
    }
    if options.no_init_script {
        return Ok(PluginProvision::Disabled);
    }
    if !["settings.gradle.kts", "settings.gradle", "build.gradle.kts", "build.gradle"]
        .iter()
        .any(|f| project_dir.join(f).is_file())
    {
        return Ok(PluginProvision::NotGradleProject);
    }
    let (found, searched) = resolve_rewind_gradle_init_script_with(roots);
    if let Some(p) = found {
        return Ok(PluginProvision::Injected(p));
    }
    if let Some(fallback) = options
        .init_script_fallback
        .as_deref()
        .map(|s| absolute_path(Path::new(s)))
        .filter(|p| p.is_file())
    {
        return Ok(PluginProvision::Injected(fallback));
    }
    Ok(PluginProvision::NotFound(searched))
}

/// Init script to add with `-I` to a run that sets the task order itself (prove-build,
/// bisect-tasks): the check-build decision with default options. `None` when the build applies
/// `dev.rewind.jvm`, the user already passes a rewind-init script, `project_dir` is not a Gradle
/// project, or no script with its plugin jar is found.
pub(crate) fn auto_rewind_init_script_with(
    project_dir: &Path,
    gradle_args: &[String],
    roots: &InitScriptLookupRoots,
) -> Option<PathBuf> {
    let params = GradleCheckBuildParams {
        gradle_args: gradle_args.to_vec(),
        ..Default::default()
    };
    match decide_plugin_provision(project_dir, &params, &CheckBuildOptions::default(), roots) {
        Ok(PluginProvision::Injected(p)) => Some(p),
        _ => None,
    }
}

/// Gradle args without `-Prewind.*` properties (for the control run).
fn strip_rewind_gradle_args(gradle_args: &[String]) -> Vec<String> {
    gradle_args
        .iter()
        .filter(|a| !a.starts_with("-Prewind.") && !a.starts_with("-Drewind."))
        .cloned()
        .collect()
}

/// One build of the requested tasks without the rewind init script and without `-Prewind.*`.
fn execute_control_gradle_run(
    project_dir: &Path,
    gradlew: &Path,
    params: &GradleCheckBuildParams,
) -> Result<GradleControlRun> {
    let mut args = params.tasks.clone();
    args.push("--rerun-tasks".to_string());
    let user_args = strip_rewind_gradle_args(&params.gradle_args);
    if !user_args
        .iter()
        .any(|a| a == "--build-cache" || a == "--no-build-cache")
    {
        args.push("--no-build-cache".to_string());
    }
    args.extend(user_args);
    let jdk_env = resolve_jdk_env_for_snapshot(
        &params.snapshot,
        &crate::jdk_toolchain::default_toolchains_root(),
    )
    .unwrap_or_default();
    let spec = crate::snapshot::SnapshotCommandSpec {
        program: gradlew.display().to_string(),
        args,
        env: jdk_env,
        cwd: Some(project_dir.to_path_buf()),
    };
    let started = Instant::now();
    let (exit_code, stdout, stderr) = execute_snapshot_command_output(&spec)?;
    Ok(GradleControlRun {
        exit_code,
        duration_ms: started.elapsed().as_millis() as u64,
        error_excerpt: if exit_code != 0 {
            build_error_excerpt(&stdout, &stderr)
        } else {
            String::new()
        },
    })
}

fn short_excerpt(excerpt: &str) -> String {
    let trimmed = tail_on_char_boundary(excerpt.trim(), 600);
    trimmed.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Diagnosis for `not_verified`: why no task order was recorded and how to provide the plugin.
fn not_verified_diagnosis(
    provision: &PluginProvision,
    total_seeds: usize,
    passed: usize,
    failed: usize,
) -> String {
    let head = format!(
        "No task-order permutation was verified: {passed}/{total_seeds} seeds passed and {failed} failed, but no seed wrote build/reports/rewind/task-order.txt (unique_task_orders=0)."
    );
    let how = "Supply the plugin with `--init-script <rewind-init.gradle.kts>`, install one with `rewind setup gradle --dir <dir>` and pass `<dir>/gradle/rewind-init.gradle.kts`, or apply the `dev.rewind.jvm` plugin in the build.";
    match provision {
        PluginProvision::Build => format!(
            "{head} The build applies dev.rewind.jvm, yet it recorded no task: check that the requested tasks actually executed and that the applied plugin version honours -Prewind.taskOrderSeed."
        ),
        PluginProvision::UserInitScript(p) | PluginProvision::Injected(p) => format!(
            "{head} The init script {} was passed with -I, yet no task was recorded: check that it loads the dev.rewind.jvm plugin jar (rewind.pluginJar / REWIND_PLUGIN_JAR / ../lib/rewind-gradle-plugin.jar next to it) and that the requested tasks executed.",
            p.display()
        ),
        PluginProvision::Disabled => format!(
            "{head} Init-script injection was disabled (`--no-init-script`) and the build does not apply dev.rewind.jvm. {how}"
        ),
        PluginProvision::NotGradleProject => format!(
            "{head} The project directory has no settings.gradle[.kts] or build.gradle[.kts], so no init script was injected automatically. {how}"
        ),
        PluginProvision::NotFound(searched) => {
            let looked: Vec<String> = searched.iter().map(|p| p.display().to_string()).collect();
            format!(
                "{head} The build does not apply dev.rewind.jvm and no rewind-init.gradle.kts with its plugin jar was found (looked in: {}). {how}",
                if looked.is_empty() {
                    "REWIND_GRADLE_INIT_SCRIPT, $REWIND_HOME/gradle, ~/.rewind/gradle, next to the rewind binary".to_string()
                } else {
                    looked.join(", ")
                }
            )
        }
    }
}

pub(crate) fn resolve_gradlew(project_dir: &Path) -> Result<PathBuf> {
    #[cfg(windows)]
    let candidates = ["gradlew.bat", "gradlew"];
    #[cfg(not(windows))]
    let candidates = ["gradlew", "gradlew.bat"];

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

static CLONE_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

/// RAII guard that removes a temporary clone directory when dropped.
struct TempCloneGuard {
    path: PathBuf,
}

impl TempCloneGuard {
    fn new(path: PathBuf) -> Self {
        Self { path }
    }
}

impl Drop for TempCloneGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn clone_workspace_cow(src: &Path, dst: &Path) -> Result<()> {
    crate::build_snapshot::clone_dir_cow(src, dst)?;
    Ok(())
}

fn dedup_preserve_order(items: &[String]) -> Vec<String> {
    let mut seen: HashSet<&str> = HashSet::with_capacity(items.len());
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        if seen.insert(item.as_str()) {
            out.push(item.clone());
        }
    }
    out
}

fn run_greedy_kahn_schedule(
    n: usize,
    adj: &[Vec<usize>],
    base_in_degree: &[usize],
    uncovered: &[bool],
) -> Vec<usize> {
    let mut in_deg = base_in_degree.to_vec();
    let mut ready: Vec<usize> = (0..n).filter(|&i| in_deg[i] == 0).collect();
    let mut remaining = vec![true; n];
    let mut schedule = Vec::with_capacity(n);

    while !ready.is_empty() {
        let mut best_pos = 0usize;
        let mut best_key: Option<(usize, Reverse<usize>)> = None;
        for (pos, &u) in ready.iter().enumerate() {
            let row = u * n;
            let score = (0..n)
                .filter(|&w| w != u && remaining[w] && uncovered[row + w])
                .count();
            let key = (score, Reverse(u));
            if best_key.is_none_or(|cur| key > cur) {
                best_key = Some(key);
                best_pos = pos;
            }
        }

        let u = ready.swap_remove(best_pos);
        remaining[u] = false;
        schedule.push(u);
        for &v in &adj[u] {
            in_deg[v] -= 1;
            if in_deg[v] == 0 {
                ready.push(v);
            }
        }
    }

    schedule
}

fn add_augmented_edge(
    u: usize,
    v: usize,
    adj: &mut [Vec<usize>],
    in_degree: &mut [usize],
    reaches: &mut [Vec<bool>],
) {
    if reaches[u][v] {
        return;
    }
    let n = reaches.len();
    adj[u].push(v);
    in_degree[v] += 1;
    reaches[u][v] = true;
    for w in 0..n {
        if reaches[v][w] {
            reaches[u][w] = true;
        }
    }
    for src in 0..n {
        if reaches[src][u] {
            reaches[src][v] = true;
            for w in 0..n {
                if reaches[v][w] {
                    reaches[src][w] = true;
                }
            }
        }
    }
}

/// Deterministically generate valid topological task schedules covering every ordered
/// independent pair `(A, B)` (both `A` before `B` and `B` before `A`) while respecting
/// all directed dependency edges `(pred, succ)`.
pub fn generate_pairwise_task_orders(
    tasks: &[String],
    edges: &[(String, String)],
) -> Result<Vec<Vec<String>>> {
    let unique_tasks = dedup_preserve_order(tasks);
    let n = unique_tasks.len();
    let task_to_idx: HashMap<&str, usize> = unique_tasks
        .iter()
        .enumerate()
        .map(|(i, t)| (t.as_str(), i))
        .collect();

    let mut edge_set: BTreeSet<(usize, usize)> = BTreeSet::new();
    for (pred, succ) in edges {
        let Some(&u) = task_to_idx.get(pred.as_str()) else {
            bail!("edge ({pred}, {succ}) references unknown task '{pred}'");
        };
        let Some(&v) = task_to_idx.get(succ.as_str()) else {
            bail!("edge ({pred}, {succ}) references unknown task '{succ}'");
        };
        if u == v {
            bail!("cycle detected in task dependency graph: self-loop on '{pred}'");
        }
        edge_set.insert((u, v));
    }

    if n == 0 {
        return Ok(Vec::new());
    }

    let mut adj = vec![Vec::new(); n];
    let mut base_in_degree = vec![0usize; n];
    for &(u, v) in &edge_set {
        adj[u].push(v);
        base_in_degree[v] += 1;
    }

    // Validate acyclicity and obtain a deterministic topological order (smallest index first).
    let mut in_deg = base_in_degree.clone();
    let mut ready_set: BTreeSet<usize> = (0..n).filter(|&i| in_deg[i] == 0).collect();
    let mut topo_template = Vec::with_capacity(n);
    while let Some(u) = ready_set.pop_first() {
        topo_template.push(u);
        for &v in &adj[u] {
            in_deg[v] -= 1;
            if in_deg[v] == 0 {
                ready_set.insert(v);
            }
        }
    }
    if topo_template.len() != n {
        bail!("cycle detected in task dependency graph");
    }

    let mut reaches = vec![vec![false; n]; n];
    for &u in topo_template.iter().rev() {
        for &v in &adj[u] {
            reaches[u][v] = true;
            for w in 0..n {
                if reaches[v][w] {
                    reaches[u][w] = true;
                }
            }
        }
    }

    let mut uncovered = vec![false; n * n];
    let mut uncovered_count = 0usize;
    for u in 0..n {
        for v in 0..n {
            if u != v && !reaches[u][v] && !reaches[v][u] {
                uncovered[u * n + v] = true;
                uncovered_count += 1;
            }
        }
    }

    if uncovered_count == 0 {
        let single_schedule = topo_template
            .into_iter()
            .map(|i| unique_tasks[i].clone())
            .collect();
        return Ok(vec![single_schedule]);
    }

    let mut schedules = Vec::new();
    while uncovered_count > 0 {
        let mut schedule_indices = run_greedy_kahn_schedule(n, &adj, &base_in_degree, &uncovered);
        let mut newly_covered = 0usize;
        for i in 0..schedule_indices.len() {
            let u = schedule_indices[i];
            for j in (i + 1)..schedule_indices.len() {
                let v = schedule_indices[j];
                if uncovered[u * n + v] {
                    newly_covered += 1;
                }
            }
        }

        // Guard against adversarial DAG topologies where zero direct-pair choices stall:
        // forcing an uncovered independent pair (u -> v) preserves acyclicity because !reaches[v][u].
        if newly_covered == 0 {
            let mut aug_adj = adj.clone();
            let mut aug_in_deg = base_in_degree.clone();
            let mut aug_reaches = reaches.clone();
            for u in 0..n {
                for v in 0..n {
                    if uncovered[u * n + v] && !aug_reaches[v][u] {
                        add_augmented_edge(u, v, &mut aug_adj, &mut aug_in_deg, &mut aug_reaches);
                    }
                }
            }
            schedule_indices = run_greedy_kahn_schedule(n, &aug_adj, &aug_in_deg, &uncovered);
        }

        for i in 0..schedule_indices.len() {
            let u = schedule_indices[i];
            for j in (i + 1)..schedule_indices.len() {
                let v = schedule_indices[j];
                if uncovered[u * n + v] {
                    uncovered[u * n + v] = false;
                    uncovered_count -= 1;
                }
            }
        }

        schedules.push(
            schedule_indices
                .into_iter()
                .map(|i| unique_tasks[i].clone())
                .collect(),
        );
    }

    Ok(schedules)
}

/// Select the next deterministic `SplitMix64` candidate seed (starting from `start_seed`)
/// that maximizes newly covered `(earlier, later)` task pairs under `TaskOrderSplitMix64`
/// ordering relative to `covered_pairs`.
pub fn select_next_pairwise_seed(
    tasks: &[String],
    covered_pairs: &BTreeSet<(String, String)>,
    used_seeds: &BTreeSet<u64>,
    start_seed: u64,
) -> Option<(u64, Vec<String>)> {
    let canonical_set: BTreeSet<&str> = tasks.iter().map(String::as_str).collect();
    let canonical_tasks: Vec<&str> = canonical_set.into_iter().collect();
    let n = canonical_tasks.len();
    if n < 2 {
        return None;
    }

    let task_to_idx: HashMap<&str, usize> = canonical_tasks
        .iter()
        .enumerate()
        .map(|(i, &t)| (t, i))
        .collect();
    let mut already_covered = vec![false; n * n];
    let mut remaining_uncovered = n * (n - 1);
    for (a, b) in covered_pairs {
        if let (Some(&ia), Some(&ib)) =
            (task_to_idx.get(a.as_str()), task_to_idx.get(b.as_str()))
        {
            if ia != ib && !already_covered[ia * n + ib] {
                already_covered[ia * n + ib] = true;
                remaining_uncovered -= 1;
            }
        }
    }
    if remaining_uncovered == 0 {
        return None;
    }

    const MAX_CANDIDATES: usize = 512;
    const MAX_SCAN: u64 = 4096;
    let mut evaluated = 0usize;
    let mut offset = 0u64;
    let mut best: Option<(usize, u64, Vec<usize>)> = None;

    while evaluated < MAX_CANDIDATES && offset < MAX_SCAN {
        let seed = start_seed.wrapping_add(offset);
        offset += 1;
        if used_seeds.contains(&seed) {
            continue;
        }
        evaluated += 1;

        let mut rng = SplitMix64::new(seed);
        let mut keyed: Vec<(u64, &str, usize)> = canonical_tasks
            .iter()
            .enumerate()
            .map(|(idx, &name)| (rng.next_u64(), name, idx))
            .collect();
        keyed.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));

        let mut gain = 0usize;
        for pos_a in 0..n {
            let ia = keyed[pos_a].2;
            let row = ia * n;
            for pos_b in (pos_a + 1)..n {
                let ib = keyed[pos_b].2;
                if !already_covered[row + ib] {
                    gain += 1;
                }
            }
        }

        if gain > 0 && best.as_ref().is_none_or(|(best_gain, _, _)| gain > *best_gain) {
            let order_indices: Vec<usize> = keyed.into_iter().map(|(_, _, idx)| idx).collect();
            best = Some((gain, seed, order_indices));
            if gain == remaining_uncovered {
                break;
            }
        }
    }

    best.map(|(_, seed, indices)| {
        let order = indices
            .into_iter()
            .map(|i| canonical_tasks[i].to_string())
            .collect();
        (seed, order)
    })
}

fn record_pairs_from_order(order: &[String], covered: &mut BTreeSet<(String, String)>) {
    for i in 0..order.len() {
        for j in (i + 1)..order.len() {
            if order[i] != order[j] {
                covered.insert((order[i].clone(), order[j].clone()));
            }
        }
    }
}

fn has_uncovered_pair(order: &[String], covered: &BTreeSet<(String, String)>) -> bool {
    for i in 0..order.len() {
        for j in (i + 1)..order.len() {
            if order[i] != order[j]
                && !covered.contains(&(order[i].clone(), order[j].clone()))
            {
                return true;
            }
        }
    }
    false
}

fn all_pairs_covered(observed_tasks: &[String], covered_pairs: &BTreeSet<(String, String)>) -> bool {
    if observed_tasks.len() < 2 {
        return false;
    }
    let task_set: HashSet<&str> = observed_tasks.iter().map(String::as_str).collect();
    let unique_n = task_set.len();
    if unique_n < 2 {
        return false;
    }
    let covered_count = covered_pairs
        .iter()
        .filter(|(a, b)| a != b && task_set.contains(a.as_str()) && task_set.contains(b.as_str()))
        .count();
    covered_count == unique_n * (unique_n - 1)
}

fn next_unused_seed(start: u64, used_seeds: &BTreeSet<u64>) -> u64 {
    let mut candidate = start;
    while used_seeds.contains(&candidate) {
        candidate = candidate.wrapping_add(1);
    }
    candidate
}

struct BuildRunSpec {
    seed: u64,
    explicit_task_order: Option<Vec<String>>,
}

fn normalize_overlap_path(project_dir: &Path, canonical_project: &Path, raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "." {
        return String::new();
    }
    let p = Path::new(trimmed);
    let rel = if p.is_absolute() {
        p.strip_prefix(project_dir)
            .or_else(|_| p.strip_prefix(canonical_project))
            .map(|r| r.to_string_lossy().into_owned())
            .unwrap_or_else(|_| trimmed.to_string())
    } else {
        trimmed.to_string()
    };
    rel.replace('\\', "/")
        .trim_start_matches("./")
        .trim_end_matches('/')
        .to_string()
}

fn collect_manifest_io_paths(
    val: Option<&Value>,
    project_dir: &Path,
    canonical_project: &Path,
) -> Vec<String> {
    let Some(val) = val else {
        return Vec::new();
    };
    let mut out = BTreeSet::new();
    match val {
        Value::Array(items) => {
            for item in items {
                let raw = match item {
                    Value::String(s) => Some(s.as_str()),
                    Value::Object(obj) => obj
                        .get("path")
                        .or_else(|| obj.get("filePath"))
                        .and_then(|v| v.as_str()),
                    _ => None,
                };
                if let Some(s) = raw {
                    let norm = normalize_overlap_path(project_dir, canonical_project, s);
                    if !norm.is_empty() {
                        out.insert(norm);
                    }
                }
            }
        }
        Value::Object(obj) => {
            for k in obj.keys() {
                let norm = normalize_overlap_path(project_dir, canonical_project, k);
                if !norm.is_empty() {
                    out.insert(norm);
                }
            }
        }
        _ => {}
    }
    out.into_iter().collect()
}

fn overlap_paths_match(a: &str, b: &str) -> bool {
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a == b {
        return true;
    }
    a.strip_prefix(b).is_some_and(|rest| rest.starts_with('/'))
        || b.strip_prefix(a).is_some_and(|rest| rest.starts_with('/'))
}

/// Discover conflicting `(writer, reader)` or overlapping `(taskA, taskB)` task pairs
/// from `hermeticity-report.json` and `task-io-manifest.json` under `project_dir`.
pub fn discover_targeted_overlap_pairs(project_dir: &Path) -> Vec<(String, String)> {
    let canonical_project =
        fs::canonicalize(project_dir).unwrap_or_else(|_| project_dir.to_path_buf());
    let mut pairs: BTreeSet<(String, String)> = BTreeSet::new();
    let mut task_inputs: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut task_outputs: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();

    for rel in [
        "build/reports/rewind/hermeticity-report.json",
        ".rewind/hermeticity-report.json",
    ] {
        let path = project_dir.join(rel);
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(root) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        if let Some(overlaps) = root.get("taskOverlaps").and_then(|v| v.as_array()) {
            for item in overlaps {
                let Some(obj) = item.as_object() else {
                    continue;
                };
                let task_a = obj
                    .get("taskA")
                    .or_else(|| obj.get("task_a"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("");
                let task_b = obj
                    .get("taskB")
                    .or_else(|| obj.get("task_b"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("");
                if !task_a.is_empty() && !task_b.is_empty() && task_a != task_b {
                    pairs.insert((task_a.to_string(), task_b.to_string()));
                }
            }
        }
        if let Some(undeclared) = root.get("undeclaredOutputs").and_then(|v| v.as_array()) {
            for item in undeclared {
                let Some(obj) = item.as_object() else {
                    continue;
                };
                let writer = obj
                    .get("writerTaskPath")
                    .or_else(|| obj.get("taskPath"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("");
                let file_path = obj
                    .get("filePath")
                    .or_else(|| obj.get("path"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let norm = normalize_overlap_path(project_dir, &canonical_project, file_path);
                if !writer.is_empty() && !norm.is_empty() {
                    task_outputs
                        .entry(writer.to_string())
                        .or_default()
                        .insert(norm);
                }
            }
        }
    }

    for rel in [
        "build/reports/rewind/task-io-manifest.json",
        ".rewind/task-io-manifest.json",
    ] {
        let path = project_dir.join(rel);
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(root) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let Some(tasks) = root.get("tasks").and_then(|v| v.as_array()) else {
            continue;
        };
        for task in tasks {
            let Some(obj) = task.as_object() else {
                continue;
            };
            let task_path = obj
                .get("taskPath")
                .or_else(|| obj.get("task_path"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("");
            if task_path.is_empty() {
                continue;
            }
            let ins_entry = task_inputs.entry(task_path.to_string()).or_default();
            for key in ["inputFiles", "inputs", "declaredInputs"] {
                for p in collect_manifest_io_paths(obj.get(key), project_dir, &canonical_project) {
                    ins_entry.insert(p);
                }
            }
            let outs_entry = task_outputs.entry(task_path.to_string()).or_default();
            for key in ["outputFiles", "outputDirs", "outputs", "declaredOutputs"] {
                for p in collect_manifest_io_paths(obj.get(key), project_dir, &canonical_project) {
                    outs_entry.insert(p);
                }
            }
        }
    }

    // Match writer outputs against reader inputs.
    for (writer, outs) in &task_outputs {
        for (reader, ins) in &task_inputs {
            if writer == reader {
                continue;
            }
            if outs
                .iter()
                .any(|o| ins.iter().any(|i| overlap_paths_match(o, i)))
            {
                pairs.insert((writer.clone(), reader.clone()));
            }
        }
    }

    // Match writer outputs against other writer outputs.
    let writers: Vec<(&String, &BTreeSet<String>)> = task_outputs.iter().collect();
    for i in 0..writers.len() {
        for j in (i + 1)..writers.len() {
            let (w1, outs1) = writers[i];
            let (w2, outs2) = writers[j];
            if outs1
                .iter()
                .any(|p1| outs2.iter().any(|p2| overlap_paths_match(p1, p2)))
            {
                pairs.insert((w1.clone(), w2.clone()));
            }
        }
    }

    pairs.into_iter().collect()
}

fn resolve_targeted_task_name(candidate: &str, observed: &[String]) -> Option<String> {
    if let Some(exact) = observed.iter().find(|t| t.as_str() == candidate) {
        return Some(exact.clone());
    }
    let cand_leaf = candidate.rsplit(':').next().unwrap_or(candidate);
    if cand_leaf.is_empty() {
        return None;
    }
    observed
        .iter()
        .find(|t| t.rsplit(':').next() == Some(cand_leaf))
        .cloned()
}

fn build_order_with_pair_first(base_order: &[String], first: &str, second: &str) -> Option<Vec<String>> {
    let idx_first = base_order.iter().position(|t| t == first)?;
    let idx_second = base_order.iter().position(|t| t == second)?;
    let mut order = base_order.to_vec();
    if idx_first > idx_second {
        order.swap(idx_first, idx_second);
    }
    Some(order)
}

fn build_targeted_task_orders(
    observed_tasks: &[String],
    covered_pairs: &BTreeSet<(String, String)>,
    raw_pairs: &[(String, String)],
) -> Vec<Vec<String>> {
    let mut working_tasks = observed_tasks.to_vec();
    let mut working_set: HashSet<String> = working_tasks.iter().cloned().collect();
    let mut matched: Vec<(String, String)> = Vec::new();

    for (w, r) in raw_pairs {
        if let (Some(mw), Some(mr)) = (
            resolve_targeted_task_name(w, &working_tasks),
            resolve_targeted_task_name(r, &working_tasks),
        ) {
            if mw != mr {
                matched.push((mw, mr));
            }
        }
    }

    if matched.is_empty() {
        for (w, r) in raw_pairs {
            if working_set.insert(w.clone()) {
                working_tasks.push(w.clone());
            }
            if working_set.insert(r.clone()) {
                working_tasks.push(r.clone());
            }
            if w != r {
                matched.push((w.clone(), r.clone()));
            }
        }
    }

    let mut orders = Vec::new();
    let mut seen_orders: BTreeSet<Vec<String>> = BTreeSet::new();

    for (w, r) in matched {
        if !covered_pairs.contains(&(r.clone(), w.clone())) {
            if let Some(order_rw) = build_order_with_pair_first(&working_tasks, &r, &w) {
                if seen_orders.insert(order_rw.clone()) {
                    orders.push(order_rw);
                }
            }
        }
        if !covered_pairs.contains(&(w.clone(), r.clone())) {
            if let Some(order_wr) = build_order_with_pair_first(&working_tasks, &w, &r) {
                if seen_orders.insert(order_wr.clone()) {
                    orders.push(order_wr);
                }
            }
        }
    }

    orders
}

fn prepend_path_env(existing_path: Option<&str>, bin_dir: &Path) -> String {
    let bin_str = bin_dir.to_string_lossy();
    match existing_path {
        Some(p) if !p.is_empty() => {
            let sep = if cfg!(windows) { ";" } else { ":" };
            format!("{bin_str}{sep}{p}")
        }
        _ => bin_str.into_owned(),
    }
}

/// Resolve `JAVA_HOME` + `PATH` overrides from `toolchains_root` when
/// `snapshot.jdk_vendor` or `snapshot.jdk_version` is specified.
pub(crate) fn resolve_jdk_env_for_snapshot(
    snapshot: &crate::snapshot::SnapshotRunConfig,
    toolchains_root: &Path,
) -> Result<Vec<(String, String)>> {
    if snapshot.jdk_vendor.is_none() && snapshot.jdk_version.is_none() {
        return Ok(Vec::new());
    }
    let vendor = snapshot
        .jdk_vendor
        .as_deref()
        .map(str::parse::<crate::jdk_toolchain::JdkVendor>)
        .transpose()?;
    if let Some(ver) = snapshot.jdk_version {
        crate::jdk_toolchain::validate_jdk_version(ver)?;
    }
    let os = crate::jdk_toolchain::JdkOs::host_default();
    let arch = crate::jdk_toolchain::JdkArch::host_default();
    let tc = crate::jdk_toolchain::resolve_java_executable_from_cache(
        toolchains_root,
        vendor,
        snapshot.jdk_version,
        os,
        arch,
    )?
    .ok_or_else(|| {
        let vendor_hint = vendor.map_or_else(|| "temurin".to_string(), |v| v.as_str().to_string());
        let ver_hint = snapshot
            .jdk_version
            .map_or_else(|| "21".to_string(), |v| v.to_string());
        anyhow::anyhow!(
            "cached JDK not found in '{}' for vendor={}, version={}, os={}, arch={}; run `rewind setup jdk --vendor {} --version {}` first",
            toolchains_root.display(),
            snapshot.jdk_vendor.as_deref().unwrap_or("any"),
            snapshot
                .jdk_version
                .map_or_else(|| "any".to_string(), |v| v.to_string()),
            os,
            arch,
            vendor_hint,
            ver_hint
        )
    })?;
    let java_home = tc.java_home.display().to_string();
    let path_val = prepend_path_env(std::env::var("PATH").ok().as_deref(), &tc.java_home.join("bin"));
    Ok(vec![
        ("JAVA_HOME".to_string(), java_home),
        ("PATH".to_string(), path_val),
    ])
}

pub(crate) fn apply_snapshot_command_spec(
    cmd: &mut Command,
    spec: &crate::snapshot::SnapshotCommandSpec,
) {
    cmd.args(&spec.args);
    for (k, v) in &spec.env {
        cmd.env(k, v);
    }
    if let Some(cwd) = &spec.cwd {
        cmd.current_dir(cwd);
    }
}

fn execute_snapshot_command_output(
    spec: &crate::snapshot::SnapshotCommandSpec,
) -> Result<(i32, Vec<u8>, Vec<u8>)> {
    let mut cmd = Command::new(&spec.program);
    apply_snapshot_command_spec(&mut cmd, spec);
    let output = cmd.output().with_context(|| {
        format!(
            "failed to execute '{}' with args {:?}",
            spec.program, spec.args
        )
    })?;
    Ok((
        output.status.code().unwrap_or(-1),
        output.stdout,
        output.stderr,
    ))
}

const MAX_SAVED_VARIANTS_PER_PATH: usize = 4;
/// Outside `build/` so check-build never adds files to the build directory it is testing.
const CHECK_BUILD_VARIANTS_DIR: &str = ".rewind/check-build/variants";
const HERMETICITY_REPORT_REL: &str = "build/reports/rewind/hermeticity-report.json";

#[derive(Clone, Debug)]
struct SavedVariant {
    hash: String,
    saved: PathBuf,
}

/// State shared by every seed of one check-build call (also across parallel clones).
struct CheckBuildRunState {
    /// The real project directory (variants are saved here, never in a clone).
    project_dir: PathBuf,
    /// Seed that runs with `-Prewind.auditTaskOverlap=true`.
    audit_seed: Option<u64>,
    stale_cleaned: Mutex<Vec<u64>>,
    variants: Mutex<BTreeMap<String, Vec<SavedVariant>>>,
    overlap_report: Mutex<Option<String>>,
}

impl CheckBuildRunState {
    fn new(project_dir: &Path, audit_seed: Option<u64>) -> Self {
        Self {
            project_dir: project_dir.to_path_buf(),
            audit_seed,
            stale_cleaned: Mutex::new(Vec::new()),
            variants: Mutex::new(BTreeMap::new()),
            overlap_report: Mutex::new(None),
        }
    }

    /// Copy each output file whose hash was not seen before for its path into
    /// `<project>/.rewind/check-build/variants/<path>/<sha12>.<ext>` (at most 4 per path).
    fn save_new_variants(&self, work_dir: &Path, hashes: &BTreeMap<String, String>) {
        let mut variants = self.variants.lock().unwrap_or_else(|e| e.into_inner());
        for (rel, hash) in hashes {
            let Some(hex) = hash.strip_prefix("sha256:") else {
                continue;
            };
            let known = variants.entry(rel.clone()).or_default();
            if known.len() >= MAX_SAVED_VARIANTS_PER_PATH || known.iter().any(|v| &v.hash == hash) {
                continue;
            }
            let sanitized: String = rel
                .chars()
                .map(|c| if matches!(c, '/' | '\\' | ':') { '_' } else { c })
                .collect();
            let ext = Path::new(rel)
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("bin");
            let Ok(src_path) = validate_relative_output_path(work_dir, rel) else {
                continue;
            };
            let dir = self.project_dir.join(CHECK_BUILD_VARIANTS_DIR).join(sanitized);
            let dest = dir.join(format!("{}.{ext}", &hex[..hex.len().min(12)]));
            if fs::create_dir_all(&dir).is_ok() && fs::copy(&src_path, &dest).is_ok() {
                known.push(SavedVariant {
                    hash: hash.clone(),
                    saved: dest,
                });
            }
        }
    }
}

fn build_single_gradle_run_args(
    params: &GradleCheckBuildParams,
    spec: &BuildRunSpec,
    turbo_cache_init: Option<&Path>,
    audit_this_seed: bool,
    is_ephemeral_clone: bool,
) -> Vec<String> {
    let mut args = params.tasks.clone();
    args.push("--rerun-tasks".to_string());
    let has_cache_flag = params
        .gradle_args
        .iter()
        .any(|a| a == "--build-cache" || a == "--no-build-cache");
    if !has_cache_flag {
        if let Some(init_script) = turbo_cache_init {
            args.extend(crate::build_snapshot::build_turbo_cache_gradle_args(
                init_script,
            ));
        } else {
            args.push("--no-build-cache".to_string());
        }
    }
    args.push(format!("-Prewind.taskOrderSeed={}", spec.seed));
    if let Some(order) = &spec.explicit_task_order {
        if !order.is_empty() {
            args.push(format!("-Prewind.taskOrder={}", order.join(",")));
        }
    }
    if audit_this_seed
        && !params
            .gradle_args
            .iter()
            .any(|a| a.starts_with("-Prewind.auditTaskOverlap"))
    {
        args.push("-Prewind.auditTaskOverlap=true".to_string());
    }
    args.extend(params.gradle_args.iter().cloned());
    for extra in crate::build_snapshot::build_gradle_snapshot_args(&params.snapshot, None) {
        if !args.contains(&extra) {
            args.push(extra);
        }
    }
    let has_daemon_flag = args.iter().any(|a| {
        a == "--daemon" || a == "--no-daemon" || a.starts_with("-Dorg.gradle.daemon=")
    });
    if is_ephemeral_clone && !has_daemon_flag {
        args.push("--no-daemon".to_string());
    }
    args
}

fn execute_single_gradle_run(
    work_dir: &Path,
    gradlew: &Path,
    params: &GradleCheckBuildParams,
    spec: &BuildRunSpec,
    turbo_cache_init: Option<&Path>,
    state: &CheckBuildRunState,
) -> Result<SeedBuildOutcome> {
    let task_order_path = work_dir.join("build/reports/rewind/task-order.txt");
    if task_order_path.exists() {
        let _ = fs::remove_file(&task_order_path);
    }
    let audit_this_seed = state.audit_seed == Some(spec.seed);
    if audit_this_seed {
        let _ = fs::remove_file(work_dir.join(HERMETICITY_REPORT_REL));
    }

    let is_ephemeral_clone = work_dir != state.project_dir;
    let args = build_single_gradle_run_args(
        params,
        spec,
        turbo_cache_init,
        audit_this_seed,
        is_ephemeral_clone,
    );

    let toolchains_root = crate::jdk_toolchain::default_toolchains_root();
    let vm_bridges_linux_jdk = cfg!(target_os = "macos")
        && (params.snapshot.mode == crate::snapshot::SnapshotMode::Criu
            || (params.vm_offline
                && (params.snapshot.mode == crate::snapshot::SnapshotMode::Vm
                    || params.snapshot.criu_vm.is_some())));
    let jdk_env = if !vm_bridges_linux_jdk {
        resolve_jdk_env_for_snapshot(&params.snapshot, &toolchains_root)?
    } else {
        Vec::new()
    };

    let started = Instant::now();
    let (exit_code, stdout_bytes, stderr_bytes) = if params.vm_offline {
        let use_vm = matches!(
            params.snapshot.mode,
            crate::snapshot::SnapshotMode::Vm | crate::snapshot::SnapshotMode::Criu
        ) || params.snapshot.criu_vm.is_some();
        let gradlew_name = gradlew
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("gradlew");
        let (mut warmup, mut offline) = crate::build_snapshot::build_vm_offline_plan(
            work_dir,
            gradlew_name,
            &args,
            use_vm,
            params.snapshot.criu_vm.as_deref(),
            &crate::snapshot::HostCapabilityProber,
            &toolchains_root,
        )?;
        if !vm_bridges_linux_jdk {
            warmup.command.env.extend(jdk_env.iter().cloned());
            offline.command.env.extend(jdk_env);
        }
        let offline_out = crate::build_snapshot::execute_offline_build_with(
            &warmup,
            &offline,
            |phase| {
                let (code, stdout, stderr) = execute_snapshot_command_output(&phase.command)?;
                Ok(crate::verify_cache::GradleInvocationOutput {
                    exit_code: code,
                    stdout: String::from_utf8_lossy(&stdout).into_owned(),
                    stderr: String::from_utf8_lossy(&stderr).into_owned(),
                })
            },
        )?;
        (
            offline_out.exit_code,
            offline_out.stdout.into_bytes(),
            offline_out.stderr.into_bytes(),
        )
    } else {
        let mut cmd_spec = crate::snapshot::SnapshotCommandSpec {
            program: gradlew.display().to_string(),
            args,
            env: jdk_env,
            cwd: Some(work_dir.to_path_buf()),
        };
        if matches!(
            params.snapshot.mode,
            crate::snapshot::SnapshotMode::Criu | crate::snapshot::SnapshotMode::Vm
        ) {
            let backend = crate::snapshot::backend_for_mode(params.snapshot.mode);
            cmd_spec = backend.prepare_command(
                &cmd_spec,
                work_dir,
                &params.snapshot,
                &toolchains_root,
            )?;
        }
        execute_snapshot_command_output(&cmd_spec).with_context(|| {
            format!(
                "failed to execute {} for seed {}",
                gradlew.display(),
                spec.seed
            )
        })?
    };
    let duration_ms = started.elapsed().as_millis() as u64;

    let task_order = if task_order_path.is_file() {
        let raw = fs::read_to_string(&task_order_path)
            .with_context(|| format!("failed to read {}", task_order_path.display()))?;
        if let Some(n) = parse_task_order_cleaned_stale_outputs(&raw) {
            state
                .stale_cleaned
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(n);
        }
        parse_task_order_text(&raw)
    } else {
        Vec::new()
    };
    if audit_this_seed {
        if let Ok(raw) = fs::read_to_string(work_dir.join(HERMETICITY_REPORT_REL)) {
            *state
                .overlap_report
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(raw);
        }
    }

    let output_hashes = hash_output_files(work_dir, &params.output_files)?;
    state.save_new_variants(work_dir, &output_hashes);
    let error_excerpt = if exit_code != 0 {
        build_error_excerpt(&stdout_bytes, &stderr_bytes)
    } else {
        String::new()
    };

    Ok(SeedBuildOutcome {
        seed: spec.seed,
        exit_code,
        duration_ms,
        task_order,
        error_excerpt,
        output_hashes,
    })
}

struct CheckBuildTracker {
    has_output_files: bool,
    outcomes: Vec<SeedBuildOutcome>,
    saw_pass: bool,
    saw_fail: bool,
    seen_output_hashes: BTreeSet<BTreeMap<String, String>>,
    covered_pairs: BTreeSet<(String, String)>,
    observed_tasks: Vec<String>,
    observed_task_set: HashSet<String>,
    used_seeds: BTreeSet<u64>,
}

impl CheckBuildTracker {
    fn new(has_output_files: bool, capacity: usize) -> Self {
        Self {
            has_output_files,
            outcomes: Vec::with_capacity(capacity),
            saw_pass: false,
            saw_fail: false,
            seen_output_hashes: BTreeSet::new(),
            covered_pairs: BTreeSet::new(),
            observed_tasks: Vec::new(),
            observed_task_set: HashSet::new(),
            used_seeds: BTreeSet::new(),
        }
    }

    fn seed_observed_tasks(&mut self, tasks: &[String]) {
        for t in tasks {
            if self.observed_task_set.insert(t.clone()) {
                self.observed_tasks.push(t.clone());
            }
        }
    }

    fn record(&mut self, outcome: SeedBuildOutcome) {
        if outcome.exit_code == 0 {
            self.saw_pass = true;
        } else {
            self.saw_fail = true;
        }
        if self.has_output_files {
            self.seen_output_hashes.insert(outcome.output_hashes.clone());
        }
        record_pairs_from_order(&outcome.task_order, &mut self.covered_pairs);
        self.seed_observed_tasks(&outcome.task_order);
        self.outcomes.push(outcome);
    }

    fn conflict_detected(&self) -> bool {
        (self.saw_pass && self.saw_fail)
            || (self.has_output_files && self.seen_output_hashes.len() >= 2)
    }

    fn all_pairs_covered(&self) -> bool {
        all_pairs_covered(&self.observed_tasks, &self.covered_pairs)
    }
}

fn execute_wave(
    specs: &[BuildRunSpec],
    project_dir: &Path,
    gradlew: &Path,
    params: &GradleCheckBuildParams,
    clones_root: Option<&Path>,
    pool: Option<&rayon::ThreadPool>,
    wave_seq: &mut u64,
    turbo_cache_init: Option<&Path>,
    state: &CheckBuildRunState,
) -> Result<Vec<SeedBuildOutcome>> {
    if let (Some(root), Some(thread_pool)) = (clones_root, pool) {
        if specs.len() > 1 {
            let wave_id = *wave_seq;
            *wave_seq += 1;
            let mut slot_guards = Vec::with_capacity(specs.len());
            let mut clone_dirs = Vec::with_capacity(specs.len());
            for (slot, _) in specs.iter().enumerate() {
                let clone_dir = root.join(format!("wave-{wave_id}-slot-{slot}"));
                let guard = TempCloneGuard::new(clone_dir.clone());
                clone_workspace_cow(project_dir, &clone_dir)?;
                slot_guards.push(guard);
                clone_dirs.push(clone_dir);
            }

            let results: Vec<Result<SeedBuildOutcome>> = thread_pool.install(|| {
                specs
                    .par_iter()
                    .zip(clone_dirs.par_iter())
                    .map(|(spec, clone_dir)| {
                        let clone_gradlew = resolve_gradlew(clone_dir)?;
                        execute_single_gradle_run(
                            clone_dir,
                            &clone_gradlew,
                            params,
                            spec,
                            turbo_cache_init,
                            state,
                        )
                    })
                    .collect()
            });

            drop(slot_guards);
            return results.into_iter().collect();
        }
    }

    let mut out = Vec::with_capacity(specs.len());
    for spec in specs {
        if let Some(root) = clones_root {
            let wave_id = *wave_seq;
            *wave_seq += 1;
            let clone_dir = root.join(format!("wave-{wave_id}-slot-0"));
            let _guard = TempCloneGuard::new(clone_dir.clone());
            clone_workspace_cow(project_dir, &clone_dir)?;
            let clone_gradlew = resolve_gradlew(&clone_dir)?;
            out.push(execute_single_gradle_run(
                &clone_dir,
                &clone_gradlew,
                params,
                spec,
                turbo_cache_init,
                state,
            )?);
        } else {
            out.push(execute_single_gradle_run(
                project_dir,
                gradlew,
                params,
                spec,
                turbo_cache_init,
                state,
            )?);
        }
    }
    Ok(out)
}

/// [`run_gradle_check_build_with_options`] with default [`CheckBuildOptions`].
pub fn run_gradle_check_build(params: &GradleCheckBuildParams) -> Result<GradleCheckBuildReport> {
    run_gradle_check_build_with_options(params, &CheckBuildOptions::default())
}

pub fn run_gradle_check_build_with_options(
    params: &GradleCheckBuildParams,
    options: &CheckBuildOptions,
) -> Result<GradleCheckBuildReport> {
    run_gradle_check_build_with_roots(params, options, &InitScriptLookupRoots::from_env())
}

fn run_gradle_check_build_with_roots(
    params: &GradleCheckBuildParams,
    options: &CheckBuildOptions,
    lookup_roots: &InitScriptLookupRoots,
) -> Result<GradleCheckBuildReport> {
    if params.tasks.is_empty() {
        bail!("'tasks' must contain at least one Gradle task");
    }
    if params.seeds == 0 {
        bail!("'seeds' must be >= 1");
    }

    let raw_project_dir = PathBuf::from(&params.project_dir);
    if !raw_project_dir.is_dir() {
        bail!("project_dir '{}' does not exist", raw_project_dir.display());
    }
    let project_dir = fs::canonicalize(&raw_project_dir)
        .with_context(|| format!("failed to canonicalize project_dir '{}'", raw_project_dir.display()))?;
    for rel in &params.output_files {
        validate_relative_output_path(&project_dir, rel)?;
    }
    let gradlew = resolve_gradlew(&project_dir)?;
    let provision = decide_plugin_provision(&project_dir, params, options, lookup_roots)?;
    let original_params = params;
    let mut effective_params = params.clone();
    if let PluginProvision::Injected(script) = &provision {
        effective_params
            .gradle_args
            .splice(0..0, ["-I".to_string(), script.display().to_string()]);
    }
    let clean_stale_requested = !options.keep_stale_outputs;
    if clean_stale_requested
        && !params
            .gradle_args
            .iter()
            .any(|a| a.starts_with("-Prewind.cleanStaleOutputs"))
    {
        effective_params
            .gradle_args
            .push("-Prewind.cleanStaleOutputs=true".to_string());
    }
    let params = &effective_params;
    // Variants saved by an earlier check-build call would be misattributed to this one.
    let _ = fs::remove_dir_all(project_dir.join(CHECK_BUILD_VARIANTS_DIR));
    let audit_overlaps = !matches!(
        provision,
        PluginProvision::Disabled | PluginProvision::NotGradleProject | PluginProvision::NotFound(_)
    );
    let run_state =
        CheckBuildRunState::new(&project_dir, audit_overlaps.then_some(params.base_seed));
    let stop_on_conflict = params.stop_on_conflict.unwrap_or(false);
    let has_output_files = !params.output_files.is_empty();
    let overall_started = Instant::now();

    let effective_jobs = if params.parallel_clones {
        params
            .jobs
            .unwrap_or_else(|| {
                std::thread::available_parallelism()
                    .map(|n| n.get())
                    .unwrap_or(2)
            })
            .max(1)
    } else {
        1
    };

    let use_parallel_clones = params.parallel_clones && effective_jobs > 1 && params.seeds > 1;
    let use_cow_clones =
        use_parallel_clones || params.snapshot.mode == crate::snapshot::SnapshotMode::Turbo;
    let (_clones_root_guard, clones_root, pool) = if use_cow_clones {
        let seq = CLONE_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir()
            .join(format!("rewind-gradle-clones-{}-{seq}", std::process::id()));
        fs::create_dir_all(&root).with_context(|| {
            format!("failed to create temp clones root '{}'", root.display())
        })?;
        let guard = TempCloneGuard::new(root.clone());
        let thread_pool = if use_parallel_clones {
            Some(
                rayon::ThreadPoolBuilder::new()
                    .num_threads(effective_jobs)
                    .build()
                    .context("failed to build rayon thread pool for parallel clones")?,
            )
        } else {
            None
        };
        (Some(guard), Some(root), thread_pool)
    } else {
        (None, None, None)
    };

    let turbo_cache_init = if params.snapshot.mode == crate::snapshot::SnapshotMode::Turbo {
        if let Some(ref root) = clones_root {
            let (_, init_script) = crate::build_snapshot::prepare_turbo_build_cache(root)?;
            Some(init_script)
        } else {
            None
        }
    } else {
        None
    };

    let raw_targeted_pairs = if params.targeted {
        discover_targeted_overlap_pairs(&project_dir)
    } else {
        Vec::new()
    };

    let mut tracker = CheckBuildTracker::new(has_output_files, params.seeds as usize);
    let mut wave_seq = 0u64;

    if !params.pairwise && raw_targeted_pairs.is_empty() {
        let specs: Vec<BuildRunSpec> = (0..params.seeds)
            .map(|offset| BuildRunSpec {
                seed: params.base_seed.wrapping_add(offset),
                explicit_task_order: None,
            })
            .collect();
        let chunk_size = if use_parallel_clones { effective_jobs } else { 1 };
        for wave in specs.chunks(chunk_size) {
            let wave_outcomes = execute_wave(
                wave,
                &project_dir,
                &gradlew,
                params,
                clones_root.as_deref(),
                pool.as_ref(),
                &mut wave_seq,
                turbo_cache_init.as_deref(),
                &run_state,
            )?;
            for outcome in wave_outcomes {
                tracker.record(outcome);
            }
            if stop_on_conflict && tracker.conflict_detected() {
                break;
            }
        }
    } else {
        // Run base_seed first to observe the actual executed task set.
        let first_spec = BuildRunSpec {
            seed: params.base_seed,
            explicit_task_order: None,
        };
        tracker.used_seeds.insert(params.base_seed);
        let first_outcomes = execute_wave(
            &[first_spec],
            &project_dir,
            &gradlew,
            params,
            clones_root.as_deref(),
            pool.as_ref(),
            &mut wave_seq,
            turbo_cache_init.as_deref(),
            &run_state,
        )?;
        for outcome in first_outcomes {
            tracker.record(outcome);
        }

        if tracker.observed_tasks.is_empty() {
            tracker.seed_observed_tasks(&params.tasks);
        }

        let targeted_orders = if !raw_targeted_pairs.is_empty() {
            build_targeted_task_orders(
                &tracker.observed_tasks,
                &tracker.covered_pairs,
                &raw_targeted_pairs,
            )
        } else {
            Vec::new()
        };
        let mut targeted_idx = 0usize;

        let pairwise_orders = if params.pairwise {
            generate_pairwise_task_orders(&tracker.observed_tasks, &[])?
        } else {
            Vec::new()
        };
        let mut pairwise_idx = 0usize;
        let candidate_start = params.base_seed.wrapping_add(1);

        while (tracker.outcomes.len() as u64) < params.seeds {
            if stop_on_conflict && tracker.conflict_detected() {
                break;
            }
            if params.pairwise && targeted_idx >= targeted_orders.len() && tracker.all_pairs_covered()
            {
                break;
            }

            let remaining_budget = (params.seeds - tracker.outcomes.len() as u64) as usize;
            let max_wave = if use_parallel_clones {
                effective_jobs.min(remaining_budget)
            } else {
                1
            };

            let mut wave = Vec::with_capacity(max_wave);
            let mut provisional_covered = tracker.covered_pairs.clone();

            while wave.len() < max_wave && targeted_idx < targeted_orders.len() {
                let order = &targeted_orders[targeted_idx];
                targeted_idx += 1;
                let seed = next_unused_seed(candidate_start, &tracker.used_seeds);
                tracker.used_seeds.insert(seed);
                record_pairs_from_order(order, &mut provisional_covered);
                wave.push(BuildRunSpec {
                    seed,
                    explicit_task_order: Some(order.clone()),
                });
            }

            if params.pairwise {
                while pairwise_idx < pairwise_orders.len()
                    && !has_uncovered_pair(&pairwise_orders[pairwise_idx], &tracker.covered_pairs)
                {
                    pairwise_idx += 1;
                }

                if wave.is_empty() && pairwise_idx < pairwise_orders.len() {
                    while wave.len() < max_wave && pairwise_idx < pairwise_orders.len() {
                        let order = &pairwise_orders[pairwise_idx];
                        pairwise_idx += 1;
                        if !has_uncovered_pair(order, &provisional_covered) {
                            continue;
                        }
                        let seed = match select_next_pairwise_seed(
                            &tracker.observed_tasks,
                            &provisional_covered,
                            &tracker.used_seeds,
                            candidate_start,
                        ) {
                            Some((s, _)) => s,
                            None => next_unused_seed(candidate_start, &tracker.used_seeds),
                        };
                        tracker.used_seeds.insert(seed);
                        record_pairs_from_order(order, &mut provisional_covered);
                        wave.push(BuildRunSpec {
                            seed,
                            explicit_task_order: Some(order.clone()),
                        });
                    }
                }

                if wave.is_empty() {
                    while wave.len() < max_wave {
                        let seed = match select_next_pairwise_seed(
                            &tracker.observed_tasks,
                            &provisional_covered,
                            &tracker.used_seeds,
                            candidate_start,
                        ) {
                            Some((s, predicted_order)) => {
                                record_pairs_from_order(&predicted_order, &mut provisional_covered);
                                s
                            }
                            None => next_unused_seed(candidate_start, &tracker.used_seeds),
                        };
                        tracker.used_seeds.insert(seed);
                        wave.push(BuildRunSpec {
                            seed,
                            explicit_task_order: None,
                        });
                    }
                }
            } else if wave.is_empty() {
                while wave.len() < max_wave {
                    let seed = next_unused_seed(candidate_start, &tracker.used_seeds);
                    tracker.used_seeds.insert(seed);
                    wave.push(BuildRunSpec {
                        seed,
                        explicit_task_order: None,
                    });
                }
            }

            let wave_outcomes = execute_wave(
                &wave,
                &project_dir,
                &gradlew,
                params,
                clones_root.as_deref(),
                pool.as_ref(),
                &mut wave_seq,
                turbo_cache_init.as_deref(),
                &run_state,
            )?;
            for outcome in wave_outcomes {
                tracker.record(outcome);
            }
        }
    }

    let mut report = summarize_gradle_outcomes(&tracker.outcomes, has_output_files);
    report.plugin_source = provision.source_label();
    annotate_check_build_report(&mut report, &tracker.outcomes, &run_state, clean_stale_requested);
    match report.status {
        CheckBuildStatus::NotVerified if !report.task_order_verified => {
            report.diagnosis =
                not_verified_diagnosis(&provision, report.total_seeds, report.passed, report.failed);
        }
        CheckBuildStatus::AllFailed if !report.task_order_verified => {
            if let PluginProvision::Injected(script) = &provision {
                // Every seed failed before recording a task order: check whether the injected
                // plugin itself broke the build.
                let control = execute_control_gradle_run(&project_dir, &gradlew, original_params)?;
                let seed_excerpt = report
                    .first_failure
                    .as_ref()
                    .map(|f| short_excerpt(&f.error_excerpt))
                    .unwrap_or_default();
                if control.exit_code == 0 {
                    report.status = CheckBuildStatus::HarnessError;
                    report.diagnosis = format!(
                        "Harness error: all {} seeds failed with the injected init script {} and none recorded a task order, but the same build passes without rewind (control run exit 0). Nothing about task order was verified; the rewind plugin broke this build. Seed error: {}",
                        report.total_seeds,
                        script.display(),
                        if seed_excerpt.is_empty() { "(no output)" } else { seed_excerpt.as_str() }
                    );
                } else {
                    let control_excerpt = short_excerpt(&control.error_excerpt);
                    report.diagnosis = format!(
                        "All {} seeds failed and a control run without the rewind init script and without -Prewind.* properties failed too (exit {}): the failure is independent of task order. Run `rewind build diagnose` to see why the build fails. Control error: {}",
                        report.total_seeds,
                        control.exit_code,
                        if control_excerpt.is_empty() { "(no output)" } else { control_excerpt.as_str() }
                    );
                }
                report.control_run = Some(control);
            }
        }
        _ => {}
    }
    report.total_duration_ms = overall_started.elapsed().as_millis() as u64;
    Ok(report)
}

pub fn summarize_gradle_outcomes(
    outcomes: &[SeedBuildOutcome],
    has_output_files: bool,
) -> GradleCheckBuildReport {
    let total_seeds = outcomes.len();
    let mut passed_runs: Vec<&SeedBuildOutcome> = Vec::new();
    let mut failed_runs: Vec<&SeedBuildOutcome> = Vec::new();

    for o in outcomes {
        if o.exit_code == 0 {
            passed_runs.push(o);
        } else {
            failed_runs.push(o);
        }
    }

    let output_variants = if has_output_files {
        let distinct: BTreeSet<&BTreeMap<String, String>> =
            outcomes.iter().map(|o| &o.output_hashes).collect();
        distinct.len()
    } else {
        0
    };

    let unique_task_orders = outcomes
        .iter()
        .filter(|o| !o.task_order.is_empty())
        .map(|o| o.task_order.as_slice())
        .collect::<BTreeSet<&[String]>>()
        .len();
    let total_duration_ms: u64 = outcomes.iter().map(|o| o.duration_ms).sum();

    let first_failure = failed_runs.first().map(|o| GradleFailureSummary {
        seed: o.seed,
        exit_code: o.exit_code,
        duration_ms: o.duration_ms,
        task_order: o.task_order.clone(),
        error_excerpt: o.error_excerpt.clone(),
        output_hashes: o.output_hashes.clone(),
    });

    let first_passing = passed_runs.first().map(|o| GradlePassingSummary {
        seed: o.seed,
        exit_code: o.exit_code,
        duration_ms: o.duration_ms,
        task_order: o.task_order.clone(),
        output_hashes: o.output_hashes.clone(),
    });

    let passed_n = passed_runs.len();
    let failed_n = failed_runs.len();
    let task_order_verified = outcomes.iter().any(|o| !o.task_order.is_empty());

    // Output paths whose bytes differ between seeds that ran the identical task order: such a
    // difference cannot be attributed to task order.
    let mut output_paths: BTreeSet<&str> = BTreeSet::new();
    for o in outcomes {
        output_paths.extend(o.output_hashes.keys().map(String::as_str));
    }
    let same_order_paths: Vec<String> = output_paths
        .iter()
        .filter(|path| {
            let mut by_order: HashMap<&[String], BTreeSet<&str>> = HashMap::new();
            for o in outcomes.iter().filter(|o| !o.task_order.is_empty()) {
                if let Some(h) = o.output_hashes.get(**path) {
                    by_order.entry(o.task_order.as_slice()).or_default().insert(h.as_str());
                }
            }
            by_order.values().any(|hashes| hashes.len() > 1)
        })
        .map(|p| p.to_string())
        .collect();

    // Requested outputs that no passing seed produced (nothing was compared), and outputs absent
    // in only some passing seeds (that absence is itself a variant).
    let mut missing_outputs: Vec<String> = Vec::new();
    let mut partially_absent: Vec<(String, Vec<u64>)> = Vec::new();
    let mut hashed_in_every_pass = false;
    if has_output_files && !passed_runs.is_empty() {
        for path in &output_paths {
            let absent: Vec<u64> = passed_runs
                .iter()
                .filter(|o| o.output_hashes.get(*path).is_none_or(|h| h == "missing"))
                .map(|o| o.seed)
                .collect();
            if absent.len() == passed_runs.len() {
                missing_outputs.push(path.to_string());
            } else if absent.is_empty() {
                hashed_in_every_pass = true;
            } else {
                partially_absent.push((path.to_string(), absent));
            }
        }
    }

    let mut analyzed_by_output_diff = false;
    let conflicting_task_pairs = if !passed_runs.is_empty() && !failed_runs.is_empty() {
        let pass_orders: Vec<&[String]> =
            passed_runs.iter().map(|o| o.task_order.as_slice()).collect();
        let fail_orders: Vec<&[String]> =
            failed_runs.iter().map(|o| o.task_order.as_slice()).collect();
        analyze_task_order_conflicts(&pass_orders, &fail_orders)
    } else if output_variants > 1 {
        analyzed_by_output_diff = true;
        // Only outputs that are consistent within each task order may be blamed on task order.
        let keyed: Vec<(BTreeMap<&str, &str>, &SeedBuildOutcome)> = outcomes
            .iter()
            .map(|o| {
                let key = o
                    .output_hashes
                    .iter()
                    .filter(|(p, _)| !same_order_paths.contains(*p))
                    .map(|(p, h)| (p.as_str(), h.as_str()))
                    .collect();
                (key, o)
            })
            .collect();
        // Group runs by output hashes: compare the most frequent variant against the rest.
        let mut counts: BTreeMap<&BTreeMap<&str, &str>, usize> = BTreeMap::new();
        for (k, _) in &keyed {
            *counts.entry(k).or_insert(0) += 1;
        }
        if counts.len() > 1 {
            let base = counts
                .iter()
                .max_by_key(|(_, c)| **c)
                .map(|(k, _)| (*k).clone())
                .unwrap_or_default();
            let group_a: Vec<&[String]> = keyed
                .iter()
                .filter(|(k, _)| *k == base)
                .map(|(_, o)| o.task_order.as_slice())
                .collect();
            let group_b: Vec<&[String]> = keyed
                .iter()
                .filter(|(k, _)| *k != base)
                .map(|(_, o)| o.task_order.as_slice())
                .collect();
            analyze_task_order_conflicts(&group_a, &group_b)
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };

    let status = classify_check_build_status(
        total_seeds,
        passed_n,
        failed_n,
        output_variants,
        task_order_verified,
        unique_task_orders,
    );
    let status = match status {
        // A pass/fail split stays order_dependent; otherwise an output nobody produced means
        // the output comparison verified nothing.
        CheckBuildStatus::Clean | CheckBuildStatus::OrderDependent
            if !missing_outputs.is_empty() && failed_n == 0 =>
        {
            CheckBuildStatus::NotVerified
        }
        CheckBuildStatus::OrderDependent if failed_n == 0 && !same_order_paths.is_empty() => {
            CheckBuildStatus::NondeterministicOutput
        }
        other => other,
    };

    let mut diagnosis = if !task_order_verified && status == CheckBuildStatus::NotVerified {
        not_verified_diagnosis(
            &PluginProvision::NotFound(Vec::new()),
            total_seeds,
            passed_n,
            failed_n,
        )
    } else if status == CheckBuildStatus::NotVerified {
        String::new()
    } else if status == CheckBuildStatus::NondeterministicOutput {
        let mut d = format!(
            "Same task order, different bytes: order-independent nondeterminism in the task that writes {} ({output_variants} output variants across {total_seeds} seeds).",
            same_order_paths.join(", ")
        );
        if !conflicting_task_pairs.is_empty() {
            d.push(' ');
            d.push_str(&build_diagnosis(
                total_seeds,
                passed_n,
                failed_n,
                output_variants,
                analyzed_by_output_diff,
                &conflicting_task_pairs,
                task_order_verified,
                unique_task_orders,
                has_output_files,
                hashed_in_every_pass,
            ));
        }
        d
    } else {
        build_diagnosis(
            total_seeds,
            passed_n,
            failed_n,
            output_variants,
            analyzed_by_output_diff,
            &conflicting_task_pairs,
            task_order_verified,
            unique_task_orders,
            has_output_files,
            hashed_in_every_pass,
        )
    };
    if !missing_outputs.is_empty() {
        if !diagnosis.is_empty() {
            diagnosis.push(' ');
        }
        diagnosis.push_str(&format!(
            "Requested output(s) {} were not produced by any passing seed, so nothing was compared for them: check the path (relative to the project directory; a directory is hashed as a tree).",
            missing_outputs.join(", ")
        ));
    }
    for (path, seeds) in &partially_absent {
        let orders: BTreeSet<String> = outcomes
            .iter()
            .filter(|o| seeds.contains(&o.seed) && !o.task_order.is_empty())
            .map(|o| o.task_order.join(","))
            .collect();
        diagnosis.push_str(&format!(
            " {path} was absent in passing seeds {seeds:?}{}.",
            if orders.is_empty() {
                String::new()
            } else {
                format!(
                    " (task orders: {})",
                    orders.into_iter().collect::<Vec<_>>().join(" | ")
                )
            }
        ));
    }

    GradleCheckBuildReport {
        status,
        task_order_verified,
        plugin_source: "none".to_string(),
        control_run: None,
        stale_outputs_cleaned: None,
        missing_outputs,
        output_diffs: Vec::new(),
        total_seeds,
        passed: passed_n,
        failed: failed_n,
        output_variants,
        unique_task_orders,
        total_duration_ms,
        first_failure,
        first_passing,
        conflicting_task_pairs,
        diagnosis,
    }
}

/// Identify task pairs `(taskA, taskB)` whose relative order (`taskA` before `taskB` in passing
/// runs vs `taskB` before `taskA` in failing runs) separates passing runs from failing runs.
pub fn analyze_task_order_conflicts(
    pass_orders: &[&[String]],
    fail_orders: &[&[String]],
) -> Vec<ConflictingTaskPair> {
    if pass_orders.is_empty() || fail_orders.is_empty() {
        return Vec::new();
    }

    let pass_pos: Vec<HashMap<&str, usize>> = pass_orders.iter().map(|o| index_map(o)).collect();
    let fail_pos: Vec<HashMap<&str, usize>> = fail_orders.iter().map(|o| index_map(o)).collect();

    let mut all_tasks: BTreeSet<&str> = BTreeSet::new();
    for order in pass_orders.iter().chain(fail_orders.iter()) {
        for task in *order {
            all_tasks.insert(task.as_str());
        }
    }
    let tasks: Vec<&str> = all_tasks.into_iter().collect();

    let mut perfect: Vec<ConflictingTaskPair> = Vec::new();
    let mut best_imperfect: Vec<(f64, ConflictingTaskPair)> = Vec::new();

    for i in 0..tasks.len() {
        for j in (i + 1)..tasks.len() {
            let u = tasks[i];
            let v = tasks[j];

            let mut pass_uv = 0usize;
            let mut pass_vu = 0usize;
            for pos in &pass_pos {
                if let (Some(&pu), Some(&pv)) = (pos.get(u), pos.get(v)) {
                    if pu < pv {
                        pass_uv += 1;
                    } else if pv < pu {
                        pass_vu += 1;
                    }
                }
            }

            let mut fail_uv = 0usize;
            let mut fail_vu = 0usize;
            for pos in &fail_pos {
                match (pos.get(u), pos.get(v)) {
                    (Some(&pu), Some(&pv)) => {
                        if pu < pv {
                            fail_uv += 1;
                        } else if pv < pu {
                            fail_vu += 1;
                        }
                    }
                    // Without `--continue`, Gradle aborts as soon as a task fails: if `v` ran
                    // and `u` did not run at all, `v` ran before `u` could execute.
                    (None, Some(_)) => fail_vu += 1,
                    (Some(_), None) => fail_uv += 1,
                    (None, None) => {}
                }
            }

            let pass_total = pass_uv + pass_vu;
            let fail_total = fail_uv + fail_vu;
            if pass_total == 0 || fail_total == 0 {
                continue;
            }

            // Check orientation (u before v in pass, v before u in fail) and vice versa.
            let candidates = [
                (u, v, pass_uv, pass_vu, fail_vu, fail_uv),
                (v, u, pass_vu, pass_uv, fail_uv, fail_vu),
            ];

            for (earlier, later, pass_match, pass_opp, fail_match, fail_opp) in candidates {
                if pass_match == 0 || fail_match == 0 {
                    continue;
                }
                if pass_opp == 0 && fail_opp == 0 {
                    perfect.push(ConflictingTaskPair {
                        earlier_in_pass: earlier.to_string(),
                        later_in_pass: later.to_string(),
                        pass_count: pass_match,
                        fail_count: fail_match,
                        ..Default::default()
                    });
                } else if pass_match > pass_opp && fail_match > fail_opp {
                    let score = (pass_match as f64 / pass_total as f64)
                        + (fail_match as f64 / fail_total as f64);
                    best_imperfect.push((
                        score,
                        ConflictingTaskPair {
                            earlier_in_pass: earlier.to_string(),
                            later_in_pass: later.to_string(),
                            pass_count: pass_match,
                            fail_count: fail_match,
                            ..Default::default()
                        },
                    ));
                }
            }
        }
    }

    if !perfect.is_empty() {
        perfect.sort_by(|a, b| {
            a.earlier_in_pass
                .cmp(&b.earlier_in_pass)
                .then_with(|| a.later_in_pass.cmp(&b.later_in_pass))
        });
        return perfect;
    }

    if best_imperfect.is_empty() {
        return Vec::new();
    }

    let max_score = best_imperfect
        .iter()
        .map(|(s, _)| *s)
        .fold(f64::NEG_INFINITY, f64::max);

    let mut top: Vec<ConflictingTaskPair> = best_imperfect
        .into_iter()
        .filter(|(s, _)| (max_score - *s).abs() < 1e-9)
        .map(|(_, p)| p)
        .collect();
    top.sort_by(|a, b| {
        a.earlier_in_pass
            .cmp(&b.earlier_in_pass)
            .then_with(|| a.later_in_pass.cmp(&b.later_in_pass))
    });
    top
}

/// Bytes of `entry` inside a ZIP/JAR, or of the whole file when it is not an archive.
fn read_artifact_entry_bytes(path: &Path, entry: &str) -> Option<Vec<u8>> {
    let bytes = fs::read(path).ok()?;
    if bytes.starts_with(b"PK\x03\x04") || bytes.starts_with(b"PK\x05\x06") {
        crate::artifact_diff::read_zip_entries_with_data(&bytes)
            .ok()?
            .into_iter()
            .find(|(info, _)| info.name == entry)
            .map(|(_, data)| data)
    } else {
        Some(bytes)
    }
}

/// First line pair that differs between two texts (`None` when identical).
fn first_differing_line_pair(a: &str, b: &str) -> Option<(String, String)> {
    let (mut la, mut lb) = (a.lines(), b.lines());
    loop {
        match (la.next(), lb.next()) {
            (None, None) => return None,
            (x, y) if x == y => continue,
            (x, y) => {
                return Some((
                    x.unwrap_or("<end of file>").to_string(),
                    y.unwrap_or("<end of file>").to_string(),
                ))
            }
        }
    }
}

const TEXT_DIFF_MAX_BYTES: usize = 64 * 1024;

/// For a small UTF-8 text entry (manifest, `.properties`, ...), its first differing line pair.
fn first_differing_text_lines(path_a: &Path, path_b: &Path, entry: &str) -> Option<(String, String)> {
    let a = read_artifact_entry_bytes(path_a, entry)?;
    let b = read_artifact_entry_bytes(path_b, entry)?;
    if a.len() > TEXT_DIFF_MAX_BYTES || b.len() > TEXT_DIFF_MAX_BYTES {
        return None;
    }
    first_differing_line_pair(std::str::from_utf8(&a).ok()?, std::str::from_utf8(&b).ok()?)
}

fn serde_label<T: Serialize>(v: &T) -> String {
    serde_json::to_value(v)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

/// True when two seeds with the identical recorded task order produced different bytes for `path`.
fn output_differs_within_same_order(outcomes: &[SeedBuildOutcome], path: &str) -> bool {
    let mut by_order: HashMap<&[String], &str> = HashMap::new();
    for o in outcomes.iter().filter(|o| !o.task_order.is_empty()) {
        let Some(h) = o.output_hashes.get(path) else {
            continue;
        };
        if let Some(prev) = by_order.insert(o.task_order.as_slice(), h.as_str()) {
            if prev != h {
                return true;
            }
        }
    }
    false
}

/// Compare the first two saved variants of each output path with `artifact_diff`.
fn explain_output_variants(
    outcomes: &[SeedBuildOutcome],
    state: &CheckBuildRunState,
) -> Vec<OutputDiffExplanation> {
    let variants = state.variants.lock().unwrap_or_else(|e| e.into_inner());
    let mut out = Vec::new();
    for (path, saved) in variants.iter() {
        let (Some(a), Some(b)) = (saved.first(), saved.get(1)) else {
            continue;
        };
        let seeds_with = |hash: &str| -> Vec<u64> {
            outcomes
                .iter()
                .filter(|o| o.output_hashes.get(path).is_some_and(|h| h == hash))
                .map(|o| o.seed)
                .collect()
        };
        let mut explanation = OutputDiffExplanation {
            path: path.clone(),
            variant_a: a.saved.display().to_string(),
            variant_b: b.saved.display().to_string(),
            seeds_a: seeds_with(&a.hash),
            seeds_b: seeds_with(&b.hash),
            same_order_differs: output_differs_within_same_order(outcomes, path),
            categories: Vec::new(),
            entries: Vec::new(),
            remediations: Vec::new(),
        };
        match crate::artifact_diff::diff_artifacts(&a.saved, &b.saved, 500) {
            Ok(diff) => {
                use crate::artifact_diff::EntryDiffKind;
                explanation.categories = diff.categories.iter().map(serde_label).collect();
                explanation.remediations = diff.remediations.clone();
                // Content changes say more than timestamp-only or ordering entries.
                let rank = |k: EntryDiffKind| match k {
                    EntryDiffKind::ContentChanged
                    | EntryDiffKind::OnlyInA
                    | EntryDiffKind::OnlyInB => 0,
                    EntryDiffKind::MetadataChanged | EntryDiffKind::OrderChanged => 1,
                    EntryDiffKind::TimestampChanged => 2,
                };
                let mut entries: Vec<&crate::artifact_diff::ArtifactEntryDiff> =
                    diff.entry_diffs.iter().collect();
                entries.sort_by_key(|e| rank(e.kind));
                explanation.entries = entries
                    .into_iter()
                    .take(5)
                    .map(|e| {
                        let mut detail = e.detail.clone();
                        if e.kind == EntryDiffKind::ContentChanged {
                            if let Some((la, lb)) =
                                first_differing_text_lines(&a.saved, &b.saved, &e.path)
                            {
                                detail = format!("{detail}; first differing line: `{la}` vs `{lb}`");
                            }
                        }
                        OutputDiffEntry {
                            path: e.path.clone(),
                            kind: serde_label(&e.kind),
                            detail,
                        }
                    })
                    .collect();
            }
            Err(err) => {
                explanation.entries.push(OutputDiffEntry {
                    path: path.clone(),
                    kind: "diff_error".to_string(),
                    detail: format!("{err:#}"),
                });
            }
        }
        out.push(explanation);
    }
    out
}

/// `(task_a, task_b, kind, paths, remediation)` from a `hermeticity-report.json` `taskOverlaps` list.
fn parse_task_overlaps(raw: &str) -> Vec<(String, String, String, Vec<String>, String)> {
    let Ok(root) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };
    let Some(items) = root.get("taskOverlaps").and_then(Value::as_array) else {
        return Vec::new();
    };
    let field = |obj: &serde_json::Map<String, Value>, keys: &[&str]| -> String {
        keys.iter()
            .find_map(|k| obj.get(*k).and_then(Value::as_str))
            .unwrap_or("")
            .trim()
            .to_string()
    };
    items
        .iter()
        .filter_map(Value::as_object)
        .filter_map(|obj| {
            let a = field(obj, &["taskA", "producerTask", "task_a"]);
            let b = field(obj, &["taskB", "consumerTask", "task_b"]);
            if a.is_empty() || b.is_empty() || a == b {
                return None;
            }
            let mut paths: Vec<String> = obj
                .get("overlappingPaths")
                .and_then(Value::as_array)
                .map(|v| v.iter().filter_map(Value::as_str).map(str::to_string).collect())
                .unwrap_or_default();
            let single = field(obj, &["overlappingPath"]);
            if !single.is_empty() && !paths.contains(&single) {
                paths.push(single);
            }
            Some((
                a,
                b,
                field(obj, &["kind"]),
                paths,
                field(obj, &["remediation"]),
            ))
        })
        .collect()
}

fn overlap_task_matches(report_task: &str, pair_task: &str) -> bool {
    report_task == pair_task
        || (!report_task.contains(':') && pair_task.rsplit(':').next() == Some(report_task))
}

/// Attach the overlap audit to matching conflicting pairs and lead the diagnosis with it.
fn annotate_pairs_with_overlaps(report: &mut GradleCheckBuildReport, raw: &str) {
    let overlaps = parse_task_overlaps(raw);
    let mut leads: Vec<String> = Vec::new();
    for pair in &mut report.conflicting_task_pairs {
        let found = overlaps.iter().find(|(a, b, ..)| {
            (overlap_task_matches(a, &pair.earlier_in_pass)
                && overlap_task_matches(b, &pair.later_in_pass))
                || (overlap_task_matches(a, &pair.later_in_pass)
                    && overlap_task_matches(b, &pair.earlier_in_pass))
        });
        let Some((_, _, kind, paths, remediation)) = found else {
            continue;
        };
        pair.shared_paths = paths.clone();
        pair.overlap_kind = Some(kind.clone()).filter(|k| !k.is_empty());
        pair.overlap_remediation = Some(remediation.clone()).filter(|r| !r.is_empty());
        let shared = if paths.is_empty() {
            "overlapping paths".to_string()
        } else {
            paths.join(", ")
        };
        let verb = if kind == "write_write_overlap" {
            "write"
        } else {
            "touch"
        };
        leads.push(format!(
            "Both {} and {} {verb} {shared}: give each task its own output, or make one depend on the other.{}",
            pair.earlier_in_pass,
            pair.later_in_pass,
            if remediation.is_empty() {
                String::new()
            } else {
                format!(" ({remediation})")
            }
        ));
    }
    if !leads.is_empty() {
        report.diagnosis = format!("{} {}", leads.join(" "), report.diagnosis);
    }
}

/// Fill the report fields that need run state: stale-output cleaning, saved output variants,
/// and the overlap audit of the first seed.
fn annotate_check_build_report(
    report: &mut GradleCheckBuildReport,
    outcomes: &[SeedBuildOutcome],
    state: &CheckBuildRunState,
    clean_stale_requested: bool,
) {
    report.stale_outputs_cleaned = state
        .stale_cleaned
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .copied()
        .max();
    if clean_stale_requested && report.stale_outputs_cleaned.is_none() && report.task_order_verified
    {
        report.diagnosis.push_str(
            " Stale-output cleaning was requested (-Prewind.cleanStaleOutputs=true) but no seed reported `# rewind cleanedStaleOutputs` in task-order.txt: the rewind plugin in use predates it, so outputs left by earlier seeds may have masked a missing task dependency.",
        );
    }

    report.output_diffs = explain_output_variants(outcomes, state);
    if report.status == CheckBuildStatus::NondeterministicOutput {
        if let Some(d) = report.output_diffs.iter().find(|d| d.same_order_differs) {
            if let Some(top) = d.entries.first() {
                report.diagnosis.push_str(&format!(
                    " Top difference in {}: {} {} ({}).",
                    d.path, top.path, top.kind, top.detail
                ));
            }
            if let Some(fix) = d.remediations.first() {
                report.diagnosis.push_str(&format!(" Remediation: {fix}"));
            }
        }
    }

    let overlap = state
        .overlap_report
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if let Some(raw) = overlap {
        annotate_pairs_with_overlaps(report, &raw);
    }
}

fn classify_check_build_status(
    total_seeds: usize,
    passed: usize,
    failed: usize,
    output_variants: usize,
    task_order_verified: bool,
    unique_task_orders: usize,
) -> CheckBuildStatus {
    if total_seeds > 0 && failed == total_seeds {
        CheckBuildStatus::AllFailed
    } else if total_seeds == 0
        || passed == 0
        || !task_order_verified
        || (unique_task_orders == 0 && output_variants == 0)
    {
        CheckBuildStatus::NotVerified
    } else if (passed > 0 && failed > 0) || output_variants > 1 {
        CheckBuildStatus::OrderDependent
    } else {
        CheckBuildStatus::Clean
    }
}

fn index_map(order: &[String]) -> HashMap<&str, usize> {
    let mut map = HashMap::with_capacity(order.len());
    for (idx, task) in order.iter().enumerate() {
        map.entry(task.as_str()).or_insert(idx);
    }
    map
}

/// `tasks.named("x") { mustRunAfter(":y") }` for the build file of `later`'s project.
fn format_must_run_after_hint(later: &str, earlier: &str) -> String {
    let (later_project, later_name) = match later.rfind(':') {
        Some(i) => (&later[..i], &later[i + 1..]),
        None => ("", later),
    };
    let earlier_project = earlier.rfind(':').map_or("", |i| &earlier[..i]);
    let named = format!("tasks.named(\"{later_name}\") {{ mustRunAfter(\"{earlier}\") }}");
    if later_project.is_empty() || later_project == earlier_project {
        // Root project, or both tasks in one project: goes in that project's build file.
        named
    } else {
        // `:p:x` is configured from `p`'s build file, or from the root via `project(":p")`.
        format!("project(\"{later_project}\").{named}")
    }
}

#[allow(clippy::too_many_arguments)]
fn build_diagnosis(
    total_seeds: usize,
    passed: usize,
    failed: usize,
    output_variants: usize,
    analyzed_by_output_diff: bool,
    pairs: &[ConflictingTaskPair],
    had_task_order: bool,
    unique_task_orders: usize,
    has_output_files: bool,
    hashed_in_every_pass: bool,
) -> String {
    if failed == 0 && output_variants <= 1 {
        if !had_task_order {
            return format!(
                "All {total_seeds} runs exited 0, but build/reports/rewind/task-order.txt was not produced (unique_task_orders=0); no task-order permutation was verified. Pass `--init-script <rewind-init.gradle.kts>` or apply the dev.rewind.jvm Gradle plugin."
            );
        }
        return if has_output_files && hashed_in_every_pass {
            format!(
                "All {total_seeds} task-order seeds passed cleanly across {unique_task_orders} task order(s) with deterministic output hashes (1 variant)."
            )
        } else {
            format!(
                "All {total_seeds} task-order seeds passed cleanly across {unique_task_orders} task order(s); build outputs were not compared (only exit codes and task order). Pass --output-file to check that artifacts are byte-identical."
            )
        };
    }

    if passed == 0 {
        return format!(
            "All {total_seeds} task-order seeds failed (no passing seed to compare ordering against){}. Run `rewind build diagnose` to see why the build fails.",
            if had_task_order {
                ""
            } else {
                "; no seed recorded a task order either"
            }
        );
    }

    if !had_task_order {
        return format!(
            "{passed}/{total_seeds} seeds passed and {failed} failed, but build/reports/rewind/task-order.txt was not produced. Ensure the dev.rewind.jvm Gradle plugin is applied."
        );
    }

    if pairs.is_empty() {
        return if analyzed_by_output_diff {
            format!(
                "All {total_seeds} seeds exited 0, but {output_variants} distinct output hash variants were observed; no single task-order pair separated the variants."
            )
        } else {
            format!(
                "{passed}/{total_seeds} seeds passed and {failed} failed, but no consistent task-order pair separated passing from failing runs."
            )
        };
    }

    let formatted_pairs: Vec<String> = pairs
        .iter()
        .take(5)
        .map(|p| {
            if analyzed_by_output_diff {
                format!(
                    "{} -> {} (variant A in {} seeds, variant B in {} seeds when reversed)",
                    p.earlier_in_pass, p.later_in_pass, p.pass_count, p.fail_count
                )
            } else {
                format!(
                    "{} -> {} (passed {}x, failed {}x when reversed)",
                    p.earlier_in_pass, p.later_in_pass, p.pass_count, p.fail_count
                )
            }
        })
        .collect();

    let header = if analyzed_by_output_diff {
        format!(
            "Nondeterministic build outputs detected ({output_variants} output variants across {total_seeds} seeds)."
        )
    } else {
        format!(
            "Order-dependent build flakiness detected: {passed}/{total_seeds} seeds passed, {failed} failed."
        )
    };

    let hint = format!(
        "Suggested fix: declare an explicit dependency or `{}`.",
        format_must_run_after_hint(&pairs[0].later_in_pass, &pairs[0].earlier_in_pass)
    );

    format!(
        "{header} Conflicting task orderings: {}. {hint}",
        formatted_pairs.join("; ")
    )
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct GradleDiagnoseParams {
    pub project_dir: Option<String>,
    pub report_path: Option<String>,
    #[serde(default = "default_max_stack_frames")]
    pub max_stack_frames: usize,
}

fn default_max_stack_frames() -> usize {
    15
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct DiagnosedFailedTask {
    pub task_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_type: Option<String>,
    /// The concrete root cause when known, otherwise Gradle's top-level message.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stack_trace: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stack_frames_omitted: Option<usize>,
    /// Deepest concrete cause (skips wrappers such as "Execution failed for task").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root_cause: Option<String>,
    /// Gradle's top-level wrapper message ("Execution failed for task ':x'.").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wrapper_message: Option<String>,
    /// Root-cause kind (`missing_file`, `missing_class`, `compilation`, `dependency_not_found`,
    /// `dependency_resolution_network`, `script_evaluation`, `task_failure`, `generic`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root_cause_kind: Option<String>,
    /// Gradle's `* Where:` location from the console log.
    #[serde(rename = "where", skip_serializing_if = "Option::is_none")]
    pub where_location: Option<crate::gradle::failure::GradleWhere>,
    /// First compiler errors from the console log (compilation failures).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub compiler_errors: Vec<crate::gradle::failure::CompilerError>,
    /// The task's forked worker died (report `processLedger` / `crashDiagnostics`, or Gradle's
    /// `Gradle Test Executor N` pseudo-test): exit code, signal, duration and heap arguments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_exit: Option<crate::gradle::failure::WorkerExit>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct DiagnosedFailedTest {
    pub class_name: String,
    pub method_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stack_trace: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stack_frames_omitted: Option<usize>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct DiagnoseNextAction {
    pub tool: String,
    pub args: Value,
    pub reason: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct GradleDiagnoseReport {
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    pub project_dir: String,
    pub report_path: String,
    pub report_found: bool,
    pub xml_files_scanned: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gradle_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub java_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_order_seed: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rewind_seed: Option<Value>,
    pub executed_tasks: Vec<String>,
    pub failed_tasks: Vec<DiagnosedFailedTask>,
    pub failed_tests: Vec<DiagnosedFailedTest>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failure_classifications: Vec<crate::log_signatures::LogSignatureMatch>,
    /// Failures parsed from Gradle's console failure block (`--log`), including
    /// configuration-time failures that never produce a `failure-report.json`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub log_failures: Vec<crate::gradle::failure::GradleLogFailure>,
    /// Which evidence decided `status` (report, JUnit XML, console log), including a note when
    /// the console log and failure-report.json disagree (the log wins).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence: Vec<String>,
    /// `hangAnalysis` of failure-report.json, passed through when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hang_analysis: Option<Value>,
    /// failure-report.json was written by a previous build (its failed tasks are absent from
    /// this build's console log) and was ignored.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub report_stale: bool,
    pub next_actions: Vec<DiagnoseNextAction>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawStackTrace {
    Text(String),
    Lines(Vec<String>),
}

impl RawStackTrace {
    fn as_string(&self) -> String {
        match self {
            RawStackTrace::Text(s) => s.clone(),
            RawStackTrace::Lines(lines) => lines.join("\n"),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawTaskEntry {
    Path(String),
    Obj {
        #[serde(alias = "taskPath", alias = "task_path", alias = "task", alias = "name")]
        path: String,
    },
}

impl RawTaskEntry {
    fn as_path(&self) -> &str {
        match self {
            RawTaskEntry::Path(s) => s.as_str(),
            RawTaskEntry::Obj { path } => path.as_str(),
        }
    }
}

#[derive(Debug, Deserialize)]
struct RawFailureDetail {
    message: Option<String>,
    description: Option<String>,
    #[serde(default)]
    causes: Vec<RawFailureDetail>,
}

impl RawFailureDetail {
    fn best_message(&self) -> Option<String> {
        non_empty_opt(self.message.clone())
            .or_else(|| non_empty_opt(self.description.clone()))
            .or_else(|| self.causes.iter().find_map(RawFailureDetail::best_message))
    }
}

impl crate::gradle::failure::CauseNode for RawFailureDetail {
    fn texts(&self) -> Vec<&str> {
        [self.message.as_deref(), self.description.as_deref()]
            .into_iter()
            .flatten()
            .collect()
    }
    fn children(&self) -> &[Self] {
        &self.causes
    }
}

#[derive(Debug, Deserialize)]
struct RawFailedTaskObj {
    #[serde(alias = "taskPath", alias = "task_path", alias = "task", alias = "name")]
    path: String,
    #[serde(alias = "failureType", alias = "type", alias = "exception", alias = "exceptionClass")]
    failure_type: Option<String>,
    #[serde(alias = "error")]
    message: Option<String>,
    #[serde(alias = "stackTrace", alias = "stack_trace", alias = "stacktrace", alias = "stackTraceTop", alias = "frames")]
    stack_trace: Option<RawStackTrace>,
    #[serde(default)]
    failures: Vec<RawFailureDetail>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawFailedTaskEntry {
    Path(String),
    Obj(RawFailedTaskObj),
}

#[derive(Debug, Deserialize)]
struct RawFailedTest {
    #[serde(default, alias = "className", alias = "classname")]
    class_name: Option<String>,
    #[serde(alias = "methodName", alias = "testName", alias = "name")]
    method_name: String,
    #[serde(alias = "taskPath", alias = "task")]
    task_path: Option<String>,
    #[serde(alias = "failureType", alias = "type", alias = "exceptionType", alias = "exceptionClass")]
    failure_type: Option<String>,
    #[serde(alias = "error")]
    message: Option<String>,
    #[serde(alias = "stackTrace", alias = "stack_trace", alias = "stacktrace", alias = "stackTraceTop", alias = "frames")]
    stack_trace: Option<RawStackTrace>,
}

#[derive(Debug, Default, Deserialize)]
struct RawFailureReport {
    #[serde(alias = "schemaVersion")]
    schema_version: Option<String>,
    status: Option<String>,
    kind: Option<String>,
    #[serde(alias = "gradleVersion")]
    gradle_version: Option<String>,
    #[serde(alias = "javaVersion")]
    java_version: Option<String>,
    #[serde(alias = "taskOrderSeed")]
    task_order_seed: Option<Value>,
    #[serde(alias = "rewindSeed")]
    rewind_seed: Option<Value>,
    #[serde(default, alias = "executedTasks")]
    executed_tasks: Vec<RawTaskEntry>,
    #[serde(default, alias = "failedTasks")]
    failed_tasks: Vec<RawFailedTaskEntry>,
    #[serde(default, alias = "failedTests")]
    failed_tests: Vec<RawFailedTest>,
    #[serde(default, alias = "crashDiagnostics")]
    crash_diagnostics: Option<RawCrashDiagnostics>,
    #[serde(default, alias = "processLedger")]
    process_ledger: Option<Vec<RawLedgerEntry>>,
    #[serde(default, alias = "hangAnalysis")]
    hang_analysis: Option<Value>,
}

/// `crashDiagnostics` of a Layer 0 failure report (worker / JVM crash evidence).
#[derive(Debug, Default, Deserialize)]
struct RawCrashDiagnostics {
    #[serde(default, alias = "crashKind")]
    crash_kind: Option<String>,
    #[serde(default, alias = "exitCode")]
    exit_code: Option<i64>,
    #[serde(default)]
    signal: Option<String>,
    #[serde(default, alias = "hsErrExcerpt")]
    hs_err_excerpt: Option<Value>,
}

/// One `processLedger` entry: a forked process (worker daemon, test worker) of a task.
#[derive(Debug, Default, Deserialize)]
struct RawLedgerEntry {
    #[serde(default, alias = "taskPath")]
    task_path: Option<String>,
    #[serde(default, alias = "taskType")]
    task_type: Option<String>,
    #[serde(default)]
    argv: Option<Vec<String>>,
    #[serde(default, alias = "exitCode")]
    exit_code: Option<i64>,
    #[serde(default)]
    signal: Option<String>,
    #[serde(default, alias = "durationMs")]
    duration_ms: Option<u64>,
}

#[derive(Clone, Debug)]
struct TestFailureCandidate {
    class_name: String,
    method_name: String,
    task_path: Option<String>,
    failure_type: Option<String>,
    message: Option<String>,
    raw_stack_trace: Option<String>,
}

fn non_empty_opt(s: Option<String>) -> Option<String> {
    s.map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

fn truncate_stack_trace(raw: Option<&str>, max_frames: usize) -> (Option<String>, Option<usize>) {
    let Some(raw_str) = raw else {
        return (None, None);
    };
    let mut lines: Vec<&str> = raw_str
        .lines()
        .map(|l| l.trim_end_matches('\r'))
        .collect();
    while lines.first().is_some_and(|l| l.trim().is_empty()) {
        lines.remove(0);
    }
    while lines.last().is_some_and(|l| l.trim().is_empty()) {
        lines.pop();
    }
    if lines.is_empty() {
        return (None, None);
    }
    if max_frames == 0 {
        return (None, Some(lines.len()));
    }
    if lines.len() <= max_frames {
        return (Some(lines.join("\n")), None);
    }
    // Keep `Caused by:` sections below the cut: the real cause usually lives there.
    let (kept, omitted) = crate::gradle::failure::truncate_stack_keep_causes(&lines, max_frames);
    (Some(kept), (omitted > 0).then_some(omitted))
}

/// Normalize JUnit 5 display method suffixes such as `myTest()` or `paramTest(int)[1]`
/// into bare Java method names for deduplication and `rewind_check` targeting.
fn normalize_junit_method_name(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(paren_idx) = trimmed.find('(') {
        let prefix = &trimmed[..paren_idx];
        if !prefix.is_empty() && !prefix.chars().any(char::is_whitespace) {
            return prefix.to_string();
        }
    }
    trimmed.to_string()
}

fn resolve_diagnose_project_dir(project_dir: Option<&str>) -> Result<PathBuf> {
    let raw = match project_dir.map(str::trim).filter(|s| !s.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => std::env::current_dir().context("failed to determine current working directory")?,
    };
    if !raw.is_dir() {
        bail!("project_dir '{}' does not exist", raw.display());
    }
    fs::canonicalize(&raw)
        .with_context(|| format!("failed to canonicalize project_dir '{}'", raw.display()))
}

fn resolve_diagnose_report_path(project_dir: &Path, report_path: Option<&str>) -> PathBuf {
    match report_path.map(str::trim).filter(|s| !s.is_empty()) {
        Some(rp) => {
            let p = PathBuf::from(rp);
            if p.is_absolute() {
                p
            } else {
                project_dir.join(p)
            }
        }
        None => project_dir.join("build/reports/rewind/failure-report.json"),
    }
}

fn collect_junit_xml_files(project_dir: &Path) -> Result<Vec<PathBuf>> {
    const MAX_DEPTH: usize = 6;
    const SKIP_DIRS: [&str; 4] = [".git", ".gradle", "node_modules", "target"];

    let mut found = Vec::new();
    let mut stack: Vec<(PathBuf, usize, bool)> = vec![(project_dir.to_path_buf(), 0, false)];

    while let Some((dir, depth, in_test_results)) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let Ok(ftype) = entry.file_type() else {
                continue;
            };
            let name_os = entry.file_name();
            let Some(name) = name_os.to_str() else {
                continue;
            };
            let path = entry.path();

            if ftype.is_file() {
                if in_test_results && name.starts_with("TEST-") && name.ends_with(".xml") {
                    found.push(path);
                }
                continue;
            }

            if !ftype.is_dir() || depth >= MAX_DEPTH {
                continue;
            }
            if SKIP_DIRS.contains(&name) {
                continue;
            }

            if in_test_results {
                stack.push((path, depth + 1, true));
            } else if name == "build" {
                let test_results_dir = path.join("test-results");
                if test_results_dir.is_dir() && depth + 2 <= MAX_DEPTH {
                    stack.push((test_results_dir, depth + 2, true));
                }
            } else {
                stack.push((path, depth + 1, false));
            }
        }
    }

    found.sort();
    Ok(found)
}

fn infer_test_task_path_from_xml(project_dir: &Path, xml_path: &Path) -> Option<String> {
    let rel = xml_path.strip_prefix(project_dir).ok()?;
    let comps: Vec<&str> = rel
        .components()
        .filter_map(|c| c.as_os_str().to_str())
        .collect();
    let build_idx = comps.iter().position(|&c| c == "build")?;
    if comps.get(build_idx + 1) != Some(&"test-results") {
        return None;
    }
    let suite_task = comps
        .get(build_idx + 2)
        .filter(|&&s| !s.starts_with("TEST-"))
        .copied()
        .unwrap_or("test");
    if build_idx == 0 {
        Some(format!(":{suite_task}"))
    } else {
        let project_prefix = comps[..build_idx].join(":");
        Some(format!(":{project_prefix}:{suite_task}"))
    }
}

fn unescape_xml(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp..];
        if let Some(semi) = after.find(';') {
            let entity = &after[1..semi];
            let decoded = match entity {
                "lt" => Some('<'),
                "gt" => Some('>'),
                "amp" => Some('&'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                    u32::from_str_radix(&entity[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                }
                _ if entity.starts_with('#') => {
                    entity[1..].parse::<u32>().ok().and_then(char::from_u32)
                }
                _ => None,
            };
            if let Some(ch) = decoded {
                out.push(ch);
                rest = &after[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = &after[1..];
    }
    out.push_str(rest);
    out
}

#[derive(Debug)]
struct ParsedXmlTag {
    name: String,
    attrs: HashMap<String, String>,
    is_closing: bool,
    is_self_closing: bool,
}

fn parse_xml_tag(raw_inside: &str) -> Option<ParsedXmlTag> {
    let mut s = raw_inside.trim();
    if s.is_empty() {
        return None;
    }
    let is_closing = if let Some(stripped) = s.strip_prefix('/') {
        s = stripped.trim_start();
        true
    } else {
        false
    };
    let is_self_closing = if !is_closing && s.ends_with('/') {
        s = s[..s.len() - 1].trim_end();
        true
    } else {
        false
    };

    let name_end = s.find(char::is_whitespace).unwrap_or(s.len());
    let name = s[..name_end].to_string();
    if name.is_empty() {
        return None;
    }

    let mut attrs = HashMap::new();
    if !is_closing && name_end < s.len() {
        let mut rest = s[name_end..].trim_start();
        while !rest.is_empty() {
            let Some(eq_idx) = rest.find('=') else {
                break;
            };
            let key = rest[..eq_idx].trim().to_string();
            rest = rest[eq_idx + 1..].trim_start();
            let mut chars = rest.chars();
            let Some(first) = chars.next() else {
                break;
            };
            if first == '"' || first == '\'' {
                let after_quote = &rest[first.len_utf8()..];
                if let Some(end_q) = after_quote.find(first) {
                    let val = unescape_xml(&after_quote[..end_q]);
                    if !key.is_empty() {
                        attrs.insert(key, val);
                    }
                    rest = after_quote[end_q + first.len_utf8()..].trim_start();
                } else {
                    break;
                }
            } else {
                let end_v = rest.find(char::is_whitespace).unwrap_or(rest.len());
                let val = unescape_xml(&rest[..end_v]);
                if !key.is_empty() {
                    attrs.insert(key, val);
                }
                rest = rest[end_v..].trim_start();
            }
        }
    }

    Some(ParsedXmlTag {
        name,
        attrs,
        is_closing,
        is_self_closing,
    })
}

fn find_tag_close(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return Some(i),
            None => {}
        }
        i += 1;
    }
    None
}

fn parse_junit_xml_failures(xml: &str, inferred_task_path: Option<&str>) -> Vec<TestFailureCandidate> {
    struct ActiveFailure {
        class_name: String,
        method_name: String,
        failure_type: Option<String>,
        message: Option<String>,
        tag_name: String,
        body: String,
    }

    let mut results = Vec::new();
    let mut suite_name: Option<String> = None;
    let mut current_testcase: Option<(String, String)> = None;
    let mut active_failure: Option<ActiveFailure> = None;

    let bytes = xml.as_bytes();
    let mut pos = 0usize;

    while pos < bytes.len() {
        let Some(rel_lt) = xml[pos..].find('<') else {
            if let Some(active) = active_failure.as_mut() {
                active.body.push_str(&unescape_xml(&xml[pos..]));
            }
            break;
        };
        let lt = pos + rel_lt;
        if lt > pos {
            if let Some(active) = active_failure.as_mut() {
                active.body.push_str(&unescape_xml(&xml[pos..lt]));
            }
        }

        let tail = &xml[lt..];
        if tail.starts_with("<!--") {
            if let Some(end) = tail.find("-->") {
                pos = lt + end + 3;
            } else {
                break;
            }
            continue;
        }
        if tail.starts_with("<![CDATA[") {
            if let Some(end) = tail.find("]]>") {
                if let Some(active) = active_failure.as_mut() {
                    active.body.push_str(&tail[9..end]);
                }
                pos = lt + end + 3;
            } else {
                break;
            }
            continue;
        }
        if tail.starts_with("<?") {
            if let Some(end) = tail.find("?>") {
                pos = lt + end + 2;
            } else {
                break;
            }
            continue;
        }
        if tail.starts_with("<!") {
            if let Some(end_gt) = find_tag_close(bytes, lt + 2) {
                pos = end_gt + 1;
            } else {
                break;
            }
            continue;
        }

        let Some(end_gt) = find_tag_close(bytes, lt + 1) else {
            break;
        };
        let raw_inside = &xml[lt + 1..end_gt];
        pos = end_gt + 1;

        let Some(tag) = parse_xml_tag(raw_inside) else {
            continue;
        };

        if let Some(active) = active_failure.take() {
            if tag.is_closing && tag.name == active.tag_name {
                results.push(TestFailureCandidate {
                    class_name: active.class_name,
                    method_name: active.method_name,
                    task_path: inferred_task_path.map(ToString::to_string),
                    failure_type: active.failure_type,
                    message: active.message,
                    raw_stack_trace: non_empty_opt(Some(active.body)),
                });
            } else {
                active_failure = Some(active);
            }
            continue;
        }

        match tag.name.as_str() {
            "testsuite" if !tag.is_closing => {
                suite_name = tag.attrs.get("name").cloned().filter(|s| !s.is_empty());
            }
            "testsuite" if tag.is_closing => {
                suite_name = None;
            }
            "testcase" if !tag.is_closing => {
                let raw_cls = tag
                    .attrs
                    .get("classname")
                    .cloned()
                    .filter(|s| !s.is_empty())
                    .or_else(|| suite_name.clone())
                    .unwrap_or_default();
                let raw_method = tag.attrs.get("name").cloned().unwrap_or_default();
                if !tag.is_self_closing && !raw_cls.is_empty() && !raw_method.is_empty() {
                    current_testcase =
                        Some((raw_cls, normalize_junit_method_name(&raw_method)));
                }
            }
            "testcase" if tag.is_closing => {
                current_testcase = None;
            }
            "failure" | "error" if !tag.is_closing => {
                if let Some((class_name, method_name)) = current_testcase.clone() {
                    let failure_type = tag.attrs.get("type").cloned().filter(|s| !s.is_empty());
                    let message = tag.attrs.get("message").cloned().filter(|s| !s.is_empty());
                    if tag.is_self_closing {
                        results.push(TestFailureCandidate {
                            class_name,
                            method_name,
                            task_path: inferred_task_path.map(ToString::to_string),
                            failure_type,
                            message,
                            raw_stack_trace: None,
                        });
                    } else {
                        active_failure = Some(ActiveFailure {
                            class_name,
                            method_name,
                            failure_type,
                            message,
                            tag_name: tag.name,
                            body: String::new(),
                        });
                    }
                }
            }
            _ => {}
        }
    }

    results
}

fn merge_test_candidates(
    candidates: Vec<TestFailureCandidate>,
    max_stack_frames: usize,
) -> Vec<DiagnosedFailedTest> {
    let mut merged: Vec<TestFailureCandidate> = Vec::new();
    let mut index_by_key: HashMap<(String, String), usize> = HashMap::new();

    for cand in candidates {
        let key = (cand.class_name.clone(), cand.method_name.clone());
        if let Some(&idx) = index_by_key.get(&key) {
            let existing = &mut merged[idx];
            if existing.task_path.is_none() {
                existing.task_path = cand.task_path;
            }
            if existing.failure_type.is_none() {
                existing.failure_type = cand.failure_type;
            }
            match (&existing.message, cand.message) {
                (None, Some(msg)) => existing.message = Some(msg),
                (Some(cur), Some(inc)) if inc.len() > cur.len() => existing.message = Some(inc),
                _ => {}
            }
            match (&existing.raw_stack_trace, cand.raw_stack_trace) {
                (None, Some(st)) => existing.raw_stack_trace = Some(st),
                (Some(cur), Some(inc)) if inc.lines().count() > cur.lines().count() => {
                    existing.raw_stack_trace = Some(inc);
                }
                _ => {}
            }
        } else {
            index_by_key.insert(key, merged.len());
            merged.push(cand);
        }
    }

    merged
        .into_iter()
        .map(|c| {
            let (stack_trace, stack_frames_omitted) =
                truncate_stack_trace(c.raw_stack_trace.as_deref(), max_stack_frames);
            DiagnosedFailedTest {
                class_name: c.class_name,
                method_name: c.method_name,
                task_path: c.task_path,
                failure_type: c.failure_type,
                message: c.message,
                stack_trace,
                stack_frames_omitted,
            }
        })
        .collect()
}

fn is_test_task_path(task_path: &str) -> bool {
    let leaf = task_path.rsplit(':').next().unwrap_or(task_path);
    leaf == "test" || leaf.ends_with("Test") || leaf.ends_with("Tests")
}

fn collect_signature_inputs<'a>(
    failed_tasks: &'a [DiagnosedFailedTask],
    failed_tests: &'a [DiagnosedFailedTest],
    extra_log: Option<&'a (String, String)>,
    owned_sources: &'a mut Vec<(String, String)>,
) -> Vec<(&'a str, &'a str)> {
    for task in failed_tasks {
        let src = format!("task:{}", task.task_path);
        if let Some(ft) = &task.failure_type {
            owned_sources.push((src.clone(), ft.clone()));
        }
        if let Some(msg) = &task.message {
            owned_sources.push((src.clone(), msg.clone()));
        }
        if let Some(st) = &task.stack_trace {
            owned_sources.push((src, st.clone()));
        }
    }
    for test in failed_tests {
        let src = format!("test:{}#{}", test.class_name, test.method_name);
        if let Some(ft) = &test.failure_type {
            owned_sources.push((src.clone(), ft.clone()));
        }
        if let Some(msg) = &test.message {
            owned_sources.push((src.clone(), msg.clone()));
        }
        if let Some(st) = &test.stack_trace {
            owned_sources.push((src, st.clone()));
        }
    }

    let mut slices: Vec<(&'a str, &'a str)> = owned_sources
        .iter()
        .map(|(s, t)| (s.as_str(), t.as_str()))
        .collect();
    if let Some((log_src, log_body)) = extra_log {
        slices.push((log_src.as_str(), log_body.as_str()));
    }
    slices
}

fn append_signature_next_actions(
    classifications: &[crate::log_signatures::LogSignatureMatch],
    failed_tests: &[DiagnosedFailedTest],
    project_dir_str: &str,
    extra_log_path: Option<&str>,
    next_actions: &mut Vec<DiagnoseNextAction>,
) {
    use crate::log_signatures::SignatureCategory;

    for m in classifications {
        match m.category {
            SignatureCategory::Infra => {
                next_actions.push(DiagnoseNextAction {
                    tool: "gradle_cli".to_string(),
                    args: json!({
                        "project_dir": project_dir_str,
                        "signature_id": m.id,
                        "command": m.next_commands.first().cloned().unwrap_or_default(),
                    }),
                    reason: format!("{}: {}", m.label, m.remediation),
                });
            }
            SignatureCategory::Code if m.id == "classpath_abi_linkage" => {
                next_actions.push(DiagnoseNextAction {
                    tool: "rewind_audit_classpath".to_string(),
                    args: json!({
                        "project_dir": project_dir_str,
                        "signature_id": m.id,
                        "command": m.next_commands.first().cloned().unwrap_or_default(),
                    }),
                    reason: format!("{}: {}", m.label, m.remediation),
                });
            }
            SignatureCategory::Code => {
                // Preserve existing `rewind_check` / `rewind_gradle_check_build` / `fix_compile_error`
                // actions when test assertion or compiler errors are already covered.
                let is_compile_msg = m
                    .matched_text
                    .to_ascii_lowercase()
                    .contains("compilation failed");
                if failed_tests.is_empty()
                    && !next_actions.iter().any(|a| a.tool == "fix_compile_error")
                    && (next_actions.is_empty() || is_compile_msg)
                {
                    next_actions.push(DiagnoseNextAction {
                        tool: "rewind_why_failed".to_string(),
                        args: json!({
                            "project_dir": project_dir_str,
                            "log": extra_log_path,
                            "signature_id": m.id,
                            "command": m.next_commands.first().cloned().unwrap_or_default(),
                        }),
                        reason: format!("{}: {}", m.label, m.remediation),
                    });
                }
            }
        }
    }
}

fn is_gradle_log_framework_frame(class_name: &str) -> bool {
    const FRAMEWORK_PREFIXES: &[&str] = &[
        "org.junit.",
        "junit.",
        "org.opentest4j.",
        "java.",
        "javax.",
        "jdk.",
        "sun.",
        "org.gradle.",
        "worker.org.gradle.",
        "org.assertj.",
        "org.hamcrest.",
        "org.mockito.",
    ];
    FRAMEWORK_PREFIXES
        .iter()
        .any(|prefix| class_name.starts_with(prefix))
}

fn parse_stack_frame_class_and_method(line: &str) -> Option<(String, String)> {
    let rest = line.trim().strip_prefix("at ")?;
    let before_paren = rest.split('(').next()?.trim();
    if before_paren.is_empty() {
        return None;
    }
    let without_module = before_paren
        .rsplit_once('/')
        .map(|(_, right)| right)
        .unwrap_or(before_paren);
    let (class_name, method_name) = without_module.rsplit_once('.')?;
    let class_name = class_name.trim();
    let method_name = method_name.trim();
    if class_name.is_empty()
        || method_name.is_empty()
        || class_name.contains(char::is_whitespace)
        || method_name.contains(char::is_whitespace)
    {
        return None;
    }
    Some((class_name.to_string(), method_name.to_string()))
}

fn recover_fqcn_from_log_block(
    simple_class: &str,
    method_name: &str,
    block_lines: &[String],
) -> String {
    if simple_class.contains('.') || simple_class.starts_with("Gradle Test Executor") {
        return simple_class.to_string();
    }
    let dot_suffix = format!(".{simple_class}");
    let dollar_suffix = format!("${simple_class}");
    for line in block_lines {
        if let Some((cls, _)) = parse_stack_frame_class_and_method(line) {
            if !is_gradle_log_framework_frame(&cls)
                && (cls == simple_class
                    || cls.ends_with(&dot_suffix)
                    || cls.ends_with(&dollar_suffix))
            {
                return cls;
            }
        }
    }
    for line in block_lines {
        if let Some((cls, frame_method)) = parse_stack_frame_class_and_method(line) {
            if !is_gradle_log_framework_frame(&cls)
                && frame_method == method_name
                && cls.contains('.')
            {
                return cls;
            }
        }
    }
    simple_class.to_string()
}

fn parse_gradle_log_failed_tests(
    body: &str,
    default_task: Option<&str>,
) -> Vec<TestFailureCandidate> {
    let lines: Vec<&str> = body.lines().map(|l| l.trim_end_matches('\r')).collect();
    let mut out = Vec::new();
    let mut current_task: Option<String> = None;
    let mut i = 0;

    while i < lines.len() {
        let trimmed = lines[i].trim();

        if let Some(rest) = trimmed.strip_prefix("> Task ") {
            if let Some(tok) = rest.split_whitespace().next() {
                if tok.starts_with(':') {
                    current_task = Some(tok.to_string());
                }
            }
            i += 1;
            continue;
        }

        if let Some(without_failed) = trimmed.strip_suffix(" FAILED") {
            if let Some((raw_lhs, raw_rhs)) = without_failed.split_once(" > ") {
                let lhs = raw_lhs.trim();
                let rhs = raw_rhs.trim();
                if !lhs.is_empty()
                    && !rhs.is_empty()
                    && (!lhs.contains(char::is_whitespace)
                        || lhs.starts_with("Gradle Test Executor"))
                {
                    let method_name = normalize_junit_method_name(rhs);
                    let mut j = i + 1;
                    let mut block_lines: Vec<String> = Vec::new();
                    while j < lines.len() {
                        let next = lines[j];
                        if next.starts_with(' ') || next.starts_with('\t') {
                            block_lines.push(next.trim_end().to_string());
                            j += 1;
                        } else if next.trim().is_empty() {
                            let keep_blank = lines.get(j + 1).is_some_and(|after| {
                                (after.starts_with(' ') || after.starts_with('\t')) && {
                                    let t = after.trim_start();
                                    t.starts_with("at ")
                                        || t.starts_with("Caused by:")
                                        || t.starts_with("Suppressed:")
                                }
                            });
                            if keep_blank {
                                block_lines.push(String::new());
                                j += 1;
                            } else {
                                break;
                            }
                        } else {
                            break;
                        }
                    }

                    let mut failure_type: Option<String> = None;
                    let mut message: Option<String> = None;
                    if let Some(first_trimmed) = block_lines
                        .iter()
                        .map(|l| l.trim())
                        .find(|t| !t.is_empty() && !t.starts_with("at "))
                    {
                        let looks_like_exception_type = |s: &str| -> bool {
                            !s.contains(char::is_whitespace)
                                && (s.contains('.')
                                    || s.ends_with("Error")
                                    || s.ends_with("Exception")
                                    || s.ends_with("Failure"))
                        };
                        if let Some((ty, msg)) = first_trimmed.split_once(": ") {
                            if looks_like_exception_type(ty) {
                                failure_type = Some(ty.to_string());
                                message = non_empty_opt(Some(msg.to_string()));
                            } else {
                                message = Some(first_trimmed.to_string());
                            }
                        } else if looks_like_exception_type(first_trimmed) {
                            failure_type = Some(first_trimmed.to_string());
                            message = Some(first_trimmed.to_string());
                        } else {
                            message = Some(first_trimmed.to_string());
                        }
                    }

                    let class_name =
                        recover_fqcn_from_log_block(lhs, &method_name, &block_lines);
                    let raw_stack_trace =
                        (!block_lines.is_empty()).then(|| block_lines.join("\n"));
                    let task_path = current_task
                        .clone()
                        .or_else(|| default_task.map(str::to_string));
                    if !method_name.is_empty() {
                        out.push(TestFailureCandidate {
                            class_name,
                            method_name,
                            task_path,
                            failure_type,
                            message,
                            raw_stack_trace,
                        });
                    }
                    i = j;
                    continue;
                }
            }
        }
        i += 1;
    }

    out
}

pub(crate) fn find_latest_capsule_for_project(project_dir: &Path) -> Option<PathBuf> {
    if !project_dir.exists() {
        return None;
    }

    let mut candidates: BTreeSet<PathBuf> = BTreeSet::new();
    let root_candidate = project_dir.join("build/reports/rewind/capsule-v1.json");
    if root_candidate.is_file() {
        candidates.insert(root_candidate);
    }

    if let Ok(Some(subproject_cap)) = crate::capsule::find_latest_capsule(project_dir) {
        if subproject_cap.is_file() {
            candidates.insert(subproject_cap);
        }
    }

    let dot_rewind_dir = project_dir.join(".rewind");
    let dot_rewind_cap = dot_rewind_dir.join("capsule-v1.json");
    if dot_rewind_cap.is_file() {
        candidates.insert(dot_rewind_cap);
    }
    if dot_rewind_dir.is_dir() {
        for entry in walkdir::WalkDir::new(&dot_rewind_dir)
            .max_depth(4)
            .into_iter()
            .filter_map(|e| e.ok())
        {
            if entry.file_type().is_file()
                && entry.file_name().to_str() == Some("capsule-v1.json")
            {
                candidates.insert(entry.into_path());
            }
        }
    }

    let mut ranked: Vec<(std::time::SystemTime, PathBuf)> = candidates
        .into_iter()
        .map(|p| {
            let mtime = fs::metadata(&p)
                .and_then(|m| m.modified())
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            (mtime, p)
        })
        .collect();
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    ranked.into_iter().next().map(|(_, p)| p)
}

pub(crate) fn load_latest_capsule_for_project(
    project_dir: &Path,
) -> Option<(PathBuf, crate::capsule::CapsuleV1)> {
    let path = find_latest_capsule_for_project(project_dir)?;
    let raw = fs::read_to_string(&path).ok()?;
    let capsule = crate::capsule::CapsuleV1::from_json_str(&raw).ok()?;
    Some((path, capsule))
}

pub(crate) fn capsule_exception_chain_messages(
    summary: Option<&str>,
    chain: &[crate::capsule::CapsuleExceptionEntry],
) -> (Option<String>, Option<String>, Option<String>, Vec<String>) {
    let first_line = |s: &str| -> String {
        s.lines()
            .next()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .unwrap_or(s)
            .to_string()
    };

    let mut full_chain: Vec<String> = Vec::new();
    let mut push_unique = |msg: &str| {
        let owned = msg.to_string();
        if !full_chain.contains(&owned) {
            full_chain.push(owned);
        }
    };

    let mut non_wrapper_type: Option<String> = None;
    let mut last_type: Option<String> = None;
    let mut last_non_wrapper_msg: Option<String> = None;
    let mut last_msg: Option<String> = None;

    if let Some(s) = summary.map(str::trim).filter(|s| !s.is_empty()) {
        push_unique(s);
        let line = first_line(s);
        last_msg = Some(line.clone());
        if !crate::gradle::failure::is_wrapper_message(s) {
            last_non_wrapper_msg = Some(line);
        }
    }

    for entry in chain {
        let msg_trimmed = entry
            .message
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let ty_trimmed = entry
            .r#type
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        if let Some(m) = msg_trimmed {
            push_unique(m);
            let line = first_line(m);
            last_msg = Some(line.clone());
            if !crate::gradle::failure::is_wrapper_message(m) {
                last_non_wrapper_msg = Some(line);
            }
        }

        if let Some(ty) = ty_trimmed {
            last_type = Some(ty.to_string());
            let is_wrapper_entry =
                msg_trimmed.is_some_and(crate::gradle::failure::is_wrapper_message);
            if !is_wrapper_entry {
                non_wrapper_type = Some(ty.to_string());
            }
        }
    }

    let failure_type = non_wrapper_type.or(last_type);
    let wrapper_message = full_chain.first().cloned();
    let root_cause = last_non_wrapper_msg.or(last_msg);

    (failure_type, wrapper_message, root_cause, full_chain)
}

pub fn run_gradle_diagnose(params: &GradleDiagnoseParams) -> Result<GradleDiagnoseReport> {
    run_gradle_diagnose_with_log(params, None)
}

pub fn run_gradle_diagnose_with_log(
    params: &GradleDiagnoseParams,
    log_path: Option<&Path>,
) -> Result<GradleDiagnoseReport> {
    let project_dir = resolve_diagnose_project_dir(params.project_dir.as_deref())?;
    let report_path = resolve_diagnose_report_path(&project_dir, params.report_path.as_deref());
    let report_found = report_path.is_file();

    let raw_report: Option<RawFailureReport> = if report_found {
        let raw_json = fs::read_to_string(&report_path).with_context(|| {
            format!("failed to read failure report '{}'", report_path.display())
        })?;
        let parsed: RawFailureReport = serde_json::from_str(&raw_json).with_context(|| {
            format!("failed to parse failure report '{}'", report_path.display())
        })?;
        Some(parsed)
    } else {
        None
    };

    let capsule_loaded = if raw_report.is_none() && params.report_path.is_none() {
        load_latest_capsule_for_project(&project_dir)
    } else {
        None
    };

    let mut test_candidates: Vec<TestFailureCandidate> = Vec::new();
    let mut failed_tasks: Vec<DiagnosedFailedTask> = Vec::new();
    let mut seen_failed_tasks: BTreeSet<String> = BTreeSet::new();

    if let Some(ref rep) = raw_report {
        for ft in &rep.failed_tests {
            let class_name = ft.class_name.as_deref().unwrap_or("").trim().to_string();
            let method_name = normalize_junit_method_name(&ft.method_name);
            if class_name.is_empty() || method_name.is_empty() {
                continue;
            }
            let raw_stack = ft.stack_trace.as_ref().map(RawStackTrace::as_string);
            test_candidates.push(TestFailureCandidate {
                class_name,
                method_name,
                task_path: non_empty_opt(ft.task_path.clone()),
                failure_type: non_empty_opt(ft.failure_type.clone()),
                message: non_empty_opt(ft.message.clone()),
                raw_stack_trace: non_empty_opt(raw_stack),
            });
        }

        for entry in &rep.failed_tasks {
            let (task_path, failure_type, wrapper, root, chain, raw_stack) = match entry {
                RawFailedTaskEntry::Path(p) => {
                    (p.trim().to_string(), None, None, None, Vec::new(), None)
                }
                RawFailedTaskEntry::Obj(obj) => {
                    let st = obj.stack_trace.as_ref().map(RawStackTrace::as_string);
                    let wrapper = non_empty_opt(obj.message.clone()).or_else(|| {
                        obj.failures.iter().find_map(RawFailureDetail::best_message)
                    });
                    let root = crate::gradle::failure::deepest_concrete_in(&obj.failures)
                        .map(str::to_string)
                        .or_else(|| {
                            wrapper.clone().filter(|m| {
                                !crate::gradle::failure::is_wrapper_message(m)
                            })
                        });
                    let mut chain: Vec<String> = wrapper.iter().cloned().collect();
                    for m in crate::gradle::failure::flatten_chain(&obj.failures) {
                        if !chain.contains(&m) {
                            chain.push(m);
                        }
                    }
                    (
                        obj.path.trim().to_string(),
                        non_empty_opt(obj.failure_type.clone()),
                        wrapper,
                        root,
                        chain,
                        non_empty_opt(st),
                    )
                }
            };
            if task_path.is_empty() || !seen_failed_tasks.insert(task_path.clone()) {
                continue;
            }
            let (stack_trace, stack_frames_omitted) =
                truncate_stack_trace(raw_stack.as_deref(), params.max_stack_frames);
            let root_cause_kind = (!chain.is_empty()).then(|| {
                crate::gradle::failure::classify_cause_chain(
                    Some(&task_path),
                    &chain,
                    root.as_deref(),
                    false,
                )
            });
            failed_tasks.push(DiagnosedFailedTask {
                task_path,
                failure_type,
                message: root.clone().or_else(|| wrapper.clone()),
                stack_trace,
                stack_frames_omitted,
                wrapper_message: wrapper.filter(|w| Some(w) != root.as_ref()),
                root_cause: root,
                root_cause_kind,
                where_location: None,
                compiler_errors: Vec::new(),
                worker_exit: None,
            });
        }
    } else if let Some((_, ref cap)) = capsule_loaded {
        for tr in cap
            .test_runs
            .iter()
            .filter(|tr| tr.outcome.eq_ignore_ascii_case("FAILED"))
        {
            let class_name = tr.class_name.as_deref().unwrap_or("").trim().to_string();
            let method_name = normalize_junit_method_name(&tr.method_name);
            if class_name.is_empty() || method_name.is_empty() {
                continue;
            }
            let (failure_type, _wrapper, root, _chain) = capsule_exception_chain_messages(
                tr.failure_message.as_deref(),
                &tr.exception_chain,
            );
            let raw_stack = (!tr.failure_stack.is_empty()).then(|| tr.failure_stack.join("\n"));
            test_candidates.push(TestFailureCandidate {
                class_name,
                method_name,
                task_path: non_empty_opt(Some(tr.task_path.clone())),
                failure_type,
                message: non_empty_opt(tr.failure_message.clone()).or(root),
                raw_stack_trace: non_empty_opt(raw_stack),
            });
        }

        for f in &cap.failures {
            let class_name = f.class_name.as_deref().unwrap_or("").trim().to_string();
            let method_name =
                normalize_junit_method_name(f.method_name.as_deref().unwrap_or(""));
            if class_name.is_empty() || method_name.is_empty() {
                continue;
            }
            let (failure_type, _wrapper, root, _chain) =
                capsule_exception_chain_messages(f.summary.as_deref(), &f.exception_chain);
            test_candidates.push(TestFailureCandidate {
                class_name,
                method_name,
                task_path: non_empty_opt(Some(f.task_path.clone())),
                failure_type,
                message: root.or_else(|| non_empty_opt(f.summary.clone())),
                raw_stack_trace: None,
            });
        }

        let mut push_capsule_task =
            |task_path: &str,
             summary: Option<&str>,
             exception_chain: &[crate::capsule::CapsuleExceptionEntry]| {
                let tp = task_path.trim().to_string();
                if tp.is_empty() || !seen_failed_tasks.insert(tp.clone()) {
                    return;
                }
                let (failure_type, wrapper, root, chain) =
                    capsule_exception_chain_messages(summary, exception_chain);
                let root_cause_kind = (!chain.is_empty()).then(|| {
                    crate::gradle::failure::classify_cause_chain(
                        Some(&tp),
                        &chain,
                        root.as_deref(),
                        false,
                    )
                });
                failed_tasks.push(DiagnosedFailedTask {
                    task_path: tp,
                    failure_type,
                    message: root.clone().or_else(|| wrapper.clone()),
                    stack_trace: None,
                    stack_frames_omitted: None,
                    wrapper_message: wrapper.filter(|w| Some(w) != root.as_ref()),
                    root_cause: root,
                    root_cause_kind,
                    where_location: None,
                    compiler_errors: Vec::new(),
                    worker_exit: None,
                });
            };

        for f in cap.failures.iter().filter(|f| {
            let has_test_id = f
                .class_name
                .as_deref()
                .is_some_and(|c| !c.trim().is_empty())
                && f.method_name
                    .as_deref()
                    .is_some_and(|m| !m.trim().is_empty());
            !has_test_id && !f.task_path.trim().is_empty()
        }) {
            let tp = f.task_path.trim();
            let (_, _, _, chain) =
                capsule_exception_chain_messages(f.summary.as_deref(), &f.exception_chain);
            let task_has_richer = chain.is_empty()
                && cap.tasks.iter().any(|t| {
                    t.task_path.trim() == tp
                        && t.outcome.eq_ignore_ascii_case("FAILED")
                        && (t.failure_summary
                            .as_deref()
                            .is_some_and(|s| !s.trim().is_empty())
                            || !t.exception_chain.is_empty())
                });
            if !task_has_richer {
                push_capsule_task(tp, f.summary.as_deref(), &f.exception_chain);
            }
        }

        for t in cap
            .tasks
            .iter()
            .filter(|t| t.outcome.eq_ignore_ascii_case("FAILED"))
        {
            push_capsule_task(&t.task_path, t.failure_summary.as_deref(), &t.exception_chain);
        }

        for f in cap
            .failures
            .iter()
            .filter(|f| !f.task_path.trim().is_empty())
        {
            push_capsule_task(&f.task_path, f.summary.as_deref(), &f.exception_chain);
        }
    }

    let xml_files = collect_junit_xml_files(&project_dir)?;
    let xml_files_scanned = xml_files.len();
    let mut xml_entries: Vec<(PathBuf, Option<String>, Vec<TestFailureCandidate>)> = Vec::new();
    for xml_path in &xml_files {
        let Ok(xml_content) = fs::read_to_string(xml_path) else {
            continue;
        };
        let inferred_task = infer_test_task_path_from_xml(&project_dir, xml_path);
        let parsed = parse_junit_xml_failures(&xml_content, inferred_task.as_deref());
        if !parsed.is_empty() {
            xml_entries.push((xml_path.clone(), inferred_task, parsed));
        }
    }

    let project_dir_str = project_dir.to_string_lossy().into_owned();
    let resolved_log_path = match log_path {
        Some(p) if p.is_absolute() => p.to_path_buf(),
        Some(p) => project_dir.join(p),
        None => project_dir.join("build/reports/rewind/build.log"),
    };
    let extra_log: Option<(String, String)> = if resolved_log_path.is_file() {
        let body = fs::read_to_string(&resolved_log_path).with_context(|| {
            format!(
                "failed to read build log '{}'",
                resolved_log_path.display()
            )
        })?;
        Some((resolved_log_path.to_string_lossy().into_owned(), body))
    } else {
        None
    };

    // Gradle's console failure block: attach `* Where:` and the concrete cause to the failed
    // tasks, and surface failures that never reached failure-report.json (configuration time).
    let log_analysis = extra_log
        .as_ref()
        .map(|(_, body)| crate::gradle::failure::parse_gradle_log(body));
    // A failure-report.json or capsule-v1.json left by a previous build (this build failed
    // before Layer 0 wrote one, e.g. at configuration time, or passed) is not this build's evidence.
    let raw_report_stale = match (&log_analysis, &extra_log, &raw_report) {
        (Some(la), Some((_, body)), Some(rep)) => {
            let rep_has_failure = rep
                .status
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case("failed"))
                || !failed_tasks.is_empty()
                || !test_candidates.is_empty();
            if la.build_succeeded && !la.build_failed && rep_has_failure {
                !body.contains("[rewind-diagnose] Failure report:")
            } else {
                let report_tasks: Vec<String> =
                    failed_tasks.iter().map(|t| t.task_path.clone()).collect();
                !crate::gradle::failure::report_matches_log(la, body, &report_tasks)
            }
        }
        _ => false,
    };
    let capsule_stale = match (&log_analysis, &extra_log, &capsule_loaded) {
        (Some(la), Some((_, body)), Some((_, cap))) => {
            let cap_has_failure = cap
                .build_outcome
                .as_deref()
                .is_some_and(|o| o.eq_ignore_ascii_case("FAILED"))
                || !cap.failures.is_empty()
                || !failed_tasks.is_empty()
                || !test_candidates.is_empty();
            if la.build_succeeded && !la.build_failed && cap_has_failure {
                true
            } else {
                let report_tasks: Vec<String> =
                    failed_tasks.iter().map(|t| t.task_path.clone()).collect();
                !crate::gradle::failure::report_matches_log(la, body, &report_tasks)
            }
        }
        _ => false,
    };
    let report_stale = raw_report_stale || capsule_stale;
    let stale_report_tasks: Vec<String> = if report_stale {
        let tasks = failed_tasks.iter().map(|t| t.task_path.clone()).collect();
        failed_tasks.clear();
        seen_failed_tasks.clear();
        test_candidates.clear();
        tasks
    } else {
        Vec::new()
    };
    let raw_report = raw_report.filter(|_| !raw_report_stale);
    let active_capsule = capsule_loaded.filter(|_| !capsule_stale);

    let (fresh_xml_candidates, ignored_stale_xml_files, ignored_stale_xml_tests) =
        filter_fresh_junit_xml_candidates(
            xml_entries,
            log_analysis.as_ref(),
            extra_log.as_ref().map(|(_, b)| b.as_str()),
            raw_report.as_ref(),
            active_capsule.as_ref().map(|(_, c)| c),
        );
    test_candidates.extend(fresh_xml_candidates);
    let mut failed_tests = merge_test_candidates(test_candidates, params.max_stack_frames);
    let mut log_failures: Vec<crate::gradle::failure::GradleLogFailure> = Vec::new();
    if let Some(ref la) = log_analysis {
        log_failures = la.failures.clone();
        for lf in &la.failures {
            let Some(ref tp) = lf.task_path else {
                continue;
            };
            if !seen_failed_tasks.contains(tp) {
                seen_failed_tasks.insert(tp.clone());
                failed_tasks.push(DiagnosedFailedTask {
                    task_path: tp.clone(),
                    failure_type: None,
                    message: lf.root_cause.clone().or_else(|| lf.what_went_wrong.first().cloned()),
                    stack_trace: None,
                    stack_frames_omitted: None,
                    root_cause: lf.root_cause.clone(),
                    wrapper_message: lf
                        .what_went_wrong
                        .first()
                        .filter(|w| lf.root_cause.as_ref() != Some(*w))
                        .cloned(),
                    root_cause_kind: None,
                    where_location: None,
                    compiler_errors: Vec::new(),
                    worker_exit: None,
                });
            }
        }
        // `> Task :x FAILED` without a matching failure block (truncated or custom logs).
        for tp in &la.failed_task_headers {
            if seen_failed_tasks.insert(tp.clone()) {
                failed_tasks.push(DiagnosedFailedTask {
                    task_path: tp.clone(),
                    failure_type: None,
                    message: None,
                    stack_trace: None,
                    stack_frames_omitted: None,
                    root_cause: None,
                    wrapper_message: None,
                    root_cause_kind: None,
                    where_location: None,
                    compiler_errors: Vec::new(),
                    worker_exit: None,
                });
            }
        }
        for task in &mut failed_tasks {
            if let Some(lf) = la.failure_for_task(&task.task_path) {
                if task.where_location.is_none() {
                    task.where_location = lf.where_location.clone();
                }
                if task.root_cause.is_none() && lf.root_cause.is_some() {
                    task.root_cause = lf.root_cause.clone();
                    task.message = lf.root_cause.clone();
                }
                // The log block sees compiler output and resolution details the report lacks.
                if task.root_cause_kind.is_none()
                    || matches!(
                        task.root_cause_kind.as_deref(),
                        Some("task_failure" | "generic")
                    )
                {
                    task.root_cause_kind = Some(lf.kind.clone());
                }
            }
            if task.root_cause_kind.as_deref() == Some("compilation")
                || (task.root_cause.is_none()
                    && la.compiler_error_count > 0
                    && task
                        .task_path
                        .rsplit(':')
                        .next()
                        .is_some_and(|l| l.starts_with("compile")))
            {
                task.root_cause_kind = Some("compilation".to_string());
                task.compiler_errors = la.compiler_errors.clone();
                // `Compilation failed; see the compiler error output` only points elsewhere: the
                // first compiler error is the root cause, the Gradle message its wrapper.
                let generic = task.root_cause.as_deref().is_none_or(|r| {
                    r.starts_with("Compilation failed")
                        || r.starts_with("Compilation error")
                        || crate::gradle::failure::is_wrapper_message(r)
                });
                if let Some(first) = la.compiler_errors.first().filter(|_| generic) {
                    if task.wrapper_message.is_none() {
                        task.wrapper_message = task.root_cause.take();
                    }
                    task.root_cause = Some(first.display());
                    task.message = Some(first.display());
                }
            }
        }
    }

    let default_test_task: Option<&str> = failed_tasks
        .iter()
        .find(|t| is_test_task_path(&t.task_path))
        .map(|t| t.task_path.as_str());
    if let Some((_, body)) = &extra_log {
        let log_test_candidates = parse_gradle_log_failed_tests(body, default_test_task);
        let new_candidates: Vec<TestFailureCandidate> = log_test_candidates
            .into_iter()
            .filter(|cand| {
                !failed_tests.iter().any(|ft| {
                    ft.method_name == cand.method_name
                        && (ft.class_name == cand.class_name
                            || (!cand.class_name.contains('.')
                                && ft.class_name.ends_with(&format!(".{}", cand.class_name))))
                })
            })
            .collect();
        if !new_candidates.is_empty() {
            failed_tests.extend(merge_test_candidates(new_candidates, params.max_stack_frames));
        }
    }

    // Worker deaths: `processLedger` / `crashDiagnostics` name the signal and exit code that
    // Gradle's own message ("finished with non-zero exit value 143") only hints at.
    let hang_analysis = raw_report
        .as_ref()
        .and_then(|r| r.hang_analysis.clone())
        .filter(|v| !v.is_null());
    if let Some(ref rep) = raw_report {
        apply_worker_exits(rep, &mut failed_tasks);
    }
    // `Gradle Test Executor N` / `failed to execute tests` is Gradle's pseudo-test for a test
    // worker that died: it is not a selectable test, it is the task's root cause.
    let pseudo_tests: Vec<DiagnosedFailedTest> = {
        let (pseudo, real): (Vec<_>, Vec<_>) = std::mem::take(&mut failed_tests)
            .into_iter()
            .partition(|t| {
                crate::gradle::failure::is_test_worker_pseudo_test(&t.class_name, &t.method_name)
            });
        failed_tests = real;
        pseudo
    };
    for pt in &pseudo_tests {
        apply_test_worker_crash(pt, raw_report.as_ref(), &mut failed_tasks, &mut seen_failed_tasks);
    }
    // `FooTest > bar() FAILED` in the console is a recorded test failure too.
    let log_names_failed_test = extra_log.as_ref().is_some_and(|(_, body)| {
        body.lines()
            .map(str::trim)
            .any(|t| t.ends_with(" FAILED") && t.contains(" > "))
    });
    if !log_names_failed_test {
        apply_test_results_missing(
            raw_report.as_ref(),
            &mut failed_tasks,
            &failed_tests,
            log_analysis.as_ref(),
        );
    }

    let mut owned_sig_sources: Vec<(String, String)> = Vec::new();
    if let Some((_, ref cap)) = active_capsule {
        for f in cap.failures.iter().filter(|f| f.task_path.trim().is_empty()) {
            let (ftype, _wrapper, root, chain) =
                capsule_exception_chain_messages(f.summary.as_deref(), &f.exception_chain);
            let kind_label = if f.kind.trim().is_empty() {
                "build"
            } else {
                f.kind.trim()
            };
            let src = format!("capsule:{kind_label}");
            if let Some(ft) = ftype {
                owned_sig_sources.push((src.clone(), ft));
            }
            for msg in &chain {
                owned_sig_sources.push((src.clone(), msg.clone()));
            }
            if !chain.is_empty() && !log_failures.iter().any(|lf| lf.task_path.is_none()) {
                let kind = crate::gradle::failure::classify_cause_chain(
                    None,
                    &chain,
                    root.as_deref(),
                    false,
                );
                log_failures.push(crate::gradle::failure::GradleLogFailure {
                    task_path: None,
                    where_location: None,
                    what_went_wrong: chain,
                    root_cause: root,
                    kind,
                    details: Vec::new(),
                });
            }
        }
    }
    // Keyword signatures only see failure-relevant log text (failure block, failed task and
    // failed test output), never the lines of passing tests or a successful build.
    let sig_log: Option<(String, String)> = match (&extra_log, &log_analysis) {
        (Some((src, body)), Some(la)) => la
            .signature_text(body)
            .map(|text| (src.clone(), text.to_string())),
        _ => None,
    };
    let sig_inputs = collect_signature_inputs(
        &failed_tasks,
        &failed_tests,
        sig_log.as_ref(),
        &mut owned_sig_sources,
    );
    let failure_classifications =
        crate::log_signatures::classify_failure_signatures(&sig_inputs, &project_dir);

    let mut next_actions: Vec<DiagnoseNextAction> = Vec::new();
    // Tests whose own failure text is a port bind collision go first, with the port-leak detector.
    let bind_sources: BTreeSet<&str> = failure_classifications
        .iter()
        .filter(|m| m.id == "bind_collision")
        .map(|m| m.source.as_str())
        .collect();
    let mut port_actions: Vec<DiagnoseNextAction> = Vec::new();
    let mut test_actions: Vec<DiagnoseNextAction> = Vec::new();
    for ft in &failed_tests {
        let target = format!("{}#{}", ft.class_name, ft.method_name);
        let port = bind_sources.contains(format!("test:{target}").as_str());
        let mut args = json!({
            "target": target,
            "runtime": "jvm",
            "seeds": 50,
            "working_dir": project_dir_str,
        });
        if let Some(tp) = &ft.task_path {
            args["gradle_task"] = json!(tp);
        }
        if port {
            args["detect_port_leaks"] = json!(true);
            let task = ft.task_path.as_deref().unwrap_or("the Test task");
            let mut reason = format!(
                "{target} failed binding a port (BindException): re-run it under Rewind with the port-leak detector to find the leaked or hard-coded port"
            );
            if xml_files_scanned > 1 {
                reason.push_str(&format!(
                    "; {xml_files_scanned} JUnit XML files show several test classes ran in {task}: with {task}'s maxParallelForks > 1 they can bind the same fixed port at once (set maxParallelForks = 1 to confirm, or bind port 0)"
                ));
            }
            port_actions.push(DiagnoseNextAction {
                tool: "rewind_check".to_string(),
                args,
                reason,
            });
        } else {
            test_actions.push(DiagnoseNextAction {
                tool: "rewind_check".to_string(),
                args,
                reason:
                    "Determine if test failure is a concurrency/timing flake and find decidingStep"
                        .to_string(),
            });
        }
    }
    next_actions.extend(port_actions);
    next_actions.extend(test_actions);

    for task in &failed_tasks {
        let covered_by_test_failures = task.worker_exit.is_none()
            && !failed_tests.is_empty()
            && (failed_tests
                .iter()
                .any(|ft| ft.task_path.as_deref() == Some(task.task_path.as_str()))
                || is_test_task_path(&task.task_path));
        if covered_by_test_failures {
            continue;
        }
        next_actions.push(diagnose_task_next_action(
            task,
            &project_dir_str,
            extra_log.as_ref().map(|(p, _)| p.as_str()),
            log_analysis
                .as_ref()
                .and_then(|la| la.failure_for_task(&task.task_path)),
        ));
        // Unclassified or missing-file/class failures: a task-order / missing-dependency flake
        // is still plausible, so re-running shuffled builds comes second. Classified causes
        // (compilation, dependency, configuration, dead worker) get no check-build.
        if matches!(
            task.root_cause_kind.as_deref(),
            None | Some("task_failure" | "generic" | "missing_file" | "missing_class")
        ) {
            next_actions.push(DiagnoseNextAction {
                tool: "rewind_gradle_check_build".to_string(),
                args: json!({
                    "project_dir": project_dir_str,
                    "tasks": [task.task_path],
                    "seeds": 10
                }),
                reason: "If a re-run of the same command passes, the failure may depend on task order: re-run shuffled builds to detect a task-order / missing-dependency flake"
                    .to_string(),
            });
        }
    }
    // Configuration-time failures (no task): fix the build script at `* Where:`.
    for lf in log_failures.iter().filter(|f| f.task_path.is_none()) {
        next_actions.push(DiagnoseNextAction {
            tool: "fix_build_script".to_string(),
            args: json!({
                "project_dir": project_dir_str,
                "where": lf.where_location,
                "root_cause": lf.root_cause,
            }),
            reason: format!(
                "Configuration-time failure ({}){}: {}",
                lf.kind,
                lf.where_location
                    .as_ref()
                    .map(|w| format!(" at {}", w.display()))
                    .unwrap_or_default(),
                lf.root_cause
                    .as_deref()
                    .or(lf.what_went_wrong.first().map(String::as_str))
                    .unwrap_or("see the log")
            ),
        });
    }

    if failed_tasks.is_empty() {
        if let Some(la) = log_analysis.as_ref().filter(|la| la.compiler_error_count > 0) {
            let first = la.compiler_errors.first();
            next_actions.push(DiagnoseNextAction {
                tool: "fix_compile_error".to_string(),
                args: json!({
                    "project_dir": project_dir_str,
                    "file": first.map(|c| c.file.clone()),
                    "line": first.map(|c| c.line),
                    "message": first.map(|c| c.message.clone()),
                }),
                reason: match first {
                    Some(c) => format!("Compilation failed: fix {}", c.display()),
                    None => {
                        "Compilation failed: check the compiler error output in the console log"
                            .to_string()
                    }
                },
            });
        }
    }

    append_signature_next_actions(
        &failure_classifications,
        &failed_tests,
        &project_dir_str,
        extra_log.as_ref().map(|(p, _)| p.as_str()),
        &mut next_actions,
    );

    let report_status = raw_report
        .as_ref()
        .and_then(|r| non_empty_opt(r.status.clone()));
    let log_says_failed = log_analysis.as_ref().is_some_and(|la| la.build_failed);
    let capsule_says_failed = active_capsule.as_ref().is_some_and(|(_, cap)| {
        cap.build_outcome
            .as_deref()
            .is_some_and(|o| o.eq_ignore_ascii_case("FAILED"))
            || !cap.failures.is_empty()
            || cap
                .tasks
                .iter()
                .any(|t| t.outcome.eq_ignore_ascii_case("FAILED"))
            || cap
                .test_runs
                .iter()
                .any(|t| t.outcome.eq_ignore_ascii_case("FAILED"))
    });
    let has_failures = !failed_tests.is_empty()
        || !failed_tasks.is_empty()
        || !failure_classifications.is_empty()
        || !log_failures.is_empty()
        || log_says_failed
        || capsule_says_failed
        || log_analysis
            .as_ref()
            .is_some_and(|la| la.compiler_error_count > 0);
    let report_indicates_pass = matches!(
        report_status.as_deref().map(str::to_ascii_lowercase).as_deref(),
        Some("passed" | "pass" | "success" | "ok" | "no_failures_found")
    );
    let capsule_indicates_pass = active_capsule.as_ref().is_some_and(|(_, cap)| {
        !capsule_says_failed
            && matches!(
                cap.build_outcome
                    .as_deref()
                    .map(str::trim)
                    .map(str::to_ascii_lowercase)
                    .as_deref(),
                Some("passed" | "pass" | "success" | "ok")
            )
    });
    let mut evidence: Vec<String> = Vec::new();
    if raw_report_stale {
        evidence.push(format!(
            "failure-report.json is stale: its failed task(s) {} do not appear in this console log (a previous build wrote it); ignored",
            stale_report_tasks.join(", ")
        ));
    } else if capsule_stale {
        let detail = if stale_report_tasks.is_empty() {
            "capsule-v1.json is stale against this console log (a previous build wrote it); ignored"
                .to_string()
        } else {
            format!(
                "capsule-v1.json is stale: its failed task(s) {} do not match this console log (a previous build wrote it); ignored",
                stale_report_tasks.join(", ")
            )
        };
        evidence.push(detail);
    } else if report_found {
        evidence.push(format!(
            "failure-report.json (status={})",
            report_status.as_deref().unwrap_or("unset")
        ));
    } else if let Some((_, ref cap)) = active_capsule {
        evidence.push(format!(
            "capsule-v1.json (buildOutcome={})",
            cap.build_outcome.as_deref().unwrap_or("unset")
        ));
    }
    if hang_analysis.is_some() {
        evidence.push("failure-report.json hangAnalysis present (see hang_analysis)".to_string());
    }
    for task in failed_tasks.iter().filter(|t| t.worker_exit.is_some()) {
        evidence.push(format!(
            "worker exit of {} from failure-report.json processLedger/crashDiagnostics or the Gradle Test Executor pseudo-test",
            task.task_path
        ));
    }
    if xml_files_scanned > 0 {
        evidence.push(format!("{xml_files_scanned} JUnit XML file(s)"));
    }
    if ignored_stale_xml_files > 0 {
        evidence.push(format!(
            "ignored {ignored_stale_xml_tests} failure(s) from {ignored_stale_xml_files} stale/uncorroborated JUnit XML file(s) against current build outcome"
        ));
    }
    if let (Some((src, _)), Some(la)) = (&extra_log, &log_analysis) {
        let outcome = if la.build_failed {
            "build failed"
        } else if la.build_succeeded {
            "BUILD SUCCESSFUL"
        } else {
            "no build outcome"
        };
        evidence.push(format!(
            "console log {src} ({outcome}, {} failure block(s))",
            la.failures.len()
        ));
        if la.build_failed
            && !report_stale
            && ((!report_found && active_capsule.is_none())
                || report_indicates_pass
                || capsule_indicates_pass)
        {
            evidence.push(if report_found {
                "failure-report.json says the build passed but the console log shows a failure; the log wins".to_string()
            } else if active_capsule.is_some() {
                "capsule-v1.json says the build passed but the console log shows a failure; the log wins".to_string()
            } else {
                "no failure-report.json (configuration-time failures and stale-report cleanup leave none); status comes from the console log".to_string()
            });
        }
    }

    let status = if has_failures {
        report_status
            .filter(|_| !report_indicates_pass)
            .unwrap_or_else(|| "failed".to_string())
    } else if let Some(st) = report_status.filter(|_| !report_indicates_pass) {
        st
    } else {
        "no_failures_found".to_string()
    };

    // A dead worker is more specific than the report's generic `task_failure`.
    let worker_kind = failed_tasks
        .iter()
        .filter(|t| {
            t.worker_exit.is_some() || t.root_cause_kind.as_deref() == Some("test_results_missing")
        })
        .find_map(|t| t.root_cause_kind.clone());
    let kind = if status == "no_failures_found" {
        None
    } else {
        raw_report
            .as_ref()
            .and_then(|r| non_empty_opt(r.kind.clone()))
            .filter(|k| worker_kind.is_none() || !matches!(k.as_str(), "task_failure" | "test_failure"))
            .or(worker_kind)
            .or_else(|| {
                if !failed_tests.is_empty() {
                    Some("test_failure".to_string())
                } else if failed_tasks
                    .iter()
                    .any(|t| t.root_cause_kind.as_deref() == Some("compilation"))
                    || log_analysis
                        .as_ref()
                        .is_some_and(|la| la.compiler_error_count > 0)
                {
                    Some("compilation_failure".to_string())
                } else if !failed_tasks.is_empty() {
                    Some("build_failure".to_string())
                } else if log_failures.iter().any(|f| f.task_path.is_none()) {
                    Some("configuration_failure".to_string())
                } else if failure_classifications.iter().any(|m| {
                    m.category == crate::log_signatures::SignatureCategory::Infra
                }) {
                    Some("infra_failure".to_string())
                } else if !failure_classifications.is_empty()
                    || log_says_failed
                    || capsule_says_failed
                {
                    Some("build_failure".to_string())
                } else {
                    None
                }
            })
    };

    let (executed_tasks, final_report_path, final_report_found, schema_version, java_version) =
        if let Some((ref cap_path, ref cap)) = active_capsule {
            let mut tasks: Vec<&crate::capsule::CapsuleTaskRecord> = cap.tasks.iter().collect();
            tasks.sort_by_key(|t| t.order);
            let executed = tasks
                .into_iter()
                .map(|t| t.task_path.trim().to_string())
                .filter(|p| !p.is_empty())
                .collect();
            (
                executed,
                cap_path.to_string_lossy().into_owned(),
                true,
                Some(cap.schema_version.clone()),
                cap.host.jvm_version.clone(),
            )
        } else {
            let executed = raw_report
                .as_ref()
                .map(|r| {
                    r.executed_tasks
                        .iter()
                        .map(|t| t.as_path().to_string())
                        .collect()
                })
                .unwrap_or_default();
            (
                executed,
                report_path.to_string_lossy().into_owned(),
                report_found,
                raw_report.as_ref().and_then(|r| r.schema_version.clone()),
                raw_report.as_ref().and_then(|r| r.java_version.clone()),
            )
        };

    Ok(GradleDiagnoseReport {
        status,
        kind,
        project_dir: project_dir_str,
        report_path: final_report_path,
        report_found: final_report_found,
        xml_files_scanned,
        schema_version,
        gradle_version: raw_report.as_ref().and_then(|r| r.gradle_version.clone()),
        java_version,
        task_order_seed: raw_report.as_ref().and_then(|r| r.task_order_seed.clone()),
        rewind_seed: raw_report.as_ref().and_then(|r| r.rewind_seed.clone()),
        executed_tasks,
        failed_tasks,
        failed_tests,
        failure_classifications,
        log_failures,
        evidence,
        hang_analysis,
        report_stale,
        next_actions,
    })
}

fn parse_executed_tasks_from_gradle_log(body: &str) -> (BTreeSet<String>, bool) {
    let mut executed = BTreeSet::new();
    let mut saw_any_task_header = false;
    for raw_line in body.lines() {
        let line = raw_line.trim();
        let Some(rest) = line.strip_prefix("> Task ") else {
            continue;
        };
        saw_any_task_header = true;
        let mut toks = rest.split_whitespace();
        let Some(task) = toks.next() else {
            continue;
        };
        if !task.starts_with(':') {
            continue;
        }
        let skipped = toks.any(|tok| {
            matches!(
                tok,
                "UP-TO-DATE" | "FROM-CACHE" | "SKIPPED" | "NO-SOURCE"
            )
        });
        if !skipped {
            executed.insert(task.to_string());
        }
    }
    (executed, saw_any_task_header)
}

fn filter_fresh_junit_xml_candidates(
    xml_entries: Vec<(PathBuf, Option<String>, Vec<TestFailureCandidate>)>,
    log_analysis: Option<&crate::gradle::failure::GradleLogAnalysis>,
    extra_log_body: Option<&str>,
    active_raw_report: Option<&RawFailureReport>,
    active_capsule: Option<&crate::capsule::CapsuleV1>,
) -> (Vec<TestFailureCandidate>, usize, usize) {
    if xml_entries.is_empty() {
        return (Vec::new(), 0, 0);
    }

    let Some(la) = log_analysis else {
        // Without a console log, only suppress XML from tasks explicitly excluded by a passing
        // failure-report.json whose executedTasks are recorded.
        let report_passed_without_task = |inferred_task: Option<&str>| -> bool {
            let Some(rep) = active_raw_report else {
                return false;
            };
            let is_pass = matches!(
                rep.status.as_deref().map(str::trim).map(str::to_ascii_lowercase).as_deref(),
                Some("passed" | "pass" | "success" | "ok" | "no_failures_found")
            );
            if !is_pass || rep.executed_tasks.is_empty() {
                return false;
            }
            match inferred_task {
                Some(tp) => !rep.executed_tasks.iter().any(|t| t.as_path() == tp),
                None => true,
            }
        };
        let mut kept = Vec::new();
        let mut stale_files = 0usize;
        let mut stale_tests = 0usize;
        for (_xml_path, inferred_task, cands) in xml_entries {
            if report_passed_without_task(inferred_task.as_deref()) {
                stale_files += 1;
                stale_tests += cands.len();
            } else {
                kept.extend(cands);
            }
        }
        return (kept, stale_files, stale_tests);
    };

    let body = extra_log_body.unwrap_or("");
    let (executed_log_tasks, saw_any_task_header) = parse_executed_tasks_from_gradle_log(body);
    let log_failed_tests = parse_gradle_log_failed_tests(body, None);
    let log_mentions_failing_tests = body.contains("There were failing tests");

    let matches_log_failed_test = |cand: &TestFailureCandidate| -> bool {
        log_failed_tests.iter().any(|lt| {
            lt.method_name == cand.method_name
                && (lt.class_name == cand.class_name
                    || (!lt.class_name.contains('.')
                        && cand.class_name.ends_with(&format!(".{}", lt.class_name))))
        })
    };

    let corroborated_by_active_report_or_capsule =
        |cand: &TestFailureCandidate, inferred_task: Option<&str>| -> bool {
            if let Some(rep) = active_raw_report {
                let test_match = rep.failed_tests.iter().any(|ft| {
                    ft.class_name.as_deref().map(str::trim) == Some(cand.class_name.as_str())
                        && normalize_junit_method_name(&ft.method_name) == cand.method_name
                });
                let task_match = inferred_task.is_some_and(|tp| {
                    rep.failed_tasks.iter().any(|ft| match ft {
                        RawFailedTaskEntry::Path(p) => p.trim() == tp,
                        RawFailedTaskEntry::Obj(obj) => obj.path.trim() == tp,
                    })
                });
                if test_match || task_match {
                    return true;
                }
            }
            if let Some(cap) = active_capsule {
                let test_match = cap
                    .test_runs
                    .iter()
                    .filter(|tr| tr.outcome.eq_ignore_ascii_case("FAILED"))
                    .any(|tr| {
                        tr.class_name.as_deref().map(str::trim) == Some(cand.class_name.as_str())
                            && normalize_junit_method_name(&tr.method_name) == cand.method_name
                    })
                    || cap.failures.iter().any(|f| {
                        f.class_name.as_deref().map(str::trim) == Some(cand.class_name.as_str())
                            && f.method_name
                                .as_deref()
                                .map(normalize_junit_method_name)
                                .as_deref()
                                == Some(cand.method_name.as_str())
                    });
                let task_match = inferred_task.is_some_and(|tp| {
                    cap.tasks
                        .iter()
                        .any(|t| t.task_path.trim() == tp && t.outcome.eq_ignore_ascii_case("FAILED"))
                        || cap.failures.iter().any(|f| f.task_path.trim() == tp)
                });
                if test_match || task_match {
                    return true;
                }
            }
            false
        };

    let mut kept = Vec::new();
    let mut stale_files = 0usize;
    let mut stale_tests = 0usize;

    for (_xml_path, inferred_task, cands) in xml_entries {
        let task_executed_in_log = inferred_task
            .as_deref()
            .is_some_and(|tp| executed_log_tasks.contains(tp));
        let task_failed_in_log = inferred_task.as_deref().is_some_and(|tp| {
            la.failed_task_headers.iter().any(|h| h == tp)
                || la.failures.iter().any(|f| f.task_path.as_deref() == Some(tp))
        });

        let mut kept_in_file = Vec::new();
        for cand in cands {
            let keep = if la.build_succeeded && !la.build_failed {
                // Under `BUILD SUCCESSFUL`, ignore historical XML unless corroborated by
                // current-build failure evidence (e.g. `ignoreFailures = true` console lines or
                // active report/capsule failure records for an executed test task).
                corroborated_by_active_report_or_capsule(&cand, inferred_task.as_deref())
                    || matches_log_failed_test(&cand)
                    || (task_executed_in_log && log_mentions_failing_tests)
            } else if la.build_failed {
                // Under `BUILD FAILED`, keep XML if its test task ran/failed in this build, if
                // corroborated by log/report/capsule, or if the log is a bare fragment lacking
                // any task headers or failure blocks.
                let has_task_or_failure_context = saw_any_task_header
                    || !la.failures.is_empty()
                    || active_raw_report.is_some()
                    || active_capsule.is_some();
                if !has_task_or_failure_context {
                    true
                } else {
                    task_executed_in_log
                        || task_failed_in_log
                        || matches_log_failed_test(&cand)
                        || corroborated_by_active_report_or_capsule(&cand, inferred_task.as_deref())
                }
            } else if saw_any_task_header {
                task_executed_in_log
                    || matches_log_failed_test(&cand)
                    || corroborated_by_active_report_or_capsule(&cand, inferred_task.as_deref())
            } else {
                true
            };

            if keep {
                kept_in_file.push(cand);
            } else {
                stale_tests += 1;
            }
        }

        if kept_in_file.is_empty() {
            stale_files += 1;
        } else {
            kept.extend(kept_in_file);
        }
    }

    (kept, stale_files, stale_tests)
}

/// JVM heap/stack options of a worker's argv (what `maxHeapSize` / `jvmArgs` produced).
fn worker_heap_args(argv: Option<&[String]>) -> Vec<String> {
    argv.unwrap_or(&[])
        .iter()
        .filter(|a| {
            a.starts_with("-Xmx")
                || a.starts_with("-Xms")
                || a.starts_with("-Xss")
                || a.starts_with("-XX:MaxRAM")
                || a.starts_with("-XX:MaxMetaspaceSize")
        })
        .cloned()
        .collect()
}

/// `Gradle Worker Daemon 1` from `Process 'Gradle Worker Daemon 1' finished with ...`.
fn worker_process_name(task: &DiagnosedFailedTask, is_test: bool) -> String {
    [&task.root_cause, &task.wrapper_message, &task.message]
        .into_iter()
        .flatten()
        .find_map(|m| {
            let rest = m.split_once("Process '")?.1;
            Some(rest.split('\'').next()?.to_string())
        })
        .unwrap_or_else(|| {
            if is_test {
                "test worker JVM".to_string()
            } else {
                "Gradle worker process".to_string()
            }
        })
}

/// Make a dead worker (`processLedger` signal / non-zero exit, `crashDiagnostics`) the root
/// cause of its task; Gradle's own message becomes the wrapper.
fn apply_worker_exits(rep: &RawFailureReport, failed_tasks: &mut [DiagnosedFailedTask]) {
    let crash = rep.crash_diagnostics.as_ref();
    let crash_kind = crash.and_then(|c| non_empty_opt(c.crash_kind.clone()));
    let apply = |task: &mut DiagnosedFailedTask,
                     is_test: bool,
                     exit_code: Option<i64>,
                     signal: Option<String>,
                     duration_ms: Option<u64>,
                     jvm_args: Vec<String>| {
        let process = worker_process_name(task, is_test);
        let description = crate::gradle::failure::describe_worker_exit(
            &task.task_path,
            &process,
            exit_code,
            signal.as_deref(),
            duration_ms,
        );
        if let Some(previous) = task.root_cause.take() {
            task.wrapper_message = Some(previous);
        }
        task.root_cause = Some(description.clone());
        task.message = Some(description);
        task.root_cause_kind = Some(
            if is_test {
                "test_worker_crash"
            } else {
                "worker_crash"
            }
            .to_string(),
        );
        task.worker_exit = Some(crate::gradle::failure::WorkerExit {
            process,
            exit_code,
            signal,
            duration_ms,
            crash_kind: crash_kind.clone(),
            jvm_args,
            test_report: None,
        });
    };
    for entry in rep.process_ledger.as_deref().unwrap_or(&[]) {
        let signal = non_empty_opt(entry.signal.clone());
        if signal.is_none() && !entry.exit_code.is_some_and(|c| c != 0) {
            continue;
        }
        let Some(tp) = entry.task_path.as_deref() else {
            continue;
        };
        let Some(task) = failed_tasks.iter_mut().find(|t| t.task_path == tp) else {
            continue;
        };
        let is_test = entry.task_type.as_deref() == Some("Test");
        apply(
            task,
            is_test,
            entry.exit_code,
            signal,
            entry.duration_ms,
            worker_heap_args(entry.argv.as_deref()),
        );
    }
    // crashDiagnostics without a ledger entry: it belongs to the only failed task.
    if let (Some(c), [task]) = (crash, &mut *failed_tasks) {
        let crashed = crash_kind.is_some()
            || non_empty_opt(c.signal.clone()).is_some()
            || c.exit_code.is_some_and(|x| x != 0)
            || c.hs_err_excerpt.as_ref().is_some_and(|v| !v.is_null());
        if crashed && task.worker_exit.is_none() {
            let is_test = is_test_task_path(&task.task_path);
            apply(task, is_test, c.exit_code, non_empty_opt(c.signal.clone()), None, Vec::new());
        }
    }
}

/// Gradle's `Gradle Test Executor N` / `failed to execute tests` pseudo-test: the test worker
/// JVM died. The deepest `Caused by:` (e.g. an OutOfMemoryError) is the root cause when it
/// survived; otherwise say the worker terminated abnormally and point at its heap settings.
fn apply_test_worker_crash(
    pt: &DiagnosedFailedTest,
    rep: Option<&RawFailureReport>,
    failed_tasks: &mut Vec<DiagnosedFailedTask>,
    seen_failed_tasks: &mut BTreeSet<String>,
) {
    let tp = pt.task_path.clone().unwrap_or_else(|| ":test".to_string());
    if seen_failed_tasks.insert(tp.clone()) {
        failed_tasks.push(DiagnosedFailedTask {
            task_path: tp.clone(),
            failure_type: None,
            message: None,
            stack_trace: None,
            stack_frames_omitted: None,
            root_cause: None,
            wrapper_message: None,
            root_cause_kind: None,
            where_location: None,
            compiler_errors: Vec::new(),
            worker_exit: None,
        });
    }
    let Some(task) = failed_tasks.iter_mut().find(|t| t.task_path == tp) else {
        return;
    };
    let ledger = rep
        .and_then(|r| r.process_ledger.as_deref())
        .and_then(|l| l.iter().find(|e| e.task_path.as_deref() == Some(tp.as_str())));
    let jvm_args = worker_heap_args(ledger.and_then(|e| e.argv.as_deref()));
    // `There were failing tests. See the report at: ...` is a wrapper, so look at the whole chain.
    let report_chain: Vec<String> = rep
        .map(|r| {
            r.failed_tasks
                .iter()
                .filter_map(|e| match e {
                    RawFailedTaskEntry::Obj(o) if o.path.trim() == tp => {
                        Some(crate::gradle::failure::flatten_chain(&o.failures))
                    }
                    _ => None,
                })
                .flatten()
                .collect()
        })
        .unwrap_or_default();
    let test_report = [&task.root_cause, &task.wrapper_message, &task.message]
        .into_iter()
        .flatten()
        .chain(report_chain.iter())
        .find_map(|m| {
            let r = m.split_once("See the report at: ")?.1.trim();
            Some(r.strip_prefix("file://").unwrap_or(r).to_string())
        });
    if let Some(we) = task.worker_exit.as_mut() {
        // The ledger already named the signal / exit code; add the heap and report pointers.
        if we.jvm_args.is_empty() {
            we.jvm_args = jvm_args;
        }
        we.test_report = we.test_report.take().or(test_report);
        return;
    }
    let texts: Vec<&str> = [&pt.message, &pt.stack_trace, &task.stack_trace]
        .into_iter()
        .flatten()
        .map(String::as_str)
        .collect();
    let cause = pt
        .stack_trace
        .as_deref()
        .and_then(crate::gradle::failure::deepest_caused_by)
        .or_else(|| {
            texts.iter().find_map(|t| {
                t.lines()
                    .find(|l| l.contains("OutOfMemoryError"))
                    .map(|l| l.trim().to_string())
            })
        });
    let description = match cause {
        Some(c) => format!("test worker JVM of {tp} failed: {c}"),
        None => format!(
            "test worker JVM of {tp} terminated abnormally ({} could not complete; no OutOfMemoryError or other cause survived in the JUnit XML or failure-report.json)",
            pt.class_name
        ),
    };
    if let Some(previous) = task.root_cause.take() {
        task.wrapper_message = Some(previous);
    }
    task.root_cause = Some(description.clone());
    task.message = Some(description);
    task.root_cause_kind = Some("test_worker_crash".to_string());
    task.worker_exit = Some(crate::gradle::failure::WorkerExit {
        process: format!("test worker JVM ({})", pt.class_name),
        exit_code: ledger.and_then(|e| e.exit_code),
        signal: ledger.and_then(|e| non_empty_opt(e.signal.clone())),
        duration_ms: ledger.and_then(|e| e.duration_ms),
        crash_kind: None,
        jvm_args,
        test_report,
    });
}

/// `There were failing tests` with no failing test anywhere (no `failedTests`, no JUnit XML, no
/// executor pseudo-test): the results never got written, typically because the test worker
/// died. Say exactly that instead of "trace the cause through the task chain" and drop the
/// task-order hypothesis; the worker's heap flags from `processLedger` are the first suspect.
fn apply_test_results_missing(
    rep: Option<&RawFailureReport>,
    failed_tasks: &mut [DiagnosedFailedTask],
    failed_tests: &[DiagnosedFailedTest],
    log_analysis: Option<&crate::gradle::failure::GradleLogAnalysis>,
) {
    for task in failed_tasks.iter_mut() {
        if task.worker_exit.is_some()
            || failed_tests
                .iter()
                .any(|t| t.task_path.as_deref().is_none_or(|p| p == task.task_path))
        {
            continue;
        }
        // `There were failing tests` is a wrapper, so it is rarely the root cause: look at the
        // report's whole cause chain and the log's `* What went wrong:` chain as well.
        let report_chain: Vec<String> = rep
            .map(|r| {
                r.failed_tasks
                    .iter()
                    .filter_map(|e| match e {
                        RawFailedTaskEntry::Obj(o) if o.path.trim() == task.task_path => {
                            Some(crate::gradle::failure::flatten_chain(&o.failures))
                        }
                        _ => None,
                    })
                    .flatten()
                    .collect()
            })
            .unwrap_or_default();
        let log_chain: Vec<String> = log_analysis
            .and_then(|la| la.failure_for_task(&task.task_path))
            .map(|f| f.what_went_wrong.clone())
            .unwrap_or_default();
        let found: Option<Option<String>> = [&task.root_cause, &task.wrapper_message, &task.message]
            .into_iter()
            .filter_map(|m| m.as_deref())
            .chain(report_chain.iter().map(String::as_str))
            .chain(log_chain.iter().map(String::as_str))
            .find_map(|m| {
                if !m.contains("There were failing tests") {
                    return None;
                }
                Some(m.split_once("See the report at: ").map(|(_, r)| {
                    let r = r.trim();
                    r.strip_prefix("file://").unwrap_or(r).to_string()
                }))
            });
        let Some(report) = found else {
            continue;
        };
        let ledger = rep
            .and_then(|r| r.process_ledger.as_deref())
            .and_then(|l| l.iter().find(|e| e.task_path.as_deref() == Some(task.task_path.as_str())));
        let heap = worker_heap_args(ledger.and_then(|e| e.argv.as_deref()));
        let description = format!(
            "{} reported failing tests, but no failing test was recorded ({}): the test worker likely died before writing results{}{}",
            task.task_path,
            if rep.is_some() {
                "failure-report.json lists none, no JUnit XML was found"
            } else {
                "no failure-report.json, no JUnit XML, no failed test in the log"
            },
            if heap.is_empty() {
                String::new()
            } else {
                format!("; it ran with {}", heap.join(" "))
            },
            report.map(|r| format!("; test report: {r}")).unwrap_or_default()
        );
        if task.wrapper_message.is_none() {
            task.wrapper_message = task.root_cause.take();
        }
        task.root_cause = Some(description.clone());
        task.message = Some(description);
        task.root_cause_kind = Some("test_results_missing".to_string());
    }
}

/// Next action for a failed non-test task, chosen from its root-cause kind: a missing
/// file/class makes an undeclared task dependency plausible (`rewind why-failed` names the
/// producer); a compilation error points at the first compiler error (re-running shuffled builds
/// cannot help); anything else goes to `rewind why-failed`.
fn diagnose_task_next_action(
    task: &DiagnosedFailedTask,
    project_dir_str: &str,
    log_path: Option<&str>,
    log_failure: Option<&crate::gradle::failure::GradleLogFailure>,
) -> DiagnoseNextAction {
    let why_failed = |reason: String| DiagnoseNextAction {
        tool: "rewind_why_failed".to_string(),
        args: json!({ "project_dir": project_dir_str, "log": log_path }),
        reason,
    };
    match task.root_cause_kind.as_deref() {
        Some("dependency_not_found") => {
            let coordinate = task
                .root_cause
                .as_deref()
                .and_then(|r| r.split_once("Could not find "))
                .map(|(_, c)| c.trim().trim_end_matches('.').to_string());
            // `Could not resolve all files for configuration ':core:compileClasspath'.`
            let configuration = log_failure.and_then(|f| {
                f.what_went_wrong.iter().find_map(|l| {
                    let rest = l.split_once("for configuration '")?.1;
                    Some(rest.split('\'').next()?.to_string())
                })
            });
            let searched: Vec<String> = log_failure
                .map(|f| {
                    f.details
                        .iter()
                        .filter(|d| d.contains("://"))
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            DiagnoseNextAction {
                tool: "check_dependency".to_string(),
                args: json!({
                    "project_dir": project_dir_str,
                    "task": task.task_path,
                    "coordinate": coordinate,
                    "configuration": configuration,
                    "searched_locations": searched,
                }),
                reason: format!(
                    "Dependency {} was not found in the configured repositories{}: check the coordinate (group:artifact:version) and the repositories {{}} block; this is not a network failure",
                    coordinate.as_deref().unwrap_or("<unknown>"),
                    if searched.is_empty() {
                        String::new()
                    } else {
                        format!(" (searched: {})", searched.join(", "))
                    }
                ),
            }
        }
        Some("missing_file" | "missing_class") => why_failed(format!(
            "{} failed on a missing {}: an undeclared producer -> consumer task dependency is plausible; why-failed matches the missing path against recorded task outputs",
            task.task_path,
            if task.root_cause_kind.as_deref() == Some("missing_class") { "class" } else { "file" }
        )),
        Some("compilation") => {
            let first = task.compiler_errors.first();
            DiagnoseNextAction {
                tool: "fix_compile_error".to_string(),
                args: json!({
                    "project_dir": project_dir_str,
                    "task": task.task_path,
                    "file": first.map(|c| c.file.clone()),
                    "line": first.map(|c| c.line),
                    "message": first.map(|c| c.message.clone()),
                }),
                reason: match first {
                    Some(c) => format!("Compilation failed: fix {} then re-run {}", c.display(), task.task_path),
                    None => format!(
                        "Compilation failed in {}; pass the console log (--log) to locate the first compiler error",
                        task.task_path
                    ),
                },
            }
        }
        Some("worker_crash" | "test_worker_crash") => {
            let we = task.worker_exit.clone().unwrap_or_default();
            let heap = if we.jvm_args.is_empty() {
                String::new()
            } else {
                format!(" (the worker ran with {})", we.jvm_args.join(" "))
            };
            let reason = if we.signal.is_some() {
                format!(
                    "{}: a signal from outside the worker killed it (CI step timeout, OOM killer or a cancelled build); find what sent it, re-running a shuffled build cannot help. Re-run {} with --info to see the worker's last output",
                    task.root_cause.as_deref().unwrap_or("worker killed"),
                    task.task_path
                )
            } else if task.root_cause_kind.as_deref() == Some("test_worker_crash") {
                format!(
                    "{}: check the Test task's maxHeapSize/jvmArgs{heap}{}; re-run {} with --info to see the worker's stderr",
                    task.root_cause.as_deref().unwrap_or("test worker crashed"),
                    we.test_report
                        .as_deref()
                        .map(|r| format!(" and the test report {r}"))
                        .unwrap_or_default(),
                    task.task_path
                )
            } else {
                format!(
                    "{}: check the worker's heap settings{heap}; re-run {} with --info to see its last output",
                    task.root_cause.as_deref().unwrap_or("worker crashed"),
                    task.task_path
                )
            };
            DiagnoseNextAction {
                tool: "inspect_worker_crash".to_string(),
                args: json!({
                    "project_dir": project_dir_str,
                    "task": task.task_path,
                    "worker_exit": we,
                }),
                reason,
            }
        }
        Some("test_results_missing") => DiagnoseNextAction {
            tool: "inspect_worker_crash".to_string(),
            args: json!({
                "project_dir": project_dir_str,
                "task": task.task_path,
            }),
            reason: format!(
                "{}. Re-run {} with --info: the test worker's last output (an OutOfMemoryError, a System.exit or a JVM crash) shows there; check the Test task's maxHeapSize/jvmArgs. Re-running a shuffled build cannot help",
                task.root_cause.as_deref().unwrap_or("no test results were written"),
                task.task_path
            ),
        },
        _ => why_failed(format!(
            "Trace the cause of {} through the task chain and build reports",
            task.task_path
        )),
    }
}

/// Metadata describing a Gradle `Test` task and its associated source set.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct GradleTestTaskInfo {
    pub task_name: String,
    pub task_path: String,
    pub source_set_name: String,
    pub classes_task_name: String,
    pub runtime_classpath_config: String,
    pub classes_dirs: Vec<String>,
}

/// Derive the Gradle classes task name or path from a test task name or path,
/// preserving any Gradle project path prefix.
pub fn derive_classes_task_name(task_or_path: &str) -> String {
    let trimmed = task_or_path.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Some((prefix, leaf)) = trimmed.rsplit_once(':') {
        if leaf.is_empty() || leaf.ends_with("Classes") {
            trimmed.to_string()
        } else {
            format!("{prefix}:{leaf}Classes")
        }
    } else if trimmed.ends_with("Classes") {
        trimmed.to_string()
    } else {
        format!("{trimmed}Classes")
    }
}

/// Derive the Gradle runtime classpath configuration name from a test task name or path.
pub fn derive_runtime_classpath_config(task_or_path: &str) -> String {
    let trimmed = task_or_path.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let leaf = trimmed.rsplit(':').next().unwrap_or(trimmed);
    if leaf.is_empty() {
        String::new()
    } else {
        format!("{leaf}RuntimeClasspath")
    }
}

fn build_gradle_classes_dirs(rel_project_prefix: &str, source_set_name: &str) -> Vec<String> {
    let prefix = if rel_project_prefix.is_empty() {
        String::new()
    } else {
        format!("{rel_project_prefix}/")
    };
    vec![
        format!("{prefix}build/classes/java/{source_set_name}"),
        format!("{prefix}build/classes/kotlin/{source_set_name}"),
        format!("{prefix}build/resources/{source_set_name}"),
    ]
}

fn make_gradle_test_task_info(task_or_path: &str) -> GradleTestTaskInfo {
    let trimmed = task_or_path.trim();
    let (rel_prefix, task_name) = if let Some((proj_path, leaf)) = trimmed.rsplit_once(':') {
        let rel = proj_path.trim_start_matches(':').replace(':', "/");
        (rel, leaf.to_string())
    } else {
        (String::new(), trimmed.to_string())
    };
    let source_set_name = task_name.clone();
    GradleTestTaskInfo {
        task_name,
        task_path: trimmed.to_string(),
        source_set_name: source_set_name.clone(),
        classes_task_name: derive_classes_task_name(trimmed),
        runtime_classpath_config: derive_runtime_classpath_config(trimmed),
        classes_dirs: build_gradle_classes_dirs(&rel_prefix, &source_set_name),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum GradleDslBlockKind {
    SourceSets,
    Suites,
    Tasks,
    Other,
}

fn is_gradle_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_gradle_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn skip_quoted_literal(s: &str, start: usize) -> usize {
    let rest = &s[start..];
    if rest.starts_with("\"\"\"") {
        let mut i = start + 3;
        while i < s.len() {
            if s[i..].starts_with('\\') {
                let next_char_len = s[i + 1..].chars().next().map_or(0, char::len_utf8);
                i += 1 + next_char_len;
                continue;
            }
            if s[i..].starts_with("\"\"\"") {
                return i + 3;
            }
            i += s[i..].chars().next().map_or(1, char::len_utf8);
        }
        return s.len();
    }
    if rest.starts_with("'''") {
        let mut i = start + 3;
        while i < s.len() {
            if s[i..].starts_with('\\') {
                let next_char_len = s[i + 1..].chars().next().map_or(0, char::len_utf8);
                i += 1 + next_char_len;
                continue;
            }
            if s[i..].starts_with("'''") {
                return i + 3;
            }
            i += s[i..].chars().next().map_or(1, char::len_utf8);
        }
        return s.len();
    }

    let quote = s.as_bytes()[start];
    let mut i = start + 1;
    while i < s.len() {
        let b = s.as_bytes()[i];
        if b == b'\\' {
            let next_char_len = s[i + 1..].chars().next().map_or(0, char::len_utf8);
            i += 1 + next_char_len;
            continue;
        }
        if b == quote {
            return i + 1;
        }
        i += s[i..].chars().next().map_or(1, char::len_utf8);
    }
    s.len()
}

fn strip_gradle_comments(content: &str) -> String {
    let mut out = String::with_capacity(content.len());
    let mut i = 0;
    while i < content.len() {
        let rest = &content[i..];
        if rest.starts_with("//") {
            while i < content.len() && content.as_bytes()[i] != b'\n' {
                i += content[i..].chars().next().map_or(1, char::len_utf8);
            }
            continue;
        }
        if rest.starts_with("/*") {
            i += 2;
            while i < content.len() {
                if content[i..].starts_with("*/") {
                    i += 2;
                    break;
                }
                if content.as_bytes()[i] == b'\n' {
                    out.push('\n');
                }
                i += content[i..].chars().next().map_or(1, char::len_utf8);
            }
            continue;
        }
        let b = content.as_bytes()[i];
        if b == b'"' || b == b'\'' {
            let end = skip_quoted_literal(content, i);
            out.push_str(&content[i..end]);
            i = end;
            continue;
        }
        let ch = rest.chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn skip_ws(s: &str, mut pos: usize) -> usize {
    while pos < s.len() {
        let ch = s[pos..].chars().next().unwrap();
        if ch.is_whitespace() {
            pos += ch.len_utf8();
        } else {
            break;
        }
    }
    pos
}

fn read_ident_at(s: &str, pos: usize) -> Option<(&str, usize)> {
    let bytes = s.as_bytes();
    if pos >= bytes.len() || !is_gradle_ident_start(bytes[pos]) {
        return None;
    }
    let mut end = pos + 1;
    while end < bytes.len() && is_gradle_ident_byte(bytes[end]) {
        end += 1;
    }
    Some((&s[pos..end], end))
}

fn read_quoted_string_at(s: &str, pos: usize) -> Option<(String, usize)> {
    let bytes = s.as_bytes();
    if pos >= bytes.len() {
        return None;
    }
    let quote = bytes[pos];
    if quote != b'"' && quote != b'\'' {
        return None;
    }
    let mut i = pos + 1;
    let mut val = String::new();
    while i < s.len() {
        let b = bytes[i];
        if b == b'\\' {
            if let Some(next_ch) = s[i + 1..].chars().next() {
                val.push(next_ch);
                i += 1 + next_ch.len_utf8();
                continue;
            }
            break;
        }
        if b == quote {
            return Some((val, i + 1));
        }
        let ch = s[i..].chars().next().unwrap();
        val.push(ch);
        i += ch.len_utf8();
    }
    None
}

fn read_generic_angle_at(s: &str, pos: usize) -> Option<(&str, usize)> {
    if !s[pos..].starts_with('<') {
        return None;
    }
    let mut depth = 0usize;
    let mut i = pos;
    while i < s.len() {
        let b = s.as_bytes()[i];
        if b == b'<' {
            depth += 1;
        } else if b == b'>' {
            depth -= 1;
            if depth == 0 {
                return Some((s[pos + 1..i].trim(), i + 1));
            }
        } else if b == b'\n' {
            return None;
        }
        i += s[i..].chars().next().map_or(1, char::len_utf8);
    }
    None
}

fn find_matching_paren(s: &str, open_paren_pos: usize) -> Option<usize> {
    if !s[open_paren_pos..].starts_with('(') {
        return None;
    }
    let mut depth = 0usize;
    let mut i = open_paren_pos;
    while i < s.len() {
        let b = s.as_bytes()[i];
        if b == b'"' || b == b'\'' {
            i = skip_quoted_literal(s, i);
            continue;
        }
        if b == b'(' {
            depth += 1;
        } else if b == b')' {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        }
        i += s[i..].chars().next().map_or(1, char::len_utf8);
    }
    None
}

fn contains_type_word(haystack: &str, type_name: &str) -> bool {
    let mut start = 0;
    while let Some(rel) = haystack[start..].find(type_name) {
        let idx = start + rel;
        let end = idx + type_name.len();
        let left_ok = idx == 0 || !is_gradle_ident_byte(haystack.as_bytes()[idx - 1]);
        let right_ok = end == haystack.len() || !is_gradle_ident_byte(haystack.as_bytes()[end]);
        if left_ok && right_ok {
            return true;
        }
        start = idx + 1;
    }
    false
}

fn is_test_type_expr(expr: &str) -> bool {
    let trimmed = expr.trim();
    trimmed == "Test"
        || trimmed.ends_with(".Test")
        || trimmed == "Test::class"
        || trimmed.ends_with(".Test::class")
        || trimmed == "Test::class.java"
        || trimmed.ends_with(".Test::class.java")
}

fn is_jvm_test_suite_type_expr(expr: &str) -> bool {
    let trimmed = expr.trim();
    contains_type_word(trimmed, "JvmTestSuite")
}

fn parse_first_quoted_arg(paren_inner: &str) -> Option<(String, &str)> {
    let mut p = skip_ws(paren_inner, 0);
    if let Some((ident, after_ident)) = read_ident_at(paren_inner, p) {
        if ident == "name" {
            let after_ws = skip_ws(paren_inner, after_ident);
            if paren_inner[after_ws..].starts_with(':') || paren_inner[after_ws..].starts_with('=')
            {
                p = skip_ws(paren_inner, after_ws + 1);
            }
        }
    }
    let (name, after_str) = read_quoted_string_at(paren_inner, p)?;
    Some((name, paren_inner[after_str..].trim()))
}

fn parse_groovy_named_arg_value(paren_inner: &str, key: &str) -> Option<String> {
    let mut i = 0;
    while i < paren_inner.len() {
        let b = paren_inner.as_bytes()[i];
        if b == b'"' || b == b'\'' {
            i = skip_quoted_literal(paren_inner, i);
            continue;
        }
        if let Some((ident, after_ident)) = read_ident_at(paren_inner, i) {
            let left_ok = i == 0 || !is_gradle_ident_byte(paren_inner.as_bytes()[i - 1]);
            if left_ok && ident == key {
                let after_ws = skip_ws(paren_inner, after_ident);
                if paren_inner[after_ws..].starts_with(':') {
                    let val_pos = skip_ws(paren_inner, after_ws + 1);
                    if let Some((val, _)) = read_quoted_string_at(paren_inner, val_pos) {
                        return Some(val);
                    }
                }
            }
            i = after_ident;
            continue;
        }
        i += paren_inner[i..].chars().next().map_or(1, char::len_utf8);
    }
    None
}

fn has_groovy_type_test(paren_inner: &str) -> bool {
    let mut i = 0;
    while i < paren_inner.len() {
        let b = paren_inner.as_bytes()[i];
        if b == b'"' || b == b'\'' {
            i = skip_quoted_literal(paren_inner, i);
            continue;
        }
        if let Some((ident, after_ident)) = read_ident_at(paren_inner, i) {
            let left_ok = i == 0 || !is_gradle_ident_byte(paren_inner.as_bytes()[i - 1]);
            if left_ok && ident == "type" {
                let after_ws = skip_ws(paren_inner, after_ident);
                if paren_inner[after_ws..].starts_with(':') {
                    let val_pos = skip_ws(paren_inner, after_ws + 1);
                    let rest = &paren_inner[val_pos..];
                    let val_token_end = rest
                        .find(|c: char| c == ',' || c == ')' || c.is_whitespace())
                        .unwrap_or(rest.len());
                    if is_test_type_expr(&rest[..val_token_end]) {
                        return true;
                    }
                }
            }
            i = after_ident;
            continue;
        }
        i += paren_inner[i..].chars().next().map_or(1, char::len_utf8);
    }
    false
}

fn is_skipped_source_set_name(name: &str) -> bool {
    matches!(
        name,
        "main"
            | "java"
            | "kotlin"
            | "groovy"
            | "scala"
            | "resources"
            | "compileClasspath"
            | "runtimeClasspath"
            | "annotationProcessorPath"
            | "compileOnly"
            | "implementation"
            | "runtimeOnly"
            | "api"
            | "srcDir"
            | "srcDirs"
            | "output"
            | "all"
            | "matching"
            | "configureEach"
            | "named"
            | "create"
            | "register"
            | "getByName"
            | "maybeCreate"
            | "findByName"
            | "withType"
            | "each"
            | "configure"
            | "creating"
            | "getting"
            | "registering"
            | "existing"
            | "val"
            | "var"
            | "def"
            | "if"
            | "else"
            | "for"
            | "while"
            | "try"
            | "catch"
            | "finally"
            | "switch"
            | "return"
            | "testing"
            | "suites"
            | "tasks"
    )
}

fn trailing_ident_before_brace(prefix: &str) -> Option<&str> {
    let mut trimmed = prefix.trim_end();
    if let Some(before_parens) = trimmed.strip_suffix("()") {
        trimmed = before_parens.trim_end();
    }
    if let Some(before_cfg) = trimmed
        .strip_suffix(".configure")
        .or_else(|| trimmed.strip_suffix(".apply"))
    {
        trimmed = before_cfg.trim_end();
    }
    let bytes = trimmed.as_bytes();
    if bytes.is_empty() || !is_gradle_ident_byte(bytes[bytes.len() - 1]) {
        return None;
    }
    let mut start = bytes.len();
    while start > 0 && is_gradle_ident_byte(bytes[start - 1]) {
        start -= 1;
    }
    let ident = &trimmed[start..];
    if is_gradle_ident_start(ident.as_bytes()[0]) {
        Some(ident)
    } else {
        None
    }
}

fn classify_block_kind(prefix: &str) -> GradleDslBlockKind {
    match trailing_ident_before_brace(prefix) {
        Some("sourceSets") => GradleDslBlockKind::SourceSets,
        Some("suites") => GradleDslBlockKind::Suites,
        Some("tasks") => GradleDslBlockKind::Tasks,
        _ => GradleDslBlockKind::Other,
    }
}

fn try_parse_call_after_method(
    s: &str,
    after_method: usize,
) -> Option<(Option<&str>, Option<&str>, usize)> {
    let mut p = skip_ws(s, after_method);
    let generic_type = if let Some((gt, after_gt)) = read_generic_angle_at(s, p) {
        p = skip_ws(s, after_gt);
        Some(gt)
    } else {
        None
    };
    if !s[p..].starts_with('(') {
        return Some((generic_type, None, p));
    }
    let close_paren = find_matching_paren(s, p)?;
    Some((generic_type, Some(&s[p + 1..close_paren]), close_paren + 1))
}

fn extract_task_name_from_test_call(
    method: &str,
    generic_type: Option<&str>,
    paren_inner: Option<&str>,
) -> Option<String> {
    if !matches!(method, "register" | "create" | "named") {
        return None;
    }
    let inner = paren_inner?;
    if let Some(gt) = generic_type {
        if is_test_type_expr(gt) {
            if let Some((name, _)) = parse_first_quoted_arg(inner) {
                return Some(name);
            }
        }
        return None;
    }
    if let Some((name, rest_after_name)) = parse_first_quoted_arg(inner) {
        if let Some(after_comma) = rest_after_name.strip_prefix(',') {
            let second_arg = after_comma
                .trim_start()
                .split([',', ')'])
                .next()
                .unwrap_or("")
                .trim();
            if is_test_type_expr(second_arg) {
                return Some(name);
            }
        }
    }
    if has_groovy_type_test(inner) {
        return parse_groovy_named_arg_value(inner, "name");
    }
    None
}

fn extract_suite_name_from_call(
    method: &str,
    generic_type: Option<&str>,
    paren_inner: Option<&str>,
    in_suites_block: bool,
) -> Option<String> {
    if !matches!(
        method,
        "register" | "named" | "create" | "creating" | "getByName" | "maybeCreate"
    ) {
        return None;
    }
    let inner = paren_inner?;
    if let Some(gt) = generic_type {
        if is_jvm_test_suite_type_expr(gt) {
            return parse_first_quoted_arg(inner).map(|(n, _)| n);
        }
        return None;
    }
    if let Some((name, rest_after_name)) = parse_first_quoted_arg(inner) {
        if let Some(after_comma) = rest_after_name.strip_prefix(',') {
            let second_arg = after_comma
                .trim_start()
                .split([',', ')'])
                .next()
                .unwrap_or("")
                .trim();
            if is_jvm_test_suite_type_expr(second_arg) {
                return Some(name);
            }
        }
        if in_suites_block
            && matches!(
                method,
                "register" | "named" | "create" | "getByName" | "maybeCreate"
            )
        {
            return Some(name);
        }
    }
    None
}

fn push_discovered_task(
    name: String,
    seen: &mut HashSet<String>,
    out: &mut Vec<GradleTestTaskInfo>,
) {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return;
    }
    if seen.insert(trimmed.to_string()) {
        out.push(make_gradle_test_task_info(trimmed));
    }
}

/// Parse custom source-set and `Test` task declarations from a `build.gradle.kts`
/// or `build.gradle` build script, deduplicating by `task_name` in discovery order.
pub fn parse_gradle_test_tasks_from_build_script(content: &str) -> Vec<GradleTestTaskInfo> {
    let cleaned = strip_gradle_comments(content);
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut block_stack: Vec<GradleDslBlockKind> = Vec::new();

    let mut pos = 0;
    while pos < cleaned.len() {
        let b = cleaned.as_bytes()[pos];
        if b == b'"' || b == b'\'' {
            pos = skip_quoted_literal(&cleaned, pos);
            continue;
        }
        if b == b'{' {
            let kind = classify_block_kind(&cleaned[..pos]);
            block_stack.push(kind);
            pos += 1;
            continue;
        }
        if b == b'}' {
            block_stack.pop();
            pos += 1;
            continue;
        }

        let prev_is_ident = pos > 0 && is_gradle_ident_byte(cleaned.as_bytes()[pos - 1]);
        if !prev_is_ident {
            if let Some((ident, ident_end)) = read_ident_at(&cleaned, pos) {
                let current_block = block_stack.last().copied();

                if ident == "val" || ident == "var" {
                    let mut p = skip_ws(&cleaned, ident_end);
                    if let Some((prop_name, after_prop)) = read_ident_at(&cleaned, p) {
                        p = skip_ws(&cleaned, after_prop);
                        // Optional `: TypeAnnotation` before `by`
                        if cleaned[p..].starts_with(':') {
                            p += 1;
                            while p < cleaned.len() {
                                let ch = cleaned.as_bytes()[p];
                                if ch == b'\n' || ch == b'{' || ch == b'=' {
                                    break;
                                }
                                if !is_gradle_ident_byte(ch) {
                                    let ch_len =
                                        cleaned[p..].chars().next().map_or(1, char::len_utf8);
                                    let next_p = skip_ws(&cleaned, p + ch_len);
                                    if let Some(("by", _)) = read_ident_at(&cleaned, next_p) {
                                        p = next_p;
                                        break;
                                    }
                                }
                                p += cleaned[p..].chars().next().map_or(1, char::len_utf8);
                            }
                        }
                        if let Some(("by", after_by)) = read_ident_at(&cleaned, p) {
                            let rhs_pos = skip_ws(&cleaned, after_by);
                            if let Some((first_rhs, after_first)) = read_ident_at(&cleaned, rhs_pos)
                            {
                                let (prefix_obj, delegate_method, after_delegate) =
                                    if first_rhs == "tasks" || first_rhs == "sourceSets" {
                                        let dot_pos = skip_ws(&cleaned, after_first);
                                        if cleaned[dot_pos..].starts_with('.') {
                                            let m_pos = skip_ws(&cleaned, dot_pos + 1);
                                            if let Some((m, after_m)) = read_ident_at(&cleaned, m_pos)
                                            {
                                                (Some(first_rhs), m, after_m)
                                            } else {
                                                (None, first_rhs, after_first)
                                            }
                                        } else {
                                            (None, first_rhs, after_first)
                                        }
                                    } else {
                                        (None, first_rhs, after_first)
                                    };

                                if matches!(
                                    delegate_method,
                                    "registering" | "creating" | "getting" | "existing"
                                ) {
                                    if let Some((_, paren_inner, _)) =
                                        try_parse_call_after_method(&cleaned, after_delegate)
                                    {
                                        let has_test_arg = paren_inner
                                            .is_some_and(|inner| is_test_type_expr(inner));
                                        let has_suite_arg = paren_inner.is_some_and(|inner| {
                                            is_jvm_test_suite_type_expr(inner)
                                        });
                                        let matched = match prefix_obj {
                                            Some("tasks") => has_test_arg,
                                            Some("sourceSets") => {
                                                !is_skipped_source_set_name(prop_name)
                                            }
                                            _ => {
                                                has_suite_arg
                                                    || (current_block
                                                        == Some(GradleDslBlockKind::Suites)
                                                        && paren_inner.is_none_or(|i| i.trim().is_empty()))
                                                    || (current_block
                                                        == Some(GradleDslBlockKind::Tasks)
                                                        && has_test_arg)
                                                    || (current_block
                                                        == Some(GradleDslBlockKind::SourceSets)
                                                        && matches!(
                                                            delegate_method,
                                                            "creating" | "getting" | "registering"
                                                        )
                                                        && !is_skipped_source_set_name(prop_name))
                                            }
                                        };
                                        if matched {
                                            push_discovered_task(
                                                prop_name.to_string(),
                                                &mut seen,
                                                &mut out,
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }
                    pos = ident_end;
                    continue;
                }

                if ident == "tasks" {
                    let dot_pos = skip_ws(&cleaned, ident_end);
                    if cleaned[dot_pos..].starts_with('.') {
                        let m_pos = skip_ws(&cleaned, dot_pos + 1);
                        if let Some((method, after_method)) = read_ident_at(&cleaned, m_pos) {
                            if let Some((gt, inner, _)) =
                                try_parse_call_after_method(&cleaned, after_method)
                            {
                                if let Some(task_name) =
                                    extract_task_name_from_test_call(method, gt, inner)
                                {
                                    push_discovered_task(task_name, &mut seen, &mut out);
                                }
                            }
                            pos = after_method;
                            continue;
                        }
                    }
                }

                if ident == "sourceSets" {
                    let dot_pos = skip_ws(&cleaned, ident_end);
                    if cleaned[dot_pos..].starts_with('.') {
                        let m_pos = skip_ws(&cleaned, dot_pos + 1);
                        if let Some((method, after_method)) = read_ident_at(&cleaned, m_pos) {
                            if matches!(method, "create" | "named" | "register" | "maybeCreate") {
                                if let Some((_, Some(inner), _)) =
                                    try_parse_call_after_method(&cleaned, after_method)
                                {
                                    if let Some((ss_name, _)) = parse_first_quoted_arg(inner) {
                                        if !is_skipped_source_set_name(&ss_name) {
                                            push_discovered_task(ss_name, &mut seen, &mut out);
                                        }
                                    }
                                }
                            }
                            pos = after_method;
                            continue;
                        }
                    }
                }

                if ident == "task" {
                    let after_ws = skip_ws(&cleaned, ident_end);
                    if !cleaned[after_ws..].starts_with('.')
                        && !cleaned[after_ws..].starts_with('=')
                        && !cleaned[after_ws..].starts_with(':')
                    {
                        if let Some((task_name, after_name)) = read_ident_at(&cleaned, after_ws) {
                            let paren_pos = skip_ws(&cleaned, after_name);
                            if cleaned[paren_pos..].starts_with('(') {
                                if let Some(close_paren) = find_matching_paren(&cleaned, paren_pos)
                                {
                                    let inner = &cleaned[paren_pos + 1..close_paren];
                                    if has_groovy_type_test(inner) {
                                        push_discovered_task(
                                            task_name.to_string(),
                                            &mut seen,
                                            &mut out,
                                        );
                                    }
                                }
                            }
                        } else if cleaned[after_ws..].starts_with('(') {
                            if let Some(close_paren) = find_matching_paren(&cleaned, after_ws) {
                                let inner = &cleaned[after_ws + 1..close_paren];
                                if has_groovy_type_test(inner) {
                                    if let Some((name, _)) = parse_first_quoted_arg(inner) {
                                        push_discovered_task(name, &mut seen, &mut out);
                                    } else if let Some(name) =
                                        parse_groovy_named_arg_value(inner, "name")
                                    {
                                        push_discovered_task(name, &mut seen, &mut out);
                                    }
                                }
                            }
                        }
                    }
                    pos = ident_end;
                    continue;
                }

                if matches!(
                    ident,
                    "register" | "named" | "create" | "creating" | "getByName" | "maybeCreate"
                ) {
                    if let Some((gt, inner, _)) = try_parse_call_after_method(&cleaned, ident_end) {
                        if let Some(suite_name) = extract_suite_name_from_call(
                            ident,
                            gt,
                            inner,
                            current_block == Some(GradleDslBlockKind::Suites),
                        ) {
                            push_discovered_task(suite_name, &mut seen, &mut out);
                        } else if current_block == Some(GradleDslBlockKind::Tasks) {
                            if let Some(task_name) =
                                extract_task_name_from_test_call(ident, gt, inner)
                            {
                                push_discovered_task(task_name, &mut seen, &mut out);
                            }
                        } else if current_block == Some(GradleDslBlockKind::SourceSets)
                            && matches!(
                                ident,
                                "create" | "named" | "register" | "getByName" | "maybeCreate"
                            )
                        {
                            if let Some(inner_str) = inner {
                                if let Some((ss_name, _)) = parse_first_quoted_arg(inner_str) {
                                    if !is_skipped_source_set_name(&ss_name) {
                                        push_discovered_task(ss_name, &mut seen, &mut out);
                                    }
                                }
                            }
                        }
                    }
                    pos = ident_end;
                    continue;
                }

                if current_block == Some(GradleDslBlockKind::SourceSets) {
                    let after_ws = skip_ws(&cleaned, ident_end);
                    if cleaned[after_ws..].starts_with('{') && !is_skipped_source_set_name(ident) {
                        push_discovered_task(ident.to_string(), &mut seen, &mut out);
                    }
                } else if current_block == Some(GradleDslBlockKind::Suites)
                    && !is_skipped_source_set_name(ident)
                {
                    let after_ws = skip_ws(&cleaned, ident_end);
                    if cleaned[after_ws..].starts_with('(') {
                        if let Some(close_paren) = find_matching_paren(&cleaned, after_ws) {
                            let inner = &cleaned[after_ws + 1..close_paren];
                            if is_jvm_test_suite_type_expr(inner) {
                                push_discovered_task(ident.to_string(), &mut seen, &mut out);
                            }
                        }
                    }
                }

                pos = ident_end;
                continue;
            }
        }

        pos += cleaned[pos..].chars().next().map_or(1, char::len_utf8);
    }

    out
}

/// Detect custom source sets and `Test` tasks from `build.gradle.kts` / `build.gradle` in `project_dir`.
pub fn detect_gradle_test_tasks(project_dir: &Path) -> Vec<GradleTestTaskInfo> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for file_name in ["build.gradle.kts", "build.gradle"] {
        let path = project_dir.join(file_name);
        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };
        for info in parse_gradle_test_tasks_from_build_script(&content) {
            if seen.insert(info.task_name.clone()) {
                out.push(info);
            }
        }
    }
    out
}

/// Resolve the target Gradle `Test` task from an explicit task/path override or by
/// inspecting `build.gradle.kts` / `build.gradle` in `project_dir`.
pub fn resolve_gradle_test_task(project_dir: &Path, explicit_task: Option<&str>) -> GradleTestTaskInfo {
    if let Some(raw) = explicit_task.map(str::trim).filter(|s| !s.is_empty()) {
        return make_gradle_test_task_info(raw);
    }
    let mut detected = detect_gradle_test_tasks(project_dir);
    if !detected.is_empty() {
        if let Some(pos) = detected.iter().position(|t| t.task_name == "test") {
            return detected.swap_remove(pos);
        }
        return detected.into_iter().next().unwrap();
    }
    make_gradle_test_task_info("test")
}

/// Extracted Gradle `-P` project properties and `-D` JVM system properties.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct GradleForwardedProperties {
    pub project_properties: BTreeMap<String, String>,
    pub system_properties: BTreeMap<String, String>,
}

fn is_internal_forwarded_property(key: &str) -> bool {
    const INTERNAL_PREFIXES: &[&str] = &["org.gradle.", "java.", "jdk.", "sun.", "rewind."];
    INTERNAL_PREFIXES
        .iter()
        .any(|prefix| key.starts_with(prefix))
}

impl GradleForwardedProperties {
    /// Format `-Pkey=val` and `-Dkey=val` CLI flags for a Gradle daemon invocation.
    pub fn to_gradle_cli_args(&self) -> Vec<String> {
        let mut args =
            Vec::with_capacity(self.project_properties.len() + self.system_properties.len());
        for (k, v) in &self.project_properties {
            args.push(format!("-P{k}={v}"));
        }
        for (k, v) in &self.system_properties {
            args.push(format!("-D{k}={v}"));
        }
        args
    }

    /// Format `-Dkey=val` JVM arguments for forked `Test` execution, forwarding user `-D`
    /// system properties and non-internal `-P` project properties (with `-D` taking precedence).
    pub fn to_test_jvm_args(&self) -> Vec<String> {
        let mut merged: BTreeMap<&str, &str> = BTreeMap::new();
        for (k, v) in &self.project_properties {
            if !is_internal_forwarded_property(k) {
                merged.insert(k.as_str(), v.as_str());
            }
        }
        for (k, v) in &self.system_properties {
            if !is_internal_forwarded_property(k) {
                merged.insert(k.as_str(), v.as_str());
            }
        }
        merged
            .into_iter()
            .map(|(k, v)| format!("-D{k}={v}"))
            .collect()
    }
}

/// Extract `-Pkey=val` / `-P key=val` / `-Pkey` and `-Dkey=val` / `-Dkey` arguments from CLI args.
pub fn extract_forwarded_gradle_properties(args: &[String]) -> GradleForwardedProperties {
    let mut props = GradleForwardedProperties::default();
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "-P" {
            if let Some(next) = args.get(i + 1) {
                if let Some((k, v)) = next.split_once('=') {
                    let key = k.trim();
                    if !key.is_empty() {
                        props
                            .project_properties
                            .insert(key.to_string(), v.to_string());
                    }
                } else {
                    let key = next.trim();
                    if !key.is_empty() {
                        props
                            .project_properties
                            .insert(key.to_string(), String::new());
                    }
                }
                i += 2;
                continue;
            }
        } else if let Some(rest) = arg.strip_prefix("-P") {
            if let Some((k, v)) = rest.split_once('=') {
                let key = k.trim();
                if !key.is_empty() {
                    props
                        .project_properties
                        .insert(key.to_string(), v.to_string());
                }
            } else {
                let key = rest.trim();
                if !key.is_empty() {
                    props
                        .project_properties
                        .insert(key.to_string(), String::new());
                }
            }
        } else if let Some(rest) = arg.strip_prefix("-D") {
            if let Some((k, v)) = rest.split_once('=') {
                let key = k.trim();
                if !key.is_empty() {
                    props
                        .system_properties
                        .insert(key.to_string(), v.to_string());
                }
            } else {
                let key = rest.trim();
                if !key.is_empty() {
                    props
                        .system_properties
                        .insert(key.to_string(), "true".to_string());
                }
            }
        }
        i += 1;
    }
    props
}

fn escape_groovy_single_quoted(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(ch),
        }
    }
    out
}

/// Original absolute path and resolved target of a probed dependency directory.
///
/// Persisting both allows cache freshness checks to detect when a symlinked dependency
/// directory (e.g. `vendor -> vendor-v1`) is retargeted (e.g. `vendor -> vendor-v2`)
/// even if both targets have identical or empty contents.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct DependencyDirTarget {
    pub path: PathBuf,
    pub resolved: PathBuf,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct GradleTaskProbeMetadata {
    pub test_classes_dirs: Vec<PathBuf>,
    pub classpath: Vec<PathBuf>,
    pub working_dir: Option<PathBuf>,
    pub jvm_args: Vec<String>,
    pub system_properties: BTreeMap<String, String>,
    pub environment: BTreeMap<String, String>,
    pub java_executable: Option<PathBuf>,
    /// Full Gradle path of the probed `Test` task (e.g. `:subproject-b:test`).
    #[serde(default)]
    pub task_path: Option<String>,
    /// Absolute directory of the project that owns the probed task.
    #[serde(default)]
    pub project_dir: Option<PathBuf>,
    /// Custom local dependency directory roots referenced by repositories (`flatDir`) or file
    /// collections (`fileTree(dir: ...)` / directory `files(...)`), including initially empty ones.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dependency_dirs: Vec<PathBuf>,
    /// Original absolute dependency directory paths paired with their resolved targets at probe time.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dependency_dir_targets: Vec<DependencyDirTarget>,
    /// True when persisted disk-cache metadata had secrets replaced by `[REDACTED...]` placeholders;
    /// callers needing live metadata must re-probe rather than serving redacted placeholders.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub has_redacted_values: bool,
}

fn finalize_parsed_probe_record(mut data: GradleTaskProbeMetadata) -> GradleTaskProbeMetadata {
    if data.dependency_dir_targets.is_empty() && !data.dependency_dirs.is_empty() {
        data.dependency_dir_targets = data
            .dependency_dirs
            .iter()
            .map(|p| DependencyDirTarget {
                path: p.clone(),
                resolved: crate::classpath_audit::resolve_dep_dir_target(p),
            })
            .collect();
    } else if data.dependency_dirs.is_empty() && !data.dependency_dir_targets.is_empty() {
        let mut seen = BTreeSet::new();
        for t in &data.dependency_dir_targets {
            if seen.insert(t.resolved.clone()) {
                data.dependency_dirs.push(t.resolved.clone());
            }
        }
    }
    data
}

/// Parse the first `Test` task record printed by the classpath probe init script.
pub fn parse_gradle_task_probe(output: &str) -> Result<GradleTaskProbeMetadata> {
    Ok(parse_gradle_task_probes(output)?.swap_remove(0))
}

/// Parse every `Test` task record printed by the classpath probe init script. A record starts at
/// each `REWIND_TEST_TASK_PATH=` line; output without such a line is a single record.
pub fn parse_gradle_task_probes(output: &str) -> Result<Vec<GradleTaskProbeMetadata>> {
    let mut records = Vec::new();
    let mut data = GradleTaskProbeMetadata::default();
    for line in output.lines() {
        let Some((key, value)) = line.trim_start().split_once('=') else {
            continue;
        };
        let paths = || {
            std::env::split_paths(value)
                .filter(|p| !p.as_os_str().is_empty())
                .collect()
        };
        match key {
            "REWIND_TEST_TASK_PATH" => {
                let prev = std::mem::take(&mut data);
                if !prev.classpath.is_empty() || prev.task_path.is_some() {
                    records.push(finalize_parsed_probe_record(prev));
                }
                data.task_path = Some(value.to_owned()).filter(|v| !v.is_empty());
            }
            "REWIND_TEST_PROJECT_DIR" if !value.is_empty() => data.project_dir = Some(value.into()),
            "REWIND_TEST_CLASSES_DIRS" => data.test_classes_dirs = paths(),
            "REWIND_TEST_CLASSPATH" => data.classpath = paths(),
            "REWIND_TEST_WORKING_DIR" if !value.is_empty() => data.working_dir = Some(value.into()),
            "REWIND_TEST_JAVA_EXE" if !value.is_empty() => {
                data.java_executable = Some(value.into())
            }
            "REWIND_TEST_JVM_ARGS_JSON" => data.jvm_args = serde_json::from_str(value)?,
            "REWIND_TEST_SYSPROPS_JSON" => data.system_properties = serde_json::from_str(value)?,
            "REWIND_TEST_ENV_JSON" => data.environment = serde_json::from_str(value)?,
            "REWIND_TEST_DEP_DIRS_JSON" => {
                let parsed: Vec<PathBuf> = serde_json::from_str(value)?;
                data.dependency_dirs = parsed
                    .into_iter()
                    .filter(|p| !p.as_os_str().is_empty())
                    .collect();
            }
            "REWIND_TEST_DEP_DIRS" => data.dependency_dirs = paths(),
            "REWIND_TEST_DEP_DIR_TARGETS_JSON" => {
                let parsed: Vec<DependencyDirTarget> = serde_json::from_str(value)?;
                data.dependency_dir_targets = parsed
                    .into_iter()
                    .filter(|t| !t.path.as_os_str().is_empty() && !t.resolved.as_os_str().is_empty())
                    .collect();
            }
            _ => {}
        }
    }
    records.push(finalize_parsed_probe_record(data));
    records.retain(|r| !r.classpath.is_empty());
    if records.is_empty() {
        bail!("Gradle returned no Test classpath");
    }
    Ok(records)
}

/// The `Test` task chosen among several probe records, plus a one-line note when the choice was
/// ambiguous or a fallback.
#[derive(Clone, Debug)]
pub struct GradleProbeSelection {
    pub probe: GradleTaskProbeMetadata,
    pub warning: Option<String>,
}

/// Derive the test class from a CLI target: first whitespace-separated target, without the
/// `#method` part or a JUnit-style `(...)` suffix.
pub fn gradle_target_class(target: &str) -> Option<String> {
    let first = target.split_whitespace().next()?;
    let cls = first.split('#').next().unwrap_or(first);
    let cls = cls.split('(').next().unwrap_or(cls).trim();
    (!cls.is_empty()).then(|| cls.to_owned())
}

/// Candidate `.class` paths (relative) for a binary or canonical class name: `a.b.Outer.Inner`
/// maps to `a/b/Outer/Inner.class`, then `a/b/Outer$Inner.class`, and so on.
fn class_file_candidates(class: &str) -> Vec<PathBuf> {
    let comps: Vec<&str> = class.split('.').filter(|c| !c.is_empty()).collect();
    if comps.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for split in (1..comps.len()).rev() {
        let mut p: PathBuf = comps[..split].iter().collect();
        p.push(format!("{}.class", comps[split..].join("$")));
        out.push(p);
    }
    if comps.len() == 1 {
        out.push(PathBuf::from(format!("{}.class", comps[0])));
    }
    out
}

/// Find a source file for `class` under `<project_dir>/src/<sourceSet>/<lang>/`; returns the
/// source set name and the file.
fn find_class_source(project_dir: &Path, class: &str) -> Option<(String, PathBuf)> {
    let outer = class.split('$').next().unwrap_or(class);
    let comps: Vec<&str> = outer.split('.').filter(|c| !c.is_empty()).collect();
    let mut rels = Vec::new();
    for len in (1..=comps.len()).rev() {
        if len < 2 && comps.len() > 1 {
            break;
        }
        rels.push(comps[..len].iter().collect::<PathBuf>());
    }
    let mut source_sets: Vec<_> = fs::read_dir(project_dir.join("src"))
        .ok()?
        .filter_map(|e| e.ok())
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    source_sets.sort();
    for rel in &rels {
        for ss in &source_sets {
            for (lang, ext) in [
                ("java", "java"),
                ("kotlin", "kt"),
                ("groovy", "groovy"),
                ("scala", "scala"),
            ] {
                let mut file = project_dir.join("src").join(ss).join(lang).join(rel);
                file.set_extension(ext);
                if file.is_file() {
                    return Some((ss.clone(), file));
                }
            }
        }
    }
    None
}

/// Pick the probed `Test` task that owns `target_class` (see `gradle_target_class`).
///
/// One probe wins outright. Otherwise the probe whose `testClassesDirs` contain the class file
/// wins (first in probe order when several do, with a warning). When the class is compiled
/// nowhere but its source exists in exactly one project, this fails with the `testClasses`
/// command to run. Else the root project's task (or the first) is used, with a warning.
pub fn select_gradle_task_probe(
    mut probes: Vec<GradleTaskProbeMetadata>,
    root: &Path,
    target_class: Option<&str>,
) -> Result<GradleProbeSelection> {
    if probes.is_empty() {
        bail!("Gradle returned no Test task");
    }
    if probes.len() == 1 {
        return Ok(GradleProbeSelection {
            probe: probes.swap_remove(0),
            warning: None,
        });
    }
    let path_of = |p: &GradleTaskProbeMetadata| p.task_path.clone().unwrap_or_else(|| "?".into());
    let candidates = probes.iter().map(path_of).collect::<Vec<_>>().join(", ");
    let class = target_class.map(str::trim).filter(|c| !c.is_empty());
    if let Some(class) = class {
        let files = class_file_candidates(class);
        let hits: Vec<usize> = (0..probes.len())
            .filter(|&i| {
                probes[i]
                    .test_classes_dirs
                    .iter()
                    .any(|d| files.iter().any(|f| d.join(f).is_file()))
            })
            .collect();
        if let Some(&first) = hits.first() {
            let warning = (hits.len() > 1).then(|| {
                let tasks: Vec<_> = hits.iter().map(|&i| path_of(&probes[i])).collect();
                format!(
                    "test class {class} is compiled in several Gradle Test tasks ({}); using {}. Pass --gradle-task <path> to choose another.",
                    tasks.join(", "),
                    tasks[0]
                )
            });
            return Ok(GradleProbeSelection {
                probe: probes.swap_remove(first),
                warning,
            });
        }
        let sources: Vec<(usize, String, PathBuf)> = (0..probes.len())
            .filter_map(|i| {
                let dir = probes[i].project_dir.as_deref()?;
                let (ss, file) = find_class_source(dir, class)?;
                Some((i, ss, file))
            })
            .collect();
        if let [(i, ss, file)] = sources.as_slice() {
            let probe = &probes[*i];
            let task_path = path_of(probe);
            let project_path = task_path.rsplit_once(':').map_or("", |(p, _)| p);
            let classes_task = match ss.as_str() {
                "main" => "classes".to_owned(),
                "test" => "testClasses".to_owned(),
                other => format!("{other}Classes"),
            };
            let expected = probe
                .test_classes_dirs
                .iter()
                .find(|d| d.components().any(|c| c.as_os_str() == ss.as_str()))
                .or(probe.test_classes_dirs.first())
                .map_or_else(|| "<testClassesDirs>".into(), |d| d.display().to_string());
            bail!(
                "test class {class} is not compiled (source: {}, expected under {expected}). Run `./gradlew {project_path}:{classes_task}` first (task {task_path}), then retry.",
                file.display()
            );
        }
    }
    let canon = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let root = canon(root);
    let idx = probes
        .iter()
        .position(|p| p.project_dir.as_deref().is_some_and(|d| canon(d) == root))
        .unwrap_or(0);
    let chosen = path_of(&probes[idx]);
    let what = class.map_or_else(
        || "no target class given".to_owned(),
        |c| format!("could not locate test class {c} in any Gradle Test task"),
    );
    Ok(GradleProbeSelection {
        probe: probes.swap_remove(idx),
        warning: Some(format!(
            "{what} (candidates: {candidates}); using {chosen}. Pass --gradle-task <path> to choose another."
        )),
    })
}

/// Probe a single `Test` task; with several matches, the root project's task (or the first).
pub fn probe_gradle_task(
    root: &Path,
    task: &GradleTestTaskInfo,
    props: &GradleForwardedProperties,
) -> Result<GradleTaskProbeMetadata> {
    let probes = probe_gradle_tasks(root, task, props)?;
    Ok(select_gradle_task_probe(probes, root, None)?.probe)
}

/// How the classpath probe launches Gradle. Part of the probe cache key.
#[derive(Clone, Debug, Default, Serialize)]
pub struct GradleProbeEnv {
    /// JDK the wrapper runs under (`JAVA_HOME`), e.g. from `--jdk-vendor/--jdk-version`.
    pub java_home: Option<PathBuf>,
    /// Ignore a cached probe (`rewind check --no-cache`); the fresh result is still cached.
    #[serde(skip)]
    pub no_cache: bool,
}

/// One line saying why a Gradle invocation failed: the text under `* What went wrong:`, else the
/// first non-empty stderr line.
pub fn gradle_failure_summary(stderr: &str) -> Option<String> {
    let mut lines = stderr.lines().map(str::trim);
    let what = lines
        .by_ref()
        .skip_while(|l| *l != "* What went wrong:")
        .nth(1)
        .filter(|l| !l.is_empty());
    what.or_else(|| stderr.lines().map(str::trim).find(|l| !l.is_empty()))
        .map(str::to_owned)
}

/// Probe every `Test` task matching `task` (one record per project for a bare task name).
pub fn probe_gradle_tasks(
    root: &Path,
    task: &GradleTestTaskInfo,
    props: &GradleForwardedProperties,
) -> Result<Vec<GradleTaskProbeMetadata>> {
    probe_gradle_tasks_with(root, task, props, &GradleProbeEnv::default())
}

/// Cache key of a classpath probe: task, forwarded properties, init script, probe environment,
/// the JDK the wrapper will run on, and the size+mtime+SHA-256 of every build input Gradle reads at
/// configuration time: `settings.gradle*`, `build.gradle*`, `gradle.properties`,
/// `gradle.lockfile`, `gradle/dependency-locks/*.lockfile`, `gradle/libs.versions.toml`, local
/// `libs/*.jar` / `lib/*.jar` dependency membership, the wrapper script and
/// `gradle/wrapper/gradle-wrapper.properties`, and every file under `buildSrc/` and `build-logic/`
/// (their `src` included, even subdirectories named `build` or `target`; actual project output
/// roots `build`/`target`, `.gradle`, etc. skipped). Other included builds are not fingerprinted.
fn gradle_probe_cache_key(
    root: &Path,
    wrapper: &Path,
    task: &GradleTestTaskInfo,
    props: &GradleForwardedProperties,
    script: &str,
    env: &GradleProbeEnv,
) -> Result<String> {
    let build_logic_root = |p: &Path| -> Option<PathBuf> {
        let rel = p.strip_prefix(root).ok()?;
        let first = rel.components().next()?.as_os_str().to_str()?;
        if matches!(first, "buildSrc" | "build-logic") {
            Some(root.join(first))
        } else {
            None
        }
    };
    let build_logic = |p: &Path| build_logic_root(p).is_some();
    let mut files = BTreeMap::new();
    for entry in walkdir::WalkDir::new(root).into_iter().filter_entry(|e| {
        e.depth() == 0
            || match e.file_name().to_str() {
                Some(".git" | ".gradle" | ".rewind" | ".rewind-rt" | ".rewind-gradle-home" | "node_modules") => {
                    false
                }
                Some("build" | "target") => {
                    if let Some(lr) = build_logic_root(e.path()) {
                        !is_build_logic_output_root(&lr, e.path())
                    } else {
                        false
                    }
                }
                Some("src") => build_logic(e.path()),
                _ => true,
            }
    }) {
        let entry = entry?;
        let is_file = entry.file_type().is_file()
            || (entry.file_type().is_symlink()
                && fs::metadata(entry.path()).is_ok_and(|m| m.is_file()));
        if !is_file {
            continue;
        }
        let name = entry.file_name().to_string_lossy();
        if name.starts_with("settings.gradle")
            || name.starts_with("build.gradle")
            || name == "gradle.properties"
            || entry.path().ends_with("gradle/libs.versions.toml")
            || entry.path().ends_with("gradle/wrapper/gradle-wrapper.properties")
            || is_gradle_lockfile_path(entry.path())
            || is_common_local_libs_jar(root, entry.path())
            || entry.path() == wrapper
            || build_logic(entry.path())
        {
            let meta = fs::metadata(entry.path())?;
            let digest = crate::hash::sha256_hex(&fs::read(entry.path())?);
            files.insert(
                entry.path().to_owned(),
                (meta.len(), meta.modified()?, digest),
            );
        }
    }
    // The wrapper runs on JAVA_HOME, else on the first `java` on PATH.
    let probe_java = env
        .java_home
        .clone()
        .or_else(|| std::env::var_os("JAVA_HOME").map(PathBuf::from))
        .or_else(|| {
            std::env::var_os("PATH").and_then(|path| {
                std::env::split_paths(&path)
                    .map(|d| d.join("java"))
                    .find(|j| j.is_file())
                    .map(|j| j.canonicalize().unwrap_or(j))
            })
        });
    Ok(crate::hash::sha256_hex(&serde_json::to_vec(&(
        &task.task_path,
        props,
        files,
        script,
        env,
        probe_java,
    ))?))
}

fn contains_redacted_marker(s: &str) -> bool {
    s.contains("[REDACTED]") || s.contains("[REDACTED:")
}

fn probe_contains_redacted_values(probe: &GradleTaskProbeMetadata) -> bool {
    probe.has_redacted_values
        || probe.jvm_args.iter().any(|s| contains_redacted_marker(s))
        || probe
            .system_properties
            .values()
            .any(|s| contains_redacted_marker(s))
        || probe.environment.values().any(|s| contains_redacted_marker(s))
}

/// A cached probe is reused only while every jar it lists still exists (a vanished jar, e.g. a
/// pruned `~/.gradle/caches` entry or a deleted local artifact, forces a re-probe) and none of its
/// persisted records contain redacted secret placeholders. Class and resource directories are not
/// checked: they are legitimately absent before compilation or after `clean`, and re-probing would
/// print the same paths.
fn cached_gradle_probes_valid(data: &[GradleTaskProbeMetadata]) -> bool {
    !data.is_empty()
        && data.iter().all(|d| {
            !probe_contains_redacted_values(d)
                && !d.classpath.is_empty()
                && d.classpath
                    .iter()
                    .all(|p| !crate::classpath_audit::is_classpath_archive_path(p) || p.is_file())
        })
}

/// Redact secrets from probed `Test` task metadata before persisting it to the disk cache.
pub(crate) fn scrub_gradle_task_probes_for_cache(
    data: &[GradleTaskProbeMetadata],
    scrubber: &crate::bazel_wrap::SecretScrubber,
) -> Vec<GradleTaskProbeMetadata> {
    let scrub_map = |entries: &BTreeMap<String, String>| -> (BTreeMap<String, String>, bool) {
        let mut any_redacted = false;
        let map = entries
            .iter()
            .map(|(k, v)| {
                let scrubbed = if crate::bazel_wrap::is_sensitive_name(k) {
                    any_redacted = true;
                    crate::bazel_wrap::REDACTED.to_string()
                } else {
                    let s = scrubber.scrub(v);
                    if s != *v || contains_redacted_marker(&s) {
                        any_redacted = true;
                    }
                    s
                };
                (k.clone(), scrubbed)
            })
            .collect();
        (map, any_redacted)
    };

    data.iter()
        .map(|probe| {
            let mut scrubbed = probe.clone();
            scrubbed.jvm_args = scrubber.scrub_argv(&probe.jvm_args);
            let (sys_props, sys_redacted) = scrub_map(&probe.system_properties);
            let (env_map, env_redacted) = scrub_map(&probe.environment);
            let args_redacted = scrubbed.jvm_args != probe.jvm_args
                || scrubbed
                    .jvm_args
                    .iter()
                    .any(|s| contains_redacted_marker(s));
            scrubbed.system_properties = sys_props;
            scrubbed.environment = env_map;
            scrubbed.has_redacted_values =
                probe.has_redacted_values || args_redacted || sys_redacted || env_redacted;
            scrubbed
        })
        .collect()
}

/// [`probe_gradle_tasks`] with Gradle launched under `env`.
/// Cache only task-specific environment overrides, never the inherited process environment.
pub fn probe_gradle_tasks_with(
    root: &Path,
    task: &GradleTestTaskInfo,
    props: &GradleForwardedProperties,
    env: &GradleProbeEnv,
) -> Result<Vec<GradleTaskProbeMetadata>> {
    use std::io::Write;
    let root = root.canonicalize()?;
    let wrapper = resolve_gradlew(&root)?;
    let script = build_gradle_classpath_probe_init_script(task, props);
    let key = gradle_probe_cache_key(&root, &wrapper, task, props, &script, env)?;
    let cache = root.join(".rewind-rt/cache/classpath");
    let dest = cache.join(format!("{key}.json"));
    if let Some(bytes) = fs::read(&dest).ok().filter(|_| !env.no_cache) {
        if let Some(data) = serde_json::from_slice::<Vec<GradleTaskProbeMetadata>>(&bytes)
            .ok()
            .filter(|data| cached_gradle_probes_valid(data))
        {
            let project_dirs: Vec<&Path> = data
                .iter()
                .map(|p| p.project_dir.as_deref().unwrap_or(&root))
                .collect();
            if crate::classpath_audit::cached_gradle_probe_inventory_is_fresh(
                &root,
                &dest,
                &bytes,
                &project_dirs,
            ) {
                return Ok(data);
            }
        }
    }
    fs::create_dir_all(&cache)?;
    let id = CLONE_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = cache.join(format!("{key}.{}.{id}.gradle", std::process::id()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let result = (|| -> Result<_> {
        options.open(&tmp)?.write_all(script.as_bytes())?;
        let cli_props = props.to_gradle_cli_args();
        let mut cmd = Command::new(wrapper);
        if let Some(home) = &env.java_home {
            cmd.env("JAVA_HOME", home);
        }
        cmd.current_dir(&root)
            .args(["--quiet", "--console=plain", "--no-configuration-cache"]);
        if !cli_props
            .iter()
            .any(|a| a.starts_with("-Dorg.gradle.unsafe.isolated-projects="))
        {
            cmd.arg("-Dorg.gradle.unsafe.isolated-projects=false");
        }
        let output = cmd
            .arg("--init-script")
            .arg(&tmp)
            .args(cli_props)
            .arg("help")
            .output()?;
        if !output.status.success() {
            match gradle_failure_summary(&String::from_utf8_lossy(&output.stderr)) {
                Some(why) => bail!("Gradle probe exited with {}: {why}", output.status),
                None => bail!("Gradle probe exited with {}", output.status),
            }
        }
        let data = parse_gradle_task_probes(&String::from_utf8(output.stdout)?)?;
        let scrubber = crate::bazel_wrap::SecretScrubber::from_ambient_env();
        let scrubbed = scrub_gradle_task_probes_for_cache(&data, &scrubber);
        let encoded = serde_json::to_vec(&scrubbed)?;
        fs::write(&tmp, &encoded)?;
        fs::rename(&tmp, &dest)?;
        let project_dirs: Vec<&Path> = scrubbed
            .iter()
            .map(|p| p.project_dir.as_deref().unwrap_or(&root))
            .collect();
        crate::classpath_audit::persist_cached_gradle_probe_inventory(
            &root,
            &dest,
            &encoded,
            &project_dirs,
        )?;
        Ok(data)
    })();
    let _ = fs::remove_file(tmp);
    result
}

/// Generate a Gradle init script that configures the target `Test` task (`task`), forwards
/// `forwarded.to_test_jvm_args()` into its `systemProperties` / `jvmArgs`, and prints the
/// task's resolved `testClassesDirs` and `classpath`.
pub fn build_gradle_classpath_probe_init_script(
    task: &GradleTestTaskInfo,
    forwarded: &GradleForwardedProperties,
) -> String {
    let matcher = if task.task_path.contains(':') {
        let normalized_path = if task.task_path.starts_with(':') {
            task.task_path.clone()
        } else {
            format!(":{}", task.task_path)
        };
        format!(
            "t.path == '{}'",
            escape_groovy_single_quoted(&normalized_path)
        )
    } else {
        format!(
            "t.name == '{}'",
            escape_groovy_single_quoted(&task.task_name)
        )
    };

    let mut prop_lines = String::new();
    for jvm_arg in forwarded.to_test_jvm_args() {
        if let Some(rest) = jvm_arg.strip_prefix("-D") {
            if let Some((k, v)) = rest.split_once('=') {
                let esc_k = escape_groovy_single_quoted(k);
                let esc_v = escape_groovy_single_quoted(v);
                let esc_arg = escape_groovy_single_quoted(&jvm_arg);
                prop_lines.push_str(&format!(
                    "            t.systemProperties['{esc_k}'] = '{esc_v}'\n"
                ));
                prop_lines.push_str(&format!("            t.jvmArgs('{esc_arg}')\n"));
            }
        }
    }

    format!(
        "def globalFlatDirs = new LinkedHashSet<File>()\n\
         gradle.settingsEvaluated {{ settings ->\n\
         \x20   try {{\n\
         \x20       settings.dependencyResolutionManagement?.repositories?.each {{ repo ->\n\
         \x20           if (repo instanceof org.gradle.api.artifacts.repositories.FlatDirectoryArtifactRepository) {{\n\
         \x20               globalFlatDirs.addAll(repo.dirs)\n\
         \x20           }}\n\
         \x20       }}\n\
         \x20   }} catch (Throwable ignored) {{}}\n\
         }}\n\
         gradle.projectsEvaluated {{\n\
         \x20   gradle.rootProject.allprojects {{ proj ->\n\
         \x20       proj.tasks.withType(org.gradle.api.tasks.testing.Test).matching {{ t ->\n\
         \x20           {matcher}\n\
         \x20       }}.all {{ t ->\n\
         {prop_lines}\
         \x20           def depDirs = new LinkedHashSet<String>()\n\
         \x20           def depDirTargets = new java.util.LinkedHashMap<String, String>()\n\
         \x20           def rootCanonPath = null\n\
         \x20           def projCanonPath = null\n\
         \x20           try {{ rootCanonPath = proj.rootDir.canonicalPath }} catch (Throwable ignored) {{}}\n\
         \x20           try {{ projCanonPath = proj.projectDir.canonicalPath }} catch (Throwable ignored) {{}}\n\
         \x20           def buildDirCanon = null\n\
         \x20           try {{ buildDirCanon = proj.layout.buildDirectory.asFile.getOrNull()?.canonicalPath }} catch (Throwable ignored) {{}}\n\
         \x20           if (buildDirCanon == null) {{\n\
         \x20               try {{ buildDirCanon = proj.buildDir?.canonicalPath }} catch (Throwable ignored) {{}}\n\
         \x20           }}\n\
         \x20           def excludedRoots = new LinkedHashSet<String>()\n\
         \x20           try {{\n\
         \x20               t.testClassesDirs.files.each {{ f ->\n\
         \x20                   try {{ excludedRoots.add(f.canonicalPath) }} catch (Throwable ignored) {{}}\n\
         \x20               }}\n\
         \x20           }} catch (Throwable ignored) {{}}\n\
         \x20           if (buildDirCanon != null) {{ excludedRoots.add(buildDirCanon) }}\n\
         \x20           def isUnder = {{ String child, String base ->\n\
         \x20               base != null && (child == base || child.startsWith(base + File.separator))\n\
         \x20           }}\n\
         \x20           def hasExcludedRelSegment = {{ String canon, String base ->\n\
         \x20               if (base == null || !canon.startsWith(base + File.separator)) return false\n\
         \x20               def rel = canon.substring(base.length() + 1)\n\
         \x20               return rel.split(/[\\\\\\/]/).any {{ seg ->\n\
         \x20                   seg in ['build', 'target', 'src', '.git', '.gradle', '.rewind', '.rewind-rt', '.rewind-gradle-home', 'node_modules']\n\
         \x20               }}\n\
         \x20           }}\n\
         \x20           def addDepDir = {{ File f ->\n\
         \x20               if (f == null) return\n\
         \x20               try {{\n\
         \x20                   def rawPath = f.toPath().toAbsolutePath().normalize().toString()\n\
         \x20                   def canon = f.canonicalPath\n\
         \x20                   if (excludedRoots.any {{ ex -> isUnder(canon, ex) }}) return\n\
         \x20                   if (hasExcludedRelSegment(canon, rootCanonPath) || hasExcludedRelSegment(canon, projCanonPath)) return\n\
         \x20                   if (canon == rootCanonPath || canon == projCanonPath) return\n\
         \x20                   depDirs.add(canon)\n\
         \x20                   if (rawPath) {{ depDirTargets.put(rawPath, canon) }}\n\
         \x20               }} catch (Throwable ignored) {{}}\n\
         \x20           }}\n\
         \x20           globalFlatDirs.each {{ d -> addDepDir(d) }}\n\
         \x20           try {{\n\
         \x20               proj.repositories.each {{ repo ->\n\
         \x20                   if (repo instanceof org.gradle.api.artifacts.repositories.FlatDirectoryArtifactRepository) {{\n\
         \x20                       repo.dirs.each {{ d -> addDepDir(d) }}\n\
         \x20                   }}\n\
         \x20               }}\n\
         \x20           }} catch (Throwable ignored) {{}}\n\
         \x20           def structureVisitor = null\n\
         \x20           try {{\n\
         \x20               def visitorCls = Class.forName('org.gradle.api.internal.file.FileCollectionStructureVisitor')\n\
         \x20               structureVisitor = java.lang.reflect.Proxy.newProxyInstance(\n\
         \x20                   visitorCls.classLoader,\n\
         \x20                   [visitorCls] as Class[],\n\
         \x20                   {{ proxy, method, mArgs ->\n\
         \x20                       if (method.name == 'prepareForVisit') {{\n\
         \x20                           def ec = method.returnType.enumConstants\n\
         \x20                           return ec?.find {{ it.name() == 'Continue' }} ?: ec?.find {{ true }}\n\
         \x20                       }}\n\
         \x20                       if (method.name == 'visitFileTree' && mArgs != null && mArgs.length >= 1 && mArgs[0] instanceof File) {{\n\
         \x20                           addDepDir((File) mArgs[0])\n\
         \x20                       }} else if (method.name == 'visitFileTreeBackedByFile' && mArgs != null && mArgs.length >= 1 && mArgs[0] instanceof File && ((File) mArgs[0]).isDirectory()) {{\n\
         \x20                           addDepDir((File) mArgs[0])\n\
         \x20                       }} else if (method.name == 'visitCollection' && mArgs != null && mArgs.length >= 2 && mArgs[1] instanceof Iterable) {{\n\
         \x20                           mArgs[1].each {{ item ->\n\
         \x20                               if (item instanceof File && item.isDirectory()) {{ addDepDir((File) item) }}\n\
         \x20                           }}\n\
         \x20                       }}\n\
         \x20                       if (method.returnType == Boolean.TYPE || method.returnType == Boolean) return true\n\
         \x20                       return null\n\
         \x20                   }} as java.lang.reflect.InvocationHandler\n\
         \x20               )\n\
         \x20           }} catch (Throwable ignored) {{}}\n\
         \x20           def seenNodes = Collections.newSetFromMap(new IdentityHashMap())\n\
         \x20           def inspectNode\n\
         \x20           inspectNode = {{ node ->\n\
         \x20               if (node == null || !seenNodes.add(node)) return\n\
         \x20               try {{\n\
         \x20                   if (node instanceof org.gradle.api.file.DirectoryTree) {{\n\
         \x20                       addDepDir(node.dir)\n\
         \x20                       return\n\
         \x20                   }}\n\
         \x20                   if (node instanceof File) {{\n\
         \x20                       if (node.isDirectory()) {{ addDepDir(node) }}\n\
         \x20                       return\n\
         \x20                   }}\n\
         \x20                   if (node instanceof org.gradle.api.file.ConfigurableFileCollection) {{\n\
         \x20                       try {{ node.from.each {{ item -> inspectNode(item) }} }} catch (Throwable ignored) {{}}\n\
         \x20                   }}\n\
         \x20                   if (node instanceof Iterable && !(node instanceof org.gradle.api.artifacts.Configuration)) {{\n\
         \x20                       try {{ node.each {{ item -> inspectNode(item) }} }} catch (Throwable ignored) {{}}\n\
         \x20                   }}\n\
         \x20               }} catch (Throwable ignored) {{}}\n\
         \x20           }}\n\
         \x20           def inspectCollection = {{ fc ->\n\
         \x20               if (fc == null) return\n\
         \x20               inspectNode(fc)\n\
         \x20               if (structureVisitor != null) {{\n\
         \x20                   try {{ fc.visitStructure(structureVisitor) }} catch (Throwable ignored) {{}}\n\
         \x20               }}\n\
         \x20           }}\n\
         \x20           try {{\n\
         \x20               proj.configurations.each {{ cfg ->\n\
         \x20                   cfg.allDependencies.withType(org.gradle.api.artifacts.FileCollectionDependency).each {{ dep ->\n\
         \x20                       inspectCollection(dep.files)\n\
         \x20                   }}\n\
         \x20               }}\n\
         \x20           }} catch (Throwable ignored) {{}}\n\
         \x20           inspectCollection(t.classpath)\n\
         \x20           println(\"REWIND_TEST_TASK_PATH=\" + t.path)\n\
         \x20           println(\"REWIND_TEST_PROJECT_DIR=\" + proj.projectDir.absolutePath)\n\
         \x20           println(\"REWIND_TEST_WORKING_DIR=\" + t.workingDir.absolutePath)\n\
         \x20           println(\"REWIND_TEST_JVM_ARGS_JSON=\" + groovy.json.JsonOutput.toJson(t.allJvmArgs))\n\
         \x20           println(\"REWIND_TEST_SYSPROPS_JSON=\" + groovy.json.JsonOutput.toJson(t.systemProperties.collectEntries {{ k,v -> [(k):String.valueOf(v)] }}))\n\
         \x20           println(\"REWIND_TEST_ENV_JSON=\" + groovy.json.JsonOutput.toJson(t.environment.findAll {{ k,v -> System.getenv(k) != String.valueOf(v) }}.collectEntries {{ k,v -> [(k):String.valueOf(v)] }}))\n\
         \x20           println(\"REWIND_TEST_JAVA_EXE=\" + (t.javaLauncher.getOrNull()?.executablePath?.asFile?.absolutePath ?: t.executable ?: ''))\n\
         \x20           println(\"REWIND_TEST_CLASSES_DIRS=\" + t.testClassesDirs.files.collect {{ it.absolutePath }}.join(File.pathSeparator))\n\
         \x20           println(\"REWIND_TEST_CLASSPATH=\" + t.classpath.files.collect {{ it.absolutePath }}.join(File.pathSeparator))\n\
         \x20           println(\"REWIND_TEST_DEP_DIRS_JSON=\" + groovy.json.JsonOutput.toJson(depDirs.toList()))\n\
         \x20           println(\"REWIND_TEST_DEP_DIR_TARGETS_JSON=\" + groovy.json.JsonOutput.toJson(depDirTargets.collect {{ k, v -> [path: k, resolved: v] }}))\n\
         \x20       }}\n\
         \x20   }}\n\
         }}\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn order(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parses_task_order_report_lines() {
        let txt = "# rewind task order seed=3\n\n:sub-a:compileJava\tSUCCESS\n:sub-b:test\tFAILED\n:check\n";
        assert_eq!(
            parse_task_order_text(txt),
            vec![":sub-a:compileJava", ":sub-b:test", ":check"]
        );
    }

    #[test]
    fn detects_conflicting_task_pair_when_a_before_b_passes_and_b_before_a_fails() {
        // Suppose :prep, :gen (A), :use (B), :pkg.
        // Passing seeds always have :gen before :use; unrelated :prep/:pkg vary in both groups.
        let p1 = order(&[":prep", ":gen", ":pkg", ":use"]);
        let p2 = order(&[":gen", ":prep", ":use", ":pkg"]);
        let p3 = order(&[":pkg", ":gen", ":prep", ":use"]);

        let f1 = order(&[":prep", ":use", ":pkg", ":gen"]);
        let f2 = order(&[":use", ":prep", ":gen", ":pkg"]);
        let f3 = order(&[":pkg", ":use", ":prep", ":gen"]);

        let outcomes = vec![
            SeedBuildOutcome {
                seed: 0,
                exit_code: 0,
                duration_ms: 100,
                task_order: p1,
                error_excerpt: String::new(),
                output_hashes: BTreeMap::new(),
            },
            SeedBuildOutcome {
                seed: 1,
                exit_code: 1,
                duration_ms: 90,
                task_order: f1,
                error_excerpt: "missing generated file".to_string(),
                output_hashes: BTreeMap::new(),
            },
            SeedBuildOutcome {
                seed: 2,
                exit_code: 0,
                duration_ms: 105,
                task_order: p2,
                error_excerpt: String::new(),
                output_hashes: BTreeMap::new(),
            },
            SeedBuildOutcome {
                seed: 3,
                exit_code: 1,
                duration_ms: 88,
                task_order: f2,
                error_excerpt: "missing generated file".to_string(),
                output_hashes: BTreeMap::new(),
            },
            SeedBuildOutcome {
                seed: 4,
                exit_code: 0,
                duration_ms: 102,
                task_order: p3,
                error_excerpt: String::new(),
                output_hashes: BTreeMap::new(),
            },
            SeedBuildOutcome {
                seed: 5,
                exit_code: 1,
                duration_ms: 91,
                task_order: f3,
                error_excerpt: "missing generated file".to_string(),
                output_hashes: BTreeMap::new(),
            },
        ];

        let report = summarize_gradle_outcomes(&outcomes, false);
        assert_eq!(report.total_seeds, 6);
        assert_eq!(report.passed, 3);
        assert_eq!(report.failed, 3);
        assert_eq!(report.first_failure.as_ref().unwrap().seed, 1);
        assert_eq!(report.first_passing.as_ref().unwrap().seed, 0);

        assert_eq!(
            report.conflicting_task_pairs,
            vec![ConflictingTaskPair {
                earlier_in_pass: ":gen".to_string(),
                later_in_pass: ":use".to_string(),
                pass_count: 3,
                fail_count: 3,
                ..Default::default()
            }]
        );
        assert!(report.diagnosis.contains(":gen -> :use"));
        assert!(report.diagnosis.contains("mustRunAfter"));
    }

    #[test]
    fn detects_conflicting_task_pair_from_nondeterministic_output_hashes() {
        let mut h_good = BTreeMap::new();
        h_good.insert("build/out.txt".to_string(), "sha256:aaaa".to_string());
        let mut h_bad = BTreeMap::new();
        h_bad.insert("build/out.txt".to_string(), "sha256:bbbb".to_string());

        let outcomes = vec![
            SeedBuildOutcome {
                seed: 0,
                exit_code: 0,
                duration_ms: 50,
                task_order: order(&[":writeA", ":writeB"]),
                error_excerpt: String::new(),
                output_hashes: h_good.clone(),
            },
            SeedBuildOutcome {
                seed: 1,
                exit_code: 0,
                duration_ms: 50,
                task_order: order(&[":writeA", ":writeB"]),
                error_excerpt: String::new(),
                output_hashes: h_good,
            },
            SeedBuildOutcome {
                seed: 2,
                exit_code: 0,
                duration_ms: 50,
                task_order: order(&[":writeB", ":writeA"]),
                error_excerpt: String::new(),
                output_hashes: h_bad,
            },
        ];

        let report = summarize_gradle_outcomes(&outcomes, true);
        assert_eq!(report.passed, 3);
        assert_eq!(report.failed, 0);
        assert_eq!(report.output_variants, 2);
        assert_eq!(
            report.conflicting_task_pairs,
            vec![ConflictingTaskPair {
                earlier_in_pass: ":writeA".to_string(),
                later_in_pass: ":writeB".to_string(),
                pass_count: 2,
                fail_count: 1,
                ..Default::default()
            }]
        );
        assert!(report.diagnosis.contains("Nondeterministic build outputs"));
    }

    #[test]
    fn detects_conflicting_task_pair_when_failing_build_aborts_before_producer() {
        let p1 = order(&[
            ":resetSharedHandoff",
            ":subproject-a:produceSharedArtifact",
            ":subproject-b:consumeSharedArtifact",
        ]);
        let f1 = order(&[
            ":resetSharedHandoff",
            ":subproject-b:consumeSharedArtifact",
        ]);

        let outcomes = vec![
            SeedBuildOutcome {
                seed: 0,
                exit_code: 0,
                duration_ms: 100,
                task_order: p1,
                error_excerpt: String::new(),
                output_hashes: BTreeMap::new(),
            },
            SeedBuildOutcome {
                seed: 2,
                exit_code: 1,
                duration_ms: 90,
                task_order: f1,
                error_excerpt: "missing shared artifact".to_string(),
                output_hashes: BTreeMap::new(),
            },
        ];

        let report = summarize_gradle_outcomes(&outcomes, false);
        assert_eq!(
            report.conflicting_task_pairs,
            vec![ConflictingTaskPair {
                earlier_in_pass: ":subproject-a:produceSharedArtifact".to_string(),
                later_in_pass: ":subproject-b:consumeSharedArtifact".to_string(),
                pass_count: 1,
                fail_count: 1,
                ..Default::default()
            }]
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_gradle_check_build_executes_gradlew_and_hashes_outputs() {
        use std::os::unix::fs::PermissionsExt;
        use tempfile::tempdir;

        let dir = tempdir().unwrap();
        let proj = dir.path();
        let gradlew = proj.join("gradlew");

        let script = r#"#!/bin/sh
seed=0
for arg in "$@"; do
  case "$arg" in
    -Prewind.taskOrderSeed=*)
      seed="${arg#-Prewind.taskOrderSeed=}"
      ;;
  esac
done

mkdir -p build/reports/rewind build/out
rem=$((seed % 2))
if [ "$rem" -eq 0 ]; then
  cat > build/reports/rewind/task-order.txt <<EOF
# rewind task order seed=$seed
:genData	SUCCESS
:compile	SUCCESS
EOF
  printf "ok-%s" "$seed" > build/out/artifact.txt
  exit 0
else
  cat > build/reports/rewind/task-order.txt <<EOF
# rewind task order seed=$seed
:compile	FAILED
:genData	SUCCESS
EOF
  printf "bad-%s" "$seed" > build/out/artifact.txt
  echo "Task :compile FAILED: missing generated data" >&2
  exit 1
fi
"#;
        fs::write(&gradlew, script).unwrap();
        let mut perms = fs::metadata(&gradlew).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&gradlew, perms).unwrap();

        let params = GradleCheckBuildParams {
            project_dir: proj.to_string_lossy().to_string(),
            tasks: vec!["check".to_string()],
            seeds: 4,
            base_seed: 10,
            gradle_args: vec!["--console=plain".to_string()],
            output_files: vec!["build/out/artifact.txt".to_string()],
            stop_on_conflict: None,
            pairwise: false,
            parallel_clones: false,
            jobs: None,
            ..Default::default()
        };

        let report = run_gradle_check_build(&params).unwrap();
        assert_eq!(report.total_seeds, 4);
        assert_eq!(report.passed, 2);
        assert_eq!(report.failed, 2);
        assert_eq!(report.output_variants, 4);
        assert_eq!(report.unique_task_orders, 2);
        assert_eq!(report.first_passing.as_ref().unwrap().seed, 10);
        let fail = report.first_failure.as_ref().unwrap();
        assert_eq!(fail.seed, 11);
        assert!(fail.error_excerpt.contains("missing generated data"));
        assert_eq!(
            report.conflicting_task_pairs,
            vec![ConflictingTaskPair {
                earlier_in_pass: ":genData".to_string(),
                later_in_pass: ":compile".to_string(),
                pass_count: 2,
                fail_count: 2,
                ..Default::default()
            }]
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_gradle_check_build_stops_early_on_conflict() {
        use std::os::unix::fs::PermissionsExt;
        use tempfile::tempdir;

        let dir = tempdir().unwrap();
        let proj = dir.path();
        let gradlew = proj.join("gradlew");

        // Pass/fail conflict on seed 0 vs seed 1
        let script = r#"#!/bin/sh
seed=0
for arg in "$@"; do
  case "$arg" in
    -Prewind.taskOrderSeed=*)
      seed="${arg#-Prewind.taskOrderSeed=}"
      ;;
  esac
done

mkdir -p build/reports/rewind
if [ $((seed % 2)) -eq 0 ]; then
  cat > build/reports/rewind/task-order.txt <<EOF
:genData	SUCCESS
:compile	SUCCESS
EOF
  exit 0
else
  cat > build/reports/rewind/task-order.txt <<EOF
:compile	FAILED
:genData	SUCCESS
EOF
  exit 1
fi
"#;
        fs::write(&gradlew, script).unwrap();
        let mut perms = fs::metadata(&gradlew).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&gradlew, perms).unwrap();

        let params = GradleCheckBuildParams {
            project_dir: proj.to_string_lossy().to_string(),
            tasks: vec!["check".to_string()],
            seeds: 10,
            base_seed: 0,
            gradle_args: Vec::new(),
            output_files: Vec::new(),
            stop_on_conflict: Some(true),
            pairwise: false,
            parallel_clones: false,
            jobs: None,
            ..Default::default()
        };

        let report = run_gradle_check_build(&params).unwrap();
        assert_eq!(report.total_seeds, 2);
        assert_eq!(report.passed, 1);
        assert_eq!(report.failed, 1);
        assert_eq!(report.unique_task_orders, 2);
        assert_eq!(
            report.conflicting_task_pairs,
            vec![ConflictingTaskPair {
                earlier_in_pass: ":genData".to_string(),
                later_in_pass: ":compile".to_string(),
                pass_count: 1,
                fail_count: 1,
                ..Default::default()
            }]
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_gradle_check_build_stops_early_on_output_hash_conflict() {
        use std::os::unix::fs::PermissionsExt;
        use tempfile::tempdir;

        let dir = tempdir().unwrap();
        let proj = dir.path();
        let gradlew = proj.join("gradlew");

        let script = r#"#!/bin/sh
seed=0
for arg in "$@"; do
  case "$arg" in
    -Prewind.taskOrderSeed=*)
      seed="${arg#-Prewind.taskOrderSeed=}"
      ;;
  esac
done

mkdir -p build/reports/rewind build/out
if [ $((seed % 2)) -eq 0 ]; then
  printf ":writeA\n:writeB\n" > build/reports/rewind/task-order.txt
  printf "variant-a" > build/out/artifact.txt
else
  printf ":writeB\n:writeA\n" > build/reports/rewind/task-order.txt
  printf "variant-b" > build/out/artifact.txt
fi
exit 0
"#;
        fs::write(&gradlew, script).unwrap();
        let mut perms = fs::metadata(&gradlew).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&gradlew, perms).unwrap();

        let params = GradleCheckBuildParams {
            project_dir: proj.to_string_lossy().to_string(),
            tasks: vec!["build".to_string()],
            seeds: 10,
            base_seed: 0,
            gradle_args: Vec::new(),
            output_files: vec!["build/out/artifact.txt".to_string()],
            stop_on_conflict: Some(true),
            pairwise: false,
            parallel_clones: false,
            jobs: None,
            ..Default::default()
        };

        let report = run_gradle_check_build(&params).unwrap();
        assert_eq!(report.total_seeds, 2);
        assert_eq!(report.passed, 2);
        assert_eq!(report.failed, 0);
        assert_eq!(report.output_variants, 2);
        assert_eq!(report.unique_task_orders, 2);
    }

    #[cfg(unix)]
    fn check_build_fake_gradlew(proj: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        let gradlew = proj.join("gradlew");
        let script = format!(
            "#!/bin/sh\nhas_i=0\nseed=0\nfor arg in \"$@\"; do\n  case \"$arg\" in\n    -I) has_i=1 ;;\n    -Prewind.taskOrderSeed=*) seed=\"${{arg#-Prewind.taskOrderSeed=}}\" ;;\n  esac\ndone\nprintf '%s\\n' \"$*\" >> \"$(dirname \"$0\")/args.log\"\n{body}\n"
        );
        fs::write(&gradlew, script).unwrap();
        let mut perms = fs::metadata(&gradlew).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&gradlew, perms).unwrap();
    }

    #[cfg(unix)]
    fn check_build_args_log(proj: &Path) -> Vec<String> {
        fs::read_to_string(proj.join("args.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// A rewind install layout `<root>/gradle/rewind-init.gradle.kts` + `<root>/lib/rewind-gradle-plugin.jar`.
    fn check_build_fake_install(root: &Path) -> PathBuf {
        fs::create_dir_all(root.join("gradle")).unwrap();
        fs::create_dir_all(root.join("lib")).unwrap();
        let script = root.join("gradle/rewind-init.gradle.kts");
        fs::write(&script, "// rewind init").unwrap();
        fs::write(root.join("lib/rewind-gradle-plugin.jar"), b"PK").unwrap();
        script
    }

    const CHECK_BUILD_WRITE_ORDER: &str = "mkdir -p build/reports/rewind\nprintf ':a\\tSUCCESS\\n:b\\tSUCCESS\\n' > build/reports/rewind/task-order.txt\nexit 0";

    #[test]
    fn check_build_error_excerpt_cuts_on_char_boundary() {
        // 1999 ASCII bytes + multi-byte chars around the 2000-byte cut.
        let mut text = "x".repeat(10);
        text.push_str(&"é€😀".repeat(400));
        for shift in 0..4 {
            let s = format!("{}{}", "a".repeat(shift), text);
            let excerpt = build_error_excerpt(s.as_bytes(), b"");
            assert!(excerpt.len() <= 2000);
            assert!(s.ends_with(&excerpt));
        }
        assert_eq!(tail_on_char_boundary("ab€", 2), "");
        assert_eq!(tail_on_char_boundary("ab€", 3), "€");
    }

    #[test]
    fn q_rust_03_strips_gradle_boilerplate_and_rejects_boilerplate_only_identity() {
        let boilerplate_a = "\
FAILURE: Build failed with an exception.

* Try:
> Run with --stacktrace option to get the stack trace.
> Run with --info or --debug option to get more log output.
> Run with --scan to get full insights.
> Get more help at https://help.gradle.org.

Deprecated Gradle features were used in this build, making it incompatible with Gradle 9.0.
You can use '--warning-mode all' to show the individual deprecation warnings.
See https://docs.gradle.org/8.10/userguide/command_line_interface.html#sec:command_line_warnings
1 actionable task: 1 executed

BUILD FAILED in 3s
";
        let boilerplate_b = "BUILD FAILED in 8s\n> Run with --stacktrace option to get the stack trace.\n";
        assert_eq!(normalize_build_failure_identity(boilerplate_a), None);
        assert_eq!(normalize_build_failure_identity(boilerplate_b), None);

        // When stderr contains only boilerplate while stdout carries the task failure,
        // build_error_excerpt recovers the substantive failure from stdout.
        let excerpt_from_stdout = build_error_excerpt(
            b"> Task :compileJava FAILED\nerror: cannot find symbol\nBUILD FAILED in 2s\n",
            boilerplate_a.as_bytes(),
        );
        assert!(excerpt_from_stdout.contains(":compileJava FAILED"), "{excerpt_from_stdout}");
        assert!(excerpt_from_stdout.contains("cannot find symbol"), "{excerpt_from_stdout}");
        assert!(!excerpt_from_stdout.contains("BUILD FAILED"), "{excerpt_from_stdout}");

        // Substantive failure in stderr is preserved without boilerplate noise pushing it out.
        let mut long_stderr = String::from(
            "Execution failed for task ':app:use'.\n> Missing build/gen.txt\n\n* Try:\n",
        );
        for i in 0..50 {
            long_stderr.push_str(&format!(
                "> Run with --stacktrace option to get the stack trace. ({i})\n"
            ));
        }
        long_stderr.push_str("> Get more help at https://help.gradle.org.\nBUILD FAILED in 9s\n");
        let excerpt_from_stderr = build_error_excerpt(b"", long_stderr.as_bytes());
        assert!(
            excerpt_from_stderr.contains("Execution failed for task ':app:use'."),
            "{excerpt_from_stderr}"
        );
        assert!(
            excerpt_from_stderr.contains("Missing build/gen.txt"),
            "{excerpt_from_stderr}"
        );
    }

    #[test]
    fn check_build_resolver_order_and_plugin_jar_requirement() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let env_script = check_build_fake_install(&root.join("env"));
        let rewind_home_script = check_build_fake_install(&root.join("rh"));
        let home_script = check_build_fake_install(&root.join("home/.rewind"));
        let exe_script = check_build_fake_install(&root.join("prefix"));
        fs::create_dir_all(root.join("prefix/bin")).unwrap();
        // A source tree above the executable.
        let src = root.join("tree/java/rewind-gradle-plugin/src/main/resources");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("rewind-init.gradle.kts"), "// src").unwrap();
        fs::create_dir_all(root.join("tree/target/debug")).unwrap();

        let canon = |p: &Path| fs::canonicalize(p).unwrap();
        let mut roots = InitScriptLookupRoots {
            env_init_script: Some(env_script.clone()),
            rewind_home: Some(root.join("rh")),
            user_home: Some(root.join("home")),
            current_exe: Some(root.join("prefix/bin/rewind")),
            plugin_jar_env: None,
        };
        assert_eq!(resolve_rewind_gradle_init_script_with(&roots).0, Some(canon(&env_script)));
        roots.env_init_script = None;
        assert_eq!(
            resolve_rewind_gradle_init_script_with(&roots).0,
            Some(canon(&rewind_home_script))
        );
        roots.rewind_home = None;
        assert_eq!(resolve_rewind_gradle_init_script_with(&roots).0, Some(canon(&home_script)));
        roots.user_home = None;
        assert_eq!(resolve_rewind_gradle_init_script_with(&roots).0, Some(canon(&exe_script)));

        // Source tree: rejected until the plugin jar is built.
        roots.current_exe = Some(root.join("tree/target/debug/rewind"));
        let (found, searched) = resolve_rewind_gradle_init_script_with(&roots);
        assert_eq!(found, None);
        assert!(searched.iter().any(|p| p.ends_with("src/main/resources/rewind-init.gradle.kts")));
        let libs = root.join("tree/java/rewind-gradle-plugin/build/libs");
        fs::create_dir_all(&libs).unwrap();
        fs::write(libs.join("rewind-gradle-plugin-0.1.0.jar"), b"PK").unwrap();
        assert_eq!(
            resolve_rewind_gradle_init_script_with(&roots).0,
            Some(canon(&src.join("rewind-init.gradle.kts")))
        );

        // A script whose jar is missing is skipped in favour of the next candidate.
        fs::remove_file(root.join("rh/lib/rewind-gradle-plugin.jar")).unwrap();
        roots.rewind_home = Some(root.join("rh"));
        roots.user_home = Some(root.join("home"));
        assert_eq!(resolve_rewind_gradle_init_script_with(&roots).0, Some(canon(&home_script)));
    }

    #[cfg(unix)]
    #[test]
    fn check_build_injects_init_script_from_resolver_and_explicit_path() {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("proj");
        fs::create_dir_all(&proj).unwrap();
        check_build_fake_gradlew(&proj, CHECK_BUILD_WRITE_ORDER);
        let script = check_build_fake_install(&dir.path().join("rh"));
        let roots = InitScriptLookupRoots {
            rewind_home: Some(dir.path().join("rh")),
            ..Default::default()
        };
        let params = GradleCheckBuildParams {
            project_dir: proj.to_string_lossy().into_owned(),
            tasks: vec!["build".to_string()],
            seeds: 2,
            ..Default::default()
        };
        let defaults = CheckBuildOptions::default();
        // Not a Gradle project (no settings/build file): nothing is injected automatically.
        let report = run_gradle_check_build_with_roots(&params, &defaults, &roots).unwrap();
        assert!(check_build_args_log(&proj).iter().all(|l| !l.contains("-I ")));
        assert_eq!(report.plugin_source, "none");
        fs::remove_file(proj.join("args.log")).unwrap();
        fs::write(proj.join("settings.gradle.kts"), "rootProject.name = \"p\"\n").unwrap();

        let report = run_gradle_check_build_with_roots(&params, &defaults, &roots).unwrap();
        let canon_script = fs::canonicalize(&script).unwrap();
        let expected = format!("-I {}", canon_script.display());
        let log = check_build_args_log(&proj);
        assert_eq!(log.len(), 2);
        assert!(log.iter().all(|l| l.contains(&expected)), "{log:?}");
        assert_eq!(report.plugin_source, format!("init_script:{}", canon_script.display()));
        assert_eq!(report.status, CheckBuildStatus::Clean);
        assert!(report.task_order_verified);

        // Explicit path wins over the resolver and is used even when no jar sits next to it.
        let explicit = dir.path().join("explicit-rewind-init.gradle.kts");
        fs::write(&explicit, "// explicit").unwrap();
        fs::remove_file(proj.join("args.log")).unwrap();
        let params = GradleCheckBuildParams { seeds: 1, ..params };
        let explicit_opts = CheckBuildOptions {
            init_script: Some(explicit.to_string_lossy().into_owned()),
            ..Default::default()
        };
        let report = run_gradle_check_build_with_roots(&params, &explicit_opts, &roots).unwrap();
        assert!(check_build_args_log(&proj)[0].contains(&format!("-I {}", explicit.display())));
        assert_eq!(report.plugin_source, format!("init_script:{}", explicit.display()));
    }

    #[cfg(unix)]
    #[test]
    fn check_build_does_not_inject_when_user_build_or_flag_provides_plugin() {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("proj");
        fs::create_dir_all(&proj).unwrap();
        check_build_fake_gradlew(&proj, CHECK_BUILD_WRITE_ORDER);
        check_build_fake_install(&dir.path().join("rh"));
        let roots = InitScriptLookupRoots {
            rewind_home: Some(dir.path().join("rh")),
            ..Default::default()
        };
        let base = GradleCheckBuildParams {
            project_dir: proj.to_string_lossy().into_owned(),
            tasks: vec!["build".to_string()],
            seeds: 1,
            ..Default::default()
        };
        let count_i = |proj: &Path| {
            let log = check_build_args_log(proj);
            let _ = fs::remove_file(proj.join("args.log"));
            log[0].split(' ').filter(|a| *a == "-I").count()
        };

        // (a) the user already passes a rewind-init script.
        let user = GradleCheckBuildParams {
            gradle_args: vec!["-I".to_string(), "/opt/x/rewind-init.gradle.kts".to_string()],
            ..base.clone()
        };
        let defaults = CheckBuildOptions::default();
        let report = run_gradle_check_build_with_roots(&user, &defaults, &roots).unwrap();
        assert_eq!(count_i(&proj), 1);
        assert_eq!(report.plugin_source, "init_script:/opt/x/rewind-init.gradle.kts");

        // (c) injection disabled.
        let disabled = CheckBuildOptions {
            no_init_script: true,
            ..Default::default()
        };
        let report = run_gradle_check_build_with_roots(&base, &disabled, &roots).unwrap();
        assert_eq!(count_i(&proj), 0);
        assert_eq!(report.plugin_source, "none");

        // (b) the build applies dev.rewind.jvm (here in a first-level subproject).
        fs::create_dir_all(proj.join("sub")).unwrap();
        fs::write(
            proj.join("sub/build.gradle.kts"),
            "plugins { id(\"dev.rewind.jvm\") }\n",
        )
        .unwrap();
        let report = run_gradle_check_build_with_roots(&base, &defaults, &roots).unwrap();
        assert_eq!(count_i(&proj), 0);
        assert_eq!(report.plugin_source, "build");
        fs::remove_dir_all(proj.join("sub")).unwrap();
        fs::create_dir_all(proj.join("build-logic/src/main/kotlin")).unwrap();
        fs::write(
            proj.join("build-logic/src/main/kotlin/conv.gradle.kts"),
            "plugins { id(\"dev.rewind.jvm\") }\n",
        )
        .unwrap();
        assert!(build_applies_rewind_plugin(&proj));
    }

    #[cfg(unix)]
    #[test]
    fn check_build_reports_not_verified_without_task_order() {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path();
        check_build_fake_gradlew(proj, "exit 0");
        let params = GradleCheckBuildParams {
            project_dir: proj.to_string_lossy().into_owned(),
            tasks: vec!["jar".to_string()],
            seeds: 2,
            ..Default::default()
        };
        let report = run_gradle_check_build_with_roots(
            &params,
            &CheckBuildOptions::default(),
            &InitScriptLookupRoots::default(),
        )
        .unwrap();
        assert_eq!(report.passed, 2);
        assert_eq!(report.status, CheckBuildStatus::NotVerified);
        assert!(!report.task_order_verified);
        assert_eq!(report.plugin_source, "none");
        assert!(report.diagnosis.contains("--init-script"), "{}", report.diagnosis);
        assert!(!report.diagnosis.contains("--always-on"));
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["status"], "not_verified");
        assert_eq!(json["task_order_verified"], false);
        assert!(json.get("control_run").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn check_build_harness_error_vs_all_failed_via_control_run() {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("proj");
        fs::create_dir_all(&proj).unwrap();
        let script = check_build_fake_install(&dir.path().join("rh"));
        let params = GradleCheckBuildParams {
            project_dir: proj.to_string_lossy().into_owned(),
            tasks: vec!["build".to_string()],
            seeds: 2,
            gradle_args: vec!["-Prewind.extra=1".to_string()],
            ..Default::default()
        };
        let opts = CheckBuildOptions {
            init_script: Some(script.to_string_lossy().into_owned()),
            ..Default::default()
        };
        let roots = InitScriptLookupRoots::default();

        // Fails only when the init script is injected.
        check_build_fake_gradlew(
            &proj,
            "if [ \"$has_i\" -eq 1 ]; then echo 'Credentials required for this build could not be resolved' >&2; exit 1; fi\nexit 0",
        );
        let report = run_gradle_check_build_with_roots(&params, &opts, &roots).unwrap();
        assert_eq!(report.status, CheckBuildStatus::HarnessError);
        assert_eq!(report.control_run.as_ref().unwrap().exit_code, 0);
        assert!(report.diagnosis.contains("passes without rewind"), "{}", report.diagnosis);
        assert!(report.diagnosis.contains("Credentials required"));
        let log = check_build_args_log(&proj);
        assert_eq!(log.len(), 3);
        assert!(!log[2].contains("-I") && !log[2].contains("-Prewind."), "{}", log[2]);

        // Fails regardless of rewind.
        fs::remove_file(proj.join("args.log")).unwrap();
        check_build_fake_gradlew(&proj, "echo 'compilation failed' >&2\nexit 1");
        let report = run_gradle_check_build_with_roots(&params, &opts, &roots).unwrap();
        assert_eq!(report.status, CheckBuildStatus::AllFailed);
        assert_eq!(report.control_run.as_ref().unwrap().exit_code, 1);
        assert!(report.diagnosis.contains("independent of task order"));
        assert!(report.diagnosis.contains("rewind build diagnose"));
        assert!(report.diagnosis.contains("compilation failed"));

        // No injection: no control run.
        fs::remove_file(proj.join("args.log")).unwrap();
        let no_inject = CheckBuildOptions {
            no_init_script: true,
            ..Default::default()
        };
        let report = run_gradle_check_build_with_roots(&params, &no_inject, &roots).unwrap();
        assert_eq!(report.status, CheckBuildStatus::AllFailed);
        assert!(report.control_run.is_none());
        assert_eq!(check_build_args_log(&proj).len(), 2);
    }

    #[test]
    fn check_build_parses_cleaned_stale_outputs_header() {
        let txt = "# rewind task order seed=4\n# rewind cleanedStaleOutputs=7\n:gen\tExecuted\n:use\tExecuted\n";
        assert_eq!(parse_task_order_cleaned_stale_outputs(txt), Some(7));
        assert_eq!(parse_task_order_header_value(txt, "seed"), Some("4"));
        assert_eq!(parse_task_order_text(txt), vec![":gen", ":use"]);
        assert_eq!(parse_task_order_cleaned_stale_outputs("# rewind task order seed=1\n:a\n"), None);
        assert_eq!(parse_task_order_cleaned_stale_outputs("# rewind cleanedStaleOutputs=x\n"), None);
        assert!(parse_task_order_text("").is_empty());
        assert!(parse_task_order_text("# rewind task order seed=1\n   \n# comment\n").is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn check_build_requests_stale_output_cleaning_by_default() {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path();
        check_build_fake_gradlew(
            proj,
            "mkdir -p build/reports/rewind\nprintf '# rewind task order seed=%s\\n# rewind cleanedStaleOutputs=%s\\n:a\\n:b\\n' \"$seed\" \"$((seed + 1))\" > build/reports/rewind/task-order.txt\nexit 0",
        );
        let roots = InitScriptLookupRoots::default();
        let params = GradleCheckBuildParams {
            project_dir: proj.to_string_lossy().into_owned(),
            tasks: vec!["build".to_string()],
            seeds: 3,
            ..Default::default()
        };
        let defaults = CheckBuildOptions::default();
        let report = run_gradle_check_build_with_roots(&params, &defaults, &roots).unwrap();
        let log = check_build_args_log(proj);
        assert_eq!(log.len(), 3);
        assert!(log.iter().all(|l| l.contains("-Prewind.cleanStaleOutputs=true")), "{log:?}");
        assert_eq!(report.stale_outputs_cleaned, Some(3));
        assert!(!report.diagnosis.contains("predates"));
        assert_eq!(serde_json::to_value(&report).unwrap()["stale_outputs_cleaned"], 3);

        // Opt out: no property, nothing reported.
        fs::remove_file(proj.join("args.log")).unwrap();
        check_build_fake_gradlew(proj, CHECK_BUILD_WRITE_ORDER);
        let keep = CheckBuildOptions {
            keep_stale_outputs: true,
            ..Default::default()
        };
        let report = run_gradle_check_build_with_roots(&params, &keep, &roots).unwrap();
        assert!(check_build_args_log(proj)
            .iter()
            .all(|l| !l.contains("cleanStaleOutputs")));
        assert_eq!(report.stale_outputs_cleaned, None);
        assert!(!report.diagnosis.contains("predates"));

        // Requested, but the plugin wrote no header (older plugin).
        let report = run_gradle_check_build_with_roots(&params, &defaults, &roots).unwrap();
        assert_eq!(report.stale_outputs_cleaned, None);
        assert!(report.diagnosis.contains("predates"), "{}", report.diagnosis);
    }

    #[test]
    fn check_build_hashes_directory_outputs_as_tree() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        fs::create_dir_all(out.join("sub")).unwrap();
        let rels = vec!["out".to_string(), "absent".to_string()];
        let empty = hash_output_files(dir.path(), &rels).unwrap();
        assert!(empty["out"].starts_with("sha256-tree:"));
        assert_eq!(empty["absent"], "missing");
        fs::write(out.join("sub/a.txt"), "one").unwrap();
        let one = hash_output_files(dir.path(), &rels).unwrap();
        assert_ne!(one["out"], empty["out"]);
        // Rewriting identical content (new mtime) keeps the hash.
        fs::write(out.join("sub/a.txt"), "one").unwrap();
        assert_eq!(hash_output_files(dir.path(), &rels).unwrap()["out"], one["out"]);
        fs::write(out.join("sub/a.txt"), "two").unwrap();
        assert_ne!(hash_output_files(dir.path(), &rels).unwrap()["out"], one["out"]);
    }

    #[cfg(unix)]
    fn check_build_run_outputs(body: &str, output_files: &[&str], seeds: u64) -> (GradleCheckBuildReport, PathBuf, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let proj = fs::canonicalize(dir.path()).unwrap();
        check_build_fake_gradlew(&proj, body);
        let params = GradleCheckBuildParams {
            project_dir: proj.to_string_lossy().into_owned(),
            tasks: vec!["pack".to_string()],
            seeds,
            output_files: output_files.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        };
        let report = run_gradle_check_build_with_roots(
            &params,
            &CheckBuildOptions::default(),
            &InitScriptLookupRoots::default(),
        )
        .unwrap();
        (report, proj, dir)
    }

    #[cfg(unix)]
    #[test]
    fn check_build_missing_or_directory_outputs_are_not_certified() {
        let writes_jar = format!(
            "mkdir -p build/libs\necho same > build/libs/app.jar\n{CHECK_BUILD_WRITE_ORDER}"
        );
        // A typo'd path that no seed produced: nothing was compared.
        let (report, _, _d) = check_build_run_outputs(&writes_jar, &["build/libs/typo.jar"], 4);
        assert_eq!(report.passed, 4);
        assert_eq!(report.status, CheckBuildStatus::NotVerified);
        assert_eq!(report.missing_outputs, vec!["build/libs/typo.jar"]);
        assert!(report.diagnosis.contains("build/libs/typo.jar"), "{}", report.diagnosis);
        assert!(!report.diagnosis.contains("deterministic output hashes"));

        // A directory is hashed as a tree and can be certified.
        let (report, _, _d) = check_build_run_outputs(&writes_jar, &["build/libs"], 3);
        assert_eq!(report.status, CheckBuildStatus::Clean);
        assert_eq!(report.output_variants, 1);
        assert!(report.diagnosis.contains("deterministic output hashes"), "{}", report.diagnosis);
        assert!(report.first_passing.unwrap().output_hashes["build/libs"].starts_with("sha256-tree:"));

        // No output requested: the diagnosis must not imply determinism.
        let (report, _, _d) = check_build_run_outputs(&writes_jar, &[], 2);
        assert_eq!(report.status, CheckBuildStatus::Clean);
        assert!(report.diagnosis.contains("outputs were not compared"), "{}", report.diagnosis);
        assert!(!report.diagnosis.contains("deterministic output hashes"));

        // Absent in some passing seeds: a variant, reported with the seeds.
        let sometimes = format!(
            "mkdir -p build/libs\nif [ $((seed % 2)) -eq 0 ]; then echo same > build/libs/app.jar; else rm -f build/libs/app.jar; fi\n{CHECK_BUILD_WRITE_ORDER}"
        );
        let (report, _, _d) = check_build_run_outputs(&sometimes, &["build/libs/app.jar"], 2);
        assert_eq!(report.output_variants, 2);
        assert!(report.missing_outputs.is_empty());
        assert_ne!(report.status, CheckBuildStatus::Clean);
        assert!(
            report.diagnosis.contains("build/libs/app.jar was absent in passing seeds [1]"),
            "{}",
            report.diagnosis
        );
    }

    #[cfg(unix)]
    #[test]
    fn check_build_same_order_different_bytes_is_nondeterministic_output() {
        let body = format!(
            "mkdir -p build/out\nprintf 'version=1\\nbuilt=%s\\n' \"$seed\" > build/out/info.properties\n{CHECK_BUILD_WRITE_ORDER}"
        );
        let (report, proj, _d) = check_build_run_outputs(&body, &["build/out/info.properties"], 3);
        assert_eq!(report.unique_task_orders, 1);
        assert_eq!(report.output_variants, 3);
        assert_eq!(report.status, CheckBuildStatus::NondeterministicOutput);
        assert!(report.conflicting_task_pairs.is_empty());
        assert!(
            report.diagnosis.contains("Same task order, different bytes"),
            "{}",
            report.diagnosis
        );
        assert_eq!(report.output_diffs.len(), 1);
        let d = &report.output_diffs[0];
        assert!(d.same_order_differs);
        assert_eq!(d.seeds_a, vec![0]);
        assert_eq!(d.seeds_b, vec![1]);
        assert!(Path::new(&d.variant_a).starts_with(proj.join(CHECK_BUILD_VARIANTS_DIR)));
        assert_eq!(fs::read_to_string(&d.variant_a).unwrap(), "version=1\nbuilt=0\n");
        assert_eq!(fs::read_to_string(&d.variant_b).unwrap(), "version=1\nbuilt=1\n");
        assert_eq!(d.entries[0].kind, "content_changed");
        assert!(d.entries[0].detail.contains("`built=0` vs `built=1`"), "{:?}", d.entries);
        assert!(report.diagnosis.contains("built=0"), "{}", report.diagnosis);
        // Three variants saved (cap is 4 per path).
        let saved = fs::read_dir(proj.join(CHECK_BUILD_VARIANTS_DIR).join("build_out_info.properties"))
            .unwrap()
            .count();
        assert_eq!(saved, 3);
    }

    #[cfg(unix)]
    #[test]
    fn check_build_order_dependent_output_keeps_pairs_and_fixes_hint_syntax() {
        let body = "mkdir -p build/reports/rewind build/out\nif [ $((seed % 2)) -eq 0 ]; then\n  printf ':writeA\\n:writeB\\n' > build/reports/rewind/task-order.txt; printf b > build/out/flavor.txt\nelse\n  printf ':writeB\\n:writeA\\n' > build/reports/rewind/task-order.txt; printf a > build/out/flavor.txt\nfi\nexit 0";
        let (report, _, _d) = check_build_run_outputs(body, &["build/out/flavor.txt"], 3);
        assert_eq!(report.status, CheckBuildStatus::OrderDependent);
        assert_eq!(report.conflicting_task_pairs.len(), 1);
        let pair = &report.conflicting_task_pairs[0];
        assert_eq!((pair.earlier_in_pass.as_str(), pair.later_in_pass.as_str()), (":writeA", ":writeB"));
        assert!(report.diagnosis.contains("variant A in 2 seeds, variant B in 1 seeds when reversed"), "{}", report.diagnosis);
        assert!(report.diagnosis.contains("tasks.named(\"writeB\") { mustRunAfter(\":writeA\") }"), "{}", report.diagnosis);
        assert!(!report.diagnosis.contains(".configure"));
        assert_eq!(report.output_diffs.len(), 1);
        assert!(!report.output_diffs[0].same_order_differs);
        assert_eq!(
            format_must_run_after_hint(":app:zip", ":lib:gen"),
            "project(\":app\").tasks.named(\"zip\") { mustRunAfter(\":lib:gen\") }"
        );
        assert_eq!(
            format_must_run_after_hint(":app:zip", ":app:gen"),
            "tasks.named(\"zip\") { mustRunAfter(\":app:gen\") }"
        );
    }

    #[test]
    fn check_build_parses_task_overlaps_in_both_schemas() {
        let raw = r#"{"taskOverlaps":[
            {"kind":"write_write_overlap","taskA":":stampA","taskB":":stampB","overlappingPath":"build/stamp/flavor.txt","remediation":"Assign distinct outputs"},
            {"kind":"write_write_overlap","producerTask":":x","consumerTask":":y","overlappingPaths":["a","b"]}
        ]}"#;
        let parsed = parse_task_overlaps(raw);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].3, vec!["build/stamp/flavor.txt"]);
        assert_eq!(parsed[1].0, ":x");
        assert_eq!(parsed[1].3, vec!["a", "b"]);
        assert!(parse_task_overlaps("not json").is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn check_build_attaches_shared_paths_from_overlap_audit() {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("proj");
        fs::create_dir_all(&proj).unwrap();
        let script = check_build_fake_install(&dir.path().join("rh"));
        check_build_fake_gradlew(
            &proj,
            r#"mkdir -p build/reports/rewind build/stamp
for arg in "$@"; do
  if [ "$arg" = "-Prewind.auditTaskOverlap=true" ]; then
    printf '{"taskOverlaps":[{"kind":"write_write_overlap","taskA":":stampA","taskB":":stampB","pathA":"build/stamp/flavor.txt","pathB":"build/stamp/flavor.txt","overlappingPath":"build/stamp/flavor.txt","severity":"error","detail":"d","remediation":"Assign distinct output directories/files to :stampA and :stampB."}]}' > build/reports/rewind/hermeticity-report.json
  fi
done
if [ $((seed % 2)) -eq 0 ]; then
  printf ':stampA\n:stampB\n:zipIt\n' > build/reports/rewind/task-order.txt; printf B > build/stamp/flavor.txt
else
  printf ':stampB\n:stampA\n:zipIt\n' > build/reports/rewind/task-order.txt; printf A > build/stamp/flavor.txt
fi
exit 0"#,
        );
        let params = GradleCheckBuildParams {
            project_dir: proj.to_string_lossy().into_owned(),
            tasks: vec!["zipIt".to_string()],
            seeds: 3,
            output_files: vec!["build/stamp/flavor.txt".to_string()],
            ..Default::default()
        };
        let opts = CheckBuildOptions {
            init_script: Some(script.to_string_lossy().into_owned()),
            ..Default::default()
        };
        let report =
            run_gradle_check_build_with_roots(&params, &opts, &InitScriptLookupRoots::default())
                .unwrap();
        let audited = check_build_args_log(&proj)
            .iter()
            .filter(|l| l.contains("-Prewind.auditTaskOverlap=true"))
            .count();
        assert_eq!(audited, 1);
        assert_eq!(report.conflicting_task_pairs.len(), 1);
        let pair = &report.conflicting_task_pairs[0];
        assert_eq!(pair.shared_paths, vec!["build/stamp/flavor.txt"]);
        assert_eq!(pair.overlap_kind.as_deref(), Some("write_write_overlap"));
        assert!(pair.overlap_remediation.as_deref().unwrap().contains("distinct output"));
        assert!(
            report
                .diagnosis
                .starts_with("Both :stampA and :stampB write build/stamp/flavor.txt: give each task its own output, or make one depend on the other."),
            "{}",
            report.diagnosis
        );
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["conflicting_task_pairs"][0]["shared_paths"][0], "build/stamp/flavor.txt");
    }

    #[test]
    fn diagnose_parses_failure_report_with_failed_tests_and_suggests_rewind_check() {
        use tempfile::tempdir;

        let dir = tempdir().unwrap();
        let proj = dir.path();
        let report_dir = proj.join("build/reports/rewind");
        fs::create_dir_all(&report_dir).unwrap();

        let frames: Vec<String> = (1..=25)
            .map(|i| format!("\tat com.example.CounterTest.frame{i}(CounterTest.java:{i})"))
            .collect();
        let report_json = json!({
            "schemaVersion": "rewind-diagnose/v1",
            "status": "failed",
            "kind": "test_failure",
            "gradleVersion": "8.12",
            "javaVersion": "17.0.10",
            "taskOrderSeed": 42,
            "rewindSeed": 123456789,
            "executedTasks": [":compileJava", ":compileTestJava", ":test"],
            "failedTasks": [":test"],
            "failedTests": [
                {
                    "className": "com.example.CounterTest",
                    "methodName": "counterBuggy",
                    "taskPath": ":test",
                    "failureType": "org.opentest4j.AssertionFailedError",
                    "message": "expected: <10> but was: <9>",
                    "stackTrace": format!(
                        "org.opentest4j.AssertionFailedError: expected: <10> but was: <9>\n{}",
                        frames.join("\n")
                    )
                }
            ]
        });
        fs::write(
            report_dir.join("failure-report.json"),
            serde_json::to_string_pretty(&report_json).unwrap(),
        )
        .unwrap();

        // Also place a matching JUnit XML to verify deduplication by (class_name, method_name)
        let xml_dir = proj.join("build/test-results/test");
        fs::create_dir_all(&xml_dir).unwrap();
        fs::write(
            xml_dir.join("TEST-com.example.CounterTest.xml"),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuite name="com.example.CounterTest" tests="1" failures="1" errors="0">
  <testcase name="counterBuggy()" classname="com.example.CounterTest" time="0.02">
    <failure message="expected: &lt;10&gt; but was: &lt;9&gt;" type="org.opentest4j.AssertionFailedError">short trace</failure>
  </testcase>
</testsuite>"#,
        )
        .unwrap();

        let report = run_gradle_diagnose(&GradleDiagnoseParams {
            project_dir: Some(proj.to_string_lossy().into_owned()),
            report_path: None,
            max_stack_frames: 5,
        })
        .unwrap();

        assert_eq!(report.status, "failed");
        assert_eq!(report.kind.as_deref(), Some("test_failure"));
        assert!(report.report_found);
        assert_eq!(report.xml_files_scanned, 1);
        assert_eq!(report.schema_version.as_deref(), Some("rewind-diagnose/v1"));
        assert_eq!(report.gradle_version.as_deref(), Some("8.12"));
        assert_eq!(report.java_version.as_deref(), Some("17.0.10"));
        assert_eq!(report.task_order_seed, Some(json!(42)));
        assert_eq!(report.rewind_seed, Some(json!(123456789)));
        assert_eq!(
            report.executed_tasks,
            vec![":compileJava", ":compileTestJava", ":test"]
        );

        assert_eq!(report.failed_tests.len(), 1);
        let ft = &report.failed_tests[0];
        assert_eq!(ft.class_name, "com.example.CounterTest");
        assert_eq!(ft.method_name, "counterBuggy");
        let trace = ft.stack_trace.as_ref().unwrap();
        assert_eq!(trace.lines().count(), 5);
        assert_eq!(ft.stack_frames_omitted, Some(21));

        // Only `rewind_check` should be suggested (not redundant `rewind_gradle_check_build` for `:test`)
        assert_eq!(report.next_actions.len(), 1);
        assert_eq!(report.next_actions[0].tool, "rewind_check");
        let args = &report.next_actions[0].args;
        assert_eq!(args["target"], "com.example.CounterTest#counterBuggy");
        assert_eq!(args["runtime"], "jvm");
        assert_eq!(args["seeds"], 50);
        assert_eq!(args["working_dir"], json!(report.project_dir));
        assert!(args.get("detect_port_leaks").is_none());
    }

    #[test]
    fn diagnose_parses_non_test_failed_task_and_suggests_gradle_check_build() {
        use tempfile::tempdir;

        let dir = tempdir().unwrap();
        let proj = dir.path();
        let report_dir = proj.join("build/reports/rewind");
        fs::create_dir_all(&report_dir).unwrap();

        let report_json = json!({
            "schemaVersion": "rewind-diagnose/v1",
            "status": "failed",
            "kind": "build_failure",
            "gradleVersion": "8.12",
            "javaVersion": "17.0.10",
            "taskOrderSeed": 7,
            "executedTasks": [":subproject-b:consumeSharedArtifact"],
            "failedTasks": [
                {
                    "taskPath": ":subproject-b:consumeSharedArtifact",
                    "failureType": "org.gradle.api.GradleException",
                    "message": "Missing shared artifact produced by :subproject-a"
                }
            ],
            "failedTests": []
        });
        fs::write(
            report_dir.join("failure-report.json"),
            serde_json::to_string_pretty(&report_json).unwrap(),
        )
        .unwrap();

        let report = run_gradle_diagnose(&GradleDiagnoseParams {
            project_dir: Some(proj.to_string_lossy().into_owned()),
            report_path: None,
            max_stack_frames: 15,
        })
        .unwrap();

        assert_eq!(report.status, "failed");
        assert_eq!(report.kind.as_deref(), Some("build_failure"));
        assert!(report.failed_tests.is_empty());
        assert_eq!(report.failed_tasks.len(), 1);
        assert_eq!(
            report.failed_tasks[0].task_path,
            ":subproject-b:consumeSharedArtifact"
        );
        assert_eq!(
            report.failed_tasks[0].root_cause.as_deref(),
            Some("Missing shared artifact produced by :subproject-a")
        );
        assert_eq!(report.failed_tasks[0].root_cause_kind.as_deref(), Some("task_failure"));
        // A generic task failure goes to why-failed first; shuffled builds come second.
        assert_eq!(report.next_actions.len(), 2);
        assert_eq!(report.next_actions[0].tool, "rewind_why_failed");
        assert_eq!(
            report.next_actions[0].args,
            json!({ "project_dir": report.project_dir, "log": null })
        );
        assert_eq!(report.next_actions[1].tool, "rewind_gradle_check_build");
        assert_eq!(
            report.next_actions[1].args,
            json!({
                "project_dir": report.project_dir,
                "tasks": [":subproject-b:consumeSharedArtifact"],
                "seeds": 10
            })
        );
        assert!(report.next_actions[1].reason.contains("may depend on task order"));
    }

    #[test]
    fn diagnose_falls_back_to_junit_xml_without_failure_report() {
        use tempfile::tempdir;

        let dir = tempdir().unwrap();
        let proj = dir.path();
        let xml_dir = proj.join("services/orders/build/test-results/integrationTest");
        fs::create_dir_all(&xml_dir).unwrap();

        // Ignored directory should not be scanned
        let git_xml_dir = proj.join(".git/build/test-results/test");
        fs::create_dir_all(&git_xml_dir).unwrap();
        fs::write(
            git_xml_dir.join("TEST-Ignored.xml"),
            r#"<testsuite name="Ignored"><testcase name="bad()" classname="Ignored"><failure message="x"/></testcase></testsuite>"#,
        )
        .unwrap();

        fs::write(
            xml_dir.join("TEST-com.example.OrdersTest.xml"),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuite name="com.example.OrdersTest" tests="3" failures="1" errors="1">
  <testcase name="passes()" classname="com.example.OrdersTest" time="0.01"/>
  <testcase name="raceCondition()" classname="com.example.OrdersTest" time="0.02">
    <failure type="org.opentest4j.AssertionFailedError" message="expected: &lt;2&gt; but was: &lt;1&gt;">org.opentest4j.AssertionFailedError: expected: &lt;2&gt; but was: &lt;1&gt;
	at com.example.OrdersTest.raceCondition(OrdersTest.java:42)</failure>
  </testcase>
  <testcase name="boom" classname="com.example.OrdersTest" time="0.03">
    <error type="java.lang.IllegalStateException" message="bad state"><![CDATA[java.lang.IllegalStateException: bad state <detail>
	at com.example.OrdersTest.boom(OrdersTest.java:88)]]></error>
  </testcase>
  <system-out><![CDATA[<failure>ignore me</failure>]]></system-out>
</testsuite>"#,
        )
        .unwrap();

        let report = run_gradle_diagnose(&GradleDiagnoseParams {
            project_dir: Some(proj.to_string_lossy().into_owned()),
            report_path: None,
            max_stack_frames: 15,
        })
        .unwrap();

        assert_eq!(report.status, "failed");
        assert_eq!(report.kind.as_deref(), Some("test_failure"));
        assert!(!report.report_found);
        assert_eq!(report.xml_files_scanned, 1);
        assert_eq!(report.failed_tests.len(), 2);

        assert_eq!(report.failed_tests[0].class_name, "com.example.OrdersTest");
        assert_eq!(report.failed_tests[0].method_name, "raceCondition");
        assert_eq!(
            report.failed_tests[0].task_path.as_deref(),
            Some(":services:orders:integrationTest")
        );
        assert_eq!(
            report.failed_tests[0].message.as_deref(),
            Some("expected: <2> but was: <1>")
        );

        assert_eq!(report.failed_tests[1].method_name, "boom");
        assert_eq!(
            report.failed_tests[1].failure_type.as_deref(),
            Some("java.lang.IllegalStateException")
        );
        assert!(report.failed_tests[1]
            .stack_trace
            .as_deref()
            .unwrap()
            .contains("bad state <detail>"));

        assert_eq!(report.next_actions.len(), 2);
        assert_eq!(report.next_actions[0].tool, "rewind_check");
        assert_eq!(
            report.next_actions[0].args["target"],
            "com.example.OrdersTest#raceCondition"
        );
        assert_eq!(
            report.next_actions[1].args["target"],
            "com.example.OrdersTest#boom"
        );
    }

    #[test]
    fn diagnose_returns_no_failures_found_when_build_passed() {
        use tempfile::tempdir;

        let dir = tempdir().unwrap();
        let proj = dir.path();
        let xml_dir = proj.join("build/test-results/test");
        fs::create_dir_all(&xml_dir).unwrap();
        fs::write(
            xml_dir.join("TEST-com.example.HealthyTest.xml"),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuite name="com.example.HealthyTest" tests="1" failures="0" errors="0">
  <testcase name="allGood()" classname="com.example.HealthyTest" time="0.01"/>
</testsuite>"#,
        )
        .unwrap();

        let report = run_gradle_diagnose(&GradleDiagnoseParams {
            project_dir: Some(proj.to_string_lossy().into_owned()),
            report_path: None,
            max_stack_frames: 15,
        })
        .unwrap();

        assert_eq!(report.status, "no_failures_found");
        assert!(report.kind.is_none());
        assert!(!report.report_found);
        assert_eq!(report.xml_files_scanned, 1);
        assert!(report.failed_tests.is_empty());
        assert!(report.failed_tasks.is_empty());
        assert!(report.next_actions.is_empty());
    }

    #[test]
    fn diagnose_parses_rewind_diagnose_plugin_schema_with_stack_trace_top_and_task_failures() {
        use tempfile::tempdir;

        let dir = tempdir().unwrap();
        let proj = dir.path();
        let report_dir = proj.join("build/reports/rewind");
        fs::create_dir_all(&report_dir).unwrap();

        let report_json = json!({
            "schemaVersion": "rewind-diagnose/v1",
            "status": "failed",
            "kind": "test_failure",
            "gradleVersion": "8.12",
            "javaVersion": "17.0.10",
            "taskOrderSeed": null,
            "rewindSeed": "98765",
            "executedTasks": [":app:compileJava", ":app:test", ":gen:buildArtifact"],
            "failedTasks": [
                {
                    "taskPath": ":app:test",
                    "durationMs": 210,
                    "failures": [
                        {
                            "message": "There were failing tests.",
                            "description": null,
                            "causes": []
                        }
                    ]
                },
                {
                    "taskPath": ":gen:buildArtifact",
                    "durationMs": 42,
                    "failures": [
                        {
                            "message": "Execution failed for task ':gen:buildArtifact'.",
                            "description": "Missing input file",
                            "causes": []
                        }
                    ]
                }
            ],
            "failedTests": [
                {
                    "taskPath": ":app:test",
                    "className": "com.example.AppTest",
                    "methodName": "flakyRace",
                    "exceptionClass": "java.lang.AssertionError",
                    "message": "race lost",
                    "stackTraceTop": [
                        "at com.example.AppTest.flakyRace(AppTest.java:18)",
                        "at java.base/java.lang.Thread.run(Thread.java:840)"
                    ],
                    "junitXmlPath": null
                }
            ]
        });
        fs::write(
            report_dir.join("failure-report.json"),
            serde_json::to_string_pretty(&report_json).unwrap(),
        )
        .unwrap();

        let report = run_gradle_diagnose(&GradleDiagnoseParams {
            project_dir: Some(proj.to_string_lossy().into_owned()),
            report_path: None,
            max_stack_frames: 15,
        })
        .unwrap();

        assert_eq!(report.status, "failed");
        assert_eq!(report.failed_tests.len(), 1);
        assert_eq!(
            report.failed_tests[0].failure_type.as_deref(),
            Some("java.lang.AssertionError")
        );
        assert_eq!(
            report.failed_tests[0].stack_trace.as_deref(),
            Some("at com.example.AppTest.flakyRace(AppTest.java:18)\nat java.base/java.lang.Thread.run(Thread.java:840)")
        );
        assert_eq!(report.failed_tasks.len(), 2);
        // The concrete cause (the failure's description) is the message; Gradle's
        // "Execution failed" wrapper is kept separately (F-BUILD-15).
        assert_eq!(
            report.failed_tasks[1].message.as_deref(),
            Some("Missing input file")
        );
        assert_eq!(
            report.failed_tasks[1].wrapper_message.as_deref(),
            Some("Execution failed for task ':gen:buildArtifact'.")
        );

        // Next actions: rewind_check for AppTest#flakyRace, then rewind_why_failed and
        // rewind_gradle_check_build for the unclassified :gen:buildArtifact failure.
        assert_eq!(report.next_actions.len(), 3);
        assert_eq!(report.next_actions[0].tool, "rewind_check");
        assert_eq!(report.next_actions[0].args["target"], "com.example.AppTest#flakyRace");
        assert_eq!(report.next_actions[1].tool, "rewind_why_failed");
        assert!(report.next_actions[1].reason.contains(":gen:buildArtifact"));
        assert_eq!(report.next_actions[2].tool, "rewind_gradle_check_build");
        assert_eq!(report.next_actions[2].args["tasks"], json!([":gen:buildArtifact"]));
    }

    #[test]
    fn gradle_check_build_params_deserializes_with_backward_compatible_defaults() {
        let legacy_json = r#"{"project_dir": "/tmp/proj", "tasks": ["check"]}"#;
        let parsed: GradleCheckBuildParams = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(parsed.project_dir, "/tmp/proj");
        assert_eq!(parsed.tasks, vec!["check"]);
        assert_eq!(parsed.seeds, 10);
        assert_eq!(parsed.base_seed, 0);
        assert!(!parsed.pairwise);
        assert!(!parsed.parallel_clones);
        assert_eq!(parsed.jobs, None);

        let full_json = r#"{
            "project_dir": "/tmp/proj",
            "tasks": ["build"],
            "seeds": 20,
            "pairwise": true,
            "parallel_clones": true,
            "jobs": 4
        }"#;
        let parsed_full: GradleCheckBuildParams = serde_json::from_str(full_json).unwrap();
        assert!(parsed_full.pairwise);
        assert!(parsed_full.parallel_clones);
        assert_eq!(parsed_full.jobs, Some(4));
    }

    #[test]
    fn pairwise_task_orders_covers_six_unconstrained_tasks_in_two_schedules() {
        let tasks = order(&[":t0", ":t1", ":t2", ":t3", ":t4", ":t5"]);
        let schedules = generate_pairwise_task_orders(&tasks, &[]).unwrap();
        assert_eq!(schedules.len(), 2);
        assert_eq!(schedules[0], order(&[":t0", ":t1", ":t2", ":t3", ":t4", ":t5"]));
        assert_eq!(schedules[1], order(&[":t5", ":t4", ":t3", ":t2", ":t1", ":t0"]));

        let mut covered = BTreeSet::new();
        for sched in &schedules {
            record_pairs_from_order(sched, &mut covered);
        }
        assert_eq!(covered.len(), 30);
    }

    #[test]
    fn pairwise_task_orders_respects_dag_edges_and_covers_all_independent_pairs() {
        // DAG:
        //   :a -> :b
        //   :c -> :d
        //   :b -> :e
        //   :f is independent of everything
        // Also verify deduplication of tasks preserving first-seen order.
        let tasks = order(&[":a", ":b", ":c", ":d", ":e", ":f", ":a"]);
        let edges = vec![
            (":a".to_string(), ":b".to_string()),
            (":c".to_string(), ":d".to_string()),
            (":b".to_string(), ":e".to_string()),
        ];

        let schedules = generate_pairwise_task_orders(&tasks, &edges).unwrap();
        assert!(!schedules.is_empty());

        let mut covered = BTreeSet::new();
        for sched in &schedules {
            assert_eq!(sched.len(), 6);
            let pos = index_map(sched);
            for (pred, succ) in &edges {
                assert!(
                    pos[pred.as_str()] < pos[succ.as_str()],
                    "edge {pred} -> {succ} violated in {sched:?}"
                );
            }
            record_pairs_from_order(sched, &mut covered);
        }

        // Constrained pairs (including transitive :a -> :e):
        let constrained: BTreeSet<(&str, &str)> = [
            (":a", ":b"),
            (":a", ":e"),
            (":b", ":e"),
            (":c", ":d"),
        ]
        .into_iter()
        .collect();

        let uniq = order(&[":a", ":b", ":c", ":d", ":e", ":f"]);
        for u in &uniq {
            for v in &uniq {
                if u == v {
                    continue;
                }
                if constrained.contains(&(u.as_str(), v.as_str())) {
                    assert!(covered.contains(&(u.clone(), v.clone())));
                    assert!(!covered.contains(&(v.clone(), u.clone())));
                } else if constrained.contains(&(v.as_str(), u.as_str())) {
                    assert!(covered.contains(&(v.clone(), u.clone())));
                    assert!(!covered.contains(&(u.clone(), v.clone())));
                } else {
                    assert!(
                        covered.contains(&(u.clone(), v.clone())),
                        "missing independent ordered pair ({u}, {v})"
                    );
                }
            }
        }
    }

    #[test]
    fn pairwise_task_orders_rejects_cycles_self_loops_and_unknown_tasks() {
        let tasks = order(&[":a", ":b", ":c"]);

        // Multi-node cycle
        let cycle_edges = vec![
            (":a".to_string(), ":b".to_string()),
            (":b".to_string(), ":c".to_string()),
            (":c".to_string(), ":a".to_string()),
        ];
        let err = generate_pairwise_task_orders(&tasks, &cycle_edges).unwrap_err();
        assert!(err.to_string().contains("cycle"), "unexpected error: {err}");

        // Self-loop
        let self_loop = vec![(":a".to_string(), ":a".to_string())];
        let err_self = generate_pairwise_task_orders(&tasks, &self_loop).unwrap_err();
        assert!(
            err_self.to_string().contains("cycle") || err_self.to_string().contains("self-loop"),
            "unexpected error: {err_self}"
        );

        // Unknown task
        let unknown = vec![(":a".to_string(), ":missing".to_string())];
        let err_unknown = generate_pairwise_task_orders(&tasks, &unknown).unwrap_err();
        assert!(
            err_unknown.to_string().contains("unknown task"),
            "unexpected error: {err_unknown}"
        );
    }

    #[test]
    fn select_next_pairwise_seed_maximizes_new_pairs_and_skips_used_seeds() {
        let tasks = order(&[":c", ":a", ":b", ":d"]);
        let mut covered = BTreeSet::new();
        // Cover forward alphabetical order first
        record_pairs_from_order(&order(&[":a", ":b", ":c", ":d"]), &mut covered);

        let mut used = BTreeSet::new();
        let (seed1, order1) = select_next_pairwise_seed(&tasks, &covered, &used, 0).unwrap();
        assert_eq!(order1.len(), 4);
        assert!(has_uncovered_pair(&order1, &covered));

        // Verify exact SplitMix64 match
        let mut canonical = order(&[":a", ":b", ":c", ":d"]);
        canonical.sort();
        let mut rng = SplitMix64::new(seed1);
        let mut keyed: Vec<(u64, String)> =
            canonical.into_iter().map(|t| (rng.next_u64(), t)).collect();
        keyed.sort();
        let expected: Vec<String> = keyed.into_iter().map(|(_, t)| t).collect();
        assert_eq!(order1, expected);

        used.insert(seed1);
        let (seed2, _) = select_next_pairwise_seed(&tasks, &covered, &used, 0).unwrap();
        assert_ne!(seed1, seed2);

        // Once all pairs are covered, returns None
        let mut all_covered = BTreeSet::new();
        for a in &tasks {
            for b in &tasks {
                if a != b {
                    all_covered.insert((a.clone(), b.clone()));
                }
            }
        }
        assert!(select_next_pairwise_seed(&tasks, &all_covered, &used, 0).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn run_gradle_check_build_pairwise_covers_pairs_in_fewer_runs_and_detects_conflict() {
        use std::os::unix::fs::PermissionsExt;
        use tempfile::tempdir;

        let dir = tempdir().unwrap();
        let proj = dir.path();
        let gradlew = proj.join("gradlew");

        // Mock gradlew honors `-Prewind.taskOrder=...` when passed; on default run it emits
        // 4 tasks in forward order. Fails whenever `:consume` runs before `:produce`.
        let script = r#"#!/bin/sh
explicit=""
for arg in "$@"; do
  case "$arg" in
    -Prewind.taskOrder=*)
      explicit="${arg#-Prewind.taskOrder=}"
      ;;
  esac
done

mkdir -p build/reports/rewind
if [ -n "$explicit" ]; then
  printf "%s\n" "$explicit" | tr ',' '\n' > build/reports/rewind/task-order.txt
else
  printf ":alpha\n:produce\n:consume\n:omega\n" > build/reports/rewind/task-order.txt
fi

pos_prod=$(grep -n '^:produce$' build/reports/rewind/task-order.txt | cut -d: -f1)
pos_cons=$(grep -n '^:consume$' build/reports/rewind/task-order.txt | cut -d: -f1)
if [ "$pos_cons" -lt "$pos_prod" ]; then
  echo "Task :consume FAILED: missing output from :produce" >&2
  exit 1
fi
exit 0
"#;
        fs::write(&gradlew, script).unwrap();
        let mut perms = fs::metadata(&gradlew).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&gradlew, perms).unwrap();

        let params = GradleCheckBuildParams {
            project_dir: proj.to_string_lossy().to_string(),
            tasks: vec!["build".to_string()],
            seeds: 20,
            base_seed: 0,
            gradle_args: Vec::new(),
            output_files: Vec::new(),
            stop_on_conflict: Some(false),
            pairwise: true,
            parallel_clones: false,
            jobs: None,
            ..Default::default()
        };

        let report = run_gradle_check_build(&params).unwrap();
        // 4 unconstrained tasks -> forward run (base_seed) + reverse pairwise order = 2 runs total!
        assert_eq!(report.total_seeds, 2);
        assert_eq!(report.passed, 1);
        assert_eq!(report.failed, 1);
        assert_eq!(report.unique_task_orders, 2);
        assert!(
            report.conflicting_task_pairs.contains(&ConflictingTaskPair {
                earlier_in_pass: ":produce".to_string(),
                later_in_pass: ":consume".to_string(),
                pass_count: 1,
                fail_count: 1,
                ..Default::default()
            }),
            "expected (:produce -> :consume) in {:?}",
            report.conflicting_task_pairs
        );
    }

    #[test]
    fn pairwise_task_orders_handles_adversarial_dag_without_stalling() {
        // Adversarial DAG: :1 -> :0 and :2 -> :3.
        // Verify all independent pairs are covered in both orders and all edges respected.
        let tasks = order(&[":0", ":1", ":2", ":3"]);
        let edges = vec![
            (":1".to_string(), ":0".to_string()),
            (":2".to_string(), ":3".to_string()),
        ];
        let schedules = generate_pairwise_task_orders(&tasks, &edges).unwrap();
        let mut covered = BTreeSet::new();
        for sched in &schedules {
            let pos = index_map(sched);
            assert!(pos[":1"] < pos[":0"]);
            assert!(pos[":2"] < pos[":3"]);
            record_pairs_from_order(sched, &mut covered);
        }
        // Independent pairs: (0,2), (0,3), (1,2), (1,3) in both directions = 8 ordered pairs.
        for (a, b) in [
            (":0", ":2"),
            (":2", ":0"),
            (":0", ":3"),
            (":3", ":0"),
            (":1", ":2"),
            (":2", ":1"),
            (":1", ":3"),
            (":3", ":1"),
        ] {
            assert!(
                covered.contains(&(a.to_string(), b.to_string())),
                "missing pair ({a}, {b}) in {schedules:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn run_gradle_check_build_pairwise_and_parallel_clones_compose_cleanly() {
        use std::os::unix::fs::PermissionsExt;
        use tempfile::tempdir;

        let _tmp_guard = PARALLEL_CLONE_TMP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempdir().unwrap();
        let proj = dir.path();
        let gradlew = proj.join("gradlew");

        let script = r#"#!/bin/sh
explicit=""
for arg in "$@"; do
  case "$arg" in
    -Prewind.taskOrder=*)
      explicit="${arg#-Prewind.taskOrder=}"
      ;;
  esac
done

mkdir -p build/reports/rewind build/out
if [ -n "$explicit" ]; then
  printf "%s\n" "$explicit" | tr ',' '\n' > build/reports/rewind/task-order.txt
else
  printf ":t1\n:t2\n:t3\n" > build/reports/rewind/task-order.txt
fi
printf "done" > build/out/result.txt
exit 0
"#;
        fs::write(&gradlew, script).unwrap();
        let mut perms = fs::metadata(&gradlew).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&gradlew, perms).unwrap();

        let params = GradleCheckBuildParams {
            project_dir: proj.to_string_lossy().to_string(),
            tasks: vec!["build".to_string()],
            seeds: 10,
            base_seed: 0,
            gradle_args: Vec::new(),
            output_files: vec!["build/out/result.txt".to_string()],
            stop_on_conflict: Some(false),
            pairwise: true,
            parallel_clones: true,
            jobs: Some(2),
            ..Default::default()
        };

        let report = run_gradle_check_build(&params).unwrap();
        assert_eq!(report.total_seeds, 2);
        assert_eq!(report.passed, 2);
        assert_eq!(report.failed, 0);
        assert_eq!(report.output_variants, 1);
        assert_eq!(report.unique_task_orders, 2);
        assert!(!proj.join("build").exists());
    }

    #[cfg(unix)]
    static PARALLEL_CLONE_TMP_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[cfg(unix)]
    #[test]
    fn run_gradle_check_build_parallel_clones_isolates_workspaces_and_cleans_up() {
        use std::os::unix::fs::PermissionsExt;
        use tempfile::tempdir;

        let _tmp_guard = PARALLEL_CLONE_TMP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempdir().unwrap();
        let proj = dir.path();
        let gradlew = proj.join("gradlew");

        // Record pwd into build/out/pwd.txt to prove each seed ran in a separate clone (not proj),
        // and fail on odd seeds so we verify output hashing + conflict detection across clones.
        let script = r#"#!/bin/sh
seed=0
for arg in "$@"; do
  case "$arg" in
    -Prewind.taskOrderSeed=*)
      seed="${arg#-Prewind.taskOrderSeed=}"
      ;;
  esac
done

mkdir -p build/reports/rewind build/out
pwd > build/out/workdir.txt
if [ $((seed % 2)) -eq 0 ]; then
  printf ":gen\n:use\n" > build/reports/rewind/task-order.txt
  printf "ok-%s" "$seed" > build/out/artifact.txt
  exit 0
else
  printf ":use\n:gen\n" > build/reports/rewind/task-order.txt
  printf "bad-%s" "$seed" > build/out/artifact.txt
  echo "conflict on seed $seed" >&2
  exit 1
fi
"#;
        fs::write(&gradlew, script).unwrap();
        let mut perms = fs::metadata(&gradlew).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&gradlew, perms).unwrap();

        let params = GradleCheckBuildParams {
            project_dir: proj.to_string_lossy().to_string(),
            tasks: vec!["check".to_string()],
            seeds: 4,
            base_seed: 100,
            gradle_args: Vec::new(),
            output_files: vec!["build/out/artifact.txt".to_string()],
            stop_on_conflict: Some(true),
            pairwise: false,
            parallel_clones: true,
            jobs: Some(2),
            ..Default::default()
        };

        let report = run_gradle_check_build(&params).unwrap();
        // Wave 1 runs seeds 100 and 101 in parallel and detects pass/fail + output conflict,
        // stopping before Wave 2 (seeds 102, 103).
        assert_eq!(report.total_seeds, 2);
        assert_eq!(report.passed, 1);
        assert_eq!(report.failed, 1);
        assert_eq!(report.output_variants, 2);
        assert_eq!(report.first_passing.as_ref().unwrap().seed, 100);
        assert_eq!(report.first_failure.as_ref().unwrap().seed, 101);
        assert_eq!(
            report.conflicting_task_pairs,
            vec![ConflictingTaskPair {
                earlier_in_pass: ":gen".to_string(),
                later_in_pass: ":use".to_string(),
                pass_count: 1,
                fail_count: 1,
                ..Default::default()
            }]
        );

        // Original project_dir must remain untouched (no build/ created in proj).
        assert!(!proj.join("build").exists());

        // Zero leftover temp clone directories for this process.
        let pid_prefix = format!("rewind-gradle-clones-{}-", std::process::id());
        let leftovers: Vec<_> = fs::read_dir(std::env::temp_dir())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with(&pid_prefix))
            .collect();
        assert!(
            leftovers.is_empty(),
            "expected zero leftover temp clone directories, found {leftovers:?}"
        );
    }

    #[test]
    fn diagnose_with_log_classifies_infra_and_abi_signatures() {
        use crate::log_signatures::SignatureCategory;
        use tempfile::tempdir;

        let dir = tempdir().unwrap();
        let proj = dir.path();
        let report_dir = proj.join("build/reports/rewind");
        fs::create_dir_all(&report_dir).unwrap();

        let report_json = json!({
            "schemaVersion": "rewind-diagnose/v1",
            "status": "failed",
            "kind": "build_failure",
            "executedTasks": [":app:test"],
            "failedTasks": [
                {
                    "taskPath": ":app:compileJava",
                    "failureType": "java.lang.NoSuchMethodError",
                    "message": "java.lang.NoSuchMethodError: 'void com.example.Helper.run()'"
                }
            ],
            "failedTests": []
        });
        fs::write(
            report_dir.join("failure-report.json"),
            serde_json::to_string_pretty(&report_json).unwrap(),
        )
        .unwrap();

        let log_file = proj.join("custom-build.log");
        fs::write(
            &log_file,
            "FAILURE: Build failed with an exception.\nTimeout waiting to lock artifact cache.\n",
        )
        .unwrap();

        let report = run_gradle_diagnose_with_log(
            &GradleDiagnoseParams {
                project_dir: Some(proj.to_string_lossy().into_owned()),
                report_path: None,
                max_stack_frames: 15,
            },
            Some(&log_file),
        )
        .unwrap();

        assert_eq!(report.failure_classifications.len(), 2);
        assert_eq!(report.failure_classifications[0].id, "gradle_lock_timeout");
        assert_eq!(
            report.failure_classifications[0].category,
            SignatureCategory::Infra
        );
        assert_eq!(
            report.failure_classifications[1].id,
            "classpath_abi_linkage"
        );
        assert_eq!(
            report.failure_classifications[1].category,
            SignatureCategory::Code
        );

        assert!(report
            .next_actions
            .iter()
            .any(|a| a.tool == "rewind_why_failed"));
        assert!(report.next_actions.iter().any(|a| a.tool == "gradle_cli"));
        assert!(report
            .next_actions
            .iter()
            .any(|a| a.tool == "rewind_audit_classpath"));
    }

    #[test]
    fn diagnose_reads_default_build_log_when_log_path_is_none() {
        use tempfile::tempdir;

        let dir = tempdir().unwrap();
        let proj = dir.path();
        let report_dir = proj.join("build/reports/rewind");
        fs::create_dir_all(&report_dir).unwrap();
        fs::write(
            report_dir.join("build.log"),
            "Gradle build daemon disappeared unexpectedly\n",
        )
        .unwrap();

        let report = run_gradle_diagnose(&GradleDiagnoseParams {
            project_dir: Some(proj.to_string_lossy().into_owned()),
            report_path: None,
            max_stack_frames: 15,
        })
        .unwrap();

        assert_eq!(report.status, "failed");
        assert_eq!(report.kind.as_deref(), Some("infra_failure"));
        assert_eq!(report.failure_classifications.len(), 1);
        assert_eq!(
            report.failure_classifications[0].id,
            "gradle_daemon_disappeared"
        );
        assert_eq!(report.next_actions.len(), 1);
        assert_eq!(report.next_actions[0].tool, "gradle_cli");
    }

    fn diagnose_dir_with_log(
        report: Option<serde_json::Value>,
        log: &str,
    ) -> (tempfile::TempDir, GradleDiagnoseReport) {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path();
        if let Some(r) = report {
            let report_dir = proj.join("build/reports/rewind");
            fs::create_dir_all(&report_dir).unwrap();
            fs::write(report_dir.join("failure-report.json"), r.to_string()).unwrap();
        }
        let log_file = proj.join("console.log");
        fs::write(&log_file, log).unwrap();
        let rep = run_gradle_diagnose_with_log(
            &GradleDiagnoseParams {
                project_dir: Some(proj.to_string_lossy().into_owned()),
                report_path: None,
                max_stack_frames: 15,
            },
            Some(&log_file),
        )
        .unwrap();
        (dir, rep)
    }

    #[test]
    fn diagnose_reports_nested_root_cause_where_and_why_failed_next_action() {
        // Shape of a real dev.rewind.diagnose report (LMAX disruptor, Gradle 8.10): the
        // concrete cause is nested under the TaskExecutionException wrapper.
        let report = json!({
            "schemaVersion": "rewind-diagnose/v1",
            "status": "failed",
            "kind": "task_failure",
            "executedTasks": [":verifyBuildInfo"],
            "failedTasks": [{
                "taskPath": ":verifyBuildInfo",
                "failures": [{
                    "message": "Execution failed for task ':verifyBuildInfo'.",
                    "description": "org.gradle.api.tasks.TaskExecutionException: Execution failed for task ':verifyBuildInfo'.\n\tat org.gradle.Foo.bar(Foo.java:1)",
                    "causes": [{
                        "message": "Cannot read build info: /w/build/geninfo/build-info.properties (No such file or directory)",
                        "description": "org.gradle.api.GradleException: Cannot read build info\n\tat a.B.c(B.java:2)",
                        "causes": []
                    }]
                }]
            }],
            "failedTests": []
        });
        let log = "> Task :verifyBuildInfo FAILED\n\nFAILURE: Build failed with an exception.\n\n* Where:\nScript '/w/inject.gradle' line: 16\n\n* What went wrong:\nExecution failed for task ':verifyBuildInfo'.\n> Cannot read build info: /w/build/geninfo/build-info.properties (No such file or directory)\n\n* Try:\n> Run with --stacktrace option to get the stack trace.\n\nBUILD FAILED in 9s\n";
        let (_d, rep) = diagnose_dir_with_log(Some(report.clone()), log);
        assert_eq!(rep.status, "failed");
        let t = &rep.failed_tasks[0];
        let cause = "Cannot read build info: /w/build/geninfo/build-info.properties (No such file or directory)";
        assert_eq!(t.message.as_deref(), Some(cause));
        assert_eq!(t.root_cause.as_deref(), Some(cause));
        assert_eq!(
            t.wrapper_message.as_deref(),
            Some("Execution failed for task ':verifyBuildInfo'.")
        );
        assert_eq!(t.root_cause_kind.as_deref(), Some("missing_file"));
        assert_eq!(
            t.where_location.as_ref().map(|w| w.display()),
            Some("/w/inject.gradle:16".to_string())
        );
        assert_eq!(rep.next_actions.len(), 2);
        assert_eq!(rep.next_actions[1].tool, "rewind_gradle_check_build");
        assert_eq!(rep.next_actions[0].tool, "rewind_why_failed");
        assert!(rep.next_actions[0].args["log"]
            .as_str()
            .unwrap()
            .ends_with("console.log"));
        let v = serde_json::to_value(&rep).unwrap();
        assert_eq!(v["failed_tasks"][0]["where"]["line"], 16);
        assert_eq!(v["failed_tasks"][0]["root_cause"], cause);

        // Without the log the report alone still yields the concrete cause (no `where`).
        let dir = tempfile::tempdir().unwrap();
        let rd = dir.path().join("build/reports/rewind");
        fs::create_dir_all(&rd).unwrap();
        fs::write(rd.join("failure-report.json"), report.to_string()).unwrap();
        let rep = run_gradle_diagnose(&GradleDiagnoseParams {
            project_dir: Some(dir.path().to_string_lossy().into_owned()),
            report_path: None,
            max_stack_frames: 15,
        })
        .unwrap();
        assert_eq!(rep.failed_tasks[0].root_cause.as_deref(), Some(cause));
        assert!(rep.failed_tasks[0].where_location.is_none());
    }

    #[test]
    fn diagnose_log_only_configuration_failure_is_failed_not_no_failures_found() {
        let log = "\nFAILURE: Build failed with an exception.\n\n* Where:\nBuild file '/w/app/build.gradle' line: 42\n\n* What went wrong:\nA problem occurred evaluating root project 'app'.\n> Could not get unknown property 'releaseVersion' for root project 'app' of type org.gradle.api.Project.\n\n* Try:\n> Run with --stacktrace option to get the stack trace.\n\nBUILD FAILED in 1s\n";
        let (_d, rep) = diagnose_dir_with_log(None, log);
        assert!(!rep.report_found);
        assert_eq!(rep.status, "failed");
        assert_eq!(rep.kind.as_deref(), Some("configuration_failure"));
        assert!(rep.failed_tasks.is_empty());
        assert_eq!(rep.log_failures.len(), 1);
        assert_eq!(rep.log_failures[0].kind, "script_evaluation");
        assert_eq!(rep.next_actions[0].tool, "fix_build_script");
        assert!(rep.next_actions[0].reason.contains("/w/app/build.gradle:42"));
        assert!(rep
            .next_actions
            .iter()
            .all(|a| a.tool != "rewind_gradle_check_build"));
    }

    const HEALTHY_TRAP_LOG: &str = "> Task :compileKotlin\nw: file:///w/app/src/main/kotlin/ErrorMapper.kt:12:5 Parameter 'error' is never used\n> Task :test\nMetaspaceUsageTest > reportsMetaspace() PASSED\nLatencyTest > p99 percentile under 5ms PASSED\nRetryTest > logs \"Could not resolve host, retrying\" PASSED\nOutOfMemoryErrorHandlerTest > handles java.lang.OutOfMemoryError: Java heap space PASSED\nConnectionTest > Connection refused is retried PASSED\n> Task :jmh\nResult \"Bench.run\": 99.9th percentile 12.3 ns/op\nBUILD SUCCESSFUL in 12s\n7 actionable tasks: 7 executed\n";

    #[test]
    fn diagnose_failed_logs_without_report_are_failures_and_passing_logs_are_not() {
        // Dependency that does not exist: failure with the coordinate, not an HTTP error.
        let baddep = "> Task :compileJava FAILED\n\nFAILURE: Build failed with an exception.\n\n* What went wrong:\nExecution failed for task ':compileJava'.\n> Could not resolve all files for configuration ':compileClasspath'.\n   > Could not find com.example:does-not-exist:1.2.3.\n     Searched in the following locations:\n       - https://repo.maven.apache.org/maven2/com/example/does-not-exist/1.2.3/does-not-exist-1.2.3.pom\n     Required by:\n         root project :\n\n* Try:\n> Run with --stacktrace option to get the stack trace.\n\nBUILD FAILED in 2s\n";
        let (_d, rep) = diagnose_dir_with_log(None, baddep);
        assert_eq!(rep.status, "failed");
        assert_eq!(rep.failed_tasks[0].task_path, ":compileJava");
        assert_eq!(
            rep.failed_tasks[0].root_cause_kind.as_deref(),
            Some("dependency_not_found")
        );
        assert_eq!(
            rep.failed_tasks[0].root_cause.as_deref(),
            Some("Could not find com.example:does-not-exist:1.2.3.")
        );
        assert!(
            rep.failure_classifications
                .iter()
                .all(|c| c.category != crate::log_signatures::SignatureCategory::Infra),
            "{:?}",
            rep.failure_classifications
        );
        let dep = rep
            .next_actions
            .iter()
            .find(|a| a.tool == "check_dependency")
            .expect("check_dependency action");
        assert_eq!(dep.args["coordinate"], "com.example:does-not-exist:1.2.3");
        assert_eq!(dep.args["configuration"], ":compileClasspath");
        assert!(dep.args["searched_locations"][0]
            .as_str()
            .unwrap()
            .starts_with("https://repo.maven.apache.org/"));
        assert!(rep.evidence.iter().any(|e| e.contains("no failure-report.json")));

        // A passing log full of trap words yields nothing.
        let (_d, rep) = diagnose_dir_with_log(None, HEALTHY_TRAP_LOG);
        assert_eq!(rep.status, "no_failures_found");
        assert!(rep.failure_classifications.is_empty(), "{:?}", rep.failure_classifications);
        assert!(rep.kind.is_none());

        // The same trap lines inside a FAILED build are not reported as the cause.
        let failed_with_traps = format!(
            "{}CounterTest > increments() FAILED\n    java.lang.AssertionError: expected:<2> but was:<1>\n> Task :test FAILED\n\nFAILURE: Build failed with an exception.\n\n* What went wrong:\nExecution failed for task ':test'.\n> There were failing tests. See the report at: file:///w/build/reports/tests/test/index.html\n\nBUILD FAILED in 4s\n",
            HEALTHY_TRAP_LOG.replace("BUILD SUCCESSFUL in 12s\n7 actionable tasks: 7 executed\n", "")
        );
        let (_d, rep) = diagnose_dir_with_log(None, &failed_with_traps);
        assert_eq!(rep.status, "failed");
        for trap in [
            "jvm_out_of_memory",
            "dependency_resolve_http_error",
            "network_connection_error",
            "statistical_assertion",
            "kotlin_compilation_error",
        ] {
            assert!(
                rep.failure_classifications.iter().all(|c| c.id != trap),
                "trap {trap} reported: {:?}",
                rep.failure_classifications
            );
        }

        // Report says passed (or is stale) but the log shows BUILD FAILED: the log wins.
        let (_d, rep) = diagnose_dir_with_log(
            Some(json!({"status": "passed", "failedTasks": [], "failedTests": []})),
            "> Task :app:run FAILED\n\nBUILD FAILED in 1s\n",
        );
        assert_eq!(rep.status, "failed");
        assert_eq!(rep.failed_tasks.len(), 1);
        assert_eq!(rep.failed_tasks[0].task_path, ":app:run");
        assert!(rep.evidence.iter().any(|e| e.contains("the log wins")), "{:?}", rep.evidence);
    }

    #[test]
    fn diagnose_compile_failure_points_at_first_compiler_error_not_check_build() {
        let log = "> Task :core:compileJava FAILED\n/w/core/src/main/java/a/B.java:17: error: incompatible types: String cannot be converted to int\n        int x = \"s\";\n                ^\n1 error\n\nFAILURE: Build failed with an exception.\n\n* What went wrong:\nExecution failed for task ':core:compileJava'.\n> Compilation failed; see the compiler error output for details.\n\nBUILD FAILED in 3s\n";
        let (_d, rep) = diagnose_dir_with_log(None, log);
        assert_eq!(rep.status, "failed");
        assert_eq!(rep.failed_tasks.len(), 1);
        let t = &rep.failed_tasks[0];
        assert_eq!(t.task_path, ":core:compileJava");
        assert_eq!(t.root_cause_kind.as_deref(), Some("compilation"));
        assert_eq!(
            t.root_cause.as_deref(),
            Some("/w/core/src/main/java/a/B.java:17: incompatible types: String cannot be converted to int")
        );
        assert!(rep
            .next_actions
            .iter()
            .all(|a| a.tool != "rewind_gradle_check_build"));
        assert_eq!(rep.next_actions[0].tool, "fix_compile_error");
        assert_eq!(rep.next_actions[0].args["line"], 17);
    }

    #[test]
    fn diagnose_log_only_extracts_failed_test_fqcn_and_check_next_action() {
        let log = "> Task :test\n\nCounterTest > counterBuggy() FAILED\n    java.lang.AssertionError: expected:<2> but was:<1>\n        at org.junit.jupiter.api.AssertionUtils.fail(AssertionUtils.java:55)\n        at app//dev.rewind.examples.CounterTest.counterBuggy(CounterTest.java:42)\n\n> Task :test FAILED\n\nFAILURE: Build failed with an exception.\n\n* What went wrong:\nExecution failed for task ':test'.\n> There were failing tests. See the report at: file:///w/build/reports/tests/test/index.html\n\nBUILD FAILED in 3s\n";
        let (_d, rep) = diagnose_dir_with_log(None, log);
        assert_eq!(rep.status, "failed");
        assert_eq!(rep.kind.as_deref(), Some("test_failure"));
        assert_eq!(rep.failed_tests.len(), 1);
        let ft = &rep.failed_tests[0];
        assert_eq!(ft.class_name, "dev.rewind.examples.CounterTest");
        assert_eq!(ft.method_name, "counterBuggy");
        assert_eq!(ft.task_path.as_deref(), Some(":test"));
        assert_eq!(ft.failure_type.as_deref(), Some("java.lang.AssertionError"));
        assert_eq!(ft.message.as_deref(), Some("expected:<2> but was:<1>"));
        assert!(ft.stack_trace.is_some());
        assert_eq!(rep.next_actions[0].tool, "rewind_check");
        assert_eq!(
            rep.next_actions[0].args["target"],
            "dev.rewind.examples.CounterTest#counterBuggy"
        );
        assert_eq!(rep.next_actions[0].args["gradle_task"], ":test");
    }

    #[test]
    fn diagnose_log_only_compile_error_is_distinct_compilation_failure() {
        let gradle_compile_log = "> Task :core:compileJava FAILED\n/w/core/src/main/java/a/B.java:17: error: incompatible types: String cannot be converted to int\n        int x = \"s\";\n                ^\n1 error\n\nFAILURE: Build failed with an exception.\n\n* What went wrong:\nExecution failed for task ':core:compileJava'.\n> Compilation failed; see the compiler error output for details.\n\nBUILD FAILED in 3s\n";
        let (_d, rep) = diagnose_dir_with_log(None, gradle_compile_log);
        assert_eq!(rep.status, "failed");
        assert_eq!(rep.kind.as_deref(), Some("compilation_failure"));
        assert_eq!(rep.next_actions[0].tool, "fix_compile_error");
        assert!(rep
            .next_actions
            .iter()
            .all(|a| a.tool != "rewind_why_failed" && a.tool != "rewind_gradle_check_build"));

        let raw_javac_log = "/w/core/src/main/java/a/B.java:21: error: cannot find symbol\n  symbol:   variable missing\n";
        let (_d, raw_rep) = diagnose_dir_with_log(None, raw_javac_log);
        assert_eq!(raw_rep.status, "failed");
        assert_eq!(raw_rep.kind.as_deref(), Some("compilation_failure"));
        assert!(raw_rep.failed_tasks.is_empty());
        assert_eq!(raw_rep.next_actions[0].tool, "fix_compile_error");
        assert_eq!(
            raw_rep.next_actions[0].args["file"],
            "/w/core/src/main/java/a/B.java"
        );
        assert_eq!(raw_rep.next_actions[0].args["line"], 21);
        assert!(raw_rep
            .next_actions
            .iter()
            .all(|a| a.tool != "rewind_why_failed"));
    }

    #[test]
    fn diagnose_log_only_task_failure_carries_log_and_never_self_loops() {
        let task_log = "> Task :app:generateConfig FAILED\n\nFAILURE: Build failed with an exception.\n\n* What went wrong:\nExecution failed for task ':app:generateConfig'.\n> Cannot read template /w/build/gen/schema.json (No such file or directory)\n\nBUILD FAILED in 1s\n";
        let (dir, rep) = diagnose_dir_with_log(None, task_log);
        let expected_log = dir.path().join("console.log").to_string_lossy().into_owned();
        assert_eq!(rep.status, "failed");
        assert_eq!(rep.kind.as_deref(), Some("build_failure"));
        let why_actions: Vec<&DiagnoseNextAction> = rep
            .next_actions
            .iter()
            .filter(|a| a.tool == "rewind_why_failed")
            .collect();
        assert!(!why_actions.is_empty(), "{:?}", rep.next_actions);
        for action in why_actions {
            assert_eq!(action.args["log"], expected_log);
        }
        assert!(rep.next_actions.iter().any(|a| {
            a.tool == "rewind_gradle_check_build"
                && a.args["tasks"] == json!([":app:generateConfig"])
        }));
        assert!(rep
            .next_actions
            .iter()
            .all(|a| a.tool != "rewind_gradle_diagnose"));

        let sig_only_log = "FAILURE: Build failed with an exception.\n\n* What went wrong:\nExecution failed.\n> Compilation failed during custom script\n\nBUILD FAILED in 1s\n";
        let (sig_dir, sig_rep) = diagnose_dir_with_log(None, sig_only_log);
        let expected_sig_log = sig_dir
            .path()
            .join("console.log")
            .to_string_lossy()
            .into_owned();
        let sig_why: Vec<&DiagnoseNextAction> = sig_rep
            .next_actions
            .iter()
            .filter(|a| a.tool == "rewind_why_failed")
            .collect();
        assert!(!sig_why.is_empty(), "{:?}", sig_rep.next_actions);
        for action in sig_why {
            assert_eq!(action.args["log"], expected_sig_log);
        }
        assert!(sig_rep
            .next_actions
            .iter()
            .all(|a| a.tool != "rewind_gradle_diagnose"));
    }

    /// Like `diagnose_dir_with_log`, plus extra files (JUnit XML) relative to the project.
    fn diagnose_dir_with_files(
        report: Option<serde_json::Value>,
        log: &str,
        files: &[(&str, &str)],
        max_stack_frames: usize,
    ) -> (tempfile::TempDir, GradleDiagnoseReport) {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path();
        if let Some(r) = report {
            let report_dir = proj.join("build/reports/rewind");
            fs::create_dir_all(&report_dir).unwrap();
            fs::write(report_dir.join("failure-report.json"), r.to_string()).unwrap();
        }
        for (rel, body) in files {
            let p = proj.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, body).unwrap();
        }
        let log_file = proj.join("console.log");
        fs::write(&log_file, log).unwrap();
        let rep = run_gradle_diagnose_with_log(
            &GradleDiagnoseParams {
                project_dir: Some(proj.to_string_lossy().into_owned()),
                report_path: None,
                max_stack_frames,
            },
            Some(&log_file),
        )
        .unwrap();
        (dir, rep)
    }

    /// Trimmed from a real disruptor `:injTest` run with `maxHeapSize = "32m"` (Gradle 8.10).
    fn t_oom_report() -> serde_json::Value {
        json!({
            "schemaVersion": "rewind-diagnose/v1",
            "status": "failed",
            "kind": "task_failure",
            "executedTasks": [":compileInjTestJava", ":injTestClasses", ":injTest"],
            "failedTasks": [{
                "taskPath": ":injTest",
                "durationMs": 479,
                "failures": [{
                    "message": "Execution failed for task ':injTest'.",
                    "causes": [{
                        "message": "There were failing tests. See the report at: file:///w/build/reports/tests/injTest/index.html",
                        "causes": []
                    }]
                }]
            }],
            "failedTests": [],
            "crashDiagnostics": null,
            "processLedger": [{
                "taskPath": ":injTest",
                "taskType": "Test",
                "argv": ["java", "-Xmx32m", "-Dfile.encoding=UTF-8", "-ea"],
                "exitCode": null,
                "signal": null,
                "failed": true,
                "durationMs": 479,
                "stderrTail": ["Execution failed for task ':injTest'."]
            }],
            "hangAnalysis": null
        })
    }

    const T_OOM_LOG: &str = "> Task :injTest FAILED\n[rewind-diagnose] Failure report: file:///w/build/reports/rewind/failure-report.json\n\nFAILURE: Build failed with an exception.\n\n* What went wrong:\nExecution failed for task ':injTest'.\n> There were failing tests. See the report at: file:///w/build/reports/tests/injTest/index.html\n\nBUILD FAILED in 4s\n";

    fn executor_xml(trace: &str) -> String {
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<testsuite name=\"Gradle Test Executor 1\" tests=\"1\" failures=\"1\">\n  <testcase name=\"failed to execute tests\" classname=\"Gradle Test Executor 1\" time=\"0.0\">\n    <failure message=\"org.gradle.api.internal.tasks.testing.TestSuiteExecutionException: Could not complete execution for Gradle Test Executor 1.\" type=\"org.gradle.api.internal.tasks.testing.TestSuiteExecutionException\">{trace}</failure>\n  </testcase>\n</testsuite>\n"
        )
    }

    #[test]
    fn diagnose_failing_tests_without_any_test_result_names_missing_results_and_heap() {
        // The t-oom replay: report + log, but the JUnit XML is gone (no pseudo-test either).
        let (_d, rep) = diagnose_dir_with_files(Some(t_oom_report()), T_OOM_LOG, &[], 15);
        assert_eq!(rep.status, "failed");
        assert_eq!(rep.kind.as_deref(), Some("test_results_missing"));
        let t = &rep.failed_tasks[0];
        assert_eq!(t.root_cause_kind.as_deref(), Some("test_results_missing"));
        let rc = t.root_cause.as_deref().unwrap();
        assert!(rc.contains(":injTest reported failing tests, but no failing test was recorded"), "{rc}");
        assert!(rc.contains("-Xmx32m"), "{rc}");
        assert!(rc.contains("/w/build/reports/tests/injTest/index.html"), "{rc}");
        assert_eq!(rep.next_actions.len(), 1, "{:?}", rep.next_actions);
        assert_eq!(rep.next_actions[0].tool, "inspect_worker_crash");
        assert_eq!(rep.next_actions[0].args["task"], ":injTest");
        assert!(rep.next_actions[0].reason.contains("--info"));
        assert!(rep.next_actions.iter().all(|a| a.tool != "rewind_gradle_check_build"));
    }

    #[test]
    fn diagnose_test_executor_pseudo_test_is_a_worker_crash_not_a_check_target() {
        let frames: String = (0..40)
            .map(|i| format!("\tat org.gradle.Worker.m{i}(Worker.java:{i})\n"))
            .collect();
        let bare = format!("org.gradle.api.internal.tasks.testing.TestSuiteExecutionException: Could not complete execution for Gradle Test Executor 1.\n{frames}");
        let (_d, rep) = diagnose_dir_with_files(
            Some(t_oom_report()),
            T_OOM_LOG,
            &[("build/test-results/injTest/TEST-Gradle Test Executor 1.xml", &executor_xml(&bare))],
            15,
        );
        assert_eq!(rep.status, "failed");
        assert_eq!(rep.kind.as_deref(), Some("test_worker_crash"));
        assert!(rep.failed_tests.is_empty(), "the pseudo-test is not a failed test");
        assert!(rep.next_actions.iter().all(|a| a.tool != "rewind_check"));
        let t = &rep.failed_tasks[0];
        assert_eq!(t.task_path, ":injTest");
        assert_eq!(t.root_cause_kind.as_deref(), Some("test_worker_crash"));
        assert!(t.root_cause.as_deref().unwrap().contains("terminated abnormally"), "{:?}", t.root_cause);
        let we = t.worker_exit.as_ref().unwrap();
        assert_eq!(we.jvm_args, vec!["-Xmx32m".to_string()]);
        assert_eq!(we.test_report.as_deref(), Some("/w/build/reports/tests/injTest/index.html"));
        let first = &rep.next_actions[0];
        assert_eq!(first.tool, "inspect_worker_crash");
        assert!(first.reason.contains("maxHeapSize/jvmArgs"), "{}", first.reason);
        assert!(first.reason.contains("-Xmx32m"));
        assert!(first.reason.contains("/w/build/reports/tests/injTest/index.html"));

        // An OutOfMemoryError below the frame cut survives truncation and becomes the cause.
        let oom = format!("{bare}Caused by: java.lang.OutOfMemoryError: Java heap space\n\tat injtest.Hog.fill(Hog.java:9)\n\tat injtest.Hog.run(Hog.java:4)\n\t... 30 more\n");
        let (_d, rep) = diagnose_dir_with_files(
            Some(t_oom_report()),
            T_OOM_LOG,
            &[("build/test-results/injTest/TEST-Gradle Test Executor 1.xml", &executor_xml(&oom))],
            15,
        );
        let t = &rep.failed_tasks[0];
        assert_eq!(
            t.root_cause.as_deref(),
            Some("test worker JVM of :injTest failed: java.lang.OutOfMemoryError: Java heap space")
        );
        assert!(rep.next_actions.iter().all(|a| a.tool != "rewind_check"));
    }

    #[test]
    fn diagnose_sigterm_worker_from_process_ledger_is_the_root_cause() {
        // Trimmed from a disruptor `:compileJava` whose worker daemon was killed after 910 s.
        let report = json!({
            "schemaVersion": "rewind-diagnose/v1",
            "status": "failed",
            "kind": "task_failure",
            "executedTasks": [":compileJava"],
            "failedTasks": [{
                "taskPath": ":compileJava",
                "failures": [{
                    "message": "Execution failed for task ':compileJava'.",
                    "causes": [{
                        "message": "Failed to run Gradle Worker Daemon",
                        "causes": [{
                            "message": "Process 'Gradle Worker Daemon 1' finished with non-zero exit value 143",
                            "causes": []
                        }]
                    }]
                }]
            }],
            "failedTests": [],
            "crashDiagnostics": {"crashKind": "sigterm", "exitCode": 143, "signal": "SIGTERM", "hsErrLogs": [], "hsErrExcerpt": null},
            "processLedger": [{
                "taskPath": ":compileJava",
                "argv": [],
                "exitCode": 143,
                "signal": "SIGTERM",
                "durationMs": 910154,
                "failed": true
            }],
            "hangAnalysis": null
        });
        let log = "> Task :compileJava FAILED\n[rewind-diagnose] Failure report: file:///w/build/reports/rewind/failure-report.json\n\nFAILURE: Build failed with an exception.\n\n* What went wrong:\nExecution failed for task ':compileJava'.\n> Failed to run Gradle Worker Daemon\n   > Process 'Gradle Worker Daemon 1' finished with non-zero exit value 143\n\nBUILD FAILED in 15m 14s\n";
        let (_d, rep) = diagnose_dir_with_log(Some(report), log);
        assert_eq!(rep.kind.as_deref(), Some("worker_crash"));
        let t = &rep.failed_tasks[0];
        assert_eq!(
            t.root_cause.as_deref(),
            Some("Gradle Worker Daemon 1 of :compileJava was terminated by SIGTERM (exit 143) after 910 s")
        );
        assert_eq!(
            t.wrapper_message.as_deref(),
            Some("Process 'Gradle Worker Daemon 1' finished with non-zero exit value 143")
        );
        let we = t.worker_exit.as_ref().unwrap();
        assert_eq!(we.crash_kind.as_deref(), Some("sigterm"));
        assert_eq!(we.duration_ms, Some(910_154));
        assert!(rep.next_actions.iter().all(|a| a.tool != "rewind_gradle_check_build"));
        assert_eq!(rep.next_actions[0].tool, "inspect_worker_crash");
        assert!(rep.next_actions[0].reason.contains("SIGTERM"));
    }

    #[test]
    fn diagnose_names_real_cause_for_compile_dependency_and_stale_config_reports() {
        let compile_report = json!({
            "schemaVersion": "rewind-diagnose/v1",
            "status": "failed",
            "kind": "task_failure",
            "executedTasks": [":compileJava"],
            "failedTasks": [{
                "taskPath": ":compileJava",
                "failures": [{
                    "message": "Execution failed for task ':compileJava'.",
                    "causes": [{"message": "Compilation failed; see the compiler error output for details.", "causes": []}]
                }]
            }],
            "failedTests": []
        });
        // ce: the first compiler error is the cause, not "Compilation failed".
        let ce_log = "> Task :compileJava\n/w/src/main/java/com/lmax/disruptor/RingBuffer.java:252: error: cannot find symbol\n    public long next()  { return sequencer.nextt(); }\n                                          ^\n  symbol:   method nextt()\n  location: variable sequencer of type Sequencer\n1 error\n\n> Task :compileJava FAILED\n[rewind-diagnose] Failure report: file:///w/build/reports/rewind/failure-report.json\n\nFAILURE: Build failed with an exception.\n\n* What went wrong:\nExecution failed for task ':compileJava'.\n> Compilation failed; see the compiler error output for details.\n\nBUILD FAILED in 15s\n";
        let (_d, rep) = diagnose_dir_with_log(Some(compile_report.clone()), ce_log);
        let t = &rep.failed_tasks[0];
        assert_eq!(
            t.root_cause.as_deref(),
            Some("/w/src/main/java/com/lmax/disruptor/RingBuffer.java:252: cannot find symbol (symbol: method nextt())")
        );
        assert!(t.wrapper_message.is_some());
        assert_eq!(rep.next_actions[0].tool, "fix_compile_error");

        // cf: configuration failure next to the previous build's (compile) report.
        let cf_log = "FAILURE: Build failed with an exception.\n\n* Where:\nScript '/w/inject.gradle' line: 133\n\n* What went wrong:\nA problem occurred evaluating script.\n> Could not get unknown property 'releaseSigningKeyId' for root project 'disruptor' of type org.gradle.api.Project.\n\n* Try:\n> Run with --stacktrace option to get the stack trace.\n\nBUILD FAILED in 11s\n";
        let (_d, rep) = diagnose_dir_with_log(Some(compile_report), cf_log);
        assert_eq!(rep.status, "failed");
        assert_eq!(rep.kind.as_deref(), Some("configuration_failure"));
        assert!(rep.failed_tasks.is_empty(), "stale :compileJava reported: {:?}", rep.failed_tasks);
        assert!(rep.evidence.iter().any(|e| e.contains("stale")), "{:?}", rep.evidence);
        assert_eq!(rep.next_actions[0].tool, "fix_build_script");
        assert!(rep.next_actions[0].reason.contains("/w/inject.gradle:133"), "{}", rep.next_actions[0].reason);
        assert!(rep.next_actions[0].reason.contains("releaseSigningKeyId"));

        // bd: the unresolved coordinate, not an HTTP/infra error.
        let bd_report = json!({
            "schemaVersion": "rewind-diagnose/v1",
            "status": "failed",
            "kind": "task_failure",
            "executedTasks": [":compileJava", ":classes", ":compileTestJava"],
            "failedTasks": [{
                "taskPath": ":compileTestJava",
                "failures": [{
                    "message": "Execution failed for task ':compileTestJava'.",
                    "causes": [{
                        "message": "Could not resolve all files for configuration ':testCompileClasspath'.",
                        "causes": [{
                            "message": "Could not find org.hamcrest:hamcrest:99.9.\nSearched in the following locations:\n  - https://repo.maven.apache.org/maven2/org/hamcrest/hamcrest/99.9/hamcrest-99.9.pom\nRequired by:\n    root project :",
                            "causes": []
                        }]
                    }]
                }]
            }],
            "failedTests": []
        });
        let bd_log = "> Task :compileTestJava FAILED\n[rewind-diagnose] Failure report: file:///w/build/reports/rewind/failure-report.json\n\nFAILURE: Build failed with an exception.\n\n* What went wrong:\nExecution failed for task ':compileTestJava'.\n> Could not resolve all files for configuration ':testCompileClasspath'.\n   > Could not find org.hamcrest:hamcrest:99.9.\n     Searched in the following locations:\n       - https://repo.maven.apache.org/maven2/org/hamcrest/hamcrest/99.9/hamcrest-99.9.pom\n     Required by:\n         root project :\n\nBUILD FAILED in 12s\n";
        let (_d, rep) = diagnose_dir_with_log(Some(bd_report), bd_log);
        let t = &rep.failed_tasks[0];
        assert_eq!(t.root_cause.as_deref(), Some("Could not find org.hamcrest:hamcrest:99.9."));
        assert_eq!(t.root_cause_kind.as_deref(), Some("dependency_not_found"));
        assert!(rep
            .failure_classifications
            .iter()
            .all(|m| m.id != "dependency_resolve_http_error"));
        assert_eq!(rep.next_actions[0].tool, "check_dependency");
        assert_eq!(rep.next_actions[0].args["coordinate"], "org.hamcrest:hamcrest:99.9");
    }

    #[test]
    fn diagnose_port_collision_leads_with_port_leak_check_and_names_max_parallel_forks() {
        let report = json!({
            "schemaVersion": "rewind-diagnose/v1",
            "status": "failed",
            "kind": "test_failure",
            "executedTasks": [":injTest"],
            "failedTasks": [{
                "taskPath": ":injTest",
                "failures": [{
                    "message": "Execution failed for task ':injTest'.",
                    "causes": [{"message": "There were failing tests. See the report at: file:///w/build/reports/tests/injTest/index.html", "causes": []}]
                }]
            }],
            "failedTests": [{
                "className": "injtest.PortATest",
                "methodName": "bindsFixedPort",
                "taskPath": ":injTest",
                "message": "Address already in use",
                "failureType": "java.net.BindException"
            }]
        });
        let log = "> Task :injTest\n\nPortATest > bindsFixedPort() FAILED\n    java.net.BindException at PortATest.java:6\n\n2 tests completed, 1 failed\n\n> Task :injTest FAILED\n\nFAILURE: Build failed with an exception.\n\n* What went wrong:\nExecution failed for task ':injTest'.\n> There were failing tests. See the report at: file:///w/build/reports/tests/injTest/index.html\n\nBUILD FAILED in 10s\n";
        let a = "<testsuite name=\"injtest.PortATest\"><testcase name=\"bindsFixedPort()\" classname=\"injtest.PortATest\"><failure message=\"Address already in use\" type=\"java.net.BindException\">java.net.BindException: Address already in use\n\tat injtest.PortATest.bindsFixedPort(PortATest.java:6)</failure></testcase></testsuite>";
        let b = "<testsuite name=\"injtest.PortBTest\"><testcase name=\"bindsFixedPort()\" classname=\"injtest.PortBTest\"/></testsuite>";
        let (_d, rep) = diagnose_dir_with_files(
            Some(report),
            log,
            &[
                ("build/test-results/injTest/TEST-injtest.PortATest.xml", a),
                ("build/test-results/injTest/TEST-injtest.PortBTest.xml", b),
            ],
            15,
        );
        assert_eq!(rep.xml_files_scanned, 2);
        let first = &rep.next_actions[0];
        assert_eq!(first.tool, "rewind_check");
        assert_eq!(first.args["target"], "injtest.PortATest#bindsFixedPort");
        assert_eq!(first.args["detect_port_leaks"], true);
        assert_eq!(first.args["gradle_task"], ":injTest");
        assert!(first.reason.contains("maxParallelForks"), "{}", first.reason);
        assert!(rep
            .failure_classifications
            .iter()
            .flat_map(|m| &m.next_commands)
            .all(|c| !c.contains("--detect-port-leaks") || c.ends_with("-- injtest.PortATest#bindsFixedPort")));
    }

    #[test]
    fn gradle_check_build_params_snapshot_and_vm_offline_compat_and_error_guidance() {
        use crate::jdk_toolchain::{JdkArch, JdkManifest, JdkOs, JdkSpec, JdkVendor, JDK_MANIFEST_FILENAME};
        use crate::snapshot::{SnapshotMode, SnapshotRunConfig};
        use tempfile::tempdir;

        // 1. Legacy JSON omits snapshot + vm_offline and deserializes with defaults.
        let legacy_json = r#"{"project_dir": "/tmp/proj", "tasks": ["check"]}"#;
        let legacy: GradleCheckBuildParams = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(legacy.snapshot, SnapshotRunConfig::default());
        assert!(!legacy.vm_offline);

        // 2. Explicit snapshot + vm_offline JSON deserializes cleanly.
        let full_json = r#"{
            "project_dir": "/tmp/proj",
            "tasks": ["build"],
            "snapshot": {
                "mode": "turbo",
                "criuVm": "my-vm",
                "thresholdSteps": 2,
                "turboPrefixUntilStep": 5,
                "jdkVendor": "temurin",
                "jdkVersion": 21
            },
            "vm_offline": true
        }"#;
        let parsed: GradleCheckBuildParams = serde_json::from_str(full_json).unwrap();
        assert_eq!(parsed.snapshot.mode, SnapshotMode::Turbo);
        assert_eq!(parsed.snapshot.criu_vm.as_deref(), Some("my-vm"));
        assert_eq!(parsed.snapshot.threshold_steps, Some(2));
        assert_eq!(parsed.snapshot.turbo_prefix_until_step, Some(5));
        assert_eq!(parsed.snapshot.jdk_vendor.as_deref(), Some("temurin"));
        assert_eq!(parsed.snapshot.jdk_version, Some(21));
        assert!(parsed.vm_offline);

        // 3. Missing cached JDK yields explicit `rewind jdk-fetch` guidance.
        let tc_root = tempdir().unwrap();
        let missing_err = resolve_jdk_env_for_snapshot(&parsed.snapshot, tc_root.path())
            .unwrap_err()
            .to_string();
        assert!(
            missing_err.contains("rewind setup jdk"),
            "expected rewind setup jdk hint, got: {missing_err}"
        );

        // 4. Present cached JDK injects JAVA_HOME + prepends bin to PATH.
        let spec = JdkSpec::new(
            JdkVendor::Temurin,
            21,
            JdkOs::host_default(),
            JdkArch::host_default(),
        );
        let root_dir = tc_root.path().join(spec.cache_key());
        let bin_dir = root_dir.join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let exe_name = if cfg!(windows) { "java.exe" } else { "java" };
        fs::write(bin_dir.join(exe_name), b"").unwrap();
        let manifest = JdkManifest {
            vendor: spec.vendor,
            version: spec.version,
            os: spec.os,
            arch: spec.arch,
            sha256: "0".repeat(64),
            source_url: "https://example.invalid/jdk.tar.gz".to_string(),
            fetched_at_utc: "2026-01-01T00:00:00Z".to_string(),
        };
        fs::write(
            root_dir.join(JDK_MANIFEST_FILENAME),
            serde_json::to_string(&manifest).unwrap(),
        )
        .unwrap();

        let env = resolve_jdk_env_for_snapshot(&parsed.snapshot, tc_root.path()).unwrap();
        assert_eq!(env[0].0, "JAVA_HOME");
        assert_eq!(PathBuf::from(&env[0].1), root_dir);
        assert_eq!(env[1].0, "PATH");
        assert!(env[1].1.starts_with(&bin_dir.display().to_string()));

        // 5. Offline VM/netns setup error guidance when unavailable on host.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let proj = tempdir().unwrap();
            let gw = proj.path().join("gradlew");
            fs::write(&gw, "#!/bin/sh\nexit 0\n").unwrap();
            let mut perms = fs::metadata(&gw).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&gw, perms).unwrap();

            let offline_params = GradleCheckBuildParams {
                project_dir: proj.path().to_string_lossy().into_owned(),
                tasks: vec!["build".to_string()],
                seeds: 1,
                vm_offline: true,
                ..Default::default()
            };
            if cfg!(target_os = "macos") {
                let err = run_gradle_check_build(&offline_params)
                    .unwrap_err()
                    .to_string();
                assert!(
                    err.contains("--vm") || err.contains("unshare"),
                    "unexpected macOS offline error: {err}"
                );
            }

            // 6. Turbo snapshot mode enables CoW baseline cloning even without parallel_clones.
            let _tmp_guard = PARALLEL_CLONE_TMP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let turbo_proj = tempdir().unwrap();
            let tgw = turbo_proj.path().join("gradlew");
            fs::write(
                &tgw,
                "#!/bin/sh\nmkdir -p build/reports/rewind\nprintf \":a\\n:b\\n\" > build/reports/rewind/task-order.txt\nexit 0\n",
            )
            .unwrap();
            let mut perms = fs::metadata(&tgw).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&tgw, perms).unwrap();

            let turbo_params = GradleCheckBuildParams {
                project_dir: turbo_proj.path().to_string_lossy().into_owned(),
                tasks: vec!["build".to_string()],
                seeds: 2,
                parallel_clones: false,
                snapshot: SnapshotRunConfig {
                    mode: SnapshotMode::Turbo,
                    ..Default::default()
                },
                ..Default::default()
            };
            let report = run_gradle_check_build(&turbo_params).unwrap();
            assert_eq!(report.passed, 2);
            assert!(!turbo_proj.path().join("build").exists());

            // 7. Turbo snapshot mode passes warm --build-cache --init-script instead of --no-build-cache.
            let cache_proj = tempfile::tempdir().unwrap();
            let cache_log = cache_proj.path().join("args.log");
            let cgw = cache_proj.path().join("gradlew");
            fs::write(
                &cgw,
                format!(
                    "#!/bin/sh\necho \"$*\" >> \"{}\"\nmkdir -p build/reports/rewind\nprintf \":a\\n:b\\n\" > build/reports/rewind/task-order.txt\nexit 0\n",
                    cache_log.display()
                ),
            )
            .unwrap();
            let mut perms = fs::metadata(&cgw).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&cgw, perms).unwrap();

            let none_params = GradleCheckBuildParams {
                project_dir: cache_proj.path().to_string_lossy().into_owned(),
                tasks: vec!["build".to_string()],
                seeds: 1,
                ..Default::default()
            };
            let _ = run_gradle_check_build(&none_params).unwrap();
            let turbo_cache_params = GradleCheckBuildParams {
                project_dir: cache_proj.path().to_string_lossy().into_owned(),
                tasks: vec!["build".to_string()],
                seeds: 1,
                snapshot: SnapshotRunConfig {
                    mode: SnapshotMode::Turbo,
                    ..Default::default()
                },
                ..Default::default()
            };
            let _ = run_gradle_check_build(&turbo_cache_params).unwrap();

            let logged = fs::read_to_string(&cache_log).unwrap();
            let lines: Vec<&str> = logged.lines().collect();
            assert_eq!(lines.len(), 2);
            assert!(lines[0].contains("--no-build-cache"));
            assert!(lines[1].contains("--build-cache"));
            assert!(lines[1].contains("--init-script"));
            assert!(lines[1].contains("rewind-local-cache.init.gradle"));
            assert!(!lines[1].contains("--no-build-cache"));
        }
    }

    #[test]
    fn discover_targeted_overlap_pairs_parses_hermeticity_and_task_io_manifest() {
        let proj = tempfile::tempdir().unwrap();
        let reports = proj.path().join("build/reports/rewind");
        fs::create_dir_all(&reports).unwrap();

        fs::write(
            reports.join("hermeticity-report.json"),
            serde_json::to_string_pretty(&json!({
                "taskOverlaps": [
                    { "taskA": ":sub-a:pack", "taskB": ":sub-b:pack" },
                    { "task_a": ":sub-a:pack", "task_b": ":sub-b:pack" }
                ],
                "undeclaredOutputs": [
                    { "writerTaskPath": ":sub-a:genExtra", "filePath": "build/generated/extra.txt" }
                ]
            }))
            .unwrap(),
        )
        .unwrap();

        fs::write(
            reports.join("task-io-manifest.json"),
            serde_json::to_string_pretty(&json!({
                "tasks": [
                    {
                        "taskPath": ":sub-a:genSchema",
                        "inputFiles": { "src/schema.yaml": "sha256:1" },
                        "outputDirs": ["build/generated/schema"]
                    },
                    {
                        "taskPath": ":sub-b:compileJava",
                        "declaredInputs": [
                            "build/generated/schema/Model.java",
                            "build/generated/extra.txt"
                        ],
                        "outputFiles": { "build/classes/App.class": "sha256:2" }
                    }
                ]
            }))
            .unwrap(),
        )
        .unwrap();

        let pairs = discover_targeted_overlap_pairs(proj.path());
        assert_eq!(
            pairs,
            vec![
                (":sub-a:genExtra".to_string(), ":sub-b:compileJava".to_string()),
                (":sub-a:genSchema".to_string(), ":sub-b:compileJava".to_string()),
                (":sub-a:pack".to_string(), ":sub-b:pack".to_string()),
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_gradle_check_build_targeted_flips_conflicting_pair_on_second_run() {
        use std::os::unix::fs::PermissionsExt;

        let proj = tempfile::tempdir().unwrap();
        let reports = proj.path().join("build/reports/rewind");
        fs::create_dir_all(&reports).unwrap();
        fs::write(
            reports.join("task-io-manifest.json"),
            serde_json::to_string_pretty(&json!({
                "tasks": [
                    {
                        "taskPath": ":gen",
                        "inputFiles": {},
                        "outputFiles": { "build/gen/out.txt": "sha256:aaa" }
                    },
                    {
                        "taskPath": ":use",
                        "inputFiles": { "build/gen/out.txt": "sha256:aaa" },
                        "outputFiles": {}
                    }
                ]
            }))
            .unwrap(),
        )
        .unwrap();

        let order_log = proj.path().join("orders.log");
        let gradlew = proj.path().join("gradlew");
        let script = format!(
            r#"#!/bin/sh
order=""
for arg in "$@"; do
  case "$arg" in
    -Prewind.taskOrder=*) order="${{arg#-Prewind.taskOrder=}}" ;;
  esac
done
if [ -z "$order" ]; then
  order=":p1,:p2,:gen,:use,:post"
fi
echo "$order" >> "{}"
mkdir -p build/reports/rewind
printf "%s\n" "$order" | tr ',' '\n' > build/reports/rewind/task-order.txt
case "$order" in
  *":use"*":gen"*)
    echo "Consumer :use ran before producer :gen" >&2
    exit 1
    ;;
esac
exit 0
"#,
            order_log.display()
        );
        fs::write(&gradlew, script).unwrap();
        let mut perms = fs::metadata(&gradlew).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&gradlew, perms).unwrap();

        let report = run_gradle_check_build(&GradleCheckBuildParams {
            project_dir: proj.path().to_string_lossy().into_owned(),
            tasks: vec!["build".to_string()],
            seeds: 10,
            stop_on_conflict: Some(true),
            targeted: true,
            ..Default::default()
        })
        .unwrap();

        assert_eq!(report.total_seeds, 2, "expected targeted flip on run 2: {report:?}");
        assert_eq!(report.passed, 1);
        assert_eq!(report.failed, 1);
        assert!(report
            .conflicting_task_pairs
            .iter()
            .any(|p| p.earlier_in_pass == ":gen" && p.later_in_pass == ":use"));

        let logged = fs::read_to_string(&order_log).unwrap();
        let lines: Vec<&str> = logged.lines().collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0], ":p1,:p2,:gen,:use,:post");
        assert_eq!(lines[1], ":p1,:p2,:use,:gen,:post");
    }

    #[test]
    fn derive_classes_task_name_and_runtime_classpath_config_cover_all_forms() {
        assert_eq!(derive_classes_task_name("integrationTest"), "integrationTestClasses");
        assert_eq!(
            derive_classes_task_name(":app:integrationTest"),
            ":app:integrationTestClasses"
        );
        assert_eq!(
            derive_classes_task_name(":services:api:functionalTest"),
            ":services:api:functionalTestClasses"
        );
        assert_eq!(derive_classes_task_name("e2eTest"), "e2eTestClasses");
        assert_eq!(derive_classes_task_name("test"), "testClasses");
        assert_eq!(
            derive_classes_task_name("integrationTestClasses"),
            "integrationTestClasses"
        );
        assert_eq!(
            derive_classes_task_name("  :app:integrationTestClasses  "),
            ":app:integrationTestClasses"
        );

        assert_eq!(
            derive_runtime_classpath_config("integrationTest"),
            "integrationTestRuntimeClasspath"
        );
        assert_eq!(
            derive_runtime_classpath_config(":app:integrationTest"),
            "integrationTestRuntimeClasspath"
        );
        assert_eq!(
            derive_runtime_classpath_config(":services:api:functionalTest"),
            "functionalTestRuntimeClasspath"
        );
        assert_eq!(
            derive_runtime_classpath_config("e2eTest"),
            "e2eTestRuntimeClasspath"
        );
        assert_eq!(
            derive_runtime_classpath_config("test"),
            "testRuntimeClasspath"
        );
    }

    #[test]
    fn parse_gradle_test_tasks_from_build_script_supports_kotlin_and_groovy_dsl_patterns() {
        let kotlin_script = r#"
            plugins {
                java
                `jvm-test-suite`
            }

            // sourceSets { create("commentedOut") }
            /*
               tasks.register<Test>("commentedBlockTest")
            */

            sourceSets {
                named("main") {
                    java.srcDirs("src/main/java")
                }
                create("integrationTest") {
                    compileClasspath += sourceSets.main.get().output
                    runtimeClasspath += sourceSets.main.get().output
                }
                val contractTest by creating {
                    java.srcDir("src/contract/java")
                }
            }

            testing {
                suites {
                    val smokeTest by registering(JvmTestSuite::class) {
                        useJUnitJupiter()
                    }
                    register<JvmTestSuite>("apiTest")
                    named<JvmTestSuite>("integrationTest")
                }
            }

            tasks.register<Test>("e2eTest") {
                useJUnitPlatform()
            }
            tasks.register("perfTest", Test::class)
            tasks.create("loadTest", Test::class)
            val chaosTest by tasks.registering(Test::class) {
                description = "Runs chaos tests"
            }
            tasks.named<Test>("e2eTest")
            tasks.named<Test>("namedOnlyTest")
            tasks.register("helloWorld") {
                doLast { println("hi") }
            }
        "#;

        let parsed = parse_gradle_test_tasks_from_build_script(kotlin_script);
        let names: Vec<&str> = parsed.iter().map(|t| t.task_name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "integrationTest",
                "contractTest",
                "smokeTest",
                "apiTest",
                "e2eTest",
                "perfTest",
                "loadTest",
                "chaosTest",
                "namedOnlyTest",
            ]
        );
        assert_eq!(parsed[0].classes_task_name, "integrationTestClasses");
        assert_eq!(
            parsed[0].runtime_classpath_config,
            "integrationTestRuntimeClasspath"
        );
        assert_eq!(
            parsed[0].classes_dirs,
            vec![
                "build/classes/java/integrationTest",
                "build/classes/kotlin/integrationTest",
                "build/resources/integrationTest",
            ]
        );

        let groovy_script = r#"
            sourceSets {
                main {
                    java {
                        srcDirs = ['src/main/java']
                    }
                    resources {
                        srcDir 'src/main/resources'
                    }
                }
                integrationTest {
                    java {
                        srcDir 'src/it/java'
                    }
                    kotlin {
                        srcDirs = ['src/it/kotlin']
                    }
                    compileClasspath += sourceSets.main.output
                    runtimeClasspath += sourceSets.main.output
                    output
                    all
                }
            }

            task functionalTest(type: Test) {
                testClassesDirs = sourceSets.functionalTest.output.classesDirs
                classpath = sourceSets.functionalTest.runtimeClasspath
            }
        "#;

        let groovy_parsed = parse_gradle_test_tasks_from_build_script(groovy_script);
        let groovy_names: Vec<&str> = groovy_parsed.iter().map(|t| t.task_name.as_str()).collect();
        assert_eq!(groovy_names, vec!["integrationTest", "functionalTest"]);
    }

    #[test]
    fn resolve_gradle_test_task_handles_explicit_subproject_and_auto_detection() {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path();

        // 1. No build script -> defaults to `test`.
        let default_info = resolve_gradle_test_task(proj, None);
        assert_eq!(default_info.task_name, "test");
        assert_eq!(default_info.task_path, "test");
        assert_eq!(default_info.classes_task_name, "testClasses");
        assert_eq!(
            default_info.runtime_classpath_config,
            "testRuntimeClasspath"
        );

        // 2. Explicit qualified task resolves subproject-relative classes_dirs.
        let explicit = resolve_gradle_test_task(proj, Some(":subproj:integrationTest"));
        assert_eq!(explicit.task_name, "integrationTest");
        assert_eq!(explicit.task_path, ":subproj:integrationTest");
        assert_eq!(explicit.source_set_name, "integrationTest");
        assert_eq!(explicit.classes_task_name, ":subproj:integrationTestClasses");
        assert_eq!(
            explicit.runtime_classpath_config,
            "integrationTestRuntimeClasspath"
        );
        assert_eq!(
            explicit.classes_dirs,
            vec![
                "subproj/build/classes/java/integrationTest",
                "subproj/build/classes/kotlin/integrationTest",
                "subproj/build/resources/integrationTest",
            ]
        );

        // 3. Auto-detection without `test` selects first detected custom task.
        fs::write(
            proj.join("build.gradle.kts"),
            r#"
            sourceSets {
                create("integrationTest") {}
            }
            tasks.register<Test>("e2eTest") {}
            "#,
        )
        .unwrap();
        let detected = detect_gradle_test_tasks(proj);
        assert_eq!(detected.len(), 2);
        let auto_custom = resolve_gradle_test_task(proj, None);
        assert_eq!(auto_custom.task_name, "integrationTest");
        assert_eq!(auto_custom.classes_task_name, "integrationTestClasses");

        // 4. Auto-detection prefers `test` when `test` is also present.
        fs::write(
            proj.join("build.gradle.kts"),
            r#"
            testing {
                suites {
                    val integrationTest by registering(JvmTestSuite::class) {}
                    val test by getting(JvmTestSuite::class) {}
                }
            }
            "#,
        )
        .unwrap();
        let auto_with_test = resolve_gradle_test_task(proj, None);
        assert_eq!(auto_with_test.task_name, "test");
        assert_eq!(auto_with_test.classes_task_name, "testClasses");
    }

    #[test]
    fn probe_parses_json_and_rejects_partial_metadata() {
        let text = r#"REWIND_TEST_CLASSES_DIRS=/test classes
REWIND_TEST_CLASSPATH=/dependencies.jar
REWIND_TEST_JVM_ARGS_JSON=["-Xmx256m","-Dkey=a b"]
REWIND_TEST_SYSPROPS_JSON={"key":"a b"}
REWIND_TEST_ENV_JSON={"VAR":"a=b"}
REWIND_TEST_WORKING_DIR=/work
REWIND_TEST_JAVA_EXE=/bin/java"#;
        let probe = parse_gradle_task_probe(text).unwrap();
        assert_eq!(probe.test_classes_dirs, vec![PathBuf::from("/test classes")]);
        assert_eq!(probe.jvm_args[1], "-Dkey=a b");
        assert_eq!(probe.system_properties["key"], "a b");
        assert_eq!(probe.environment["VAR"], "a=b");
        assert_eq!(probe.working_dir.unwrap(), Path::new("/work"));
        assert!(parse_gradle_task_probe("REWIND_TEST_ENV_JSON={").is_err());
        assert!(parse_gradle_task_probe("BUILD SUCCESSFUL").is_err());
    }

    #[test]
    fn gradle_task_probe_parses_one_record_per_task() {
        let text = "noise\nREWIND_TEST_TASK_PATH=:test\nREWIND_TEST_PROJECT_DIR=/r\nREWIND_TEST_CLASSES_DIRS=/r/c\nREWIND_TEST_CLASSPATH=/r/c:/lib.jar\n\
                    REWIND_TEST_TASK_PATH=:sub:test\nREWIND_TEST_PROJECT_DIR=/r/sub\nREWIND_TEST_CLASSES_DIRS=/r/sub/c\nREWIND_TEST_CLASSPATH=/r/sub/c\n";
        let probes = parse_gradle_task_probes(text).unwrap();
        assert_eq!(probes.len(), 2);
        assert_eq!(probes[0].task_path.as_deref(), Some(":test"));
        assert_eq!(probes[0].project_dir.as_deref(), Some(Path::new("/r")));
        assert_eq!(probes[0].classpath.len(), 2);
        assert_eq!(probes[1].task_path.as_deref(), Some(":sub:test"));
        assert_eq!(probes[1].test_classes_dirs, vec![PathBuf::from("/r/sub/c")]);
        // Single-task wrapper keeps working and returns the first record.
        assert_eq!(parse_gradle_task_probe(text).unwrap().task_path.as_deref(), Some(":test"));
        // Older output without task paths is one record.
        let old = parse_gradle_task_probes("REWIND_TEST_CLASSPATH=/a.jar\nREWIND_TEST_WORKING_DIR=/w\n").unwrap();
        assert_eq!(old.len(), 1);
        assert!(old[0].task_path.is_none());
        // An old single-object cache entry is not a valid list (treated as a cache miss).
        let single = serde_json::to_vec(&old[0]).unwrap();
        assert!(serde_json::from_slice::<Vec<GradleTaskProbeMetadata>>(&single).is_err());
        let legacy = br#"{"test_classes_dirs":[],"classpath":["/a.jar"],"working_dir":null,"jvm_args":[],"system_properties":{},"environment":{},"java_executable":null}"#;
        assert!(serde_json::from_slice::<GradleTaskProbeMetadata>(legacy).unwrap().task_path.is_none());
        let script = build_gradle_classpath_probe_init_script(
            &make_gradle_test_task_info("test"),
            &GradleForwardedProperties::default(),
        );
        assert!(script.contains("REWIND_TEST_TASK_PATH=\" + t.path"));
        assert!(script.contains("REWIND_TEST_PROJECT_DIR=\" + proj.projectDir.absolutePath"));
        assert!(gradle_target_class("dev.x.FooTest#m(int)").as_deref() == Some("dev.x.FooTest"));
        assert_eq!(gradle_target_class("a.B(x) c.D").as_deref(), Some("a.B"));
    }

    #[test]
    fn gradle_task_probe_failure_summary_names_gradle_reason() {
        let stderr = "\nFAILURE: Build failed with an exception.\n\n* What went wrong:\nTask 'integrationTest' not found in project ':x'.\n\n* Try:\n";
        assert_eq!(
            gradle_failure_summary(stderr).as_deref(),
            Some("Task 'integrationTest' not found in project ':x'.")
        );
        assert_eq!(
            gradle_failure_summary("\n  ERROR: JAVA_HOME is set to an invalid directory\n").as_deref(),
            Some("ERROR: JAVA_HOME is set to an invalid directory")
        );
        assert_eq!(gradle_failure_summary(" \n"), None);
    }

    #[cfg(unix)]
    #[test]
    fn gradle_task_probe_cache_tracks_build_logic_wrapper_jdk_and_missing_jars() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let write = |rel: &str, text: &str| {
            let p = root.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, text).unwrap();
        };
        let jar = root.join("libs/dep.jar");
        write("libs/dep.jar", "jar");
        let wrapper = root.join("gradlew");
        fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\necho x >> count\necho 'REWIND_TEST_CLASSPATH={}:{}/never-compiled'\n",
                jar.display(),
                root.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
        let task = make_gradle_test_task_info("test");
        let props = GradleForwardedProperties::default();
        let env = GradleProbeEnv::default();
        let key = |env: &GradleProbeEnv| {
            gradle_probe_cache_key(&root, &wrapper, &task, &props, "script", env).unwrap()
        };
        // Build logic sources and the wrapper distribution change the key...
        let mut seen = vec![key(&env)];
        for rel in [
            "buildSrc/src/main/kotlin/Conventions.kt",
            "build-logic/src/main/groovy/conv.gradle",
            "gradle/wrapper/gradle-wrapper.properties",
        ] {
            write(rel, "v1");
            let k = key(&env);
            assert!(!seen.contains(&k), "{rel} must change the probe cache key");
            seen.push(k);
        }
        // ...and so does the JDK the probe runs on.
        let jdk = GradleProbeEnv {
            java_home: Some(PathBuf::from("/jdks/21")),
            ..Default::default()
        };
        assert!(!seen.contains(&key(&jdk)));
        // Project sources and build outputs do not.
        let last = seen.last().unwrap().clone();
        write("src/main/java/App.java", "class App {}");
        write("buildSrc/build/tmp/out.txt", "x");
        assert_eq!(key(&env), last);
        // A hit is reused even though a class dir is missing; --no-cache and a vanished jar re-probe.
        let count = || fs::read_to_string(root.join("count")).unwrap().lines().count();
        let probe = |env: &GradleProbeEnv| probe_gradle_tasks_with(&root, &task, &props, env);
        probe(&env).unwrap();
        probe(&env).unwrap();
        assert_eq!(count(), 1);
        let no_cache = GradleProbeEnv {
            no_cache: true,
            ..Default::default()
        };
        probe(&no_cache).unwrap();
        assert_eq!(count(), 2);
        fs::remove_file(&jar).unwrap();
        probe(&env).unwrap();
        assert_eq!(count(), 3);
    }

    #[test]
    fn gradle_task_probe_selects_task_owning_target_class() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let probe = |path: &str, rel: &str| GradleTaskProbeMetadata {
            task_path: Some(path.into()),
            project_dir: Some(root.join(rel)),
            test_classes_dirs: vec![root.join(rel).join("build/classes/java/test")],
            classpath: vec![root.join(rel).join("lib.jar")],
            ..Default::default()
        };
        let touch = |p: PathBuf| {
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, b"").unwrap();
        };
        let probes = || vec![probe(":test", ""), probe(":a:test", "a"), probe(":b:test", "b")];
        touch(root.join("build/classes/java/test/p/RootTest.class"));
        touch(root.join("b/build/classes/java/test/p/BTest.class"));
        touch(root.join("b/build/classes/java/test/p/Outer$Inner.class"));
        let pick = |class: Option<&str>| select_gradle_task_probe(probes(), root, class);
        // (a) a single probe wins outright.
        let one = select_gradle_task_probe(vec![probe(":b:test", "b")], root, Some("p.Nope")).unwrap();
        assert_eq!(one.probe.task_path.as_deref(), Some(":b:test"));
        assert!(one.warning.is_none());
        // (b) the task whose testClassesDirs hold the class, incl. root and nested classes.
        let sel = pick(Some("p.BTest")).unwrap();
        assert_eq!(sel.probe.task_path.as_deref(), Some(":b:test"));
        assert!(sel.warning.is_none());
        assert_eq!(pick(Some("p.RootTest")).unwrap().probe.task_path.as_deref(), Some(":test"));
        assert_eq!(pick(Some("p.Outer.Inner")).unwrap().probe.task_path.as_deref(), Some(":b:test"));
        assert_eq!(pick(Some("p.Outer$Inner")).unwrap().probe.task_path.as_deref(), Some(":b:test"));
        // (b) ambiguity: first in probe order, with a warning.
        touch(root.join("a/build/classes/java/test/p/BTest.class"));
        let sel = pick(Some("p.BTest")).unwrap();
        assert_eq!(sel.probe.task_path.as_deref(), Some(":a:test"));
        assert!(sel.warning.unwrap().contains(":a:test, :b:test"));
        // (c) source present in exactly one project but not compiled: actionable error.
        touch(root.join("a/src/test/java/p/ATest.java"));
        let err = pick(Some("p.ATest")).unwrap_err().to_string();
        assert!(err.contains("test class p.ATest is not compiled"), "{err}");
        assert!(err.contains("./gradlew :a:testClasses"), "{err}");
        assert!(err.contains("task :a:test"), "{err}");
        touch(root.join("src/test/kotlin/p/RootOnlyTest.kt"));
        let err = pick(Some("p.RootOnlyTest.Nested")).unwrap_err().to_string();
        assert!(err.contains("./gradlew :testClasses"), "{err}");
        // (d) located nowhere: root project's task, with a warning naming candidates.
        for class in [Some("p.Missing"), Some("Missing"), None] {
            let sel = pick(class).unwrap();
            assert_eq!(sel.probe.task_path.as_deref(), Some(":test"));
            let warning = sel.warning.unwrap();
            assert!(warning.contains(":test, :a:test, :b:test"), "{warning}");
            assert!(warning.contains("--gradle-task"), "{warning}");
        }
        let no_root = select_gradle_task_probe(
            vec![probe(":b:test", "b"), probe(":a:test", "a")],
            root,
            Some("p.Missing"),
        )
        .unwrap();
        assert_eq!(no_root.probe.task_path.as_deref(), Some(":b:test"));
    }

    #[test]
    fn forwarded_properties_and_classpath_probe_init_script_filter_internals_and_forward_props() {
        let args = vec![
            "--info".to_string(),
            "-Penv=staging".to_string(),
            "-P".to_string(),
            "apiKey=secret=123".to_string(),
            "-PflagOnly".to_string(),
            "-Pshared=fromP".to_string(),
            "-Porg.gradle.daemon=true".to_string(),
            "-Prewind.taskOrderSeed=42".to_string(),
            "-Dshared=fromD".to_string(),
            "-Dfeature.enabled".to_string(),
            "-Djava.awt.headless=true".to_string(),
            "-Djdk.tracePinnedThreads=full".to_string(),
            "-Dsun.net.client.defaultConnectTimeout=1000".to_string(),
            "-Dorg.gradle.jvmargs=-Xmx2g".to_string(),
            "-Drewind.junit=true".to_string(),
        ];

        let props = extract_forwarded_gradle_properties(&args);
        assert_eq!(
            props.project_properties.get("env").map(String::as_str),
            Some("staging")
        );
        assert_eq!(
            props.project_properties.get("apiKey").map(String::as_str),
            Some("secret=123")
        );
        assert_eq!(
            props.project_properties.get("flagOnly").map(String::as_str),
            Some("")
        );
        assert_eq!(
            props.system_properties.get("shared").map(String::as_str),
            Some("fromD")
        );
        assert_eq!(
            props
                .system_properties
                .get("feature.enabled")
                .map(String::as_str),
            Some("true")
        );

        let cli_args = props.to_gradle_cli_args();
        assert!(cli_args.contains(&"-Penv=staging".to_string()));
        assert!(cli_args.contains(&"-PapiKey=secret=123".to_string()));
        assert!(cli_args.contains(&"-PflagOnly=".to_string()));
        assert!(cli_args.contains(&"-Dshared=fromD".to_string()));
        assert!(cli_args.contains(&"-Dfeature.enabled=true".to_string()));
        assert!(cli_args.contains(&"-Dorg.gradle.jvmargs=-Xmx2g".to_string()));

        let jvm_args = props.to_test_jvm_args();
        assert_eq!(
            jvm_args,
            vec![
                "-DapiKey=secret=123",
                "-Denv=staging",
                "-Dfeature.enabled=true",
                "-DflagOnly=",
                "-Dshared=fromD",
            ]
        );
        assert!(!jvm_args.iter().any(|a| a.starts_with("-Dorg.gradle.")));
        assert!(!jvm_args.iter().any(|a| a.starts_with("-Djava.")));
        assert!(!jvm_args.iter().any(|a| a.starts_with("-Djdk.")));
        assert!(!jvm_args.iter().any(|a| a.starts_with("-Dsun.")));
        assert!(!jvm_args.iter().any(|a| a.starts_with("-Drewind.")));

        let task = make_gradle_test_task_info(":app:integrationTest");
        let init_script = build_gradle_classpath_probe_init_script(&task, &props);
        assert!(init_script.contains("t.path == ':app:integrationTest'"));
        assert!(init_script.contains("t.testClassesDirs"));
        assert!(init_script.contains("t.classpath"));
        assert!(!init_script.contains("testRuntimeClasspath"));
        assert!(init_script.contains("t.systemProperties['env'] = 'staging'"));
        assert!(init_script.contains("t.systemProperties['shared'] = 'fromD'"));
        assert!(init_script.contains("t.jvmArgs('-Denv=staging')"));
        assert!(init_script.contains("t.jvmArgs('-Dfeature.enabled=true')"));
        assert!(!init_script.contains("org.gradle.daemon"));
        assert!(!init_script.contains("org.gradle.jvmargs"));
        assert!(!init_script.contains("java.awt.headless"));
        assert!(!init_script.contains("jdk.tracePinnedThreads"));
        assert!(!init_script.contains("sun.net."));
        assert!(!init_script.contains("rewind.taskOrderSeed"));
        assert!(!init_script.contains("rewind.junit"));
    }

    fn sample_missing_file_capsule_json() -> Value {
        json!({
            "schemaVersion": "rewind-capsule/v1",
            "createdAt": "2026-12-13T18:00:00Z",
            "profileTier": "tier0",
            "requestedTasks": [":verifyBuildInfo"],
            "buildOutcome": "FAILED",
            "host": {
                "os": "Mac OS X",
                "jvmVersion": "17.0.10"
            },
            "tasks": [
                {
                    "order": 0,
                    "taskPath": ":genBuildInfo",
                    "startMs": 10,
                    "durationMs": 20,
                    "outcome": "EXECUTED"
                },
                {
                    "order": 1,
                    "taskPath": ":verifyBuildInfo",
                    "startMs": 30,
                    "durationMs": 5,
                    "outcome": "FAILED",
                    "failureSummary": "Execution failed for task ':verifyBuildInfo'.",
                    "exceptionChain": [
                        {
                            "type": "org.gradle.api.tasks.TaskExecutionException",
                            "message": "Execution failed for task ':verifyBuildInfo'."
                        },
                        {
                            "type": "java.io.FileNotFoundException",
                            "message": "build/generated/build-info.txt (No such file or directory)"
                        }
                    ]
                }
            ],
            "failures": [
                {
                    "kind": "task",
                    "taskPath": ":verifyBuildInfo",
                    "summary": "Execution failed for task ':verifyBuildInfo'.",
                    "exceptionChain": [
                        {
                            "type": "org.gradle.api.tasks.TaskExecutionException",
                            "message": "Execution failed for task ':verifyBuildInfo'."
                        },
                        {
                            "type": "java.io.FileNotFoundException",
                            "message": "build/generated/build-info.txt (No such file or directory)"
                        }
                    ]
                }
            ]
        })
    }

    #[test]
    fn diagnose_falls_back_to_capsule_v1_in_build_reports_when_failure_report_absent() {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path();
        let report_dir = proj.join("build/reports/rewind");
        fs::create_dir_all(&report_dir).unwrap();
        fs::write(
            report_dir.join("capsule-v1.json"),
            serde_json::to_string_pretty(&sample_missing_file_capsule_json()).unwrap(),
        )
        .unwrap();

        let report = run_gradle_diagnose(&GradleDiagnoseParams {
            project_dir: Some(proj.to_string_lossy().into_owned()),
            report_path: None,
            max_stack_frames: 15,
        })
        .unwrap();

        assert_eq!(report.status, "failed");
        assert!(report.report_found);
        assert!(report.report_path.ends_with("capsule-v1.json"));
        assert_eq!(report.schema_version.as_deref(), Some("rewind-capsule/v1"));
        assert_eq!(report.java_version.as_deref(), Some("17.0.10"));
        assert_eq!(report.executed_tasks, vec![":genBuildInfo", ":verifyBuildInfo"]);
        assert_eq!(report.failed_tasks.len(), 1);
        let ft = &report.failed_tasks[0];
        assert_eq!(ft.task_path, ":verifyBuildInfo");
        assert_eq!(
            ft.root_cause.as_deref(),
            Some("build/generated/build-info.txt (No such file or directory)")
        );
        assert_eq!(
            ft.wrapper_message.as_deref(),
            Some("Execution failed for task ':verifyBuildInfo'.")
        );
        assert_eq!(ft.root_cause_kind.as_deref(), Some("missing_file"));
        assert!(!report.next_actions.is_empty());
        assert!(
            report.evidence.iter().any(|e| e.contains("capsule-v1.json")),
            "{:?}",
            report.evidence
        );
    }

    #[test]
    fn diagnose_falls_back_to_capsule_v1_in_dot_rewind_dir() {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path();
        let dot_rewind = proj.join(".rewind");
        fs::create_dir_all(&dot_rewind).unwrap();
        fs::write(
            dot_rewind.join("capsule-v1.json"),
            serde_json::to_string_pretty(&sample_missing_file_capsule_json()).unwrap(),
        )
        .unwrap();

        let report = run_gradle_diagnose(&GradleDiagnoseParams {
            project_dir: Some(proj.to_string_lossy().into_owned()),
            report_path: None,
            max_stack_frames: 15,
        })
        .unwrap();

        assert_eq!(report.status, "failed");
        assert!(report.report_found);
        assert!(report.report_path.contains(".rewind"));
        assert_eq!(report.failed_tasks.len(), 1);
        assert_eq!(report.failed_tasks[0].task_path, ":verifyBuildInfo");
    }

    #[test]
    fn diagnose_ignores_stale_capsule_v1_against_passing_log() {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path();
        let report_dir = proj.join("build/reports/rewind");
        fs::create_dir_all(&report_dir).unwrap();
        fs::write(
            report_dir.join("capsule-v1.json"),
            serde_json::to_string_pretty(&sample_missing_file_capsule_json()).unwrap(),
        )
        .unwrap();
        let log = proj.join("passing.log");
        fs::write(&log, "> Task :verifyBuildInfo\nBUILD SUCCESSFUL in 1s\n").unwrap();

        let report = run_gradle_diagnose_with_log(
            &GradleDiagnoseParams {
                project_dir: Some(proj.to_string_lossy().into_owned()),
                report_path: None,
                max_stack_frames: 15,
            },
            Some(&log),
        )
        .unwrap();

        assert_eq!(report.status, "no_failures_found");
        assert!(report.report_stale);
        assert!(!report.report_found);
        assert!(report.failed_tasks.is_empty());
        assert!(report.evidence.iter().any(|e| e.contains("capsule-v1.json is stale")));
    }

    #[test]
    fn hash_output_files_rejects_escape_and_allows_relative_output() {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("proj");
        let outside = dir.path().join("outside");
        fs::create_dir_all(proj.join("build/libs")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(proj.join("build/libs/app.jar"), b"jar-bytes").unwrap();
        fs::write(outside.join("secret.txt"), b"top-secret").unwrap();

        let ok = hash_output_files(&proj, &["build/libs/app.jar".to_string()]).unwrap();
        assert!(ok["build/libs/app.jar"].starts_with("sha256:"));

        let abs_err = hash_output_files(&proj, &["/etc/passwd".to_string()]).unwrap_err();
        assert!(abs_err.to_string().contains("relative path"), "{abs_err:#}");

        let trav_err = hash_output_files(&proj, &["../secret.txt".to_string()]).unwrap_err();
        assert!(trav_err.to_string().contains("path traversal"), "{trav_err:#}");

        let empty_err = hash_output_files(&proj, &["   ".to_string()]).unwrap_err();
        assert!(empty_err.to_string().contains("must not be empty"), "{empty_err:#}");

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.join("secret.txt"), proj.join("leak.txt")).unwrap();
            let sym_err = hash_output_files(&proj, &["leak.txt".to_string()]).unwrap_err();
            assert!(
                sym_err.to_string().contains("resolves outside project directory"),
                "{sym_err:#}"
            );
        }

        let params = GradleCheckBuildParams {
            project_dir: proj.to_string_lossy().into_owned(),
            tasks: vec!["build".to_string()],
            seeds: 1,
            output_files: vec!["../secret.txt".to_string()],
            ..Default::default()
        };
        let fast_fail = run_gradle_check_build_with_roots(
            &params,
            &CheckBuildOptions::default(),
            &InitScriptLookupRoots::default(),
        )
        .unwrap_err();
        assert!(fast_fail.to_string().contains("path traversal"), "{fast_fail:#}");
    }

    #[test]
    fn resolve_rewind_gradle_init_script_finds_libexec_gradle() {
        let dir = tempfile::tempdir().unwrap();
        let prefix = dir.path().join("cellar/rewind/0.1.0");
        fs::create_dir_all(prefix.join("bin")).unwrap();
        let script = check_build_fake_install(&prefix.join("libexec"));
        let roots = InitScriptLookupRoots {
            current_exe: Some(prefix.join("bin/rewind")),
            ..Default::default()
        };
        let (found, searched) = resolve_rewind_gradle_init_script_with(&roots);
        assert_eq!(found, Some(fs::canonicalize(&script).unwrap()));
        assert!(
            searched
                .iter()
                .any(|p| p.ends_with("libexec/gradle/rewind-init.gradle.kts")),
            "{searched:?}"
        );
    }

    #[test]
    fn ephemeral_clone_gradle_run_appends_no_daemon_without_duplicating() {
        let spec = BuildRunSpec {
            seed: 42,
            explicit_task_order: None,
        };
        let base_params = GradleCheckBuildParams {
            project_dir: "/proj".to_string(),
            tasks: vec!["build".to_string()],
            ..Default::default()
        };

        let non_clone_args =
            build_single_gradle_run_args(&base_params, &spec, None, false, false);
        assert!(!non_clone_args.iter().any(|a| a == "--no-daemon"));

        let clone_args = build_single_gradle_run_args(&base_params, &spec, None, false, true);
        assert_eq!(
            clone_args.iter().filter(|a| *a == "--no-daemon").count(),
            1,
            "{clone_args:?}"
        );

        for user_flag in ["--no-daemon", "--daemon", "-Dorg.gradle.daemon=false"] {
            let custom = GradleCheckBuildParams {
                gradle_args: vec![user_flag.to_string()],
                ..base_params.clone()
            };
            let args = build_single_gradle_run_args(&custom, &spec, None, false, true);
            assert_eq!(
                args.iter()
                    .filter(|a| *a == "--no-daemon"
                        || *a == "--daemon"
                        || a.starts_with("-Dorg.gradle.daemon="))
                    .count(),
                1,
                "flag {user_flag} should not be duplicated: {args:?}"
            );
            assert!(args.contains(&user_flag.to_string()), "{args:?}");
        }
    }

    #[test]
    fn scrub_gradle_task_probes_for_cache_redacts_secrets() {
        let scrubber =
            crate::bazel_wrap::SecretScrubber::new([("AMBIENT_TOKEN", "amb_secret_12345")]);
        let input = vec![GradleTaskProbeMetadata {
            test_classes_dirs: vec![PathBuf::from("/proj/build/classes/java/test")],
            classpath: vec![PathBuf::from("/proj/libs/dep.jar")],
            working_dir: Some(PathBuf::from("/proj")),
            jvm_args: vec![
                "-Xmx512m".to_string(),
                "-Dapi.password=hunter2".to_string(),
                "--token".to_string(),
                "tok_value".to_string(),
                "-Dcustom.prop=amb_secret_12345".to_string(),
            ],
            system_properties: BTreeMap::from([
                ("file.encoding".to_string(), "UTF-8".to_string()),
                ("db.password".to_string(), "s3cr3t".to_string()),
                ("aws.secretAccessKey".to_string(), "ak_secret".to_string()),
                ("api.token".to_string(), "tok".to_string()),
                ("auth.header".to_string(), "Bearer xyz".to_string()),
                ("private_key".to_string(), "pem".to_string()),
                ("service.credential".to_string(), "cred".to_string()),
                (
                    "endpoint.url".to_string(),
                    "https://user:pw@example.com?q=amb_secret_12345".to_string(),
                ),
            ]),
            environment: BTreeMap::from([
                ("LANG".to_string(), "C.UTF-8".to_string()),
                ("API_TOKEN".to_string(), "tok999".to_string()),
                ("AWS_SECRET_ACCESS_KEY".to_string(), "sec999".to_string()),
                ("DB_PASSWORD".to_string(), "pw999".to_string()),
                ("PRIVATE_KEY".to_string(), "pk999".to_string()),
                ("AUTH_HEADER".to_string(), "auth999".to_string()),
                ("MY_CREDENTIAL".to_string(), "cred999".to_string()),
                ("LEAKED_COPY".to_string(), "val=amb_secret_12345".to_string()),
            ]),
            java_executable: None,
            task_path: Some(":test".to_string()),
            project_dir: Some(PathBuf::from("/proj")),
            dependency_dirs: Vec::new(),
            dependency_dir_targets: Vec::new(),
            has_redacted_values: false,
        }];

        let scrubbed = scrub_gradle_task_probes_for_cache(&input, &scrubber);
        assert_eq!(scrubbed.len(), 1);
        let p = &scrubbed[0];

        assert_eq!(p.jvm_args[0], "-Xmx512m");
        assert_eq!(p.jvm_args[1], "-Dapi.password=[REDACTED]");
        assert_eq!(p.jvm_args[2], "--token");
        assert_eq!(p.jvm_args[3], crate::bazel_wrap::REDACTED);
        assert_eq!(p.jvm_args[4], "-Dcustom.prop=[REDACTED:AMBIENT_TOKEN]");

        assert_eq!(p.system_properties["file.encoding"], "UTF-8");
        for key in [
            "db.password",
            "aws.secretAccessKey",
            "api.token",
            "auth.header",
            "private_key",
            "service.credential",
        ] {
            assert_eq!(p.system_properties[key], crate::bazel_wrap::REDACTED, "{key}");
        }
        assert!(
            !p.system_properties["endpoint.url"].contains("amb_secret_12345")
                && !p.system_properties["endpoint.url"].contains(":pw@"),
            "{}",
            p.system_properties["endpoint.url"]
        );

        assert_eq!(p.environment["LANG"], "C.UTF-8");
        for key in [
            "API_TOKEN",
            "AWS_SECRET_ACCESS_KEY",
            "DB_PASSWORD",
            "PRIVATE_KEY",
            "AUTH_HEADER",
            "MY_CREDENTIAL",
        ] {
            assert_eq!(p.environment[key], crate::bazel_wrap::REDACTED, "{key}");
        }
        assert_eq!(p.environment["LEAKED_COPY"], "val=[REDACTED:AMBIENT_TOKEN]");
    }

    #[cfg(unix)]
    #[test]
    fn probe_gradle_tasks_with_passes_isolated_projects_false_and_scrubs_disk_cache() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let jar = root.join("libs/dep.jar");
        fs::create_dir_all(jar.parent().unwrap()).unwrap();
        fs::write(&jar, "jar").unwrap();

        let wrapper = root.join("gradlew");
        let args_log = root.join("probe-args.log");
        fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\n\
                 echo \"$*\" >> \"{}\"\n\
                 echo 'REWIND_TEST_TASK_PATH=:test'\n\
                 echo 'REWIND_TEST_JVM_ARGS_JSON=[\"-Xmx256m\",\"-Ddb.password=live_pw\"]'\n\
                 echo 'REWIND_TEST_SYSPROPS_JSON={{\"db.password\":\"live_pw\",\"file.encoding\":\"UTF-8\"}}'\n\
                 echo 'REWIND_TEST_ENV_JSON={{\"API_TOKEN\":\"live_tok\",\"MODE\":\"test\"}}'\n\
                 echo 'REWIND_TEST_CLASSPATH={}'\n",
                args_log.display(),
                jar.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();

        let task = make_gradle_test_task_info("test");
        let props = GradleForwardedProperties::default();
        let env = GradleProbeEnv::default();
        let live = probe_gradle_tasks_with(&root, &task, &props, &env).unwrap();
        assert_eq!(live[0].system_properties["db.password"], "live_pw");
        assert_eq!(live[0].environment["API_TOKEN"], "live_tok");

        let logged_args = fs::read_to_string(&args_log).unwrap();
        assert!(
            logged_args.contains("-Dorg.gradle.unsafe.isolated-projects=false"),
            "{logged_args}"
        );

        let cache_dir = root.join(".rewind-rt/cache/classpath");
        let cache_files: Vec<_> = fs::read_dir(&cache_dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == "json"))
            .collect();
        assert_eq!(cache_files.len(), 1);
        let disk_json = fs::read_to_string(&cache_files[0]).unwrap();
        assert!(!disk_json.contains("live_pw"), "{disk_json}");
        assert!(!disk_json.contains("live_tok"), "{disk_json}");
        assert!(disk_json.contains(crate::bazel_wrap::REDACTED), "{disk_json}");
        assert!(disk_json.contains("UTF-8"), "{disk_json}");

        // Explicit -Dorg.gradle.unsafe.isolated-projects=true is not overridden.
        let mut custom_props = GradleForwardedProperties::default();
        custom_props
            .system_properties
            .insert("org.gradle.unsafe.isolated-projects".to_string(), "true".to_string());
        let no_cache_env = GradleProbeEnv {
            no_cache: true,
            ..Default::default()
        };
        let _ = probe_gradle_tasks_with(&root, &task, &custom_props, &no_cache_env).unwrap();
        let logged_lines: Vec<String> = fs::read_to_string(&args_log)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(logged_lines.len(), 2);
        assert!(logged_lines[1].contains("-Dorg.gradle.unsafe.isolated-projects=true"));
        assert!(!logged_lines[1].contains("-Dorg.gradle.unsafe.isolated-projects=false"));
    }

    #[test]
    fn classify_check_build_status_guards_against_false_clean() {
        assert_eq!(
            classify_check_build_status(0, 0, 0, 0, false, 0),
            CheckBuildStatus::NotVerified
        );
        assert_eq!(
            classify_check_build_status(0, 0, 0, 0, true, 0),
            CheckBuildStatus::NotVerified
        );
        assert_eq!(
            classify_check_build_status(2, 0, 1, 0, true, 1),
            CheckBuildStatus::NotVerified
        );
        assert_eq!(
            classify_check_build_status(3, 3, 0, 0, false, 0),
            CheckBuildStatus::NotVerified
        );
        assert_eq!(
            classify_check_build_status(3, 3, 0, 1, false, 0),
            CheckBuildStatus::NotVerified
        );
        assert_eq!(
            classify_check_build_status(3, 3, 0, 0, true, 0),
            CheckBuildStatus::NotVerified
        );
        assert_eq!(
            classify_check_build_status(2, 0, 2, 0, false, 0),
            CheckBuildStatus::AllFailed
        );
        assert_eq!(
            classify_check_build_status(3, 3, 0, 1, true, 1),
            CheckBuildStatus::Clean
        );
    }

    #[cfg(unix)]
    #[test]
    fn ac_stat_03_04_probe_persists_sha256_inventory_and_refreshes_stale_or_legacy_cache() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let build_file = root.join("build.gradle");
        let applied_file = root.join("deps.gradle");
        fs::write(&build_file, "apply from: 'deps.gradle'\n").unwrap();
        fs::write(&applied_file, "ext.dep = 'v1'\n").unwrap();

        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        for p in [&build_file, &applied_file] {
            fs::File::options()
                .write(true)
                .open(p)
                .unwrap()
                .set_modified(old)
                .unwrap();
        }

        let jar = root.join("libs/dep.jar");
        fs::create_dir_all(jar.parent().unwrap()).unwrap();
        fs::write(&jar, "jar").unwrap();
        let wrapper = root.join("gradlew");
        let count_file = root.join("probe-count");
        fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\necho x >> \"{}\"\necho 'REWIND_TEST_TASK_PATH=:test'\necho 'REWIND_TEST_PROJECT_DIR={}'\necho 'REWIND_TEST_CLASSPATH={}'\n",
                count_file.display(),
                root.display(),
                jar.display(),
            ),
        )
        .unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();

        let task = make_gradle_test_task_info("test");
        let props = GradleForwardedProperties::default();
        let env = GradleProbeEnv::default();
        let probe_count = || fs::read_to_string(&count_file).unwrap().lines().count();

        // 1. Initial probe writes both `<key>.json` and `.inputs` sidecar, enabling `resolve_project_classpath`.
        probe_gradle_tasks_with(&root, &task, &props, &env).unwrap();
        assert_eq!(probe_count(), 1);
        let (_, src1) = crate::classpath_audit::resolve_project_classpath(&root);
        assert_eq!(
            src1.kind,
            crate::classpath_audit::ClasspathSourceKind::CachedGradleProbe
        );

        // Second probe hits cache because `.inputs` sidecar is present and fresh.
        probe_gradle_tasks_with(&root, &task, &props, &env).unwrap();
        assert_eq!(probe_count(), 1);

        // 2. Same-length mtime-preserving edit to `deps.gradle` invalidates BOTH `resolve_project_classpath`
        //    and `probe_gradle_tasks_with`, forcing a fresh probe and refreshed inventory.
        fs::write(&applied_file, "ext.dep = 'v2'\n").unwrap();
        fs::File::options()
            .write(true)
            .open(&applied_file)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let (_, stale_src) = crate::classpath_audit::resolve_project_classpath(&root);
        assert_eq!(
            stale_src.kind,
            crate::classpath_audit::ClasspathSourceKind::HeuristicDiscovery
        );
        probe_gradle_tasks_with(&root, &task, &props, &env).unwrap();
        assert_eq!(probe_count(), 2);
        let (_, fresh_src) = crate::classpath_audit::resolve_project_classpath(&root);
        assert_eq!(
            fresh_src.kind,
            crate::classpath_audit::ClasspathSourceKind::CachedGradleProbe
        );

        // 3. Removing `.inputs` sidecar makes the probe inventory-less: `resolve_project_classpath`
        //    rejects it and `probe_gradle_tasks_with` refreshes the probe and `.inputs` sidecar.
        let cache_dir = root.join(".rewind-rt/cache/classpath");
        let sidecar = fs::read_dir(&cache_dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.extension().is_some_and(|e| e == "inputs"))
            .expect("expected .inputs sidecar");
        fs::remove_file(&sidecar).unwrap();
        let (_, missing_inv_src) = crate::classpath_audit::resolve_project_classpath(&root);
        assert_eq!(
            missing_inv_src.kind,
            crate::classpath_audit::ClasspathSourceKind::HeuristicDiscovery
        );
        probe_gradle_tasks_with(&root, &task, &props, &env).unwrap();
        assert_eq!(probe_count(), 3);
        assert!(sidecar.is_file());
        assert_eq!(
            crate::classpath_audit::resolve_project_classpath(&root).1.kind,
            crate::classpath_audit::ClasspathSourceKind::CachedGradleProbe
        );
    }

    #[cfg(unix)]
    #[test]
    fn ad_stat_05_06_07_probe_cache_tracks_lockfiles_local_jar_dirs_and_build_logic_src_build_dirs() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let write = |rel: &str, text: &str| {
            let p = root.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, text).unwrap();
        };

        write("settings.gradle.kts", "rootProject.name = \"ad\"\ninclude(\":sub\")\n");
        write("build.gradle.kts", "dependencies {}\n");
        write("sub/build.gradle.kts", "dependencies {}\n");
        write("libs/a.jar", "jar-a");
        write("vendor-jars/v1.jar", "vendor-1");

        let wrapper = root.join("gradlew");
        let count_file = root.join("probe-count");
        fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\necho x >> \"{}\"\necho 'REWIND_TEST_TASK_PATH=:test'\necho 'REWIND_TEST_PROJECT_DIR={}'\necho 'REWIND_TEST_CLASSPATH={}:{}'\n",
                count_file.display(),
                root.display(),
                root.join("libs/a.jar").display(),
                root.join("vendor-jars/v1.jar").display(),
            ),
        )
        .unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();

        let task = make_gradle_test_task_info("test");
        let props = GradleForwardedProperties::default();
        let env = GradleProbeEnv::default();
        let key = || gradle_probe_cache_key(&root, &wrapper, &task, &props, "script", &env).unwrap();
        let probe_count = || fs::read_to_string(&count_file).unwrap().lines().count();

        // 1. AD-STAT-05: root & subproject `gradle.lockfile` and `gradle/dependency-locks/*.lockfile`
        //    invalidate the probe cache key.
        let mut keys = vec![key()];
        for rel in [
            "gradle.lockfile",
            "sub/gradle.lockfile",
            "gradle/dependency-locks/compileClasspath.lockfile",
            "sub/gradle/dependency-locks/runtimeClasspath.lockfile",
        ] {
            write(rel, "com.acme:dep:1.0\n");
            let k = key();
            assert!(!keys.contains(&k), "{rel} must change probe cache key");
            keys.push(k);
        }

        // 2. AD-STAT-06: adding `libs/b.jar` and `sub/libs/c.jar` changes the probe cache key.
        for rel in ["libs/b.jar", "sub/libs/c.jar"] {
            write(rel, "jar-added");
            let k = key();
            assert!(!keys.contains(&k), "{rel} must change probe cache key");
            keys.push(k);
        }

        // 3. AD-STAT-07: files inside `buildSrc/src/main/java/.../build/` and `target/` and
        //    `build-logic/.../src/main/kotlin/.../build/` must NOT be pruned from probe cache key
        //    (or plugin scan), while actual `buildSrc/build/` and `build-logic/conventions/build/`
        //    outputs remain pruned.
        write(
            "build-logic/conventions/src/main/kotlin/com/acme/build/Conv.kt",
            "package com.acme.build\n",
        );
        let k_bl = key();
        assert!(!keys.contains(&k_bl));
        keys.push(k_bl);

        write(
            "buildSrc/src/main/java/com/acme/build/Plugin.java",
            "package com.acme.build; class Plugin {}\n",
        );
        let k_bs_build = key();
        assert!(!keys.contains(&k_bs_build));
        keys.push(k_bs_build);

        write(
            "buildSrc/src/main/java/com/acme/target/Target.java",
            "package com.acme.target; class Target {}\n",
        );
        let k_bs_target = key();
        assert!(!keys.contains(&k_bs_target));
        let before_outputs = k_bs_target.clone();
        keys.push(k_bs_target);
        write("buildSrc/build/libs/buildSrc.jar", "ignored");
        write("build-logic/conventions/build/classes/Conv.class", "ignored");
        assert_eq!(key(), before_outputs);

        // `build_applies_rewind_plugin` also reaches `buildSrc/src/.../build/`.
        assert!(!build_applies_rewind_plugin(&root));
        write(
            "buildSrc/src/main/java/com/acme/build/Plugin.java",
            "package com.acme.build; class Plugin { String id = \"dev.rewind.jvm\"; }\n",
        );
        assert!(build_applies_rewind_plugin(&root));

        // 4. End-to-end probe_gradle_tasks_with invalidates when `libs/c.jar` or `vendor-jars/v2.jar`
        //    is added without editing build.gradle.
        probe_gradle_tasks_with(&root, &task, &props, &env).unwrap();
        assert_eq!(probe_count(), 1);
        probe_gradle_tasks_with(&root, &task, &props, &env).unwrap();
        assert_eq!(probe_count(), 1);

        write("libs/d.jar", "jar-d");
        probe_gradle_tasks_with(&root, &task, &props, &env).unwrap();
        assert_eq!(probe_count(), 2);

        write("vendor-jars/v2.jar", "vendor-2");
        probe_gradle_tasks_with(&root, &task, &props, &env).unwrap();
        assert_eq!(probe_count(), 3);
    }

    #[cfg(unix)]
    #[test]
    fn ae_stat_08_initially_empty_dependency_dir_invalidates_probe_when_first_jar_added() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::write(root.join("settings.gradle.kts"), "rootProject.name = \"ae08\"\n").unwrap();
        fs::write(root.join("build.gradle.kts"), "dependencies { testImplementation(fileTree(\"vendor\")) }\n").unwrap();
        let vendor = root.join("vendor");
        fs::create_dir_all(&vendor).unwrap();
        let test_classes = root.join("build/classes/java/test");
        fs::create_dir_all(&test_classes).unwrap();

        let wrapper = root.join("gradlew");
        let count_file = root.join("probe-count");
        let dep_dirs_json = serde_json::to_string(&vec![vendor.clone()]).unwrap();
        fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\necho x >> \"{}\"\necho 'REWIND_TEST_TASK_PATH=:test'\necho 'REWIND_TEST_PROJECT_DIR={}'\necho 'REWIND_TEST_CLASSPATH={}'\necho 'REWIND_TEST_DEP_DIRS_JSON={}'\n",
                count_file.display(),
                root.display(),
                test_classes.display(),
                dep_dirs_json,
            ),
        )
        .unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();

        let task = make_gradle_test_task_info("test");
        let props = GradleForwardedProperties::default();
        let env = GradleProbeEnv::default();

        let script = build_gradle_classpath_probe_init_script(&task, &props);
        assert!(script.contains("FlatDirectoryArtifactRepository"));
        assert!(script.contains("FileCollectionDependency"));
        assert!(script.contains("REWIND_TEST_DEP_DIRS_JSON="));
        assert!(!script.contains("testRuntimeClasspath"));

        let first = probe_gradle_tasks_with(&root, &task, &props, &env).unwrap();
        assert_eq!(first[0].dependency_dirs, vec![vendor.clone()]);
        assert_eq!(fs::read_to_string(&count_file).unwrap().lines().count(), 1);

        // Unchanged empty `vendor` reuses cache.
        probe_gradle_tasks_with(&root, &task, &props, &env).unwrap();
        assert_eq!(fs::read_to_string(&count_file).unwrap().lines().count(), 1);

        // Dropping the first JAR into the previously empty `vendor` dir invalidates both probe and audit lookup.
        fs::write(vendor.join("nested").join("first.jar"), b"").unwrap_or_else(|_| {
            fs::create_dir_all(vendor.join("nested")).unwrap();
            fs::write(vendor.join("nested/first.jar"), b"jar").unwrap();
        });
        let (_, src) = crate::classpath_audit::resolve_project_classpath(&root);
        assert_eq!(
            src.kind,
            crate::classpath_audit::ClasspathSourceKind::HeuristicDiscovery
        );
        probe_gradle_tasks_with(&root, &task, &props, &env).unwrap();
        assert_eq!(fs::read_to_string(&count_file).unwrap().lines().count(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn af_stat_06_symlinked_dependency_dir_retarget_invalidates_probe_even_with_identical_or_empty_targets() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::write(root.join("settings.gradle.kts"), "rootProject.name = \"af06\"\n").unwrap();
        fs::write(root.join("build.gradle.kts"), "// flatDir / fileTree\n").unwrap();

        let target_v1 = root.join("vendor-v1");
        let target_v2 = root.join("vendor-v2");
        fs::create_dir_all(&target_v1).unwrap();
        fs::create_dir_all(&target_v2).unwrap();
        let vendor_link = root.join("vendor");
        symlink(&target_v1, &vendor_link).unwrap();

        let test_classes = root.join("build/classes/java/test");
        fs::create_dir_all(&test_classes).unwrap();

        let wrapper = root.join("gradlew");
        let count_file = root.join("probe-count");
        let dep_dirs_json = serde_json::to_string(&vec![target_v1.clone()]).unwrap();
        let dep_targets_json = serde_json::to_string(&vec![DependencyDirTarget {
            path: vendor_link.clone(),
            resolved: target_v1.clone(),
        }])
        .unwrap();
        fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\necho x >> \"{}\"\necho 'REWIND_TEST_TASK_PATH=:test'\necho 'REWIND_TEST_PROJECT_DIR={}'\necho 'REWIND_TEST_CLASSPATH={}'\necho 'REWIND_TEST_DEP_DIRS_JSON={}'\necho 'REWIND_TEST_DEP_DIR_TARGETS_JSON={}'\n",
                count_file.display(),
                root.display(),
                test_classes.display(),
                dep_dirs_json,
                dep_targets_json,
            ),
        )
        .unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();

        let task = make_gradle_test_task_info("test");
        let props = GradleForwardedProperties::default();
        let env = GradleProbeEnv::default();

        let script = build_gradle_classpath_probe_init_script(&task, &props);
        assert!(script.contains("REWIND_TEST_DEP_DIR_TARGETS_JSON="));

        let first = probe_gradle_tasks_with(&root, &task, &props, &env).unwrap();
        assert_eq!(
            first[0].dependency_dir_targets,
            vec![DependencyDirTarget {
                path: vendor_link.clone(),
                resolved: target_v1.clone(),
            }]
        );
        assert_eq!(fs::read_to_string(&count_file).unwrap().lines().count(), 1);

        // Cache hit when symlink target is unchanged.
        probe_gradle_tasks_with(&root, &task, &props, &env).unwrap();
        assert_eq!(fs::read_to_string(&count_file).unwrap().lines().count(), 1);

        // Retarget symlink `vendor` from empty `vendor-v1` to empty `vendor-v2`: must invalidate!
        fs::remove_file(&vendor_link).unwrap();
        symlink(&target_v2, &vendor_link).unwrap();
        let (_, src) = crate::classpath_audit::resolve_project_classpath(&root);
        assert_eq!(
            src.kind,
            crate::classpath_audit::ClasspathSourceKind::HeuristicDiscovery
        );
        probe_gradle_tasks_with(&root, &task, &props, &env).unwrap();
        assert_eq!(fs::read_to_string(&count_file).unwrap().lines().count(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn af_stat_07_local_zip_archive_in_libs_changes_probe_cache_key_and_validates_missing() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::write(root.join("settings.gradle.kts"), "rootProject.name = \"af07\"\n").unwrap();
        fs::write(root.join("build.gradle.kts"), "dependencies {}\n").unwrap();
        fs::create_dir_all(root.join("libs")).unwrap();
        let zip_dep = root.join("libs/dep.zip");
        fs::write(&zip_dep, b"zip-v1").unwrap();

        let wrapper = root.join("gradlew");
        let count_file = root.join("probe-count");
        fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\necho x >> \"{}\"\necho 'REWIND_TEST_TASK_PATH=:test'\necho 'REWIND_TEST_PROJECT_DIR={}'\necho 'REWIND_TEST_CLASSPATH={}'\n",
                count_file.display(),
                root.display(),
                zip_dep.display(),
            ),
        )
        .unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();

        let task = make_gradle_test_task_info("test");
        let props = GradleForwardedProperties::default();
        let env = GradleProbeEnv::default();

        let k1 = gradle_probe_cache_key(&root, &wrapper, &task, &props, "script", &env).unwrap();
        fs::write(root.join("libs/added.zip"), b"zip-v2").unwrap();
        let k2 = gradle_probe_cache_key(&root, &wrapper, &task, &props, "script", &env).unwrap();
        assert_ne!(k1, k2, "adding libs/added.zip must change probe cache key");

        probe_gradle_tasks_with(&root, &task, &props, &env).unwrap();
        assert_eq!(fs::read_to_string(&count_file).unwrap().lines().count(), 1);
        probe_gradle_tasks_with(&root, &task, &props, &env).unwrap();
        assert_eq!(fs::read_to_string(&count_file).unwrap().lines().count(), 1);

        // Removing a `.zip` classpath archive invalidates cached probe validation too.
        fs::remove_file(&zip_dep).unwrap();
        assert!(!cached_gradle_probes_valid(&[GradleTaskProbeMetadata {
            classpath: vec![zip_dep],
            ..Default::default()
        }]));
        probe_gradle_tasks_with(&root, &task, &props, &env).unwrap();
        assert_eq!(fs::read_to_string(&count_file).unwrap().lines().count(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn ag_stat_03_hash_output_distinguishes_symlinks_empty_dirs_and_exec_bits() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let root = tempfile::tempdir().unwrap();
        let proj = root.path().canonicalize().unwrap();

        // 1. Directory hashing must distinguish symlink `out/item -> target` from regular file
        //    `out/item` containing literal bytes "target".
        let dir_link = proj.join("out_link");
        let dir_file = proj.join("out_file");
        fs::create_dir_all(&dir_link).unwrap();
        fs::create_dir_all(&dir_file).unwrap();
        symlink("target", dir_link.join("item")).unwrap();
        fs::write(dir_file.join("item"), b"target").unwrap();

        let h_link = hash_output_files(&proj, &[String::from("out_link")]).unwrap();
        let h_file = hash_output_files(&proj, &[String::from("out_file")]).unwrap();
        assert_ne!(
            h_link["out_link"], h_file["out_file"],
            "symlink target and file content with identical bytes must not collide"
        );

        // Two symlinks with different raw targets also differ even when dangling.
        let dir_link2 = proj.join("out_link2");
        fs::create_dir_all(&dir_link2).unwrap();
        symlink("other_target", dir_link2.join("item")).unwrap();
        let h_link2 = hash_output_files(&proj, &[String::from("out_link2")]).unwrap();
        assert_ne!(h_link["out_link"], h_link2["out_link2"]);

        // 2. Nested empty directories must affect directory tree hashes.
        let dir_empty_a = proj.join("empty_a");
        let dir_empty_b = proj.join("empty_b");
        let dir_no_empty = proj.join("no_empty");
        fs::create_dir_all(dir_empty_a.join("sub_a")).unwrap();
        fs::create_dir_all(dir_empty_b.join("sub_b")).unwrap();
        fs::create_dir_all(&dir_no_empty).unwrap();
        fs::write(dir_empty_a.join("keep.txt"), b"same").unwrap();
        fs::write(dir_empty_b.join("keep.txt"), b"same").unwrap();
        fs::write(dir_no_empty.join("keep.txt"), b"same").unwrap();

        let h_empty_a = hash_output_dir_tree(&dir_empty_a).unwrap();
        let h_empty_b = hash_output_dir_tree(&dir_empty_b).unwrap();
        let h_no_empty = hash_output_dir_tree(&dir_no_empty).unwrap();
        assert_ne!(h_empty_a, h_no_empty, "nested empty dir must affect tree hash");
        assert_ne!(h_empty_a, h_empty_b, "nested empty dir name must affect tree hash");

        // 3. Executable bit changes must alter both directory tree hashes and top-level file hashes.
        let file_mode = proj.join("script_dir/run.sh");
        fs::create_dir_all(file_mode.parent().unwrap()).unwrap();
        fs::write(&file_mode, b"#!/bin/sh\necho hi\n").unwrap();
        fs::set_permissions(&file_mode, fs::Permissions::from_mode(0o644)).unwrap();
        let tree_644 = hash_output_dir_tree(&proj.join("script_dir")).unwrap();
        let top_644 = hash_output_files(&proj, &[String::from("script_dir/run.sh")]).unwrap();
        assert!(
            !top_644["script_dir/run.sh"].contains(":exec="),
            "non-executable file keeps standard sha256:<hex> format: {}",
            top_644["script_dir/run.sh"]
        );

        fs::set_permissions(&file_mode, fs::Permissions::from_mode(0o755)).unwrap();
        let tree_755 = hash_output_dir_tree(&proj.join("script_dir")).unwrap();
        let top_755 = hash_output_files(&proj, &[String::from("script_dir/run.sh")]).unwrap();
        assert_ne!(tree_644, tree_755, "exec bit change must alter tree hash");
        assert_ne!(
            top_644["script_dir/run.sh"], top_755["script_dir/run.sh"],
            "exec bit change must alter top-level file hash"
        );
        assert!(top_755["script_dir/run.sh"].ends_with(":exec=111"));

        // 4. Top-level symlink output differs from top-level regular file with the target string.
        fs::write(proj.join("real_target.txt"), b"real_target.txt").unwrap();
        symlink("real_target.txt", proj.join("top_link")).unwrap();
        let top_outputs = hash_output_files(
            &proj,
            &[String::from("top_link"), String::from("real_target.txt")],
        )
        .unwrap();
        assert!(top_outputs["top_link"].starts_with("sha256-symlink:"));
        assert_ne!(top_outputs["top_link"], top_outputs["real_target.txt"]);
    }

    #[cfg(unix)]
    #[test]
    fn ag_stat_13_probe_cache_does_not_serve_redacted_placeholders_as_live_metadata() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let jar = root.join("libs/dep.jar");
        fs::create_dir_all(jar.parent().unwrap()).unwrap();
        fs::write(&jar, "jar").unwrap();

        let count_file = root.join("probe-count");
        let wrapper = root.join("gradlew");
        fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\n\
                 echo x >> \"{}\"\n\
                 echo 'REWIND_TEST_TASK_PATH=:test'\n\
                 echo 'REWIND_TEST_JVM_ARGS_JSON=[\"-Xmx256m\",\"-Ddb.password=live_pw\"]'\n\
                 echo 'REWIND_TEST_SYSPROPS_JSON={{\"db.password\":\"live_pw\",\"file.encoding\":\"UTF-8\"}}'\n\
                 echo 'REWIND_TEST_ENV_JSON={{\"API_TOKEN\":\"live_tok\",\"MODE\":\"test\"}}'\n\
                 echo 'REWIND_TEST_CLASSPATH={}'\n",
                count_file.display(),
                jar.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();

        let task = make_gradle_test_task_info("test");
        let props = GradleForwardedProperties::default();
        let env = GradleProbeEnv::default();

        // Call 1 returns live values and writes redacted record on disk with `has_redacted_values = true`.
        let live1 = probe_gradle_tasks_with(&root, &task, &props, &env).unwrap();
        assert_eq!(live1[0].system_properties["db.password"], "live_pw");
        assert_eq!(live1[0].environment["API_TOKEN"], "live_tok");
        assert_eq!(live1[0].jvm_args[1], "-Ddb.password=live_pw");
        assert_eq!(fs::read_to_string(&count_file).unwrap().lines().count(), 1);

        // Disk cache must still keep secrets redacted.
        let cache_dir = root.join(".rewind-rt/cache/classpath");
        let cache_files: Vec<_> = fs::read_dir(&cache_dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == "json"))
            .collect();
        assert_eq!(cache_files.len(), 1);
        let disk_json = fs::read_to_string(&cache_files[0]).unwrap();
        assert!(!disk_json.contains("live_pw"), "{disk_json}");
        assert!(!disk_json.contains("live_tok"), "{disk_json}");
        assert!(disk_json.contains(crate::bazel_wrap::REDACTED), "{disk_json}");

        // Call 2 with caching enabled MUST NOT serve `[REDACTED]` placeholders as live metadata;
        // it must re-probe and return live values.
        let live2 = probe_gradle_tasks_with(&root, &task, &props, &env).unwrap();
        assert_eq!(fs::read_to_string(&count_file).unwrap().lines().count(), 2);
        assert_eq!(live2[0].system_properties["db.password"], "live_pw");
        assert_eq!(live2[0].environment["API_TOKEN"], "live_tok");
        assert_eq!(live2[0].jvm_args[1], "-Ddb.password=live_pw");

        // Legacy persisted records without `hasRedactedValues` but containing `[REDACTED]` must
        // also fail `cached_gradle_probes_valid`.
        assert!(!cached_gradle_probes_valid(&[GradleTaskProbeMetadata {
            classpath: vec![jar.clone()],
            jvm_args: vec!["-Dcustom=[REDACTED:SECRET]".to_string()],
            has_redacted_values: false,
            ..Default::default()
        }]));

        // Non-redacted probes continue to hit cache normally.
        let safe_dir = tempfile::tempdir().unwrap();
        let safe_root = safe_dir.path().canonicalize().unwrap();
        let safe_jar = safe_root.join("libs/dep.jar");
        fs::create_dir_all(safe_jar.parent().unwrap()).unwrap();
        fs::write(&safe_jar, "jar").unwrap();
        let safe_count = safe_root.join("probe-count");
        let safe_wrapper = safe_root.join("gradlew");
        fs::write(
            &safe_wrapper,
            format!(
                "#!/bin/sh\n\
                 echo x >> \"{}\"\n\
                 echo 'REWIND_TEST_TASK_PATH=:test'\n\
                 echo 'REWIND_TEST_JVM_ARGS_JSON=[\"-Xmx256m\"]'\n\
                 echo 'REWIND_TEST_SYSPROPS_JSON={{\"file.encoding\":\"UTF-8\"}}'\n\
                 echo 'REWIND_TEST_ENV_JSON={{\"MODE\":\"test\"}}'\n\
                 echo 'REWIND_TEST_CLASSPATH={}'\n",
                safe_count.display(),
                safe_jar.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&safe_wrapper, fs::Permissions::from_mode(0o755)).unwrap();
        let safe1 = probe_gradle_tasks_with(&safe_root, &task, &props, &env).unwrap();
        let safe2 = probe_gradle_tasks_with(&safe_root, &task, &props, &env).unwrap();
        assert_eq!(fs::read_to_string(&safe_count).unwrap().lines().count(), 1);
        assert_eq!(safe1.len(), 1);
        assert_eq!(safe2.len(), 1);
        assert_eq!(safe1[0].jvm_args, safe2[0].jvm_args);
        assert_eq!(safe1[0].system_properties, safe2[0].system_properties);
        assert_eq!(safe1[0].environment, safe2[0].environment);
        assert_eq!(safe1[0].classpath, safe2[0].classpath);
    }

    #[test]
    fn ah_stat_04_stale_junit_xml_does_not_override_build_successful_console_log() {
        let stale_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuite name="com.example.OldTest" tests="1" failures="1" errors="0">
  <testcase name="oldFailure()" classname="com.example.OldTest" time="0.01">
    <failure type="java.lang.AssertionError" message="stale failure">AssertionError: stale failure</failure>
  </testcase>
</testsuite>"#;

        // 1. Passing `assemble` log with NO failure-report.json and NO capsule-v1.json,
        //    plus stale JUnit XML from an earlier `:test` run -> must report `no_failures_found`.
        let (_d1, rep_assemble) = diagnose_dir_with_files(
            None,
            "> Task :compileJava\n> Task :jar\n> Task :assemble\n\nBUILD SUCCESSFUL in 1s\n",
            &[("build/test-results/test/TEST-com.example.OldTest.xml", stale_xml)],
            15,
        );
        assert_eq!(rep_assemble.status, "no_failures_found", "{rep_assemble:?}");
        assert!(rep_assemble.kind.is_none());
        assert!(rep_assemble.failed_tests.is_empty());
        assert!(rep_assemble.next_actions.is_empty());
        assert!(rep_assemble
            .evidence
            .iter()
            .any(|e| e.contains("stale/uncorroborated JUnit XML")));

        // 2. Passing `:test` run (`BUILD SUCCESSFUL` with no failing tests) next to leftover
        //    `TEST-OldTest.xml` from a removed/renamed test class -> also `no_failures_found`.
        let (_d2, rep_passing_test) = diagnose_dir_with_files(
            None,
            "> Task :compileTestJava\n> Task :test\n\nBUILD SUCCESSFUL in 2s\n",
            &[("build/test-results/test/TEST-com.example.OldTest.xml", stale_xml)],
            15,
        );
        assert_eq!(
            rep_passing_test.status, "no_failures_found",
            "{rep_passing_test:?}"
        );
        assert!(rep_passing_test.failed_tests.is_empty());

        // 3. Failing build on `:compileJava` next to leftover `TEST-OldTest.xml` (no report) ->
        //    must classify as `compilation_failure` and NOT blame the stale test XML.
        let (_d3, rep_compile) = diagnose_dir_with_files(
            None,
            "> Task :compileJava FAILED\n/w/src/Main.java:3: error: cannot find symbol\n\nFAILURE: Build failed with an exception.\n\n* What went wrong:\nExecution failed for task ':compileJava'.\n> Compilation failed\n\nBUILD FAILED in 1s\n",
            &[("build/test-results/test/TEST-com.example.OldTest.xml", stale_xml)],
            15,
        );
        assert_eq!(rep_compile.status, "failed");
        assert_eq!(rep_compile.kind.as_deref(), Some("compilation_failure"));
        assert!(rep_compile.failed_tests.is_empty());

        // 4. Genuine `ignoreFailures = true` test failure corroborated in the console log
        //    under `BUILD SUCCESSFUL` IS still surfaced.
        let (_d4, rep_ignored_failure) = diagnose_dir_with_files(
            None,
            "> Task :test\n\nOldTest > oldFailure() FAILED\n    java.lang.AssertionError: stale failure\n\nBUILD SUCCESSFUL in 1s\n",
            &[("build/test-results/test/TEST-com.example.OldTest.xml", stale_xml)],
            15,
        );
        assert_eq!(rep_ignored_failure.status, "failed");
        assert_eq!(rep_ignored_failure.failed_tests.len(), 1);
        assert_eq!(rep_ignored_failure.failed_tests[0].class_name, "com.example.OldTest");
    }
}
