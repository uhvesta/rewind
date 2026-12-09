use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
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
}

fn default_seeds() -> u64 {
    10
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ConflictingTaskPair {
    pub earlier_in_pass: String,
    pub later_in_pass: String,
    pub pass_count: usize,
    pub fail_count: usize,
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

fn hash_output_files(project_dir: &Path, output_files: &[String]) -> Result<BTreeMap<String, String>> {
    let mut hashes = BTreeMap::new();
    for rel in output_files {
        let p = project_dir.join(rel);
        let val = if p.is_file() {
            let bytes =
                fs::read(&p).with_context(|| format!("failed to read output file {}", p.display()))?;
            let digest = Sha256::digest(&bytes);
            format!("sha256:{}", hex::encode(digest))
        } else {
            "missing".to_string()
        };
        hashes.insert(rel.clone(), val);
    }
    Ok(hashes)
}

fn build_error_excerpt(stdout: &[u8], stderr: &[u8]) -> String {
    let err_str = String::from_utf8_lossy(stderr);
    let out_str = String::from_utf8_lossy(stdout);
    let source = if !err_str.trim().is_empty() {
        err_str.as_ref()
    } else {
        out_str.as_ref()
    };

    let lines: Vec<&str> = source.lines().collect();
    let tail = if lines.len() > 40 {
        &lines[lines.len() - 40..]
    } else {
        &lines[..]
    };
    let joined = tail.join("\n");
    if joined.len() > 2000 {
        joined[joined.len() - 2000..].to_string()
    } else {
        joined
    }
}

fn resolve_gradlew(project_dir: &Path) -> Result<PathBuf> {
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

pub fn run_gradle_check_build(params: &GradleCheckBuildParams) -> Result<GradleCheckBuildReport> {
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
    let gradlew = resolve_gradlew(&project_dir)?;
    let task_order_path = project_dir.join("build/reports/rewind/task-order.txt");
    let stop_on_conflict = params.stop_on_conflict.unwrap_or(false);
    let has_output_files = !params.output_files.is_empty();
    let overall_started = Instant::now();

    let mut outcomes = Vec::with_capacity(params.seeds as usize);
    let mut saw_pass = false;
    let mut saw_fail = false;
    let mut seen_output_hashes: BTreeSet<BTreeMap<String, String>> = BTreeSet::new();

    for offset in 0..params.seeds {
        let seed = params.base_seed + offset;
        if task_order_path.exists() {
            let _ = fs::remove_file(&task_order_path);
        }

        let mut cmd = Command::new(&gradlew);
        cmd.current_dir(&project_dir);
        cmd.args(&params.tasks);
        cmd.arg("--rerun-tasks");
        cmd.arg("--no-build-cache");
        cmd.arg(format!("-Prewind.taskOrderSeed={seed}"));
        cmd.args(&params.gradle_args);

        let started = Instant::now();
        let output = cmd.output().with_context(|| {
            format!(
                "failed to execute {} for seed {seed}",
                gradlew.display()
            )
        })?;
        let duration_ms = started.elapsed().as_millis() as u64;
        let exit_code = output.status.code().unwrap_or(-1);

        let task_order = if task_order_path.is_file() {
            let raw = fs::read_to_string(&task_order_path).with_context(|| {
                format!("failed to read {}", task_order_path.display())
            })?;
            parse_task_order_text(&raw)
        } else {
            Vec::new()
        };

        let output_hashes = hash_output_files(&project_dir, &params.output_files)?;
        let error_excerpt = if exit_code != 0 {
            build_error_excerpt(&output.stdout, &output.stderr)
        } else {
            String::new()
        };

        if exit_code == 0 {
            saw_pass = true;
        } else {
            saw_fail = true;
        }
        if has_output_files {
            seen_output_hashes.insert(output_hashes.clone());
        }

        outcomes.push(SeedBuildOutcome {
            seed,
            exit_code,
            duration_ms,
            task_order,
            error_excerpt,
            output_hashes,
        });

        if stop_on_conflict
            && ((saw_pass && saw_fail) || (has_output_files && seen_output_hashes.len() >= 2))
        {
            break;
        }
    }

    let mut report = summarize_gradle_outcomes(&outcomes, has_output_files);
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

    let mut analyzed_by_output_diff = false;
    let conflicting_task_pairs = if !passed_runs.is_empty() && !failed_runs.is_empty() {
        let pass_orders: Vec<&[String]> =
            passed_runs.iter().map(|o| o.task_order.as_slice()).collect();
        let fail_orders: Vec<&[String]> =
            failed_runs.iter().map(|o| o.task_order.as_slice()).collect();
        analyze_task_order_conflicts(&pass_orders, &fail_orders)
    } else if output_variants > 1 {
        analyzed_by_output_diff = true;
        // Group runs by output hashes: compare the most frequent variant against the rest.
        let mut counts: BTreeMap<&BTreeMap<String, String>, usize> = BTreeMap::new();
        for o in outcomes {
            *counts.entry(&o.output_hashes).or_insert(0) += 1;
        }
        let baseline = counts
            .into_iter()
            .max_by_key(|(_, c)| *c)
            .map(|(k, _)| k);
        if let Some(base_hashes) = baseline {
            let group_a: Vec<&[String]> = outcomes
                .iter()
                .filter(|o| &o.output_hashes == base_hashes)
                .map(|o| o.task_order.as_slice())
                .collect();
            let group_b: Vec<&[String]> = outcomes
                .iter()
                .filter(|o| &o.output_hashes != base_hashes)
                .map(|o| o.task_order.as_slice())
                .collect();
            analyze_task_order_conflicts(&group_a, &group_b)
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };

    let diagnosis = build_diagnosis(
        total_seeds,
        passed_runs.len(),
        failed_runs.len(),
        output_variants,
        analyzed_by_output_diff,
        &conflicting_task_pairs,
        outcomes.iter().any(|o| !o.task_order.is_empty()),
    );

    GradleCheckBuildReport {
        total_seeds,
        passed: passed_runs.len(),
        failed: failed_runs.len(),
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

fn index_map(order: &[String]) -> HashMap<&str, usize> {
    let mut map = HashMap::with_capacity(order.len());
    for (idx, task) in order.iter().enumerate() {
        map.entry(task.as_str()).or_insert(idx);
    }
    map
}

fn build_diagnosis(
    total_seeds: usize,
    passed: usize,
    failed: usize,
    output_variants: usize,
    analyzed_by_output_diff: bool,
    pairs: &[ConflictingTaskPair],
    had_task_order: bool,
) -> String {
    if failed == 0 && output_variants <= 1 {
        return format!(
            "All {total_seeds} task-order seeds passed cleanly{}.",
            if output_variants == 1 {
                " with deterministic output hashes (1 variant)"
            } else {
                ""
            }
        );
    }

    if passed == 0 {
        return format!(
            "All {total_seeds} task-order seeds failed (no passing seed to compare ordering against)."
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
            format!(
                "{} -> {} (passed {}x, failed {}x when reversed)",
                p.earlier_in_pass, p.later_in_pass, p.pass_count, p.fail_count
            )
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
        "Suggested fix: declare an explicit dependency or `{}.configure {{ mustRunAfter({}) }}`.",
        pairs[0].later_in_pass, pairs[0].earlier_in_pass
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stack_trace: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stack_frames_omitted: Option<usize>,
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
    let omitted = lines.len() - max_frames;
    (Some(lines[..max_frames].join("\n")), Some(omitted))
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

pub fn run_gradle_diagnose(params: &GradleDiagnoseParams) -> Result<GradleDiagnoseReport> {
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
            let (task_path, failure_type, message, raw_stack) = match entry {
                RawFailedTaskEntry::Path(p) => (p.trim().to_string(), None, None, None),
                RawFailedTaskEntry::Obj(obj) => {
                    let st = obj.stack_trace.as_ref().map(RawStackTrace::as_string);
                    let msg = non_empty_opt(obj.message.clone()).or_else(|| {
                        obj.failures.iter().find_map(RawFailureDetail::best_message)
                    });
                    (
                        obj.path.trim().to_string(),
                        non_empty_opt(obj.failure_type.clone()),
                        msg,
                        non_empty_opt(st),
                    )
                }
            };
            if task_path.is_empty() || !seen_failed_tasks.insert(task_path.clone()) {
                continue;
            }
            let (stack_trace, stack_frames_omitted) =
                truncate_stack_trace(raw_stack.as_deref(), params.max_stack_frames);
            failed_tasks.push(DiagnosedFailedTask {
                task_path,
                failure_type,
                message,
                stack_trace,
                stack_frames_omitted,
            });
        }
    }

    let xml_files = collect_junit_xml_files(&project_dir)?;
    let xml_files_scanned = xml_files.len();
    for xml_path in &xml_files {
        let Ok(xml_content) = fs::read_to_string(xml_path) else {
            continue;
        };
        let inferred_task = infer_test_task_path_from_xml(&project_dir, xml_path);
        let parsed = parse_junit_xml_failures(&xml_content, inferred_task.as_deref());
        test_candidates.extend(parsed);
    }

    let failed_tests = merge_test_candidates(test_candidates, params.max_stack_frames);

    let project_dir_str = project_dir.to_string_lossy().into_owned();
    let mut next_actions: Vec<DiagnoseNextAction> = Vec::new();
    for ft in &failed_tests {
        next_actions.push(DiagnoseNextAction {
            tool: "rewind_check".to_string(),
            args: json!({
                "target": format!("{}#{}", ft.class_name, ft.method_name),
                "runtime": "jvm",
                "seeds": 50
            }),
            reason: "Determine if test failure is a concurrency/timing flake and find decidingStep"
                .to_string(),
        });
    }

    for task in &failed_tasks {
        let covered_by_test_failures = !failed_tests.is_empty()
            && (failed_tests
                .iter()
                .any(|ft| ft.task_path.as_deref() == Some(task.task_path.as_str()))
                || is_test_task_path(&task.task_path));
        if covered_by_test_failures {
            continue;
        }
        next_actions.push(DiagnoseNextAction {
            tool: "rewind_gradle_check_build".to_string(),
            args: json!({
                "project_dir": project_dir_str,
                "tasks": [task.task_path],
                "seeds": 10
            }),
            reason: "Determine if task failure is a task-order / missing-dependency build flake"
                .to_string(),
        });
    }

    let report_status = raw_report
        .as_ref()
        .and_then(|r| non_empty_opt(r.status.clone()));
    let has_failures = !failed_tests.is_empty() || !failed_tasks.is_empty();
    let report_indicates_pass = matches!(
        report_status.as_deref().map(str::to_ascii_lowercase).as_deref(),
        Some("passed" | "pass" | "success" | "ok" | "no_failures_found")
    );

    let status = if has_failures {
        report_status
            .filter(|_| !report_indicates_pass)
            .unwrap_or_else(|| "failed".to_string())
    } else if let Some(st) = report_status.filter(|_| !report_indicates_pass) {
        st
    } else {
        "no_failures_found".to_string()
    };

    let kind = if status == "no_failures_found" {
        None
    } else {
        raw_report
            .as_ref()
            .and_then(|r| non_empty_opt(r.kind.clone()))
            .or_else(|| {
                if !failed_tests.is_empty() {
                    Some("test_failure".to_string())
                } else if !failed_tasks.is_empty() {
                    Some("build_failure".to_string())
                } else {
                    None
                }
            })
    };

    let executed_tasks = raw_report
        .as_ref()
        .map(|r| {
            r.executed_tasks
                .iter()
                .map(|t| t.as_path().to_string())
                .collect()
        })
        .unwrap_or_default();

    Ok(GradleDiagnoseReport {
        status,
        kind,
        project_dir: project_dir_str,
        report_path: report_path.to_string_lossy().into_owned(),
        report_found,
        xml_files_scanned,
        schema_version: raw_report.as_ref().and_then(|r| r.schema_version.clone()),
        gradle_version: raw_report.as_ref().and_then(|r| r.gradle_version.clone()),
        java_version: raw_report.as_ref().and_then(|r| r.java_version.clone()),
        task_order_seed: raw_report.as_ref().and_then(|r| r.task_order_seed.clone()),
        rewind_seed: raw_report.as_ref().and_then(|r| r.rewind_seed.clone()),
        executed_tasks,
        failed_tasks,
        failed_tests,
        next_actions,
    })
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
        };

        let report = run_gradle_check_build(&params).unwrap();
        assert_eq!(report.total_seeds, 2);
        assert_eq!(report.passed, 2);
        assert_eq!(report.failed, 0);
        assert_eq!(report.output_variants, 2);
        assert_eq!(report.unique_task_orders, 2);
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
        assert_eq!(
            report.next_actions[0].args,
            json!({
                "target": "com.example.CounterTest#counterBuggy",
                "runtime": "jvm",
                "seeds": 50
            })
        );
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
        assert_eq!(report.next_actions.len(), 1);
        assert_eq!(report.next_actions[0].tool, "rewind_gradle_check_build");
        assert_eq!(
            report.next_actions[0].args,
            json!({
                "project_dir": report.project_dir,
                "tasks": [":subproject-b:consumeSharedArtifact"],
                "seeds": 10
            })
        );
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
        assert_eq!(
            report.failed_tasks[1].message.as_deref(),
            Some("Execution failed for task ':gen:buildArtifact'.")
        );

        // Next actions: 1 rewind_check for AppTest#flakyRace + 1 rewind_gradle_check_build for :gen:buildArtifact
        assert_eq!(report.next_actions.len(), 2);
        assert_eq!(report.next_actions[0].tool, "rewind_check");
        assert_eq!(report.next_actions[0].args["target"], "com.example.AppTest#flakyRace");
        assert_eq!(report.next_actions[1].tool, "rewind_gradle_check_build");
        assert_eq!(report.next_actions[1].args["tasks"], json!([":gen:buildArtifact"]));
    }
}
