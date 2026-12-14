//! Structured control-plane diagnostics explaining why a flaky bug did not reproduce.

use crate::manifest::InputManifest;
use crate::schema::{
    classify_outcome, BlockerInfo, CanonicalEvent, EventKind, FaultTelemetry, OutcomeBreakdown,
    OutcomeClass, RunRecord, DEFAULT_VIRTUAL_CPUS,
};
use crate::store::{list_runs_across_stores, resolve_store_for_run, RunStore};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// Environment capsule snapshot captured from an original failing or CI run.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", from = "SnapshotFields")]
pub struct CapsuleSnapshot {
    pub jdk_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub python_version: Option<String>,
    pub classpath_hash: Option<String>,
    pub os: Option<String>,
    pub cpu_count: Option<u32>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SnapshotFields {
    #[serde(
        default,
        alias = "jdk_version",
        alias = "javaVersion",
        alias = "java_version",
        alias = "runtimeVersion",
        alias = "runtime_version"
    )]
    jdk_version: Option<String>,
    #[serde(
        default,
        alias = "python_version",
        alias = "pyVersion",
        alias = "py_version"
    )]
    python_version: Option<String>,
    #[serde(
        default,
        alias = "classpath_hash",
        alias = "inputsHash",
        alias = "inputs_hash"
    )]
    classpath_hash: Option<String>,
    #[serde(default, alias = "os", alias = "osName", alias = "os_name")]
    os: Option<String>,
    #[serde(
        default,
        alias = "cpu_count",
        alias = "virtualCpus",
        alias = "virtual_cpus",
        alias = "cpus"
    )]
    cpu_count: Option<u32>,
    available_processors: Option<u32>,
    environment: Option<Box<SnapshotFields>>,
    #[serde(default)]
    test_launches: Vec<serde_json::Value>,
}

impl From<SnapshotFields> for CapsuleSnapshot {
    fn from(fields: SnapshotFields) -> Self {
        let env = fields.environment.unwrap_or_default();
        let launch = fields.test_launches.first().unwrap_or(&serde_json::Value::Null);
        let mut snapshot = Self {
            jdk_version: env.jdk_version.or(fields.jdk_version),
            python_version: env.python_version.or(fields.python_version),
            os: env.os.or(fields.os),
            cpu_count: env.available_processors.or(env.cpu_count)
                .or(fields.available_processors).or(fields.cpu_count),
            classpath_hash: fields.classpath_hash,
        };
        snapshot.jdk_version = snapshot
            .jdk_version
            .or_else(|| launch["jdkVersion"].as_str().map(str::to_owned));
        snapshot.python_version = snapshot
            .python_version
            .or_else(|| launch["pythonVersion"].as_str().map(str::to_owned));
        snapshot.classpath_hash = launch["inputsHash"]
            .as_str()
            .or_else(|| launch["classpathHash"].as_str())
            .map(str::to_owned)
            .or(snapshot.classpath_hash)
            .or_else(|| {
                use sha2::{Digest, Sha256};
                let cp = &launch["classpath"];
                if let Some(hash) = cp.as_str() {
                    return Some(hash.to_owned());
                }
                cp.as_array()
                    .filter(|a| !a.is_empty())
                    .map(|_| format!("sha256:{:x}", Sha256::digest(cp.to_string().as_bytes())))
            });
        snapshot
    }
}

impl CapsuleSnapshot {
    /// Read any supported capsule (`rewind-capsule/v1`, `rewind-bazel-capsule/v1`, binary
    /// `RWCAP002`) or a lenient JSON environment snapshot. Fields the capsule does not record
    /// stay `None` (reported as "not recorded in capsule").
    pub fn read_from_file(path: &Path) -> Result<Self> {
        use crate::capsule::{decode_capsule_bytes, LoadedCapsule};
        let bytes = fs::read(path)
            .with_context(|| format!("failed to read capsule file {}", path.display()))?;
        let lenient = std::str::from_utf8(&bytes)
            .ok()
            .and_then(|raw| serde_json::from_str::<Self>(raw.trim_start_matches('\u{feff}')).ok());
        match (decode_capsule_bytes(&bytes), lenient) {
            (Ok(LoadedCapsule::V2(cap)), _) => Ok(Self::from_capsule_v2(&cap)),
            (Ok(LoadedCapsule::Bazel(_)), _) => Ok(Self::default()),
            (Ok(LoadedCapsule::V1(cap)), snap) => {
                let mut snap = snap.unwrap_or_default();
                let host = &cap.host;
                snap.jdk_version = snap.jdk_version.or_else(|| host.jvm_version.clone());
                snap.os = snap.os.or_else(|| Some(host.os.clone()).filter(|s| !s.trim().is_empty()));
                snap.cpu_count = snap.cpu_count.or(host.available_processors);
                Ok(snap)
            }
            (Err(_), Some(snap)) => Ok(snap),
            (Err(e), None) => {
                Err(e.context(format!("failed to parse capsule file {}", path.display())))
            }
        }
    }

    /// Environment recorded in an imported `capsule-v2` anchor (`java.version` / `python.version`,
    /// `os.name` / `sys.platform`, and a processor count from its sys-prop/env table when present).
    /// No classpath is recorded.
    pub fn from_capsule_v2(cap: &crate::capsule_v2::CapsuleV2) -> Self {
        let table = &cap.env_file_table;
        let prop = |keys: &[&str]| {
            keys.iter().find_map(|k| {
                table
                    .sys_props
                    .get(*k)
                    .or_else(|| table.env_vars.get(*k))
                    .map(|v| v.trim().to_string())
                    .filter(|v| !v.is_empty())
            })
        };
        Self {
            jdk_version: prop(&["java.version", "java.runtime.version"]),
            python_version: prop(&["python.version"]),
            classpath_hash: None,
            os: prop(&["os.name", "sys.platform"]),
            cpu_count: prop(&["rewind.availableProcessors", "availableProcessors", "NUMBER_OF_PROCESSORS"])
                .and_then(|v| v.parse().ok()),
        }
    }
}

/// Single structured diagnostic entry paired with a concrete next command.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticLine {
    pub key: String,
    pub label: String,
    pub summary: String,
    pub next: String,
}

/// Diagnostic 1: whether the requested target actually executed.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TargetExecutionDiagnostic {
    pub status: String,
    #[serde(default)]
    pub confidence: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_reached: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_name: Option<String>,
    pub target_not_reached_runs: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_entry: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assertion_entry: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub causal_boundary_reached: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid_completion: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_blocker: Option<BlockerInfo>,
}

/// Diagnostic 2: thread boundary coverage (managed, adopted, and unmanaged/ignored).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadBoundaryDiagnostic {
    pub managed: usize,
    pub adopted: usize,
    pub unmanaged_or_ignored: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unmanaged_names: Vec<String>,
}

/// Diagnostic 3: controlled vs uncontrolled async/callback activity.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CallbackDiagnostic {
    pub controlled: usize,
    pub uncontrolled: usize,
}

/// Diagnostic 4: external I/O and subprocess boundary observations.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalBoundaryDiagnostic {
    pub hit: usize,
    pub skipped_or_unobserved: usize,
    pub detect_external_io: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub network_endpoints: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subprocesses: Vec<String>,
}

/// Diagnostic 5: virtual clock activity, jumps, and clock read counts.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClockDiagnostic {
    pub virtual_clock_active: bool,
    pub clock_jumps: usize,
    pub clock_reads: u64,
    pub virtual_time_ns: u64,
}

/// Diagnostic 6: runtime environment summary and optional capsule comparison.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentMatchDiagnostic {
    pub capsule_provided: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<crate::schema::RuntimeKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub python_version: Option<String>,
    pub jdk_version: String,
    pub classpath_hash: String,
    pub os: String,
    pub cpu_count: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mismatches: Vec<String>,
    /// Capsule fields that could not be compared because the capsule does not record them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_recorded_in_capsule: Vec<String>,
}

impl EnvironmentMatchDiagnostic {
    fn is_python(&self) -> bool {
        self.runtime == Some(crate::schema::RuntimeKind::Python) || self.python_version.is_some()
    }

    fn runtime_version_label(&self) -> String {
        if self.is_python() {
            format!(
                "python={}",
                self.python_version.as_deref().unwrap_or("unknown")
            )
        } else {
            format!("jdk={}", self.jdk_version)
        }
    }
}

/// Diagnostic 7: schedule diversity, valid runs, and 95% confidence bound.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleDiversityDiagnostic {
    pub distinct_schedules: usize,
    pub zero_step_runs: usize,
    pub valid_runs: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence_bound_95: Option<f64>,
    pub outcome_breakdown: OutcomeBreakdown,
}

/// Complete 7-point control-plane diagnostic report explaining why a bug did not reproduce.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WhyNoReproReport {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    pub target: String,
    pub summary: String,
    pub target_executed: TargetExecutionDiagnostic,
    pub threads: ThreadBoundaryDiagnostic,
    pub callbacks: CallbackDiagnostic,
    pub external_boundaries: ExternalBoundaryDiagnostic,
    pub clock: ClockDiagnostic,
    pub environment: EnvironmentMatchDiagnostic,
    pub schedule_diversity: ScheduleDiversityDiagnostic,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fault_telemetry: Option<FaultTelemetry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_prerequisites: Vec<crate::prerequisites::MissingPrerequisite>,
    pub diagnostics: Vec<DiagnosticLine>,
    pub next_commands: Vec<String>,
    /// Which stored runs a store-wide (`--target`) inspection considered; `None` for a single run
    /// or an in-process `check` batch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_scope: Option<RunScope>,
}

/// Window used by the `batchWindow` scoping rule: runs of the chosen target that started at most
/// this long before the newest one belong to its batch.
pub const WHY_NO_REPRO_BATCH_WINDOW_SECS: i64 = 600;

/// How `rewind inspect why-no-repro --target` chose the runs it reports on.
///
/// Default rule: the newest stored run of the target (by `startedAtUtc`) anchors the report and
/// only runs with the same `inputsHash` are considered (`rule = "inputsHash"`); runs built from
/// other inputs (e.g. an earlier uncompiled tree) are ignored and counted in `ignoredOlderRuns`.
/// When that leaves fewer than 2 runs although more are stored (every run has a distinct or
/// empty hash), runs started at most [`WHY_NO_REPRO_BATCH_WINDOW_SECS`] before the newest are
/// used instead (`rule = "batchWindow"`). `--all-runs` considers every stored run of the target
/// (`rule = "allRuns"`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunScope {
    pub rule: String,
    pub considered_runs: usize,
    pub ignored_older_runs: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inputs_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub newest_started_at_utc: Option<String>,
    /// Distinct full targets the `--target` substring matched, when more than one did. The report
    /// is about the target of the newest matching run (`WhyNoReproReport::target`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matched_targets: Vec<String>,
    /// Command that includes the ignored older runs, when any were ignored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_ignored: Option<String>,
}

