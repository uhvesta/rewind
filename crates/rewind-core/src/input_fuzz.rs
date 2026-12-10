//! Gradle input-normalizer blindspot verifier and seeded task-input fuzzer.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::artifact_diff::DiffCategory;
use crate::prng::SplitMix64;
use crate::verify_cache::{
    collect_output_paths, compare_build_outputs, copy_project_for_build, run_gradlew_command,
    GradleInvocation, GradleInvocationOutput, TempDirGuard,
};

/// Classes of input mutations designed to probe Gradle normalizer blindspots.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NormalizerMutationKind {
    TimestampTouch,
    NonAbiResourceOrCommentEdit,
    FileRename,
    LineEndingFlip,
}

impl NormalizerMutationKind {
    pub fn all() -> Vec<Self> {
        vec![
            Self::TimestampTouch,
            Self::NonAbiResourceOrCommentEdit,
            Self::FileRename,
            Self::LineEndingFlip,
        ]
    }
}

/// Detected discrepancy where incremental execution skipped work (`UP-TO-DATE` / `FROM-CACHE`)
/// despite a subsequent `--rerun-tasks --no-build-cache` rebuild producing different outputs.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NormalizerBlindspotFinding {
    pub task_path: String,
    pub mutation_kind: NormalizerMutationKind,
    pub mutated_file: String,
    pub detail: String,
    pub incremental_outcome: String,
    pub incremental_skipped: bool,
    pub clean_diff_summary: String,
    pub diff_categories: Vec<DiffCategory>,
    pub remediation: String,
}

/// Configuration for [`verify_normalizers`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifyNormalizersConfig {
    pub project_dir: PathBuf,
    pub tasks: Vec<String>,
    #[serde(default)]
    pub target_inputs: Vec<String>,
    #[serde(default)]
    pub output_paths: Vec<String>,
    #[serde(default = "NormalizerMutationKind::all")]
    pub mutations: Vec<NormalizerMutationKind>,
    #[serde(default)]
    pub gradle_args: Vec<String>,
    #[serde(default = "default_max_diff_entries")]
    pub max_diff_entries: usize,
}

impl Default for VerifyNormalizersConfig {
    fn default() -> Self {
        Self {
            project_dir: PathBuf::from("."),
            tasks: vec!["build".to_string()],
            target_inputs: Vec::new(),
            output_paths: Vec::new(),
            mutations: NormalizerMutationKind::all(),
            gradle_args: Vec::new(),
            max_diff_entries: default_max_diff_entries(),
        }
    }
}

/// Report returned by [`verify_normalizers`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifyNormalizersReport {
    pub tasks: Vec<String>,
    pub candidate_inputs: Vec<String>,
    pub mutations_tested: usize,
    pub blindspots_found: usize,
    pub findings: Vec<NormalizerBlindspotFinding>,
    pub passed: bool,
    pub summary: String,
}

/// Configuration for seeded input fuzzing ([`fuzz_task_inputs`]).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuzzInputsConfig {
    pub project_dir: PathBuf,
    pub tasks: Vec<String>,
    #[serde(default)]
    pub target_inputs: Vec<String>,
    #[serde(default)]
    pub output_paths: Vec<String>,
    #[serde(default = "default_fuzz_seed")]
    pub seed: u64,
    #[serde(default = "default_fuzz_iterations")]
    pub iterations: usize,
    #[serde(default)]
    pub gradle_args: Vec<String>,
    #[serde(default = "default_max_diff_entries")]
    pub max_diff_entries: usize,
}

impl Default for FuzzInputsConfig {
    fn default() -> Self {
        Self {
            project_dir: PathBuf::from("."),
            tasks: vec!["build".to_string()],
            target_inputs: Vec::new(),
            output_paths: Vec::new(),
            seed: default_fuzz_seed(),
            iterations: default_fuzz_iterations(),
            gradle_args: Vec::new(),
            max_diff_entries: default_max_diff_entries(),
        }
    }
}

