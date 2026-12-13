//! Snapshot-based git bisect (`git archive`) and sequential incremental-vs-clean history check.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::artifact_diff::DiffCategory;
use crate::verify_cache::{
    compare_build_outputs, run_gradlew_command, GradleInvocation, GradleInvocationOutput,
    TempDirGuard,
};

/// Metadata for a single git commit inspected by [`bisect_change`] or [`check_history`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommitInfo {
    pub sha: String,
    pub short_sha: String,
    pub author: String,
    pub subject: String,
    pub files_changed: Vec<String>,
}

/// Evaluation result for a single commit snapshot during [`bisect_change_with_eval`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BisectEvalOutcome {
    pub passed: bool,
    pub exit_code: i32,
    pub detail: String,
}

/// Configuration for snapshot-based [`bisect_change`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BisectChangeConfig {
    pub repo_dir: PathBuf,
    pub good_rev: String,
    pub bad_rev: String,
    #[serde(default)]
    pub command: Vec<String>,
}

impl Default for BisectChangeConfig {
    fn default() -> Self {
        Self {
            repo_dir: PathBuf::from("."),
            good_rev: String::new(),
            bad_rev: "HEAD".to_string(),
            command: Vec::new(),
        }
    }
}

/// One binary-search probe step recorded in [`BisectChangeReport`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BisectStep {
    pub sha: String,
    pub short_sha: String,
    pub subject: String,
    pub passed: bool,
    pub exit_code: i32,
    pub detail: String,
}

/// Result of binary-searching a commit range for the first failing revision.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BisectChangeReport {
    pub good_rev: String,
    pub bad_rev: String,
    pub total_commits_in_range: usize,
    pub commits_tested: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_bad_commit: Option<CommitInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_good_commit: Option<CommitInfo>,
    pub steps: Vec<BisectStep>,
    pub summary: String,
}

/// Configuration for [`check_history`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckHistoryConfig {
    pub repo_dir: PathBuf,
    #[serde(default = "default_rev_head")]
    pub rev: String,
    #[serde(default = "default_history_commits")]
    pub commits: usize,
    pub tasks: Vec<String>,
    #[serde(default)]
    pub output_paths: Vec<String>,
    #[serde(default)]
    pub gradle_args: Vec<String>,
    #[serde(default = "default_max_diff_entries")]
    pub max_diff_entries: usize,
}

impl Default for CheckHistoryConfig {
    fn default() -> Self {
        Self {
            repo_dir: PathBuf::from("."),
            rev: default_rev_head(),
            commits: default_history_commits(),
            tasks: vec!["build".to_string()],
            output_paths: Vec::new(),
            gradle_args: Vec::new(),
            max_diff_entries: default_max_diff_entries(),
        }
    }
}

/// Per-commit comparison between incremental and clean builds in [`CheckHistoryReport`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryStepResult {
    pub commit: CommitInfo,
    pub incremental_exit_code: i32,
    pub clean_exit_code: i32,
    pub exit_code_mismatch: bool,
    pub outputs_identical: bool,
    pub diverged: bool,
    pub diff_summary: String,
    pub diff_categories: Vec<DiffCategory>,
}

/// Result of checking the last N commits for incremental-vs-clean divergence.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckHistoryReport {
    pub rev: String,
    pub commits_checked: usize,
    pub divergence_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_divergent_commit: Option<CommitInfo>,
    pub steps: Vec<HistoryStepResult>,
    pub passed: bool,
    pub summary: String,
}

fn default_rev_head() -> String {
    "HEAD".to_string()
}

const fn default_history_commits() -> usize {
    5
}

const fn default_max_diff_entries() -> usize {
    64
}

