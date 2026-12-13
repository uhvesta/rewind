use crate::prng::SplitMix64;
use anyhow::{bail, Context, Result};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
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

pub(crate) fn hash_output_files(project_dir: &Path, output_files: &[String]) -> Result<BTreeMap<String, String>> {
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

pub(crate) fn build_error_excerpt(stdout: &[u8], stderr: &[u8]) -> String {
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
            "cached JDK not found in '{}' for vendor={}, version={}, os={}, arch={}; run `rewind jdk-fetch --vendor {} --version {}` first",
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

fn execute_single_gradle_run(
    work_dir: &Path,
    gradlew: &Path,
    params: &GradleCheckBuildParams,
    spec: &BuildRunSpec,
    turbo_cache_init: Option<&Path>,
) -> Result<SeedBuildOutcome> {
    let task_order_path = work_dir.join("build/reports/rewind/task-order.txt");
    if task_order_path.exists() {
        let _ = fs::remove_file(&task_order_path);
    }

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
    args.extend(params.gradle_args.iter().cloned());
    for extra in crate::build_snapshot::build_gradle_snapshot_args(&params.snapshot, None) {
        if !args.contains(&extra) {
            args.push(extra);
        }
    }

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
        parse_task_order_text(&raw)
    } else {
        Vec::new()
    };

    let output_hashes = hash_output_files(work_dir, &params.output_files)?;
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
            )?);
        } else {
            out.push(execute_single_gradle_run(
                project_dir,
                gradlew,
                params,
                spec,
                turbo_cache_init,
            )?);
        }
    }
    Ok(out)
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
            )?;
            for outcome in wave_outcomes {
                tracker.record(outcome);
            }
        }
    }

    let mut report = summarize_gradle_outcomes(&tracker.outcomes, has_output_files);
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
        if !had_task_order {
            return format!(
                "All {total_seeds} runs exited 0, but build/reports/rewind/task-order.txt was not produced (unique_task_orders=0); no task-order permutation was verified. Apply the dev.rewind.jvm Gradle plugin or run `rewind install-gradle --always-on`."
            );
        }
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failure_classifications: Vec<crate::log_signatures::LogSignatureMatch>,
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
                // Preserve existing `rewind_check` / `rewind_gradle_check_build` actions when
                // test assertion failures are already covered by `failed_tests`.
                let is_compile_msg = m
                    .matched_text
                    .to_ascii_lowercase()
                    .contains("compilation failed");
                if failed_tests.is_empty() && (next_actions.is_empty() || is_compile_msg) {
                    next_actions.push(DiagnoseNextAction {
                        tool: "rewind_why_failed".to_string(),
                        args: json!({
                            "project_dir": project_dir_str,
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

    let mut owned_sig_sources: Vec<(String, String)> = Vec::new();
    let sig_inputs = collect_signature_inputs(
        &failed_tasks,
        &failed_tests,
        extra_log.as_ref(),
        &mut owned_sig_sources,
    );
    let failure_classifications =
        crate::log_signatures::classify_failure_signatures(&sig_inputs, &project_dir);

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

    append_signature_next_actions(
        &failure_classifications,
        &failed_tests,
        &project_dir_str,
        &mut next_actions,
    );

    let report_status = raw_report
        .as_ref()
        .and_then(|r| non_empty_opt(r.status.clone()));
    let has_failures =
        !failed_tests.is_empty() || !failed_tasks.is_empty() || !failure_classifications.is_empty();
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
                } else if failure_classifications.iter().any(|m| {
                    m.category == crate::log_signatures::SignatureCategory::Infra
                }) {
                    Some("infra_failure".to_string())
                } else if !failure_classifications.is_empty() {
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
        failure_classifications,
        next_actions,
    })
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

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct GradleTaskProbeMetadata {
    pub test_classes_dirs: Vec<PathBuf>,
    pub classpath: Vec<PathBuf>,
    pub working_dir: Option<PathBuf>,
    pub jvm_args: Vec<String>,
    pub system_properties: BTreeMap<String, String>,
    pub environment: BTreeMap<String, String>,
    pub java_executable: Option<PathBuf>,
}

pub fn parse_gradle_task_probe(output: &str) -> Result<GradleTaskProbeMetadata> {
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
            "REWIND_TEST_CLASSES_DIRS" => data.test_classes_dirs = paths(),
            "REWIND_TEST_CLASSPATH" => data.classpath = paths(),
            "REWIND_TEST_WORKING_DIR" if !value.is_empty() => data.working_dir = Some(value.into()),
            "REWIND_TEST_JAVA_EXE" if !value.is_empty() => {
                data.java_executable = Some(value.into())
            }
            "REWIND_TEST_JVM_ARGS_JSON" => data.jvm_args = serde_json::from_str(value)?,
            "REWIND_TEST_SYSPROPS_JSON" => data.system_properties = serde_json::from_str(value)?,
            "REWIND_TEST_ENV_JSON" => data.environment = serde_json::from_str(value)?,
            _ => {}
        }
    }
    if data.classpath.is_empty() {
        bail!("Gradle returned no Test classpath");
    }
    Ok(data)
}

/// Cache only task-specific environment overrides, never the inherited process environment.
pub fn probe_gradle_task(
    root: &Path,
    task: &GradleTestTaskInfo,
    props: &GradleForwardedProperties,
) -> Result<GradleTaskProbeMetadata> {
    use std::io::Write;
    let root = root.canonicalize()?;
    let wrapper = resolve_gradlew(&root)?;
    let mut files = BTreeMap::new();
    for entry in walkdir::WalkDir::new(&root).into_iter().filter_entry(|e| {
        e.depth() == 0
            || !matches!(
                e.file_name().to_str(),
                Some(
                    "build" | "target" | ".git" | ".gradle" | ".rewind-rt" | "node_modules" | "src"
                )
            )
    }) {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy();
        if name.starts_with("settings.gradle")
            || name.starts_with("build.gradle")
            || name == "gradle.properties"
            || entry.path().ends_with("gradle/libs.versions.toml")
            || entry.path() == wrapper
        {
            let meta = entry.metadata()?;
            files.insert(entry.path().to_owned(), (meta.len(), meta.modified()?));
        }
    }
    let script = build_gradle_classpath_probe_init_script(task, props);
    let key = crate::hash::sha256_hex(&serde_json::to_vec(&(
        &task.task_path,
        props,
        files,
        &script,
    ))?);
    let cache = root.join(".rewind-rt/cache/classpath");
    let dest = cache.join(format!("{key}.json"));
    if let Ok(bytes) = fs::read(&dest) {
        if let Ok(data) = serde_json::from_slice::<GradleTaskProbeMetadata>(&bytes) {
            if !data.classpath.is_empty() {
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
        let output = Command::new(wrapper)
            .current_dir(&root)
            .args([
                "--quiet",
                "--console=plain",
                "--no-configuration-cache",
                "--init-script",
            ])
            .arg(&tmp)
            .args(props.to_gradle_cli_args())
            .arg("help")
            .output()?;
        if !output.status.success() {
            bail!("Gradle probe exited with {}", output.status);
        }
        let data = parse_gradle_task_probe(&String::from_utf8(output.stdout)?)?;
        fs::write(&tmp, serde_json::to_vec(&data)?)?;
        fs::rename(&tmp, &dest)?;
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
        "gradle.projectsEvaluated {{\n\
         \x20   gradle.rootProject.allprojects {{ proj ->\n\
         \x20       proj.tasks.withType(org.gradle.api.tasks.testing.Test).matching {{ t ->\n\
         \x20           {matcher}\n\
         \x20       }}.all {{ t ->\n\
         {prop_lines}\
         \x20           println(\"REWIND_TEST_WORKING_DIR=\" + t.workingDir.absolutePath)\n\
         \x20           println(\"REWIND_TEST_JVM_ARGS_JSON=\" + groovy.json.JsonOutput.toJson(t.allJvmArgs))\n\
         \x20           println(\"REWIND_TEST_SYSPROPS_JSON=\" + groovy.json.JsonOutput.toJson(t.systemProperties.collectEntries {{ k,v -> [(k):String.valueOf(v)] }}))\n\
         \x20           println(\"REWIND_TEST_ENV_JSON=\" + groovy.json.JsonOutput.toJson(t.environment.findAll {{ k,v -> System.getenv(k) != String.valueOf(v) }}.collectEntries {{ k,v -> [(k):String.valueOf(v)] }}))\n\
         \x20           println(\"REWIND_TEST_JAVA_EXE=\" + (t.javaLauncher.getOrNull()?.executablePath?.asFile?.absolutePath ?: t.executable ?: ''))\n\
         \x20           println(\"REWIND_TEST_CLASSES_DIRS=\" + t.testClassesDirs.files.collect {{ it.absolutePath }}.join(File.pathSeparator))\n\
         \x20           println(\"REWIND_TEST_CLASSPATH=\" + t.classpath.files.collect {{ it.absolutePath }}.join(File.pathSeparator))\n\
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
            .any(|a| a.tool == "rewind_gradle_check_build"));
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
            missing_err.contains("rewind jdk-fetch"),
            "expected rewind jdk-fetch hint, got: {missing_err}"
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
}