impl WhyNoReproReport {
    /// Render a concise 2-to-4 line control footer suitable for `rewind check` all-pass output.
    pub fn render_control_footer(&self) -> Vec<String> {
        let ci_str = self
            .schedule_diversity
            .confidence_bound_95
            .map(|b| format!("{b:.4}"))
            .unwrap_or_else(|| "n/a".to_string());

        let mut lines = vec![
            format!(
                "control: target_executed={} confidence={} threads=(managed={} adopted={} unmanaged={}) callbacks=(controlled={} uncontrolled={})",
                self.target_executed.status,
                self.target_executed.confidence,
                self.threads.managed,
                self.threads.adopted,
                self.threads.unmanaged_or_ignored,
                self.callbacks.controlled,
                self.callbacks.uncontrolled
            ),
            format!(
                "boundaries: external_io=(hit={} unobserved={}) clock=(virtual={} jumps={} reads={}) diversity=(schedules={} valid={} ci95_ub={})",
                self.external_boundaries.hit,
                self.external_boundaries.skipped_or_unobserved,
                self.clock.virtual_clock_active,
                self.clock.clock_jumps,
                self.clock.clock_reads,
                self.schedule_diversity.distinct_schedules,
                self.schedule_diversity.valid_runs,
                ci_str
            ),
        ];

        if let Some(ref b) = self.target_executed.first_blocker {
            lines.push(format!("blocker: {}", format_blocker_summary(b)));
        }

        if !self.missing_prerequisites.is_empty() {
            let items: Vec<String> = self
                .missing_prerequisites
                .iter()
                .map(|p| format!("{}({})", p.kind, p.service_hint))
                .collect();
            lines.push(format!("missing_prerequisites: {}", items.join(", ")));
        }

        if let Some(ref ft) = self.fault_telemetry {
            if ft.configured && (!ft.target_call_reached || !ft.fault_matched || !ft.fault_injected) {
                if !ft.target_call_reached {
                    lines.push(format!(
                        "warning: fault injection configured but targeted client call was never reached (faultMatched={} faultInjected={}); check fault rule authority/path or verify client invocation",
                        ft.fault_matched, ft.fault_injected
                    ));
                } else {
                    lines.push(format!(
                        "warning: fault injection configured and targeted client call reached, but fault was not matched/injected (faultMatched={} faultInjected={}); check fault rule matcher/method/probability",
                        ft.fault_matched, ft.fault_injected
                    ));
                }
            }
        }

        if self.environment.capsule_provided {
            if !self.environment.mismatches.is_empty() {
                lines.push(format!(
                    "capsule: mismatch ({})",
                    self.environment.mismatches.join("; ")
                ));
            } else if self.environment.matched.is_none() {
                let rt_key = if self.environment.is_python() { "python" } else { "jdk" };
                lines.push(format!(
                    "capsule: not compared ({rt_key}, classpath, os, cpus not recorded in capsule)"
                ));
            } else {
                lines.push(format!(
                    "capsule: matched ({} os={} cpus={})",
                    self.environment.runtime_version_label(),
                    self.environment.os,
                    self.environment.cpu_count
                ));
            }
            if self.environment.matched.is_some() && !self.environment.not_recorded_in_capsule.is_empty() {
                lines.push(format!(
                    "capsule: not recorded in capsule: {}",
                    self.environment.not_recorded_in_capsule.join(", ")
                ));
            }
        }

        let next = self
            .next_commands
            .first()
            .cloned()
            .unwrap_or_else(|| format!("rewind inspect why-no-repro --target {}", self.target));
        lines.push(format!("next: {next}"));
        lines
    }

    /// Render all 7 structured diagnostic lines with concrete `next:` pointers for `rewind inspect why-no-repro`.
    pub fn render_human_lines(&self) -> Vec<String> {
        let mut lines = Vec::with_capacity(self.diagnostics.len() + 2);
        match &self.run_id {
            Some(rid) => lines.push(format!(
                "why-no-repro: run={} target={} — {}",
                rid, self.target, self.summary
            )),
            None => lines.push(format!(
                "why-no-repro: target={} — {}",
                self.target, self.summary
            )),
        }
        if let Some(scope) = &self.run_scope {
            lines.extend(scope.render_lines());
        }
        for (idx, diag) in self.diagnostics.iter().enumerate() {
            lines.push(format!(
                "  {}. [{}] {}: {} | next: {}",
                idx + 1,
                diag.key,
                diag.label,
                diag.summary,
                diag.next
            ));
        }
        lines
    }
}

fn contains_any_ci(haystack: &str, needles: &[&str]) -> bool {
    let lower = haystack.to_ascii_lowercase();
    needles.iter().any(|n| lower.contains(n))
}

fn is_unmanaged_tid(tid: &str) -> bool {
    tid.trim().to_ascii_lowercase().starts_with("unmanaged:")
}

fn is_controlled_callback_event(ev: &CanonicalEvent) -> bool {
    if ev.kind == EventKind::Unmanaged {
        return false;
    }
    const CONTROLLED_KEYWORDS: &[&str] = &[
        "callback",
        "completable",
        "future",
        "asyncio",
        "timer",
        "completion",
        "on_done",
        "thenapply",
        "whencomplete",
    ];
    const UNCONTROLLED_MARKERS: &[&str] = &[
        "uncontrolled",
        "unmanaged_callback",
        "external_callback",
        "unmanaged",
    ];
    let has_controlled =
        contains_any_ci(&ev.op, CONTROLLED_KEYWORDS) || contains_any_ci(&ev.detail, CONTROLLED_KEYWORDS);
    if !has_controlled {
        return false;
    }
    !contains_any_ci(&ev.op, UNCONTROLLED_MARKERS)
        && !contains_any_ci(&ev.detail, UNCONTROLLED_MARKERS)
}

fn is_uncontrolled_callback_event(ev: &CanonicalEvent) -> bool {
    const UNMANAGED_CB_KEYWORDS: &[&str] = &["callback", "async", "timer", "forkjoin"];
    const EXPLICIT_UNCONTROLLED: &[&str] =
        &["uncontrolled", "unmanaged_callback", "external_callback"];
    if ev.kind == EventKind::Unmanaged {
        return contains_any_ci(&ev.op, UNMANAGED_CB_KEYWORDS)
            || contains_any_ci(&ev.detail, UNMANAGED_CB_KEYWORDS)
            || contains_any_ci(&ev.res, UNMANAGED_CB_KEYWORDS);
    }
    contains_any_ci(&ev.op, EXPLICIT_UNCONTROLLED)
        || contains_any_ci(&ev.detail, EXPLICIT_UNCONTROLLED)
}

const MAX_PREREQ_LOG_BYTES: usize = 32 * 1024;

fn read_bounded_log(path: &Path, max_bytes: usize) -> Option<String> {
    let mut file = fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len == 0 || max_bytes == 0 {
        return None;
    }
    if len <= max_bytes as u64 {
        let mut buf = Vec::with_capacity(len as usize);
        file.read_to_end(&mut buf).ok()?;
        if buf.is_empty() {
            return None;
        }
        return Some(String::from_utf8_lossy(&buf).into_owned());
    }
    let head_len = max_bytes / 2;
    let tail_len = max_bytes - head_len;
    let mut head = vec![0u8; head_len];
    file.read_exact(&mut head).ok()?;
    file.seek(SeekFrom::End(-(tail_len as i64))).ok()?;
    let mut tail = vec![0u8; tail_len];
    file.read_exact(&mut tail).ok()?;
    let mut out = String::from_utf8_lossy(&head).into_owned();
    out.push('\n');
    out.push_str(&String::from_utf8_lossy(&tail));
    Some(out)
}

fn format_opt_stage_bool(val: Option<bool>) -> &'static str {
    match val {
        Some(true) => "true",
        Some(false) => "false",
        None => "unknown",
    }
}

fn load_run_artifacts(
    store: &RunStore,
    run_id: &str,
) -> (Option<Vec<CanonicalEvent>>, Option<InputManifest>) {
    let Ok((_, run_dir)) = store.resolve_run(run_id) else {
        return (None, None);
    };
    let events = store.read_run_events(&run_dir).ok().map(|(evs, _)| evs);
    let manifest = InputManifest::read_from_file(&run_dir.join("manifest.json")).ok();
    (events, manifest)
}

fn push_unique(out: &mut Vec<String>, cmd: String) {
    if !cmd.is_empty() && !out.contains(&cmd) {
        out.push(cmd);
    }
}

fn collapse_tri_state(any_true: bool, any_false: bool) -> Option<bool> {
    if any_true {
        Some(true)
    } else if any_false {
        Some(false)
    } else {
        None
    }
}

fn is_lifecycle_or_start_only_event(ev: &CanonicalEvent) -> bool {
    matches!(ev.kind, EventKind::RunStart | EventKind::RunEnd)
        || ev.op.eq_ignore_ascii_case("TARGET_START")
}

fn is_causal_boundary_event(ev: &CanonicalEvent) -> bool {
    matches!(
        ev.kind,
        EventKind::ThreadCreate
            | EventKind::ThreadStart
            | EventKind::SyncTry
            | EventKind::SyncAcquire
            | EventKind::SyncBlock
            | EventKind::SyncRelease
            | EventKind::Sleep
            | EventKind::ClockJump
            | EventKind::ExternalIo
    ) || is_controlled_callback_event(ev)
        || contains_any_ci(
            &ev.op,
            &["cf_", "async", "future", "executor", "submit", "callback", "fault"],
        )
        || contains_any_ci(&ev.detail, &["fault"])
}

fn format_blocker_summary(b: &BlockerInfo) -> String {
    let phase = if b.phase.trim().is_empty() {
        "<unknown>"
    } else {
        b.phase.trim()
    };
    let class_name = b
        .class_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("<none>");
    let exception_type = b
        .exception_type
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("<none>");
    let message = b.message.trim();
    format!(
        "phase={phase}, class={class_name}, exception={exception_type}, message={message}"
    )
}

/// Build a [`WhyNoReproReport`] for a single recorded run.
pub fn build_why_no_repro_for_run(
    store: &RunStore,
    record: &RunRecord,
    capsule: Option<&CapsuleSnapshot>,
) -> WhyNoReproReport {
    let breakdown = OutcomeBreakdown::from_records(std::slice::from_ref(record));
    let mut report = build_why_no_repro_from_batch(
        store,
        std::slice::from_ref(record),
        &breakdown,
        &record.target,
        capsule,
    );
    report.run_id = Some(record.run_id.clone());
    report
}