/// Outcome of a single seeded input-fuzzing iteration.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuzzMutationResult {
    pub iteration: usize,
    pub derived_seed: u64,
    pub mutated_file: String,
    pub mutation_description: String,
    pub incremental_outcome: String,
    pub incremental_skipped: bool,
    pub outputs_identical: bool,
    pub stale_cache_bug: bool,
    pub diff_summary: String,
    pub diff_categories: Vec<DiffCategory>,
}

/// Report returned by [`fuzz_task_inputs`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FuzzInputsReport {
    pub seed: u64,
    pub tasks: Vec<String>,
    pub iterations_run: usize,
    pub stale_cache_bugs: usize,
    pub results: Vec<FuzzMutationResult>,
    pub passed: bool,
    pub summary: String,
}

const fn default_max_diff_entries() -> usize {
    64
}

const fn default_fuzz_seed() -> u64 {
    0x5245_5749_4E44_0001
}

const fn default_fuzz_iterations() -> usize {
    8
}

fn normalize_rel(raw: &str) -> String {
    raw.trim()
        .replace('\\', "/")
        .trim_start_matches("./")
        .to_string()
}

fn is_scaffolding_or_ignored(rel: &str) -> bool {
    let file_name = Path::new(rel)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    matches!(
        file_name,
        "settings.gradle"
            | "settings.gradle.kts"
            | "build.gradle"
            | "build.gradle.kts"
            | "gradle.properties"
            | "gradlew"
            | "gradlew.bat"
    ) || rel.starts_with("gradle/")
        || rel.starts_with("buildSrc/")
        || rel.starts_with(".git/")
        || rel.starts_with(".gradle/")
        || rel.starts_with("build/")
        || rel.starts_with("target/")
        || rel.starts_with(".rewind")
}

fn discover_inputs_from_manifests(project_dir: &Path, tasks: &[String]) -> Vec<String> {
    let candidates = [
        project_dir.join("build/reports/rewind/cache-fingerprints.json"),
        project_dir.join("build/reports/rewind/task-io-manifest.json"),
        project_dir.join(".rewind/task-io-manifest.json"),
    ];
    let mut inputs = BTreeSet::new();
    for path in candidates {
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let Some(arr) = val.get("tasks").and_then(|v| v.as_array()) else {
            continue;
        };
        for item in arr {
            let Some(obj) = item.as_object() else { continue };
            let Some(tp) = obj.get("taskPath").and_then(|v| v.as_str()) else {
                continue;
            };
            let matches_task = tasks.iter().any(|t| {
                tp == t || tp.trim_start_matches(':') == t.trim_start_matches(':')
            });
            if !matches_task {
                continue;
            }
            match obj.get("inputFiles") {
                Some(Value::Array(list)) => {
                    for f in list {
                        if let Some(s) = f.as_str() {
                            let rel = normalize_rel(s);
                            if project_dir.join(&rel).is_file() {
                                inputs.insert(rel);
                            }
                        } else if let Some(s) = f.get("path").and_then(|v| v.as_str()) {
                            let rel = normalize_rel(s);
                            if project_dir.join(&rel).is_file() {
                                inputs.insert(rel);
                            }
                        }
                    }
                }
                Some(Value::Object(map)) => {
                    for k in map.keys() {
                        let rel = normalize_rel(k);
                        if project_dir.join(&rel).is_file() {
                            inputs.insert(rel);
                        }
                    }
                }
                _ => {}
            }
        }
        if !inputs.is_empty() {
            break;
        }
    }
    inputs.into_iter().collect()
}

fn discover_candidate_inputs(project_dir: &Path, tasks: &[String], explicit: &[String]) -> Result<Vec<String>> {
    if !explicit.is_empty() {
        let mut out = BTreeSet::new();
        for p in explicit {
            let rel = normalize_rel(p);
            if !project_dir.join(&rel).is_file() {
                bail!("target input '{}' does not exist in '{}'", rel, project_dir.display());
            }
            out.insert(rel);
        }
        return Ok(out.into_iter().collect());
    }

    let from_manifest = discover_inputs_from_manifests(project_dir, tasks);
    if !from_manifest.is_empty() {
        return Ok(from_manifest);
    }

    let mut files = BTreeSet::new();
    for entry in walkdir::WalkDir::new(project_dir).follow_links(false) {
        let entry = entry?;
        if !entry.file_type().is_file() {
            continue;
        }
        let Ok(rel) = entry.path().strip_prefix(project_dir) else {
            continue;
        };
        let rel_norm = normalize_rel(&rel.to_string_lossy());
        if !is_scaffolding_or_ignored(&rel_norm) {
            files.insert(rel_norm);
        }
    }

    if files.is_empty() {
        bail!(
            "no candidate input files found in '{}'",
            project_dir.display()
        );
    }
    Ok(files.into_iter().collect())
}

