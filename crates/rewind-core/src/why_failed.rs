use crate::log_signatures::{classify_failure_signatures, LogSignatureMatch, SignatureCategory};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

/// A single task step in the reconstructed causal chain leading to build failure.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CausalStep {
    pub task_path: String,
    pub order_index: usize,
    pub outcome: String,
    pub changed: bool,
    pub is_first_changed: bool,
    pub failed: bool,
    pub change_reasons: Vec<String>,
    pub execution_reasons: Vec<String>,
}

/// Synthesized missing task dependency linking a consumer failure to an upstream producer.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MissingProducerHint {
    pub consumer_task: String,
    pub missing_resource: String,
    pub missing_kind: String,
    pub producer_task: Option<String>,
    pub evidence: String,
    pub depends_on_fix: Option<String>,
    pub groovy_fix: Option<String>,
}

/// Full provenance and root-cause analysis combining Gradle failure, cache, hermeticity,
/// task-IO manifest reports, and log signatures.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WhyFailedReport {
    pub project_dir: String,
    pub status: String,
    pub reports_read: Vec<String>,
    pub failed_tasks: Vec<String>,
    pub first_changed_task: Option<String>,
    pub upstream_causal_chain: Vec<CausalStep>,
    pub missing_producers: Vec<MissingProducerHint>,
    pub signatures: Vec<LogSignatureMatch>,
    pub summary: String,
}

/// Extended provenance report combining [`WhyFailedReport`] with static JVM bytecode
/// crash slicing, concurrency detectors, and Gradle task bytecode analysis.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WhyFailedBytecodeReport {
    pub report: WhyFailedReport,
    pub crash_slices: Vec<crate::classfile::slicer::SliceResult>,
    pub concurrency_findings: Vec<crate::classfile::detectors::ConcurrencyFinding>,
    pub gradle_static_findings: Vec<crate::classfile::gradle_static::GradleStaticFinding>,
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
enum RawTaskRef {
    Path(String),
    Obj {
        #[serde(alias = "taskPath", alias = "task_path", alias = "task", alias = "name")]
        path: String,
    },
}

impl RawTaskRef {
    fn as_path(&self) -> &str {
        match self {
            RawTaskRef::Path(s) => s.as_str(),
            RawTaskRef::Obj { path } => path.as_str(),
        }
    }
}

#[derive(Debug, Deserialize)]
struct RawFailureCause {
    #[serde(alias = "error")]
    message: Option<String>,
    description: Option<String>,
    #[serde(default, alias = "failures")]
    causes: Vec<RawFailureCause>,
}

impl RawFailureCause {
    fn best_message(&self) -> Option<String> {
        self.deepest_concrete()
            .map(|(_, msg)| msg.to_owned())
            .or_else(|| non_empty(self.message.as_deref()))
            .or_else(|| non_empty(self.description.as_deref()))
            .or_else(|| self.causes.iter().find_map(Self::best_message))
    }

    fn deepest_concrete(&self) -> Option<(usize, &str)> {
        if let Some((depth, message)) = self
            .causes
            .iter()
            .rev()
            .filter_map(Self::deepest_concrete)
            .max_by_key(|&(depth, _)| depth)
        {
            return Some((depth + 1, message));
        }
        [self.message.as_deref(), self.description.as_deref()]
            .into_iter()
            .flatten()
            .map(str::trim)
            .find(|msg| {
                !msg.is_empty()
                    && ![
                        "Execution failed for task ",
                        "A failure occurred while executing ",
                        "Compilation failed; see the compiler error output for details",
                        "Compilation error. See log",
                    ]
                    .iter()
                    .any(|prefix| msg.starts_with(prefix))
            })
            .map(|message| (0, message))
    }
}

#[derive(Debug, Deserialize)]
struct RawFailedTaskObj {
    #[serde(alias = "taskPath", alias = "task_path", alias = "task", alias = "name")]
    path: String,
    #[serde(alias = "failureType", alias = "type", alias = "exception", alias = "exceptionClass")]
    failure_type: Option<String>,
    #[serde(flatten)]
    failure: RawFailureCause,
    #[serde(
        alias = "stackTrace",
        alias = "stack_trace",
        alias = "stacktrace",
        alias = "stackTraceTop"
    )]
    stack_trace: Option<RawStackTrace>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawFailedTask {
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
    #[serde(alias = "stackTrace", alias = "stack_trace", alias = "stacktrace", alias = "stackTraceTop")]
    stack_trace: Option<RawStackTrace>,
}

#[derive(Debug, Default, Deserialize)]
struct RawFailureReport {
    status: Option<String>,
    #[serde(default, alias = "executedTasks", alias = "executed_tasks")]
    executed_tasks: Vec<RawTaskRef>,
    #[serde(default, alias = "failedTasks", alias = "failed_tasks")]
    failed_tasks: Vec<RawFailedTask>,
    #[serde(default, alias = "failedTests", alias = "failed_tests")]
    failed_tests: Vec<RawFailedTest>,
}

#[derive(Debug, Clone, Deserialize)]
struct RawInputFileFp {
    path: String,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default, alias = "mtimeMillis", alias = "mtime_millis")]
    mtime_millis: Option<u64>,
    #[serde(default, alias = "hash")]
    sha256: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct RawTaskFingerprint {
    #[serde(alias = "taskPath", alias = "task_path")]
    task_path: String,
    #[serde(default = "default_true", alias = "hasActions", alias = "has_actions")]
    has_actions: bool,
    #[serde(default = "default_unknown")]
    outcome: String,
    #[serde(default, alias = "executionReasons", alias = "execution_reasons")]
    execution_reasons: Vec<String>,
    #[serde(default, alias = "inputFiles", alias = "input_files")]
    input_files: Vec<RawInputFileFp>,
    #[serde(default, alias = "inputProperties", alias = "input_properties")]
    input_properties: BTreeMap<String, Value>,
}

#[derive(Debug, Default, Deserialize)]
struct RawFingerprintsDoc {
    #[serde(default, alias = "dependencyHashes", alias = "dependency_hashes")]
    dependency_hashes: BTreeMap<String, String>,
    #[serde(default)]
    tasks: Vec<RawTaskFingerprint>,
}