/// Build a [`WhyNoReproReport`] across a batch of runs for `target`.
pub fn build_why_no_repro_from_batch(
    store: &RunStore,
    records: &[RunRecord],
    breakdown: &OutcomeBreakdown,
    target: &str,
    capsule: Option<&CapsuleSnapshot>,
) -> WhyNoReproReport {
    let mut target_not_reached_runs = 0usize;
    let mut any_target_reached_true = false;
    let mut any_target_reached_false = false;
    let mut any_valid_with_steps = false;
    let mut target_name: Option<String> = None;

    let mut any_target_entry_true = false;
    let mut any_target_entry_false = false;
    let mut any_assertion_entry_true = false;
    let mut any_assertion_entry_false = false;
    let mut any_causal_boundary_true = false;
    let mut any_causal_boundary_false = false;
    let mut any_causal_boundary_from_events = false;
    let mut any_valid_completion_true = false;
    let mut any_valid_completion_false = false;
    let mut first_blocker: Option<BlockerInfo> = None;
    let mut max_non_start_events = 0usize;

    let mut fault_configured = false;
    let mut fault_rule_count = 0usize;
    let mut fault_target_call_reached = false;
    let mut fault_target_call_count = 0u64;
    let mut fault_matched = false;
    let mut fault_match_count = 0u64;
    let mut fault_injected = false;
    let mut fault_inject_count = 0u64;
    let mut fault_matched_rules: BTreeSet<String> = BTreeSet::new();
    let mut fault_observed_calls: BTreeSet<String> = BTreeSet::new();

    let mut managed_tids: BTreeSet<String> = BTreeSet::new();
    let mut any_steps_without_events = false;
    let mut adopted_callbacks_or_threads = 0usize;
    let mut max_unmanaged_observed = 0usize;
    let mut unmanaged_tid_or_event_count = 0usize;
    let mut unmanaged_names_set: BTreeSet<String> = BTreeSet::new();

    let mut controlled_callbacks = 0usize;
    let mut uncontrolled_callbacks = 0usize;

    let mut external_hit = 0usize;
    let mut external_skipped = 0usize;
    let mut any_detect_external_io = false;
    let mut network_endpoints_set: BTreeSet<String> = BTreeSet::new();
    let mut subprocesses_set: BTreeSet<String> = BTreeSet::new();

    let mut clock_jumps = 0usize;
    let mut clock_reads = 0u64;
    let mut max_virtual_time_ns = 0u64;
    let mut any_virtual_clock_flag = false;

    let mut distinct_hashes: BTreeSet<&str> = BTreeSet::new();
    let mut zero_step_runs = 0usize;

    for rec in records {
        let outcome = classify_outcome(rec);
        if outcome == OutcomeClass::TargetNotReached || rec.target_reached == Some(false) {
            target_not_reached_runs += 1;
        }
        match rec.target_reached {
            Some(true) => any_target_reached_true = true,
            Some(false) => any_target_reached_false = true,
            None => {}
        }
        match rec.target_entry {
            Some(true) => any_target_entry_true = true,
            Some(false) => any_target_entry_false = true,
            None => {}
        }
        match rec.assertion_entry {
            Some(true) => any_assertion_entry_true = true,
            Some(false) => any_assertion_entry_false = true,
            None => {}
        }
        match rec.causal_boundary_reached {
            Some(true) => any_causal_boundary_true = true,
            Some(false) => any_causal_boundary_false = true,
            None => {}
        }
        match rec.valid_completion {
            Some(true) => any_valid_completion_true = true,
            Some(false) => any_valid_completion_false = true,
            None => {}
        }
        if first_blocker.is_none() {
            if let Some(b) = &rec.first_blocker {
                first_blocker = Some(b.clone());
            }
        }
        if let Some(ft) = &rec.fault_telemetry {
            if ft.configured {
                fault_configured = true;
                fault_rule_count = fault_rule_count.max(ft.rule_count);
                fault_target_call_reached |= ft.target_call_reached;
                fault_target_call_count =
                    fault_target_call_count.saturating_add(ft.target_call_count);
                fault_matched |= ft.fault_matched;
                fault_match_count = fault_match_count.saturating_add(ft.fault_match_count);
                fault_injected |= ft.fault_injected;
                fault_inject_count = fault_inject_count.saturating_add(ft.fault_inject_count);
                for rule in &ft.matched_rules {
                    if !rule.is_empty() {
                        fault_matched_rules.insert(rule.clone());
                    }
                }
                for call in &ft.observed_calls {
                    if !call.is_empty() {
                        fault_observed_calls.insert(call.clone());
                    }
                }
                if ft.fault_matched || ft.fault_injected {
                    any_causal_boundary_from_events = true;
                }
            }
        }
        if outcome.is_valid_run() && rec.steps > 0 {
            any_valid_with_steps = true;
        }
        if target_name.is_none() {
            target_name = rec.target_name.clone().filter(|s| !s.is_empty());
        }

        if let Some(obs) = rec.unmanaged_threads_observed {
            max_unmanaged_observed = max_unmanaged_observed.max(obs as usize);
        }
        if let Some(names) = &rec.unmanaged_thread_names {
            for name in names {
                if !name.is_empty() {
                    unmanaged_names_set.insert(name.clone());
                }
            }
        }

        if rec.detect_external_io {
            any_detect_external_io = true;
        }
        max_virtual_time_ns = max_virtual_time_ns.max(rec.virtual_time_ns);
        if rec.steps > 0
            || rec.virtual_time_ns > 0
            || rec.perturbations.clock_chaos
            || rec.perturbations.clock_epoch.is_some()
        {
            any_virtual_clock_flag = true;
        }

        if outcome != OutcomeClass::HarnessError && rec.steps == 0 {
            zero_step_runs += 1;
        }
        if outcome.is_valid_run() && rec.steps > 0 && !rec.event_hash.is_empty() {
            distinct_hashes.insert(rec.event_hash.as_str());
        }

        let (events_opt, manifest_opt) = load_run_artifacts(store, &rec.run_id);

        if let Some(events) = events_opt.as_deref() {
            let mut run_managed_tids: BTreeSet<String> = BTreeSet::new();
            let mut run_non_start_events = 0usize;
            let mut run_unmanaged_tids: BTreeSet<String> = BTreeSet::new();
            let mut run_unmanaged_events = 0usize;
            for ev in events {
                if !is_lifecycle_or_start_only_event(ev) {
                    run_non_start_events += 1;
                }
                if is_causal_boundary_event(ev) {
                    any_causal_boundary_from_events = true;
                }
                let tid = ev.tid.trim();
                if !tid.is_empty() {
                    if is_unmanaged_tid(tid) {
                        run_unmanaged_tids.insert(tid.to_string());
                        if let Some(name) = tid.split_once(':').map(|(_, rest)| rest.trim()) {
                            if !name.is_empty() {
                                unmanaged_names_set.insert(name.to_string());
                            }
                        }
                    } else {
                        managed_tids.insert(tid.to_string());
                        run_managed_tids.insert(tid.to_string());
                    }
                }

                if contains_any_ci(&ev.op, &["adopt"]) || contains_any_ci(&ev.detail, &["adopt"]) {
                    adopted_callbacks_or_threads += 1;
                }

                if ev.kind == EventKind::Unmanaged {
                    if !is_unmanaged_tid(tid) {
                        run_unmanaged_events += 1;
                    }
                    if !ev.res.trim().is_empty() {
                        unmanaged_names_set.insert(ev.res.trim().to_string());
                    }
                } else if contains_any_ci(&ev.op, &["ignored", "thread_ignored"])
                    || contains_any_ci(&ev.detail, &["ignored_thread", "thread_ignored"])
                {
                    run_unmanaged_events += 1;
                }

                if is_controlled_callback_event(ev) {
                    controlled_callbacks += 1;
                }
                if is_uncontrolled_callback_event(ev) {
                    uncontrolled_callbacks += 1;
                }

                if ev.kind == EventKind::ExternalIo {
                    external_hit += 1;
                }
                if ev.kind == EventKind::ClockJump {
                    clock_jumps += 1;
                    any_virtual_clock_flag = true;
                }
            }
            if run_managed_tids.len() > 1 {
                any_causal_boundary_from_events = true;
            }
            max_non_start_events = max_non_start_events.max(run_non_start_events);
            unmanaged_tid_or_event_count = unmanaged_tid_or_event_count
                .max(run_unmanaged_tids.len().max(run_unmanaged_events));
        } else if rec.steps > 0 {
            any_steps_without_events = true;
        }

        if let Some(manifest) = manifest_opt.as_ref() {
            clock_reads = clock_reads.saturating_add(manifest.clock_reads);
            for ep in &manifest.network_endpoints {
                network_endpoints_set.insert(ep.clone());
            }
            for sp in &manifest.subprocesses {
                subprocesses_set.insert(sp.clone());
            }
            for (cap_k, cap_v) in &manifest.capabilities {
                if contains_any_ci(cap_k, &["uncontrolled_callback"])
                    || contains_any_ci(cap_v, &["uncontrolled_callback"])
                {
                    uncontrolled_callbacks += 1;
                }
            }

            let manifest_ext = manifest.network_endpoints.len() + manifest.subprocesses.len();
            if rec.detect_external_io {
                external_hit += manifest_ext;
                if manifest_ext > 0 && !rec.fail_on_external_io {
                    external_skipped += manifest_ext;
                }
            } else {
                external_skipped += manifest_ext.max(1);
            }
        } else if !rec.detect_external_io {
            external_skipped += 1;
        }
    }

    let managed_threads = if !managed_tids.is_empty() {
        managed_tids.len()
    } else if any_steps_without_events {
        1
    } else {
        0
    };
    let unmanaged_or_ignored = max_unmanaged_observed.max(unmanaged_tid_or_event_count);

    let target_entry = collapse_tri_state(any_target_entry_true, any_target_entry_false);
    let assertion_entry = collapse_tri_state(any_assertion_entry_true, any_assertion_entry_false);
    let causal_boundary_reached = collapse_tri_state(
        any_causal_boundary_true || any_causal_boundary_from_events,
        any_causal_boundary_false,
    );
    let valid_completion =
        if any_valid_completion_true && !any_valid_completion_false && first_blocker.is_none() {
            Some(true)
        } else if any_valid_completion_false && !any_valid_completion_true {
            Some(false)
        } else {
            None
        };

    let fault_telemetry = if fault_configured {
        Some(FaultTelemetry {
            configured: true,
            rule_count: fault_rule_count,
            target_call_reached: fault_target_call_reached,
            target_call_count: fault_target_call_count,
            fault_matched,
            fault_match_count,
            fault_injected,
            fault_inject_count,
            matched_rules: fault_matched_rules.into_iter().collect(),
            observed_calls: fault_observed_calls.into_iter().collect(),
        })
    } else {
        None
    };

    let (target_status, target_reached, confidence) = if records.is_empty() {
        ("unknown".to_string(), None, "none".to_string())
    } else if first_blocker.is_some() || valid_completion == Some(false) {
        if target_entry == Some(false) || (any_target_reached_false && !any_target_reached_true) {
            ("no".to_string(), Some(false), "none".to_string())
        } else {
            (
                "blocked".to_string(),
                if any_target_reached_true {
                    Some(true)
                } else if any_target_reached_false {
                    Some(false)
                } else {
                    None
                },
                "none".to_string(),
            )
        }
    } else if target_not_reached_runs == records.len()
        || (any_target_reached_false && !any_target_reached_true && !any_valid_with_steps)
        || target_entry == Some(false)
    {
        ("no".to_string(), Some(false), "none".to_string())
    } else if target_entry == Some(true)
        && valid_completion == Some(true)
        && (assertion_entry == Some(true) || causal_boundary_reached == Some(true))
    {
        (
            "yes".to_string(),
            if any_target_reached_true {
                Some(true)
            } else {
                None
            },
            "high".to_string(),
        )
    } else if target_entry == Some(true)
        || (any_valid_with_steps && (max_non_start_events > 0 || any_steps_without_events))
    {
        (
            "yes".to_string(),
            if any_target_reached_true {
                Some(true)
            } else {
                None
            },
            "medium".to_string(),
        )
    } else if any_target_reached_true {
        ("partial".to_string(), Some(true), "low".to_string())
    } else if target_not_reached_runs > 0 {
        ("no".to_string(), Some(false), "none".to_string())
    } else {
        ("unknown".to_string(), None, "none".to_string())
    };

    let target_executed = TargetExecutionDiagnostic {
        status: target_status,
        confidence,
        target_reached,
        target_name,
        target_not_reached_runs,
        target_entry,
        assertion_entry,
        causal_boundary_reached,
        valid_completion,
        first_blocker,
    };

    let threads = ThreadBoundaryDiagnostic {
        managed: managed_threads,
        adopted: adopted_callbacks_or_threads,
        unmanaged_or_ignored,
        unmanaged_names: unmanaged_names_set.into_iter().collect(),
    };

    let callbacks = CallbackDiagnostic {
        controlled: controlled_callbacks,
        uncontrolled: uncontrolled_callbacks,
    };

    let external_boundaries = ExternalBoundaryDiagnostic {
        hit: external_hit,
        skipped_or_unobserved: external_skipped,
        detect_external_io: any_detect_external_io,
        network_endpoints: network_endpoints_set.into_iter().collect(),
        subprocesses: subprocesses_set.into_iter().collect(),
    };

    let clock = ClockDiagnostic {
        virtual_clock_active: any_virtual_clock_flag,
        clock_jumps,
        clock_reads,
        virtual_time_ns: max_virtual_time_ns,
    };

    let is_python = records
        .iter()
        .any(|r| r.runtime == crate::schema::RuntimeKind::Python)
        || (records.is_empty()
            && capsule.is_some_and(|c| c.python_version.is_some() && c.jdk_version.is_none()));
    let runtime_version = records
        .iter()
        .map(|r| r.runtime_version.trim())
        .find(|s| !s.is_empty())
        .unwrap_or("unknown")
        .to_string();
    let classpath_hash = records
        .iter()
        .map(|r| r.inputs_hash.trim())
        .find(|s| !s.is_empty())
        .unwrap_or("unknown")
        .to_string();
    let os = std::env::consts::OS.to_string();
    let cpu_count = records
        .iter()
        .map(|r| r.virtual_cpus)
        .find(|&c| c > 0)
        .unwrap_or(DEFAULT_VIRTUAL_CPUS);

    let mut mismatches = Vec::new();
    let mut not_recorded_in_capsule: Vec<String> = Vec::new();
    let (capsule_provided, matched) = if let Some(cap) = capsule {
        if is_python {
            if cap.jdk_version.is_some() && cap.python_version.is_none() {
                mismatches.push("runtime: capsule=jvm current=python".to_string());
            } else if let Some(ref cap_py) = cap.python_version {
                if !cap_py.trim().is_empty() && cap_py.trim() != runtime_version {
                    mismatches.push(format!(
                        "pythonVersion: capsule={} current={}",
                        cap_py.trim(),
                        runtime_version
                    ));
                }
            }
        } else if cap.python_version.is_some() && cap.jdk_version.is_none() {
            mismatches.push("runtime: capsule=python current=jvm".to_string());
        } else if let Some(ref cap_jdk) = cap.jdk_version {
            if !cap_jdk.trim().is_empty() && cap_jdk.trim() != runtime_version {
                mismatches.push(format!(
                    "jdkVersion: capsule={} current={}",
                    cap_jdk.trim(),
                    runtime_version
                ));
            }
        }
        if let Some(ref cap_hash) = cap.classpath_hash {
            if !cap_hash.trim().is_empty() && cap_hash.trim() != classpath_hash {
                mismatches.push(format!(
                    "classpathHash: capsule={} current={}",
                    cap_hash.trim(),
                    classpath_hash
                ));
            }
        }
        if let Some(ref cap_os) = cap.os {
            let normalize = crate::capsule::normalize_os_name;
            if !cap_os.trim().is_empty() && normalize(cap_os) != normalize(&os) {
                mismatches.push(format!("os: capsule={} current={}", cap_os.trim(), os));
            }
        }
        if let Some(cap_cpus) = cap.cpu_count {
            if cap_cpus > 0 && cap_cpus != cpu_count {
                mismatches.push(format!(
                    "cpuCount: capsule={} current={}",
                    cap_cpus, cpu_count
                ));
            }
        }
        let recorded = |v: &Option<String>| v.as_deref().is_some_and(|s| !s.trim().is_empty());
        let rt_pair = if is_python {
            ("pythonVersion", recorded(&cap.python_version))
        } else {
            ("jdkVersion", recorded(&cap.jdk_version))
        };
        for (name, present) in [
            rt_pair,
            ("classpathHash", recorded(&cap.classpath_hash)),
            ("os", recorded(&cap.os)),
            ("cpuCount", cap.cpu_count.is_some_and(|c| c > 0)),
        ] {
            if !present {
                not_recorded_in_capsule.push(name.to_string());
            }
        }
        // Nothing comparable recorded: "matched" would be a claim nothing supports.
        (
            true,
            (!mismatches.is_empty() || not_recorded_in_capsule.len() < 4)
                .then_some(mismatches.is_empty()),
        )
    } else {
        (false, None)
    };

    let runtime = records
        .first()
        .map(|r| r.runtime)
        .or_else(|| is_python.then_some(crate::schema::RuntimeKind::Python));
    let environment = EnvironmentMatchDiagnostic {
        capsule_provided,
        matched,
        runtime,
        python_version: is_python.then(|| runtime_version.clone()),
        jdk_version: if is_python {
            "n/a".to_string()
        } else {
            runtime_version
        },
        classpath_hash,
        os,
        cpu_count,
        mismatches,
        not_recorded_in_capsule,
    };

    let distinct_schedules = distinct_hashes.len();
    let valid_runs = breakdown.valid_runs();
    let confidence_bound_95 = breakdown.confidence_bound_95(distinct_schedules);
    let schedule_diversity = ScheduleDiversityDiagnostic {
        distinct_schedules,
        zero_step_runs,
        valid_runs,
        confidence_bound_95,
        outcome_breakdown: *breakdown,
    };

    // Target class never loaded (not on the classpath): only classpath remedies can help, so they
    // lead `[target_executed]` and replace the generic top-level pointers below.
    let class_not_found = crate::triage::batch_class_not_found_target(records);
    let class_not_found_remedies: Vec<String> = class_not_found
        .as_ref()
        .map(|c| {
            let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
            c.remedies(target, &cwd)
        })
        .unwrap_or_default();
    let line1_next = if let Some(first) = class_not_found_remedies.first() {
        first.clone()
    } else if matches!(
        target_executed.status.as_str(),
        "no" | "blocked" | "partial" | "unknown"
    ) || target_executed.target_not_reached_runs > 0
    {
        format!("rewind triage -- {target}")
    } else {
        format!("rewind check --all-deterministic --seeds 200 -- {target}")
    };
    // `--preempt-on` is a Python-only (rewindpy) flag; never suggest it for a JVM target.
    let python = records
        .iter()
        .any(|r| r.runtime == crate::schema::RuntimeKind::Python);
    let preempt = if python { " --preempt-on line" } else { "" };
    let line2_next = if threads.unmanaged_or_ignored > 0 {
        format!("rewind check --fail-on-unmanaged{preempt} -- {target}")
    } else {
        format!("rewind check --unmanaged adopt{preempt} -- {target}")
    };
    let line3_next = if callbacks.uncontrolled > 0 {
        format!("rewind check --queue-delay-max-ms 200{preempt} -- {target}")
    } else {
        format!("rewind check{preempt} --seeds 20 -- {target}")
    };
    let line4_next = if !external_boundaries.detect_external_io
        || external_boundaries.skipped_or_unobserved > 0
    {
        format!("rewind check --detect-external-io --fail-on-external-io --seeds 1 -- {target}")
    } else {
        format!("rewind check --detect-port-leaks --port-isolation --seeds 1 -- {target}")
    };
    let line5_next = if !clock.virtual_clock_active || (clock.clock_reads > 0 && clock.clock_jumps == 0)
    {
        format!("rewind check --clock-chaos --seeds 50 -- {target}")
    } else {
        format!("rewind check --sleep-sweep -- {target}")
    };
    let line6_next = if environment.matched == Some(false) || !environment.capsule_provided {
        format!("rewind check --sweep-env -- {target}")
    } else {
        format!("rewind build verify inputs -- {target}")
    };
    let line7_next = if distinct_schedules <= 1 || valid_runs < 200 {
        format!("rewind check --all-deterministic --seeds 200 -- {target}")
    } else {
        format!("rewind check --strategy guided --seeds 100 -- {target}")
    };

    let stage_flags = format!(
        "targetEntry={}, assertionEntry={}, causalBoundaryReached={}, validCompletion={}",
        format_opt_stage_bool(target_executed.target_entry),
        format_opt_stage_bool(target_executed.assertion_entry),
        format_opt_stage_bool(target_executed.causal_boundary_reached),
        format_opt_stage_bool(target_executed.valid_completion),
    );
    let target_executed_summary = if let Some(ref b) = target_executed.first_blocker {
        format!(
            "status={}, confidence={}, targetReached={}, targetNotReachedRuns={}, {}, blocker=({})",
            target_executed.status,
            target_executed.confidence,
            format_opt_stage_bool(target_executed.target_reached),
            target_executed.target_not_reached_runs,
            stage_flags,
            format_blocker_summary(b)
        )
    } else {
        format!(
            "status={}, confidence={}, targetReached={}, targetNotReachedRuns={}, {}",
            target_executed.status,
            target_executed.confidence,
            format_opt_stage_bool(target_executed.target_reached),
            target_executed.target_not_reached_runs,
            stage_flags
        )
    };

    let mut diagnostics = vec![
        DiagnosticLine {
            key: "target_executed".to_string(),
            label: "Target executed".to_string(),
            summary: target_executed_summary,
            next: line1_next,
        },
        DiagnosticLine {
            key: "threads".to_string(),
            label: "Thread boundaries".to_string(),
            summary: format!(
                "managed={}, adopted={}, unmanagedOrIgnored={}",
                threads.managed, threads.adopted, threads.unmanaged_or_ignored
            ),
            next: line2_next,
        },
        DiagnosticLine {
            key: "callbacks".to_string(),
            label: "Async & callbacks".to_string(),
            summary: format!(
                "controlled={}, uncontrolled={}",
                callbacks.controlled, callbacks.uncontrolled
            ),
            next: line3_next,
        },
        DiagnosticLine {
            key: "external_boundaries".to_string(),
            label: "External boundaries".to_string(),
            summary: format!(
                "hit={}, skippedOrUnobserved={}, detectExternalIo={}",
                external_boundaries.hit,
                external_boundaries.skipped_or_unobserved,
                external_boundaries.detect_external_io
            ),
            next: line4_next,
        },
        DiagnosticLine {
            key: "clock".to_string(),
            label: "Virtual clock".to_string(),
            summary: format!(
                "active={}, clockJumps={}, clockReads={}, virtualTimeNs={}",
                clock.virtual_clock_active, clock.clock_jumps, clock.clock_reads, clock.virtual_time_ns
            ),
            next: line5_next,
        },
        DiagnosticLine {
            key: "environment".to_string(),
            label: "Environment match".to_string(),
            summary: if environment.capsule_provided {
                let mut s = format!(
                    "capsuleMatched={}, {}, os={}, cpus={}, mismatches={}",
                    environment.matched.map_or("not_compared".to_string(), |m| m.to_string()),
                    environment.runtime_version_label(),
                    environment.os,
                    environment.cpu_count,
                    environment.mismatches.len()
                );
                if !environment.not_recorded_in_capsule.is_empty() {
                    s.push_str(&format!(
                        ", not recorded in capsule: {}",
                        environment.not_recorded_in_capsule.join(", ")
                    ));
                }
                s
            } else {
                format!(
                    "no capsule provided; {}, os={}, cpus={}",
                    environment.runtime_version_label(), environment.os, environment.cpu_count
                )
            },
            next: line6_next,
        },
        DiagnosticLine {
            key: "schedule_diversity".to_string(),
            label: "Schedule diversity".to_string(),
            summary: format!(
                "distinctSchedules={}, validRuns={}, zeroStepRuns={}, ci95UpperBound={}",
                schedule_diversity.distinct_schedules,
                schedule_diversity.valid_runs,
                schedule_diversity.zero_step_runs,
                schedule_diversity
                    .confidence_bound_95
                    .map(|b| format!("{b:.4}"))
                    .unwrap_or_else(|| "n/a".to_string())
            ),
            next: line7_next,
        },
    ];

    if let Some(ref ft) = fault_telemetry {
        if ft.configured {
            let summary = if !ft.target_call_reached {
                format!(
                    "WARNING: targeted client call was never reached (targetCallReached={}, faultMatched={}, faultInjected={}); check fault rule authority/path or verify client invocation",
                    ft.target_call_reached, ft.fault_matched, ft.fault_injected
                )
            } else if !ft.fault_matched || !ft.fault_injected {
                format!(
                    "WARNING: targeted client call reached, but fault was not matched/injected (targetCallReached={}, faultMatched={}, faultInjected={}, matchedRules={}, observedCalls={}); check fault rule matcher/method/probability",
                    ft.target_call_reached,
                    ft.fault_matched,
                    ft.fault_injected,
                    ft.matched_rules.len(),
                    ft.observed_calls.len()
                )
            } else {
                format!(
                    "targetCallReached={}, faultMatched={}, faultInjected={}, matchedRules={}, observedCalls={}",
                    ft.target_call_reached,
                    ft.fault_matched,
                    ft.fault_injected,
                    ft.matched_rules.len(),
                    ft.observed_calls.len()
                )
            };
            let next = if !ft.target_call_reached || !ft.fault_matched || !ft.fault_injected {
                format!("rewind triage -- {target}")
            } else {
                format!("rewind check --all-deterministic --seeds 200 -- {target}")
            };
            diagnostics.push(DiagnosticLine {
                key: "fault_telemetry".to_string(),
                label: "Fault injection telemetry".to_string(),
                summary,
                next,
            });
        }
    }

    let target_call_reached_any = fault_telemetry
        .as_ref()
        .is_some_and(|ft| ft.target_call_reached);
    let mut prereq_corpus = String::new();
    let mut seen_log_hashes: HashSet<u64> = HashSet::new();
    for rec in records {
        if let Some(ref f) = rec.failure {
            if !f.message.is_empty() {
                prereq_corpus.push_str(&f.message);
                prereq_corpus.push('\n');
            }
        }
        if let Some(ref b) = rec.first_blocker {
            if !b.message.is_empty() {
                prereq_corpus.push_str(&b.message);
                prereq_corpus.push('\n');
            }
            if let Some(ex) = b.exception_type.as_deref() {
                if !ex.is_empty() {
                    prereq_corpus.push_str(ex);
                    prereq_corpus.push('\n');
                }
            }
        }
        if let Ok((_, run_dir)) = store.resolve_run(&rec.run_id) {
            for log_name in ["stderr.log", "stdout.log"] {
                if let Some(log_text) =
                    read_bounded_log(&run_dir.join(log_name), MAX_PREREQ_LOG_BYTES)
                {
                    let mut hasher = std::collections::hash_map::DefaultHasher::new();
                    log_text.hash(&mut hasher);
                    if seen_log_hashes.insert(hasher.finish()) {
                        prereq_corpus.push_str(&log_text);
                        prereq_corpus.push('\n');
                    }
                }
            }
        }
    }
    let missing_prerequisites = if !prereq_corpus.is_empty() {
        crate::prerequisites::detect_missing_prerequisites(&prereq_corpus, target_call_reached_any)
    } else {
        Vec::new()
    };
    if !missing_prerequisites.is_empty() {
        let kinds: Vec<String> = missing_prerequisites
            .iter()
            .map(|p| format!("{:?}({})", p.kind, p.service_hint))
            .collect();
        diagnostics.push(DiagnosticLine {
            key: "missing_prerequisites".to_string(),
            label: "External-service prerequisites".to_string(),
            summary: format!(
                "{} missing integration prerequisite(s) detected: {}",
                missing_prerequisites.len(),
                kinds.join(", ")
            ),
            next: "rewind check --help".to_string(),
        });
    }

    let mut next_commands = Vec::new();
    // Prioritize anomalous diagnostics first so `next_commands[0]` points directly to the biggest gap.
    if target_executed.status != "yes" || target_executed.target_not_reached_runs > 0 {
        push_unique(&mut next_commands, diagnostics[0].next.clone());
    }
    if fault_telemetry
        .as_ref()
        .is_some_and(|ft| ft.configured && (!ft.target_call_reached || !ft.fault_matched || !ft.fault_injected))
    {
        if let Some(ft_diag) = diagnostics.iter().find(|d| d.key == "fault_telemetry") {
            push_unique(&mut next_commands, ft_diag.next.clone());
        }
    }
    if threads.unmanaged_or_ignored > 0 {
        push_unique(&mut next_commands, diagnostics[1].next.clone());
    }
    if callbacks.uncontrolled > 0 {
        push_unique(&mut next_commands, diagnostics[2].next.clone());
    }
    if !external_boundaries.detect_external_io || external_boundaries.skipped_or_unobserved > 0 {
        push_unique(&mut next_commands, diagnostics[3].next.clone());
    }
    if environment.matched == Some(false) {
        push_unique(&mut next_commands, diagnostics[5].next.clone());
    }
    if !clock.virtual_clock_active || (clock.clock_reads > 0 && clock.clock_jumps == 0) {
        push_unique(&mut next_commands, diagnostics[4].next.clone());
    }
    for diag in &diagnostics {
        push_unique(&mut next_commands, diag.next.clone());
    }
    if !class_not_found_remedies.is_empty() {
        next_commands = class_not_found_remedies;
    }

    let mut issues = Vec::new();
    if let Some(ref c) = class_not_found {
        issues.push(c.hint());
    }
    if let Some(ref b) = target_executed.first_blocker {
        issues.push(format!(
            "execution blocked ({})",
            format_blocker_summary(b)
        ));
    } else if target_executed.status == "no" {
        issues.push("target was not reached".to_string());
    } else if target_executed.status == "blocked" {
        issues.push("target execution was blocked before valid completion".to_string());
    } else if target_executed.status == "partial" {
        issues.push("only target start was observed without verified execution steps".to_string());
    }
    if let Some(ref ft) = fault_telemetry {
        if ft.configured && !ft.target_call_reached {
            issues.push(
                "fault injection configured but targeted client call was never reached; check fault rule authority/path or verify client invocation"
                    .to_string(),
            );
        } else if ft.configured && (!ft.fault_matched || !ft.fault_injected) {
            issues.push(
                "fault injection configured and targeted client call reached, but fault was not matched/injected; check fault rule matcher/method/probability"
                    .to_string(),
            );
        }
    }
    if threads.unmanaged_or_ignored > 0 {
        issues.push(format!(
            "{} unmanaged/ignored thread(s)",
            threads.unmanaged_or_ignored
        ));
    }
    if callbacks.uncontrolled > 0 {
        issues.push(format!(
            "{} uncontrolled callback(s)",
            callbacks.uncontrolled
        ));
    }
    if !external_boundaries.detect_external_io {
        issues.push("external I/O detection disabled".to_string());
    }
    if environment.matched == Some(false) {
        issues.push(format!(
            "{} capsule environment mismatch(es)",
            environment.mismatches.len()
        ));
    }
    if distinct_schedules <= 1 && valid_runs > 0 {
        issues.push("only 1 distinct schedule observed".to_string());
    }
    let summary = if issues.is_empty() {
        format!(
            "Target executed across {valid_runs} valid run(s) and {distinct_schedules} distinct schedule(s) within Rewind's managed boundary."
        )
    } else {
        format!(
            "Potential blindspots/coverage gaps for '{target}': {}.",
            issues.join(", ")
        )
    };

    WhyNoReproReport {
        run_id: None,
        target: target.to_string(),
        summary,
        target_executed,
        threads,
        callbacks,
        external_boundaries,
        clock,
        environment,
        schedule_diversity,
        fault_telemetry,
        missing_prerequisites,
        diagnostics,
        next_commands,
        run_scope: None,
    }
}