fn parse_incremental_skip(stdout: &str, stderr: &str, tasks: &[String]) -> (bool, String, String) {
    let mut skipped_tasks = Vec::new();
    let mut executed_tasks = Vec::new();
    let mut saw_any_task_line = false;

    for line in stdout.lines().chain(stderr.lines()) {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix("> Task ") else {
            continue;
        };
        saw_any_task_line = true;
        let parts: Vec<&str> = rest.split_whitespace().collect();
        if parts.is_empty() {
            continue;
        }
        let task_path = parts[0];
        let matches = tasks.is_empty()
            || tasks.iter().any(|t| {
                task_path == t || task_path.trim_start_matches(':') == t.trim_start_matches(':')
            });
        if !matches {
            continue;
        }
        match parts.last().copied() {
            Some("UP-TO-DATE") => skipped_tasks.push((task_path.to_string(), "UP-TO-DATE".to_string())),
            Some("FROM-CACHE") => skipped_tasks.push((task_path.to_string(), "FROM-CACHE".to_string())),
            _ => executed_tasks.push(task_path.to_string()),
        }
    }

    if !skipped_tasks.is_empty() {
        let (task, outcome) = &skipped_tasks[0];
        return (true, outcome.clone(), task.clone());
    }
    if !executed_tasks.is_empty() {
        return (false, "EXECUTED".to_string(), executed_tasks[0].clone());
    }

    if !saw_any_task_line {
        let combined = format!("{stdout}\n{stderr}");
        if combined.contains("UP-TO-DATE") {
            return (
                true,
                "UP-TO-DATE".to_string(),
                tasks.first().cloned().unwrap_or_else(|| ":task".to_string()),
            );
        }
        if combined.contains("FROM-CACHE") {
            return (
                true,
                "FROM-CACHE".to_string(),
                tasks.first().cloned().unwrap_or_else(|| ":task".to_string()),
            );
        }
    }

    (
        false,
        "EXECUTED".to_string(),
        tasks.first().cloned().unwrap_or_else(|| ":task".to_string()),
    )
}

fn snapshot_outputs_to_dir(
    workspace: &Path,
    snapshot_dir: &Path,
    explicit_outputs: &[String],
) -> Result<()> {
    let rel_paths = collect_output_paths(workspace, workspace, explicit_outputs)?;
    for rel in rel_paths {
        let src = workspace.join(&rel);
        if !src.is_file() {
            continue;
        }
        let dst = snapshot_dir.join(&rel);
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(&src, &dst).with_context(|| {
            format!(
                "failed to snapshot output '{}' to '{}'",
                src.display(),
                dst.display()
            )
        })?;
    }
    Ok(())
}