#[derive(Debug, Deserialize)]
struct RawChangedInputFile {
    path: String,
    #[serde(default, alias = "changeKind", alias = "change_kind")]
    change_kind: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawChangedInputProp {
    key: String,
    #[serde(default, alias = "changeKind", alias = "change_kind")]
    change_kind: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawChangedDependency {
    coordinate: String,
    #[serde(default, alias = "changeKind", alias = "change_kind")]
    change_kind: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawCacheMiss {
    #[serde(alias = "taskPath", alias = "task_path")]
    task_path: String,
    #[serde(default = "default_unknown")]
    outcome: String,
    #[serde(default, alias = "missKind", alias = "miss_kind")]
    miss_kind: String,
    #[serde(default, alias = "executionReasons", alias = "execution_reasons")]
    execution_reasons: Vec<String>,
    #[serde(default, alias = "changedInputFiles", alias = "changed_input_files")]
    changed_input_files: Vec<RawChangedInputFile>,
    #[serde(default, alias = "changedInputProperties", alias = "changed_input_properties")]
    changed_input_properties: Vec<RawChangedInputProp>,
}

#[derive(Debug, Default, Deserialize)]
struct RawCacheExplainDoc {
    #[serde(default, alias = "changedDependencies", alias = "changed_dependencies")]
    changed_dependencies: Vec<RawChangedDependency>,
    #[serde(default, alias = "cacheMisses", alias = "cache_misses")]
    cache_misses: Vec<RawCacheMiss>,
}

#[derive(Debug, Deserialize)]
struct RawTaskOverlap {
    #[serde(alias = "taskA", alias = "task_a")]
    task_a: String,
    #[serde(alias = "taskB", alias = "task_b")]
    task_b: String,
    #[serde(default, alias = "pathA", alias = "path_a")]
    path_a: String,
    #[serde(default, alias = "pathB", alias = "path_b")]
    path_b: String,
    #[serde(default, alias = "overlappingPath", alias = "overlapping_path")]
    overlapping_path: String,
    #[serde(default)]
    detail: String,
}

#[derive(Debug, Deserialize)]
struct RawUndeclaredOutput {
    #[serde(alias = "taskPath", alias = "task_path")]
    task_path: String,
    #[serde(default, alias = "writerTaskPath", alias = "writer_task_path")]
    writer_task_path: Option<String>,
    #[serde(default, alias = "filePath", alias = "file_path")]
    file_path: String,
    #[serde(default)]
    detail: String,
}

#[derive(Debug, Deserialize)]
struct RawNotUpToDate {
    #[serde(alias = "taskPath", alias = "task_path")]
    task_path: String,
    #[serde(default = "default_unknown")]
    outcome: String,
    #[serde(default, alias = "executionReasons", alias = "execution_reasons")]
    execution_reasons: Vec<String>,
    #[serde(default)]
    detail: String,
}

#[derive(Debug, Default, Deserialize)]
struct RawCacheAudit {
    #[serde(default, alias = "notUpToDateOnRerun", alias = "not_up_to_date_on_rerun")]
    not_up_to_date_on_rerun: Vec<RawNotUpToDate>,
}

#[derive(Debug, Default, Deserialize)]
struct RawHermeticityReport {
    #[serde(default, alias = "taskOverlaps", alias = "task_overlaps")]
    task_overlaps: Vec<RawTaskOverlap>,
    #[serde(default, alias = "undeclaredOutputs", alias = "undeclared_outputs")]
    undeclared_outputs: Vec<RawUndeclaredOutput>,
    #[serde(default, alias = "cacheAudit", alias = "cache_audit")]
    cache_audit: RawCacheAudit,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawFileCollection {
    Map(BTreeMap<String, Value>),
    List(Vec<String>),
}

impl RawFileCollection {
    fn paths(&self) -> Vec<String> {
        match self {
            RawFileCollection::Map(m) => m.keys().cloned().collect(),
            RawFileCollection::List(l) => l.clone(),
        }
    }
}

impl Default for RawFileCollection {
    fn default() -> Self {
        RawFileCollection::List(Vec::new())
    }
}

#[derive(Debug, Deserialize)]
struct RawTaskIoEntry {
    #[serde(alias = "taskPath", alias = "task_path")]
    task_path: String,
    #[serde(default, alias = "inputFiles", alias = "input_files")]
    input_files: RawFileCollection,
    #[serde(default, alias = "outputFiles", alias = "output_files")]
    output_files: RawFileCollection,
}

#[derive(Debug, Default, Deserialize)]
struct RawTaskIoManifest {
    #[serde(default)]
    tasks: Vec<RawTaskIoEntry>,
}

fn default_true() -> bool {
    true
}

fn default_unknown() -> String {
    "UNKNOWN".to_string()
}

fn non_empty(s: Option<&str>) -> Option<String> {
    s.map(str::trim)
        .filter(|v| !v.is_empty())
        .map(ToString::to_string)
}

fn read_json_if_exists<T: for<'de> Deserialize<'de>>(
    path: &Path,
    label: &str,
    reports_read: &mut Vec<String>,
) -> Result<Option<T>> {
    if !path.is_file() {
        return Ok(None);
    }
    let raw = fs::read_to_string(path)
        .with_context(|| format!("failed to read {label} at '{}'", path.display()))?;
    let parsed: T = serde_json::from_str(&raw)
        .with_context(|| format!("failed to parse {label} at '{}'", path.display()))?;
    reports_read.push(label.to_string());
    Ok(Some(parsed))
}

fn value_to_display(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn normalize_path_str(raw: &str, project_dir: &Path) -> String {
    let forward = raw.trim().replace('\\', "/");
    let proj_forward = project_dir.to_string_lossy().replace('\\', "/");
    let stripped = if !proj_forward.is_empty() && forward.starts_with(&proj_forward) {
        forward[proj_forward.len()..].trim_start_matches('/')
    } else {
        forward.trim_start_matches("./")
    };
    stripped.trim_end_matches('/').to_string()
}

fn paths_match(a: &str, b: &str) -> bool {
    if a.is_empty() || b.is_empty() {
        return false;
    }
    a == b
        || a.ends_with(&format!("/{b}"))
        || b.ends_with(&format!("/{a}"))
        || b.starts_with(&format!("{a}/"))
        || a.starts_with(&format!("{b}/"))
}

fn diff_task_fingerprints(
    prev: &RawTaskFingerprint,
    curr: &RawTaskFingerprint,
) -> Vec<String> {
    let mut reasons = Vec::new();

    let prev_files: BTreeMap<&str, &RawInputFileFp> =
        prev.input_files.iter().map(|f| (f.path.as_str(), f)).collect();
    let curr_files: BTreeMap<&str, &RawInputFileFp> =
        curr.input_files.iter().map(|f| (f.path.as_str(), f)).collect();
    let all_paths: BTreeSet<&str> = prev_files
        .keys()
        .chain(curr_files.keys())
        .copied()
        .collect();

    for path in all_paths {
        match (prev_files.get(path), curr_files.get(path)) {
            (None, Some(_)) => reasons.push(format!("input file added: {path}")),
            (Some(_), None) => reasons.push(format!("input file removed: {path}")),
            (Some(p), Some(c)) => {
                if let (Some(ps), Some(cs)) = (&p.sha256, &c.sha256) {
                    if ps != cs {
                        reasons.push(format!("input file changed: {path}"));
                        continue;
                    }
                }
                if p.size.is_some() && c.size.is_some() && p.size != c.size {
                    reasons.push(format!("input file size changed: {path}"));
                } else if p.sha256.is_none()
                    && c.sha256.is_none()
                    && p.mtime_millis.is_some()
                    && c.mtime_millis.is_some()
                    && p.mtime_millis != c.mtime_millis
                {
                    reasons.push(format!("input file mtime changed: {path}"));
                }
            }
            (None, None) => {}
        }
    }

    let all_props: BTreeSet<&str> = prev
        .input_properties
        .keys()
        .chain(curr.input_properties.keys())
        .map(String::as_str)
        .collect();

    for key in all_props {
        match (prev.input_properties.get(key), curr.input_properties.get(key)) {
            (None, Some(cv)) => {
                reasons.push(format!("input property added: {key}={}", value_to_display(cv)))
            }
            (Some(_), None) => reasons.push(format!("input property removed: {key}")),
            (Some(pv), Some(cv)) if pv != cv => reasons.push(format!(
                "input property changed: {key} ({} -> {})",
                value_to_display(pv),
                value_to_display(cv)
            )),
            _ => {}
        }
    }

    reasons
}

fn collect_changed_dependencies(
    prev_fp: Option<&RawFingerprintsDoc>,
    curr_fp: Option<&RawFingerprintsDoc>,
    cache_explain: Option<&RawCacheExplainDoc>,
) -> Vec<(String, String)> {
    let mut out: BTreeMap<String, String> = BTreeMap::new();

    if let (Some(prev), Some(curr)) = (prev_fp, curr_fp) {
        let coords: BTreeSet<&str> = prev
            .dependency_hashes
            .keys()
            .chain(curr.dependency_hashes.keys())
            .map(String::as_str)
            .collect();
        for coord in coords {
            match (
                prev.dependency_hashes.get(coord),
                curr.dependency_hashes.get(coord),
            ) {
                (None, Some(_)) => {
                    out.insert(coord.to_string(), "added".to_string());
                }
                (Some(_), None) => {
                    out.insert(coord.to_string(), "removed".to_string());
                }
                (Some(p), Some(c)) if p != c => {
                    out.insert(coord.to_string(), "changed".to_string());
                }
                _ => {}
            }
        }
    }

    if let Some(explain) = cache_explain {
        for dep in &explain.changed_dependencies {
            out.entry(dep.coordinate.clone()).or_insert_with(|| {
                non_empty(dep.change_kind.as_deref()).unwrap_or_else(|| "changed".to_string())
            });
        }
    }

    out.into_iter().collect()
}

fn dependency_matches_task(coord: &str, fp: &RawTaskFingerprint) -> bool {
    let parts: Vec<&str> = coord.split(':').collect();
    let artifact = parts.get(1).copied().unwrap_or(coord);
    if artifact.is_empty() {
        return false;
    }
    if fp.input_files.iter().any(|f| f.path.contains(artifact)) {
        return true;
    }
    fp.input_properties
        .iter()
        .any(|(k, v)| k.contains(artifact) || value_to_display(v).contains(coord))
}

fn derive_execution_order(
    failure_report: Option<&RawFailureReport>,
    task_io: Option<&RawTaskIoManifest>,
    curr_fp: Option<&RawFingerprintsDoc>,
    cache_explain: Option<&RawCacheExplainDoc>,
    failed_set: &BTreeSet<String>,
    project_dir: &Path,
) -> Vec<String> {
    let mut order = Vec::new();
    let mut seen = BTreeSet::new();

    if let Some(fr) = failure_report {
        for entry in &fr.executed_tasks {
            let p = entry.as_path().trim();
            if !p.is_empty() && seen.insert(p.to_string()) {
                order.push(p.to_string());
            }
        }
    }

    if order.is_empty() {
        // Reconstruct topological order from task-io-manifest output->input edges when available.
        let mut nodes: BTreeSet<String> = BTreeSet::new();
        let mut outputs_by_task: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut inputs_by_task: BTreeMap<String, Vec<String>> = BTreeMap::new();

        if let Some(manifest) = task_io {
            for t in &manifest.tasks {
                nodes.insert(t.task_path.clone());
                outputs_by_task.insert(
                    t.task_path.clone(),
                    t.output_files
                        .paths()
                        .into_iter()
                        .map(|p| normalize_path_str(&p, project_dir))
                        .collect(),
                );
                inputs_by_task.insert(
                    t.task_path.clone(),
                    t.input_files
                        .paths()
                        .into_iter()
                        .map(|p| normalize_path_str(&p, project_dir))
                        .collect(),
                );
            }
        }
        if let Some(fp) = curr_fp {
            for t in &fp.tasks {
                if t.has_actions {
                    nodes.insert(t.task_path.clone());
                }
            }
        }
        if let Some(explain) = cache_explain {
            for m in &explain.cache_misses {
                nodes.insert(m.task_path.clone());
            }
        }
        for ft in failed_set {
            nodes.insert(ft.clone());
        }

        let mut adj: BTreeMap<String, BTreeSet<String>> =
            nodes.iter().map(|n| (n.clone(), BTreeSet::new())).collect();
        let mut in_deg: BTreeMap<String, usize> =
            nodes.iter().map(|n| (n.clone(), 0)).collect();

        for (prod, outs) in &outputs_by_task {
            for (cons, ins) in &inputs_by_task {
                if prod == cons {
                    continue;
                }
                let overlaps = outs
                    .iter()
                    .any(|o| ins.iter().any(|i| paths_match(o, i)));
                if overlaps && adj.get_mut(prod).is_some_and(|s| s.insert(cons.clone())) {
                    *in_deg.entry(cons.clone()).or_insert(0) += 1;
                }
            }
        }

        let mut ready: BTreeSet<String> = in_deg
            .iter()
            .filter_map(|(k, &d)| if d == 0 { Some(k.clone()) } else { None })
            .collect();
        while let Some(u) = ready.pop_first() {
            if seen.insert(u.clone()) {
                order.push(u.clone());
            }
            if let Some(nexts) = adj.get(&u) {
                for v in nexts {
                    if let Some(d) = in_deg.get_mut(v) {
                        *d = d.saturating_sub(1);
                        if *d == 0 {
                            ready.insert(v.clone());
                        }
                    }
                }
            }
        }
        for n in nodes {
            if seen.insert(n.clone()) {
                order.push(n);
            }
        }
    }

    for ft in failed_set {
        if seen.insert(ft.clone()) {
            order.push(ft.clone());
        }
    }

    order
}

#[derive(Clone, Debug)]
struct ParsedMissingResource {
    consumer_task: String,
    resource: String,
    kind: &'static str,
}

fn strip_trailing_reason(s: &str) -> &str {
    let s = s.trim();
    let s = s
        .split(" (No such file or directory)")
        .next()
        .unwrap_or(s);
    let s = s.split(" (The system cannot find").next().unwrap_or(s);
    s.trim().trim_matches(|c: char| c == '\'' || c == '"' || c == '.' || c == ',')
}

fn extract_missing_resources(consumer: &str, text: &str) -> Vec<ParsedMissingResource> {
    let mut found = Vec::new();
    let lines: Vec<&str> = text.lines().collect();
    let mut active_consumer = consumer.to_string();

    let mut i = 0;
    while i < lines.len() {
        let line = lines[i].trim();

        // Track `> Task :foo:bar` headers when scanning a raw build log.
        if let Some(rest) = line.strip_prefix("> Task ") {
            if let Some(task_tok) = rest.split_whitespace().next() {
                if task_tok.starts_with(':') {
                    active_consumer = task_tok.to_string();
                }
            }
            i += 1;
            continue;
        }

        if let Some(idx) = line.find("NoSuchFileException:") {
            let raw = strip_trailing_reason(&line[idx + "NoSuchFileException:".len()..]);
            if !raw.is_empty() {
                found.push(ParsedMissingResource {
                    consumer_task: active_consumer.clone(),
                    resource: raw.to_string(),
                    kind: "file",
                });
            }
        } else if let Some(idx) = line.find("FileNotFoundException:") {
            let raw = strip_trailing_reason(&line[idx + "FileNotFoundException:".len()..]);
            if !raw.is_empty() {
                found.push(ParsedMissingResource {
                    consumer_task: active_consumer.clone(),
                    resource: raw.to_string(),
                    kind: "file",
                });
            }
        } else if let Some(idx) = line.find("ClassNotFoundException:") {
            let raw = strip_trailing_reason(&line[idx + "ClassNotFoundException:".len()..]);
            let cls = raw.split_whitespace().next().unwrap_or(raw).replace('/', ".");
            if !cls.is_empty() {
                found.push(ParsedMissingResource {
                    consumer_task: active_consumer.clone(),
                    resource: cls,
                    kind: "class",
                });
            }
        } else if let Some(idx) = line.find("does not exist") {
            let prefix = line[..idx].trim();
            let lower = prefix.to_ascii_lowercase();
            if lower.split_whitespace().rev().nth(1) == Some("task") {
                i += 1;
                continue;
            }
            let extracted = if let Some(quoted) = prefix.rsplit('\'').nth(1) {
                quoted.trim()
            } else if let Some(quoted) = prefix.rsplit('"').nth(1) {
                quoted.trim()
            } else {
                prefix.split_whitespace().last().unwrap_or("")
            };
            let cleaned = strip_trailing_reason(extracted);
            if !cleaned.is_empty() {
                found.push(ParsedMissingResource {
                    consumer_task: active_consumer.clone(),
                    resource: cleaned.to_string(),
                    kind: "file",
                });
            }
        } else if let Some(rest) = [
            "Unresolved reference",
            "not found: type ",
            "not found: value ",
            "unable to resolve class ",
        ]
        .iter()
        .find_map(|marker| line.split_once(marker).map(|(_, rest)| rest))
        {
            if let Some(name) = rest
                .trim_start_matches([':', ' '])
                .split_whitespace()
                .next()
            {
                found.push(ParsedMissingResource {
                    consumer_task: active_consumer.clone(),
                    resource: name.trim_matches(['\'', '`', '.']).to_string(),
                    kind: "symbol",
                });
            }
        } else if line.contains("cannot find symbol") {
            let mut symbol_name: Option<String> = None;
            for lookahead in lines.iter().skip(i + 1).take(5) {
                let t = lookahead.trim();
                if let Some(rest) = t.strip_prefix("symbol:") {
                    let sym_tok = rest.trim().split_whitespace().last().unwrap_or("");
                    let sym_clean = sym_tok.trim_end_matches("()").trim();
                    if !sym_clean.is_empty() {
                        symbol_name = Some(sym_clean.to_string());
                    }
                    break;
                }
            }
            if symbol_name.is_none() {
                if let Some(after) = line.split("cannot find symbol:").nth(1) {
                    let tok = after.trim().split_whitespace().last().unwrap_or("");
                    if !tok.is_empty() {
                        symbol_name = Some(tok.to_string());
                    }
                }
            }
            if let Some(sym) = symbol_name {
                found.push(ParsedMissingResource {
                    consumer_task: active_consumer.clone(),
                    resource: sym,
                    kind: "symbol",
                });
            }
        }

        i += 1;
    }

    found
}

fn discover_subproject_dirs(project_dir: &Path) -> Vec<String> {
    let mut subprojects = BTreeSet::new();
    for entry in WalkDir::new(project_dir)
        .max_depth(4)
        .into_iter()
        .filter_entry(|e| {
            let name = e.file_name().to_string_lossy();
            !matches!(
                name.as_ref(),
                ".git" | ".gradle" | "build" | "target" | "node_modules"
            )
        })
        .filter_map(Result::ok)
    {
        if entry.file_type().is_file() {
            let fname = entry.file_name().to_string_lossy();
            if fname == "build.gradle" || fname == "build.gradle.kts" {
                if let Some(parent) = entry.path().parent() {
                    if parent != project_dir {
                        if let Ok(rel) = parent.strip_prefix(project_dir) {
                            let s = rel.to_string_lossy().replace('\\', "/");
                            if !s.is_empty() {
                                subprojects.insert(s);
                            }
                        }
                    }
                }
            }
        }
    }
    subprojects.into_iter().collect()
}

fn class_or_symbol_matches_output(resource: &str, kind: &str, out_norm: &str) -> bool {
    if kind == "class" {
        let rel_class = format!("{}.class", resource.replace('.', "/"));
        let rel_java = format!("{}.java", resource.replace('.', "/"));
        let simple = resource.rsplit('.').next().unwrap_or(resource);
        return out_norm.ends_with(&rel_class)
            || out_norm.ends_with(&rel_java)
            || out_norm.ends_with(&format!("/{simple}.class"))
            || out_norm.ends_with(&format!("/{simple}.java"));
    }
    // kind == "symbol"
    out_norm.ends_with(&format!("/{resource}.java"))
        || out_norm.ends_with(&format!("/{resource}.class"))
        || out_norm.ends_with(&format!("{resource}.java"))
        || out_norm.ends_with(&format!("{resource}.class"))
        || out_norm.contains(&format!("/{resource}"))
}

fn match_producer_for_resource(
    parsed: &ParsedMissingResource,
    project_dir: &Path,
    task_io: Option<&RawTaskIoManifest>,
    hermeticity: Option<&RawHermeticityReport>,
    known_tasks: &[String],
    subprojects: &[String],
) -> (Option<String>, String) {
    let norm_res = normalize_path_str(&parsed.resource, project_dir);

    // 1. Check task-io-manifest.json outputs.
    if let Some(manifest) = task_io {
        for entry in &manifest.tasks {
            if entry.task_path == parsed.consumer_task {
                continue;
            }
            for raw_out in entry.output_files.paths() {
                let out_norm = normalize_path_str(&raw_out, project_dir);
                let matched = if parsed.kind == "file" {
                    paths_match(&out_norm, &norm_res)
                } else {
                    class_or_symbol_matches_output(&parsed.resource, parsed.kind, &out_norm)
                };
                if matched {
                    return (
                        Some(entry.task_path.clone()),
                        format!("Matched task-io-manifest.json output '{out_norm}'"),
                    );
                }
            }
        }
    }

    // 2. Check hermeticity-report.json undeclaredOutputs & taskOverlaps.
    if let Some(herm) = hermeticity {
        for u in &herm.undeclared_outputs {
            let file_norm = normalize_path_str(&u.file_path, project_dir);
            let matched = if parsed.kind == "file" {
                paths_match(&file_norm, &norm_res)
            } else {
                class_or_symbol_matches_output(&parsed.resource, parsed.kind, &file_norm)
            };
            if matched {
                let candidate = u
                    .writer_task_path
                    .as_deref()
                    .filter(|p| !p.is_empty() && *p != parsed.consumer_task)
                    .unwrap_or(u.task_path.as_str());
                if candidate != parsed.consumer_task {
                    return (
                        Some(candidate.to_string()),
                        format!("Matched hermeticity-report.json undeclaredOutput '{file_norm}'"),
                    );
                }
            }
        }

        for ov in &herm.task_overlaps {
            let ov_norm = normalize_path_str(&ov.overlapping_path, project_dir);
            let pa_norm = normalize_path_str(&ov.path_a, project_dir);
            let pb_norm = normalize_path_str(&ov.path_b, project_dir);
            let path_hits = if parsed.kind == "file" {
                paths_match(&ov_norm, &norm_res)
                    || paths_match(&pa_norm, &norm_res)
                    || paths_match(&pb_norm, &norm_res)
            } else {
                class_or_symbol_matches_output(&parsed.resource, parsed.kind, &ov_norm)
            };
            if path_hits {
                let candidate = if ov.task_a == parsed.consumer_task {
                    Some(ov.task_b.clone())
                } else if ov.task_b == parsed.consumer_task {
                    Some(ov.task_a.clone())
                } else {
                    Some(ov.task_a.clone())
                };
                if let Some(prod) = candidate {
                    return (
                        Some(prod),
                        format!("Matched hermeticity-report.json taskOverlap on '{ov_norm}'"),
                    );
                }
            }
        }
    }

    // 3. Subproject directory / prefix match.
    let mut subproj_prefixes: BTreeSet<String> = subprojects.iter().cloned().collect();
    for t in known_tasks {
        let trimmed = t.trim_start_matches(':');
        if let Some((prefix, _)) = trimmed.rsplit_once(':') {
            let dir_like = prefix.replace(':', "/");
            subproj_prefixes.insert(dir_like);
        }
    }

    for sub in subproj_prefixes {
        let gradle_prefix = format!(":{}:", sub.replace('/', ":"));
        let hits_sub = norm_res.starts_with(&format!("{sub}/"))
            || norm_res.contains(&format!("/{sub}/"));
        if !hits_sub {
            continue;
        }
        let candidates: Vec<&String> = known_tasks
            .iter()
            .filter(|t| t.starts_with(&gradle_prefix) && *t != &parsed.consumer_task)
            .collect();
        if let Some(best) = candidates
            .iter()
            .find(|t| {
                let leaf = t.rsplit(':').next().unwrap_or("");
                leaf.contains("gen")
                    || leaf.contains("Gen")
                    || leaf.starts_with("compile")
                    || leaf == "jar"
                    || leaf == "processResources"
            })
            .or_else(|| candidates.first())
        {
            return (
                Some((*best).clone()),
                format!("Matched subproject directory '{sub}' to task '{best}'"),
            );
        }
    }

    (
        None,
        format!(
            "No producer found in task-io-manifest, hermeticity-report, or subprojects for '{}'",
            parsed.resource
        ),
    )
}

fn debug_variant_to_snake_case(val: &impl std::fmt::Debug) -> String {
    let raw = format!("{val:?}");
    let variant = raw.split(['(', '{', ' ']).next().unwrap_or(&raw);
    let chars: Vec<char> = variant.chars().collect();
    let mut out = String::with_capacity(chars.len() + 4);
    for (i, &ch) in chars.iter().enumerate() {
        if ch.is_ascii_uppercase() {
            let prev_lower_or_digit =
                i > 0 && (chars[i - 1].is_ascii_lowercase() || chars[i - 1].is_ascii_digit());
            let next_lower = i + 1 < chars.len() && chars[i + 1].is_ascii_lowercase();
            let prev_upper = i > 0 && chars[i - 1].is_ascii_uppercase();
            if i > 0 && (prev_lower_or_digit || (prev_upper && next_lower)) {
                out.push('_');
            }
            out.push(ch.to_ascii_lowercase());
        } else if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if ch == '-' || ch == '_' {
            out.push('_');
        }
    }
    out
}

fn has_jvm_stack_frames(text: &str) -> bool {
    text.contains("\tat ")
        || text
            .lines()
            .any(|line| line.trim_start().starts_with("at "))
}

fn collect_why_failed_bytecode_roots(
    canonical_dir: &Path,
    extra_classpath: &[PathBuf],
) -> Vec<PathBuf> {
    let mut roots = crate::classfile::gradle_static::discover_gradle_bytecode_roots(canonical_dir);
    let mut candidates = vec![
        canonical_dir.join("build/classes"),
        canonical_dir.join("buildSrc/build/classes"),
    ];
    let build_logic = canonical_dir.join("build-logic");
    if build_logic.is_dir() {
        for entry in WalkDir::new(&build_logic)
            .max_depth(4)
            .into_iter()
            .filter_map(Result::ok)
        {
            if entry.file_type().is_dir()
                && entry.file_name() == "classes"
                && entry
                    .path()
                    .parent()
                    .and_then(|p| p.file_name())
                    .is_some_and(|n| n == "build")
            {
                candidates.push(entry.into_path());
            }
        }
    }
    for sub in discover_subproject_dirs(canonical_dir) {
        candidates.push(canonical_dir.join(sub).join("build/classes"));
    }
    for cand in candidates {
        if cand.is_dir()
            && !roots
                .iter()
                .any(|r| r == &cand || r.starts_with(&cand) || cand.starts_with(r))
        {
            roots.push(cand);
        }
    }
    for cp in extra_classpath {
        let resolved = if cp.is_absolute() {
            cp.clone()
        } else {
            canonical_dir.join(cp)
        };
        if (resolved.is_dir() || resolved.is_file()) && !roots.contains(&resolved) {
            roots.push(resolved);
        }
    }
    roots
}

/// Perform provenance & causal-chain analysis across Rewind Gradle reports under
/// `<project_dir>/build/reports/rewind/` plus optional build log.
pub fn analyze_why_failed(project_dir: &Path, log_path: Option<&Path>) -> Result<WhyFailedReport> {
    Ok(analyze_why_failed_with_bytecode(project_dir, log_path, &[])?.report)
}

/// Perform provenance & causal-chain analysis enriched with static JVM bytecode crash slicing,
/// concurrency detectors, and Gradle task bytecode analysis when `.class` files or
/// `extra_classpath` entries are present.
pub fn analyze_why_failed_with_bytecode(
    project_dir: &Path,
    log_path: Option<&Path>,
    extra_classpath: &[PathBuf],
) -> Result<WhyFailedBytecodeReport> {
    if !project_dir.is_dir() {
        bail!("project_dir '{}' does not exist", project_dir.display());
    }
    let canonical_dir = fs::canonicalize(project_dir).with_context(|| {
        format!(
            "failed to canonicalize project_dir '{}'",
            project_dir.display()
        )
    })?;
    let report_dir = canonical_dir.join("build/reports/rewind");

    let mut reports_read = Vec::new();
    let failure_report: Option<RawFailureReport> = read_json_if_exists(
        &report_dir.join("failure-report.json"),
        "failure-report.json",
        &mut reports_read,
    )?;
    let curr_fp: Option<RawFingerprintsDoc> = read_json_if_exists(
        &report_dir.join("cache-fingerprints.json"),
        "cache-fingerprints.json",
        &mut reports_read,
    )?;
    let prev_fp: Option<RawFingerprintsDoc> = read_json_if_exists(
        &report_dir.join("cache-fingerprints.prev.json"),
        "cache-fingerprints.prev.json",
        &mut reports_read,
    )?;
    let cache_explain: Option<RawCacheExplainDoc> = read_json_if_exists(
        &report_dir.join("cache-explain.json"),
        "cache-explain.json",
        &mut reports_read,
    )?;
    let hermeticity: Option<RawHermeticityReport> = read_json_if_exists(
        &report_dir.join("hermeticity-report.json"),
        "hermeticity-report.json",
        &mut reports_read,
    )?;
    let task_io: Option<RawTaskIoManifest> = read_json_if_exists(
        &report_dir.join("task-io-manifest.json"),
        "task-io-manifest.json",
        &mut reports_read,
    )?;

    let resolved_log_path = match log_path {
        Some(p) if p.is_absolute() => p.to_path_buf(),
        Some(p) => canonical_dir.join(p),
        None => report_dir.join("build.log"),
    };
    let extra_log: Option<(String, String)> = if resolved_log_path.is_file() {
        let body = fs::read_to_string(&resolved_log_path).with_context(|| {
            format!(
                "failed to read build log '{}'",
                resolved_log_path.display()
            )
        })?;
        reports_read.push(resolved_log_path.to_string_lossy().into_owned());
        Some((resolved_log_path.to_string_lossy().into_owned(), body))
    } else {
        None
    };

    // Collect failed tasks and failure texts.
    let mut failed_tasks: Vec<String> = Vec::new();
    let mut failed_set: BTreeSet<String> = BTreeSet::new();
    let mut failure_texts: Vec<(String, String)> = Vec::new();

    if let Some(ref fr) = failure_report {
        for ft in &fr.failed_tasks {
            match ft {
                RawFailedTask::Path(p) => {
                    let tp = p.trim().to_string();
                    if !tp.is_empty() && failed_set.insert(tp.clone()) {
                        failed_tasks.push(tp);
                    }
                }
                RawFailedTask::Obj(obj) => {
                    let tp = obj.path.trim().to_string();
                    if !tp.is_empty() && failed_set.insert(tp.clone()) {
                        failed_tasks.push(tp.clone());
                    }
                    if let Some(ftype) = non_empty(obj.failure_type.as_deref()) {
                        failure_texts.push((tp.clone(), ftype));
                    }
                    if let Some(msg) = obj.failure.best_message() {
                        failure_texts.push((tp.clone(), msg));
                    }
                    if let Some(st) = obj.stack_trace.as_ref().map(RawStackTrace::as_string) {
                        if !st.trim().is_empty() {
                            failure_texts.push((tp, st));
                        }
                    }
                }
            }
        }
        for test in &fr.failed_tests {
            let tp = non_empty(test.task_path.as_deref()).unwrap_or_else(|| ":test".to_string());
            let cls = test.class_name.as_deref().unwrap_or("");
            let src = format!("{tp} ({cls}#{})", test.method_name);
            if let Some(ftype) = non_empty(test.failure_type.as_deref()) {
                failure_texts.push((src.clone(), ftype));
            }
            if let Some(msg) = non_empty(test.message.as_deref()) {
                failure_texts.push((tp.clone(), msg));
            }
            if let Some(st) = test.stack_trace.as_ref().map(RawStackTrace::as_string) {
                if !st.trim().is_empty() {
                    failure_texts.push((tp, st));
                }
            }
        }
    }

    // Classify failure signatures across all messages + build log.
    let mut sig_slices: Vec<(&str, &str)> = failure_texts
        .iter()
        .map(|(s, t)| (s.as_str(), t.as_str()))
        .collect();
    if let Some((ref src, ref body)) = extra_log {
        sig_slices.push((src.as_str(), body.as_str()));
    }
    let mut signatures = classify_failure_signatures(&sig_slices, &canonical_dir);

    let bytecode_roots = collect_why_failed_bytecode_roots(&canonical_dir, extra_classpath);
    let mut crash_slices = Vec::new();
    let mut concurrency_findings = Vec::new();
    let mut gradle_static_findings = Vec::new();

    if !bytecode_roots.is_empty() {
        let scan = crate::classfile::zip_scan::scan_classpath(&bytecode_roots)?;
        let mut views = Vec::with_capacity(scan.classes.len());
        let mut origins = Vec::with_capacity(scan.classes.len());
        for lc in &scan.classes {
            if let Ok(view) = crate::classfile::parser::parse_class(&lc.bytes) {
                views.push(view);
                origins.push(lc.source_origin.clone());
            }
        }
        if !views.is_empty() {
            let cp_display = bytecode_roots
                .first()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "build/classes/java/main".to_string());

            for &(src, text) in &sig_slices {
                if has_jvm_stack_frames(text) {
                    if let Ok(slice_res) =
                        crate::classfile::slicer::slice_crash_trace(text, &views)
                    {
                        if !slice_res.target_bci_set.breakpoints.is_empty()
                            && !crash_slices.contains(&slice_res)
                        {
                            signatures.push(LogSignatureMatch {
                                id: "bytecode_crash_slice".to_string(),
                                category: SignatureCategory::Code,
                                label: "Bytecode Crash Slice".to_string(),
                                matched_text: slice_res.summary.clone(),
                                source: src.to_string(),
                                remediation: format!(
                                    "Crash trace sliced against compiled bytecode ({} breakpoints, {} causal shared reads, {} mutators). Use surgical scheduling on the sliced BCI sites.",
                                    slice_res.target_bci_set.breakpoints.len(),
                                    slice_res.target_bci_set.causal_shared_reads.len(),
                                    slice_res.target_bci_set.causal_mutators.len(),
                                ),
                                next_commands: vec![format!(
                                    "rewind slice-crash --classpath {cp_display} --json"
                                )],
                            });
                            crash_slices.push(slice_res);
                        }
                    }
                }
            }

            if let Ok(findings) = crate::classfile::detectors::run_concurrency_detectors(&views) {
                for f in &findings {
                    let sig_id =
                        format!("static_bytecode_{}", debug_variant_to_snake_case(&f.kind));
                    let source = match (&f.source_file, f.line) {
                        (Some(sf), Some(ln)) => format!("{sf}:{ln}"),
                        (Some(sf), None) => sf.clone(),
                        _ => format!("{}.{}@bci:{}", f.class_name, f.method_name, f.bci),
                    };
                    signatures.push(LogSignatureMatch {
                        id: sig_id,
                        category: SignatureCategory::Code,
                        label: format!("Static Bytecode Concurrency: {:?}", f.kind),
                        matched_text: format!(
                            "{}.{} ({}) - {}",
                            f.class_name, f.method_name, f.field_or_lock, f.description
                        ),
                        source,
                        remediation: f.remediation.clone(),
                        next_commands: vec![format!(
                            "rewind audit-bytecode --project-dir {} --json",
                            canonical_dir.display()
                        )],
                    });
                }
                concurrency_findings = findings;
            }

            if let Ok(gradle_rep) =
                crate::classfile::gradle_static::audit_gradle_classes(&views, &origins)
            {
                for f in &gradle_rep.findings {
                    let sig_id =
                        format!("gradle_static_{}", debug_variant_to_snake_case(&f.kind));
                    let source = match (&f.source_file, f.line) {
                        (Some(sf), Some(ln)) => format!("{sf}:{ln}"),
                        (Some(sf), None) => sf.clone(),
                        _ => format!("{}.{}@bci:{}", f.class_name, f.method_name, f.bci),
                    };
                    signatures.push(LogSignatureMatch {
                        id: sig_id,
                        category: SignatureCategory::Code,
                        label: format!("Gradle Static Bytecode: {:?}", f.kind),
                        matched_text: format!(
                            "{}.{} ({}) - {}",
                            f.class_name, f.method_name, f.target_api_or_property, f.description
                        ),
                        source,
                        remediation: f.remediation.clone(),
                        next_commands: vec![format!(
                            "rewind audit-bytecode --project-dir {} --gradle --json",
                            canonical_dir.display()
                        )],
                    });
                }
                gradle_static_findings = gradle_rep.findings;
            }
        }
    }

    // Build causal chain across executed tasks in topological/execution order.
    let execution_order = derive_execution_order(
        failure_report.as_ref(),
        task_io.as_ref(),
        curr_fp.as_ref(),
        cache_explain.as_ref(),
        &failed_set,
        &canonical_dir,
    );

    let prev_fp_map: BTreeMap<&str, &RawTaskFingerprint> = prev_fp
        .as_ref()
        .map(|doc| {
            doc.tasks
                .iter()
                .map(|t| (t.task_path.as_str(), t))
                .collect()
        })
        .unwrap_or_default();
    let curr_fp_map: BTreeMap<&str, &RawTaskFingerprint> = curr_fp
        .as_ref()
        .map(|doc| {
            doc.tasks
                .iter()
                .map(|t| (t.task_path.as_str(), t))
                .collect()
        })
        .unwrap_or_default();
    let explain_map: BTreeMap<&str, &RawCacheMiss> = cache_explain
        .as_ref()
        .map(|doc| {
            doc.cache_misses
                .iter()
                .map(|m| (m.task_path.as_str(), m))
                .collect()
        })
        .unwrap_or_default();
    let changed_deps = collect_changed_dependencies(
        prev_fp.as_ref(),
        curr_fp.as_ref(),
        cache_explain.as_ref(),
    );

    let mut attributed_deps: BTreeSet<String> = BTreeSet::new();
    let mut steps: Vec<CausalStep> = Vec::with_capacity(execution_order.len());

    for (idx, task_path) in execution_order.iter().enumerate() {
        let curr_t = curr_fp_map.get(task_path.as_str()).copied();
        let prev_t = prev_fp_map.get(task_path.as_str()).copied();
        let explain_t = explain_map.get(task_path.as_str()).copied();
        let failed = failed_set.contains(task_path);

        let outcome = if failed {
            "FAILED".to_string()
        } else if let Some(c) = curr_t {
            c.outcome.clone()
        } else if let Some(e) = explain_t {
            e.outcome.clone()
        } else {
            "EXECUTED".to_string()
        };

        let mut execution_reasons = Vec::new();
        if let Some(c) = curr_t {
            execution_reasons.extend(c.execution_reasons.clone());
        } else if let Some(e) = explain_t {
            execution_reasons.extend(e.execution_reasons.clone());
        }

        let mut change_reasons = Vec::new();

        // 1. Fingerprint diff vs previous build.
        if let Some(c) = curr_t {
            if let Some(p) = prev_t {
                change_reasons.extend(diff_task_fingerprints(p, c));
            } else if prev_fp.is_some() && c.has_actions && outcome != "UP-TO-DATE" {
                change_reasons.push("new task (no previous fingerprint)".to_string());
            }

            for (coord, kind) in &changed_deps {
                if dependency_matches_task(coord, c) {
                    attributed_deps.insert(coord.clone());
                    change_reasons.push(format!("dependency {kind}: {coord}"));
                }
            }
        }

        // 2. cache-explain.json findings.
        if let Some(miss) = explain_t {
            for cf in &miss.changed_input_files {
                let kind = cf.change_kind.as_deref().unwrap_or("changed");
                let msg = format!("input file {kind}: {}", cf.path);
                if !change_reasons.iter().any(|r| r.contains(&cf.path)) {
                    change_reasons.push(msg);
                }
            }
            for cp in &miss.changed_input_properties {
                let kind = cp.change_kind.as_deref().unwrap_or("changed");
                let msg = format!("input property {kind}: {}", cp.key);
                if !change_reasons.iter().any(|r| r.contains(&cp.key)) {
                    change_reasons.push(msg);
                }
            }
            if change_reasons.is_empty()
                && (miss.miss_kind == "input_changed" || miss.miss_kind == "no_previous_fingerprint")
            {
                change_reasons.push(format!("cache miss ({})", miss.miss_kind));
            }
        }

        // 3. hermeticity-report.json findings.
        if let Some(ref herm) = hermeticity {
            for r in &herm.cache_audit.not_up_to_date_on_rerun {
                if r.task_path == *task_path {
                    for er in &r.execution_reasons {
                        if !execution_reasons.contains(er) {
                            execution_reasons.push(er.clone());
                        }
                    }
                    let detail = if r.detail.trim().is_empty() {
                        format!("not up-to-date on rerun ({})", r.outcome)
                    } else {
                        r.detail.clone()
                    };
                    change_reasons.push(detail);
                }
            }
            for u in &herm.undeclared_outputs {
                if u.task_path == *task_path
                    || u.writer_task_path.as_deref() == Some(task_path.as_str())
                {
                    let detail = if u.detail.trim().is_empty() {
                        format!("undeclared output: {}", u.file_path)
                    } else {
                        u.detail.clone()
                    };
                    change_reasons.push(detail);
                }
            }
            for ov in &herm.task_overlaps {
                if ov.task_a == *task_path || ov.task_b == *task_path {
                    let detail = if ov.detail.trim().is_empty() {
                        format!(
                            "task overlap between {} and {} on {}",
                            ov.task_a, ov.task_b, ov.overlapping_path
                        )
                    } else {
                        ov.detail.clone()
                    };
                    change_reasons.push(detail);
                }
            }
        }

        let changed = !change_reasons.is_empty();
        steps.push(CausalStep {
            task_path: task_path.clone(),
            order_index: idx,
            outcome,
            changed,
            is_first_changed: false,
            failed,
            change_reasons,
            execution_reasons,
        });
    }

    // Attribute unattributed dependency hash changes to the earliest active step if nothing
    // else changed yet (common when fingerprints omit individual dependency jar paths).
    let unattributed_deps: Vec<(String, String)> = changed_deps
        .into_iter()
        .filter(|(c, _)| !attributed_deps.contains(c))
        .collect();
    if !unattributed_deps.is_empty() && !steps.iter().any(|s| s.changed) {
        if let Some(target_step) = steps
            .iter_mut()
            .find(|s| s.outcome != "UP-TO-DATE" && s.outcome != "FROM-CACHE")
        {
            for (coord, kind) in unattributed_deps {
                target_step
                    .change_reasons
                    .push(format!("dependency {kind}: {coord}"));
            }
            target_step.changed = true;
        }
    }

    let first_changed_task = if let Some(first) = steps.iter_mut().find(|s| s.changed) {
        first.is_first_changed = true;
        Some(first.task_path.clone())
    } else {
        None
    };

    // Parse missing files/classes/symbols and map against outputs, hermeticity, and subprojects.
    let mut parsed_missing = Vec::new();
    for (src, text) in &failure_texts {
        let consumer = src
            .split_whitespace()
            .next()
            .unwrap_or(src.as_str());
        parsed_missing.extend(extract_missing_resources(consumer, text));
    }
    if let Some((_, ref body)) = extra_log {
        let fallback_consumer = failed_tasks
            .first()
            .map(String::as_str)
            .unwrap_or(":build");
        parsed_missing.extend(extract_missing_resources(fallback_consumer, body));
    }

    let subprojects = discover_subproject_dirs(&canonical_dir);
    let mut known_tasks = execution_order.clone();
    if let Some(ref manifest) = task_io {
        for entry in &manifest.tasks {
            if !known_tasks.contains(&entry.task_path) {
                known_tasks.push(entry.task_path.clone());
            }
        }
    }

    let mut seen_hints: BTreeSet<(String, String, Option<String>)> = BTreeSet::new();
    let mut missing_producers = Vec::new();
    for pm in parsed_missing {
        let (producer_task, evidence) = match_producer_for_resource(
            &pm,
            &canonical_dir,
            task_io.as_ref(),
            hermeticity.as_ref(),
            &known_tasks,
            &subprojects,
        );
        let key = (
            pm.consumer_task.clone(),
            pm.resource.clone(),
            producer_task.clone(),
        );
        if !seen_hints.insert(key) {
            continue;
        }
        let (depends_on_fix, groovy_fix) = match &producer_task {
            Some(prod) => (
                Some(format!(
                    "tasks.named(\"{}\") {{ dependsOn(\"{}\") }}",
                    pm.consumer_task, prod
                )),
                Some(format!(
                    "tasks.named('{}') {{ dependsOn '{}' }}",
                    pm.consumer_task, prod
                )),
            ),
            None => (None, None),
        };
        missing_producers.push(MissingProducerHint {
            consumer_task: pm.consumer_task,
            missing_resource: pm.resource,
            missing_kind: pm.kind.to_string(),
            producer_task,
            evidence,
            depends_on_fix,
            groovy_fix,
        });
    }

    let has_failures = !failed_tasks.is_empty()
        || !signatures.is_empty()
        || !missing_producers.is_empty()
        || failure_report
            .as_ref()
            .and_then(|f| f.status.as_deref())
            .is_some_and(|s| s.eq_ignore_ascii_case("failed"));

    let status = if has_failures {
        "failed".to_string()
    } else {
        "no_failures_found".to_string()
    };

    let summary = build_why_failed_summary(
        &status,
        &failed_tasks,
        first_changed_task.as_deref(),
        &missing_producers,
        &signatures,
    );

    let report = WhyFailedReport {
        project_dir: canonical_dir.to_string_lossy().into_owned(),
        status,
        reports_read,
        failed_tasks,
        first_changed_task,
        upstream_causal_chain: steps,
        missing_producers,
        signatures,
        summary,
    };

    Ok(WhyFailedBytecodeReport {
        report,
        crash_slices,
        concurrency_findings,
        gradle_static_findings,
    })
}

fn build_why_failed_summary(
    status: &str,
    failed_tasks: &[String],
    first_changed_task: Option<&str>,
    missing_producers: &[MissingProducerHint],
    signatures: &[LogSignatureMatch],
) -> String {
    if status == "no_failures_found" {
        return "No build failures detected across Rewind Gradle reports.".to_string();
    }
    let mut parts = Vec::new();
    if !failed_tasks.is_empty() {
        parts.push(format!("Failed tasks: {}", failed_tasks.join(", ")));
    }
    if let Some(first) = first_changed_task {
        parts.push(format!("First changed upstream task: {first}"));
    }
    if let Some(mp) = missing_producers.iter().find(|m| m.depends_on_fix.is_some()) {
        if let Some(ref fix) = mp.depends_on_fix {
            parts.push(format!("Missing dependency fix: {fix}"));
        }
    }
    if !signatures.is_empty() {
        let sig_ids: Vec<&str> = signatures.iter().map(|s| s.id.as_str()).collect();
        parts.push(format!("Classified signatures: {}", sig_ids.join(", ")));
    }
    if parts.is_empty() {
        "Build failed; inspect reports for details.".to_string()
    } else {
        parts.join(". ")
    }
}

/// Helper used for debugging/diagnostics if task graph predecessors are needed externally.
#[allow(dead_code)]
fn _bfs_reachable(adj: &BTreeMap<String, Vec<String>>, start: &str) -> BTreeSet<String> {
    let mut visited = BTreeSet::new();
    let mut queue = VecDeque::new();
    queue.push_back(start.to_string());
    while let Some(cur) = queue.pop_front() {
        if let Some(nexts) = adj.get(&cur) {
            for n in nexts {
                if visited.insert(n.clone()) {
                    queue.push_back(n.clone());
                }
            }
        }
    }
    visited
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::tempdir;

    #[test]
    fn traces_upstream_causal_chain_and_highlights_first_changed_task() {
        let dir = tempdir().unwrap();
        let proj = dir.path();
        let report_dir = proj.join("build/reports/rewind");
        fs::create_dir_all(&report_dir).unwrap();

        fs::write(
            report_dir.join("failure-report.json"),
            serde_json::to_string_pretty(&json!({
                "status": "failed",
                "executedTasks": [":core:generateCode", ":core:compileJava", ":app:compileJava", ":app:test"],
                "failedTasks": [
                    {
                        "taskPath": ":app:test",
                        "failureType": "java.lang.AssertionError",
                        "message": "java.lang.AssertionError: schema mismatch"
                    }
                ],
                "failedTests": []
            }))
            .unwrap(),
        )
        .unwrap();

        fs::write(
            report_dir.join("cache-fingerprints.prev.json"),
            serde_json::to_string_pretty(&json!({
                "schemaVersion": "rewind-cache-fingerprints/v1",
                "dependencyHashes": {
                    "com.example:proto:1.0": "sha256:111"
                },
                "tasks": [
                    {
                        "taskPath": ":core:generateCode",
                        "hasActions": true,
                        "outcome": "EXECUTED",
                        "executionReasons": [],
                        "inputFiles": [
                            { "path": "core/src/schema.proto", "size": 100, "mtimeMillis": 1000, "sha256": "aaa" }
                        ],
                        "inputProperties": { "genVersion": "1" }
                    },
                    {
                        "taskPath": ":core:compileJava",
                        "hasActions": true,
                        "outcome": "EXECUTED",
                        "executionReasons": [],
                        "inputFiles": [],
                        "inputProperties": {}
                    },
                    {
                        "taskPath": ":app:compileJava",
                        "hasActions": true,
                        "outcome": "EXECUTED",
                        "executionReasons": [],
                        "inputFiles": [],
                        "inputProperties": {}
                    },
                    {
                        "taskPath": ":app:test",
                        "hasActions": true,
                        "outcome": "EXECUTED",
                        "executionReasons": [],
                        "inputFiles": [],
                        "inputProperties": {}
                    }
                ]
            }))
            .unwrap(),
        )
        .unwrap();

        fs::write(
            report_dir.join("cache-fingerprints.json"),
            serde_json::to_string_pretty(&json!({
                "schemaVersion": "rewind-cache-fingerprints/v1",
                "dependencyHashes": {
                    "com.example:proto:1.0": "sha256:222"
                },
                "tasks": [
                    {
                        "taskPath": ":core:generateCode",
                        "hasActions": true,
                        "outcome": "EXECUTED",
                        "executionReasons": ["Input property 'genVersion' has changed."],
                        "inputFiles": [
                            { "path": "core/src/schema.proto", "size": 120, "mtimeMillis": 2000, "sha256": "bbb" }
                        ],
                        "inputProperties": { "genVersion": "2" }
                    },
                    {
                        "taskPath": ":core:compileJava",
                        "hasActions": true,
                        "outcome": "EXECUTED",
                        "executionReasons": ["Input files changed"],
                        "inputFiles": [],
                        "inputProperties": {}
                    },
                    {
                        "taskPath": ":app:compileJava",
                        "hasActions": true,
                        "outcome": "UP-TO-DATE",
                        "executionReasons": [],
                        "inputFiles": [],
                        "inputProperties": {}
                    },
                    {
                        "taskPath": ":app:test",
                        "hasActions": true,
                        "outcome": "FAILED",
                        "executionReasons": [],
                        "inputFiles": [],
                        "inputProperties": {}
                    }
                ]
            }))
            .unwrap(),
        )
        .unwrap();

        fs::write(
            report_dir.join("cache-explain.json"),
            serde_json::to_string_pretty(&json!({
                "schemaVersion": "rewind-cache-explain/v1",
                "changedDependencies": [
                    { "coordinate": "com.example:proto:1.0", "changeKind": "changed" }
                ],
                "cacheMisses": [
                    {
                        "taskPath": ":core:generateCode",
                        "outcome": "EXECUTED",
                        "missKind": "input_changed",
                        "executionReasons": ["Input property 'genVersion' has changed."],
                        "changedInputFiles": [{ "path": "core/src/schema.proto", "changeKind": "content_changed" }],
                        "changedInputProperties": [{ "key": "genVersion", "changeKind": "changed" }]
                    }
                ]
            }))
            .unwrap(),
        )
        .unwrap();

        let report = analyze_why_failed(proj, None).unwrap();
        assert_eq!(report.status, "failed");
        assert_eq!(
            report.first_changed_task.as_deref(),
            Some(":core:generateCode")
        );
        assert_eq!(report.upstream_causal_chain.len(), 4);
        assert!(report.upstream_causal_chain[0].is_first_changed);
        assert!(report.upstream_causal_chain[0].changed);
        assert!(!report.upstream_causal_chain[1].is_first_changed);
        assert!(report.upstream_causal_chain[3].failed);
        assert_eq!(report.signatures.len(), 1);
        assert_eq!(report.signatures[0].id, "test_or_compile_failure");
        assert_eq!(report.signatures[0].category, SignatureCategory::Code);
    }

    #[test]
    fn synthesizes_depends_on_fixes_for_missing_file_class_and_symbol() {
        let dir = tempdir().unwrap();
        let proj = dir.path();
        let report_dir = proj.join("build/reports/rewind");
        fs::create_dir_all(&report_dir).unwrap();
        fs::create_dir_all(proj.join("sub-c")).unwrap();
        fs::write(proj.join("sub-c/build.gradle.kts"), "// sub-c").unwrap();

        fs::write(
            report_dir.join("failure-report.json"),
            serde_json::to_string_pretty(&json!({
                "status": "failed",
                "executedTasks": [":sub-a:gen", ":sub-b:use", ":sub-c:compileJava", ":app:test"],
                "failedTasks": [
                    {
                        "taskPath": ":sub-b:use",
                        "failureType": "java.nio.file.NoSuchFileException",
                        "message": "java.nio.file.NoSuchFileException: sub-a/build/generated/config.json"
                    },
                    {
                        "taskPath": ":sub-c:compileJava",
                        "failureType": "org.gradle.api.tasks.compile.CompilationFailedException",
                        "message": "error: cannot find symbol\n  symbol:   class GeneratedModel\n  location: class Main"
                    }
                ],
                "failedTests": [
                    {
                        "className": "com.example.AppTest",
                        "methodName": "loadsPlugin",
                        "taskPath": ":app:test",
                        "failureType": "java.lang.ClassNotFoundException",
                        "message": "java.lang.ClassNotFoundException: com.example.gen.PluginImpl"
                    }
                ]
            }))
            .unwrap(),
        )
        .unwrap();

        fs::write(
            report_dir.join("task-io-manifest.json"),
            serde_json::to_string_pretty(&json!({
                "tasks": [
                    {
                        "taskPath": ":sub-a:gen",
                        "inputFiles": {},
                        "outputFiles": {
                            "sub-a/build/generated/config.json": "sha256:abc"
                        }
                    },
                    {
                        "taskPath": ":model:generateSources",
                        "inputFiles": {},
                        "outputFiles": {
                            "model/build/generated/GeneratedModel.java": "sha256:def"
                        }
                    }
                ]
            }))
            .unwrap(),
        )
        .unwrap();

        fs::write(
            report_dir.join("hermeticity-report.json"),
            serde_json::to_string_pretty(&json!({
                "taskOverlaps": [],
                "undeclaredOutputs": [
                    {
                        "taskPath": ":plugin:compileJava",
                        "writerTaskPath": ":plugin:compileJava",
                        "filePath": "plugin/build/classes/java/main/com/example/gen/PluginImpl.class",
                        "detail": "undeclared class output"
                    }
                ],
                "cacheAudit": {
                    "notUpToDateOnRerun": []
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let report = analyze_why_failed(proj, None).unwrap();
        assert_eq!(report.status, "failed");
        assert_eq!(report.missing_producers.len(), 3);

        let file_hint = report
            .missing_producers
            .iter()
            .find(|h| h.consumer_task == ":sub-b:use")
            .unwrap();
        assert_eq!(file_hint.missing_kind, "file");
        assert_eq!(file_hint.producer_task.as_deref(), Some(":sub-a:gen"));
        assert_eq!(
            file_hint.depends_on_fix.as_deref(),
            Some("tasks.named(\":sub-b:use\") { dependsOn(\":sub-a:gen\") }")
        );

        let symbol_hint = report
            .missing_producers
            .iter()
            .find(|h| h.consumer_task == ":sub-c:compileJava")
            .unwrap();
        assert_eq!(symbol_hint.missing_kind, "symbol");
        assert_eq!(symbol_hint.missing_resource, "GeneratedModel");
        assert_eq!(
            symbol_hint.producer_task.as_deref(),
            Some(":model:generateSources")
        );
        assert_eq!(
            symbol_hint.depends_on_fix.as_deref(),
            Some("tasks.named(\":sub-c:compileJava\") { dependsOn(\":model:generateSources\") }")
        );

        let class_hint = report
            .missing_producers
            .iter()
            .find(|h| h.consumer_task == ":app:test")
            .unwrap();
        assert_eq!(class_hint.missing_kind, "class");
        assert_eq!(
            class_hint.producer_task.as_deref(),
            Some(":plugin:compileJava")
        );
        assert_eq!(
            class_hint.depends_on_fix.as_deref(),
            Some("tasks.named(\":app:test\") { dependsOn(\":plugin:compileJava\") }")
        );
    }

    #[test]
    fn resolves_missing_file_via_subproject_directory_and_custom_log() {
        let dir = tempdir().unwrap();
        let proj = dir.path();
        let report_dir = proj.join("build/reports/rewind");
        fs::create_dir_all(&report_dir).unwrap();
        fs::create_dir_all(proj.join("sub-gen")).unwrap();
        fs::write(proj.join("sub-gen/build.gradle"), "// sub-gen").unwrap();

        fs::write(
            report_dir.join("failure-report.json"),
            serde_json::to_string_pretty(&json!({
                "status": "failed",
                "executedTasks": [":sub-gen:generateManifest", ":consumer:packageApp"],
                "failedTasks": [
                    {
                        "taskPath": ":consumer:packageApp",
                        "message": "File 'sub-gen/build/out/manifest.txt' does not exist"
                    }
                ],
                "failedTests": []
            }))
            .unwrap(),
        )
        .unwrap();

        let log_file = proj.join("build-custom.log");
        fs::write(
            &log_file,
            "Timeout waiting to lock file hash cache.\n",
        )
        .unwrap();

        let report = analyze_why_failed(proj, Some(&log_file)).unwrap();
        assert_eq!(report.missing_producers.len(), 1);
        assert_eq!(
            report.missing_producers[0].producer_task.as_deref(),
            Some(":sub-gen:generateManifest")
        );
        assert_eq!(
            report.missing_producers[0].depends_on_fix.as_deref(),
            Some("tasks.named(\":consumer:packageApp\") { dependsOn(\":sub-gen:generateManifest\") }")
        );
        assert_eq!(report.signatures.len(), 1);
        assert_eq!(report.signatures[0].id, "gradle_lock_timeout");
    }

    #[test]
    fn deepest_gradle_cause_beats_wrappers() {
        let cause: RawFailureCause = serde_json::from_value(json!({
            "message":"Execution failed for task ':foo'.",
            "causes":[{"message":"secondary"}, {"message":"A failure occurred while executing worker",
                "causes":[{"message":"Compilation failed; see the compiler error output for details.",
                           "description":"Unresolved reference: Foo"}]}]
        })).unwrap();
        assert_eq!(
            cause.best_message().as_deref(),
            Some("Unresolved reference: Foo")
        );
        let fallback: RawFailureCause = serde_json::from_value(json!({
            "message":"Execution failed for task ':foo'.", "causes":[{"message":"A failure occurred while executing worker"}]
        })).unwrap();
        assert_eq!(fallback.best_message(), fallback.message);
        let dir = tempdir().unwrap();
        let reports = dir.path().join("build/reports/rewind");
        fs::create_dir_all(&reports).unwrap();
        fs::write(
            reports.join("failure-report.json"),
            json!({"failedTasks":[{
                "taskPath":":foo", "message":"Execution failed for task ':foo'.",
                "failures":[{"causes":[{"description":"java.lang.AbstractMethodError: Foo"}]}]
            }]})
            .to_string(),
        )
        .unwrap();
        let report = analyze_why_failed(dir.path(), None).unwrap();
        assert!(report
            .signatures
            .iter()
            .any(|s| s.id == "classpath_abi_linkage"));
    }

    #[test]
    fn task_lookup_errors_are_not_missing_files() {
        let found = extract_missing_resources(":x", "Task ':foo' does not exist\nTask 'foo' not found in root project\nFile 'real.txt' does not exist\nUnresolved reference: Foo\nnot found: type Bar\nunable to resolve class Baz");
        assert_eq!(
            found
                .iter()
                .map(|r| r.resource.as_str())
                .collect::<Vec<_>>(),
            ["real.txt", "Foo", "Bar", "Baz"]
        );
    }

    fn build_synthetic_flaky_task_class() -> Vec<u8> {
        struct CpBuilder {
            entries: Vec<Vec<u8>>,
        }
        impl CpBuilder {
            fn new() -> Self {
                Self {
                    entries: Vec::new(),
                }
            }
            fn push(&mut self, raw: Vec<u8>) -> u16 {
                self.entries.push(raw);
                self.entries.len() as u16
            }
            fn utf8(&mut self, s: &str) -> u16 {
                let mut buf = Vec::with_capacity(3 + s.len());
                buf.push(1);
                buf.extend_from_slice(&(s.len() as u16).to_be_bytes());
                buf.extend_from_slice(s.as_bytes());
                self.push(buf)
            }
            fn class(&mut self, name: &str) -> u16 {
                let n = self.utf8(name);
                let mut buf = Vec::with_capacity(3);
                buf.push(7);
                buf.extend_from_slice(&n.to_be_bytes());
                self.push(buf)
            }
            fn nat(&mut self, name: &str, desc: &str) -> u16 {
                let n = self.utf8(name);
                let d = self.utf8(desc);
                let mut buf = Vec::with_capacity(5);
                buf.push(12);
                buf.extend_from_slice(&n.to_be_bytes());
                buf.extend_from_slice(&d.to_be_bytes());
                self.push(buf)
            }
            fn fieldref(&mut self, owner: &str, name: &str, desc: &str) -> u16 {
                let c = self.class(owner);
                let nt = self.nat(name, desc);
                let mut buf = Vec::with_capacity(5);
                buf.push(9);
                buf.extend_from_slice(&c.to_be_bytes());
                buf.extend_from_slice(&nt.to_be_bytes());
                self.push(buf)
            }
            fn methodref(&mut self, owner: &str, name: &str, desc: &str) -> u16 {
                let c = self.class(owner);
                let nt = self.nat(name, desc);
                let mut buf = Vec::with_capacity(5);
                buf.push(10);
                buf.extend_from_slice(&c.to_be_bytes());
                buf.extend_from_slice(&nt.to_be_bytes());
                self.push(buf)
            }
        }

        let mut cp = CpBuilder::new();
        let this_cls = cp.class("com/example/FlakyTask");
        let super_cls = cp.class("org/gradle/api/DefaultTask");
        let field_name = cp.utf8("counter");
        let field_desc = cp.utf8("Ljava/lang/String;");
        let vol_field_name = cp.utf8("hits");
        let vol_field_desc = cp.utf8("I");
        let counter_ref = cp.fieldref("com/example/FlakyTask", "counter", "Ljava/lang/String;");
        let hits_ref = cp.fieldref("com/example/FlakyTask", "hits", "I");
        let getenv_ref = cp.methodref("java/lang/System", "getenv", "()Ljava/util/Map;");
        let sleep_ref = cp.methodref("java/lang/Thread", "sleep", "(J)V");
        let str_len_ref = cp.methodref("java/lang/String", "length", "()I");
        let run_name = cp.utf8("run");
        let run_desc = cp.utf8("()V");
        let bump_name = cp.utf8("bump");
        let bump_desc = cp.utf8("()V");
        let code_attr_name = cp.utf8("Code");
        let lnt_attr_name = cp.utf8("LineNumberTable");
        let rva_attr_name = cp.utf8("RuntimeVisibleAnnotations");
        let task_action_desc = cp.utf8("Lorg/gradle/api/tasks/TaskAction;");
        let source_file_attr_name = cp.utf8("SourceFile");
        let source_file_val = cp.utf8("FlakyTask.java");

        let mut code = Vec::new();
        // bci 0: aload_0; aconst_null; putfield counter
        code.push(0x2a);
        code.push(0x01);
        code.push(0xb5);
        code.extend_from_slice(&counter_ref.to_be_bytes());
        // bci 5: invokestatic System.getenv()Map; pop
        code.push(0xb8);
        code.extend_from_slice(&getenv_ref.to_be_bytes());
        code.push(0x57);
        // bci 9: lconst_1; invokestatic Thread.sleep(J)V
        code.push(0x0a);
        code.push(0xb8);
        code.extend_from_slice(&sleep_ref.to_be_bytes());
        // bci 13: aload_0; getfield counter; invokevirtual String.length()I; pop
        code.push(0x2a);
        code.push(0xb4);
        code.extend_from_slice(&counter_ref.to_be_bytes());
        code.push(0xb6);
        code.extend_from_slice(&str_len_ref.to_be_bytes());
        code.push(0x57);
        // bci 21: return
        code.push(0xb1);

        // LineNumberTable
        let lnt_entries: &[(u16, u16)] = &[(0, 12), (5, 13), (9, 14), (13, 16), (21, 17)];
        let mut lnt = Vec::new();
        lnt.extend_from_slice(&lnt_attr_name.to_be_bytes());
        lnt.extend_from_slice(&((2 + 4 * lnt_entries.len()) as u32).to_be_bytes());
        lnt.extend_from_slice(&(lnt_entries.len() as u16).to_be_bytes());
        for &(pc, line) in lnt_entries {
            lnt.extend_from_slice(&pc.to_be_bytes());
            lnt.extend_from_slice(&line.to_be_bytes());
        }

        let mut code_attr = Vec::new();
        code_attr.extend_from_slice(&code_attr_name.to_be_bytes());
        let code_attr_len = 2 + 2 + 4 + code.len() + 2 + 2 + lnt.len();
        code_attr.extend_from_slice(&(code_attr_len as u32).to_be_bytes());
        code_attr.extend_from_slice(&4u16.to_be_bytes()); // max_stack
        code_attr.extend_from_slice(&1u16.to_be_bytes()); // max_locals
        code_attr.extend_from_slice(&(code.len() as u32).to_be_bytes());
        code_attr.extend_from_slice(&code);
        code_attr.extend_from_slice(&0u16.to_be_bytes()); // exception_table_length
        code_attr.extend_from_slice(&1u16.to_be_bytes()); // attributes_count
        code_attr.extend_from_slice(&lnt);

        // bump()V: unsynchronized non-atomic RMW on volatile int hits (`hits++`)
        let mut bump_code = Vec::new();
        bump_code.push(0x2a); // aload_0
        bump_code.push(0x59); // dup
        bump_code.push(0xb4); // getfield hits
        bump_code.extend_from_slice(&hits_ref.to_be_bytes());
        bump_code.push(0x04); // iconst_1
        bump_code.push(0x60); // iadd
        bump_code.push(0xb5); // putfield hits
        bump_code.extend_from_slice(&hits_ref.to_be_bytes());
        bump_code.push(0xb1); // return
        let mut bump_lnt = Vec::new();
        bump_lnt.extend_from_slice(&lnt_attr_name.to_be_bytes());
        bump_lnt.extend_from_slice(&6u32.to_be_bytes());
        bump_lnt.extend_from_slice(&1u16.to_be_bytes());
        bump_lnt.extend_from_slice(&0u16.to_be_bytes());
        bump_lnt.extend_from_slice(&20u16.to_be_bytes());
        let mut bump_code_attr = Vec::new();
        bump_code_attr.extend_from_slice(&code_attr_name.to_be_bytes());
        let bump_code_attr_len = 2 + 2 + 4 + bump_code.len() + 2 + 2 + bump_lnt.len();
        bump_code_attr.extend_from_slice(&(bump_code_attr_len as u32).to_be_bytes());
        bump_code_attr.extend_from_slice(&3u16.to_be_bytes());
        bump_code_attr.extend_from_slice(&1u16.to_be_bytes());
        bump_code_attr.extend_from_slice(&(bump_code.len() as u32).to_be_bytes());
        bump_code_attr.extend_from_slice(&bump_code);
        bump_code_attr.extend_from_slice(&0u16.to_be_bytes());
        bump_code_attr.extend_from_slice(&1u16.to_be_bytes());
        bump_code_attr.extend_from_slice(&bump_lnt);

        // RuntimeVisibleAnnotations: @TaskAction
        let mut rva_attr = Vec::new();
        rva_attr.extend_from_slice(&rva_attr_name.to_be_bytes());
        rva_attr.extend_from_slice(&6u32.to_be_bytes());
        rva_attr.extend_from_slice(&1u16.to_be_bytes()); // num_annotations
        rva_attr.extend_from_slice(&task_action_desc.to_be_bytes());
        rva_attr.extend_from_slice(&0u16.to_be_bytes()); // num_element_value_pairs

        let mut out = Vec::new();
        out.extend_from_slice(&0xCAFE_BABEu32.to_be_bytes());
        out.extend_from_slice(&0u16.to_be_bytes()); // minor
        out.extend_from_slice(&52u16.to_be_bytes()); // major (Java 8)
        out.extend_from_slice(&((cp.entries.len() + 1) as u16).to_be_bytes());
        for entry in cp.entries {
            out.extend_from_slice(&entry);
        }
        out.extend_from_slice(&0x0021u16.to_be_bytes()); // ACC_PUBLIC | ACC_SUPER
        out.extend_from_slice(&this_cls.to_be_bytes());
        out.extend_from_slice(&super_cls.to_be_bytes());
        out.extend_from_slice(&0u16.to_be_bytes()); // interfaces_count

        // fields_count = 2 (counter:Ljava/lang/String;, volatile hits:I)
        out.extend_from_slice(&2u16.to_be_bytes());
        out.extend_from_slice(&0x0001u16.to_be_bytes()); // ACC_PUBLIC
        out.extend_from_slice(&field_name.to_be_bytes());
        out.extend_from_slice(&field_desc.to_be_bytes());
        out.extend_from_slice(&0u16.to_be_bytes()); // attributes_count
        out.extend_from_slice(&0x0041u16.to_be_bytes()); // ACC_PUBLIC | ACC_VOLATILE
        out.extend_from_slice(&vol_field_name.to_be_bytes());
        out.extend_from_slice(&vol_field_desc.to_be_bytes());
        out.extend_from_slice(&0u16.to_be_bytes()); // attributes_count

        // methods_count = 2 (@TaskAction run()V, unsynchronized volatile RMW bump()V)
        out.extend_from_slice(&2u16.to_be_bytes());
        out.extend_from_slice(&0x0021u16.to_be_bytes()); // ACC_PUBLIC | ACC_SYNCHRONIZED
        out.extend_from_slice(&run_name.to_be_bytes());
        out.extend_from_slice(&run_desc.to_be_bytes());
        out.extend_from_slice(&2u16.to_be_bytes()); // attributes_count
        out.extend_from_slice(&code_attr);
        out.extend_from_slice(&rva_attr);

        out.extend_from_slice(&0x0001u16.to_be_bytes()); // ACC_PUBLIC
        out.extend_from_slice(&bump_name.to_be_bytes());
        out.extend_from_slice(&bump_desc.to_be_bytes());
        out.extend_from_slice(&1u16.to_be_bytes()); // attributes_count
        out.extend_from_slice(&bump_code_attr);

        // class attributes: SourceFile
        out.extend_from_slice(&1u16.to_be_bytes());
        out.extend_from_slice(&source_file_attr_name.to_be_bytes());
        out.extend_from_slice(&2u32.to_be_bytes());
        out.extend_from_slice(&source_file_val.to_be_bytes());
        out
    }

    #[test]
    fn analyze_why_failed_with_bytecode_integrates_slicing_concurrency_and_gradle_findings() {
        let dir = tempdir().unwrap();
        let proj = dir.path();
        let report_dir = proj.join("build/reports/rewind");
        let classes_dir = proj.join("build/classes/java/main/com/example");
        fs::create_dir_all(&report_dir).unwrap();
        fs::create_dir_all(&classes_dir).unwrap();

        fs::write(
            classes_dir.join("FlakyTask.class"),
            build_synthetic_flaky_task_class(),
        )
        .unwrap();

        fs::write(
            report_dir.join("failure-report.json"),
            serde_json::to_string_pretty(&json!({
                "status": "failed",
                "executedTasks": [":flakyTask"],
                "failedTasks": [
                    {
                        "taskPath": ":flakyTask",
                        "failureType": "java.lang.NullPointerException",
                        "message": "java.lang.NullPointerException: Cannot invoke \"String.length()\" because \"this.counter\" is null",
                        "stackTrace": "java.lang.NullPointerException: Cannot invoke \"String.length()\" because \"this.counter\" is null\n\tat com.example.FlakyTask.run(FlakyTask.java:16)"
                    }
                ],
                "failedTests": []
            }))
            .unwrap(),
        )
        .unwrap();

        let full = analyze_why_failed_with_bytecode(proj, None, &[]).unwrap();
        assert_eq!(full.report.status, "failed");
        assert!(
            !full.crash_slices.is_empty(),
            "expected crash_slices from stack trace"
        );
        assert!(
            !full.concurrency_findings.is_empty(),
            "expected concurrency findings from non-atomic volatile RMW"
        );
        assert!(
            !full.gradle_static_findings.is_empty(),
            "expected Gradle static findings from DefaultTask @TaskAction"
        );
        assert!(
            full.report
                .signatures
                .iter()
                .any(|s| s.id == "bytecode_crash_slice"),
            "expected bytecode_crash_slice signature: {:?}",
            full.report.signatures
        );
        assert!(
            full.report
                .signatures
                .iter()
                .any(|s| s.id.starts_with("static_bytecode_")),
            "expected static_bytecode_* signature: {:?}",
            full.report.signatures
        );
        assert!(
            full.report
                .signatures
                .iter()
                .any(|s| s.id.starts_with("gradle_static_")),
            "expected gradle_static_* signature: {:?}",
            full.report.signatures
        );

        // analyze_why_failed delegates cleanly and preserves identical WhyFailedReport.
        let plain = analyze_why_failed(proj, None).unwrap();
        assert_eq!(plain, full.report);
    }

    #[test]
    fn analyze_why_failed_with_bytecode_emits_zero_extra_findings_without_classes() {
        let dir = tempdir().unwrap();
        let proj = dir.path();
        let report_dir = proj.join("build/reports/rewind");
        fs::create_dir_all(&report_dir).unwrap();
        fs::write(
            report_dir.join("failure-report.json"),
            serde_json::to_string_pretty(&json!({
                "status": "failed",
                "executedTasks": [":app:test"],
                "failedTasks": [
                    {
                        "taskPath": ":app:test",
                        "message": "java.lang.AssertionError: expected 1"
                    }
                ],
                "failedTests": []
            }))
            .unwrap(),
        )
        .unwrap();

        let full = analyze_why_failed_with_bytecode(proj, None, &[]).unwrap();
        assert!(full.crash_slices.is_empty());
        assert!(full.concurrency_findings.is_empty());
        assert!(full.gradle_static_findings.is_empty());
        assert!(full
            .report
            .signatures
            .iter()
            .all(|s| s.id != "bytecode_crash_slice"
                && !s.id.starts_with("static_bytecode_")
                && !s.id.starts_with("gradle_static_")));
    }
}
