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
    /// Kotlin DSL fix wiring the producer's outputs into the consumer's inputs
    /// (`inputs.files(...)` also orders the tasks); the field name is kept for compatibility.
    pub depends_on_fix: Option<String>,
    pub groovy_fix: Option<String>,
    /// Every task whose recorded output matches the missing resource. More than one means
    /// `ambiguous`: no producer is picked and no fix is synthesized.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub producer_candidates: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ambiguous: bool,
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

/// Root cause of one failure.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FailureCause {
    /// Failed task; `None` for a configuration-time failure.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_path: Option<String>,
    /// Deepest concrete cause (wrapper messages skipped).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root_cause: Option<String>,
    /// See `GradleLogFailure::kind`.
    pub kind: String,
    /// Gradle's `* Where:` location (from `--log`).
    #[serde(rename = "where", skip_serializing_if = "Option::is_none")]
    pub where_location: Option<crate::gradle::failure::GradleWhere>,
    /// First compiler errors from the log, for compilation failures.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub compiler_errors: Vec<crate::gradle::failure::CompilerError>,
}

/// Extended provenance report combining [`WhyFailedReport`] with static JVM bytecode
/// crash slicing, concurrency detectors, and Gradle task bytecode analysis.
///
/// `concurrency_findings` and `gradle_static_findings` are ambient bytecode lint: they are
/// only computed with [`WhyFailedOptions::bytecode_lint`] and are never failure evidence (they
/// do not enter `report.signatures`, `report.status` or `report.summary`). `crash_slices` are
/// joined to an actual failed stack trace and only computed when the build failed.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WhyFailedBytecodeReport {
    pub report: WhyFailedReport,
    /// Concrete root cause per failed task (and per configuration-time failure, with no task),
    /// from failure-report.json, Gradle's console failure block and worker exits. Kept outside
    /// [`WhyFailedReport`] so callers building that struct literally stay compatible; the
    /// summary already names each cause.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failure_causes: Vec<FailureCause>,
    pub crash_slices: Vec<crate::classfile::slicer::SliceResult>,
    pub concurrency_findings: Vec<crate::classfile::detectors::ConcurrencyFinding>,
    pub gradle_static_findings: Vec<crate::classfile::gradle_static::GradleStaticFinding>,
    /// Whether the opt-in static bytecode lint ran.
    #[serde(default)]
    pub bytecode_lint_ran: bool,
    /// Errors raised while scanning or analysing bytecode (never silently dropped).
    #[serde(default)]
    pub bytecode_errors: Vec<String>,
}

/// Options for [`analyze_why_failed_with_options`].
#[derive(Clone, Debug, Default)]
pub struct WhyFailedOptions {
    /// Run the static bytecode lint (concurrency detectors and Gradle static checks) over the
    /// project's compiled classes. Findings are reported separately and are not linked to the
    /// failure. Off by default: it is unrelated to why a build failed and can be slow.
    pub bytecode_lint: bool,
    /// Extra classpath roots for crash slicing and the bytecode lint.
    pub extra_classpath: Vec<PathBuf>,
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

impl crate::gradle::failure::CauseNode for RawFailureCause {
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

impl RawFailureCause {
    /// Deepest concrete cause (shared with `rewind diagnose`), else the wrapper message.
    fn best_message(&self) -> Option<String> {
        crate::gradle::failure::deepest_concrete(self)
            .map(|(_, msg)| msg.to_owned())
            .or_else(|| non_empty(self.message.as_deref()))
            .or_else(|| non_empty(self.description.as_deref()))
            .or_else(|| self.causes.iter().find_map(Self::best_message))
    }