fn apply_normalizer_mutation(
    workspace: &Path,
    rel_file: &str,
    kind: NormalizerMutationKind,
) -> Result<String> {
    let target = workspace.join(rel_file);
    if !target.is_file() {
        bail!("cannot mutate missing file '{}'", target.display());
    }

    match kind {
        NormalizerMutationKind::TimestampTouch => {
            let file = fs::OpenOptions::new()
                .write(true)
                .open(&target)
                .with_context(|| format!("failed to open '{}' for mtime touch", target.display()))?;
            let future = SystemTime::now() + Duration::from_secs(60);
            file.set_modified(future)
                .with_context(|| format!("failed to set mtime on '{}'", target.display()))?;
            Ok(format!("Touched modification timestamp of '{rel_file}' (+60s)"))
        }
        NormalizerMutationKind::NonAbiResourceOrCommentEdit => {
            let mut content = fs::read_to_string(&target)
                .unwrap_or_else(|_| String::from_utf8_lossy(&fs::read(&target).unwrap_or_default()).into_owned());
            let ext = target
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let addition = match ext.as_str() {
                "java" | "kt" | "kts" | "groovy" | "rs" | "js" | "ts" | "c" | "cpp" => {
                    "\n// rewind-normalizer-probe\n"
                }
                "xml" | "html" | "svg" => "\n<!-- rewind-normalizer-probe -->\n",
                "json" => "\n",
                _ => "\n# rewind-normalizer-probe\n",
            };
            content.push_str(addition);
            fs::write(&target, content)?;
            Ok(format!(
                "Appended non-ABI comment/whitespace probe to '{rel_file}'"
            ))
        }
        NormalizerMutationKind::FileRename => {
            let file_name = target
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("input");
            let parent = target.parent().unwrap_or(workspace);
            let probe_subdir_name = if parent
                .file_name()
                .and_then(|n| n.to_str())
                == Some("rewind_renamed_probe")
            {
                "rewind_renamed_probe_2"
            } else {
                "rewind_renamed_probe"
            };
            let new_dir = parent.join(probe_subdir_name);
            fs::create_dir_all(&new_dir)?;
            let new_target = new_dir.join(file_name);
            fs::rename(&target, &new_target).with_context(|| {
                format!(
                    "failed to rename '{}' to '{}'",
                    target.display(),
                    new_target.display()
                )
            })?;
            let new_rel = new_target
                .strip_prefix(workspace)
                .unwrap_or(&new_target)
                .to_string_lossy()
                .replace('\\', "/");
            Ok(format!(
                "Moved '{rel_file}' to '{new_rel}' (same basename, changed relative directory)"
            ))
        }
        NormalizerMutationKind::LineEndingFlip => {
            let content = fs::read_to_string(&target)
                .with_context(|| format!("failed to read '{}' as UTF-8", target.display()))?;
            let flipped = if content.contains("\r\n") {
                content.replace("\r\n", "\n")
            } else if content.contains('\n') {
                content.replace('\n', "\r\n")
            } else {
                format!("{content}\r\n")
            };
            fs::write(&target, flipped)?;
            Ok(format!("Flipped line endings (LF <-> CRLF) in '{rel_file}'"))
        }
    }
}

fn remediation_for_normalizer_kind(kind: NormalizerMutationKind) -> String {
    match kind {
        NormalizerMutationKind::TimestampTouch => {
            "Configure file normalization independent of mtime (avoid reading file timestamps inside task actions).".to_string()
        }
        NormalizerMutationKind::NonAbiResourceOrCommentEdit => {
            "Use @PathSensitive(PathSensitivity.RELATIVE) without overly broad comment/resource normalization if comments or resource bytes affect outputs.".to_string()
        }
        NormalizerMutationKind::FileRename => {
            "Replace @PathSensitive(PathSensitivity.NAME_ONLY) with @PathSensitive(PathSensitivity.RELATIVE) when directory structure or relative paths affect task outputs.".to_string()
        }
        NormalizerMutationKind::LineEndingFlip => {
            "Avoid LineEndingNormalization.NORMALIZE when task outputs preserve raw line endings or byte hashes.".to_string()
        }
    }
}

/// Probe normalizer blindspots using the real `gradlew` binary.
pub fn verify_normalizers(cfg: &VerifyNormalizersConfig) -> Result<VerifyNormalizersReport> {
    verify_normalizers_with_runner(cfg, run_gradlew_command)
}

