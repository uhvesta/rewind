//! Snapshot-based git bisect (`git archive`).

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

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
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BisectEvalOutcome {
    pub passed: bool,
    pub exit_code: i32,
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub termination_signal: Option<i32>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub signal_terminated: bool,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub termination_signal: Option<i32>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub signal_terminated: bool,
    pub detail: String,
}

/// Result of binary-searching a commit range for the first failing revision.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BisectChangeReport {
    pub good_rev: String,
    pub bad_rev: String,
    #[serde(default)]
    pub status: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub inconclusive: bool,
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

const GIT_BISECT_PIPE_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);
const GIT_BISECT_OUTPUT_TAIL_CAP: usize = 64 * 1024;

#[derive(Default)]
struct BoundedPipeTailState {
    tail: Vec<u8>,
    done: bool,
}

struct BoundedPipeTailCollector {
    state: Arc<(Mutex<BoundedPipeTailState>, Condvar)>,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl BoundedPipeTailCollector {
    fn spawn<R: Read + Send + 'static>(mut reader: R, cap: usize) -> Self {
        let state = Arc::new((Mutex::new(BoundedPipeTailState::default()), Condvar::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let state_bg = Arc::clone(&state);
        let stop_bg = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            let mut chunk = [0u8; 8192];
            while !stop_bg.load(Ordering::Acquire) {
                match reader.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        let mut guard = state_bg.0.lock().unwrap_or_else(|e| e.into_inner());
                        guard.tail.extend_from_slice(&chunk[..n]);
                        if guard.tail.len() > cap.saturating_mul(2) {
                            let cut = guard.tail.len() - cap;
                            guard.tail.drain(..cut);
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            let mut guard = state_bg.0.lock().unwrap_or_else(|e| e.into_inner());
            if guard.tail.len() > cap {
                let cut = guard.tail.len() - cap;
                guard.tail.drain(..cut);
            }
            guard.done = true;
            state_bg.1.notify_all();
        });
        Self {
            state,
            stop,
            handle: Some(handle),
        }
    }

    fn finish_until(mut self, deadline: Instant) -> Vec<u8> {
        let (lock, cvar) = &*self.state;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        while !guard.done {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            if rem.is_zero() {
                break;
            }
            let (next_guard, timeout_res) = cvar
                .wait_timeout(guard, rem)
                .unwrap_or_else(|e| e.into_inner());
            guard = next_guard;
            if timeout_res.timed_out() && !guard.done {
                break;
            }
        }
        let finished = guard.done;
        if !finished {
            self.stop.store(true, Ordering::Release);
            if guard.tail.len() > GIT_BISECT_OUTPUT_TAIL_CAP {
                let cut = guard.tail.len() - GIT_BISECT_OUTPUT_TAIL_CAP;
                guard.tail.drain(..cut);
            }
        }
        let bytes = guard.tail.clone();
        drop(guard);
        if finished {
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
        bytes
    }
}

fn run_command_in_snapshot(snapshot_dir: &Path, command: &[String]) -> Result<BisectEvalOutcome> {
    run_command_in_snapshot_with_drain_timeout(
        snapshot_dir,
        command,
        GIT_BISECT_PIPE_DRAIN_TIMEOUT,
    )
}

fn run_command_in_snapshot_with_drain_timeout(
    snapshot_dir: &Path,
    command: &[String],
    drain_timeout: Duration,
) -> Result<BisectEvalOutcome> {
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

    let mut cmd = Command::new(&resolved_prog);
    cmd.current_dir(snapshot_dir)
        .args(&command[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);

    let mut child = cmd.spawn().with_context(|| {
        format!(
            "failed to execute '{}' in snapshot '{}'",
            resolved_prog.display(),
            snapshot_dir.display()
        )
    })?;
    let stdout_pipe = child.stdout.take().context("child stdout pipe missing")?;
    let stderr_pipe = child.stderr.take().context("child stderr pipe missing")?;
    let mut guard = crate::runner::ChildKillGuard::from_group_leader(child);
    let out_collector = BoundedPipeTailCollector::spawn(stdout_pipe, GIT_BISECT_OUTPUT_TAIL_CAP);
    let err_collector = BoundedPipeTailCollector::spawn(stderr_pipe, GIT_BISECT_OUTPUT_TAIL_CAP);
    let status = guard.wait().with_context(|| {
        format!(
            "failed while waiting for '{}' in snapshot '{}'",
            resolved_prog.display(),
            snapshot_dir.display()
        )
    })?;
    drop(guard);
    let drain_deadline = Instant::now() + drain_timeout;
    let out_bytes = out_collector.finish_until(drain_deadline);
    let err_bytes = err_collector.finish_until(drain_deadline);

    let stderr = String::from_utf8_lossy(&err_bytes);
    let stdout = String::from_utf8_lossy(&out_bytes);
    let tail_msg = {
        let msg = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        msg.lines().last().unwrap_or("")
    };
    let Some(exit_code) = status.code() else {
        #[cfg(unix)]
        let termination_signal = std::os::unix::process::ExitStatusExt::signal(&status);
        #[cfg(not(unix))]
        let termination_signal: Option<i32> = None;
        let sig_desc = termination_signal
            .map(|s| format!("signal {s}"))
            .unwrap_or_else(|| "unknown signal".to_string());
        let detail = if tail_msg.is_empty() {
            format!("command terminated by {sig_desc} (inconclusive)")
        } else {
            format!("command terminated by {sig_desc} (inconclusive): {tail_msg}")
        };
        return Ok(BisectEvalOutcome {
            passed: false,
            exit_code: -1,
            detail,
            termination_signal,
            signal_terminated: true,
        });
    };
    let passed = exit_code == 0;
    let detail = if passed {
        "command exited with status 0".to_string()
    } else {
        format!("command failed with exit code {exit_code}: {tail_msg}")
    };
    Ok(BisectEvalOutcome {
        passed,
        exit_code,
        detail,
        termination_signal: None,
        signal_terminated: false,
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
    let rev_list_out = run_git(
        &cfg.repo_dir,
        &["rev-list", "--parents", "--topo-order", "--reverse", &range],
    )?;
    let mut parsed_entries: Vec<(String, Vec<String>)> = Vec::new();
    for line in rev_list_out.lines() {
        let mut parts = line.split_whitespace();
        let Some(sha) = parts.next() else {
            continue;
        };
        let parents = parts.map(ToString::to_string).collect();
        parsed_entries.push((sha.to_string(), parents));
    }

    if parsed_entries.is_empty() {
        bail!(
            "no commits found in range '{}' in '{}'",
            range,
            cfg.repo_dir.display()
        );
    }

    let n = parsed_entries.len();
    let mut sha_to_idx = std::collections::HashMap::with_capacity(n);
    let mut commits = Vec::with_capacity(n);
    for (idx, (sha, _)) in parsed_entries.iter().enumerate() {
        sha_to_idx.insert(sha.clone(), idx);
        commits.push(load_commit_info(&cfg.repo_dir, sha)?);
    }

    let parent_indices: Vec<Vec<usize>> = parsed_entries
        .iter()
        .map(|(_, parents)| {
            parents
                .iter()
                .filter_map(|p| sha_to_idx.get(p).copied())
                .collect()
        })
        .collect();
    let ancestors = build_ancestor_bitsets(&parent_indices);

    let words = n.div_ceil(64);
    let mut active = vec![!0u64; words];
    if n % 64 != 0 {
        active[words - 1] = (1u64 << (n % 64)) - 1;
    }
    let mut active_count = n;

    let baseline_good = load_commit_info(&cfg.repo_dir, &cfg.good_rev).ok();
    let mut best_bad_idx: Option<usize> = None;
    let mut tested_good_indices: Vec<usize> = Vec::new();
    let mut steps = Vec::new();
    let mut aborted_by_signal: Option<(CommitInfo, Option<i32>)> = None;

    while active_count > 0 {
        let mid = select_bisect_candidate(&ancestors, &active, active_count)
            .expect("non-empty active set must yield candidate");
        let commit = &commits[mid];
        let snap_temp = TempDirGuard::new("git-bisect-snap")?;
        export_git_archive(&cfg.repo_dir, &commit.sha, snap_temp.path())?;

        let outcome = eval(snap_temp.path(), commit)?;
        let signal_terminated = outcome.signal_terminated || outcome.termination_signal.is_some();
        steps.push(BisectStep {
            sha: commit.sha.clone(),
            short_sha: commit.short_sha.clone(),
            subject: commit.subject.clone(),
            passed: !signal_terminated && outcome.passed,
            exit_code: outcome.exit_code,
            termination_signal: outcome.termination_signal,
            signal_terminated,
            detail: outcome.detail,
        });

        if signal_terminated {
            aborted_by_signal = Some((commit.clone(), outcome.termination_signal));
            break;
        }
        if outcome.passed {
            tested_good_indices.push(mid);
            for w in 0..words {
                active[w] &= !ancestors[mid][w];
            }
        } else {
            best_bad_idx = Some(mid);
            for w in 0..words {
                active[w] &= ancestors[mid][w];
            }
            clear_bit(&mut active, mid);
        }
        active_count = count_bits(&active);
    }

    let (status, inconclusive, first_bad_commit, last_good_commit, summary) =
        if let Some((aborted_commit, sig)) = aborted_by_signal {
            let last_good = tested_good_indices
                .last()
                .map(|&g_idx| commits[g_idx].clone())
                .or(baseline_good);
            let sig_desc = sig
                .map(|s| format!("signal {s}"))
                .unwrap_or_else(|| "an OS signal without an exit code".to_string());
            let summary = format!(
                "Inconclusive: bisect aborted at {} ({}) after testing {} of {} commit(s) in {}..{} because evaluator terminated by {sig_desc}.",
                aborted_commit.short_sha,
                aborted_commit.subject,
                steps.len(),
                commits.len(),
                cfg.good_rev,
                cfg.bad_rev
            );
            ("inconclusive".to_string(), true, None, last_good, summary)
        } else {
            let first_bad_commit = best_bad_idx.map(|idx| commits[idx].clone());
            let last_good_commit = match best_bad_idx {
                Some(bad_idx) => tested_good_indices
                    .iter()
                    .rev()
                    .copied()
                    .find(|&g_idx| has_bit(&ancestors[bad_idx], g_idx))
                    .map(|g_idx| commits[g_idx].clone())
                    .or(baseline_good),
                None => tested_good_indices
                    .last()
                    .map(|&g_idx| commits[g_idx].clone())
                    .or(baseline_good),
            };
            let (status, summary) = match &first_bad_commit {
                Some(bad) => (
                    "found_first_bad".to_string(),
                    format!(
                        "First bad commit is {} ({}) after testing {} of {} commit(s) in {}..{}.",
                        bad.short_sha,
                        bad.subject,
                        steps.len(),
                        commits.len(),
                        cfg.good_rev,
                        cfg.bad_rev
                    ),
                ),
                None => (
                    "all_passed".to_string(),
                    format!(
                        "All {} tested commit(s) in range {}..{} passed; no bad commit found.",
                        steps.len(),
                        cfg.good_rev,
                        cfg.bad_rev
                    ),
                ),
            };
            (status, false, first_bad_commit, last_good_commit, summary)
        };

    Ok(BisectChangeReport {
        good_rev: cfg.good_rev.clone(),
        bad_rev: cfg.bad_rev.clone(),
        status,
        inconclusive,
        total_commits_in_range: commits.len(),
        commits_tested: steps.len(),
        first_bad_commit,
        last_good_commit,
        steps,
        summary,
    })
}

fn has_bit(bits: &[u64], idx: usize) -> bool {
    (bits[idx / 64] & (1u64 << (idx % 64))) != 0
}

fn set_bit(bits: &mut [u64], idx: usize) {
    bits[idx / 64] |= 1u64 << (idx % 64);
}

fn clear_bit(bits: &mut [u64], idx: usize) {
    bits[idx / 64] &= !(1u64 << (idx % 64));
}

fn count_bits(bits: &[u64]) -> usize {
    bits.iter().map(|w| w.count_ones() as usize).sum()
}

fn count_intersection(a: &[u64], b: &[u64]) -> usize {
    a.iter()
        .zip(b.iter())
        .map(|(x, y)| (x & y).count_ones() as usize)
        .sum()
}

/// Build reflexive transitive ancestor bitsets over the commits in `good..bad`.
fn build_ancestor_bitsets(parent_indices: &[Vec<usize>]) -> Vec<Vec<u64>> {
    let n = parent_indices.len();
    let words = n.div_ceil(64);
    let mut ancestors = vec![vec![0u64; words]; n];
    let mut needs_fixpoint = false;
    for (idx, parents) in parent_indices.iter().enumerate() {
        set_bit(&mut ancestors[idx], idx);
        for &p_idx in parents {
            if p_idx < idx {
                let (left, right) = ancestors.split_at_mut(idx);
                for (dst, src) in right[0].iter_mut().zip(left[p_idx].iter()) {
                    *dst |= *src;
                }
            } else if p_idx != idx {
                needs_fixpoint = true;
            }
        }
    }
    while needs_fixpoint {
        needs_fixpoint = false;
        for (idx, parents) in parent_indices.iter().enumerate() {
            for &p_idx in parents {
                if p_idx == idx {
                    continue;
                }
                for w in 0..words {
                    let merged = ancestors[idx][w] | ancestors[p_idx][w];
                    if merged != ancestors[idx][w] {
                        ancestors[idx][w] = merged;
                        needs_fixpoint = true;
                    }
                }
            }
        }
    }
    ancestors
}

/// Choose the active commit whose worst-case remaining candidate count after pass/fail is smallest.
fn select_bisect_candidate(
    ancestors: &[Vec<u64>],
    active: &[u64],
    active_count: usize,
) -> Option<usize> {
    let mut best: Option<(usize, usize, usize)> = None;
    for (idx, anc) in ancestors.iter().enumerate() {
        if !has_bit(active, idx) {
            continue;
        }
        let anc_count = count_intersection(anc, active);
        let pass_rem = active_count.saturating_sub(anc_count);
        let fail_rem = anc_count.saturating_sub(1);
        let worst = pass_rem.max(fail_rem);
        let balance = pass_rem.abs_diff(fail_rem);
        let replace = match best {
            None => true,
            Some((b_worst, b_balance, b_idx)) => {
                (worst, balance) < (b_worst, b_balance)
                    || ((worst, balance) == (b_worst, b_balance) && idx > b_idx)
            }
        };
        if replace {
            best = Some((worst, balance, idx));
        }
    }
    best.map(|(_, _, idx)| idx)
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
                ..Default::default()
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

    fn git_at(repo: &Path, iso_date: &str, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(repo)
            .env("GIT_AUTHOR_NAME", "Rewind Tester")
            .env("GIT_AUTHOR_EMAIL", "tester@rewind.dev")
            .env("GIT_COMMITTER_NAME", "Rewind Tester")
            .env("GIT_COMMITTER_EMAIL", "tester@rewind.dev")
            .env("GIT_AUTHOR_DATE", iso_date)
            .env("GIT_COMMITTER_DATE", iso_date)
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

    fn eval_status_txt(snapshot_dir: &Path) -> Result<BisectEvalOutcome> {
        let val = fs::read_to_string(snapshot_dir.join("status.txt"))?;
        let passed = val.trim() != "BROKEN";
        Ok(BisectEvalOutcome {
            passed,
            exit_code: if passed { 0 } else { 1 },
            detail: format!("status={}", val.trim()),
            ..Default::default()
        })
    }

    #[test]
    fn r_rust_04_merge_history_pinpoints_branch_regression_despite_later_mainline_commits() {
        let repo = tempfile::tempdir().unwrap();
        git_at(repo.path(), "2026-01-01T00:00:00Z", &["init", "-b", "main"]);
        git_at(repo.path(), "2026-01-01T00:00:00Z", &["config", "user.name", "Rewind Tester"]);
        git_at(repo.path(), "2026-01-01T00:00:00Z", &["config", "user.email", "tester@rewind.dev"]);

        fs::write(repo.path().join("status.txt"), "good\n").unwrap();
        git_at(repo.path(), "2026-01-01T00:00:00Z", &["add", "."]);
        git_at(repo.path(), "2026-01-01T00:00:00Z", &["commit", "-m", "m0: baseline"]);
        let m0 = git(repo.path(), &["rev-parse", "HEAD"]);

        // Feature branch commits have EARLIER timestamps than subsequent mainline commits.
        git_at(repo.path(), "2026-01-01T00:01:00Z", &["checkout", "-b", "feat"]);
        fs::write(repo.path().join("feat.txt"), "step1\n").unwrap();
        git_at(repo.path(), "2026-01-01T00:01:00Z", &["add", "."]);
        git_at(repo.path(), "2026-01-01T00:01:00Z", &["commit", "-m", "b1: branch good"]);
        let b1 = git(repo.path(), &["rev-parse", "HEAD"]);

        fs::write(repo.path().join("status.txt"), "BROKEN\n").unwrap();
        git_at(repo.path(), "2026-01-01T00:02:00Z", &["add", "."]);
        git_at(repo.path(), "2026-01-01T00:02:00Z", &["commit", "-m", "b2: branch regression"]);
        let b2 = git(repo.path(), &["rev-parse", "HEAD"]);

        // Mainline commits have LATER timestamps and remain good until merge.
        git_at(repo.path(), "2026-01-01T00:03:00Z", &["checkout", "main"]);
        fs::write(repo.path().join("docs1.txt"), "ok1\n").unwrap();
        git_at(repo.path(), "2026-01-01T00:03:00Z", &["add", "."]);
        git_at(repo.path(), "2026-01-01T00:03:00Z", &["commit", "-m", "m1: mainline good 1"]);

        fs::write(repo.path().join("docs2.txt"), "ok2\n").unwrap();
        git_at(repo.path(), "2026-01-01T00:04:00Z", &["add", "."]);
        git_at(repo.path(), "2026-01-01T00:04:00Z", &["commit", "-m", "m2: mainline good 2"]);

        git_at(
            repo.path(),
            "2026-01-01T00:05:00Z",
            &["merge", "--no-ff", "feat", "-m", "m3: merge feat"],
        );
        let m3 = git(repo.path(), &["rev-parse", "HEAD"]);

        // Confirm naive `rev-list --reverse` is non-monotonic (`b2` precedes `m1`/`m2`).
        let naive_order = git(repo.path(), &["rev-list", "--reverse", &format!("{m0}..{m3}")]);
        let naive_shas: Vec<&str> = naive_order.lines().collect();
        assert_eq!(naive_shas[1], b2);

        let cfg = BisectChangeConfig {
            repo_dir: repo.path().to_path_buf(),
            good_rev: m0,
            bad_rev: m3,
            command: Vec::new(),
        };
        let report = bisect_change_with_eval(&cfg, |dir, _| eval_status_txt(dir)).unwrap();
        let first_bad = report.first_bad_commit.expect("must find b2");
        assert_eq!(first_bad.sha, b2, "must blame branch commit b2, not merge commit m3");
        assert_eq!(
            report.last_good_commit.as_ref().map(|c| c.sha.as_str()),
            Some(b1.as_str())
        );
    }

    #[test]
    fn r_rust_04_merge_history_pinpoints_mainline_regression_and_merge_only_conflict() {
        let repo = tempfile::tempdir().unwrap();
        git_at(repo.path(), "2026-01-01T00:00:00Z", &["init", "-b", "main"]);
        git_at(repo.path(), "2026-01-01T00:00:00Z", &["config", "user.name", "Rewind Tester"]);
        git_at(repo.path(), "2026-01-01T00:00:00Z", &["config", "user.email", "tester@rewind.dev"]);

        fs::write(repo.path().join("status.txt"), "good\n").unwrap();
        git_at(repo.path(), "2026-01-01T00:00:00Z", &["add", "."]);
        git_at(repo.path(), "2026-01-01T00:00:00Z", &["commit", "-m", "m0: baseline"]);
        let m0 = git(repo.path(), &["rev-parse", "HEAD"]);

        // Mainline introduces regression at an EARLIER timestamp than side-branch good commits.
        fs::write(repo.path().join("status.txt"), "BROKEN\n").unwrap();
        git_at(repo.path(), "2026-01-01T00:01:00Z", &["add", "."]);
        git_at(repo.path(), "2026-01-01T00:01:00Z", &["commit", "-m", "m1: mainline regression"]);
        let m1 = git(repo.path(), &["rev-parse", "HEAD"]);

        git_at(repo.path(), "2026-01-01T00:02:00Z", &["checkout", "-b", "good-branch", &m0]);
        fs::write(repo.path().join("branch1.txt"), "ok1\n").unwrap();
        git_at(repo.path(), "2026-01-01T00:02:00Z", &["add", "."]);
        git_at(repo.path(), "2026-01-01T00:02:00Z", &["commit", "-m", "b1: later good 1"]);
        fs::write(repo.path().join("branch2.txt"), "ok2\n").unwrap();
        git_at(repo.path(), "2026-01-01T00:03:00Z", &["add", "."]);
        git_at(repo.path(), "2026-01-01T00:03:00Z", &["commit", "-m", "b2: later good 2"]);

        git_at(repo.path(), "2026-01-01T00:04:00Z", &["checkout", "main"]);
        git_at(
            repo.path(),
            "2026-01-01T00:04:00Z",
            &["merge", "--no-ff", "good-branch", "-m", "m2: merge good-branch"],
        );
        let m2 = git(repo.path(), &["rev-parse", "HEAD"]);

        let cfg = BisectChangeConfig {
            repo_dir: repo.path().to_path_buf(),
            good_rev: m0.clone(),
            bad_rev: m2,
            command: Vec::new(),
        };
        let report = bisect_change_with_eval(&cfg, |dir, _| eval_status_txt(dir)).unwrap();
        let first_bad = report.first_bad_commit.expect("must find m1");
        assert_eq!(first_bad.sha, m1, "must blame mainline commit m1, not merge commit m2");
        assert_eq!(
            report.last_good_commit.as_ref().map(|c| c.sha.as_str()),
            Some(m0.as_str())
        );

        // Merge-only regression: both parents pass, only the merge commit fails.
        let repo2 = tempfile::tempdir().unwrap();
        git_at(repo2.path(), "2026-01-01T00:00:00Z", &["init", "-b", "main"]);
        git_at(repo2.path(), "2026-01-01T00:00:00Z", &["config", "user.name", "Rewind Tester"]);
        git_at(repo2.path(), "2026-01-01T00:00:00Z", &["config", "user.email", "tester@rewind.dev"]);
        fs::write(repo2.path().join("a.txt"), "ok\n").unwrap();
        fs::write(repo2.path().join("b.txt"), "ok\n").unwrap();
        git_at(repo2.path(), "2026-01-01T00:00:00Z", &["add", "."]);
        git_at(repo2.path(), "2026-01-01T00:00:00Z", &["commit", "-m", "base"]);
        let base = git(repo2.path(), &["rev-parse", "HEAD"]);

        git_at(repo2.path(), "2026-01-01T00:01:00Z", &["checkout", "-b", "side"]);
        fs::write(repo2.path().join("b.txt"), "trigger\n").unwrap();
        git_at(repo2.path(), "2026-01-01T00:01:00Z", &["add", "."]);
        git_at(repo2.path(), "2026-01-01T00:01:00Z", &["commit", "-m", "side change"]);

        git_at(repo2.path(), "2026-01-01T00:02:00Z", &["checkout", "main"]);
        fs::write(repo2.path().join("a.txt"), "trigger\n").unwrap();
        git_at(repo2.path(), "2026-01-01T00:02:00Z", &["add", "."]);
        git_at(repo2.path(), "2026-01-01T00:02:00Z", &["commit", "-m", "main change"]);

        git_at(
            repo2.path(),
            "2026-01-01T00:03:00Z",
            &["merge", "--no-ff", "side", "-m", "merge conflict in semantics"],
        );
        let merge_sha = git(repo2.path(), &["rev-parse", "HEAD"]);

        let cfg2 = BisectChangeConfig {
            repo_dir: repo2.path().to_path_buf(),
            good_rev: base,
            bad_rev: merge_sha.clone(),
            command: Vec::new(),
        };
        let report2 = bisect_change_with_eval(&cfg2, |dir, _| {
            let a = fs::read_to_string(dir.join("a.txt"))?;
            let b = fs::read_to_string(dir.join("b.txt"))?;
            let passed = !(a.trim() == "trigger" && b.trim() == "trigger");
            Ok(BisectEvalOutcome {
                passed,
                exit_code: if passed { 0 } else { 1 },
                detail: String::new(),
                ..Default::default()
            })
        })
        .unwrap();
        assert_eq!(
            report2.first_bad_commit.as_ref().map(|c| c.sha.as_str()),
            Some(merge_sha.as_str())
        );
    }

    #[cfg(unix)]
    #[test]
    fn ag_rust_05_signal_terminated_evaluator_aborts_inconclusive_without_blaming_commit() {
        let repo = tempfile::tempdir().unwrap();
        let shas = create_four_commit_repo(repo.path());

        // 1. Real subprocess terminated by SIGTERM via `bisect_change` must abort inconclusive
        //    with `first_bad_commit == None` and record `signal_terminated = true`.
        let report_sig = bisect_change(&BisectChangeConfig {
            repo_dir: repo.path().to_path_buf(),
            good_rev: shas[0].clone(),
            bad_rev: shas[3].clone(),
            command: vec![
                "sh".to_string(),
                "-c".to_string(),
                "kill -TERM $$".to_string(),
            ],
        })
        .unwrap();
        assert_eq!(report_sig.status, "inconclusive");
        assert!(report_sig.inconclusive);
        assert!(report_sig.first_bad_commit.is_none(), "{report_sig:?}");
        assert_eq!(report_sig.commits_tested, 1);
        assert!(report_sig.steps[0].signal_terminated);
        assert_eq!(report_sig.steps[0].termination_signal, Some(15));
        assert!(report_sig.summary.contains("Inconclusive"));

        // 2. If commit 3 failed normally (narrowing active set to commit 2) and commit 2 is then
        //    killed by a signal, we STILL must NOT blame commit 3 as `firstBadCommit` because
        //    commit 2 was never cleanly evaluated.
        let mut calls = 0usize;
        let report_partial = bisect_change_with_eval(
            &BisectChangeConfig {
                repo_dir: repo.path().to_path_buf(),
                good_rev: shas[0].clone(),
                bad_rev: shas[3].clone(),
                command: Vec::new(),
            },
            |_dir, _commit| {
                calls += 1;
                if calls == 1 {
                    Ok(BisectEvalOutcome {
                        passed: false,
                        exit_code: 1,
                        detail: "normal failure".to_string(),
                        ..Default::default()
                    })
                } else {
                    Ok(BisectEvalOutcome {
                        passed: false,
                        exit_code: -1,
                        detail: "killed by SIGKILL".to_string(),
                        termination_signal: Some(9),
                        signal_terminated: true,
                    })
                }
            },
        )
        .unwrap();
        assert_eq!(report_partial.status, "inconclusive");
        assert!(report_partial.inconclusive);
        assert!(
            report_partial.first_bad_commit.is_none(),
            "must not blame earlier failing commit when ancestor probe died by signal: {report_partial:?}"
        );
        assert_eq!(report_partial.commits_tested, 2);
        assert!(!report_partial.steps[0].signal_terminated);
        assert!(report_partial.steps[1].signal_terminated);
        assert_eq!(report_partial.steps[1].termination_signal, Some(9));
    }

    #[cfg(unix)]
    #[test]
    fn ah_rust_09_snapshot_command_kills_group_descendants_and_bounds_pipe_drain() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDirGuard::new("git-bisect-bg-pipe").unwrap();
        let pid_file = dir.path().join("bg.pid");
        let script = dir.path().join("eval.sh");
        // Spawns a background sleeper in the same process group inheriting stdout/stderr,
        // records its PID, prints tail output, and exits 1 immediately.
        fs::write(
            &script,
            format!(
                "#!/bin/sh\nsleep 30 &\necho $! > \"{}\"\necho \"evaluator failed\" >&2\nexit 1\n",
                pid_file.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        let start = Instant::now();
        let outcome = run_command_in_snapshot(dir.path(), &[script.display().to_string()]).unwrap();
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "evaluator with background pipe-inheriting child must not hang (elapsed {:?})",
            start.elapsed()
        );
        assert!(!outcome.passed);
        assert_eq!(outcome.exit_code, 1);
        assert!(outcome.detail.contains("evaluator failed"), "{outcome:?}");

        // Group-descendant sleeper must be dead too.
        let bg_pid = fs::read_to_string(&pid_file).unwrap().trim().to_string();
        assert!(!bg_pid.is_empty());
        let check = Command::new("kill").args(["-0", &bg_pid]).status().unwrap();
        assert!(!check.success(), "background helper {bg_pid} must be terminated");

        // Even if a descendant escapes process group (cannot wait or mock via setsid/nohup),
        // an open pipe reader is bounded by `drain_timeout`.
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let escape_dir = dir.path().to_path_buf();
        let escape_script = escape_dir.join("escape_pipe.sh");
        // Spawn a Python helper that calls os.setsid() while still holding stdout/stderr open.
        let escaped_pid_file = escape_dir.join("escaped.pid");
        fs::write(
            &escape_script,
            format!(
                "#!/bin/sh\n/usr/bin/python3 -c 'import os, time; p = os.fork(); \n\nif p == 0:\n os.setsid()\n open(\"{}\", \"w\").write(str(os.getpid()))\n time.sleep(2)\n' \necho \"done\" >&2\nexit 0\n",
                escaped_pid_file.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&escape_script, fs::Permissions::from_mode(0o755)).unwrap();

        std::thread::spawn(move || {
            let t0 = Instant::now();
            let res = run_command_in_snapshot_with_drain_timeout(
                &escape_dir,
                &[escape_script.display().to_string()],
                Duration::from_millis(80),
            );
            let _ = done_tx.send((res.map_err(|e| e.to_string()), t0.elapsed()));
        });
        let (res, elapsed) = done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("escaped pipe holder must hit bounded drain timeout without hanging");
        let outcome2 = res.unwrap();
        assert!(outcome2.passed, "{outcome2:?}");
        assert!(
            elapsed < Duration::from_secs(3),
            "bounded drain took unexpectedly long: {elapsed:?}"
        );
        if let Ok(epid) = fs::read_to_string(&escaped_pid_file) {
            let _ = Command::new("kill").args(["-9", epid.trim()]).status();
        }
    }
}