    /// Full (multi-line) message and description of this node and every cause below it.
    fn collect_full_texts(&self, task: &str, out: &mut Vec<(String, String)>) {
        for t in [self.message.as_deref(), self.description.as_deref()]
            .into_iter()
            .flatten()
        {
            if !t.trim().is_empty() && !out.iter().any(|(s, o)| s == task && o == t) {
                out.push((task.to_string(), t.to_string()));
            }
        }
        for c in &self.causes {
            c.collect_full_texts(task, out);
        }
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

/// One `taskOverlaps` entry. Layer 0 (`dev.rewind.diagnose`) writes `kind`, `producerTask`,
/// `consumerTask` and `overlappingPaths`; older writers used `taskA`/`taskB`/`overlappingPath`.
#[derive(Debug, Deserialize)]
struct RawTaskOverlap {
    #[serde(default, alias = "taskA", alias = "task_a", alias = "producerTask")]
    task_a: String,
    #[serde(default, alias = "taskB", alias = "task_b", alias = "consumerTask")]
    task_b: String,
    #[serde(default)]
    kind: String,
    #[serde(default, alias = "overlappingPaths")]
    overlapping_paths: Vec<String>,
    #[serde(default, alias = "pathA", alias = "path_a")]
    path_a: String,
    #[serde(default, alias = "pathB", alias = "path_b")]
    path_b: String,
    #[serde(default, alias = "overlappingPath", alias = "overlapping_path")]
    overlapping_path: String,
    #[serde(default, alias = "message")]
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

/// POSIX single-quote `s` for a printed command unless it is a plain token.
pub fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./:=@%+,".contains(c))
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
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
    // macOS: the canonical `/private/var/...` project dir is `/var/...` in most messages.
    let proj_alias = proj_forward.strip_prefix("/private").filter(|a| a.starts_with('/'));
    let under = |p: &str| {
        !p.is_empty() && (forward == p || forward.starts_with(&format!("{p}/")))
    };
    let stripped = if under(&proj_forward) {
        forward[proj_forward.len()..].trim_start_matches('/')
    } else if let Some(alias) = proj_alias.filter(|a| under(a)) {
        forward[alias.len()..].trim_start_matches('/')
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
    capsule_executed_tasks: &[String],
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
    } else if !capsule_executed_tasks.is_empty() {
        for entry in capsule_executed_tasks {
            let p = entry.trim();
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

/// OS wordings that follow a missing path in `java.io` messages.
const MISSING_PATH_REASONS: &[&str] = &[
    " (No such file or directory)",
    " (The system cannot find the file specified)",
    " (The system cannot find the path specified)",
];

/// The path in `<message>: <path>` / `<message> <path>` right before a missing-path reason.
fn missing_path_before_reason(prefix: &str) -> &str {
    let prefix = prefix.trim().trim_start_matches("> ").trim();
    let tail = prefix.rsplit(": ").next().unwrap_or(prefix).trim();
    let is_abs = |s: &str| {
        s.starts_with('/')
            || s.starts_with('\\')
            || (s.len() > 2 && s.as_bytes()[1] == b':' && s.as_bytes()[0].is_ascii_alphabetic())
    };
    let path = if is_abs(tail) || !tail.contains(' ') {
        tail
    } else if let Some(i) = tail.find(" /").or_else(|| tail.find(" \\")) {
        &tail[i + 1..]
    } else {
        tail.rsplit(' ').next().unwrap_or(tail)
    };
    path.trim_matches(|c: char| c == '\'' || c == '"' || c == '`')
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
        } else if let Some(idx) = MISSING_PATH_REASONS.iter().find_map(|m| line.find(m)) {
            // `Cannot read build info: /w/build/x.properties (No such file or directory)` and the
            // Windows `(The system cannot find the file specified)` wording, in any message.
            let path = missing_path_before_reason(&line[..idx]);
            if !path.is_empty() {
                found.push(ParsedMissingResource {
                    consumer_task: active_consumer.clone(),
                    resource: path.to_string(),
                    kind: "file",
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
) -> ProducerMatch {
    let norm_res = normalize_path_str(&parsed.resource, project_dir);
    // (task, quality: 0 = exact path / inside an output directory, 1 = relative-path suffix, evidence)
    let mut hits: Vec<(String, u8, String)> = Vec::new();
    let quality = |out_norm: &str| -> Option<u8> {
        if parsed.kind == "file" {
            file_match_quality(out_norm, &norm_res)
        } else {
            class_or_symbol_matches_output(&parsed.resource, parsed.kind, out_norm).then_some(0)
        }
    };

    // 1. task-io-manifest.json outputs.
    if let Some(manifest) = task_io {
        for entry in &manifest.tasks {
            if entry.task_path == parsed.consumer_task {
                continue;
            }
            for raw_out in entry.output_files.paths() {
                let out_norm = normalize_path_str(&raw_out, project_dir);
                if let Some(q) = quality(&out_norm) {
                    hits.push((
                        entry.task_path.clone(),
                        q,
                        format!("task-io-manifest.json output '{out_norm}'"),
                    ));
                }
            }
        }
    }

    // 2. hermeticity-report.json undeclaredOutputs & taskOverlaps.
    if let Some(herm) = hermeticity {
        for u in &herm.undeclared_outputs {
            let file_norm = normalize_path_str(&u.file_path, project_dir);
            let Some(q) = quality(&file_norm) else {
                continue;
            };
            let candidate = u
                .writer_task_path
                .as_deref()
                .filter(|p| !p.is_empty() && *p != parsed.consumer_task)
                .unwrap_or(u.task_path.as_str());
            if candidate != parsed.consumer_task {
                hits.push((
                    candidate.to_string(),
                    q,
                    format!("hermeticity-report.json undeclaredOutput '{file_norm}'"),
                ));
            }
        }

        for ov in &herm.task_overlaps {
            let mut paths: Vec<&str> = ov.overlapping_paths.iter().map(String::as_str).collect();
            paths.extend([ov.overlapping_path.as_str(), ov.path_a.as_str(), ov.path_b.as_str()]);
            let best = paths
                .iter()
                .filter(|p| !p.trim().is_empty())
                .filter_map(|p| {
                    let n = normalize_path_str(p, project_dir);
                    quality(&n).map(|q| (q, n))
                })
                .min_by_key(|(q, _)| *q);
            let Some((q, ov_norm)) = best else {
                continue;
            };
            // `producerTask` writes the path; for older entries take the task that is not the consumer.
            let producer = if ov.task_a == parsed.consumer_task {
                ov.task_b.clone()
            } else {
                ov.task_a.clone()
            };
            if !producer.is_empty() && producer != parsed.consumer_task {
                hits.push((
                    producer,
                    q,
                    format!(
                        "hermeticity-report.json taskOverlap{} on '{ov_norm}'",
                        if ov.kind.is_empty() { String::new() } else { format!(" ({})", ov.kind) }
                    ),
                ));
            }
        }
    }

    if let Some(best_q) = hits.iter().map(|(_, q, _)| *q).min() {
        let mut candidates: Vec<String> = Vec::new();
        let mut evidence: Vec<String> = Vec::new();
        for (task, q, ev) in &hits {
            if *q == best_q && !candidates.contains(task) {
                candidates.push(task.clone());
                evidence.push(format!("{task}: {ev}"));
            }
        }
        let how = if best_q == 0 { "Matched" } else { "Matched by relative-path suffix" };
        if candidates.len() == 1 {
            return ProducerMatch {
                producer: candidates.pop(),
                candidates: Vec::new(),
                ambiguous: false,
                evidence: format!("{how} {}", evidence.join("; ")),
            };
        }
        return ProducerMatch {
            producer: None,
            evidence: format!(
                "Ambiguous: {} tasks have a recorded output matching '{}' ({how}: {}); no producer picked",
                candidates.len(),
                parsed.resource,
                evidence.join("; ")
            ),
            candidates,
            ambiguous: true,
        };
    }

    // 3. Subproject directory / prefix match (heuristic: no recorded output matched).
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
        let generators: Vec<&String> = candidates
            .iter()
            .copied()
            .filter(|t| {
                let leaf = t.rsplit(':').next().unwrap_or("");
                leaf.contains("gen") || leaf.contains("Gen")
            })
            .collect();
        // One generator task (or one task at all) in that subproject: a usable guess. Several:
        // list them all instead of picking the first.
        let pool = if generators.is_empty() { &candidates } else { &generators };
        match pool.as_slice() {
            [] => {}
            [only] => {
                return ProducerMatch {
                    producer: Some((*only).clone()),
                    candidates: Vec::new(),
                    ambiguous: false,
                    evidence: format!(
                        "Heuristic: no recorded output matched; '{}' is under subproject directory '{sub}' whose only {}executed task is '{only}'",
                        parsed.resource,
                        if generators.is_empty() { "" } else { "generator " }
                    ),
                };
            }
            many => {
                return ProducerMatch {
                    producer: None,
                    candidates: many.iter().map(|t| (*t).clone()).collect(),
                    ambiguous: true,
                    evidence: format!(
                        "Ambiguous heuristic: no recorded output matched; '{}' is under subproject directory '{sub}' with {} candidate tasks; no producer picked",
                        parsed.resource,
                        many.len()
                    ),
                };
            }
        }
    }

    let sources = format!(
        "task-io-manifest.json: {}; hermeticity-report.json: {}",
        task_io.map_or("absent".to_string(), |m| format!("{} task(s)", m.tasks.len())),
        hermeticity.map_or("absent".to_string(), |h| format!(
            "{} overlap(s), {} undeclared output(s)",
            h.task_overlaps.len(),
            h.undeclared_outputs.len()
        )),
    );
    ProducerMatch {
        producer: None,
        candidates: Vec::new(),
        ambiguous: false,
        evidence: format!(
            "No recorded task output matches '{}' ({sources}). Layer 0 records task outputs only as overlaps with another graph task's declared inputs (-Prewind.auditTaskOverlap=true) and does not record file reads, so a producer that did not run, or a consumer that reads the file without declaring it as an input, leaves no record; search the build scripts for the task that writes it",
            parsed.resource
        ),
    }
}

/// Producer lookup result for one missing resource.
struct ProducerMatch {
    producer: Option<String>,
    candidates: Vec<String>,
    ambiguous: bool,
    evidence: String,
}

/// How a recorded output path matches a missing path, both normalized against the project:
/// 0 = the same path or the missing path lies inside the output directory; 1 = a relative
/// missing path that is a path-suffix of the output (`build/gen/x` vs `a/build/gen/x`).
fn file_match_quality(out_norm: &str, res_norm: &str) -> Option<u8> {
    if out_norm.is_empty() || res_norm.is_empty() {
        return None;
    }
    if out_norm == res_norm || res_norm.starts_with(&format!("{out_norm}/")) {
        return Some(0);
    }
    let res_relative = !res_norm.starts_with('/') && !res_norm.chars().nth(1).is_some_and(|c| c == ':');
    if res_relative && out_norm.ends_with(&format!("/{res_norm}")) {
        return Some(1);
    }
    None
}

/// Kotlin / Groovy reference to a task from the root build script: `tasks.named("x")` for a
/// root-project task, `project(":a").tasks.named("x")` for `:a:x`.
fn task_provider_ref(task_path: &str, groovy: bool) -> String {
    let q = if groovy { '\'' } else { '"' };
    let trimmed = task_path.trim_start_matches(':');
    match trimmed.rsplit_once(':') {
        Some((proj, name)) => format!("project({q}:{proj}{q}).tasks.named({q}{name}{q})"),
        None => format!("tasks.named({q}{trimmed}{q})"),
    }
}

/// Wire the producer's outputs into the consumer's inputs: Gradle then orders the tasks and
/// tracks the file for up-to-date checks (a bare `dependsOn` only orders them).
fn input_wiring_fixes(consumer: &str, producer: &str) -> (String, String) {
    (
        format!(
            "{} {{ inputs.files({}) }}",
            task_provider_ref(consumer, false),
            task_provider_ref(producer, false)
        ),
        format!(
            "{} {{ inputs.files({}) }}",
            task_provider_ref(consumer, true),
            task_provider_ref(producer, true)
        ),
    )
}

/// `UnsynchronizedCheckThenAct` -> `unsynchronized_check_then_act` for finding kinds.
pub fn debug_variant_to_snake_case(val: &impl std::fmt::Debug) -> String {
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
    Ok(analyze_why_failed_with_options(project_dir, log_path, &WhyFailedOptions::default())?.report)
}

/// Like [`analyze_why_failed_with_options`] with the static bytecode lint enabled.
pub fn analyze_why_failed_with_bytecode(
    project_dir: &Path,
    log_path: Option<&Path>,
    extra_classpath: &[PathBuf],
) -> Result<WhyFailedBytecodeReport> {
    analyze_why_failed_with_options(
        project_dir,
        log_path,
        &WhyFailedOptions {
            bytecode_lint: true,
            extra_classpath: extra_classpath.to_vec(),
        },
    )
}

/// Perform provenance & causal-chain analysis. When the build failed and a failure text carries
/// JVM stack frames, the trace is sliced against the project's compiled classes. With
/// `options.bytecode_lint` the static detectors also run; their findings are reported in their
/// own vectors and never count as failure evidence.
pub fn analyze_why_failed_with_options(
    project_dir: &Path,
    log_path: Option<&Path>,
    options: &WhyFailedOptions,
) -> Result<WhyFailedBytecodeReport> {
    let extra_classpath = options.extra_classpath.as_slice();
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

    // `rewind diagnose`'s root-cause view (worker deaths from processLedger/crashDiagnostics,
    // Gradle Test Executor pseudo-tests, stale reports): one source of truth for both commands.
    let diagnosed = crate::gradle::run_gradle_diagnose_with_log(
        &crate::gradle::GradleDiagnoseParams {
            project_dir: Some(canonical_dir.to_string_lossy().into_owned()),
            report_path: None,
            max_stack_frames: 15,
        },
        extra_log.as_ref().map(|(p, _)| Path::new(p.as_str())),
    )
    .ok();
    let report_stale = diagnosed.as_ref().is_some_and(|d| d.report_stale);
    let failure_report = failure_report.filter(|_| !report_stale);
    let capsule_report = if failure_report.is_none() && !report_stale {
        crate::gradle::load_latest_capsule_for_project(&canonical_dir)
    } else {
        None
    };

    // Collect failed tasks and failure texts.
    let mut failed_tasks: Vec<String> = Vec::new();
    let mut failed_set: BTreeSet<String> = BTreeSet::new();
    let mut failure_texts: Vec<(String, String)> = Vec::new();
    // All cause-chain messages per task, for missing-resource extraction only (not signatures).
    let mut cause_texts: Vec<(String, String)> = Vec::new();
    let mut failure_causes: Vec<FailureCause> = Vec::new();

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
                    let root = crate::gradle::failure::deepest_concrete(&obj.failure)
                        .map(|(_, m)| m.to_string());
                    let chain =
                        crate::gradle::failure::flatten_chain(std::slice::from_ref(&obj.failure));
                    // Every cause message (not just the best one) may name a missing path, and
                    // multi-line ones carry details on later lines (javac `symbol:`): keep them whole.
                    obj.failure.collect_full_texts(&tp, &mut cause_texts);
                    if !chain.is_empty() && !failure_causes.iter().any(|c: &FailureCause| c.task_path.as_deref() == Some(tp.as_str())) {
                        failure_causes.push(FailureCause {
                            task_path: Some(tp.clone()),
                            kind: crate::gradle::failure::classify_cause_chain(
                                Some(&tp),
                                &chain,
                                root.as_deref(),
                                false,
                            ),
                            root_cause: root,
                            where_location: None,
                            compiler_errors: Vec::new(),
                        });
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
    } else if let Some((ref cap_path, ref cap)) = capsule_report {
        let label = cap_path
            .strip_prefix(&canonical_dir)
            .ok()
            .map(|rel| rel.to_string_lossy().replace('\\', "/"))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "capsule-v1.json".to_string());
        reports_read.push(label);

        let record_capsule_texts =
            |src: &str,
             summary: Option<&str>,
             exception_chain: &[crate::capsule::CapsuleExceptionEntry],
             failure_texts: &mut Vec<(String, String)>,
             cause_texts: &mut Vec<(String, String)>| {
                let (ftype, wrapper, root, chain) =
                    crate::gradle::capsule_exception_chain_messages(summary, exception_chain);
                if let Some(ref ft) = ftype {
                    failure_texts.push((src.to_string(), ft.clone()));
                }
                if let Some(msg) = root.as_ref().or(wrapper.as_ref()) {
                    failure_texts.push((src.to_string(), msg.clone()));
                }
                for c in &chain {
                    cause_texts.push((src.to_string(), c.clone()));
                }
                for entry in exception_chain {
                    if let (Some(ty), Some(m)) = (
                        entry
                            .r#type
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty()),
                        entry
                            .message
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty()),
                    ) {
                        cause_texts.push((src.to_string(), format!("{ty}: {m}")));
                    }
                }
                (root, chain)
            };

        for f in &cap.failures {
            let tp = f.task_path.trim().to_string();
            if tp.is_empty() {
                let (root, chain) = record_capsule_texts(
                    ":build",
                    f.summary.as_deref(),
                    &f.exception_chain,
                    &mut failure_texts,
                    &mut cause_texts,
                );
                if (!chain.is_empty() || root.is_some())
                    && !failure_causes.iter().any(|c| c.task_path.is_none())
                {
                    let kind = crate::gradle::failure::classify_cause_chain(
                        None,
                        &chain,
                        root.as_deref(),
                        false,
                    );
                    failure_causes.push(FailureCause {
                        task_path: None,
                        root_cause: root,
                        kind,
                        where_location: None,
                        compiler_errors: Vec::new(),
                    });
                }
                continue;
            }

            if failed_set.insert(tp.clone()) {
                failed_tasks.push(tp.clone());
            }
            let (root, chain) = record_capsule_texts(
                &tp,
                f.summary.as_deref(),
                &f.exception_chain,
                &mut failure_texts,
                &mut cause_texts,
            );
            let is_test_entry = f
                .class_name
                .as_deref()
                .is_some_and(|c| !c.trim().is_empty())
                && f.method_name
                    .as_deref()
                    .is_some_and(|m| !m.trim().is_empty());
            if !is_test_entry
                && !chain.is_empty()
                && !failure_causes
                    .iter()
                    .any(|c| c.task_path.as_deref() == Some(tp.as_str()))
            {
                let kind = crate::gradle::failure::classify_cause_chain(
                    Some(&tp),
                    &chain,
                    root.as_deref(),
                    false,
                );
                failure_causes.push(FailureCause {
                    task_path: Some(tp),
                    root_cause: root,
                    kind,
                    where_location: None,
                    compiler_errors: Vec::new(),
                });
            }
        }

        for t in cap
            .tasks
            .iter()
            .filter(|t| t.outcome.eq_ignore_ascii_case("FAILED"))
        {
            let tp = t.task_path.trim().to_string();
            if tp.is_empty() {
                continue;
            }
            if failed_set.insert(tp.clone()) {
                failed_tasks.push(tp.clone());
            }
            let (root, chain) = record_capsule_texts(
                &tp,
                t.failure_summary.as_deref(),
                &t.exception_chain,
                &mut failure_texts,
                &mut cause_texts,
            );
            if !chain.is_empty()
                && !failure_causes
                    .iter()
                    .any(|c| c.task_path.as_deref() == Some(tp.as_str()))
            {
                let kind = crate::gradle::failure::classify_cause_chain(
                    Some(&tp),
                    &chain,
                    root.as_deref(),
                    false,
                );
                failure_causes.push(FailureCause {
                    task_path: Some(tp),
                    root_cause: root,
                    kind,
                    where_location: None,
                    compiler_errors: Vec::new(),
                });
            }
        }

        for tr in cap
            .test_runs
            .iter()
            .filter(|tr| tr.outcome.eq_ignore_ascii_case("FAILED"))
        {
            let tp = non_empty(Some(tr.task_path.as_str())).unwrap_or_else(|| ":test".to_string());
            let cls = tr.class_name.as_deref().unwrap_or("");
            let src = format!("{tp} ({cls}#{})", tr.method_name);
            let (ftype, _wrapper, root, chain) = crate::gradle::capsule_exception_chain_messages(
                tr.failure_message.as_deref(),
                &tr.exception_chain,
            );
            if let Some(ft) = ftype {
                failure_texts.push((src, ft));
            }
            if let Some(msg) = non_empty(tr.failure_message.as_deref()).or(root) {
                failure_texts.push((tp.clone(), msg));
            }
            for c in chain {
                cause_texts.push((tp.clone(), c));
            }
            if !tr.failure_stack.is_empty() {
                let st = tr.failure_stack.join("\n");
                if !st.trim().is_empty() {
                    failure_texts.push((tp, st));
                }
            }
        }
    }

    // Gradle's console failure block: `* Where:`, the concrete cause and failures that never
    // reached failure-report.json (configuration-time failures).
    let log_analysis = extra_log
        .as_ref()
        .map(|(_, body)| crate::gradle::failure::parse_gradle_log(body));
    if let Some(ref la) = log_analysis {
        for lf in &la.failures {
            if let Some(ref tp) = lf.task_path {
                if failed_set.insert(tp.clone()) {
                    failed_tasks.push(tp.clone());
                }
                if let Some(ref rc) = lf.root_cause {
                    failure_texts.push((tp.clone(), rc.clone()));
                }
            }
            let existing = failure_causes
                .iter_mut()
                .find(|c| c.task_path.is_some() && c.task_path == lf.task_path);
            match existing {
                Some(c) => {
                    if c.where_location.is_none() {
                        c.where_location = lf.where_location.clone();
                    }
                    if c.root_cause.is_none() {
                        c.root_cause = lf.root_cause.clone();
                    }
                    if matches!(c.kind.as_str(), "task_failure" | "generic") {
                        c.kind = lf.kind.clone();
                    }
                }
                None => failure_causes.push(FailureCause {
                    task_path: lf.task_path.clone(),
                    root_cause: lf.root_cause.clone(),
                    kind: lf.kind.clone(),
                    where_location: lf.where_location.clone(),
                    compiler_errors: Vec::new(),
                }),
            }
        }
        for tp in &la.failed_task_headers {
            if failed_set.insert(tp.clone()) {
                failed_tasks.push(tp.clone());
            }
        }
        for c in &mut failure_causes {
            if c.kind == "compilation" {
                c.compiler_errors = la.compiler_errors.clone();
                if c.root_cause.is_none() {
                    c.root_cause = la.compiler_errors.first().map(|e| e.display());
                }
            }
        }
    }
    // A dead worker is the root cause of its task (diagnose read the ledger / pseudo-test).
    if let Some(ref d) = diagnosed {
        for t in d.failed_tasks.iter().filter(|t| t.worker_exit.is_some()) {
            let kind = t
                .root_cause_kind
                .clone()
                .unwrap_or_else(|| "worker_crash".to_string());
            match failure_causes
                .iter_mut()
                .find(|c| c.task_path.as_deref() == Some(t.task_path.as_str()))
            {
                Some(c) => {
                    c.root_cause = t.root_cause.clone();
                    c.kind = kind;
                }
                None => failure_causes.push(FailureCause {
                    task_path: Some(t.task_path.clone()),
                    root_cause: t.root_cause.clone(),
                    kind,
                    where_location: t.where_location.clone(),
                    compiler_errors: Vec::new(),
                }),
            }
            if failed_set.insert(t.task_path.clone()) {
                failed_tasks.push(t.task_path.clone());
            }
            if let Some(ref rc) = t.root_cause {
                failure_texts.push((t.task_path.clone(), rc.clone()));
            }
        }
    }

    // Classify failure signatures across all messages + build log.
    let mut sig_slices: Vec<(&str, &str)> = failure_texts
        .iter()
        .map(|(s, t)| (s.as_str(), t.as_str()))
        .collect();
    // Keyword signatures only see failure-relevant log text (never passing-test lines).
    let log_sig_text: Option<&str> = match (&extra_log, &log_analysis) {
        (Some((_, body)), Some(la)) => la.signature_text(body),
        _ => None,
    };
    if let (Some((ref src, _)), Some(text)) = (&extra_log, log_sig_text) {
        sig_slices.push((src.as_str(), text));
    }
    let mut signatures = classify_failure_signatures(&sig_slices, &canonical_dir);

    // Failure evidence: a failed task, a failed test, a failure report/capsule that says failed, or a
    // classified failure signature. Static bytecode lint is never failure evidence.
    let log_says_failed = log_analysis.as_ref().is_some_and(|la| la.build_failed);
    let capsule_says_failed = capsule_report.as_ref().is_some_and(|(_, cap)| {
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
    let has_failures = !failed_tasks.is_empty()
        || !failure_causes.is_empty()
        || log_says_failed
        || capsule_says_failed
        || failure_report
            .as_ref()
            .is_some_and(|f| !f.failed_tests.is_empty())
        || !signatures.is_empty()
        || failure_report
            .as_ref()
            .and_then(|f| f.status.as_deref())
            .is_some_and(|s| s.eq_ignore_ascii_case("failed"));

    let mut crash_slices = Vec::new();
    let mut concurrency_findings = Vec::new();
    let mut gradle_static_findings = Vec::new();
    let mut bytecode_errors: Vec<String> = Vec::new();
    // Crash slicing only runs when there is a failed stack trace to join to; the lint only on
    // request. Otherwise compiled classes are not even scanned.
    let wants_crash_slice =
        has_failures && sig_slices.iter().any(|&(_, text)| has_jvm_stack_frames(text));
    let bytecode_roots = if wants_crash_slice || options.bytecode_lint {
        collect_why_failed_bytecode_roots(&canonical_dir, extra_classpath)
    } else {
        Vec::new()
    };

    if !bytecode_roots.is_empty() {
        let loaded = match crate::classfile::zip_scan::scan_classpath(&bytecode_roots) {
            Ok(scan) => scan.classes,
            Err(err) => {
                bytecode_errors.push(format!("bytecode scan failed: {err:#}"));
                Vec::new()
            }
        };
        let mut views = Vec::with_capacity(loaded.len());
        let mut origins = Vec::with_capacity(loaded.len());
        for lc in &loaded {
            match crate::classfile::parser::parse_class(&lc.bytes) {
                Ok(view) => {
                    views.push(view);
                    origins.push(lc.source_origin.clone());
                }
                Err(err) => bytecode_errors.push(format!(
                    "failed to parse class from {}: {err:#}",
                    lc.source_origin
                )),
            }
        }
        if !views.is_empty() {
            let cp_args: Vec<String> = bytecode_roots
                .iter()
                .map(|p| format!("--classpath {}", shell_quote(&p.display().to_string())))
                .collect();
            let cp_args = cp_args.join(" ");

            for &(src, text) in &sig_slices {
                if wants_crash_slice && has_jvm_stack_frames(text) {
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
                                next_commands: vec![if Path::new(src).is_file() {
                                    format!(
                                        "rewind slice-crash {cp_args} --stack-trace-file {} --json",
                                        shell_quote(src)
                                    )
                                } else {
                                    format!(
                                        "rewind slice-crash {cp_args} --stack-trace {} --json",
                                        shell_quote(text.trim())
                                    )
                                }],
                            });
                            crash_slices.push(slice_res);
                        }
                    }
                }
            }

            if options.bytecode_lint {
                match crate::classfile::detectors::run_concurrency_detectors(&views) {
                    Ok(findings) => concurrency_findings = findings,
                    Err(err) => {
                        bytecode_errors.push(format!("concurrency detectors failed: {err:#}"))
                    }
                }
                match crate::classfile::gradle_static::audit_gradle_classes(&views, &origins) {
                    Ok(gradle_rep) => gradle_static_findings = gradle_rep.findings,
                    Err(err) => {
                        bytecode_errors.push(format!("Gradle static bytecode audit failed: {err:#}"))
                    }
                }
            }
        }
    }

    // Build causal chain across executed tasks in topological/execution order.
    let capsule_executed_tasks: Vec<String> = capsule_report
        .as_ref()
        .map(|(_, cap)| {
            let mut tasks: Vec<&crate::capsule::CapsuleTaskRecord> = cap.tasks.iter().collect();
            tasks.sort_by_key(|t| t.order);
            tasks
                .into_iter()
                .map(|t| t.task_path.trim().to_string())
                .filter(|p| !p.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let execution_order = derive_execution_order(
        failure_report.as_ref(),
        &capsule_executed_tasks,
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
                        let paths = if ov.overlapping_paths.is_empty() {
                            ov.overlapping_path.clone()
                        } else {
                            ov.overlapping_paths.join(", ")
                        };
                        format!("task overlap between {} and {} on {paths}", ov.task_a, ov.task_b)
                    } else if !ov.kind.is_empty() {
                        format!("{}: {}", ov.kind, ov.detail)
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
    for (src, text) in failure_texts.iter().chain(cause_texts.iter()) {
        let consumer = src
            .split_whitespace()
            .next()
            .unwrap_or(src.as_str());
        parsed_missing.extend(extract_missing_resources(consumer, text));
    }
    if let Some(body) = log_sig_text.filter(|_| has_failures) {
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

    let mut seen_hints: BTreeSet<(String, String)> = BTreeSet::new();
    let mut missing_producers = Vec::new();
    for pm in parsed_missing {
        let m = match_producer_for_resource(
            &pm,
            &canonical_dir,
            task_io.as_ref(),
            hermeticity.as_ref(),
            &known_tasks,
            &subprojects,
        );
        // The same path reported by several cause messages of one consumer is one hint.
        let key = (pm.consumer_task.clone(), pm.resource.clone());
        if !seen_hints.insert(key) {
            continue;
        }
        let (depends_on_fix, groovy_fix) = match &m.producer {
            Some(prod) => {
                let (kotlin, groovy) = input_wiring_fixes(&pm.consumer_task, prod);
                (Some(kotlin), Some(groovy))
            }
            None => (None, None),
        };
        missing_producers.push(MissingProducerHint {
            consumer_task: pm.consumer_task,
            missing_resource: pm.resource,
            missing_kind: pm.kind.to_string(),
            producer_task: m.producer,
            evidence: m.evidence,
            depends_on_fix,
            groovy_fix,
            producer_candidates: m.candidates,
            ambiguous: m.ambiguous,
        });
    }

    // Missing-producer hints only come from failure texts (or from the log once the build is
    // known to have failed), so they never flip the status on their own.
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
        &failure_causes,
    );
    let report_says_failed = failure_report.as_ref().is_some_and(|f| {
        !f.failed_tasks.is_empty()
            || !f.failed_tests.is_empty()
            || f.status.as_deref().is_some_and(|s| s.eq_ignore_ascii_case("failed"))
    }) || capsule_says_failed;
    let summary = if log_says_failed && !report_says_failed {
        format!(
            "{summary}. Evidence: {}; the console log shows the build failed (the log wins)",
            if report_stale {
                "failure-report.json is stale (written by a previous build; its failed tasks are absent from this log) and was ignored"
            } else if failure_report.is_some() {
                "failure-report.json records no failure"
            } else if capsule_report.is_some() {
                "capsule-v1.json records no failure"
            } else {
                "no failure-report.json (configuration-time failures leave none)"
            }
        )
    } else {
        summary
    };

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
        failure_causes,
        crash_slices,
        concurrency_findings,
        gradle_static_findings,
        bytecode_lint_ran: options.bytecode_lint,
        bytecode_errors,
    })
}

fn build_why_failed_summary(
    status: &str,
    failed_tasks: &[String],
    first_changed_task: Option<&str>,
    missing_producers: &[MissingProducerHint],
    signatures: &[LogSignatureMatch],
    failure_causes: &[FailureCause],
) -> String {
    if status == "no_failures_found" {
        return "No build failures detected across Rewind Gradle reports.".to_string();
    }
    let mut parts = Vec::new();
    if !failed_tasks.is_empty() {
        parts.push(format!("Failed tasks: {}", failed_tasks.join(", ")));
    }
    for c in failure_causes {
        let Some(ref cause) = c.root_cause else {
            continue;
        };
        let at = c
            .where_location
            .as_ref()
            .map(|w| format!(" (at {})", w.display()))
            .unwrap_or_default();
        match c.task_path {
            Some(ref t) => parts.push(format!("Root cause of {t}: {cause}{at}")),
            None => parts.push(format!("Configuration failure: {cause}{at}")),
        }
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

    /// `WhyFailedReport` plus the root causes kept beside it.
    struct Full {
        report: WhyFailedReport,
        failure_causes: Vec<FailureCause>,
    }

    impl std::ops::Deref for Full {
        type Target = WhyFailedReport;
        fn deref(&self) -> &WhyFailedReport {
            &self.report
        }
    }

    fn analyze_full(dir: &Path, log: Option<&Path>) -> Result<Full> {
        let f = analyze_why_failed_with_options(dir, log, &WhyFailedOptions::default())?;
        Ok(Full {
            report: f.report,
            failure_causes: f.failure_causes,
        })
    }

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
            Some("project(\":sub-b\").tasks.named(\"use\") { inputs.files(project(\":sub-a\").tasks.named(\"gen\")) }")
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
            Some("project(\":sub-c\").tasks.named(\"compileJava\") { inputs.files(project(\":model\").tasks.named(\"generateSources\")) }")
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
            Some("project(\":app\").tasks.named(\"test\") { inputs.files(project(\":plugin\").tasks.named(\"compileJava\")) }")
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
            Some("project(\":consumer\").tasks.named(\"packageApp\") { inputs.files(project(\":sub-gen\").tasks.named(\"generateManifest\")) }")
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

    #[test]
    fn missing_path_reasons_are_recognized_in_any_message() {
        let found = extract_missing_resources(
            ":verifyBuildInfo",
            "> Cannot read build info: /w/build/geninfo/build-info.properties (No such file or directory)\nC:\\w\\build\\x.properties (The system cannot find the file specified)\nCould not open /w/a b/c.txt (No such file or directory)",
        );
        let got: Vec<(&str, &str)> = found
            .iter()
            .map(|r| (r.consumer_task.as_str(), r.resource.as_str()))
            .collect();
        assert_eq!(
            got,
            [
                (":verifyBuildInfo", "/w/build/geninfo/build-info.properties"),
                (":verifyBuildInfo", "C:\\w\\build\\x.properties"),
                (":verifyBuildInfo", "/w/a b/c.txt"),
            ]
        );
    }

    fn write_reports(proj: &Path, failure: serde_json::Value, extra: &[(&str, serde_json::Value)]) {
        let report_dir = proj.join("build/reports/rewind");
        fs::create_dir_all(&report_dir).unwrap();
        fs::write(report_dir.join("failure-report.json"), failure.to_string()).unwrap();
        for (name, v) in extra {
            fs::write(report_dir.join(name), v.to_string()).unwrap();
        }
    }

    fn nested_missing_file_report(consumer: &str, path: &str) -> serde_json::Value {
        json!({
            "schemaVersion": "rewind-diagnose/v1",
            "status": "failed",
            "executedTasks": [consumer],
            "failedTasks": [{
                "taskPath": consumer,
                "failures": [{
                    "message": format!("Execution failed for task '{consumer}'."),
                    "causes": [{"message": format!("Cannot read build info: {path} (No such file or directory)"), "causes": []}]
                }]
            }],
            "failedTests": []
        })
    }

    #[test]
    fn missing_file_without_recorded_producer_names_path_and_consumer() {
        let dir = tempdir().unwrap();
        let proj = fs::canonicalize(dir.path()).unwrap();
        let missing = proj.join("build/geninfo/build-info.properties");
        write_reports(
            &proj,
            nested_missing_file_report(":verifyBuildInfo", &missing.to_string_lossy()),
            &[],
        );
        let r = analyze_why_failed(&proj, None).unwrap();
        assert_eq!(r.missing_producers.len(), 1, "{:?}", r.missing_producers);
        let mp = &r.missing_producers[0];
        assert_eq!(mp.consumer_task, ":verifyBuildInfo");
        assert_eq!(mp.missing_resource, missing.to_string_lossy());
        assert_eq!(mp.producer_task, None);
        assert!(!mp.ambiguous);
        assert!(mp.evidence.starts_with("No recorded task output matches"), "{}", mp.evidence);
        assert!(mp.evidence.contains("task-io-manifest.json: absent"));
    }

    #[test]
    fn same_relative_output_in_two_modules_is_ambiguous_and_absolute_paths_match_exactly() {
        let dir = tempdir().unwrap();
        let proj = fs::canonicalize(dir.path()).unwrap();
        let mut b_outputs = serde_json::Map::new();
        b_outputs.insert(
            proj.join("b/build/gen/info.properties").to_string_lossy().into_owned(),
            json!("sha256:2"),
        );
        let manifest = json!({"tasks": [
            {"taskPath": ":a:gen", "inputFiles": {}, "outputFiles": {"a/build/gen/info.properties": "sha256:1"}},
            {"taskPath": ":b:gen", "inputFiles": {}, "outputFiles": b_outputs}
        ]});
        write_reports(
            &proj,
            nested_missing_file_report(":app:use", "build/gen/info.properties"),
            &[("task-io-manifest.json", manifest.clone())],
        );
        let r = analyze_why_failed(&proj, None).unwrap();
        let mp = &r.missing_producers[0];
        assert!(mp.ambiguous, "{mp:?}");
        assert_eq!(mp.producer_task, None);
        assert_eq!(mp.producer_candidates, vec![":a:gen".to_string(), ":b:gen".to_string()]);
        assert_eq!(mp.depends_on_fix, None);
        assert!(mp.evidence.starts_with("Ambiguous: 2 tasks"), "{}", mp.evidence);

        // An absolute path matches the relative manifest entry of exactly one module.
        let abs = proj.join("a/build/gen/info.properties");
        write_reports(
            &proj,
            nested_missing_file_report(":app:use", &abs.to_string_lossy()),
            &[("task-io-manifest.json", manifest)],
        );
        let r = analyze_why_failed(&proj, None).unwrap();
        let mp = &r.missing_producers[0];
        assert!(!mp.ambiguous);
        assert_eq!(mp.producer_task.as_deref(), Some(":a:gen"));
        assert_eq!(
            mp.depends_on_fix.as_deref(),
            Some("project(\":app\").tasks.named(\"use\") { inputs.files(project(\":a\").tasks.named(\"gen\")) }")
        );
        assert_eq!(
            mp.groovy_fix.as_deref(),
            Some("project(':app').tasks.named('use') { inputs.files(project(':a').tasks.named('gen')) }")
        );
    }

    #[test]
    fn layer0_task_overlap_shape_parses_and_names_the_producer() {
        let dir = tempdir().unwrap();
        let proj = fs::canonicalize(dir.path()).unwrap();
        let out = proj.join("build/geninfo/build-info.properties");
        // Shape written by dev.rewind.diagnose (RewindDiagnoseOverlapAnalyzer).
        let herm = json!({
            "taskOverlaps": [{
                "kind": "read_write_unordered_overlap",
                "severity": "error",
                "producerTask": ":genBuildInfo",
                "consumerTask": ":verifyBuildInfo",
                "overlappingPaths": [out.to_string_lossy()],
                "orderedBy": "none",
                "message": "Task :verifyBuildInfo reads output of :genBuildInfo without a declared dependency or mustRunAfter ordering",
                "remediation": "Wire :verifyBuildInfo to consume :genBuildInfo's output provider"
            }],
            "undeclaredOutputs": []
        });
        write_reports(
            &proj,
            nested_missing_file_report(":verifyBuildInfo", &out.to_string_lossy()),
            &[("hermeticity-report.json", herm)],
        );
        let r = analyze_why_failed(&proj, None).unwrap();
        let mp = &r.missing_producers[0];
        assert_eq!(mp.producer_task.as_deref(), Some(":genBuildInfo"));
        assert!(mp.evidence.contains("read_write_unordered_overlap"), "{}", mp.evidence);
        assert_eq!(
            mp.depends_on_fix.as_deref(),
            Some("tasks.named(\"verifyBuildInfo\") { inputs.files(tasks.named(\"genBuildInfo\")) }")
        );
        assert_eq!(
            mp.groovy_fix.as_deref(),
            Some("tasks.named('verifyBuildInfo') { inputs.files(tasks.named('genBuildInfo')) }")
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
        // Static lint is ambient: it is reported in its own vectors, never as a failure signature.
        assert!(
            full.report.signatures.iter().all(|s| {
                !s.id.starts_with("static_bytecode_") && !s.id.starts_with("gradle_static_")
            }),
            "static lint leaked into failure signatures: {:?}",
            full.report.signatures
        );
        assert!(!full.report.summary.contains("static_bytecode_"));
        assert!(full.bytecode_lint_ran);
        let slice_sig = full
            .report
            .signatures
            .iter()
            .find(|s| s.id == "bytecode_crash_slice")
            .unwrap();
        let cmd = &slice_sig.next_commands[0];
        assert!(
            cmd.starts_with("rewind slice-crash --classpath ") && cmd.contains("--stack-trace '"),
            "slice-crash pointer must carry the trace: {cmd}"
        );

        // Without the lint the failure report is identical (crash slicing joined to the failed
        // stack still runs) and no detector findings are computed.
        let plain = analyze_why_failed_with_options(proj, None, &WhyFailedOptions::default())
            .unwrap();
        assert_eq!(plain.report, full.report);
        assert!(!plain.bytecode_lint_ran);
        assert!(plain.concurrency_findings.is_empty());
        assert!(plain.gradle_static_findings.is_empty());
        assert!(!plain.crash_slices.is_empty());
    }

    #[test]
    fn healthy_project_with_lintable_classes_reports_no_failures_and_skips_detectors() {
        let dir = tempdir().unwrap();
        let proj = dir.path();
        let classes_dir = proj.join("build/classes/java/main/com/example");
        fs::create_dir_all(&classes_dir).unwrap();
        fs::write(
            classes_dir.join("FlakyTask.class"),
            build_synthetic_flaky_task_class(),
        )
        .unwrap();

        let plain = analyze_why_failed_with_options(proj, None, &WhyFailedOptions::default())
            .unwrap();
        assert_eq!(plain.report.status, "no_failures_found");
        assert!(plain.report.signatures.is_empty());
        assert!(plain.report.failed_tasks.is_empty());
        assert!(!plain.bytecode_lint_ran);
        assert!(plain.concurrency_findings.is_empty());
        assert!(plain.gradle_static_findings.is_empty());
        assert!(plain.crash_slices.is_empty());
        assert_eq!(analyze_why_failed(proj, None).unwrap(), plain.report);

        // Opt-in lint finds the hazards but they still are not failure evidence.
        let linted = analyze_why_failed_with_options(
            proj,
            None,
            &WhyFailedOptions {
                bytecode_lint: true,
                ..WhyFailedOptions::default()
            },
        )
        .unwrap();
        assert!(linted.bytecode_lint_ran);
        assert!(!linted.concurrency_findings.is_empty());
        assert_eq!(linted.report.status, "no_failures_found");
        assert!(linted.report.signatures.is_empty());
        assert_eq!(linted.report, plain.report);
    }

    #[test]
    fn why_failed_prints_root_cause_and_where_from_report_and_log() {
        let dir = tempdir().unwrap();
        let proj = dir.path();
        let report_dir = proj.join("build/reports/rewind");
        fs::create_dir_all(&report_dir).unwrap();
        let cause = "Cannot read build info: /w/build/geninfo/build-info.properties (No such file or directory)";
        fs::write(
            report_dir.join("failure-report.json"),
            json!({
                "status": "failed",
                "executedTasks": [":verifyBuildInfo"],
                "failedTasks": [{
                    "taskPath": ":verifyBuildInfo",
                    "failures": [{
                        "message": "Execution failed for task ':verifyBuildInfo'.",
                        "causes": [{"message": cause, "causes": []}]
                    }]
                }]
            })
            .to_string(),
        )
        .unwrap();
        let log = proj.join("fail.log");
        fs::write(
            &log,
            format!("> Task :verifyBuildInfo FAILED\n\nFAILURE: Build failed with an exception.\n\n* Where:\nScript '/w/inject.gradle' line: 16\n\n* What went wrong:\nExecution failed for task ':verifyBuildInfo'.\n> {cause}\n\nBUILD FAILED in 9s\n"),
        )
        .unwrap();
        let report = analyze_full(proj, Some(&log)).unwrap();
        assert_eq!(report.status, "failed");
        assert_eq!(report.failure_causes.len(), 1);
        let c = &report.failure_causes[0];
        assert_eq!(c.task_path.as_deref(), Some(":verifyBuildInfo"));
        assert_eq!(c.root_cause.as_deref(), Some(cause));
        assert_eq!(c.kind, "missing_file");
        assert_eq!(
            c.where_location.as_ref().map(|w| w.display()),
            Some("/w/inject.gradle:16".to_string())
        );
        assert!(
            report
                .summary
                .contains(&format!("Root cause of :verifyBuildInfo: {cause} (at /w/inject.gradle:16)")),
            "{}",
            report.summary
        );
    }

    #[test]
    fn why_failed_uses_failed_logs_without_report_and_ignores_passing_logs() {
        let dir = tempdir().unwrap();
        let write = |name: &str, body: &str| {
            let p = dir.path().join(name);
            fs::write(&p, body).unwrap();
            p
        };
        let compile = write(
            "compile.log",
            "> Task :core:compileJava FAILED\n/w/core/src/main/java/a/B.java:17: error: incompatible types: String cannot be converted to int\n        int x = \"s\";\n                ^\n1 error\n\nFAILURE: Build failed with an exception.\n\n* What went wrong:\nExecution failed for task ':core:compileJava'.\n> Compilation failed; see the compiler error output for details.\n\nBUILD FAILED in 3s\n",
        );
        let r = analyze_full(dir.path(), Some(&compile)).unwrap();
        assert_eq!(r.status, "failed");
        assert_eq!(r.failed_tasks, vec![":core:compileJava".to_string()]);
        assert_eq!(r.failure_causes[0].kind, "compilation");
        assert_eq!(
            r.failure_causes[0].root_cause.as_deref(),
            Some("/w/core/src/main/java/a/B.java:17: incompatible types: String cannot be converted to int")
        );
        assert!(r.summary.contains("the log wins"), "{}", r.summary);

        let baddep = write(
            "baddep.log",
            "> Task :compileJava FAILED\n\nFAILURE: Build failed with an exception.\n\n* What went wrong:\nExecution failed for task ':compileJava'.\n> Could not resolve all files for configuration ':compileClasspath'.\n   > Could not find com.example:does-not-exist:1.2.3.\n     Searched in the following locations:\n       - https://repo.maven.apache.org/maven2/com/example/does-not-exist/1.2.3/does-not-exist-1.2.3.pom\n\nBUILD FAILED in 2s\n",
        );
        let r = analyze_full(dir.path(), Some(&baddep)).unwrap();
        assert_eq!(r.status, "failed");
        assert_eq!(r.failure_causes[0].kind, "dependency_not_found");
        assert!(r
            .signatures
            .iter()
            .all(|s| s.id != "dependency_resolve_http_error" && s.id != "network_connection_error"));

        let healthy = write(
            "healthy.log",
            "> Task :compileKotlin\nw: file:///w/app/src/main/kotlin/ErrorMapper.kt:12:5 Parameter 'error' is never used\n> Task :test\nMetaspaceUsageTest > reportsMetaspace() PASSED\nLatencyTest > p99 percentile under 5ms PASSED\nRetryTest > logs \"Could not resolve host, retrying\" PASSED\nOutOfMemoryErrorHandlerTest > handles java.lang.OutOfMemoryError: Java heap space PASSED\nConnectionTest > Connection refused is retried PASSED\n> Task :jmh\nResult \"Bench.run\": 99.9th percentile 12.3 ns/op\nBUILD SUCCESSFUL in 12s\n",
        );
        let r = analyze_why_failed(dir.path(), Some(&healthy)).unwrap();
        assert_eq!(r.status, "no_failures_found");
        assert!(r.signatures.is_empty(), "{:?}", r.signatures);
    }

    #[test]
    fn why_failed_reports_configuration_failure_from_log_without_report() {
        let dir = tempdir().unwrap();
        let log = dir.path().join("cfg.log");
        fs::write(
            &log,
            "FAILURE: Build failed with an exception.\n\n* Where:\nBuild file '/w/app/build.gradle' line: 42\n\n* What went wrong:\nA problem occurred evaluating root project 'app'.\n> Could not get unknown property 'releaseVersion' for root project 'app' of type org.gradle.api.Project.\n\nBUILD FAILED in 1s\n",
        )
        .unwrap();
        let report = analyze_full(dir.path(), Some(&log)).unwrap();
        assert_eq!(report.status, "failed");
        assert!(report.failed_tasks.is_empty());
        assert_eq!(report.failure_causes[0].task_path, None);
        assert_eq!(report.failure_causes[0].kind, "script_evaluation");
        assert!(report.summary.contains("Configuration failure: Could not get unknown property 'releaseVersion'"));
    }

    #[test]
    fn why_failed_names_killed_worker_and_ignores_stale_report() {
        let dir = tempdir().unwrap();
        let report_dir = dir.path().join("build/reports/rewind");
        fs::create_dir_all(&report_dir).unwrap();
        // Trimmed from a disruptor `:compileJava` whose worker daemon got SIGTERM after 910 s.
        fs::write(
            report_dir.join("failure-report.json"),
            json!({
                "schemaVersion": "rewind-diagnose/v1",
                "status": "failed",
                "kind": "task_failure",
                "failedTasks": [{
                    "taskPath": ":compileJava",
                    "failures": [{
                        "message": "Execution failed for task ':compileJava'.",
                        "causes": [{"message": "Failed to run Gradle Worker Daemon", "causes": [{
                            "message": "Process 'Gradle Worker Daemon 1' finished with non-zero exit value 143", "causes": []
                        }]}]
                    }]
                }],
                "failedTests": [],
                "crashDiagnostics": {"crashKind": "sigterm", "exitCode": 143, "signal": "SIGTERM"},
                "processLedger": [{"taskPath": ":compileJava", "exitCode": 143, "signal": "SIGTERM", "durationMs": 910154, "failed": true}],
                "hangAnalysis": null
            })
            .to_string(),
        )
        .unwrap();
        let ms_log = dir.path().join("ms.log");
        fs::write(
            &ms_log,
            "> Task :compileJava FAILED\n[rewind-diagnose] Failure report: file:///w/build/reports/rewind/failure-report.json\n\nFAILURE: Build failed with an exception.\n\n* What went wrong:\nExecution failed for task ':compileJava'.\n> Failed to run Gradle Worker Daemon\n   > Process 'Gradle Worker Daemon 1' finished with non-zero exit value 143\n\nBUILD FAILED in 15m 14s\n",
        )
        .unwrap();
        let r = analyze_full(dir.path(), Some(&ms_log)).unwrap();
        assert_eq!(r.failure_causes[0].kind, "worker_crash");
        assert!(
            r.summary.contains("Root cause of :compileJava: Gradle Worker Daemon 1 of :compileJava was terminated by SIGTERM (exit 143) after 910 s"),
            "{}",
            r.summary
        );

        // Same (now previous-build) report next to a configuration-time failure log.
        let cf_log = dir.path().join("cf.log");
        fs::write(
            &cf_log,
            "FAILURE: Build failed with an exception.\n\n* Where:\nScript '/w/inject.gradle' line: 133\n\n* What went wrong:\nA problem occurred evaluating script.\n> Could not get unknown property 'releaseSigningKeyId' for root project 'disruptor' of type org.gradle.api.Project.\n\nBUILD FAILED in 11s\n",
        )
        .unwrap();
        let r = analyze_full(dir.path(), Some(&cf_log)).unwrap();
        assert_eq!(r.status, "failed");
        assert!(r.failed_tasks.is_empty(), "stale tasks: {:?}", r.failed_tasks);
        assert_eq!(r.failure_causes.len(), 1);
        assert_eq!(r.failure_causes[0].kind, "script_evaluation");
        assert!(r.summary.contains("(at /w/inject.gradle:133)"), "{}", r.summary);
        assert!(r.summary.contains("stale"), "{}", r.summary);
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
    fn why_failed_falls_back_to_capsule_v1_when_failure_report_absent() {
        let dir = tempdir().unwrap();
        let proj = dir.path();
        let report_dir = proj.join("build/reports/rewind");
        fs::create_dir_all(&report_dir).unwrap();

        fs::write(
            report_dir.join("capsule-v1.json"),
            serde_json::to_string_pretty(&sample_missing_file_capsule_json()).unwrap(),
        )
        .unwrap();
        fs::write(
            report_dir.join("task-io-manifest.json"),
            serde_json::to_string_pretty(&json!({
                "tasks": [
                    {
                        "taskPath": ":genBuildInfo",
                        "inputFiles": {},
                        "outputFiles": {
                            "build/generated/build-info.txt": "sha256:abc"
                        }
                    },
                    {
                        "taskPath": ":verifyBuildInfo",
                        "inputFiles": {},
                        "outputFiles": {}
                    }
                ]
            }))
            .unwrap(),
        )
        .unwrap();

        let full = analyze_full(proj, None).unwrap();
        assert_eq!(full.report.status, "failed");
        assert_eq!(full.report.failed_tasks, vec![":verifyBuildInfo"]);
        assert!(
            full.report
                .reports_read
                .iter()
                .any(|r| r.contains("capsule-v1.json")),
            "{:?}",
            full.report.reports_read
        );
        assert_eq!(full.failure_causes.len(), 1);
        assert_eq!(
            full.failure_causes[0].task_path.as_deref(),
            Some(":verifyBuildInfo")
        );
        assert_eq!(
            full.failure_causes[0].root_cause.as_deref(),
            Some("build/generated/build-info.txt (No such file or directory)")
        );
        assert_eq!(full.report.missing_producers.len(), 1);
        let mp = &full.report.missing_producers[0];
        assert_eq!(mp.consumer_task, ":verifyBuildInfo");
        assert_eq!(mp.producer_task.as_deref(), Some(":genBuildInfo"));
        assert!(mp.depends_on_fix.is_some());
        assert!(mp.groovy_fix.is_some());
        assert!(!full.report.upstream_causal_chain.is_empty());
    }

    #[test]
    fn why_failed_falls_back_to_capsule_v1_in_dot_rewind_dir() {
        let dir = tempdir().unwrap();
        let proj = dir.path();
        let dot_rewind = proj.join(".rewind");
        fs::create_dir_all(&dot_rewind).unwrap();
        fs::write(
            dot_rewind.join("capsule-v1.json"),
            serde_json::to_string_pretty(&sample_missing_file_capsule_json()).unwrap(),
        )
        .unwrap();

        let report = analyze_why_failed(proj, None).unwrap();
        assert_eq!(report.status, "failed");
        assert_eq!(report.failed_tasks, vec![":verifyBuildInfo"]);
        assert!(
            report
                .reports_read
                .iter()
                .any(|r| r.contains(".rewind/capsule-v1.json")),
            "{:?}",
            report.reports_read
        );
    }
}