/// Probe normalizer blindspots across isolated clones using a custom/mock runner.
pub fn verify_normalizers_with_runner<F>(
    cfg: &VerifyNormalizersConfig,
    mut runner: F,
) -> Result<VerifyNormalizersReport>
where
    F: FnMut(&GradleInvocation) -> Result<GradleInvocationOutput>,
{
    if cfg.tasks.is_empty() {
        bail!("verify_normalizers requires at least one task");
    }
    if !cfg.project_dir.is_dir() {
        bail!(
            "project_dir '{}' is not a directory",
            cfg.project_dir.display()
        );
    }

    let mutations = if cfg.mutations.is_empty() {
        NormalizerMutationKind::all()
    } else {
        cfg.mutations.clone()
    };

    let candidates =
        discover_candidate_inputs(&cfg.project_dir, &cfg.tasks, &cfg.target_inputs)?;
    let target_file = &candidates[0];

    let mut findings = Vec::new();
    let mut mutations_tested = 0usize;

    for &kind in &mutations {
        for candidate in &candidates {
            // Test all candidates if explicitly provided, otherwise test the primary candidate
            // (and up to 2 candidates for broad coverage without excessive Gradle runs).
            if cfg.target_inputs.is_empty() && candidate != target_file && candidates.len() > 2 && candidate != &candidates[1] {
                continue;
            }
            mutations_tested += 1;

            let eval = run_incremental_vs_clean_probe(
                &cfg.project_dir,
                &cfg.tasks,
                &cfg.output_paths,
                &cfg.gradle_args,
                cfg.max_diff_entries,
                &mut runner,
                |ws| apply_normalizer_mutation(ws, candidate, kind),
            )?;

            if eval.incremental_skipped && !eval.outputs_identical {
                findings.push(NormalizerBlindspotFinding {
                    task_path: eval.task_path,
                    mutation_kind: kind,
                    mutated_file: candidate.clone(),
                    detail: format!(
                        "{}; incremental build stayed {}, yet --rerun-tasks changed outputs.",
                        eval.mutation_detail, eval.incremental_outcome
                    ),
                    incremental_outcome: eval.incremental_outcome,
                    incremental_skipped: true,
                    clean_diff_summary: eval.diff_summary,
                    diff_categories: eval.diff_categories,
                    remediation: remediation_for_normalizer_kind(kind),
                });
            }
        }
    }

    let blindspots_found = findings.len();
    let passed = blindspots_found == 0;
    let summary = if passed {
        format!(
            "Verified {mutations_tested} normalizer mutation(s) across {} task(s): no blindspots detected.",
            cfg.tasks.len()
        )
    } else {
        format!(
            "Detected {blindspots_found} normalizer blindspot(s) across {mutations_tested} mutation(s)."
        )
    };

    Ok(VerifyNormalizersReport {
        tasks: cfg.tasks.clone(),
        candidate_inputs: candidates,
        mutations_tested,
        blindspots_found,
        findings,
        passed,
        summary,
    })
}

/// Seeded task-input fuzzer using the real `gradlew` binary.
pub fn fuzz_task_inputs(cfg: &FuzzInputsConfig) -> Result<FuzzInputsReport> {
    fuzz_task_inputs_with_runner(cfg, run_gradlew_command)
}

/// Seeded task-input fuzzer using a custom/mock runner and `SplitMix64`.
pub fn fuzz_task_inputs_with_runner<F>(
    cfg: &FuzzInputsConfig,
    mut runner: F,
) -> Result<FuzzInputsReport>
where
    F: FnMut(&GradleInvocation) -> Result<GradleInvocationOutput>,
{
    if cfg.tasks.is_empty() {
        bail!("fuzz_task_inputs requires at least one task");
    }
    if !cfg.project_dir.is_dir() {
        bail!(
            "project_dir '{}' is not a directory",
            cfg.project_dir.display()
        );
    }

    let candidates =
        discover_candidate_inputs(&cfg.project_dir, &cfg.tasks, &cfg.target_inputs)?;
    let iterations = cfg.iterations.max(1);
    let mut rng = SplitMix64::new(cfg.seed);
    let mut results = Vec::with_capacity(iterations);

    for iteration in 0..iterations {
        let derived_seed = rng.next_u64();
        let file_idx = rng.next_bound(candidates.len() as u64) as usize;
        let strategy_idx = rng.next_bound(5) as usize;
        let mutated_file = candidates[file_idx].clone();

        let eval = run_incremental_vs_clean_probe(
            &cfg.project_dir,
            &cfg.tasks,
            &cfg.output_paths,
            &cfg.gradle_args,
            cfg.max_diff_entries,
            &mut runner,
            |ws| apply_seeded_fuzz_mutation(ws, &mutated_file, strategy_idx, derived_seed),
        )?;

        let stale_cache_bug = eval.incremental_skipped && !eval.outputs_identical;
        results.push(FuzzMutationResult {
            iteration,
            derived_seed,
            mutated_file,
            mutation_description: eval.mutation_detail,
            incremental_outcome: eval.incremental_outcome,
            incremental_skipped: eval.incremental_skipped,
            outputs_identical: eval.outputs_identical,
            stale_cache_bug,
            diff_summary: eval.diff_summary,
            diff_categories: eval.diff_categories,
        });
    }

    let stale_cache_bugs = results.iter().filter(|r| r.stale_cache_bug).count();
    let passed = stale_cache_bugs == 0;
    let summary = if passed {
        format!(
            "Fuzzed {} input mutation(s) with seed {}: no stale-cache bugs observed.",
            results.len(),
            cfg.seed
        )
    } else {
        format!(
            "Fuzzed {} input mutation(s) with seed {}: detected {stale_cache_bugs} stale-cache bug(s) where incremental build skipped work despite changed outputs.",
            results.len(),
            cfg.seed
        )
    };

    Ok(FuzzInputsReport {
        seed: cfg.seed,
        tasks: cfg.tasks.clone(),
        iterations_run: results.len(),
        stale_cache_bugs,
        results,
        passed,
        summary,
    })
}