fn run_git(repo_dir: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .current_dir(repo_dir)
        .args(args)
        .output()
        .with_context(|| format!("failed to execute git {:?}", args))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "git {:?} in '{}' failed (exit {}): {}",
            args,
            repo_dir.display(),
            output.status.code().unwrap_or(-1),
            stderr.trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn load_commit_info(repo_dir: &Path, rev: &str) -> Result<CommitInfo> {
    let meta = run_git(
        repo_dir,
        &["show", "-s", "--format=%H%x00%h%x00%an%x00%s", rev],
    )?;
    let parts: Vec<&str> = meta.trim_end_matches(&['\r', '\n'][..]).split('\0').collect();
    if parts.len() < 4 {
        bail!("unexpected git show metadata format for '{rev}': {meta:?}");
    }

    let files_raw = run_git(
        repo_dir,
        &["diff-tree", "--root", "--no-commit-id", "--name-only", "-r", rev],
    )?;
    let files_changed: Vec<String> = files_raw
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(ToString::to_string)
        .collect();

    Ok(CommitInfo {
        sha: parts[0].to_string(),
        short_sha: parts[1].to_string(),
        author: parts[2].to_string(),
        subject: parts[3].to_string(),
        files_changed,
    })
}

/// Export a git revision snapshot into `dst_dir` via `git archive` (never uses `git worktree`).
fn export_git_archive(repo_dir: &Path, rev: &str, dst_dir: &Path) -> Result<()> {
    fs::create_dir_all(dst_dir)
        .with_context(|| format!("failed to create snapshot dir '{}'", dst_dir.display()))?;
    let archive_dir = TempDirGuard::new("git-archive")?;
    let archive_path = archive_dir.path().join("snapshot.tar");

    let archive_arg = archive_path.to_string_lossy().into_owned();
    let git_out = Command::new("git")
        .current_dir(repo_dir)
        .args(["archive", "--format=tar", "-o", &archive_arg, rev])
        .output()
        .with_context(|| format!("failed to invoke git archive for '{rev}'"))?;
    if !git_out.status.success() {
        bail!(
            "git archive '{}' failed: {}",
            rev,
            String::from_utf8_lossy(&git_out.stderr).trim()
        );
    }

    let tar_out = Command::new("tar")
        .args(["-xf", &archive_arg, "-C"])
        .arg(dst_dir)
        .output()
        .with_context(|| format!("failed to extract git archive into '{}'", dst_dir.display()))?;
    if !tar_out.status.success() {
        bail!(
            "tar extract for '{}' failed: {}",
            rev,
            String::from_utf8_lossy(&tar_out.stderr).trim()
        );
    }
    Ok(())
}

fn run_command_in_snapshot(snapshot_dir: &Path, command: &[String]) -> Result<BisectEvalOutcome> {
    if command.is_empty() {
        bail!("bisect_change requires a non-empty command");
    }
    let program = &command[0];
    let resolved_prog: PathBuf = if (program == "./gradlew" || program == "gradlew")
        && snapshot_dir.join("gradlew").is_file()
    {
        snapshot_dir.join("gradlew")
    } else if (program == "./gradlew.bat" || program == "gradlew.bat")
        && snapshot_dir.join("gradlew.bat").is_file()
    {
        snapshot_dir.join("gradlew.bat")
    } else {
        PathBuf::from(program)
    };

    let output = Command::new(&resolved_prog)
        .current_dir(snapshot_dir)
        .args(&command[1..])
        .output()
        .with_context(|| {
            format!(
                "failed to execute '{}' in snapshot '{}'",
                resolved_prog.display(),
                snapshot_dir.display()
            )
        })?;
    let exit_code = output.status.code().unwrap_or(-1);
    let passed = exit_code == 0;
    let detail = if passed {
        "command exited with status 0".to_string()
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let msg = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        format!(
            "command failed with exit code {exit_code}: {}",
            msg.lines().last().unwrap_or("")
        )
    };
    Ok(BisectEvalOutcome {
        passed,
        exit_code,
        detail,
    })
}

/// Binary-search `good_rev..bad_rev` using `git archive` snapshots and execute `cfg.command`.
pub fn bisect_change(cfg: &BisectChangeConfig) -> Result<BisectChangeReport> {
    let cmd = if cfg.command.is_empty() {
        vec![
            "./gradlew".to_string(),
            "test".to_string(),
            "--no-daemon".to_string(),
            "--max-workers=2".to_string(),
        ]
    } else {
        cfg.command.clone()
    };
    bisect_change_with_eval(cfg, |snapshot_dir, _commit| {
        run_command_in_snapshot(snapshot_dir, &cmd)
    })
}

/// Binary-search `good_rev..bad_rev` using `git archive` snapshots and a custom evaluator.
pub fn bisect_change_with_eval<F>(
    cfg: &BisectChangeConfig,
    mut eval: F,
) -> Result<BisectChangeReport>
where
    F: FnMut(&Path, &CommitInfo) -> Result<BisectEvalOutcome>,
{
    if !cfg.repo_dir.is_dir() {
        bail!(
            "repo_dir '{}' is not a directory",
            cfg.repo_dir.display()
        );
    }
    if cfg.good_rev.trim().is_empty() || cfg.bad_rev.trim().is_empty() {
        bail!("bisect_change requires both good_rev and bad_rev");
    }

    let range = format!("{}..{}", cfg.good_rev, cfg.bad_rev);
    let rev_list_out = run_git(&cfg.repo_dir, &["rev-list", "--reverse", &range])?;
    let shas: Vec<String> = rev_list_out
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(ToString::to_string)
        .collect();

    if shas.is_empty() {
        bail!(
            "no commits found in range '{}' in '{}'",
            range,
            cfg.repo_dir.display()
        );
    }

    let mut commits = Vec::with_capacity(shas.len());
    for sha in &shas {
        commits.push(load_commit_info(&cfg.repo_dir, sha)?);
    }

    let mut last_good_commit = load_commit_info(&cfg.repo_dir, &cfg.good_rev).ok();
    let mut first_bad_idx: Option<usize> = None;
    let mut steps = Vec::new();

    let mut lo = 0usize;
    let mut hi = commits.len();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let commit = &commits[mid];
        let snap_temp = TempDirGuard::new("git-bisect-snap")?;
        export_git_archive(&cfg.repo_dir, &commit.sha, snap_temp.path())?;

        let outcome = eval(snap_temp.path(), commit)?;
        steps.push(BisectStep {
            sha: commit.sha.clone(),
            short_sha: commit.short_sha.clone(),
            subject: commit.subject.clone(),
            passed: outcome.passed,
            exit_code: outcome.exit_code,
            detail: outcome.detail,
        });

        if outcome.passed {
            last_good_commit = Some(commit.clone());
            lo = mid + 1;
        } else {
            first_bad_idx = Some(mid);
            hi = mid;
        }
    }

    let first_bad_commit = first_bad_idx.map(|idx| commits[idx].clone());
    let summary = match &first_bad_commit {
        Some(bad) => format!(
            "First bad commit is {} ({}) after testing {} of {} commit(s) in {}..{}.",
            bad.short_sha,
            bad.subject,
            steps.len(),
            commits.len(),
            cfg.good_rev,
            cfg.bad_rev
        ),
        None => format!(
            "All {} tested commit(s) in range {}..{} passed; no bad commit found.",
            steps.len(),
            cfg.good_rev,
            cfg.bad_rev
        ),
    };

    Ok(BisectChangeReport {
        good_rev: cfg.good_rev.clone(),
        bad_rev: cfg.bad_rev.clone(),
        total_commits_in_range: commits.len(),
        commits_tested: steps.len(),
        first_bad_commit,
        last_good_commit,
        steps,
        summary,
    })
}

