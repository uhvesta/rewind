use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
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
}