fn apply_seeded_fuzz_mutation(
    workspace: &Path,
    rel_file: &str,
    strategy_idx: usize,
    derived_seed: u64,
) -> Result<String> {
    match strategy_idx {
        0 => apply_normalizer_mutation(workspace, rel_file, NormalizerMutationKind::TimestampTouch),
        1 => apply_normalizer_mutation(
            workspace,
            rel_file,
            NormalizerMutationKind::NonAbiResourceOrCommentEdit,
        ),
        2 => apply_normalizer_mutation(workspace, rel_file, NormalizerMutationKind::FileRename),
        3 => apply_normalizer_mutation(workspace, rel_file, NormalizerMutationKind::LineEndingFlip),
        _ => {
            let target = workspace.join(rel_file);
            let mut content = fs::read_to_string(&target).unwrap_or_default();
            content.push_str(&format!("\n# fuzz-seed={derived_seed:016x}\n"));
            fs::write(&target, content)?;
            Ok(format!(
                "Appended seeded payload (0x{derived_seed:016x}) to '{rel_file}'"
            ))
        }
    }
}

struct ProbeEvalOutcome {
    task_path: String,
    mutation_detail: String,
    incremental_outcome: String,
    incremental_skipped: bool,
    outputs_identical: bool,
    diff_summary: String,
    diff_categories: Vec<DiffCategory>,
}