impl RunScope {
    /// Human-readable scope lines printed under the `why-no-repro:` header.
    pub fn render_lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        if !self.matched_targets.is_empty() {
            lines.push(format!(
                "  note: --target matched {} distinct targets ({}); reporting on the target of the newest run only, pass a full target to choose another",
                self.matched_targets.len(),
                self.matched_targets.join(", ")
            ));
        }
        let basis = match self.rule.as_str() {
            "inputsHash" => format!(
                "newest run's inputsHash {}",
                self.inputs_hash.as_deref().unwrap_or("<none>")
            ),
            "batchWindow" => format!(
                "runs started within {}s before the newest run ({})",
                WHY_NO_REPRO_BATCH_WINDOW_SECS,
                self.newest_started_at_utc.as_deref().unwrap_or("?")
            ),
            _ => "all stored runs".to_string(),
        };
        let mut scope = format!(
            "  scope: {} run(s) considered ({basis}); {} older run(s) ignored",
            self.considered_runs, self.ignored_older_runs
        );
        if let Some(cmd) = &self.include_ignored {
            scope.push_str(&format!("; include them: {cmd}"));
        }
        lines.push(scope);
        lines
    }
}

fn parse_started_at(s: &str) -> Option<chrono::DateTime<chrono::FixedOffset>> {
    chrono::DateTime::parse_from_rfc3339(s.trim()).ok()
}

