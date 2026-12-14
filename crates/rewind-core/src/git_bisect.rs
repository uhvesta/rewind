//! Snapshot-based git bisect (`git archive`).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::verify_cache::TempDirGuard;

/// Metadata for a single git commit inspected by [`bisect_change`].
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
}