/// Remove tracked/source files in `dir` while preserving Gradle incremental state (`build/`, `.gradle/`).
fn clean_non_build_entries(dir: &Path) -> Result<()> {
    clean_project_entries(dir, dir)
}

fn clean_project_entries(root: &Path, dir: &Path) -> Result<()> {
    // Inspect build scripts before removing any entries.
    let project = crate::verify_cache::is_project_dir(root, dir);
    if !dir.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str == ".gradle"
            || name_str.starts_with(".rewind")
            || (project
                && entry.file_type()?.is_dir()
                && matches!(name_str.as_ref(), "build" | "target"))
        {
            continue;
        }
        let path = entry.path();
        let ft = entry.file_type()?;
        if ft.is_dir() {
            clean_project_entries(root, &path)?;
            if fs::read_dir(&path)?.next().is_none() {
                let _ = fs::remove_dir(&path);
            }
        } else {
            fs::remove_file(&path)
                .with_context(|| format!("failed to remove '{}'", path.display()))?;
        }
    }
    Ok(())
}

/// Check the last N commits sequentially (incremental workspace vs clean `--rerun-tasks`) via `gradlew`.
pub fn check_history(cfg: &CheckHistoryConfig) -> Result<CheckHistoryReport> {
    check_history_with_runner(cfg, run_gradlew_command)
}