/// Order runs newest first by `startedAtUtc` (parsed when possible), ties broken by run id.
fn sort_newest_first(runs: &mut [RunRecord]) {
    // Total order: parsed time (unparsable timestamps sort as oldest), then the raw string.
    runs.sort_by(|a, b| {
        let key = |r: &RunRecord| (parse_started_at(&r.started_at_utc), r.started_at_utc.clone());
        key(b).cmp(&key(a)).then_with(|| a.run_id.cmp(&b.run_id))
    });
}

/// Keep the newest coherent group of `runs` (all of one target, sorted newest first); see
/// [`RunScope`] for the rule. Returns the kept runs and the scope description (without
/// `matched_targets`/`include_ignored`).
fn scope_runs(runs: Vec<RunRecord>, all_runs: bool) -> (Vec<RunRecord>, RunScope) {
    let total = runs.len();
    let Some(newest) = runs.first().cloned() else {
        return (runs, RunScope { rule: "allRuns".to_string(), ..RunScope::default() });
    };
    let newest_started = Some(newest.started_at_utc.clone()).filter(|s| !s.is_empty());
    if all_runs {
        let scope = RunScope {
            rule: "allRuns".to_string(),
            considered_runs: total,
            newest_started_at_utc: newest_started,
            ..RunScope::default()
        };
        return (runs, scope);
    }
    let hash = newest.inputs_hash.trim().to_string();
    let by_hash: Vec<RunRecord> = if hash.is_empty() {
        vec![newest.clone()]
    } else {
        runs.iter().filter(|r| r.inputs_hash.trim() == hash).cloned().collect()
    };
    let (kept, rule, inputs_hash) = if by_hash.len() >= 2 || total < 2 {
        (by_hash, "inputsHash", Some(hash).filter(|h| !h.is_empty()))
    } else if let Some(anchor) = parse_started_at(&newest.started_at_utc) {
        let floor = anchor - chrono::Duration::seconds(WHY_NO_REPRO_BATCH_WINDOW_SECS);
        let windowed: Vec<RunRecord> = runs
            .iter()
            .filter(|r| parse_started_at(&r.started_at_utc).is_some_and(|t| t >= floor))
            .cloned()
            .collect();
        (windowed, "batchWindow", None)
    } else {
        (by_hash, "inputsHash", Some(hash).filter(|h| !h.is_empty()))
    };
    let scope = RunScope {
        rule: rule.to_string(),
        considered_runs: kept.len(),
        ignored_older_runs: total - kept.len(),
        inputs_hash,
        newest_started_at_utc: newest_started,
        ..RunScope::default()
    };
    (kept, scope)
}

/// Inspect recorded runs in the store (by run ID/prefix or batch target filter) and produce
/// a [`WhyNoReproReport`]. A store-wide inspection is scoped to the newest coherent group of runs
/// (see [`RunScope`]); use [`inspect_why_no_repro_with`] with `all_runs = true` for every run.
pub fn inspect_why_no_repro(
    store_override: Option<&Path>,
    working_dir: Option<&Path>,
    run_id_or_prefix: Option<&str>,
    target_filter: Option<&str>,
    capsule_path: Option<&Path>,
) -> Result<WhyNoReproReport> {
    inspect_why_no_repro_with(
        store_override,
        working_dir,
        run_id_or_prefix,
        target_filter,
        capsule_path,
        false,
    )
}