fn run_incremental_vs_clean_probe<F, M>(
    project_dir: &Path,
    tasks: &[String],
    output_paths: &[String],
    gradle_args: &[String],
    max_diff_entries: usize,
    runner: &mut F,
    mutate: M,
) -> Result<ProbeEvalOutcome>
where
    F: FnMut(&GradleInvocation) -> Result<GradleInvocationOutput>,
    M: FnOnce(&Path) -> Result<String>,
{
    let temp = TempDirGuard::new("input-fuzz")?;
    let ws = temp.path().join("workspace");
    let inc_snapshot = temp.path().join("incremental-outputs");
    fs::create_dir_all(&inc_snapshot)?;
    copy_project_for_build(project_dir, &ws)?;

    // 1. Baseline build to establish incremental state.
    let mut base_args = tasks.to_vec();
    base_args.extend(["--no-daemon".to_string(), "--max-workers=2".to_string()]);
    base_args.extend(gradle_args.iter().cloned());
    let base_out = runner(&GradleInvocation {
        work_dir: ws.clone(),
        args: base_args.clone(),
    })?;
    if base_out.exit_code != 0 {
        bail!(
            "baseline build failed (exit {}): {}",
            base_out.exit_code,
            base_out.stderr
        );
    }

    // 2. Apply input mutation.
    let mutation_detail = mutate(&ws)?;

    // 3. Incremental build (must NOT pass --rerun-tasks).
    let inc_out = runner(&GradleInvocation {
        work_dir: ws.clone(),
        args: base_args,
    })?;
    if inc_out.exit_code != 0 {
        bail!(
            "incremental build failed after mutation ({mutation_detail}, exit {}): {}",
            inc_out.exit_code,
            inc_out.stderr
        );
    }
    let (incremental_skipped, incremental_outcome, task_path) =
        parse_incremental_skip(&inc_out.stdout, &inc_out.stderr, tasks);

    snapshot_outputs_to_dir(&ws, &inc_snapshot, output_paths)?;

    // 4. Clean --rerun-tasks --no-build-cache rebuild in the mutated workspace.
    let mut rerun_args = tasks.to_vec();
    rerun_args.extend([
        "--rerun-tasks".to_string(),
        "--no-build-cache".to_string(),
        "--no-daemon".to_string(),
        "--max-workers=2".to_string(),
    ]);
    rerun_args.extend(gradle_args.iter().cloned());
    let clean_out = runner(&GradleInvocation {
        work_dir: ws.clone(),
        args: rerun_args,
    })?;
    if clean_out.exit_code != 0 {
        bail!(
            "clean --rerun-tasks build failed after mutation ({mutation_detail}, exit {}): {}",
            clean_out.exit_code,
            clean_out.stderr
        );
    }

    // 5. Compare incremental snapshot vs clean outputs via artifact_diff.
    let cmp = compare_build_outputs(&inc_snapshot, &ws, output_paths, max_diff_entries)?;
    let diff_summary = cmp
        .diffs
        .iter()
        .filter(|d| !d.identical)
        .map(|d| format!("{}: {}", d.relative_path, d.summary))
        .collect::<Vec<_>>()
        .join("; ");

    Ok(ProbeEvalOutcome {
        task_path,
        mutation_detail,
        incremental_outcome,
        incremental_skipped,
        outputs_identical: cmp.all_identical,
        diff_summary: if diff_summary.is_empty() {
            "all outputs identical".to_string()
        } else {
            diff_summary
        },
        diff_categories: cmp.categories,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_resource_project(root: &Path) {
        fs::create_dir_all(root.join("src/main/resources/sub")).unwrap();
        fs::write(root.join("settings.gradle"), "rootProject.name = 'res'\n").unwrap();
        fs::write(root.join("build.gradle"), "// build\n").unwrap();
        fs::write(root.join("gradlew"), "#!/bin/sh\nexit 0\n").unwrap();
        fs::write(
            root.join("src/main/resources/sub/config.properties"),
            "mode=prod\n",
        )
        .unwrap();
    }

    fn walk_resource_rel_paths(root: &Path) -> Vec<String> {
        let res_root = root.join("src/main/resources");
        let mut out = BTreeSet::new();
        for entry in walkdir::WalkDir::new(&res_root) {
            let entry = entry.unwrap();
            if entry.file_type().is_file() {
                let rel = entry.path().strip_prefix(&res_root).unwrap();
                let content = fs::read_to_string(entry.path()).unwrap();
                out.insert(format!(
                    "{}={}",
                    rel.to_string_lossy().replace('\\', "/"),
                    content.trim()
                ));
            }
        }
        out.into_iter().collect()
    }

    #[test]
    fn verify_normalizers_detects_name_only_rename_blindspot() {
        let proj = tempfile::tempdir().unwrap();
        create_resource_project(proj.path());

        let cfg = VerifyNormalizersConfig {
            project_dir: proj.path().to_path_buf(),
            tasks: vec![":packageResources".to_string()],
            target_inputs: vec!["src/main/resources/sub/config.properties".to_string()],
            output_paths: vec!["build/resources/manifest.txt".to_string()],
            mutations: vec![NormalizerMutationKind::FileRename],
            gradle_args: Vec::new(),
            max_diff_entries: 32,
        };

        // Simulate a buggy @PathSensitive(NAME_ONLY) task:
        // On incremental run after FileRename (same filename, moved subdir), it emits UP-TO-DATE
        // and leaves the old manifest! On --rerun-tasks, it writes the actual relative paths.
        let report = verify_normalizers_with_runner(&cfg, |inv| {
            let manifest = inv.work_dir.join("build/resources/manifest.txt");
            fs::create_dir_all(manifest.parent().unwrap())?;
            let is_rerun = inv.args.contains(&"--rerun-tasks".to_string());

            if !manifest.exists() || is_rerun {
                let listing = walk_resource_rel_paths(&inv.work_dir).join("\n");
                fs::write(&manifest, listing)?;
                return Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :packageResources\nBUILD SUCCESSFUL\n".to_string(),
                    stderr: String::new(),
                });
            }

            // Incremental run falsely skips because NAME_ONLY only hashes basename `config.properties`.
            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :packageResources UP-TO-DATE\nBUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();

        assert!(!report.passed);
        assert_eq!(report.blindspots_found, 1);
        assert_eq!(
            report.findings[0].mutation_kind,
            NormalizerMutationKind::FileRename
        );
        assert!(report.findings[0].incremental_skipped);
        assert_eq!(report.findings[0].incremental_outcome, "UP-TO-DATE");
        assert!(report.findings[0].remediation.contains("NAME_ONLY"));
    }

    #[test]
    fn fuzz_task_inputs_detects_stale_cache_resource_mutation() {
        let proj = tempfile::tempdir().unwrap();
        create_resource_project(proj.path());

        let cfg = FuzzInputsConfig {
            project_dir: proj.path().to_path_buf(),
            tasks: vec![":processResources".to_string()],
            target_inputs: vec!["src/main/resources/sub/config.properties".to_string()],
            output_paths: vec!["build/out.txt".to_string()],
            seed: 42,
            iterations: 6,
            gradle_args: Vec::new(),
            max_diff_entries: 32,
        };

        // Simulate a task whose cache key ignores resource edits/renames/line-endings:
        // incremental returns FROM-CACHE (not updating build/out.txt), whereas --rerun-tasks
        // packages the live resource bytes into build/out.txt!
        let report = fuzz_task_inputs_with_runner(&cfg, |inv| {
            let out = inv.work_dir.join("build/out.txt");
            fs::create_dir_all(out.parent().unwrap())?;
            let is_rerun = inv.args.contains(&"--rerun-tasks".to_string());

            if !out.exists() || is_rerun {
                let listing = walk_resource_rel_paths(&inv.work_dir).join("\n");
                fs::write(&out, listing)?;
                return Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :processResources\n".to_string(),
                    stderr: String::new(),
                });
            }

            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :processResources FROM-CACHE\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();

        assert_eq!(report.seed, 42);
        assert_eq!(report.iterations_run, 6);
        assert!(!report.passed);
        assert!(report.stale_cache_bugs >= 1);
        assert!(report
            .results
            .iter()
            .any(|r| r.stale_cache_bug && r.incremental_outcome == "FROM-CACHE"));
    }

    #[test]
    fn verify_normalizers_passes_when_task_reexecutes_on_real_output_change() {
        let proj = tempfile::tempdir().unwrap();
        create_resource_project(proj.path());

        let cfg = VerifyNormalizersConfig {
            project_dir: proj.path().to_path_buf(),
            tasks: vec![":processResources".to_string()],
            target_inputs: vec!["src/main/resources/sub/config.properties".to_string()],
            output_paths: vec!["build/out.txt".to_string()],
            mutations: NormalizerMutationKind::all(),
            gradle_args: Vec::new(),
            max_diff_entries: 32,
        };

        let mut last_snapshot = String::new();
        let report = verify_normalizers_with_runner(&cfg, |inv| {
            let out = inv.work_dir.join("build/out.txt");
            fs::create_dir_all(out.parent().unwrap())?;
            let current = walk_resource_rel_paths(&inv.work_dir).join("\n");
            let is_rerun = inv.args.contains(&"--rerun-tasks".to_string());

            if !out.exists() || is_rerun || current != last_snapshot {
                last_snapshot = current.clone();
                fs::write(&out, current)?;
                return Ok(GradleInvocationOutput {
                    exit_code: 0,
                    stdout: "> Task :processResources\n".to_string(),
                    stderr: String::new(),
                });
            }

            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "> Task :processResources UP-TO-DATE\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();

        assert!(report.passed);
        assert_eq!(report.blindspots_found, 0);
        assert_eq!(report.mutations_tested, 4);
    }
}