/// Check the last N commits sequentially (incremental workspace vs clean `--rerun-tasks`) via a runner.
pub fn check_history_with_runner<F>(
    cfg: &CheckHistoryConfig,
    mut runner: F,
) -> Result<CheckHistoryReport>
where
    F: FnMut(&GradleInvocation) -> Result<GradleInvocationOutput>,
{
    if !cfg.repo_dir.is_dir() {
        bail!(
            "repo_dir '{}' is not a directory",
            cfg.repo_dir.display()
        );
    }
    if cfg.tasks.is_empty() {
        bail!("check_history requires at least one task");
    }
    if cfg.commits == 0 {
        bail!("check_history requires commits >= 1");
    }

    let rev = if cfg.rev.trim().is_empty() {
        "HEAD"
    } else {
        cfg.rev.as_str()
    };
    let count_arg = cfg.commits.to_string();
    let rev_list_out = run_git(&cfg.repo_dir, &["rev-list", "-n", &count_arg, rev])?;
    let mut shas: Vec<String> = rev_list_out
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(ToString::to_string)
        .collect();
    if shas.is_empty() {
        bail!("no commits found at rev '{rev}'");
    }
    // Check oldest -> newest so incremental state builds forward across commits.
    shas.reverse();

    let mut commits = Vec::with_capacity(shas.len());
    for sha in &shas {
        commits.push(load_commit_info(&cfg.repo_dir, sha)?);
    }

    let temp = TempDirGuard::new("check-history")?;
    let ws_inc = temp.path().join("incremental");
    fs::create_dir_all(&ws_inc)?;

    let mut inc_args = cfg.tasks.clone();
    inc_args.extend(["--no-daemon".to_string(), "--max-workers=2".to_string()]);
    inc_args.extend(cfg.gradle_args.iter().cloned());

    let mut clean_args = cfg.tasks.clone();
    clean_args.extend([
        "--rerun-tasks".to_string(),
        "--no-build-cache".to_string(),
        "--no-daemon".to_string(),
        "--max-workers=2".to_string(),
    ]);
    clean_args.extend(cfg.gradle_args.iter().cloned());

    let mut steps = Vec::with_capacity(commits.len());
    let mut first_divergent_commit: Option<CommitInfo> = None;

    for (idx, commit) in commits.iter().enumerate() {
        // Update incremental workspace source files without wiping build/ or .gradle/.
        clean_non_build_entries(&ws_inc)?;
        export_git_archive(&cfg.repo_dir, &commit.sha, &ws_inc)?;

        let ws_clean = temp.path().join(format!("clean-{idx}"));
        export_git_archive(&cfg.repo_dir, &commit.sha, &ws_clean)?;

        let inc_out = runner(&GradleInvocation {
            work_dir: ws_inc.clone(),
            args: inc_args.clone(),
        })?;
        let clean_out = runner(&GradleInvocation {
            work_dir: ws_clean.clone(),
            args: clean_args.clone(),
        })?;

        let exit_code_mismatch = inc_out.exit_code != clean_out.exit_code;

        let (outputs_identical, diff_summary, diff_categories) =
            if inc_out.exit_code == 0 && clean_out.exit_code == 0 {
                let cmp = compare_build_outputs(
                    &ws_inc,
                    &ws_clean,
                    &cfg.output_paths,
                    cfg.max_diff_entries,
                )?;
                let diff_summary = cmp
                    .diffs
                    .iter()
                    .filter(|d| !d.identical)
                    .map(|d| format!("{}: {}", d.relative_path, d.summary))
                    .collect::<Vec<_>>()
                    .join("; ");
                (
                    cmp.all_identical,
                    if diff_summary.is_empty() {
                        "all outputs identical".to_string()
                    } else {
                        diff_summary
                    },
                    cmp.categories,
                )
            } else {
                let cats: BTreeSet<DiffCategory> = BTreeSet::new();
                (
                    !exit_code_mismatch,
                    format!(
                        "exit codes: incremental={}, clean={}",
                        inc_out.exit_code, clean_out.exit_code
                    ),
                    cats.into_iter().collect(),
                )
            };

        let diverged = exit_code_mismatch || !outputs_identical;
        if diverged && first_divergent_commit.is_none() {
            first_divergent_commit = Some(commit.clone());
        }

        steps.push(HistoryStepResult {
            commit: commit.clone(),
            incremental_exit_code: inc_out.exit_code,
            clean_exit_code: clean_out.exit_code,
            exit_code_mismatch,
            outputs_identical,
            diverged,
            diff_summary,
            diff_categories,
        });
    }

    let divergence_count = steps.iter().filter(|s| s.diverged).count();
    let passed = divergence_count == 0;
    let summary = if passed {
        format!(
            "Checked {} commit(s) ending at '{}': incremental and clean builds matched on every commit.",
            steps.len(),
            rev
        )
    } else {
        let first = first_divergent_commit
            .as_ref()
            .map(|c| c.short_sha.as_str())
            .unwrap_or("unknown");
        format!(
            "Checked {} commit(s) ending at '{}': found {divergence_count} divergence(s), first at {first}.",
            steps.len(),
            rev
        )
    };

    Ok(CheckHistoryReport {
        rev: rev.to_string(),
        commits_checked: steps.len(),
        divergence_count,
        first_divergent_commit,
        steps,
        passed,
        summary,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(repo: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(repo)
            .env("GIT_AUTHOR_NAME", "Rewind Tester")
            .env("GIT_AUTHOR_EMAIL", "tester@rewind.dev")
            .env("GIT_COMMITTER_NAME", "Rewind Tester")
            .env("GIT_COMMITTER_EMAIL", "tester@rewind.dev")
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn create_four_commit_repo(repo: &Path) -> Vec<String> {
        git(repo, &["init"]);
        git(repo, &["config", "user.name", "Rewind Tester"]);
        git(repo, &["config", "user.email", "tester@rewind.dev"]);

        let mut shas = Vec::new();

        // Commit 1 (good baseline)
        fs::create_dir_all(repo.join("src")).unwrap();
        fs::write(repo.join("settings.gradle"), "rootProject.name = 'hist'\n").unwrap();
        fs::write(repo.join("src/value.txt"), "v1\n").unwrap();
        git(repo, &["add", "."]);
        git(repo, &["commit", "-m", "commit 1: initial good"]);
        shas.push(git(repo, &["rev-parse", "HEAD"]));

        // Commit 2 (still good)
        fs::write(repo.join("src/extra.txt"), "ok\n").unwrap();
        git(repo, &["add", "."]);
        git(repo, &["commit", "-m", "commit 2: add extra"]);
        shas.push(git(repo, &["rev-parse", "HEAD"]));

        // Commit 3 (introduces regression)
        fs::write(repo.join("src/value.txt"), "BROKEN\n").unwrap();
        git(repo, &["add", "."]);
        git(repo, &["commit", "-m", "commit 3: introduce regression"]);
        shas.push(git(repo, &["rev-parse", "HEAD"]));

        // Commit 4 (stays broken, removes extra.txt)
        fs::remove_file(repo.join("src/extra.txt")).unwrap();
        fs::write(repo.join("src/other.txt"), "after\n").unwrap();
        git(repo, &["add", "-A"]);
        git(repo, &["commit", "-m", "commit 4: cleanup after regression"]);
        shas.push(git(repo, &["rev-parse", "HEAD"]));

        shas
    }

    #[test]
    fn bisect_change_pinpoints_exact_regression_commit_without_touching_worktree() {
        let repo = tempfile::tempdir().unwrap();
        let shas = create_four_commit_repo(repo.path());

        // Add an uncommitted dirty file in working tree to verify bisect never mutates it.
        fs::write(repo.path().join("UNCOMMITTED.txt"), "keep-me").unwrap();

        let cfg = BisectChangeConfig {
            repo_dir: repo.path().to_path_buf(),
            good_rev: shas[0].clone(),
            bad_rev: shas[3].clone(),
            command: Vec::new(),
        };

        let report = bisect_change_with_eval(&cfg, |snapshot_dir, _commit| {
            // Confirm snapshot does NOT have uncommitted file.
            assert!(!snapshot_dir.join("UNCOMMITTED.txt").exists());
            let val = fs::read_to_string(snapshot_dir.join("src/value.txt"))?;
            let passed = val.trim() != "BROKEN";
            Ok(BisectEvalOutcome {
                passed,
                exit_code: if passed { 0 } else { 1 },
                detail: format!("value={}", val.trim()),
            })
        })
        .unwrap();

        assert_eq!(report.total_commits_in_range, 3);
        let first_bad = report.first_bad_commit.expect("must pinpoint commit 3");
        assert_eq!(first_bad.sha, shas[2]);
        assert_eq!(first_bad.subject, "commit 3: introduce regression");
        assert!(first_bad.files_changed.contains(&"src/value.txt".to_string()));
        assert_eq!(
            report.last_good_commit.as_ref().map(|c| c.sha.as_str()),
            Some(shas[1].as_str())
        );
        assert_eq!(
            fs::read_to_string(repo.path().join("UNCOMMITTED.txt")).unwrap(),
            "keep-me"
        );
    }

    #[test]
    fn check_history_catches_incremental_vs_clean_divergence() {
        let repo = tempfile::tempdir().unwrap();
        let shas = create_four_commit_repo(repo.path());

        let cfg = CheckHistoryConfig {
            repo_dir: repo.path().to_path_buf(),
            rev: "HEAD".to_string(),
            commits: 4,
            tasks: vec!["build".to_string()],
            output_paths: vec!["build/output.txt".to_string()],
            gradle_args: Vec::new(),
            max_diff_entries: 32,
        };

        // Simulate a stale incremental build bug on commit 4:
        // Commit 4 deleted `src/extra.txt`, but the incremental workspace had a stale `build/output.txt`
        // (or forgot to clean stale output for deleted source), whereas clean `--rerun-tasks`
        // reflects the current source tree!
        let report = check_history_with_runner(&cfg, |inv| {
            assert!(inv.args.contains(&"--no-daemon".to_string()));
            assert!(inv.args.contains(&"--max-workers=2".to_string()));
            let out_file = inv.work_dir.join("build/output.txt");
            fs::create_dir_all(out_file.parent().unwrap())?;

            let has_extra = inv.work_dir.join("src/extra.txt").is_file();
            let val = fs::read_to_string(inv.work_dir.join("src/value.txt"))?;
            let is_rerun = inv.args.contains(&"--rerun-tasks".to_string());

            if is_rerun || !out_file.exists() || has_extra {
                fs::write(
                    &out_file,
                    format!("val={};has_extra={}", val.trim(), has_extra),
                )?;
            } else {
                // Buggy incremental build skips updating output when extra.txt is deleted!
            }

            Ok(GradleInvocationOutput {
                exit_code: 0,
                stdout: "BUILD SUCCESSFUL\n".to_string(),
                stderr: String::new(),
            })
        })
        .unwrap();

        assert_eq!(report.commits_checked, 4);
        assert!(!report.passed);
        assert_eq!(report.divergence_count, 1);
        assert_eq!(
            report
                .first_divergent_commit
                .as_ref()
                .map(|c| c.sha.as_str()),
            Some(shas[3].as_str())
        );
        assert!(report.steps[3].diverged);
        assert!(!report.steps[3].outputs_identical);
    }

    #[test]
    fn cleanup_removes_stale_packages_but_retains_project_outputs() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for file in [
            "lib/build.gradle",
            "lib/build/out",
            "target/out",
            "other/build/out",
            "src/main/java/com/acme/build.gradle",
            "src/main/java/com/acme/build/Foo.java",
            "src/main/kotlin/com/acme/target/Foo.kt",
        ] {
            let path = root.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "").unwrap();
        }
        clean_non_build_entries(root).unwrap();
        assert!(root.join("lib/build/out").exists());
        assert!(root.join("target/out").exists());
        assert!(!root.join("other").exists());
        assert!(!root.join("src").exists());
    }
}