/// [`inspect_why_no_repro`] with explicit run scoping: `all_runs = false` reports on the newest
/// coherent group of stored runs for the target, `true` on every stored run of that target.
/// A `target_filter` substring that matches several distinct targets reports on the target of the
/// newest matching run (an exact match wins) and lists the others in `runScope.matchedTargets`.
pub fn inspect_why_no_repro_with(
    store_override: Option<&Path>,
    working_dir: Option<&Path>,
    run_id_or_prefix: Option<&str>,
    target_filter: Option<&str>,
    capsule_path: Option<&Path>,
    all_runs: bool,
) -> Result<WhyNoReproReport> {
    let capsule = match capsule_path {
        Some(path) => Some(CapsuleSnapshot::read_from_file(path)?),
        None => None,
    };

    if let Some(rid) = run_id_or_prefix {
        let (store, rec, _run_dir, _store_dir) =
            resolve_store_for_run(rid, store_override, working_dir)?;
        return Ok(build_why_no_repro_for_run(&store, &rec, capsule.as_ref()));
    }

    let ls = list_runs_across_stores(store_override, working_dir, None, target_filter, 0)?;
    if ls.runs.is_empty() {
        bail!(
            "no matching runs found in store {}",
            ls.primary_store_dir.display()
        );
    }

    let store = RunStore::new(ls.primary_store_dir);
    let mut runs = ls.runs;
    sort_newest_first(&mut runs);
    let distinct_targets: BTreeSet<String> = runs.iter().map(|r| r.target.clone()).collect();
    // One target per report: an exact `--target` match wins, otherwise the newest run's target.
    let exact = target_filter.filter(|f| distinct_targets.contains(*f));
    let full_target = exact
        .map(str::to_string)
        .unwrap_or_else(|| runs[0].target.clone());
    let ambiguous = target_filter.is_some() && exact.is_none() && distinct_targets.len() > 1;
    // Keep the caller's spelling when it selected exactly one target (pointers stay as typed).
    let target = match target_filter {
        Some(f) if !ambiguous => f.to_string(),
        _ => full_target.clone(),
    };
    let target_runs: Vec<RunRecord> = runs.into_iter().filter(|r| r.target == full_target).collect();
    let (filtered, mut scope) = scope_runs(target_runs, all_runs);
    if ambiguous {
        scope.matched_targets = distinct_targets.into_iter().collect();
    }
    if scope.ignored_older_runs > 0 {
        scope.include_ignored = Some(format!(
            "rewind inspect why-no-repro --target {} --all-runs",
            crate::why_failed::shell_quote(&full_target)
        ));
    }
    let breakdown = OutcomeBreakdown::from_records(&filtered);
    let mut report =
        build_why_no_repro_from_batch(&store, &filtered, &breakdown, &target, capsule.as_ref());
    if let Some(cmd) = &scope.include_ignored {
        report.next_commands.push(cmd.clone());
    }
    report.run_scope = Some(scope);
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::{compute_event_hash, serialize_events};
    use crate::schema::{
        PerturbationConfig, RunStatus, RuntimeKind, StrategyKind, DEFAULT_LOCALE, DEFAULT_TIMEZONE,
    };
    use std::collections::{BTreeMap, BTreeSet};
    use tempfile::tempdir;

    fn make_record(run_id: &str, seed: u64, status: RunStatus, steps: u64, hash: &str) -> RunRecord {
        RunRecord {
            format_version: 1,
            run_id: run_id.to_string(),
            runtime: RuntimeKind::Jvm,
            runtime_version: "21.0.5".to_string(),
            target: "com.acme.RaceTest#testTransfer".to_string(),
            command: vec!["java".to_string()],
            inputs_hash: "sha256:inputs01".to_string(),
            strategy: StrategyKind::Pct,
            seed,
            depth: 3,
            max_steps: 1000,
            timeout_virtual_ns: 30_000_000_000,
            parent_run_id: None,
            fork_from_step: None,
            status,
            exit_code: if status.is_pass() { 0 } else { 1 },
            steps,
            virtual_time_ns: steps * 1_000_000,
            event_count: steps + 1,
            event_hash: hash.to_string(),
            failure: None,
            started_at_utc: "2026-12-10T00:00:00Z".to_string(),
            duration_ms: 12,
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            granularity: "full".to_string(),
            virtual_cpus: DEFAULT_VIRTUAL_CPUS,
            timezone: DEFAULT_TIMEZONE.to_string(),
            locale: DEFAULT_LOCALE.to_string(),
            replayable: Some(true),
            unmanaged_threads_observed: None,
            unmanaged_thread_names: None,
            target_reached: None,
            target_name: None,
            target_entry: None,
            assertion_entry: None,
            causal_boundary_reached: None,
            valid_completion: None,
            first_blocker: None,
            fault_telemetry: None,
            perturbation_induced: None,
            perturbation_kind: None,
            signature_matched: None,
            matched_signature: None,
            perturbations: PerturbationConfig::default(),
        }
    }

    fn make_ev(step: u64, tid: &str, kind: EventKind, op: &str, res: &str, detail: &str) -> CanonicalEvent {
        CanonicalEvent {
            step,
            t: step * 100,
            tid: tid.to_string(),
            kind,
            op: op.to_string(),
            loc: "App.java:10".to_string(),
            res: res.to_string(),
            detail: detail.to_string(),
        }
    }

    fn write_run_with_artifacts(
        store: &RunStore,
        rec: &RunRecord,
        events: &[CanonicalEvent],
        manifest: Option<&InputManifest>,
    ) {
        let dir = store.root().join(&rec.run_id);
        fs::create_dir_all(&dir).unwrap();
        let bytes = serialize_events(events).unwrap();
        fs::write(dir.join("events.jsonl"), &bytes).unwrap();
        let mut stored_rec = rec.clone();
        if stored_rec.event_hash.is_empty() {
            stored_rec.event_hash = compute_event_hash(&bytes);
        }
        store.write_run_record(&dir, &stored_rec).unwrap();
        if let Some(m) = manifest {
            m.write_to_file(&dir.join("manifest.json")).unwrap();
        }
    }

    #[test]
    fn why_no_repro_class_not_found_leads_with_classpath_remedies_and_prints_plain_bools() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let mut rec = make_record("run_cnf_01", 0, RunStatus::Fail, 0, "sha256:cnf");
        rec.target = "com.example.NopeTest#x".to_string();
        rec.target_reached = Some(false);
        rec.first_blocker = Some(BlockerInfo {
            phase: "setup".to_string(),
            class_name: Some("com.example.NopeTest".to_string()),
            exception_type: Some("java.lang.ClassNotFoundException".to_string()),
            message: "com.example.NopeTest".to_string(),
            stack_top: None,
        });
        let report = build_why_no_repro_for_run(&store, &rec, None);

        let te = &report.diagnostics[0];
        assert_eq!(te.key, "target_executed");
        assert!(te.summary.contains("targetReached=false"), "{}", te.summary);
        assert!(!te.summary.contains("Some("), "{}", te.summary);
        assert!(te.next.contains("Compile the test classes"), "{}", te.next);
        assert!(report.summary.contains("target class com.example.NopeTest is not on the resolved classpath"));

        assert!(report.next_commands[0].contains("Compile the test classes"));
        assert_eq!(
            report.next_commands.last().map(String::as_str),
            Some("rewind triage -- com.example.NopeTest#x")
        );
        assert!(!report
            .next_commands
            .iter()
            .any(|c| c.contains("--clock-chaos") || c.contains("sweep-env") || c.contains("--seeds 200")));
        // Per-diagnostic lines keep their own pointers.
        assert!(report.diagnostics.iter().any(|d| d.next.contains("sweep-env")));
        assert!(report.render_control_footer().last().unwrap().starts_with("next: Compile the test classes"));
    }

    #[test]
    fn why_no_repro_extracts_all_seven_fields_and_capsule_match_and_mismatch() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));

        let mut rec = make_record("run_ok_01", 1, RunStatus::Pass, 5, "sha256:sched1");
        rec.detect_external_io = true;
        rec.target_reached = Some(true);
        rec.target_name = Some("testTransfer".to_string());
        rec.unmanaged_threads_observed = Some(1);
        rec.unmanaged_thread_names = Some(vec!["ForkJoinPool-1-worker-1".to_string()]);

        let events = vec![
            make_ev(0, "T0", EventKind::RunStart, "start", "", ""),
            make_ev(1, "T0", EventKind::ThreadStart, "adopt_thread", "", "adopted worker"),
            make_ev(2, "T1", EventKind::Step, "CompletableFuture.thenApply", "f1", "callback"),
            make_ev(3, "unmanaged:async-cb", EventKind::Unmanaged, "uncontrolled_callback", "cb1", "async timer"),
            make_ev(4, "T1", EventKind::ClockJump, "clock.jump", "", "+1000ns"),
            make_ev(5, "T0", EventKind::ExternalIo, "socket.connect", "127.0.0.1:8080", ""),
        ];

        let mut manifest = InputManifest::new();
        manifest.clock_reads = 7;
        let mut endpoints = BTreeSet::new();
        endpoints.insert("127.0.0.1:8080".to_string());
        manifest.network_endpoints = endpoints;
        let mut subs = BTreeSet::new();
        subs.insert("curl --version".to_string());
        manifest.subprocesses = subs;
        let mut caps = BTreeMap::new();
        caps.insert("uncontrolled_callback".to_string(), "detected".to_string());
        manifest.capabilities = caps;

        write_run_with_artifacts(&store, &rec, &events, Some(&manifest));

        let matching_capsule = CapsuleSnapshot {
            jdk_version: Some("21.0.5".to_string()),
            python_version: None,
            classpath_hash: Some("sha256:inputs01".to_string()),
            os: Some(std::env::consts::OS.to_string()),
            cpu_count: Some(DEFAULT_VIRTUAL_CPUS),
        };
        let report_match = build_why_no_repro_for_run(&store, &rec, Some(&matching_capsule));

        assert_eq!(report_match.diagnostics.len(), 7);
        assert!(report_match.diagnostics.iter().all(|d| !d.next.is_empty()));
        assert_eq!(report_match.target_executed.status, "yes");
        assert_eq!(report_match.target_executed.target_reached, Some(true));
        assert_eq!(report_match.target_executed.target_name.as_deref(), Some("testTransfer"));
        assert_eq!(report_match.threads.managed, 2);
        assert_eq!(report_match.threads.adopted, 1);
        assert_eq!(report_match.threads.unmanaged_or_ignored, 1);
        assert!(report_match.threads.unmanaged_names.contains(&"ForkJoinPool-1-worker-1".to_string()));
        assert!(report_match.threads.unmanaged_names.contains(&"async-cb".to_string()));
        assert_eq!(report_match.callbacks.controlled, 1);
        assert_eq!(report_match.callbacks.uncontrolled, 2);
        assert_eq!(report_match.external_boundaries.hit, 3);
        assert_eq!(report_match.external_boundaries.skipped_or_unobserved, 2);
        assert!(report_match.external_boundaries.detect_external_io);
        assert!(report_match.clock.virtual_clock_active);
        assert_eq!(report_match.clock.clock_jumps, 1);
        assert_eq!(report_match.clock.clock_reads, 7);
        assert!(report_match.environment.capsule_provided);
        assert_eq!(report_match.environment.matched, Some(true));
        assert!(report_match.environment.mismatches.is_empty());
        assert_eq!(report_match.schedule_diversity.distinct_schedules, 1);
        assert_eq!(report_match.schedule_diversity.valid_runs, 1);
        assert!(report_match.schedule_diversity.confidence_bound_95.is_none());

        let footer_match = report_match.render_control_footer();
        assert!((2..=4).contains(&footer_match.len()), "footer len={}", footer_match.len());
        assert!(footer_match.iter().any(|l| l.starts_with("next: ")));

        let mismatch_capsule_path = dir.path().join("capsule.json");
        fs::write(
            &mismatch_capsule_path,
            r#"{"javaVersion":"17.0.9","inputsHash":"sha256:other","osName":"plan9","cpus":8}"#,
        )
        .unwrap();

        let report_mismatch = inspect_why_no_repro(
            Some(store.root()),
            None,
            Some("run_ok_01"),
            None,
            Some(&mismatch_capsule_path),
        )
        .unwrap();
        assert_eq!(report_mismatch.environment.matched, Some(false));
        assert_eq!(report_mismatch.environment.mismatches.len(), 4);
        let footer_mismatch = report_mismatch.render_control_footer();
        assert!((2..=4).contains(&footer_mismatch.len()));
        assert!(footer_mismatch.iter().any(|l| l.contains("capsule: mismatch")));
        let human = report_mismatch.render_human_lines();
        assert_eq!(human.len(), 8);
    }

    #[test]
    fn why_no_repro_reports_target_not_reached_and_zero_step_diversity() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));

        let mut r1 = make_record("nr_01", 1, RunStatus::Fail, 0, "");
        r1.target_reached = Some(false);
        let mut r2 = make_record("nr_02", 2, RunStatus::Pass, 0, "");
        r2.target_reached = Some(false);
        write_run_with_artifacts(&store, &r1, &[], None);
        write_run_with_artifacts(&store, &r2, &[], None);

        let records = vec![r1, r2];
        let breakdown = OutcomeBreakdown::from_records(&records);
        let report = build_why_no_repro_from_batch(
            &store,
            &records,
            &breakdown,
            "com.acme.RaceTest#testTransfer",
            None,
        );

        assert_eq!(report.diagnostics.len(), 7);
        assert_eq!(report.target_executed.status, "no");
        assert_eq!(report.target_executed.target_reached, Some(false));
        assert_eq!(report.target_executed.target_not_reached_runs, 2);
        assert_eq!(report.schedule_diversity.distinct_schedules, 0);
        assert_eq!(report.schedule_diversity.zero_step_runs, 2);
        assert_eq!(report.schedule_diversity.valid_runs, 0);
        assert_eq!(report.schedule_diversity.confidence_bound_95, None);
        assert!(!report.clock.virtual_clock_active);

        let footer = report.render_control_footer();
        assert!((2..=4).contains(&footer.len()));
        assert!(footer[0].contains("target_executed=no"));
    }

    #[test]
    fn why_no_repro_target_start_only_with_target_reached_true_is_low_confidence() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));

        let mut r_zero = make_record("low_zero", 1, RunStatus::Pass, 0, "sha256:z");
        r_zero.target_reached = Some(true);
        write_run_with_artifacts(&store, &r_zero, &[], None);
        let rep_zero = build_why_no_repro_for_run(&store, &r_zero, None);
        assert_eq!(rep_zero.target_executed.status, "partial");
        assert_eq!(rep_zero.target_executed.confidence, "low");

        let mut r_start_only = make_record("low_start", 2, RunStatus::Pass, 1, "sha256:s");
        r_start_only.target_reached = Some(true);
        let events = vec![
            make_ev(0, "T0", EventKind::RunStart, "start", "", ""),
            make_ev(0, "T0", EventKind::Step, "TARGET_START", "", "targetKind=junit5"),
            make_ev(1, "T0", EventKind::RunEnd, "end", "", ""),
        ];
        write_run_with_artifacts(&store, &r_start_only, &events, None);
        let rep_start = build_why_no_repro_for_run(&store, &r_start_only, None);
        assert_eq!(rep_start.target_executed.status, "partial");
        assert_eq!(rep_start.target_executed.confidence, "low");
        assert_ne!(rep_start.target_executed.confidence, "high");
    }

    #[test]
    fn why_no_repro_reports_blocker_details_when_first_blocker_present() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));

        let mut rec = make_record("blk_01", 1, RunStatus::Error, 0, "");
        rec.valid_completion = Some(false);
        rec.first_blocker = Some(BlockerInfo {
            phase: "clinit".to_string(),
            class_name: Some("com.example.Broken".to_string()),
            exception_type: Some("java.lang.ExceptionInInitializerError".to_string()),
            message: "static init failed".to_string(),
            stack_top: Some("Broken.java:12".to_string()),
        });
        write_run_with_artifacts(&store, &rec, &[], None);

        let report = build_why_no_repro_for_run(&store, &rec, None);
        assert_eq!(report.target_executed.status, "blocked");
        assert_eq!(report.target_executed.confidence, "none");
        assert_eq!(report.target_executed.valid_completion, Some(false));
        assert!(report.target_executed.first_blocker.is_some());
        assert!(report.diagnostics[0].summary.contains("clinit"));
        assert!(report.diagnostics[0].summary.contains("com.example.Broken"));
        assert!(report.diagnostics[0].summary.contains("ExceptionInInitializerError"));
        assert!(report.diagnostics[0].summary.contains("static init failed"));
        assert!(report.summary.contains("clinit"));
        assert!(report.summary.contains("com.example.Broken"));

        let footer = report.render_control_footer();
        assert!(footer
            .iter()
            .any(|l| l.contains("blocker:") && l.contains("clinit") && l.contains("com.example.Broken")));
    }

    #[test]
    fn why_no_repro_grants_high_confidence_only_with_full_evidence() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));

        let mut rec = make_record("high_01", 1, RunStatus::Pass, 4, "sha256:h1");
        rec.target_reached = Some(true);
        rec.target_entry = Some(true);
        rec.assertion_entry = Some(true);
        rec.causal_boundary_reached = Some(true);
        rec.valid_completion = Some(true);
        let events = vec![
            make_ev(0, "T0", EventKind::RunStart, "start", "", ""),
            make_ev(0, "T0", EventKind::Step, "TARGET_START", "", ""),
            make_ev(1, "T0", EventKind::ThreadCreate, "thread.start", "T1", ""),
            make_ev(2, "T1", EventKind::SyncAcquire, "lock.acquire", "L1", ""),
            make_ev(3, "T0", EventKind::Step, "ASSERTION_ENTRY", "", ""),
            make_ev(4, "T0", EventKind::RunEnd, "end", "", ""),
        ];
        write_run_with_artifacts(&store, &rec, &events, None);

        let report = build_why_no_repro_for_run(&store, &rec, None);
        assert_eq!(report.target_executed.status, "yes");
        assert_eq!(report.target_executed.confidence, "high");
        assert_eq!(report.target_executed.target_entry, Some(true));
        assert_eq!(report.target_executed.assertion_entry, Some(true));
        assert_eq!(report.target_executed.causal_boundary_reached, Some(true));
        assert_eq!(report.target_executed.valid_completion, Some(true));
    }

    #[test]
    fn why_no_repro_warns_when_fault_injection_target_call_not_reached() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));

        let mut rec = make_record("ft_01", 1, RunStatus::Pass, 3, "sha256:ft1");
        rec.target_reached = Some(true);
        rec.target_entry = Some(true);
        rec.valid_completion = Some(true);
        rec.causal_boundary_reached = Some(true);
        rec.fault_telemetry = Some(FaultTelemetry {
            configured: true,
            target_call_reached: false,
            fault_matched: false,
            fault_injected: false,
            matched_rules: Vec::new(),
            observed_calls: vec!["http://other.local/health".to_string()],
            ..Default::default()
        });
        let events = vec![
            make_ev(0, "T0", EventKind::RunStart, "start", "", ""),
            make_ev(1, "T0", EventKind::Step, "line", "", ""),
            make_ev(2, "T1", EventKind::Step, "line", "", ""),
            make_ev(3, "T0", EventKind::RunEnd, "end", "", ""),
        ];
        write_run_with_artifacts(&store, &rec, &events, None);

        let report = build_why_no_repro_for_run(&store, &rec, None);
        let ft = report.fault_telemetry.as_ref().expect("fault_telemetry");
        assert!(ft.configured);
        assert!(!ft.target_call_reached);
        assert_eq!(
            ft.observed_calls,
            vec!["http://other.local/health".to_string()]
        );

        let ft_diag = report
            .diagnostics
            .iter()
            .find(|d| d.key == "fault_telemetry")
            .expect("fault_telemetry diagnostic line");
        assert!(ft_diag.summary.contains("never reached"));
        assert!(report.summary.contains("never reached"));

        let footer = report.render_control_footer();
        assert!(footer.iter().any(|l| l.contains("never reached")));
    }

    #[test]
    fn why_no_repro_summary_includes_stage_booleans() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));

        let mut rec = make_record("stage_01", 1, RunStatus::Pass, 4, "sha256:st1");
        rec.target_reached = Some(true);
        rec.target_entry = Some(true);
        rec.assertion_entry = Some(false);
        rec.causal_boundary_reached = Some(true);
        rec.valid_completion = Some(true);
        write_run_with_artifacts(&store, &rec, &[], None);

        let report = build_why_no_repro_for_run(&store, &rec, None);
        let summary = &report.diagnostics[0].summary;
        assert!(summary.contains("targetEntry=true"), "summary={summary}");
        assert!(summary.contains("assertionEntry=false"), "summary={summary}");
        assert!(
            summary.contains("causalBoundaryReached=true"),
            "summary={summary}"
        );
        assert!(
            summary.contains("validCompletion=true"),
            "summary={summary}"
        );
    }

    #[test]
    fn why_no_repro_footer_renders_missing_prerequisites_when_present() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));

        let mut rec = make_record("prereq_footer_01", 1, RunStatus::Fail, 1, "sha256:pf1");
        rec.failure = Some(crate::schema::FailureInfo {
            kind: "UnknownHostException".to_string(),
            message: "java.net.UnknownHostException: consul.internal:8500".to_string(),
            step: Some(1),
            thread: Some("T0".to_string()),
            location: None,
            deadlock: None,
            divergence: None,
        });
        write_run_with_artifacts(&store, &rec, &[], None);

        let report = build_why_no_repro_for_run(&store, &rec, None);
        assert!(!report.missing_prerequisites.is_empty());
        let footer = report.render_control_footer();
        assert!(
            footer
                .iter()
                .any(|l| l.starts_with("missing_prerequisites: ") && l.contains("consul.internal")),
            "footer={footer:?}"
        );
    }

    #[test]
    fn inspect_why_no_repro_detects_missing_prerequisite_from_run_logs() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));

        let rec = make_record("prereq_log_01", 1, RunStatus::Error, 0, "");
        write_run_with_artifacts(&store, &rec, &[], None);
        let run_dir = store.root().join("prereq_log_01");
        fs::write(
            run_dir.join("stderr.log"),
            "Caused by: org.postgresql.util.PSQLException: Connection to postgres.local:5432 refused\n",
        )
        .unwrap();

        let report = inspect_why_no_repro(
            Some(store.root()),
            None,
            Some("prereq_log_01"),
            None,
            None,
        )
        .unwrap();
        assert!(
            report
                .missing_prerequisites
                .iter()
                .any(|p| p.kind == crate::prerequisites::PrerequisiteKind::Database
                    && p.service_hint.contains("postgres.local:5432")),
            "missing_prerequisites={:?}",
            report.missing_prerequisites
        );

        // Also verify stdout.log scanning in batch mode (no run_id filter).
        let rec2 = make_record("prereq_log_02", 2, RunStatus::Error, 0, "");
        write_run_with_artifacts(&store, &rec2, &[], None);
        let run_dir2 = store.root().join("prereq_log_02");
        fs::write(
            run_dir2.join("stdout.log"),
            "Failed to connect to Kafka broker kafka.internal:9092\n",
        )
        .unwrap();

        let batch_report = inspect_why_no_repro(
            Some(store.root()),
            None,
            None,
            Some("com.acme.RaceTest#testTransfer"),
            None,
        )
        .unwrap();
        assert!(
            batch_report
                .missing_prerequisites
                .iter()
                .any(|p| p.kind == crate::prerequisites::PrerequisiteKind::MessageBroker),
            "missing_prerequisites={:?}",
            batch_report.missing_prerequisites
        );
    }

    #[test]
    fn nested_capsule_prefers_first_launch_inputs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("capsule-v1.json");
        fs::write(&path, r#"{"environment":{"jdkVersion":"21","osName":"Linux","availableProcessors":6},
            "testLaunches":[{"classpath":[{"path":"app.jar"}],"inputsHash":"first"},{"inputsHash":"second"}]}"#).unwrap();
        let snap = CapsuleSnapshot::read_from_file(&path).unwrap();
        assert_eq!(snap.jdk_version.as_deref(), Some("21"));
        assert_eq!(snap.os.as_deref(), Some("Linux"));
        assert_eq!(snap.cpu_count, Some(6));
        assert_eq!(snap.classpath_hash.as_deref(), Some("first"));
        let cp: CapsuleSnapshot = serde_json::from_str(
            r#"{"environment":{"cpus":2},"testLaunches":[{"classpath":["a.jar"]}]}"#
        ).unwrap();
        assert_eq!(cp.cpu_count, Some(2));
        assert!(cp.classpath_hash.unwrap().starts_with("sha256:"));
    }

    #[test]
    fn why_no_repro_capsule_snapshot_reads_v2_bazel_and_v1_host_and_reports_not_recorded() {
        use crate::capsule_v2::CapsuleV2;
        let dir = tempdir().unwrap();

        // Binary capsule-v2 from `import-failure`: env from the anchor's sys-prop table.
        let mut v2 = CapsuleV2::default();
        v2.failure_anchor.target_id = "com.acme.FooTest#bar".into();
        v2.env_file_table.sys_props.insert("java.version".into(), "17.0.9".into());
        v2.env_file_table.sys_props.insert("os.name".into(), "Linux".into());
        let v2_path = dir.path().join("cap.bin");
        fs::write(&v2_path, v2.encode_binary()).unwrap();
        let snap = CapsuleSnapshot::read_from_file(&v2_path).unwrap();
        assert_eq!(snap.jdk_version.as_deref(), Some("17.0.9"));
        assert_eq!(snap.os.as_deref(), Some("Linux"));
        assert_eq!((snap.cpu_count, snap.classpath_hash.as_deref()), (None, None));

        let store = RunStore::new(dir.path().join("runs"));
        let rec = make_record("run_v2cap_01", 0, RunStatus::Pass, 10, "sha256:a");
        let report = build_why_no_repro_for_run(&store, &rec, Some(&snap));
        let env = &report.environment;
        assert!(env.capsule_provided);
        assert_eq!(env.not_recorded_in_capsule, vec!["classpathHash", "cpuCount"]);
        let footer = report.render_control_footer().join("\n");
        assert!(footer.contains("not recorded in capsule: classpathHash, cpuCount"), "{footer}");
        let diag = report.diagnostics.iter().find(|d| d.key == "environment").unwrap();
        assert!(diag.summary.contains("not recorded in capsule"), "{}", diag.summary);

        // Bazel capsule records no comparable environment: never claims "matched".
        let bz_path = dir.path().join("bz.json");
        fs::write(&bz_path, serde_json::json!({
            "schemaVersion": "rewind-bazel-capsule/v1", "timestampUtc": "t", "testTarget": "//a:t",
            "testWorkspace": null, "runtime": "jvm", "seed": 0, "strategy": "pct", "exitCode": 1,
            "program": "java", "args": [], "injectedArgs": [], "envKeys": [], "redactedEnv": {},
            "stdoutExcerpt": "", "stderrExcerpt": "", "reproduceCommand": ""
        }).to_string()).unwrap();
        let bz = CapsuleSnapshot::read_from_file(&bz_path).unwrap();
        assert_eq!(bz, CapsuleSnapshot::default());
        let report = build_why_no_repro_for_run(&store, &rec, Some(&bz));
        assert_eq!(report.environment.matched, None);
        assert!(report
            .render_control_footer()
            .iter()
            .any(|l| l.contains("capsule: not compared")));

        // rewind-capsule/v1 host block feeds the snapshot.
        let v1_path = dir.path().join("v1.json");
        fs::write(&v1_path, r#"{"schemaVersion":"rewind-capsule/v1","createdAt":"t",
            "host":{"os":"Mac OS X","availableProcessors":8,"jvmVersion":"21.0.1"}}"#).unwrap();
        let v1 = CapsuleSnapshot::read_from_file(&v1_path).unwrap();
        assert_eq!(v1.jdk_version.as_deref(), Some("21.0.1"));
        assert_eq!(v1.os.as_deref(), Some("Mac OS X"));
        assert_eq!(v1.cpu_count, Some(8));

        // Garbage: error names the accepted formats, never a UTF-8 decode error.
        let junk = dir.path().join("junk.bin");
        fs::write(&junk, [0xffu8, 0x00, 0x9c, 0x10]).unwrap();
        let err = format!("{:#}", CapsuleSnapshot::read_from_file(&junk).unwrap_err());
        assert!(err.contains("accepted formats") && !err.contains("UTF-8"), "{err}");
    }

    fn cnf_record(run_id: &str, started: &str) -> RunRecord {
        let mut rec = make_record(run_id, 0, RunStatus::Fail, 0, "");
        rec.inputs_hash = "sha256:uncompiled".to_string();
        rec.started_at_utc = started.to_string();
        rec.target_reached = Some(false);
        rec.first_blocker = Some(BlockerInfo {
            phase: "setup".to_string(),
            class_name: Some("com.acme.RaceTest".to_string()),
            exception_type: Some("java.lang.ClassNotFoundException".to_string()),
            message: "com.acme.RaceTest".to_string(),
            stack_top: None,
        });
        rec
    }

    fn valid_pass_record(run_id: &str, seed: u64, started: &str, inputs: &str) -> RunRecord {
        let mut rec = make_record(run_id, seed, RunStatus::Pass, 5, &format!("sha256:sched{seed}"));
        rec.inputs_hash = inputs.to_string();
        rec.started_at_utc = started.to_string();
        rec.target_reached = Some(true);
        rec.target_entry = Some(true);
        rec
    }

    #[test]
    fn why_no_repro_scopes_to_newest_inputs_hash_and_counts_ignored_older_runs() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        for rec in [
            cnf_record("cnf_01", "2026-12-10T09:20:09.551105+00:00"),
            cnf_record("cnf_02", "2026-12-10T09:20:10.065778+00:00"),
            valid_pass_record("pass_01", 1, "2026-12-10T09:21:32.756517+00:00", "sha256:compiled"),
            valid_pass_record("pass_02", 2, "2026-12-10T09:21:37.024361+00:00", "sha256:compiled"),
        ] {
            write_run_with_artifacts(&store, &rec, &[], None);
        }

        let report = inspect_why_no_repro(Some(store.root()), None, None, Some("testTransfer"), None)
            .unwrap();
        let scope = report.run_scope.clone().expect("batch inspection reports its scope");
        assert_eq!(scope.rule, "inputsHash");
        assert_eq!(scope.considered_runs, 2);
        assert_eq!(scope.ignored_older_runs, 2);
        assert_eq!(scope.inputs_hash.as_deref(), Some("sha256:compiled"));
        assert!(scope.matched_targets.is_empty());
        assert_eq!(report.target, "testTransfer");
        assert_eq!(report.target_executed.status, "yes");
        assert_eq!(report.target_executed.target_not_reached_runs, 0);
        assert!(report.target_executed.first_blocker.is_none());
        assert_eq!(report.schedule_diversity.valid_runs, 2);
        assert!(!report.summary.contains("ClassNotFoundException"), "{}", report.summary);
        let include = "rewind inspect why-no-repro --target 'com.acme.RaceTest#testTransfer' --all-runs";
        assert_eq!(scope.include_ignored.as_deref(), Some(include));
        assert!(report.next_commands.iter().any(|c| c == include));
        let human = report.render_human_lines();
        assert!(
            human[1].contains("scope: 2 run(s) considered") && human[1].contains("2 older run(s) ignored"),
            "{human:?}"
        );
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["runScope"]["ignoredOlderRuns"], 2);
        assert_eq!(json["runScope"]["consideredRuns"], 2);

        // --all-runs: every stored run of the target, as before the scoping existed.
        let all = inspect_why_no_repro_with(
            Some(store.root()),
            None,
            None,
            Some("testTransfer"),
            None,
            true,
        )
        .unwrap();
        let all_scope = all.run_scope.clone().unwrap();
        assert_eq!(all_scope.rule, "allRuns");
        assert_eq!(all_scope.considered_runs, 4);
        assert_eq!(all_scope.ignored_older_runs, 0);
        assert!(all_scope.include_ignored.is_none());
        assert_eq!(all.target_executed.target_not_reached_runs, 2);
        assert!(all.target_executed.first_blocker.is_some());
        assert!(all.summary.contains("ClassNotFoundException"), "{}", all.summary);
    }

    #[test]
    fn why_no_repro_falls_back_to_batch_window_when_every_run_has_a_distinct_inputs_hash() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        for rec in [
            valid_pass_record("old_01", 1, "2026-12-09T09:00:00Z", "sha256:a"),
            valid_pass_record("new_01", 2, "2026-12-10T09:00:00Z", "sha256:b"),
            valid_pass_record("new_02", 3, "2026-12-10T09:09:59Z", "sha256:c"),
        ] {
            write_run_with_artifacts(&store, &rec, &[], None);
        }
        let report = inspect_why_no_repro(Some(store.root()), None, None, Some("RaceTest"), None)
            .unwrap();
        let scope = report.run_scope.unwrap();
        assert_eq!(scope.rule, "batchWindow");
        assert_eq!(scope.considered_runs, 2);
        assert_eq!(scope.ignored_older_runs, 1);
        assert_eq!(scope.newest_started_at_utc.as_deref(), Some("2026-12-10T09:09:59Z"));
        assert_eq!(report.schedule_diversity.valid_runs, 2);
    }

    #[test]
    fn why_no_repro_ambiguous_target_substring_reports_newest_target_and_lists_matches() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let mut older = valid_pass_record("a_01", 1, "2026-12-10T09:00:00Z", "sha256:x");
        older.target = "com.acme.RaceTest#testA".to_string();
        let mut newer = valid_pass_record("b_01", 2, "2026-12-10T10:00:00Z", "sha256:x");
        newer.target = "com.acme.RaceTest#testAB".to_string();
        write_run_with_artifacts(&store, &older, &[], None);
        write_run_with_artifacts(&store, &newer, &[], None);

        let report = inspect_why_no_repro(
            Some(store.root()),
            None,
            None,
            Some("com.acme.RaceTest#testA"),
            None,
        )
        .unwrap();
        // Several targets match the substring but one matches exactly: that one is reported.
        assert_eq!(report.target, "com.acme.RaceTest#testA");
        let scope = report.run_scope.clone().unwrap();
        assert!(scope.matched_targets.is_empty(), "{:?}", scope.matched_targets);

        let report = inspect_why_no_repro(Some(store.root()), None, None, Some("RaceTest"), None)
            .unwrap();
        assert_eq!(report.target, "com.acme.RaceTest#testAB");
        let scope = report.run_scope.clone().unwrap();
        assert_eq!(
            scope.matched_targets,
            vec!["com.acme.RaceTest#testA".to_string(), "com.acme.RaceTest#testAB".to_string()]
        );
        assert_eq!(scope.considered_runs, 1);
        assert_eq!(scope.ignored_older_runs, 0);
        assert!(report.render_human_lines()[1].contains("matched 2 distinct targets"));
    }

    #[test]
    fn why_no_repro_jvm_never_suggests_python_preempt_on() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let mut rec = make_record("jvm_unmanaged", 1, RunStatus::Pass, 5, "sha256:s");
        rec.target_reached = Some(true);
        rec.unmanaged_threads_observed = Some(1);
        let report = build_why_no_repro_for_run(&store, &rec, None);
        let all_pointers: Vec<&String> = report
            .diagnostics
            .iter()
            .map(|d| &d.next)
            .chain(report.next_commands.iter())
            .collect();
        assert!(all_pointers.iter().any(|c| c.contains("--fail-on-unmanaged")), "{all_pointers:?}");
        assert!(!all_pointers.iter().any(|c| c.contains("--preempt-on")), "{all_pointers:?}");

        rec.runtime = crate::schema::RuntimeKind::Python;
        let py = build_why_no_repro_for_run(&store, &rec, None);
        assert!(py.diagnostics[1].next.contains("--fail-on-unmanaged --preempt-on line"));
    }

    #[test]
    fn why_no_repro_python_capsule_v2_reads_python_version_sys_platform_and_formats_python_label() {
        use crate::capsule_v2::CapsuleV2;

        let dir = tempdir().unwrap();
        let mut v2 = CapsuleV2::default();
        v2.failure_anchor.target_id = "tests/test_race.py::test_counter".into();
        v2.env_file_table
            .sys_props
            .insert("python.version".into(), "3.12.4".into());
        v2.env_file_table
            .sys_props
            .insert("sys.platform".into(), "linux".into());
        let v2_path = dir.path().join("py-cap.bin");
        fs::write(&v2_path, v2.encode_binary()).unwrap();

        let snap = CapsuleSnapshot::read_from_file(&v2_path).unwrap();
        assert_eq!(snap.python_version.as_deref(), Some("3.12.4"));
        assert_eq!(snap.jdk_version, None);
        assert_eq!(snap.os.as_deref(), Some("linux"));

        let store = RunStore::new(dir.path().join("runs"));
        let mut rec = make_record("py_run_01", 1, RunStatus::Pass, 5, "sha256:py");
        rec.runtime = crate::schema::RuntimeKind::Python;
        rec.runtime_version = "3.13.18".to_string();
        rec.target = "tests/test_race.py::test_counter".to_string();
        write_run_with_artifacts(&store, &rec, &[], None);

        // Version skew reports pythonVersion (never jdkVersion) and formats python=...
        let report = build_why_no_repro_for_run(&store, &rec, Some(&snap));
        assert_eq!(report.environment.matched, Some(false));
        assert!(
            report
                .environment
                .mismatches
                .iter()
                .any(|m| m == "pythonVersion: capsule=3.12.4 current=3.13.18"),
            "mismatches={:?}",
            report.environment.mismatches
        );
        assert!(!report.environment.mismatches.iter().any(|m| m.contains("jdkVersion")));
        let env_diag = report
            .diagnostics
            .iter()
            .find(|d| d.key == "environment")
            .unwrap();
        assert!(env_diag.summary.contains("python=3.13.18"), "{}", env_diag.summary);
        assert!(!env_diag.summary.contains("jdk="), "{}", env_diag.summary);

        // Matching Python capsule formats `capsule: matched (python=3.13.18 ...)`
        let matching_py = CapsuleSnapshot {
            python_version: Some("3.13.18".to_string()),
            os: Some(std::env::consts::OS.to_string()),
            ..Default::default()
        };
        let matched_report = build_why_no_repro_for_run(&store, &rec, Some(&matching_py));
        assert_eq!(matched_report.environment.matched, Some(true));
        let footer = matched_report.render_control_footer().join("\n");
        assert!(footer.contains("python=3.13.18"), "{footer}");
        assert!(!footer.contains("jdk="), "{footer}");

        // Cross-runtime comparison (JVM capsule vs Python runs) reports runtime mismatch, never jdkVersion skew.
        let jvm_cap = CapsuleSnapshot {
            jdk_version: Some("17.0.9".to_string()),
            ..Default::default()
        };
        let cross = build_why_no_repro_for_run(&store, &rec, Some(&jvm_cap));
        assert_eq!(cross.environment.matched, Some(false));
        assert!(cross
            .environment
            .mismatches
            .iter()
            .any(|m| m == "runtime: capsule=jvm current=python"));
        assert!(!cross.environment.mismatches.iter().any(|m| m.contains("jdkVersion")));
    }

    #[test]
    fn why_no_repro_diagnoses_unmatched_or_uninjected_fault_telemetry() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let mut rec = make_record("ft_unmatched_01", 1, RunStatus::Pass, 4, "sha256:ft2");
        rec.target_reached = Some(true);
        rec.target_entry = Some(true);
        rec.valid_completion = Some(true);
        rec.fault_telemetry = Some(FaultTelemetry {
            configured: true,
            target_call_reached: true,
            fault_matched: false,
            fault_injected: false,
            matched_rules: Vec::new(),
            observed_calls: vec!["http://api.local/orders".to_string()],
            ..Default::default()
        });
        write_run_with_artifacts(&store, &rec, &[], None);

        let report = build_why_no_repro_for_run(&store, &rec, None);
        let ft_diag = report
            .diagnostics
            .iter()
            .find(|d| d.key == "fault_telemetry")
            .unwrap();
        assert!(ft_diag.summary.contains("not matched/injected"), "{}", ft_diag.summary);
        let footer = report.render_control_footer().join("\n");
        assert!(footer.contains("not matched/injected"), "{footer}");
        assert!(report.summary.contains("not matched/injected"), "{}", report.summary);
    }
}
