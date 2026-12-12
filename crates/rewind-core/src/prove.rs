//! Counterfactual causal proof engine (`rewind-proof/v1`) across schedule,
//! perturbation, environment/input, and Gradle build-order failures, plus
//! proof re-verification (`verify_proof`).

use crate::bisect_tasks::{
    bisect_task_order_with_eval, execute_gradle_task_order,
    execute_gradle_task_order_with_snapshot_control, find_single_adjacent_swap, BisectTasksConfig,
    TaskOrderEval,
};
use crate::build_snapshot::{
    evaluate_task_order_with_snapshot_cache, AcceleratedEvalRequest, BuildPrefixSnapshotCache,
    BuildSnapshotStats,
};
use crate::events::{format_event_summary, read_and_validate_events, serialize_events};
use crate::gradle::{resolve_gradlew, run_gradle_check_build, GradleCheckBuildParams};
use crate::runner::{
    create_warm_pool_with_options, execute_run_with_optional_warm_pool, execute_single_run,
    keep_probes_enabled, RunMode, RunRequest, WarmWorkerPool, WorkerAdapter,
};
use crate::schedule::{DecisionKind, Schedule};
use crate::schema::{
    classify_outcome, CanonicalEvent, ClockEpoch, EventKind, ExpectedSignature, FailureInfo,
    OutcomeBreakdown, OutcomeClass, PerturbationConfig, RunRecord, RunStatus, RuntimeKind,
    StrategyKind, DEFAULT_LOCALE, DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS, DEFAULT_WALL_TIMEOUT_MS,
};
use crate::sleep_sweep::EnvOverlayAdapter;
use crate::store::RunStore;
use crate::sweep_env::{execute_sweep_env, EnvFactorKind};
use anyhow::{bail, Context, Result};
use rayon::prelude::*;
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub const BRANCH_POINTS_SCHEMA_VERSION: &str = "rewind-branch-points/v1";
pub const PROOF_SCHEMA_VERSION: &str = "rewind-proof/v1";

#[derive(Deserialize)]
#[serde(untagged)]
enum RawTidValue {
    Num(u32),
    Str(String),
}

/// Parse a thread identifier such as `"T0"`, `"t1"`, or `"2"` into a numeric `u32`.
pub fn parse_tid_str(raw: &str) -> Option<u32> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let digits = trimmed
        .strip_prefix('T')
        .or_else(|| trimmed.strip_prefix('t'))
        .unwrap_or(trimmed);
    digits.parse::<u32>().ok()
}

fn parse_raw_tid(raw: RawTidValue) -> std::result::Result<u32, String> {
    match raw {
        RawTidValue::Num(n) => Ok(n),
        RawTidValue::Str(s) => {
            parse_tid_str(&s).ok_or_else(|| format!("invalid thread identifier '{s}'"))
        }
    }
}

fn deserialize_tid_u32<'de, D>(deserializer: D) -> std::result::Result<u32, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = RawTidValue::deserialize(deserializer)?;
    parse_raw_tid(raw).map_err(serde::de::Error::custom)
}

fn deserialize_tid_vec<'de, D>(deserializer: D) -> std::result::Result<Vec<u32>, D::Error>
where
    D: Deserializer<'de>,
{
    let raws = Vec::<RawTidValue>::deserialize(deserializer)?;
    raws.into_iter()
        .map(|r| parse_raw_tid(r).map_err(serde::de::Error::custom))
        .collect()
}

fn deserialize_string_or_null<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

/// A single scheduling decision point where at least one alternative thread was runnable.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BranchPoint {
    pub step: u64,
    #[serde(deserialize_with = "deserialize_tid_u32")]
    pub chosen_tid: u32,
    #[serde(deserialize_with = "deserialize_tid_vec")]
    pub alternatives: Vec<u32>,
    #[serde(default, deserialize_with = "deserialize_string_or_null")]
    pub loc: String,
    #[serde(default, deserialize_with = "deserialize_string_or_null")]
    pub op: String,
}

fn default_branch_points_schema_version() -> String {
    BRANCH_POINTS_SCHEMA_VERSION.to_string()
}

/// Container schema for `branch_points.json` (`rewind-branch-points/v1`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BranchPointsFile {
    #[serde(default = "default_branch_points_schema_version")]
    pub schema_version: String,
    #[serde(default, alias = "branchPoints")]
    pub points: Vec<BranchPoint>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum TrackedThreadState {
    Runnable,
    Blocked(Option<String>),
    Sleeping,
    Finished,
}

fn apply_trace_event(
    ev: &CanonicalEvent,
    states: &mut BTreeMap<u32, TrackedThreadState>,
    explicit_created: &mut BTreeSet<u32>,
    explicit_ended: &mut BTreeSet<u32>,
) {
    let tid_opt = parse_tid_str(&ev.tid);
    match ev.kind {
        EventKind::RunStart => {
            if let Some(tid) = tid_opt {
                explicit_created.insert(tid);
                states.insert(tid, TrackedThreadState::Runnable);
            }
        }
        EventKind::ThreadCreate => {
            if let Some(tid) = tid_opt {
                explicit_created.insert(tid);
                states.insert(tid, TrackedThreadState::Runnable);
            }
            if let Some(child_tid) = parse_tid_str(&ev.res) {
                explicit_created.insert(child_tid);
                states
                    .entry(child_tid)
                    .or_insert(TrackedThreadState::Runnable);
            }
        }
        EventKind::ThreadStart => {
            if let Some(tid) = tid_opt {
                explicit_created.insert(tid);
                states.insert(tid, TrackedThreadState::Runnable);
            }
        }
        EventKind::ThreadEnd => {
            if let Some(tid) = tid_opt {
                explicit_ended.insert(tid);
                states.insert(tid, TrackedThreadState::Finished);
                let tid_str = format!("T{tid}");
                for st in states.values_mut() {
                    if let TrackedThreadState::Blocked(Some(wait)) = st {
                        if wait == &ev.tid || wait == &tid_str {
                            *st = TrackedThreadState::Runnable;
                        }
                    }
                }
            }
        }
        EventKind::SyncBlock => {
            if let Some(tid) = tid_opt {
                let waiting_on = (!ev.res.is_empty()).then(|| ev.res.clone());
                states.insert(tid, TrackedThreadState::Blocked(waiting_on));
            }
        }
        EventKind::SyncRelease => {
            if let Some(tid) = tid_opt {
                states.insert(tid, TrackedThreadState::Runnable);
            }
            if let Some(woke_list) = ev.detail.strip_prefix("woke=") {
                for woke in woke_list.split(',').filter_map(parse_tid_str) {
                    if matches!(states.get(&woke), Some(TrackedThreadState::Blocked(_))) {
                        states.insert(woke, TrackedThreadState::Runnable);
                    }
                }
            } else if !ev.res.is_empty() {
                for st in states.values_mut() {
                    if let TrackedThreadState::Blocked(Some(wait)) = st {
                        if wait == &ev.res {
                            *st = TrackedThreadState::Runnable;
                        }
                    }
                }
            }
        }
        EventKind::Sleep => {
            if let Some(tid) = tid_opt {
                states.insert(tid, TrackedThreadState::Sleeping);
            }
        }
        EventKind::ClockJump => {
            if let Some(tid) = tid_opt {
                if matches!(states.get(&tid), Some(TrackedThreadState::Sleeping)) {
                    states.insert(tid, TrackedThreadState::Runnable);
                }
            } else {
                for st in states.values_mut() {
                    if matches!(st, TrackedThreadState::Sleeping) {
                        *st = TrackedThreadState::Runnable;
                    }
                }
            }
        }
        EventKind::Step
        | EventKind::SyncTry
        | EventKind::SyncAcquire
        | EventKind::Random
        | EventKind::MemRead
        | EventKind::MemWrite
        | EventKind::Unmanaged
        | EventKind::ExternalIo => {
            if let Some(tid) = tid_opt {
                states.insert(tid, TrackedThreadState::Runnable);
            }
        }
        EventKind::Deadlock | EventKind::Timeout | EventKind::RunEnd => {}
    }
}

/// Reconstruct candidate scheduling branch points from `schedule.bin` and `events.jsonl`
/// when `branch_points.json` is absent.
pub fn derive_branch_points_from_trace(
    schedule: Option<&Schedule>,
    events: &[CanonicalEvent],
) -> Vec<BranchPoint> {
    let mut events_by_step: BTreeMap<u64, Vec<&CanonicalEvent>> = BTreeMap::new();
    let mut spans: BTreeMap<u32, (u64, u64)> = BTreeMap::new();
    let mut explicit_created: BTreeSet<u32> = BTreeSet::new();
    let mut explicit_ended: BTreeSet<u32> = BTreeSet::new();
    let mut max_step = schedule.map_or(0, |s| s.steps.len() as u64);

    for ev in events {
        max_step = max_step.max(ev.step);
        events_by_step.entry(ev.step).or_default().push(ev);
        if let Some(tid) = parse_tid_str(&ev.tid) {
            if !matches!(ev.kind, EventKind::RunEnd | EventKind::ClockJump) {
                spans
                    .entry(tid)
                    .and_modify(|(first, last)| {
                        *first = (*first).min(ev.step);
                        *last = (*last).max(ev.step);
                    })
                    .or_insert((ev.step, ev.step));
            }
        }
    }

    if let Some(sched) = schedule {
        for (idx, st) in sched.steps.iter().enumerate() {
            let step = (idx + 1) as u64;
            if st.kind != DecisionKind::ClockJump {
                spans
                    .entry(st.thread_id)
                    .and_modify(|(first, last)| {
                        *first = (*first).min(step);
                        *last = (*last).max(step);
                    })
                    .or_insert((step, step));
            }
        }
    }

    let mut states: BTreeMap<u32, TrackedThreadState> = BTreeMap::new();
    if let Some(step0) = events_by_step.get(&0) {
        for ev in step0 {
            apply_trace_event(ev, &mut states, &mut explicit_created, &mut explicit_ended);
        }
    }

    let mut points = Vec::new();
    for step in 1..=max_step {
        let sched_step = schedule.and_then(|s| s.steps.get((step - 1) as usize));
        let step_events = events_by_step
            .get(&step)
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        let only_terminal_events = !step_events.is_empty()
            && step_events
                .iter()
                .all(|e| matches!(e.kind, EventKind::RunEnd | EventKind::Deadlock | EventKind::Timeout));
        if sched_step.is_none() && (step_events.is_empty() || only_terminal_events) {
            for ev in step_events {
                apply_trace_event(ev, &mut states, &mut explicit_created, &mut explicit_ended);
            }
            continue;
        }

        // Threads without explicit THREAD_CREATE/THREAD_START are active across their observed span.
        for (&tid, &(first, last)) in &spans {
            if explicit_created.contains(&tid) {
                continue;
            }
            if step >= first && step <= last {
                states.entry(tid).or_insert(TrackedThreadState::Runnable);
            } else if step > last
                && !explicit_ended.contains(&tid)
                && matches!(states.get(&tid), Some(TrackedThreadState::Runnable))
            {
                states.insert(tid, TrackedThreadState::Finished);
            }
        }

        if let Some(ss) = sched_step {
            if ss.kind == DecisionKind::Unblock {
                states.insert(ss.thread_id, TrackedThreadState::Runnable);
            }
        }

        let chosen_tid = sched_step.map(|s| s.thread_id).or_else(|| {
            step_events
                .iter()
                .find(|e| !matches!(e.kind, EventKind::RunEnd))
                .and_then(|e| parse_tid_str(&e.tid))
        });

        let is_clock_jump = sched_step.is_some_and(|s| s.kind == DecisionKind::ClockJump)
            || (!step_events.is_empty()
                && step_events.iter().all(|e| e.kind == EventKind::ClockJump));

        if let Some(chosen) = chosen_tid {
            if !is_clock_jump && !only_terminal_events {
                states.insert(chosen, TrackedThreadState::Runnable);
                let alternatives: Vec<u32> = states
                    .iter()
                    .filter_map(|(&tid, st)| {
                        (tid != chosen && *st == TrackedThreadState::Runnable).then_some(tid)
                    })
                    .collect();

                if !alternatives.is_empty() {
                    let chosen_label = format!("T{chosen}");
                    let primary_ev = step_events
                        .iter()
                        .find(|e| {
                            !matches!(e.kind, EventKind::RunEnd)
                                && (e.tid == chosen_label || parse_tid_str(&e.tid) == Some(chosen))
                        })
                        .or_else(|| {
                            step_events
                                .iter()
                                .find(|e| !matches!(e.kind, EventKind::RunEnd))
                        });
                    let loc = primary_ev.map(|e| e.loc.clone()).unwrap_or_default();
                    let op = primary_ev
                        .map(|e| e.op.clone())
                        .filter(|op| !op.is_empty())
                        .or_else(|| {
                            sched_step.map(|s| s.kind.as_str().to_string())
                        })
                        .unwrap_or_default();
                    points.push(BranchPoint {
                        step,
                        chosen_tid: chosen,
                        alternatives,
                        loc,
                        op,
                    });
                }
            }
        }

        for ev in step_events {
            apply_trace_event(ev, &mut states, &mut explicit_created, &mut explicit_ended);
        }
        if let Some(ss) = sched_step {
            match ss.kind {
                DecisionKind::ThreadExit => {
                    explicit_ended.insert(ss.thread_id);
                    states.insert(ss.thread_id, TrackedThreadState::Finished);
                }
                DecisionKind::ClockJump => {
                    for st in states.values_mut() {
                        if matches!(st, TrackedThreadState::Sleeping) {
                            *st = TrackedThreadState::Runnable;
                        }
                    }
                }
                DecisionKind::Run | DecisionKind::Unblock => {}
            }
        }
    }

    points
}

/// Verdict emitted by the counterfactual causal proof engine (`rewind-proof/v1`).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum ProofVerdict {
    #[serde(rename = "PROVEN_CAUSAL")]
    ProvenCausal,
    #[serde(rename = "PROVEN_DETERMINISTIC")]
    ProvenDeterministic,
    #[serde(rename = "PROVEN_PERTURBATION_CAUSAL")]
    ProvenPerturbationCausal,
    #[serde(rename = "PROVEN_INPUT_CAUSAL")]
    ProvenInputCausal,
    #[serde(rename = "PROVEN_BUILD_CAUSAL")]
    ProvenBuildCausal,
    #[serde(rename = "FIXED")]
    Fixed,
    #[serde(rename = "INCONCLUSIVE")]
    Inconclusive,
}

impl ProofVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            ProofVerdict::ProvenCausal => "PROVEN_CAUSAL",
            ProofVerdict::ProvenDeterministic => "PROVEN_DETERMINISTIC",
            ProofVerdict::ProvenPerturbationCausal => "PROVEN_PERTURBATION_CAUSAL",
            ProofVerdict::ProvenInputCausal => "PROVEN_INPUT_CAUSAL",
            ProofVerdict::ProvenBuildCausal => "PROVEN_BUILD_CAUSAL",
            ProofVerdict::Fixed => "FIXED",
            ProofVerdict::Inconclusive => "INCONCLUSIVE",
        }
    }

    pub fn is_proven(self) -> bool {
        matches!(
            self,
            ProofVerdict::ProvenCausal
                | ProofVerdict::ProvenDeterministic
                | ProofVerdict::ProvenPerturbationCausal
                | ProofVerdict::ProvenInputCausal
                | ProofVerdict::ProvenBuildCausal
        )
    }
}

impl fmt::Display for ProofVerdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Exact single-step schedule pivot separating the passing and failing twin runs.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProofPivot {
    pub step: u64,
    pub pass_tid: String,
    pub pass_loc: String,
    pub pass_op: String,
    pub fail_tid: String,
    pub fail_loc: String,
    pub fail_op: String,
}

/// Conflicting event or task pair whose relative ordering inverted between pass and fail twins.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FlippedOrder {
    pub first_event: String,
    pub second_event: String,
    pub shared_resource: String,
}

/// Compact event diff row around the causal pivot.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MinimalEventDiffRow {
    pub step: u64,
    pub identical: bool,
    pub pass_event: Option<String>,
    pub fail_event: Option<String>,
}

/// Summary metadata for a retained passing or failing twin run.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TwinRunSummary {
    pub run_id: String,
    pub event_hash: String,
    pub status: RunStatus,
    pub steps: u64,
    pub failure: Option<FailureInfo>,
}

impl TwinRunSummary {
    fn from_record(rec: &RunRecord) -> Self {
        Self {
            run_id: rec.run_id.clone(),
            event_hash: rec.event_hash.clone(),
            status: rec.status,
            steps: rec.steps,
            failure: rec.failure.clone(),
        }
    }
}

/// Determinism and prefix-identity checks backing a causal proof.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProofVerification {
    pub pass_replayed_identical: bool,
    pub fail_replayed_identical: bool,
    pub prefix_identical: bool,
}

/// Single perturbation, environment, or undeclared-input factor proved causal.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FactorIntervention {
    pub kind: String,
    pub name: String,
    pub pass_value: String,
    pub fail_value: String,
}

/// Gradle build-order causal proof evidence and synthesized fixes.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BuildCausalEvidence {
    pub project_dir: String,
    pub tasks: Vec<String>,
    pub pass_order: Vec<String>,
    pub fail_order: Vec<String>,
    pub swapped_pair: (String, String),
    pub kotlin_fix: String,
    pub groovy_fix: String,
    pub inputs_fix: String,
    pub pass_output_hashes: BTreeMap<String, String>,
    pub fail_output_hashes: BTreeMap<String, String>,
    pub failure_excerpt: Option<String>,
}

/// Self-contained replay configuration embedded into `rewind-proof/v1` so
/// `verify_proof` and `rewind prove --verify` succeed even after run directories are pruned.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProofReplayConfig {
    pub runtime: RuntimeKind,
    pub target: String,
    #[serde(default)]
    pub target_kind: String,
    #[serde(default)]
    pub preempt_on: String,
    #[serde(default)]
    pub command: Vec<String>,
    #[serde(default)]
    pub inputs_hash: String,
    #[serde(default)]
    pub runtime_version: String,
    pub strategy: StrategyKind,
    pub seed: u64,
    pub depth: u32,
    pub max_steps: u64,
    pub timeout_virtual_ns: u64,
    #[serde(default)]
    pub granularity: String,
    #[serde(default)]
    pub virtual_cpus: u32,
    #[serde(default)]
    pub timezone: String,
    #[serde(default)]
    pub locale: String,
    #[serde(default)]
    pub detect_external_io: bool,
    #[serde(default)]
    pub fail_on_external_io: bool,
    #[serde(default)]
    pub fault_inject: Vec<String>,
    #[serde(default)]
    pub perturbations: PerturbationConfig,
}

impl ProofReplayConfig {
    /// Capture the full replay configuration from a [`RunRequest`] and optional [`RunRecord`].
    pub fn from_request_and_record(req: &RunRequest, rec: Option<&RunRecord>) -> Self {
        Self {
            runtime: req.runtime,
            target: req.target.clone(),
            target_kind: req.target_kind.clone(),
            preempt_on: req.preempt_on.clone(),
            command: rec.map(|r| r.command.clone()).unwrap_or_default(),
            inputs_hash: req.inputs_hash.clone(),
            runtime_version: req.runtime_version.clone(),
            strategy: req.strategy,
            seed: req.seed,
            depth: req.depth,
            max_steps: req.max_steps,
            timeout_virtual_ns: req.timeout_virtual_ns,
            granularity: req.granularity.clone(),
            virtual_cpus: req.virtual_cpus,
            timezone: req.timezone.clone(),
            locale: req.locale.clone(),
            detect_external_io: req.detect_external_io,
            fail_on_external_io: req.fail_on_external_io,
            fault_inject: req.fault_inject.clone(),
            perturbations: req.perturbations.clone(),
        }
    }

    fn to_run_request(&self, target: String, seed: u64) -> RunRequest {
        RunRequest {
            runtime: self.runtime,
            target,
            mode: RunMode::Check,
            strategy: self.strategy,
            seed,
            depth: self.depth,
            max_steps: self.max_steps,
            timeout_virtual_ns: self.timeout_virtual_ns,
            debug: false,
            inputs_hash: self.inputs_hash.clone(),
            runtime_version: self.runtime_version.clone(),
            unmanaged_block_ms: 2000,
            target_kind: self.target_kind.clone(),
            preempt_on: self.preempt_on.clone(),
            detect_external_io: self.detect_external_io,
            fail_on_external_io: self.fail_on_external_io,
            fault_inject: self.fault_inject.clone(),
            granularity: if self.granularity.is_empty() {
                "full".to_string()
            } else {
                self.granularity.clone()
            },
            virtual_cpus: if self.virtual_cpus == 0 {
                DEFAULT_VIRTUAL_CPUS
            } else {
                self.virtual_cpus
            },
            timezone: if self.timezone.is_empty() {
                DEFAULT_TIMEZONE.to_string()
            } else {
                self.timezone.clone()
            },
            locale: if self.locale.is_empty() {
                DEFAULT_LOCALE.to_string()
            } else {
                self.locale.clone()
            },
            perturbations: self.perturbations.clone(),
            pct_horizon: None,
            conflict_sites: Vec::new(),
            first_concurrent_step: None,
            last_concurrent_step: None,
            pass_fast: false,
            no_cache: true,
            wall_timeout_ms: DEFAULT_WALL_TIMEOUT_MS,
            forced_step: None,
            forced_tid: None,
            record_branch_points: false,
            port_isolation: false,
            port_range_base: None,
            port_range_size: None,
            netns: false,
            snapshot: crate::snapshot::SnapshotRunConfig::default(),
            no_warm_pool: false,
        }
    }
}

/// Machine-verifiable counterfactual causal proof (`rewind-proof/v1`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CausalProof {
    pub schema_version: String,
    pub verdict: ProofVerdict,
    pub cause_kind: String,
    pub common_prefix_steps: u64,
    pub minimal_diff_size: usize,
    pub pivot: Option<ProofPivot>,
    pub flipped_order: Option<FlippedOrder>,
    pub minimal_events_diff: Vec<MinimalEventDiffRow>,
    pub pass_twin: Option<TwinRunSummary>,
    pub fail_twin: Option<TwinRunSummary>,
    pub necessity_proven: bool,
    pub sufficiency_proven: bool,
    pub verification: ProofVerification,
    pub explanation: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub factor: Option<FactorIntervention>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_evidence: Option<BuildCausalEvidence>,
    pub probes_executed: usize,
    #[serde(default)]
    pub outcome_breakdown: OutcomeBreakdown,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_stats: Option<BuildSnapshotStats>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_config: Option<ProofReplayConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature_matched: Option<bool>,
}

impl CausalProof {
    /// Persist this proof as formatted JSON (`rewind-proof/v1`) to `path`.
    pub fn write_proof_file(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).with_context(|| {
                    format!("failed to create proof parent directory {}", parent.display())
                })?;
            }
        }
        let json = serde_json::to_string_pretty(self)?;
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, format!("{json}\n"))
            .with_context(|| format!("failed to write {}", tmp.display()))?;
        fs::rename(&tmp, path).with_context(|| {
            format!("failed to rename {} -> {}", tmp.display(), path.display())
        })?;
        Ok(())
    }

    /// Read and deserialize a `CausalProof` JSON file from `path`.
    pub fn read_proof_file(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path)
            .with_context(|| format!("failed to read proof file {}", path.display()))?;
        let proof: CausalProof = serde_json::from_str(&text)
            .with_context(|| format!("failed to parse proof file {}", path.display()))?;
        Ok(proof)
    }

    /// Reconstruct a synthetic [`RunRecord`] from embedded `replayConfig` / `replayTarget`
    /// so adapter resolution works even after `.rewind-rt/runs/<originalRunId>` has been deleted.
    pub fn synthesize_run_record(&self) -> Option<RunRecord> {
        let rc = self.replay_config.as_ref()?;
        let target = self
            .replay_target
            .clone()
            .or_else(|| (!rc.target.is_empty()).then(|| rc.target.clone()))
            .or_else(|| self.target.clone())?;
        let run_id = self
            .original_run_id
            .clone()
            .or_else(|| self.fail_twin.as_ref().map(|t| t.run_id.clone()))
            .or_else(|| self.pass_twin.as_ref().map(|t| t.run_id.clone()))
            .unwrap_or_else(|| "synthetic-proof-run".to_string());
        let (status, exit_code, steps, event_hash, failure) = if let Some(ft) = &self.fail_twin {
            (
                ft.status,
                if ft.status.is_pass() { 0 } else { 1 },
                ft.steps,
                ft.event_hash.clone(),
                ft.failure.clone(),
            )
        } else {
            (RunStatus::Fail, 1, 0, String::new(), None)
        };
        Some(RunRecord {
            format_version: 1,
            run_id,
            runtime: rc.runtime,
            runtime_version: rc.runtime_version.clone(),
            target,
            command: rc.command.clone(),
            inputs_hash: rc.inputs_hash.clone(),
            strategy: rc.strategy,
            seed: self.seed.unwrap_or(rc.seed),
            depth: rc.depth,
            max_steps: rc.max_steps,
            timeout_virtual_ns: rc.timeout_virtual_ns,
            parent_run_id: None,
            fork_from_step: None,
            status,
            exit_code,
            steps,
            virtual_time_ns: 0,
            event_count: 0,
            event_hash,
            failure,
            started_at_utc: String::new(),
            duration_ms: 0,
            detect_external_io: rc.detect_external_io,
            fail_on_external_io: rc.fail_on_external_io,
            fault_inject: rc.fault_inject.clone(),
            granularity: if rc.granularity.is_empty() {
                "full".to_string()
            } else {
                rc.granularity.clone()
            },
            virtual_cpus: if rc.virtual_cpus == 0 {
                DEFAULT_VIRTUAL_CPUS
            } else {
                rc.virtual_cpus
            },
            timezone: if rc.timezone.is_empty() {
                DEFAULT_TIMEZONE.to_string()
            } else {
                rc.timezone.clone()
            },
            locale: if rc.locale.is_empty() {
                DEFAULT_LOCALE.to_string()
            } else {
                rc.locale.clone()
            },
            replayable: Some(true),
            unmanaged_threads_observed: None,
            unmanaged_thread_names: None,
            target_reached: Some(true),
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
            perturbations: rc.perturbations.clone(),
        })
    }

    fn with_replay_metadata(mut self, req: &RunRequest, rec: Option<&RunRecord>) -> Self {
        self.replay_target = Some(req.target.clone());
        self.replay_config = Some(ProofReplayConfig::from_request_and_record(req, rec));
        self
    }

    fn with_signature_match(
        mut self,
        expected_signature: Option<&ExpectedSignature>,
        rec: Option<&RunRecord>,
    ) -> Self {
        if let Some(r) = rec {
            self.signature_matched = expected_signature_matches_run(expected_signature, r);
        }
        self
    }
}

/// Evaluate whether `rec` matches `expected_signature` when a non-empty signature is configured.
pub fn expected_signature_matches_run(
    expected_signature: Option<&ExpectedSignature>,
    rec: &RunRecord,
) -> Option<bool> {
    expected_signature
        .filter(|s| !s.is_empty())
        .map(|s| s.matches_run(rec))
}

fn matches_expected_signature_for_candidate(
    expected_signature: Option<&ExpectedSignature>,
    orig_fail: &RunRecord,
    cand: &RunRecord,
) -> bool {
    let Some(sig) = expected_signature.filter(|s| !s.is_empty()) else {
        return true;
    };
    if sig.matches_run(orig_fail) {
        sig.matches_run(cand)
    } else {
        true
    }
}

/// Configuration for schedule, perturbation, and environment causal proof search.
#[derive(Clone, Debug)]
pub struct ProveConfig {
    pub max_probes: usize,
    pub out_path: Option<PathBuf>,
    pub record_branch_points: bool,
    pub template_req: Option<RunRequest>,
    pub deciding_step: Option<u64>,
    pub snapshot: crate::snapshot::SnapshotRunConfig,
    pub jobs: Option<usize>,
    pub no_warm_pool: bool,
    pub debug: bool,
    pub expected_signature: Option<ExpectedSignature>,
}

impl Default for ProveConfig {
    fn default() -> Self {
        Self {
            max_probes: 64,
            out_path: None,
            record_branch_points: true,
            template_req: None,
            deciding_step: None,
            snapshot: crate::snapshot::SnapshotRunConfig::default(),
            jobs: None,
            no_warm_pool: false,
            debug: false,
            expected_signature: None,
        }
    }
}

struct ProbeGuardState {
    tracked: Vec<String>,
    protected: BTreeSet<String>,
}

/// Thread-safe guard that tracks transient probe run directories and prunes all
/// non-protected probe directories on exit unless debug / `REWIND_KEEP_PROBES=1` is active.
struct ProveProbeGuard<'a> {
    store: &'a RunStore,
    keep_probes: bool,
    state: Mutex<ProbeGuardState>,
}

impl<'a> ProveProbeGuard<'a> {
    fn new(store: &'a RunStore, config: &ProveConfig, protected_ids: &[&str]) -> Self {
        let keep_probes = config.debug
            || config.template_req.as_ref().is_some_and(|t| t.debug)
            || keep_probes_enabled();
        let mut protected = BTreeSet::new();
        for &id in protected_ids {
            if !id.is_empty() {
                protected.insert(id.to_string());
            }
        }
        Self {
            store,
            keep_probes,
            state: Mutex::new(ProbeGuardState {
                tracked: Vec::new(),
                protected,
            }),
        }
    }

    fn protect(&self, run_id: &str) {
        if run_id.is_empty() {
            return;
        }
        if let Ok(mut st) = self.state.lock() {
            st.protected.insert(run_id.to_string());
        }
    }

    fn track(&self, run_id: impl Into<String>) {
        let id = run_id.into();
        if id.is_empty() {
            return;
        }
        if let Ok(mut st) = self.state.lock() {
            st.tracked.push(id);
        }
    }

    fn discard(&self, run_id: &str) {
        if self.keep_probes || run_id.is_empty() {
            return;
        }
        let is_protected = self
            .state
            .lock()
            .is_ok_and(|st| st.protected.contains(run_id));
        if !is_protected {
            let _ = self.store.delete_run(run_id);
        }
    }

    fn track_and_discard(&self, run_id: impl Into<String>) {
        let id = run_id.into();
        self.track(id.clone());
        self.discard(&id);
    }
}

impl Drop for ProveProbeGuard<'_> {
    fn drop(&mut self) {
        if self.keep_probes {
            return;
        }
        if let Ok(st) = self.state.lock() {
            for id in &st.tracked {
                if !st.protected.contains(id) {
                    let _ = self.store.delete_run(id);
                }
            }
        }
    }
}

fn harness_error_inconclusive_proof(fail_rec: &RunRecord) -> CausalProof {
    let msg = fail_rec
        .failure
        .as_ref()
        .map(|f| f.message.as_str())
        .unwrap_or("harness_error");
    let mut bd = OutcomeBreakdown::default();
    bd.add_outcome(classify_outcome(fail_rec));
    let mut proof = build_inconclusive_proof(
        "harness_error",
        format!(
            "Run '{}' failed with a harness/bootstrap error ({msg}), so a causal proof cannot be constructed.",
            fail_rec.run_id
        ),
        Some(fail_rec.run_id.clone()),
        Some(fail_rec.target.clone()),
        Some(fail_rec.seed),
        0,
    );
    proof.outcome_breakdown = bd;
    let req = build_request_from_record(fail_rec, &ProveConfig::default());
    proof.with_replay_metadata(&req, Some(fail_rec))
}

fn check_non_provable_outcome(fail_rec: &RunRecord, context_label: &str) -> Option<CausalProof> {
    let outcome = classify_outcome(fail_rec);
    let mut bd = OutcomeBreakdown::default();
    bd.add_outcome(outcome);

    let (cause_kind, explanation) = match outcome {
        OutcomeClass::HarnessError => return Some(harness_error_inconclusive_proof(fail_rec)),
        OutcomeClass::EnvironmentFailure => (
            "environment_failure",
            format!(
                "Run '{}' failed with an environment/infrastructure error ({}), so {context_label} cannot be constructed.",
                fail_rec.run_id,
                fail_rec
                    .failure
                    .as_ref()
                    .map(|f| f.kind.as_str())
                    .unwrap_or("environment_failure")
            ),
        ),
        OutcomeClass::TargetNotReached => (
            "target_not_reached",
            format!(
                "Run '{}' did not reach the requested test target (target_reached=false / 0 tests executed), so {context_label} cannot be constructed.",
                fail_rec.run_id
            ),
        ),
        _ if !fail_rec.is_replayable() => (
            "non_replayable",
            format!(
                "Run '{}' is marked non-replayable (unmanaged concurrency or external non-determinism), so {context_label} cannot be constructed.",
                fail_rec.run_id
            ),
        ),
        OutcomeClass::InstrumentationAbort => (
            "instrumentation_abort",
            format!(
                "Run '{}' aborted at the instrumentation/unmanaged boundary ({}), so {context_label} cannot be constructed.",
                fail_rec.run_id,
                fail_rec.status
            ),
        ),
        OutcomeClass::TargetPass => (
            "non_target_outcome",
            format!(
                "Run '{}' has outcome '{}' rather than target_failure, so {context_label} cannot be constructed.",
                fail_rec.run_id, outcome
            ),
        ),
        OutcomeClass::TargetFailure => {
            if let Some(ref blocker) = fail_rec.first_blocker {
                let mut parts = Vec::new();
                if !blocker.phase.trim().is_empty() {
                    parts.push(format!("phase={}", blocker.phase));
                }
                if let Some(ref cls) = blocker
                    .class_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    parts.push(format!("class={cls}"));
                }
                if let Some(ref exc) = blocker
                    .exception_type
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    parts.push(format!("exception={exc}"));
                }
                if !blocker.message.trim().is_empty() {
                    parts.push(format!("message={}", blocker.message));
                }
                let detail = if parts.is_empty() {
                    "blocker reported".to_string()
                } else {
                    parts.join(", ")
                };
                (
                    "blocker_failure",
                    format!(
                        "Run '{}' encountered a blocker/setup/init failure ({detail}), so {context_label} cannot be constructed.",
                        fail_rec.run_id
                    ),
                )
            } else if fail_rec.valid_completion == Some(false)
                || fail_rec.target_entry == Some(false)
            {
                (
                    "incomplete_target_execution",
                    format!(
                        "Run '{}' did not complete target execution validly (targetEntry={:?}, validCompletion={:?}), so {context_label} cannot be constructed.",
                        fail_rec.run_id, fail_rec.target_entry, fail_rec.valid_completion
                    ),
                )
            } else {
                return None;
            }
        }
    };

    let mut proof = build_inconclusive_proof(
        cause_kind,
        explanation,
        Some(fail_rec.run_id.clone()),
        Some(fail_rec.target.clone()),
        Some(fail_rec.seed),
        0,
    );
    proof.outcome_breakdown = bd;
    let req = build_request_from_record(fail_rec, &ProveConfig::default());
    Some(proof.with_replay_metadata(&req, Some(fail_rec)))
}

fn default_proof_path(run_dir: &Path, cfg: &ProveConfig) -> PathBuf {
    cfg.out_path
        .clone()
        .unwrap_or_else(|| run_dir.join("proof.json"))
}

fn persist_if_requested(proof: &CausalProof, path: Option<&Path>) -> Result<()> {
    if let Some(p) = path {
        proof.write_proof_file(p)?;
    }
    Ok(())
}

fn effective_fail_record(rec: &RunRecord, cfg: &ProveConfig) -> RunRecord {
    let mut out = rec.clone();
    if let Some(tmpl) = cfg.template_req.as_ref() {
        let tp = &tmpl.perturbations;
        if tp.unmanaged_policy.is_some() {
            out.perturbations.unmanaged_policy = tp.unmanaged_policy;
        }
        if tp.executor_descriptors.is_some() {
            out.perturbations.executor_descriptors = tp.executor_descriptors.clone();
        }
        if tp.queue_delay_max_ms.is_some() {
            out.perturbations.queue_delay_max_ms = tp.queue_delay_max_ms;
        }
        if tp.detect_port_leaks {
            out.perturbations.detect_port_leaks = true;
        }
        if tp.check_static_mutation {
            out.perturbations.check_static_mutation = true;
        }
        if tp.check_state_leak {
            out.perturbations.check_state_leak = true;
        }
        for rule in &tp.fault_specs {
            if !out.perturbations.fault_specs.contains(rule) {
                out.perturbations.fault_specs.push(rule.clone());
            }
        }
    }
    out
}

fn build_request_from_record(rec: &RunRecord, cfg: &ProveConfig) -> RunRequest {
    let tmpl = cfg.template_req.as_ref();
    let effective_rec = effective_fail_record(rec, cfg);
    RunRequest {
        runtime: rec.runtime,
        target: rec.target.clone(),
        mode: RunMode::Check,
        strategy: rec.strategy,
        seed: rec.seed,
        depth: rec.depth,
        max_steps: rec.max_steps,
        timeout_virtual_ns: rec.timeout_virtual_ns,
        debug: cfg.debug || tmpl.is_some_and(|t| t.debug),
        inputs_hash: rec.inputs_hash.clone(),
        runtime_version: rec.runtime_version.clone(),
        unmanaged_block_ms: tmpl.map_or(2000, |t| t.unmanaged_block_ms),
        target_kind: tmpl
            .map(|t| t.target_kind.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| match rec.runtime {
                RuntimeKind::Jvm => {
                    if rec.command.iter().any(|c| c == "-Drewind.junit=true")
                        || rec.target.contains('#')
                    {
                        "junit".to_string()
                    } else {
                        "main".to_string()
                    }
                }
                RuntimeKind::Python => {
                    if rec.target.contains("::") {
                        "pytest".to_string()
                    } else {
                        String::new()
                    }
                }
            }),
        preempt_on: tmpl.map(|t| t.preempt_on.clone()).unwrap_or_default(),
        detect_external_io: rec.detect_external_io,
        fail_on_external_io: rec.fail_on_external_io,
        fault_inject: rec.fault_inject.clone(),
        granularity: if rec.granularity.is_empty() {
            "full".to_string()
        } else {
            rec.granularity.clone()
        },
        virtual_cpus: if rec.virtual_cpus == 0 {
            DEFAULT_VIRTUAL_CPUS
        } else {
            rec.virtual_cpus
        },
        timezone: if rec.timezone.is_empty() {
            DEFAULT_TIMEZONE.to_string()
        } else {
            rec.timezone.clone()
        },
        locale: if rec.locale.is_empty() {
            DEFAULT_LOCALE.to_string()
        } else {
            rec.locale.clone()
        },
        perturbations: effective_rec.perturbations,
        pct_horizon: tmpl.and_then(|t| t.pct_horizon),
        conflict_sites: Vec::new(),
        first_concurrent_step: None,
        last_concurrent_step: None,
        pass_fast: false,
        no_cache: true,
        wall_timeout_ms: tmpl.map_or(DEFAULT_WALL_TIMEOUT_MS, |t| t.wall_timeout_ms),
        forced_step: None,
        forced_tid: None,
        record_branch_points: false,
        port_isolation: tmpl.is_some_and(|t| t.port_isolation),
        port_range_base: tmpl.and_then(|t| t.port_range_base),
        port_range_size: tmpl.and_then(|t| t.port_range_size),
        netns: tmpl.is_some_and(|t| t.netns),
        snapshot: if cfg.snapshot != crate::snapshot::SnapshotRunConfig::default() {
            cfg.snapshot.clone()
        } else {
            tmpl.map(|t| t.snapshot.clone()).unwrap_or_default()
        },
        no_warm_pool: cfg.no_warm_pool || tmpl.is_some_and(|t| t.no_warm_pool),
    }
}

fn is_matching_failure(orig_status: RunStatus, cand_status: RunStatus) -> bool {
    match orig_status {
        RunStatus::Divergence => cand_status == RunStatus::Divergence,
        RunStatus::Error => !cand_status.is_pass() && cand_status != RunStatus::Divergence,
        _ => {
            !cand_status.is_pass()
                && cand_status != RunStatus::Divergence
                && cand_status != RunStatus::Error
        }
    }
}

fn read_events_or_empty(run_dir: &Path) -> Result<Vec<CanonicalEvent>> {
    let path = run_dir.join("events.jsonl");
    if !path.is_file() {
        return Ok(Vec::new());
    }
    Ok(read_and_validate_events(&path)?.0)
}

fn replay_run_and_verify(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    target_rec: &RunRecord,
    base_req: &RunRequest,
    probes_executed: &mut usize,
    guard: Option<&ProveProbeGuard<'_>>,
) -> Result<bool> {
    let target_dir = store.root().join(&target_rec.run_id);
    if !target_dir.join("schedule.bin").is_file() {
        return Ok(false);
    }
    let mut replay_req = base_req.clone();
    replay_req.mode = RunMode::Replay {
        parent_run_id: target_rec.run_id.clone(),
        parent_dir: target_dir,
    };
    replay_req.no_cache = true;
    replay_req.pass_fast = false;
    replay_req.forced_step = None;
    replay_req.forced_tid = None;
    replay_req.record_branch_points = false;

    *probes_executed += 1;
    let replay_rec = execute_single_run(store, adapter, &replay_req)?;
    let identical = replay_rec.status != RunStatus::Divergence
        && replay_rec.status == target_rec.status
        && replay_rec.event_hash == target_rec.event_hash;
    if let Some(g) = guard {
        g.track_and_discard(replay_rec.run_id);
    } else {
        let _ = store.delete_run(&replay_rec.run_id);
    }
    Ok(identical)
}

fn parse_branch_points_file(path: &Path) -> Result<Vec<BranchPoint>> {
    let text = fs::read_to_string(path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    if let Ok(file) = serde_json::from_str::<BranchPointsFile>(&text) {
        return Ok(file.points);
    }
    let points: Vec<BranchPoint> = serde_json::from_str(&text)
        .with_context(|| format!("failed to parse branch points in {}", path.display()))?;
    Ok(points)
}

fn extract_flipped_order(
    pass_events: &[CanonicalEvent],
    fail_events: &[CanonicalEvent],
    pivot_step: u64,
    pivot_pass_ev: Option<&CanonicalEvent>,
    pivot_fail_ev: Option<&CanonicalEvent>,
) -> Option<FlippedOrder> {
    let pass_tail: Vec<&CanonicalEvent> = pass_events
        .iter()
        .filter(|e| e.step >= pivot_step && !matches!(e.kind, EventKind::RunEnd))
        .collect();
    let fail_tail: Vec<&CanonicalEvent> = fail_events
        .iter()
        .filter(|e| e.step >= pivot_step && !matches!(e.kind, EventKind::RunEnd))
        .collect();

    // Look for two events on the same non-empty shared resource whose thread order inverted.
    let mut resources: BTreeSet<&str> = BTreeSet::new();
    for ev in &fail_tail {
        if !ev.res.is_empty() {
            resources.insert(ev.res.as_str());
        }
    }
    for res in resources {
        let fail_res: Vec<&&CanonicalEvent> = fail_tail
            .iter()
            .filter(|e| e.res == res && !e.tid.is_empty())
            .collect();
        let pass_res: Vec<&&CanonicalEvent> = pass_tail
            .iter()
            .filter(|e| e.res == res && !e.tid.is_empty())
            .collect();
        if fail_res.len() < 2 || pass_res.len() < 2 {
            continue;
        }
        for i in 0..fail_res.len() {
            for j in (i + 1)..fail_res.len() {
                let f1 = fail_res[i];
                let f2 = fail_res[j];
                if f1.tid == f2.tid {
                    continue;
                }
                let p_pos_2 = pass_res.iter().position(|e| e.tid == f2.tid);
                let p_pos_1 = pass_res.iter().position(|e| e.tid == f1.tid);
                if let (Some(i2), Some(i1)) = (p_pos_2, p_pos_1) {
                    if i2 < i1 {
                        return Some(FlippedOrder {
                            first_event: format_event_summary(f1),
                            second_event: format_event_summary(f2),
                            shared_resource: res.to_string(),
                        });
                    }
                }
            }
        }
    }

    match (pivot_fail_ev, pivot_pass_ev) {
        (Some(fe), Some(pe)) => {
            let shared_resource = if !fe.res.is_empty() && fe.res == pe.res {
                fe.res.clone()
            } else if !fe.res.is_empty() {
                fe.res.clone()
            } else if !pe.res.is_empty() {
                pe.res.clone()
            } else {
                "scheduler".to_string()
            };
            Some(FlippedOrder {
                first_event: format_event_summary(fe),
                second_event: format_event_summary(pe),
                shared_resource,
            })
        }
        _ => None,
    }
}

fn build_minimal_events_diff(
    pass_events: &[CanonicalEvent],
    fail_events: &[CanonicalEvent],
    fallback_step: u64,
) -> (u64, Vec<MinimalEventDiffRow>) {
    let prefix_len = pass_events
        .iter()
        .zip(fail_events.iter())
        .take_while(|(p, f)| *p == *f)
        .count();

    let mut rows = Vec::new();
    let prefix_start = prefix_len.saturating_sub(4);
    for ev in &pass_events[prefix_start..prefix_len] {
        let summary = format_event_summary(ev);
        rows.push(MinimalEventDiffRow {
            step: ev.step,
            identical: true,
            pass_event: Some(summary.clone()),
            fail_event: Some(summary),
        });
    }

    let pass_rest = &pass_events[prefix_len..];
    let fail_rest = &fail_events[prefix_len..];
    let tail_len = pass_rest.len().max(fail_rest.len()).min(8);
    for i in 0..tail_len {
        let p = pass_rest.get(i);
        let f = fail_rest.get(i);
        let step = p.or(f).map(|e| e.step).unwrap_or(fallback_step);
        rows.push(MinimalEventDiffRow {
            step,
            identical: p == f,
            pass_event: p.map(format_event_summary),
            fail_event: f.map(format_event_summary),
        });
    }

    (prefix_len as u64, rows)
}

fn build_inconclusive_proof(
    cause_kind: &str,
    explanation: String,
    original_run_id: Option<String>,
    target: Option<String>,
    seed: Option<u64>,
    probes_executed: usize,
) -> CausalProof {
    CausalProof {
        schema_version: PROOF_SCHEMA_VERSION.to_string(),
        verdict: ProofVerdict::Inconclusive,
        cause_kind: cause_kind.to_string(),
        common_prefix_steps: 0,
        minimal_diff_size: 0,
        pivot: None,
        flipped_order: None,
        minimal_events_diff: Vec::new(),
        pass_twin: None,
        fail_twin: None,
        necessity_proven: false,
        sufficiency_proven: false,
        verification: ProofVerification::default(),
        explanation,
        original_run_id,
        target: target.clone(),
        seed,
        factor: None,
        build_evidence: None,
        probes_executed,
        outcome_breakdown: OutcomeBreakdown::default(),
        snapshot_stats: None,
        replay_target: target,
        replay_config: None,
        signature_matched: None,
    }
}

struct ScheduleWitness {
    branch_idx: usize,
    pass_rec: RunRecord,
    fail_rec: RunRecord,
    pivot: ProofPivot,
    common_prefix_steps: u64,
    flipped_order: Option<FlippedOrder>,
    minimal_events_diff: Vec<MinimalEventDiffRow>,
    verification: ProofVerification,
}

fn build_pass_fork_request(
    base_req: &RunRequest,
    fail_rec: &RunRecord,
    fail_dir: &Path,
    step: u64,
    alt_tid: u32,
    probe_depth: u32,
) -> RunRequest {
    let mut pass_req = base_req.clone();
    pass_req.mode = RunMode::Fork {
        parent_run_id: fail_rec.run_id.clone(),
        parent_dir: fail_dir.to_path_buf(),
        from_step: step,
    };
    pass_req.depth = probe_depth;
    pass_req.forced_step = Some(step);
    pass_req.forced_tid = Some(alt_tid);
    pass_req.seed = fail_rec.seed;
    pass_req.no_cache = true;
    pass_req
}

/// Verify a `TargetPass` candidate `cand_pass` by probing the corresponding `cand_fail`
/// (re-using `fail_rec` when `max_probes` is reached or the failure does not match),
/// checking strict prefix identity, and running cold `replay_run_and_verify` on both twins.
#[allow(clippy::too_many_arguments)]
fn verify_passing_candidate(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    guard: &ProveProbeGuard<'_>,
    warm_pool: Option<&WarmWorkerPool>,
    fail_rec: &RunRecord,
    expected_signature: Option<&ExpectedSignature>,
    bp: &BranchPoint,
    bp_idx: usize,
    alt_tid: u32,
    pass_req: &RunRequest,
    cand_pass: RunRecord,
    max_probes: usize,
    probes_executed: &mut usize,
    outcome_breakdown: &mut OutcomeBreakdown,
    warm_run_idx: &mut usize,
) -> Result<Option<ScheduleWitness>> {
    let k = bp.step;
    let mut fail_req = pass_req.clone();
    fail_req.forced_tid = Some(bp.chosen_tid);
    let cand_fail = if *probes_executed < max_probes {
        *probes_executed += 1;
        let run_idx = *warm_run_idx;
        *warm_run_idx += 1;
        let probed_fail =
            execute_run_with_optional_warm_pool(store, adapter, &fail_req, run_idx, warm_pool)?;
        guard.track(probed_fail.run_id.clone());
        outcome_breakdown.add_outcome(classify_outcome(&probed_fail));
        if classify_outcome(&probed_fail) == OutcomeClass::TargetFailure
            && is_matching_failure(fail_rec.status, probed_fail.status)
            && matches_expected_signature_for_candidate(expected_signature, fail_rec, &probed_fail)
        {
            probed_fail
        } else {
            guard.discard(&probed_fail.run_id);
            fail_rec.clone()
        }
    } else {
        fail_rec.clone()
    };
    let fail_is_original = cand_fail.run_id == fail_rec.run_id;

    let pass_dir = store.root().join(&cand_pass.run_id);
    let fail_twin_dir = store.root().join(&cand_fail.run_id);
    let pass_events = read_events_or_empty(&pass_dir)?;
    let fail_events = read_events_or_empty(&fail_twin_dir)?;

    let pass_prefix: Vec<CanonicalEvent> =
        pass_events.iter().filter(|e| e.step < k).cloned().collect();
    let fail_prefix: Vec<CanonicalEvent> =
        fail_events.iter().filter(|e| e.step < k).cloned().collect();
    let prefix_identical = serialize_events(&pass_prefix)? == serialize_events(&fail_prefix)?;
    if !prefix_identical {
        guard.discard(&cand_pass.run_id);
        if !fail_is_original {
            guard.discard(&cand_fail.run_id);
        }
        return Ok(None);
    }

    let pass_replayed_identical = replay_run_and_verify(
        store,
        adapter,
        &cand_pass,
        pass_req,
        probes_executed,
        Some(guard),
    )?;
    let fail_replayed_identical = replay_run_and_verify(
        store,
        adapter,
        &cand_fail,
        &fail_req,
        probes_executed,
        Some(guard),
    )?;

    if !pass_replayed_identical || !fail_replayed_identical {
        guard.discard(&cand_pass.run_id);
        if !fail_is_original {
            guard.discard(&cand_fail.run_id);
        }
        return Ok(None);
    }

    let pass_tid_str = format!("T{alt_tid}");
    let fail_tid_str = format!("T{}", bp.chosen_tid);
    let pivot_pass_ev = pass_events
        .iter()
        .find(|e| e.step == k && e.tid == pass_tid_str)
        .or_else(|| pass_events.iter().find(|e| e.step >= k));
    let pivot_fail_ev = fail_events
        .iter()
        .find(|e| e.step == k && e.tid == fail_tid_str)
        .or_else(|| fail_events.iter().find(|e| e.step >= k));

    let pass_loc = pivot_pass_ev
        .map(|e| e.loc.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| bp.loc.clone());
    let pass_op = pivot_pass_ev
        .map(|e| e.op.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| bp.op.clone());
    let fail_loc = pivot_fail_ev
        .map(|e| e.loc.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| bp.loc.clone());
    let fail_op = pivot_fail_ev
        .map(|e| e.op.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| bp.op.clone());

    let pivot = ProofPivot {
        step: k,
        pass_tid: pass_tid_str,
        pass_loc,
        pass_op,
        fail_tid: fail_tid_str,
        fail_loc,
        fail_op,
    };
    let (common_prefix_steps, minimal_events_diff) =
        build_minimal_events_diff(&pass_events, &fail_events, k);
    let flipped_order = extract_flipped_order(
        &pass_events,
        &fail_events,
        k,
        pivot_pass_ev,
        pivot_fail_ev,
    );

    Ok(Some(ScheduleWitness {
        branch_idx: bp_idx,
        pass_rec: cand_pass,
        fail_rec: cand_fail,
        pivot,
        common_prefix_steps,
        flipped_order,
        minimal_events_diff,
        verification: ProofVerification {
            pass_replayed_identical,
            fail_replayed_identical,
            prefix_identical,
        },
    }))
}

fn accept_witness(
    best_ref: &mut Option<ScheduleWitness>,
    witness: ScheduleWitness,
    guard: &ProveProbeGuard<'_>,
) {
    let should_replace = best_ref
        .as_ref()
        .is_none_or(|prev| witness.branch_idx > prev.branch_idx);
    if should_replace {
        if let Some(prev) = best_ref.take() {
            guard.discard(&prev.pass_rec.run_id);
            guard.discard(&prev.fail_rec.run_id);
        }
        *best_ref = Some(witness);
    } else {
        guard.discard(&witness.pass_rec.run_id);
        guard.discard(&witness.fail_rec.run_id);
    }
}

struct ParallelCandidateTask {
    bp_idx: usize,
    alt_tid: u32,
    probe_depth: u32,
    is_last_for_bp: bool,
}

/// Search `phase_indices` in priority order using parallel waves of up to `effective_jobs`
/// `cand_pass` probes, selecting the lowest-index verified passing candidate deterministically.
#[allow(clippy::too_many_arguments)]
fn search_linear_phase_parallel(
    phase_indices: &[usize],
    branch_points: &[BranchPoint],
    probed_cache: &mut HashMap<usize, bool>,
    best_ref: &mut Option<ScheduleWitness>,
    pool: &rayon::ThreadPool,
    effective_jobs: usize,
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    guard: &ProveProbeGuard<'_>,
    warm_pool: Option<&WarmWorkerPool>,
    fail_rec: &RunRecord,
    expected_signature: Option<&ExpectedSignature>,
    fail_dir: &Path,
    base_req: &RunRequest,
    max_probes: usize,
    probes_executed: &mut usize,
    outcome_breakdown: &mut OutcomeBreakdown,
    warm_run_idx: &mut usize,
) -> Result<bool> {
    let depth_candidates: Vec<u32> = if base_req.depth > 0 {
        vec![base_req.depth, 0]
    } else {
        vec![base_req.depth]
    };

    let mut candidates = Vec::new();
    let mut queued_bps = BTreeSet::new();
    for &bp_idx in phase_indices {
        if probed_cache.contains_key(&bp_idx) || !queued_bps.insert(bp_idx) {
            continue;
        }
        let bp = &branch_points[bp_idx];
        let total_pairs = bp.alternatives.len() * depth_candidates.len();
        let mut pair_idx = 0usize;
        for &alt_tid in &bp.alternatives {
            for &probe_depth in &depth_candidates {
                pair_idx += 1;
                candidates.push(ParallelCandidateTask {
                    bp_idx,
                    alt_tid,
                    probe_depth,
                    is_last_for_bp: pair_idx == total_pairs,
                });
            }
        }
    }

    let mut offset = 0usize;
    while offset < candidates.len() && *probes_executed < max_probes {
        let remaining_budget = max_probes.saturating_sub(*probes_executed);
        let wave_len = effective_jobs
            .min(remaining_budget)
            .min(candidates.len() - offset);
        if wave_len == 0 {
            break;
        }
        let wave = &candidates[offset..offset + wave_len];
        offset += wave_len;
        let run_idx_base = *warm_run_idx;
        *warm_run_idx += wave.len();

        let mut wave_outcomes: Vec<(usize, &ParallelCandidateTask, RunRequest, Result<RunRecord>)> =
            pool.install(|| {
                wave.par_iter()
                    .enumerate()
                    .map(|(batch_idx, cand)| {
                        let k = branch_points[cand.bp_idx].step;
                        let pass_req = build_pass_fork_request(
                            base_req,
                            fail_rec,
                            fail_dir,
                            k,
                            cand.alt_tid,
                            cand.probe_depth,
                        );
                        let res = execute_run_with_optional_warm_pool(
                            store,
                            adapter,
                            &pass_req,
                            run_idx_base + batch_idx,
                            warm_pool,
                        );
                        if let Ok(ref rec) = res {
                            guard.track(rec.run_id.clone());
                        }
                        (batch_idx, cand, pass_req, res)
                    })
                    .collect()
            });

        wave_outcomes.sort_by_key(|(batch_idx, _, _, _)| *batch_idx);

        // Record executed probe counts & outcomes, and propagate any worker error after
        // ensuring all non-winning runs in the wave are tracked in `guard`.
        let mut first_err: Option<anyhow::Error> = None;
        let mut ready = Vec::with_capacity(wave_outcomes.len());
        for (_, cand, pass_req, res) in wave_outcomes {
            *probes_executed += 1;
            match res {
                Ok(cand_pass) => {
                    outcome_breakdown.add_outcome(classify_outcome(&cand_pass));
                    ready.push((cand, pass_req, cand_pass));
                }
                Err(e) => {
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
            }
        }
        if let Some(err) = first_err {
            for (_, _, cand_pass) in &ready {
                guard.discard(&cand_pass.run_id);
            }
            return Err(err);
        }

        let mut winning_witness: Option<ScheduleWitness> = None;
        for (cand, pass_req, cand_pass) in ready {
            if winning_witness.is_some() {
                guard.discard(&cand_pass.run_id);
                continue;
            }
            if classify_outcome(&cand_pass) != OutcomeClass::TargetPass {
                guard.discard(&cand_pass.run_id);
                if cand.is_last_for_bp {
                    probed_cache.insert(cand.bp_idx, false);
                }
                continue;
            }
            let bp = &branch_points[cand.bp_idx];
            match verify_passing_candidate(
                store,
                adapter,
                guard,
                warm_pool,
                fail_rec,
                expected_signature,
                bp,
                cand.bp_idx,
                cand.alt_tid,
                &pass_req,
                cand_pass,
                max_probes,
                probes_executed,
                outcome_breakdown,
                warm_run_idx,
            )? {
                Some(witness) => {
                    probed_cache.insert(cand.bp_idx, true);
                    winning_witness = Some(witness);
                }
                None => {
                    if cand.is_last_for_bp {
                        probed_cache.insert(cand.bp_idx, false);
                    }
                }
            }
        }

        if let Some(w) = winning_witness {
            accept_witness(best_ref, w, guard);
            return Ok(true);
        }
    }

    Ok(false)
}

/// Prove whether a failing run's bug is caused by a single counterfactual scheduling
/// decision (`PROVEN_CAUSAL`), is deterministic even with zero preemptions (`PROVEN_DETERMINISTIC`),
/// or cannot be proven (`INCONCLUSIVE`).
pub fn prove_schedule_causation(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    fail_run_id: &str,
    config: &ProveConfig,
) -> Result<CausalProof> {
    let (fail_rec, fail_dir) = store.read_run_record(fail_run_id)?;
    if fail_rec.status.is_pass() {
        bail!(
            "run '{}' has status '{}'; expected a failing run",
            fail_rec.run_id,
            fail_rec.status
        );
    }

    let proof_path = default_proof_path(&fail_dir, config);
    if let Some(proof) = check_non_provable_outcome(&fail_rec, "a counterfactual schedule proof") {
        let proof = proof.with_signature_match(config.expected_signature.as_ref(), Some(&fail_rec));
        proof.write_proof_file(&proof_path)?;
        return Ok(proof);
    }

    let guard = ProveProbeGuard::new(store, config, &[&fail_rec.run_id]);
    let mut outcome_breakdown = OutcomeBreakdown::default();
    outcome_breakdown.add_outcome(classify_outcome(&fail_rec));

    let base_req = build_request_from_record(&fail_rec, config);
    let warm_pool = create_warm_pool_with_options(
        adapter,
        &base_req,
        config.max_probes.max(2),
        config.jobs,
        config.no_warm_pool,
        false,
    )?;
    let mut probes_executed = 0usize;
    let mut warm_run_idx = 0usize;

    // Step 2: Load or derive candidate branch points.
    let bp_path = fail_dir.join("branch_points.json");
    let has_schedule = fail_dir.join("schedule.bin").is_file();
    let mut branch_points = if bp_path.is_file() {
        parse_branch_points_file(&bp_path)?
    } else if config.record_branch_points && has_schedule {
        let mut replay_req = base_req.clone();
        replay_req.mode = RunMode::Replay {
            parent_run_id: fail_rec.run_id.clone(),
            parent_dir: fail_dir.clone(),
        };
        replay_req.record_branch_points = true;
        replay_req.no_cache = true;
        probes_executed += 1;
        let replay_rec = execute_single_run(store, adapter, &replay_req)?;
        guard.track(replay_rec.run_id.clone());
        outcome_breakdown.add_outcome(classify_outcome(&replay_rec));
        let replay_dir = store.root().join(&replay_rec.run_id);

        if replay_rec.status == RunStatus::Divergence {
            guard.discard(&replay_rec.run_id);
            let mut proof = build_inconclusive_proof(
                "non_deterministic_replay",
                format!(
                    "Replaying run '{}' to record branch points diverged ({}), indicating uncaptured non-determinism.",
                    fail_rec.run_id,
                    replay_rec
                        .failure
                        .as_ref()
                        .map(|f| f.message.as_str())
                        .unwrap_or("replay divergence")
                ),
                Some(fail_rec.run_id.clone()),
                Some(fail_rec.target.clone()),
                Some(fail_rec.seed),
                probes_executed,
            )
            .with_replay_metadata(&base_req, Some(&fail_rec))
            .with_signature_match(config.expected_signature.as_ref(), Some(&fail_rec));
            proof.outcome_breakdown = outcome_breakdown;
            proof.write_proof_file(&proof_path)?;
            return Ok(proof);
        }

        let replay_bp_path = replay_dir.join("branch_points.json");
        let pts = if replay_bp_path.is_file() {
            parse_branch_points_file(&replay_bp_path)?
        } else {
            let sched = Schedule::read_from_file(&fail_dir.join("schedule.bin")).ok();
            let events = read_events_or_empty(&fail_dir)?;
            derive_branch_points_from_trace(sched.as_ref(), &events)
        };
        guard.discard(&replay_rec.run_id);
        pts
    } else {
        let sched_path = fail_dir.join("schedule.bin");
        let sched = if sched_path.is_file() {
            Schedule::read_from_file(&sched_path).ok()
        } else {
            None
        };
        let events = read_events_or_empty(&fail_dir)?;
        derive_branch_points_from_trace(sched.as_ref(), &events)
    };

    let failure_step = if fail_rec.steps > 0 {
        fail_rec
            .failure
            .as_ref()
            .and_then(|f| f.step)
            .unwrap_or(fail_rec.steps)
            .max(1)
    } else {
        fail_rec
            .failure
            .as_ref()
            .and_then(|f| f.step)
            .unwrap_or(0)
    };

    branch_points.retain(|bp| bp.step >= 1 && bp.step <= failure_step && !bp.alternatives.is_empty());
    branch_points.sort_by_key(|bp| bp.step);

    // Step 3: Probe branch points from latest to earliest (tail scan + binary search when B.len() > 8).
    let mut probed_cache: HashMap<usize, bool> = HashMap::new();
    let mut best_witness: Option<ScheduleWitness> = None;

    let try_probe_idx = |idx: usize,
                         best_ref: &mut Option<ScheduleWitness>,
                         probed_cache: &mut HashMap<usize, bool>,
                         probes_executed: &mut usize,
                         outcome_breakdown: &mut OutcomeBreakdown,
                         warm_run_idx: &mut usize|
     -> Result<bool> {
        if let Some(&cached) = probed_cache.get(&idx) {
            return Ok(cached);
        }
        let bp = &branch_points[idx];
        let k = bp.step;

        let depth_candidates: Vec<u32> = if base_req.depth > 0 {
            vec![base_req.depth, 0]
        } else {
            vec![base_req.depth]
        };

        for &alt_tid in &bp.alternatives {
            for &probe_depth in &depth_candidates {
                if *probes_executed >= config.max_probes {
                    break;
                }
                let pass_req = build_pass_fork_request(
                    &base_req,
                    &fail_rec,
                    &fail_dir,
                    k,
                    alt_tid,
                    probe_depth,
                );
                *probes_executed += 1;
                let run_idx = *warm_run_idx;
                *warm_run_idx += 1;

                let cand_pass = execute_run_with_optional_warm_pool(
                    store,
                    adapter,
                    &pass_req,
                    run_idx,
                    warm_pool.as_ref(),
                )?;
                guard.track(cand_pass.run_id.clone());
                outcome_breakdown.add_outcome(classify_outcome(&cand_pass));
                if classify_outcome(&cand_pass) != OutcomeClass::TargetPass {
                    guard.discard(&cand_pass.run_id);
                    continue;
                }

                if let Some(witness) = verify_passing_candidate(
                    store,
                    adapter,
                    &guard,
                    warm_pool.as_ref(),
                    &fail_rec,
                    config.expected_signature.as_ref(),
                    bp,
                    idx,
                    alt_tid,
                    &pass_req,
                    cand_pass,
                    config.max_probes,
                    probes_executed,
                    outcome_breakdown,
                    warm_run_idx,
                )? {
                    accept_witness(best_ref, witness, &guard);
                    probed_cache.insert(idx, true);
                    return Ok(true);
                }
            }
        }

        probed_cache.insert(idx, false);
        Ok(false)
    };

    if !branch_points.is_empty() && probes_executed < config.max_probes {
        let len = branch_points.len();
        let effective_jobs = config.jobs.filter(|&j| j > 1);
        let switch_indices: Vec<usize> = {
            let mut si = Vec::new();
            for i in 1..len {
                if branch_points[i].chosen_tid != branch_points[i - 1].chosen_tid {
                    if i + 1 < len {
                        si.push(i + 1);
                    }
                    si.push(i);
                    si.push(i - 1);
                }
            }
            si.sort_unstable();
            si.dedup();
            si
        };
        let tail_start = len.saturating_sub(4);

        if let Some(jobs) = effective_jobs {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(jobs)
                .build()
                .context("failed to build rayon thread pool for prove")?;

            let mut found_in_hint = false;
            if let Some(ds) = config.deciding_step {
                let prev_step = ds.saturating_sub(1);
                let hint_indices: Vec<usize> = branch_points
                    .iter()
                    .enumerate()
                    .filter_map(|(idx, bp)| (bp.step == prev_step || bp.step == ds).then_some(idx))
                    .rev()
                    .collect();
                found_in_hint = search_linear_phase_parallel(
                    &hint_indices,
                    &branch_points,
                    &mut probed_cache,
                    &mut best_witness,
                    &pool,
                    jobs,
                    store,
                    adapter,
                    &guard,
                    warm_pool.as_ref(),
                    &fail_rec,
                    config.expected_signature.as_ref(),
                    &fail_dir,
                    &base_req,
                    config.max_probes,
                    &mut probes_executed,
                    &mut outcome_breakdown,
                    &mut warm_run_idx,
                )?;
            }

            let mut found_in_switches = found_in_hint;
            if !found_in_switches {
                let rev_switches: Vec<usize> = switch_indices.iter().copied().rev().collect();
                found_in_switches = search_linear_phase_parallel(
                    &rev_switches,
                    &branch_points,
                    &mut probed_cache,
                    &mut best_witness,
                    &pool,
                    jobs,
                    store,
                    adapter,
                    &guard,
                    warm_pool.as_ref(),
                    &fail_rec,
                    config.expected_signature.as_ref(),
                    &fail_dir,
                    &base_req,
                    config.max_probes,
                    &mut probes_executed,
                    &mut outcome_breakdown,
                    &mut warm_run_idx,
                )?;
            }

            let mut found_in_tail = found_in_switches;
            if !found_in_tail {
                let rev_tail: Vec<usize> = (tail_start..len).rev().collect();
                found_in_tail = search_linear_phase_parallel(
                    &rev_tail,
                    &branch_points,
                    &mut probed_cache,
                    &mut best_witness,
                    &pool,
                    jobs,
                    store,
                    adapter,
                    &guard,
                    warm_pool.as_ref(),
                    &fail_rec,
                    config.expected_signature.as_ref(),
                    &fail_dir,
                    &base_req,
                    config.max_probes,
                    &mut probes_executed,
                    &mut outcome_breakdown,
                    &mut warm_run_idx,
                )?;
            }

            if !found_in_tail && tail_start > 0 && probes_executed < config.max_probes {
                if len > 8
                    && try_probe_idx(
                        0,
                        &mut best_witness,
                        &mut probed_cache,
                        &mut probes_executed,
                        &mut outcome_breakdown,
                        &mut warm_run_idx,
                    )?
                {
                    let mut lo = 0usize;
                    let mut hi = tail_start;
                    while lo + 1 < hi && probes_executed < config.max_probes {
                        let mid = lo + (hi - lo) / 2;
                        if try_probe_idx(
                            mid,
                            &mut best_witness,
                            &mut probed_cache,
                            &mut probes_executed,
                            &mut outcome_breakdown,
                            &mut warm_run_idx,
                        )? {
                            lo = mid;
                        } else {
                            hi = mid;
                        }
                    }
                } else {
                    let rev_head: Vec<usize> = (0..tail_start).rev().collect();
                    let _ = search_linear_phase_parallel(
                        &rev_head,
                        &branch_points,
                        &mut probed_cache,
                        &mut best_witness,
                        &pool,
                        jobs,
                        store,
                        adapter,
                        &guard,
                        warm_pool.as_ref(),
                        &fail_rec,
                        config.expected_signature.as_ref(),
                        &fail_dir,
                        &base_req,
                        config.max_probes,
                        &mut probes_executed,
                        &mut outcome_breakdown,
                        &mut warm_run_idx,
                    )?;
                }
            }
        } else {
            let mut found_in_hint = false;
            if let Some(ds) = config.deciding_step {
                let prev_step = ds.saturating_sub(1);
                let hint_indices: Vec<usize> = branch_points
                    .iter()
                    .enumerate()
                    .filter_map(|(idx, bp)| (bp.step == prev_step || bp.step == ds).then_some(idx))
                    .collect();
                for idx in hint_indices {
                    if probes_executed >= config.max_probes {
                        break;
                    }
                    if try_probe_idx(
                        idx,
                        &mut best_witness,
                        &mut probed_cache,
                        &mut probes_executed,
                        &mut outcome_breakdown,
                        &mut warm_run_idx,
                    )? {
                        found_in_hint = true;
                    }
                }
            }

            // Phase 1: Prioritize actual thread-switch branch points and their immediate
            // neighbors (latest first), since concurrency bugs trigger at preemptions/handoffs.
            let mut found_in_switches = found_in_hint;
            if !found_in_switches {
                for &idx in switch_indices.iter().rev() {
                    if probes_executed >= config.max_probes {
                        break;
                    }
                    if try_probe_idx(
                        idx,
                        &mut best_witness,
                        &mut probed_cache,
                        &mut probes_executed,
                        &mut outcome_breakdown,
                        &mut warm_run_idx,
                    )? {
                        found_in_switches = true;
                        break;
                    }
                }
            }

            let mut found_in_tail = found_in_switches;
            if !found_in_tail {
                for idx in (tail_start..len).rev() {
                    if probes_executed >= config.max_probes {
                        break;
                    }
                    if try_probe_idx(
                        idx,
                        &mut best_witness,
                        &mut probed_cache,
                        &mut probes_executed,
                        &mut outcome_breakdown,
                        &mut warm_run_idx,
                    )? {
                        found_in_tail = true;
                        break;
                    }
                }
            }

            if !found_in_tail && tail_start > 0 && probes_executed < config.max_probes {
                if len > 8
                    && try_probe_idx(
                        0,
                        &mut best_witness,
                        &mut probed_cache,
                        &mut probes_executed,
                        &mut outcome_breakdown,
                        &mut warm_run_idx,
                    )?
                {
                    let mut lo = 0usize;
                    let mut hi = tail_start;
                    while lo + 1 < hi && probes_executed < config.max_probes {
                        let mid = lo + (hi - lo) / 2;
                        if try_probe_idx(
                            mid,
                            &mut best_witness,
                            &mut probed_cache,
                            &mut probes_executed,
                            &mut outcome_breakdown,
                            &mut warm_run_idx,
                        )? {
                            lo = mid;
                        } else {
                            hi = mid;
                        }
                    }
                } else {
                    for idx in (0..tail_start).rev() {
                        if probes_executed >= config.max_probes {
                            break;
                        }
                        if try_probe_idx(
                            idx,
                            &mut best_witness,
                            &mut probed_cache,
                            &mut probes_executed,
                            &mut outcome_breakdown,
                            &mut warm_run_idx,
                        )? {
                            break;
                        }
                    }
                }
            }
        }
    }

    if let Some(w) = best_witness {
        guard.protect(&w.pass_rec.run_id);
        guard.protect(&w.fail_rec.run_id);
        let explanation = format!(
            "At step {} (after {} identical prefix events), scheduling {} ({} at {}) instead of {} ({} at {}) switches the outcome from {} to PASS.",
            w.pivot.step,
            w.common_prefix_steps,
            w.pivot.pass_tid,
            w.pivot.pass_op,
            if w.pivot.pass_loc.is_empty() { "<unknown>" } else { &w.pivot.pass_loc },
            w.pivot.fail_tid,
            w.pivot.fail_op,
            if w.pivot.fail_loc.is_empty() { "<unknown>" } else { &w.pivot.fail_loc },
            w.fail_rec.status,
        );
        let proof = CausalProof {
            schema_version: PROOF_SCHEMA_VERSION.to_string(),
            verdict: ProofVerdict::ProvenCausal,
            cause_kind: "single_schedule_switch".to_string(),
            common_prefix_steps: w.common_prefix_steps,
            minimal_diff_size: 1,
            pivot: Some(w.pivot),
            flipped_order: w.flipped_order,
            minimal_events_diff: w.minimal_events_diff,
            pass_twin: Some(TwinRunSummary::from_record(&w.pass_rec)),
            fail_twin: Some(TwinRunSummary::from_record(&w.fail_rec)),
            necessity_proven: true,
            sufficiency_proven: true,
            verification: w.verification,
            explanation,
            original_run_id: Some(fail_rec.run_id.clone()),
            target: Some(fail_rec.target.clone()),
            seed: Some(fail_rec.seed),
            factor: None,
            build_evidence: None,
            probes_executed,
            outcome_breakdown,
            snapshot_stats: None,
            replay_target: None,
            replay_config: None,
            signature_matched: None,
        }
        .with_replay_metadata(&base_req, Some(&fail_rec))
        .with_signature_match(config.expected_signature.as_ref(), Some(&fail_rec));
        proof.write_proof_file(&proof_path)?;
        return Ok(proof);
    }

    // Step 4: Check whether the failure is deterministic with zero preemptions (depth=1).
    let budget_exhausted = probes_executed >= config.max_probes;
    if !budget_exhausted {
        let mut det_req = base_req.clone();
        det_req.mode = RunMode::Check;
        det_req.strategy = StrategyKind::Pct;
        det_req.depth = 1;
        det_req.seed = fail_rec.seed;
        det_req.no_cache = true;
        probes_executed += 1;

        let det_rec = execute_run_with_optional_warm_pool(
            store,
            adapter,
            &det_req,
            warm_run_idx,
            warm_pool.as_ref(),
        )?;
        guard.track(det_rec.run_id.clone());
        outcome_breakdown.add_outcome(classify_outcome(&det_rec));
        if classify_outcome(&det_rec) == OutcomeClass::TargetFailure
            && is_matching_failure(fail_rec.status, det_rec.status)
            && matches_expected_signature_for_candidate(
                config.expected_signature.as_ref(),
                &fail_rec,
                &det_rec,
            )
        {
            let det_replayed = replay_run_and_verify(
                store,
                adapter,
                &det_rec,
                &det_req,
                &mut probes_executed,
                Some(&guard),
            )?;
            if det_replayed {
                guard.protect(&det_rec.run_id);
                let explanation = format!(
                    "Failure reproduces deterministically with 0 schedule switches (PCT depth=1, seed={}) and replays identically ({}), establishing a deterministic non-scheduling bug.",
                    det_rec.seed, det_rec.status
                );
                let proof = CausalProof {
                    schema_version: PROOF_SCHEMA_VERSION.to_string(),
                    verdict: ProofVerdict::ProvenDeterministic,
                    cause_kind: "deterministic_bug".to_string(),
                    common_prefix_steps: det_rec.steps,
                    minimal_diff_size: 0,
                    pivot: None,
                    flipped_order: None,
                    minimal_events_diff: Vec::new(),
                    pass_twin: None,
                    fail_twin: Some(TwinRunSummary::from_record(&det_rec)),
                    necessity_proven: true,
                    sufficiency_proven: true,
                    verification: ProofVerification {
                        pass_replayed_identical: false,
                        fail_replayed_identical: true,
                        prefix_identical: true,
                    },
                    explanation,
                    original_run_id: Some(fail_rec.run_id.clone()),
                    target: Some(fail_rec.target.clone()),
                    seed: Some(fail_rec.seed),
                    factor: None,
                    build_evidence: None,
                    probes_executed,
                    outcome_breakdown,
                    snapshot_stats: None,
                    replay_target: None,
                    replay_config: None,
                    signature_matched: None,
                }
                .with_replay_metadata(&base_req, Some(&fail_rec))
                .with_signature_match(config.expected_signature.as_ref(), Some(&fail_rec));
                proof.write_proof_file(&proof_path)?;
                return Ok(proof);
            }
        }
        guard.discard(&det_rec.run_id);
    }

    let cause_kind = if budget_exhausted && !branch_points.is_empty() {
        "probe_budget_exhausted"
    } else {
        "no_single_switch_witness"
    };
    let mut proof = build_inconclusive_proof(
        cause_kind,
        format!(
            "No single scheduling branch-point flip turned '{}' into PASS within {} probes (candidate branch points: {}).",
            fail_rec.run_id,
            probes_executed,
            branch_points.len()
        ),
        Some(fail_rec.run_id.clone()),
        Some(fail_rec.target.clone()),
        Some(fail_rec.seed),
        probes_executed,
    )
    .with_replay_metadata(&base_req, Some(&fail_rec))
    .with_signature_match(config.expected_signature.as_ref(), Some(&fail_rec));
    proof.outcome_breakdown = outcome_breakdown;
    proof.write_proof_file(&proof_path)?;
    Ok(proof)
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum ActivePerturbation {
    ClockChaos,
    ClockEpoch(ClockEpoch),
    ListdirShuffle,
    HermeticFs,
    FailOnUnhermeticFs,
    ScrubEnv,
    GcChaos,
    TestOrderSeed(u64),
    CheckStateLeak,
    DetectSubprocess,
    DetectLockCycles,
    DetectRaces,
    CheckResourceLeaks,
    CancelChaos,
    SeedEntropy,
    SpuriousWakeups,
    StaleReads,
    TimeoutChaos,
    InterruptChaos,
    CollectionShuffle,
    CheckStaticMutation,
    DetectPortLeaks,
    DetectCheckThenAct,
    DetectFragileAsserts,
    ShuffleClasspath,
    StepCostNs(u64),
    SleepJitterPct(u32),
    FailOnUnmanaged,
    FailOnExternalIo,
    FaultInject(String),
    UnmanagedPolicy(crate::schema::UnmanagedPolicy),
    ExecutorDescriptors(String),
    QueueDelayMaxMs(u64),
    FaultSpec(crate::fault_spec::FaultRule),
}

impl ActivePerturbation {
    fn name(&self) -> &'static str {
        match self {
            ActivePerturbation::ClockChaos => "clockChaos",
            ActivePerturbation::ClockEpoch(_) => "clockEpoch",
            ActivePerturbation::ListdirShuffle => "listdirShuffle",
            ActivePerturbation::HermeticFs => "hermeticFs",
            ActivePerturbation::FailOnUnhermeticFs => "failOnUnhermeticFs",
            ActivePerturbation::ScrubEnv => "scrubEnv",
            ActivePerturbation::GcChaos => "gcChaos",
            ActivePerturbation::TestOrderSeed(_) => "testOrderSeed",
            ActivePerturbation::CheckStateLeak => "checkStateLeak",
            ActivePerturbation::DetectSubprocess => "detectSubprocess",
            ActivePerturbation::DetectLockCycles => "detectLockCycles",
            ActivePerturbation::DetectRaces => "detectRaces",
            ActivePerturbation::CheckResourceLeaks => "checkResourceLeaks",
            ActivePerturbation::CancelChaos => "cancelChaos",
            ActivePerturbation::SeedEntropy => "seedEntropy",
            ActivePerturbation::SpuriousWakeups => "spuriousWakeups",
            ActivePerturbation::StaleReads => "staleReads",
            ActivePerturbation::TimeoutChaos => "timeoutChaos",
            ActivePerturbation::InterruptChaos => "interruptChaos",
            ActivePerturbation::CollectionShuffle => "collectionShuffle",
            ActivePerturbation::CheckStaticMutation => "checkStaticMutation",
            ActivePerturbation::DetectPortLeaks => "detectPortLeaks",
            ActivePerturbation::DetectCheckThenAct => "detectCheckThenAct",
            ActivePerturbation::DetectFragileAsserts => "detectFragileAsserts",
            ActivePerturbation::ShuffleClasspath => "shuffleClasspath",
            ActivePerturbation::StepCostNs(_) => "stepCostNs",
            ActivePerturbation::SleepJitterPct(_) => "sleepJitterPct",
            ActivePerturbation::FailOnUnmanaged => "failOnUnmanaged",
            ActivePerturbation::FailOnExternalIo => "failOnExternalIo",
            ActivePerturbation::FaultInject(_) => "faultInject",
            ActivePerturbation::UnmanagedPolicy(_) => "unmanagedPolicy",
            ActivePerturbation::ExecutorDescriptors(_) => "executorDescriptors",
            ActivePerturbation::QueueDelayMaxMs(_) => "queueDelayMaxMs",
            ActivePerturbation::FaultSpec(_) => "faultSpecs",
        }
    }

    fn pass_value(&self) -> String {
        match self {
            ActivePerturbation::ClockEpoch(_)
            | ActivePerturbation::TestOrderSeed(_)
            | ActivePerturbation::StepCostNs(_)
            | ActivePerturbation::SleepJitterPct(_)
            | ActivePerturbation::FaultInject(_)
            | ActivePerturbation::UnmanagedPolicy(_)
            | ActivePerturbation::ExecutorDescriptors(_)
            | ActivePerturbation::QueueDelayMaxMs(_)
            | ActivePerturbation::FaultSpec(_) => "none".to_string(),
            _ => "false".to_string(),
        }
    }

    fn fail_value(&self) -> String {
        match self {
            ActivePerturbation::ClockEpoch(e) => e.to_string(),
            ActivePerturbation::TestOrderSeed(s) => s.to_string(),
            ActivePerturbation::StepCostNs(ns) => ns.to_string(),
            ActivePerturbation::SleepJitterPct(pct) => pct.to_string(),
            ActivePerturbation::FaultInject(spec) => spec.clone(),
            ActivePerturbation::UnmanagedPolicy(p) => p.as_str().to_string(),
            ActivePerturbation::ExecutorDescriptors(path) => path.clone(),
            ActivePerturbation::QueueDelayMaxMs(ms) => ms.to_string(),
            ActivePerturbation::FaultSpec(rule) => rule.to_inline_string(),
            _ => "true".to_string(),
        }
    }

    fn set_enabled(&self, req: &mut RunRequest, enabled: bool) {
        let p = &mut req.perturbations;
        match self {
            ActivePerturbation::ClockChaos => p.clock_chaos = enabled,
            ActivePerturbation::ClockEpoch(e) => p.clock_epoch = enabled.then_some(*e),
            ActivePerturbation::ListdirShuffle => p.listdir_shuffle = enabled,
            ActivePerturbation::HermeticFs => p.hermetic_fs = enabled,
            ActivePerturbation::FailOnUnhermeticFs => p.fail_on_unhermetic_fs = enabled,
            ActivePerturbation::ScrubEnv => p.scrub_env = enabled,
            ActivePerturbation::GcChaos => p.gc_chaos = enabled,
            ActivePerturbation::TestOrderSeed(s) => p.test_order_seed = enabled.then_some(*s),
            ActivePerturbation::CheckStateLeak => p.check_state_leak = enabled,
            ActivePerturbation::DetectSubprocess => p.detect_subprocess = enabled,
            ActivePerturbation::DetectLockCycles => p.detect_lock_cycles = enabled,
            ActivePerturbation::DetectRaces => p.detect_races = enabled,
            ActivePerturbation::CheckResourceLeaks => p.check_resource_leaks = enabled,
            ActivePerturbation::CancelChaos => p.cancel_chaos = enabled,
            ActivePerturbation::SeedEntropy => p.seed_entropy = enabled,
            ActivePerturbation::SpuriousWakeups => p.spurious_wakeups = enabled,
            ActivePerturbation::StaleReads => p.stale_reads = enabled,
            ActivePerturbation::TimeoutChaos => p.timeout_chaos = enabled,
            ActivePerturbation::InterruptChaos => p.interrupt_chaos = enabled,
            ActivePerturbation::CollectionShuffle => p.collection_shuffle = enabled,
            ActivePerturbation::CheckStaticMutation => p.check_static_mutation = enabled,
            ActivePerturbation::DetectPortLeaks => p.detect_port_leaks = enabled,
            ActivePerturbation::DetectCheckThenAct => p.detect_check_then_act = enabled,
            ActivePerturbation::DetectFragileAsserts => p.detect_fragile_asserts = enabled,
            ActivePerturbation::ShuffleClasspath => p.shuffle_classpath = enabled,
            ActivePerturbation::StepCostNs(ns) => p.step_cost_ns = enabled.then_some(*ns),
            ActivePerturbation::SleepJitterPct(pct) => {
                p.sleep_jitter_pct = enabled.then_some(*pct)
            }
            ActivePerturbation::FailOnUnmanaged => p.fail_on_unmanaged = enabled,
            ActivePerturbation::FailOnExternalIo => req.fail_on_external_io = enabled,
            ActivePerturbation::FaultInject(spec) => {
                if enabled {
                    if !req.fault_inject.contains(spec) {
                        req.fault_inject.push(spec.clone());
                    }
                } else {
                    req.fault_inject.retain(|f| f != spec);
                }
            }
            ActivePerturbation::UnmanagedPolicy(policy) => {
                p.unmanaged_policy = enabled.then_some(*policy);
            }
            ActivePerturbation::ExecutorDescriptors(path) => {
                p.executor_descriptors = enabled.then(|| path.clone());
            }
            ActivePerturbation::QueueDelayMaxMs(ms) => {
                p.queue_delay_max_ms = enabled.then_some(*ms);
            }
            ActivePerturbation::FaultSpec(rule) => {
                if enabled {
                    if !p.fault_specs.contains(rule) {
                        p.fault_specs.push(rule.clone());
                    }
                } else {
                    p.fault_specs.retain(|r| r != rule);
                }
            }
        }
    }
}

fn preferred_perturbation_for_failure(rec: &RunRecord) -> Option<ActivePerturbation> {
    let kind_lower = rec
        .failure
        .as_ref()
        .map(|f| f.kind.to_ascii_lowercase())
        .unwrap_or_default();
    let msg_lower = rec
        .failure
        .as_ref()
        .map(|f| f.message.to_ascii_lowercase())
        .unwrap_or_default();

    let is_port_leak = matches!(kind_lower.as_str(), "port_leak" | "portleak")
        || [
            "port leak",
            "port_leak",
            "leaked port",
            "unclosed port",
            "unclosed socket",
            "address already in use",
            "eaddrinuse",
            "bindexception",
        ]
        .iter()
        .any(|pat| msg_lower.contains(pat));
    if is_port_leak {
        return Some(ActivePerturbation::DetectPortLeaks);
    }

    let is_static_mutation = matches!(kind_lower.as_str(), "static_mutation" | "staticmutation")
        || msg_lower.contains("static mutation")
        || msg_lower.contains("static_mutation");
    if is_static_mutation {
        return Some(ActivePerturbation::CheckStaticMutation);
    }

    let is_state_leak = matches!(kind_lower.as_str(), "state_leak" | "stateleak")
        || msg_lower.contains("state leak")
        || msg_lower.contains("state_leak");
    if is_state_leak {
        return Some(ActivePerturbation::CheckStateLeak);
    }

    let is_lock_cycle = rec.status == RunStatus::Deadlock
        || matches!(kind_lower.as_str(), "lock_cycle" | "lockcycle" | "deadlock")
        || msg_lower.contains("lock cycle")
        || msg_lower.contains("lock_cycle");
    if is_lock_cycle {
        return Some(ActivePerturbation::DetectLockCycles);
    }

    let is_data_race = matches!(kind_lower.as_str(), "data_race" | "datarace" | "race")
        || msg_lower.contains("data race")
        || msg_lower.contains("data_race");
    if is_data_race {
        return Some(ActivePerturbation::DetectRaces);
    }

    if let Some(first_rule) = rec.perturbations.fault_specs.first() {
        let is_fault_spec_failure = [
            "rst_stream",
            "stream_reset",
            "protocol_error",
            "statusruntimeexception",
            "unavailable",
            "connection refused",
            "connection_refused",
            "503",
            "fault_spec",
            "fault_inject",
            "injected fault",
        ]
        .iter()
        .any(|pat| kind_lower.contains(pat) || msg_lower.contains(pat));
        if is_fault_spec_failure {
            return Some(ActivePerturbation::FaultSpec(first_rule.clone()));
        }
    }

    if let Some(ms) = rec.perturbations.queue_delay_max_ms {
        let is_assertion_or_timeout = rec.status == RunStatus::Timeout
            || matches!(
                kind_lower.as_str(),
                "assertion" | "assertionerror" | "timeout" | "timed_out" | "virtual_timeout"
            )
            || msg_lower.contains("timeout")
            || msg_lower.contains("timed out")
            || msg_lower.contains("assertion");
        if is_assertion_or_timeout {
            return Some(ActivePerturbation::QueueDelayMaxMs(ms));
        }
    }

    None
}

fn is_deterministic_perturbation_failure(rec: &RunRecord) -> bool {
    let kind_lower = rec
        .failure
        .as_ref()
        .map(|f| f.kind.to_ascii_lowercase())
        .unwrap_or_default();
    match kind_lower.as_str() {
        "port_leak" | "portleak" => rec.perturbations.detect_port_leaks,
        "static_mutation" | "staticmutation" => rec.perturbations.check_static_mutation,
        "state_leak" | "stateleak" => rec.perturbations.check_state_leak,
        _ => false,
    }
}

fn enumerate_active_perturbations(rec: &RunRecord) -> Vec<ActivePerturbation> {
    let p = &rec.perturbations;
    let mut active = Vec::new();
    let bool_fields = [
        (p.clock_chaos, ActivePerturbation::ClockChaos),
        (p.listdir_shuffle, ActivePerturbation::ListdirShuffle),
        (p.hermetic_fs, ActivePerturbation::HermeticFs),
        (
            p.fail_on_unhermetic_fs,
            ActivePerturbation::FailOnUnhermeticFs,
        ),
        (p.scrub_env, ActivePerturbation::ScrubEnv),
        (p.gc_chaos, ActivePerturbation::GcChaos),
        (p.check_state_leak, ActivePerturbation::CheckStateLeak),
        (p.detect_subprocess, ActivePerturbation::DetectSubprocess),
        (p.detect_lock_cycles, ActivePerturbation::DetectLockCycles),
        (p.detect_races, ActivePerturbation::DetectRaces),
        (p.check_resource_leaks, ActivePerturbation::CheckResourceLeaks),
        (p.cancel_chaos, ActivePerturbation::CancelChaos),
        (p.seed_entropy, ActivePerturbation::SeedEntropy),
        (p.spurious_wakeups, ActivePerturbation::SpuriousWakeups),
        (p.stale_reads, ActivePerturbation::StaleReads),
        (p.timeout_chaos, ActivePerturbation::TimeoutChaos),
        (p.interrupt_chaos, ActivePerturbation::InterruptChaos),
        (p.collection_shuffle, ActivePerturbation::CollectionShuffle),
        (
            p.check_static_mutation,
            ActivePerturbation::CheckStaticMutation,
        ),
        (p.detect_port_leaks, ActivePerturbation::DetectPortLeaks),
        (
            p.detect_check_then_act,
            ActivePerturbation::DetectCheckThenAct,
        ),
        (
            p.detect_fragile_asserts,
            ActivePerturbation::DetectFragileAsserts,
        ),
        (p.shuffle_classpath, ActivePerturbation::ShuffleClasspath),
        (p.fail_on_unmanaged, ActivePerturbation::FailOnUnmanaged),
        (rec.fail_on_external_io, ActivePerturbation::FailOnExternalIo),
    ];
    for (is_on, variant) in bool_fields {
        if is_on {
            active.push(variant);
        }
    }
    if let Some(e) = p.clock_epoch {
        active.push(ActivePerturbation::ClockEpoch(e));
    }
    if let Some(s) = p.test_order_seed {
        active.push(ActivePerturbation::TestOrderSeed(s));
    }
    if let Some(ns) = p.step_cost_ns {
        active.push(ActivePerturbation::StepCostNs(ns));
    }
    if let Some(pct) = p.sleep_jitter_pct {
        active.push(ActivePerturbation::SleepJitterPct(pct));
    }
    for spec in &rec.fault_inject {
        active.push(ActivePerturbation::FaultInject(spec.clone()));
    }
    if let Some(policy) = p.unmanaged_policy {
        active.push(ActivePerturbation::UnmanagedPolicy(policy));
    }
    if let Some(ref path) = p.executor_descriptors {
        active.push(ActivePerturbation::ExecutorDescriptors(path.clone()));
    }
    if let Some(ms) = p.queue_delay_max_ms {
        active.push(ActivePerturbation::QueueDelayMaxMs(ms));
    }
    for rule in &p.fault_specs {
        active.push(ActivePerturbation::FaultSpec(rule.clone()));
    }
    if let Some(pref) = preferred_perturbation_for_failure(rec) {
        if let Some(pos) = active.iter().position(|item| *item == pref) {
            if pos > 0 {
                let item = active.remove(pos);
                active.insert(0, item);
            }
        }
    }
    active
}

/// Isolate the exact single perturbation flag/option that is both necessary (leave-one-out passes)
/// and sufficient (enabling only that factor on a clean baseline reproduces the failure).
pub fn prove_perturbation_causation(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    fail_run_id: &str,
    config: &ProveConfig,
) -> Result<CausalProof> {
    let (raw_fail_rec, fail_dir) = store.read_run_record(fail_run_id)?;
    let fail_rec = effective_fail_record(&raw_fail_rec, config);
    if fail_rec.status.is_pass() {
        bail!(
            "run '{}' has status '{}'; expected a failing run",
            fail_rec.run_id,
            fail_rec.status
        );
    }

    let proof_path = default_proof_path(&fail_dir, config);
    if let Some(proof) = check_non_provable_outcome(&fail_rec, "perturbation causation") {
        let proof = proof.with_signature_match(config.expected_signature.as_ref(), Some(&fail_rec));
        proof.write_proof_file(&proof_path)?;
        return Ok(proof);
    }

    let guard = ProveProbeGuard::new(store, config, &[&fail_rec.run_id]);
    let mut outcome_breakdown = OutcomeBreakdown::default();
    outcome_breakdown.add_outcome(classify_outcome(&fail_rec));

    let mut full_req = build_request_from_record(&fail_rec, config);
    full_req.seed = fail_rec.seed;

    let active = enumerate_active_perturbations(&fail_rec);
    if active.is_empty() {
        let mut proof = build_inconclusive_proof(
            "no_active_perturbations",
            format!(
                "Run '{}' has no active perturbation flags to bisect.",
                fail_rec.run_id
            ),
            Some(fail_rec.run_id.clone()),
            Some(fail_rec.target.clone()),
            Some(fail_rec.seed),
            0,
        )
        .with_replay_metadata(&full_req, Some(&fail_rec))
        .with_signature_match(config.expected_signature.as_ref(), Some(&fail_rec));
        proof.outcome_breakdown = outcome_breakdown;
        proof.write_proof_file(&proof_path)?;
        return Ok(proof);
    }

    let mut clean_req = full_req.clone();
    clean_req.seed = fail_rec.seed;
    clean_req.perturbations = PerturbationConfig::default();
    clean_req.fail_on_external_io = false;
    clean_req.fault_inject.clear();

    let warm_pool = create_warm_pool_with_options(
        adapter,
        &full_req,
        config.max_probes.max(2),
        config.jobs,
        config.no_warm_pool,
        false,
    )?;
    let mut warm_run_idx = 0usize;

    let mut probes_executed = 1usize;
    let base_rec = execute_run_with_optional_warm_pool(
        store,
        adapter,
        &clean_req,
        warm_run_idx,
        warm_pool.as_ref(),
    )?;
    warm_run_idx += 1;
    outcome_breakdown.add_outcome(classify_outcome(&base_rec));
    guard.track_and_discard(base_rec.run_id.clone());
    if classify_outcome(&base_rec) != OutcomeClass::TargetPass {
        let mut proof = build_inconclusive_proof(
            "baseline_also_fails",
            format!(
                "Clean baseline (all perturbations disabled, seed={}) also failed with '{}', so failure is not solely perturbation-caused.",
                fail_rec.seed, base_rec.status
            ),
            Some(fail_rec.run_id.clone()),
            Some(fail_rec.target.clone()),
            Some(fail_rec.seed),
            probes_executed,
        )
        .with_replay_metadata(&full_req, Some(&fail_rec))
        .with_signature_match(config.expected_signature.as_ref(), Some(&fail_rec));
        proof.outcome_breakdown = outcome_breakdown;
        proof.write_proof_file(&proof_path)?;
        return Ok(proof);
    }

    for pert in &active {
        if probes_executed >= config.max_probes {
            break;
        }
        // Necessity: leave-one-out (`all - {pert}`) must pass.
        let mut loo_req = full_req.clone();
        loo_req.seed = fail_rec.seed;
        pert.set_enabled(&mut loo_req, false);
        probes_executed += 1;
        let loo_rec = execute_run_with_optional_warm_pool(
            store,
            adapter,
            &loo_req,
            warm_run_idx,
            warm_pool.as_ref(),
        )?;
        warm_run_idx += 1;
        guard.track(loo_rec.run_id.clone());
        outcome_breakdown.add_outcome(classify_outcome(&loo_rec));
        if classify_outcome(&loo_rec) != OutcomeClass::TargetPass {
            guard.discard(&loo_rec.run_id);
            continue;
        }

        if probes_executed >= config.max_probes {
            guard.discard(&loo_rec.run_id);
            break;
        }

        // Sufficiency: single-factor (`base + {pert}`) must fail.
        let mut single_req = clean_req.clone();
        single_req.seed = fail_rec.seed;
        pert.set_enabled(&mut single_req, true);
        probes_executed += 1;
        let single_rec = execute_run_with_optional_warm_pool(
            store,
            adapter,
            &single_req,
            warm_run_idx,
            warm_pool.as_ref(),
        )?;
        warm_run_idx += 1;
        guard.track(single_rec.run_id.clone());
        outcome_breakdown.add_outcome(classify_outcome(&single_rec));
        if classify_outcome(&single_rec) != OutcomeClass::TargetFailure
            || !matches_expected_signature_for_candidate(
                config.expected_signature.as_ref(),
                &fail_rec,
                &single_rec,
            )
        {
            guard.discard(&loo_rec.run_id);
            guard.discard(&single_rec.run_id);
            continue;
        }

        let pass_replayed = replay_run_and_verify(
            store,
            adapter,
            &loo_rec,
            &loo_req,
            &mut probes_executed,
            Some(&guard),
        )?;
        let fail_replayed = replay_run_and_verify(
            store,
            adapter,
            &single_rec,
            &single_req,
            &mut probes_executed,
            Some(&guard),
        )?;

        if !pass_replayed || !fail_replayed {
            guard.discard(&loo_rec.run_id);
            guard.discard(&single_rec.run_id);
            continue;
        }

        guard.protect(&loo_rec.run_id);
        guard.protect(&single_rec.run_id);

        let pass_events = read_events_or_empty(&store.root().join(&loo_rec.run_id))?;
        let fail_events = read_events_or_empty(&store.root().join(&single_rec.run_id))?;
        let (common_prefix_steps, minimal_events_diff) =
            build_minimal_events_diff(&pass_events, &fail_events, 1);

        let name = pert.name().to_string();
        let pass_value = pert.pass_value();
        let fail_value = pert.fail_value();
        let explanation = format!(
            "Perturbation '{name}={fail_value}' is both necessary (disabling only '{name}' turns '{}' into PASS) and sufficient (enabling only '{name}={fail_value}' on a clean baseline triggers '{}').",
            fail_rec.status, single_rec.status
        );

        let proof = CausalProof {
            schema_version: PROOF_SCHEMA_VERSION.to_string(),
            verdict: ProofVerdict::ProvenPerturbationCausal,
            cause_kind: "single_perturbation".to_string(),
            common_prefix_steps,
            minimal_diff_size: 1,
            pivot: None,
            flipped_order: None,
            minimal_events_diff,
            pass_twin: Some(TwinRunSummary::from_record(&loo_rec)),
            fail_twin: Some(TwinRunSummary::from_record(&single_rec)),
            necessity_proven: true,
            sufficiency_proven: true,
            verification: ProofVerification {
                pass_replayed_identical: true,
                fail_replayed_identical: true,
                prefix_identical: true,
            },
            explanation,
            original_run_id: Some(fail_rec.run_id.clone()),
            target: Some(fail_rec.target.clone()),
            seed: Some(fail_rec.seed),
            factor: Some(FactorIntervention {
                kind: "perturbation".to_string(),
                name,
                pass_value,
                fail_value,
            }),
            build_evidence: None,
            probes_executed,
            outcome_breakdown,
            snapshot_stats: None,
            replay_target: None,
            replay_config: None,
            signature_matched: None,
        }
        .with_replay_metadata(&full_req, Some(&fail_rec))
        .with_signature_match(config.expected_signature.as_ref(), Some(&fail_rec));
        proof.write_proof_file(&proof_path)?;
        return Ok(proof);
    }

    let cause_kind = if probes_executed >= config.max_probes {
        "probe_budget_exhausted"
    } else {
        "no_single_perturbation_witness"
    };
    let mut proof = build_inconclusive_proof(
        cause_kind,
        format!(
            "No single perturbation out of {} active flags was both necessary and sufficient to explain '{}'.",
            active.len(),
            fail_rec.run_id
        ),
        Some(fail_rec.run_id.clone()),
        Some(fail_rec.target.clone()),
        Some(fail_rec.seed),
        probes_executed,
    )
    .with_replay_metadata(&full_req, Some(&fail_rec))
    .with_signature_match(config.expected_signature.as_ref(), Some(&fail_rec));
    proof.outcome_breakdown = outcome_breakdown;
    proof.write_proof_file(&proof_path)?;
    Ok(proof)
}

/// Environment or undeclared-input override applied to a [`RunRequest`] during causal verification.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct EnvFactorOverride {
    pub value_label: String,
    pub env_vars: Vec<(String, String)>,
    pub timezone: Option<String>,
    pub locale: Option<String>,
    pub virtual_cpus: Option<u32>,
    pub listdir_shuffle: Option<bool>,
    pub scrub_env: Option<bool>,
}

impl EnvFactorOverride {
    fn apply_to_request(&self, req: &mut RunRequest) {
        if let Some(ref tz) = self.timezone {
            req.timezone = tz.clone();
        }
        if let Some(ref loc) = self.locale {
            req.locale = loc.clone();
        }
        if let Some(cpus) = self.virtual_cpus {
            req.virtual_cpus = cpus;
        }
        if let Some(ls) = self.listdir_shuffle {
            req.perturbations.listdir_shuffle = ls;
        }
        if let Some(se) = self.scrub_env {
            req.perturbations.scrub_env = se;
        }
    }

    fn effective_env_vars(&self) -> Vec<(String, String)> {
        let mut vars = self.env_vars.clone();
        let has_key = |vars: &[(String, String)], key: &str| vars.iter().any(|(k, _)| k == key);
        if let Some(ref tz) = self.timezone {
            if !has_key(&vars, "TZ") {
                vars.push(("TZ".to_string(), tz.clone()));
            }
        }
        if let Some(ref loc) = self.locale {
            if !has_key(&vars, "LANG") {
                vars.push(("LANG".to_string(), loc.clone()));
            }
            if !has_key(&vars, "LC_ALL") {
                vars.push(("LC_ALL".to_string(), loc.clone()));
            }
        }
        if let Some(cpus) = self.virtual_cpus {
            if !has_key(&vars, "REWIND_VIRTUAL_CPUS") {
                vars.push(("REWIND_VIRTUAL_CPUS".to_string(), cpus.to_string()));
            }
        }
        if let Some(ls) = self.listdir_shuffle {
            if !has_key(&vars, "REWIND_LISTDIR_SHUFFLE") {
                vars.push((
                    "REWIND_LISTDIR_SHUFFLE".to_string(),
                    if ls { "true" } else { "false" }.to_string(),
                ));
            }
        }
        vars
    }
}

fn execute_and_replay_env_override(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    base_req: &RunRequest,
    override_cfg: &EnvFactorOverride,
    probes_executed: &mut usize,
    guard: &ProveProbeGuard<'_>,
) -> Result<(RunRecord, bool)> {
    let mut req = base_req.clone();
    req.mode = RunMode::Check;
    req.no_cache = true;
    req.pass_fast = false;
    override_cfg.apply_to_request(&mut req);

    let overlay = EnvOverlayAdapter {
        inner: adapter,
        env_overrides: override_cfg.effective_env_vars(),
    };
    *probes_executed += 1;
    let rec = execute_single_run(store, &overlay, &req)?;
    guard.track(rec.run_id.clone());
    let replayed = replay_run_and_verify(store, &overlay, &rec, &req, probes_executed, Some(guard))?;
    Ok((rec, replayed))
}

/// Directly prove `PROVEN_INPUT_CAUSAL` from a clean passing baseline and a counterfactual
/// environment or undeclared-input factor override.
#[allow(clippy::too_many_arguments)]
pub fn prove_env_factor_causation(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    baseline_req: &RunRequest,
    factor_name: &str,
    pass_override: EnvFactorOverride,
    fail_override: EnvFactorOverride,
    is_undeclared_input: bool,
    config: &ProveConfig,
) -> Result<CausalProof> {
    let guard = ProveProbeGuard::new(store, config, &[]);
    let mut probes_executed = 0usize;
    let mut outcome_breakdown = OutcomeBreakdown::default();
    let (pass_rec, pass_replayed) = execute_and_replay_env_override(
        store,
        adapter,
        baseline_req,
        &pass_override,
        &mut probes_executed,
        &guard,
    )?;
    outcome_breakdown.add_outcome(classify_outcome(&pass_rec));

    if classify_outcome(&pass_rec) != OutcomeClass::TargetPass {
        guard.discard(&pass_rec.run_id);
        let mut proof = build_inconclusive_proof(
            "baseline_also_fails",
            format!(
                "Baseline with {}='{}' failed ({}), so factor '{}' alone could not be proved causal.",
                factor_name, pass_override.value_label, pass_rec.status, factor_name
            ),
            None,
            Some(baseline_req.target.clone()),
            Some(baseline_req.seed),
            probes_executed,
        )
        .with_replay_metadata(baseline_req, None);
        proof.outcome_breakdown = outcome_breakdown;
        persist_if_requested(&proof, config.out_path.as_deref())?;
        return Ok(proof);
    }

    let (fail_rec, fail_replayed) = execute_and_replay_env_override(
        store,
        adapter,
        baseline_req,
        &fail_override,
        &mut probes_executed,
        &guard,
    )?;
    outcome_breakdown.add_outcome(classify_outcome(&fail_rec));

    if classify_outcome(&fail_rec) != OutcomeClass::TargetFailure {
        guard.discard(&pass_rec.run_id);
        guard.discard(&fail_rec.run_id);
        let mut proof = build_inconclusive_proof(
            "env_factor_did_not_flip",
            format!(
                "Applying {}='{}' did not reproduce a target failure (status={}).",
                factor_name, fail_override.value_label, fail_rec.status
            ),
            None,
            Some(baseline_req.target.clone()),
            Some(baseline_req.seed),
            probes_executed,
        )
        .with_replay_metadata(baseline_req, None);
        proof.outcome_breakdown = outcome_breakdown;
        persist_if_requested(&proof, config.out_path.as_deref())?;
        return Ok(proof);
    }

    if !pass_replayed || !fail_replayed {
        guard.discard(&pass_rec.run_id);
        guard.discard(&fail_rec.run_id);
        let mut proof = build_inconclusive_proof(
            "non_deterministic_replay",
            format!(
                "Environment/input intervention on '{}' did not replay deterministically.",
                factor_name
            ),
            None,
            Some(baseline_req.target.clone()),
            Some(baseline_req.seed),
            probes_executed,
        )
        .with_replay_metadata(baseline_req, None);
        proof.outcome_breakdown = outcome_breakdown;
        persist_if_requested(&proof, config.out_path.as_deref())?;
        return Ok(proof);
    }

    guard.protect(&pass_rec.run_id);
    guard.protect(&fail_rec.run_id);

    let pass_events = read_events_or_empty(&store.root().join(&pass_rec.run_id))?;
    let fail_events = read_events_or_empty(&store.root().join(&fail_rec.run_id))?;
    let (common_prefix_steps, minimal_events_diff) =
        build_minimal_events_diff(&pass_events, &fail_events, 1);

    let cause_kind = if is_undeclared_input {
        "single_undeclared_input"
    } else {
        "single_env_factor"
    };
    let factor_kind = if is_undeclared_input {
        "undeclared_input"
    } else {
        "env"
    };
    let explanation = format!(
        "{} '{}' is both necessary ({}='{}' passes) and sufficient ({}='{}' fails with '{}').",
        if is_undeclared_input {
            "Undeclared input"
        } else {
            "Environment factor"
        },
        factor_name,
        factor_name,
        pass_override.value_label,
        factor_name,
        fail_override.value_label,
        fail_rec.status
    );

    let proof = CausalProof {
        schema_version: PROOF_SCHEMA_VERSION.to_string(),
        verdict: ProofVerdict::ProvenInputCausal,
        cause_kind: cause_kind.to_string(),
        common_prefix_steps,
        minimal_diff_size: 1,
        pivot: None,
        flipped_order: None,
        minimal_events_diff,
        pass_twin: Some(TwinRunSummary::from_record(&pass_rec)),
        fail_twin: Some(TwinRunSummary::from_record(&fail_rec)),
        necessity_proven: true,
        sufficiency_proven: true,
        verification: ProofVerification {
            pass_replayed_identical: true,
            fail_replayed_identical: true,
            prefix_identical: true,
        },
        explanation,
        original_run_id: None,
        target: Some(baseline_req.target.clone()),
        seed: Some(baseline_req.seed),
        factor: Some(FactorIntervention {
            kind: factor_kind.to_string(),
            name: factor_name.to_string(),
            pass_value: pass_override.value_label,
            fail_value: fail_override.value_label,
        }),
        build_evidence: None,
        probes_executed,
        outcome_breakdown,
        snapshot_stats: None,
        replay_target: None,
        replay_config: None,
        signature_matched: None,
    }
    .with_replay_metadata(baseline_req, None)
    .with_signature_match(config.expected_signature.as_ref(), Some(&fail_rec));
    persist_if_requested(&proof, config.out_path.as_deref())?;
    Ok(proof)
}

#[derive(Clone, Debug)]
enum EnvDimension {
    Timezone(String),
    Locale(String),
    VirtualCpus(u32),
    ListdirShuffle,
    ScrubEnv,
}

impl EnvDimension {
    fn name(&self) -> &'static str {
        match self {
            EnvDimension::Timezone(_) => "timezone",
            EnvDimension::Locale(_) => "locale",
            EnvDimension::VirtualCpus(_) => "virtualCpus",
            EnvDimension::ListdirShuffle => "listdirShuffle",
            EnvDimension::ScrubEnv => "scrubEnv",
        }
    }

    fn overrides(&self) -> (EnvFactorOverride, EnvFactorOverride) {
        match self {
            EnvDimension::Timezone(tz) => (
                EnvFactorOverride {
                    value_label: DEFAULT_TIMEZONE.to_string(),
                    timezone: Some(DEFAULT_TIMEZONE.to_string()),
                    ..Default::default()
                },
                EnvFactorOverride {
                    value_label: tz.clone(),
                    timezone: Some(tz.clone()),
                    ..Default::default()
                },
            ),
            EnvDimension::Locale(loc) => (
                EnvFactorOverride {
                    value_label: DEFAULT_LOCALE.to_string(),
                    locale: Some(DEFAULT_LOCALE.to_string()),
                    ..Default::default()
                },
                EnvFactorOverride {
                    value_label: loc.clone(),
                    locale: Some(loc.clone()),
                    ..Default::default()
                },
            ),
            EnvDimension::VirtualCpus(cpus) => (
                EnvFactorOverride {
                    value_label: DEFAULT_VIRTUAL_CPUS.to_string(),
                    virtual_cpus: Some(DEFAULT_VIRTUAL_CPUS),
                    ..Default::default()
                },
                EnvFactorOverride {
                    value_label: cpus.to_string(),
                    virtual_cpus: Some(*cpus),
                    ..Default::default()
                },
            ),
            EnvDimension::ListdirShuffle => (
                EnvFactorOverride {
                    value_label: "false".to_string(),
                    listdir_shuffle: Some(false),
                    ..Default::default()
                },
                EnvFactorOverride {
                    value_label: "true".to_string(),
                    listdir_shuffle: Some(true),
                    ..Default::default()
                },
            ),
            EnvDimension::ScrubEnv => (
                EnvFactorOverride {
                    value_label: "false".to_string(),
                    scrub_env: Some(false),
                    ..Default::default()
                },
                EnvFactorOverride {
                    value_label: "true".to_string(),
                    scrub_env: Some(true),
                    ..Default::default()
                },
            ),
        }
    }
}

fn non_default_env_dimensions(rec: &RunRecord) -> Vec<EnvDimension> {
    let mut dims = Vec::new();
    if !rec.timezone.is_empty() && rec.timezone != DEFAULT_TIMEZONE {
        dims.push(EnvDimension::Timezone(rec.timezone.clone()));
    }
    if !rec.locale.is_empty() && rec.locale != DEFAULT_LOCALE {
        dims.push(EnvDimension::Locale(rec.locale.clone()));
    }
    if rec.virtual_cpus != 0 && rec.virtual_cpus != DEFAULT_VIRTUAL_CPUS {
        dims.push(EnvDimension::VirtualCpus(rec.virtual_cpus));
    }
    if rec.perturbations.listdir_shuffle {
        dims.push(EnvDimension::ListdirShuffle);
    }
    if rec.perturbations.scrub_env {
        dims.push(EnvDimension::ScrubEnv);
    }
    dims
}

fn clean_env_request(req: &RunRequest) -> RunRequest {
    let mut clean = req.clone();
    clean.timezone = DEFAULT_TIMEZONE.to_string();
    clean.locale = DEFAULT_LOCALE.to_string();
    clean.virtual_cpus = DEFAULT_VIRTUAL_CPUS;
    clean.perturbations.listdir_shuffle = false;
    clean.perturbations.scrub_env = false;
    clean
}

/// Prove whether an environment or input factor caused `fail_run_id` (`PROVEN_INPUT_CAUSAL`),
/// verifying both leave-one-out Necessity and single-factor Sufficiency plus Replay parity.
pub fn prove_env_causation(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    fail_run_id: &str,
    config: &ProveConfig,
) -> Result<CausalProof> {
    let (fail_rec, fail_dir) = store.read_run_record(fail_run_id)?;
    if fail_rec.status.is_pass() {
        bail!(
            "run '{}' has status '{}'; expected a failing run",
            fail_rec.run_id,
            fail_rec.status
        );
    }

    let proof_path = default_proof_path(&fail_dir, config);
    if let Some(proof) = check_non_provable_outcome(&fail_rec, "environment causation") {
        let proof = proof.with_signature_match(config.expected_signature.as_ref(), Some(&fail_rec));
        proof.write_proof_file(&proof_path)?;
        return Ok(proof);
    }

    let guard = ProveProbeGuard::new(store, config, &[&fail_rec.run_id]);
    let mut outcome_breakdown = OutcomeBreakdown::default();
    outcome_breakdown.add_outcome(classify_outcome(&fail_rec));

    let full_req = build_request_from_record(&fail_rec, config);
    let clean_req = clean_env_request(&full_req);
    let dims = non_default_env_dimensions(&fail_rec);
    let mut probes_executed = 0usize;

    if !dims.is_empty() {
        // Check clean baseline passes first.
        let (base_rec, _) = execute_and_replay_env_override(
            store,
            adapter,
            &clean_req,
            &EnvFactorOverride {
                value_label: "default".to_string(),
                ..Default::default()
            },
            &mut probes_executed,
            &guard,
        )?;
        outcome_breakdown.add_outcome(classify_outcome(&base_rec));
        guard.discard(&base_rec.run_id);

        if classify_outcome(&base_rec) != OutcomeClass::TargetPass {
            let mut proof = build_inconclusive_proof(
                "baseline_also_fails",
                format!(
                    "Default-environment baseline also failed ({}), so non-default env flags alone did not cause the failure.",
                    base_rec.status
                ),
                Some(fail_rec.run_id.clone()),
                Some(fail_rec.target.clone()),
                Some(fail_rec.seed),
                probes_executed,
            )
            .with_replay_metadata(&full_req, Some(&fail_rec))
            .with_signature_match(config.expected_signature.as_ref(), Some(&fail_rec));
            proof.outcome_breakdown = outcome_breakdown;
            proof.write_proof_file(&proof_path)?;
            return Ok(proof);
        }

        for dim in &dims {
            if probes_executed >= config.max_probes {
                break;
            }
            let (pass_ov, fail_ov) = dim.overrides();

            // Necessity: remove ONLY `dim` from `full_req` -> must pass.
            let (loo_rec, loo_replayed) = execute_and_replay_env_override(
                store,
                adapter,
                &full_req,
                &pass_ov,
                &mut probes_executed,
                &guard,
            )?;
            outcome_breakdown.add_outcome(classify_outcome(&loo_rec));
            if classify_outcome(&loo_rec) != OutcomeClass::TargetPass || !loo_replayed {
                guard.discard(&loo_rec.run_id);
                continue;
            }

            if probes_executed >= config.max_probes {
                guard.discard(&loo_rec.run_id);
                break;
            }

            // Sufficiency: apply ONLY `dim` to `clean_req` -> must fail.
            let (single_rec, single_replayed) = execute_and_replay_env_override(
                store,
                adapter,
                &clean_req,
                &fail_ov,
                &mut probes_executed,
                &guard,
            )?;
            outcome_breakdown.add_outcome(classify_outcome(&single_rec));
            if classify_outcome(&single_rec) != OutcomeClass::TargetFailure
                || !single_replayed
                || !matches_expected_signature_for_candidate(
                    config.expected_signature.as_ref(),
                    &fail_rec,
                    &single_rec,
                )
            {
                guard.discard(&loo_rec.run_id);
                guard.discard(&single_rec.run_id);
                continue;
            }

            guard.protect(&loo_rec.run_id);
            guard.protect(&single_rec.run_id);

            let pass_events = read_events_or_empty(&store.root().join(&loo_rec.run_id))?;
            let fail_events = read_events_or_empty(&store.root().join(&single_rec.run_id))?;
            let (common_prefix_steps, minimal_events_diff) =
                build_minimal_events_diff(&pass_events, &fail_events, 1);

            let name = dim.name().to_string();
            let explanation = format!(
                "Environment factor '{}={}' is both necessary (reverting '{}' to '{}' turns '{}' into PASS) and sufficient (setting '{}={}' on clean baseline triggers '{}').",
                name,
                fail_ov.value_label,
                name,
                pass_ov.value_label,
                fail_rec.status,
                name,
                fail_ov.value_label,
                single_rec.status
            );
            let proof = CausalProof {
                schema_version: PROOF_SCHEMA_VERSION.to_string(),
                verdict: ProofVerdict::ProvenInputCausal,
                cause_kind: "single_env_factor".to_string(),
                common_prefix_steps,
                minimal_diff_size: 1,
                pivot: None,
                flipped_order: None,
                minimal_events_diff,
                pass_twin: Some(TwinRunSummary::from_record(&loo_rec)),
                fail_twin: Some(TwinRunSummary::from_record(&single_rec)),
                necessity_proven: true,
                sufficiency_proven: true,
                verification: ProofVerification {
                    pass_replayed_identical: true,
                    fail_replayed_identical: true,
                    prefix_identical: true,
                },
                explanation,
                original_run_id: Some(fail_rec.run_id.clone()),
                target: Some(fail_rec.target.clone()),
                seed: Some(fail_rec.seed),
                factor: Some(FactorIntervention {
                    kind: "env".to_string(),
                    name,
                    pass_value: pass_ov.value_label,
                    fail_value: fail_ov.value_label,
                }),
                build_evidence: None,
                probes_executed,
                outcome_breakdown,
                snapshot_stats: None,
                replay_target: None,
                replay_config: None,
                signature_matched: None,
            }
            .with_replay_metadata(&full_req, Some(&fail_rec))
            .with_signature_match(config.expected_signature.as_ref(), Some(&fail_rec));
            proof.write_proof_file(&proof_path)?;
            return Ok(proof);
        }
    } else if probes_executed < config.max_probes {
        let sweep = execute_sweep_env(store, adapter, &clean_req, None, false)?;
        probes_executed += 1 + sweep.factors_tested.len();
        let flipping = sweep.flipping_factors.clone();
        for id in &sweep.retained_run_ids {
            guard.track_and_discard(id.clone());
        }

        if sweep.baseline_status.is_pass() {
            for ff in flipping {
                if probes_executed >= config.max_probes {
                    break;
                }
                let (pass_ov, fail_ov) = match ff.factor {
                    EnvFactorKind::Timezone => EnvDimension::Timezone(ff.value).overrides(),
                    EnvFactorKind::Locale => EnvDimension::Locale(ff.value).overrides(),
                    EnvFactorKind::VirtualCpus => {
                        EnvDimension::VirtualCpus(ff.value.parse().unwrap_or(1)).overrides()
                    }
                    EnvFactorKind::EmptyHome => (
                        EnvFactorOverride {
                            value_label: "default".to_string(),
                            ..Default::default()
                        },
                        EnvFactorOverride {
                            value_label: "<empty>".to_string(),
                            env_vars: vec![("HOME".to_string(), String::new())],
                            ..Default::default()
                        },
                    ),
                    EnvFactorKind::EmptyPath => (
                        EnvFactorOverride {
                            value_label: "default".to_string(),
                            ..Default::default()
                        },
                        EnvFactorOverride {
                            value_label: "<empty>".to_string(),
                            env_vars: vec![("PATH".to_string(), String::new())],
                            ..Default::default()
                        },
                    ),
                    EnvFactorKind::ListdirShuffle => EnvDimension::ListdirShuffle.overrides(),
                };
                let inner_cfg = ProveConfig {
                    out_path: None,
                    ..config.clone()
                };
                let mut proof = prove_env_factor_causation(
                    store,
                    adapter,
                    &clean_req,
                    ff.factor.as_str(),
                    pass_ov,
                    fail_ov,
                    false,
                    &inner_cfg,
                )?;
                proof.probes_executed += probes_executed;
                if proof.verdict == ProofVerdict::ProvenInputCausal {
                    proof.original_run_id = Some(fail_rec.run_id.clone());
                    proof.outcome_breakdown.add_outcome(classify_outcome(&fail_rec));
                    let proof = proof
                        .with_replay_metadata(&full_req, Some(&fail_rec))
                        .with_signature_match(config.expected_signature.as_ref(), Some(&fail_rec));
                    proof.write_proof_file(&proof_path)?;
                    return Ok(proof);
                }
            }
        }
    }

    let mut proof = build_inconclusive_proof(
        "no_single_env_factor",
        format!(
            "No single environment factor was proven both necessary and sufficient for '{}'.",
            fail_rec.run_id
        ),
        Some(fail_rec.run_id.clone()),
        Some(fail_rec.target.clone()),
        Some(fail_rec.seed),
        probes_executed,
    )
    .with_replay_metadata(&full_req, Some(&fail_rec))
    .with_signature_match(config.expected_signature.as_ref(), Some(&fail_rec));
    proof.outcome_breakdown = outcome_breakdown;
    proof.write_proof_file(&proof_path)?;
    Ok(proof)
}

fn default_build_check_seeds() -> u64 {
    10
}

fn default_build_max_probes() -> usize {
    64
}

/// Configuration for Gradle task-order counterfactual causation proof (`PROVEN_BUILD_CAUSAL`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProveBuildConfig {
    pub project_dir: String,
    #[serde(default)]
    pub tasks: Vec<String>,
    #[serde(default)]
    pub passing_order: Option<Vec<String>>,
    #[serde(default)]
    pub failing_order: Option<Vec<String>>,
    #[serde(default)]
    pub task_order_seed: Option<u64>,
    #[serde(default)]
    pub output_files: Vec<String>,
    #[serde(default)]
    pub gradle_args: Vec<String>,
    #[serde(default = "default_build_check_seeds")]
    pub check_seeds: u64,
    #[serde(default = "default_build_max_probes")]
    pub max_probes: usize,
    #[serde(default)]
    pub out_path: Option<PathBuf>,
    #[serde(default)]
    pub snapshot: crate::snapshot::SnapshotRunConfig,
    #[serde(default)]
    pub targeted: bool,
}

impl Default for ProveBuildConfig {
    fn default() -> Self {
        Self {
            project_dir: String::new(),
            tasks: Vec::new(),
            passing_order: None,
            failing_order: None,
            task_order_seed: None,
            output_files: Vec::new(),
            gradle_args: Vec::new(),
            check_seeds: default_build_check_seeds(),
            max_probes: default_build_max_probes(),
            out_path: None,
            snapshot: crate::snapshot::SnapshotRunConfig::default(),
            targeted: false,
        }
    }
}

fn build_eval_diverges(outcome: &TaskOrderEval, clean_pass: &TaskOrderEval) -> bool {
    !outcome.passed
        || (!clean_pass.output_hashes.is_empty()
            && outcome.output_hashes != clean_pass.output_hashes)
}

/// Isolate and verify a single adjacent task swap `(TaskA, TaskB)` from `(passing_order, failing_order)`
/// using a custom task-order evaluator (`PROVEN_BUILD_CAUSAL`, `PROVEN_DETERMINISTIC`, or `INCONCLUSIVE`).
pub fn prove_build_causation_with_eval<F>(
    passing_order: &[String],
    failing_order: &[String],
    cfg: &ProveBuildConfig,
    mut eval: F,
) -> Result<CausalProof>
where
    F: FnMut(&[String]) -> Result<TaskOrderEval>,
{
    let report = bisect_task_order_with_eval(
        passing_order,
        failing_order,
        cfg.max_probes.max(1),
        &mut eval,
    )?;

    match report.status.as_str() {
        "passing_order_failed" => {
            let recheck = eval(&report.passing_order)?;
            let probes = report.runs_executed + 1;
            if !recheck.passed {
                let proof = CausalProof {
                    schema_version: PROOF_SCHEMA_VERSION.to_string(),
                    verdict: ProofVerdict::ProvenDeterministic,
                    cause_kind: "deterministic_build_failure".to_string(),
                    common_prefix_steps: 0,
                    minimal_diff_size: 0,
                    pivot: None,
                    flipped_order: None,
                    minimal_events_diff: Vec::new(),
                    pass_twin: None,
                    fail_twin: None,
                    necessity_proven: true,
                    sufficiency_proven: true,
                    verification: ProofVerification {
                        pass_replayed_identical: false,
                        fail_replayed_identical: true,
                        prefix_identical: true,
                    },
                    explanation: format!(
                        "Supposed passing task order failed deterministically across repeated evaluations ({}), indicating a task-order-independent build failure.",
                        recheck.excerpt.trim()
                    ),
                    original_run_id: None,
                    target: (!cfg.tasks.is_empty()).then(|| cfg.tasks.join(" ")),
                    seed: cfg.task_order_seed,
                    factor: None,
                    build_evidence: Some(BuildCausalEvidence {
                        project_dir: cfg.project_dir.clone(),
                        tasks: cfg.tasks.clone(),
                        pass_order: Vec::new(),
                        fail_order: report.passing_order,
                        swapped_pair: (String::new(), String::new()),
                        kotlin_fix: String::new(),
                        groovy_fix: String::new(),
                        inputs_fix: String::new(),
                        pass_output_hashes: BTreeMap::new(),
                        fail_output_hashes: recheck.output_hashes,
                        failure_excerpt: (!recheck.excerpt.trim().is_empty())
                            .then(|| recheck.excerpt.trim().to_string())
                            .or(report.failure_excerpt),
                    }),
                    probes_executed: probes,
                    outcome_breakdown: OutcomeBreakdown::default(),
                    snapshot_stats: None,
                    replay_target: None,
                    replay_config: None,
                    signature_matched: None,
                };
                persist_if_requested(&proof, cfg.out_path.as_deref())?;
                return Ok(proof);
            }
            let proof = build_inconclusive_proof(
                "non_deterministic_build",
                "Supposed passing order failed initially but passed on re-evaluation.".to_string(),
                None,
                (!cfg.tasks.is_empty()).then(|| cfg.tasks.join(" ")),
                cfg.task_order_seed,
                probes,
            );
            persist_if_requested(&proof, cfg.out_path.as_deref())?;
            Ok(proof)
        }
        "found_critical_pair" => {
            let cp = report
                .critical_pair
                .context("found_critical_pair missing critical_pair")?;
            let order_pass = report.critical_pass_order;
            let order_fail = report.critical_fail_order;
            let (idx, task_a, task_b) = find_single_adjacent_swap(&order_pass, &order_fail)
                .with_context(|| {
                    format!(
                        "bisected orders {:?} and {:?} do not differ by a single adjacent swap",
                        order_pass, order_fail
                    )
                })?;

            // Re-verify pass and fail twins twice for deterministic reproducibility.
            let p1 = eval(&order_pass)?;
            let p2 = eval(&order_pass)?;
            let f1 = eval(&order_fail)?;
            let f2 = eval(&order_fail)?;
            let probes = report.runs_executed + 4;

            let pass_replayed_identical =
                p1.passed && p2.passed && p1.output_hashes == p2.output_hashes;
            let fail_replayed_identical = build_eval_diverges(&f1, &p1)
                && build_eval_diverges(&f2, &p1)
                && f1.passed == f2.passed
                && f1.output_hashes == f2.output_hashes;

            if !pass_replayed_identical || !fail_replayed_identical {
                let proof = build_inconclusive_proof(
                    "non_deterministic_build",
                    format!(
                        "Critical task swap ({task_a}, {task_b}) did not reproduce deterministically across repeated verification builds."
                    ),
                    None,
                    (!cfg.tasks.is_empty()).then(|| cfg.tasks.join(" ")),
                    cfg.task_order_seed,
                    probes,
                );
                persist_if_requested(&proof, cfg.out_path.as_deref())?;
                return Ok(proof);
            }

            let failure_excerpt = (!f1.excerpt.trim().is_empty())
                .then(|| f1.excerpt.trim().to_string())
                .or(report.failure_excerpt);
            let inputs_fix =
                format!("tasks.named(\"{task_b}\") {{ inputs.files(tasks.named(\"{task_a}\")) }}");
            let shared_resource = if !p1.output_hashes.is_empty() && f1.output_hashes != p1.output_hashes {
                p1.output_hashes
                    .keys()
                    .find(|k| f1.output_hashes.get(*k) != p1.output_hashes.get(*k))
                    .cloned()
                    .unwrap_or_else(|| "gradle-task-graph".to_string())
            } else {
                "gradle-task-graph".to_string()
            };

            let diff_row = MinimalEventDiffRow {
                step: (idx + 1) as u64,
                identical: false,
                pass_event: Some(format!("{} -> {}", order_pass.join(", "), "PASS")),
                fail_event: Some(format!(
                    "{} -> {}",
                    order_fail.join(", "),
                    if f1.passed { "HASH_DIFF" } else { "FAIL" }
                )),
            };

            let explanation = format!(
                "Swapping the adjacent tasks '{task_a}' and '{task_b}' in minimal order [{}] deterministically flips the build from PASS to {} (necessity and sufficiency verified across repeated evaluations).",
                order_pass.join(", "),
                if f1.passed { "divergent output hashes" } else { "FAIL" }
            );

            let proof = CausalProof {
                schema_version: PROOF_SCHEMA_VERSION.to_string(),
                verdict: ProofVerdict::ProvenBuildCausal,
                cause_kind: "single_adjacent_task_swap".to_string(),
                common_prefix_steps: idx as u64,
                minimal_diff_size: 1,
                pivot: None,
                flipped_order: Some(FlippedOrder {
                    first_event: task_a.clone(),
                    second_event: task_b.clone(),
                    shared_resource,
                }),
                minimal_events_diff: vec![diff_row],
                pass_twin: None,
                fail_twin: None,
                necessity_proven: true,
                sufficiency_proven: true,
                verification: ProofVerification {
                    pass_replayed_identical: true,
                    fail_replayed_identical: true,
                    prefix_identical: true,
                },
                explanation,
                original_run_id: None,
                target: (!cfg.tasks.is_empty()).then(|| cfg.tasks.join(" ")),
                seed: cfg.task_order_seed,
                factor: None,
                build_evidence: Some(BuildCausalEvidence {
                    project_dir: cfg.project_dir.clone(),
                    tasks: if cfg.tasks.is_empty() {
                        order_pass.clone()
                    } else {
                        cfg.tasks.clone()
                    },
                    pass_order: order_pass,
                    fail_order: order_fail,
                    swapped_pair: (task_a, task_b),
                    kotlin_fix: cp.kotlin_fix,
                    groovy_fix: cp.groovy_fix,
                    inputs_fix,
                    pass_output_hashes: p1.output_hashes,
                    fail_output_hashes: f1.output_hashes,
                    failure_excerpt,
                }),
                probes_executed: probes,
                outcome_breakdown: OutcomeBreakdown::default(),
                snapshot_stats: None,
                replay_target: None,
                replay_config: None,
                signature_matched: None,
            };
            persist_if_requested(&proof, cfg.out_path.as_deref())?;
            Ok(proof)
        }
        other => {
            let proof = build_inconclusive_proof(
                other,
                report.diagnosis,
                None,
                (!cfg.tasks.is_empty()).then(|| cfg.tasks.join(" ")),
                cfg.task_order_seed,
                report.runs_executed,
            );
            persist_if_requested(&proof, cfg.out_path.as_deref())?;
            Ok(proof)
        }
    }
}

fn prove_build_causation_with_eval_and_cache<F>(
    passing_order: &[String],
    failing_order: &[String],
    cfg: &ProveBuildConfig,
    cache: &mut BuildPrefixSnapshotCache,
    mut eval: F,
) -> Result<(CausalProof, BuildSnapshotStats)>
where
    F: FnMut(&[String], bool) -> Result<TaskOrderEval>,
{
    let project_dir = Path::new(&cfg.project_dir);
    let mut stats = BuildSnapshotStats::default();
    let mut proof = prove_build_causation_with_eval(passing_order, failing_order, cfg, |order| {
        let req = AcceleratedEvalRequest {
            project_dir,
            tasks: &cfg.tasks,
            gradle_args: &cfg.gradle_args,
            output_files: &cfg.output_files,
            order,
            snapshot: &cfg.snapshot,
        };
        evaluate_task_order_with_snapshot_cache(
            cache,
            &mut stats,
            &req,
            |tasks_to_run, reset_clean_before_run| eval(tasks_to_run, reset_clean_before_run),
        )
    })?;
    proof.snapshot_stats = Some(stats.clone());
    persist_if_requested(&proof, cfg.out_path.as_deref())?;
    Ok((proof, stats))
}

/// Isolate and verify a single adjacent task swap `(TaskA, TaskB)` with optional
/// CoW prefix snapshot acceleration.
///
/// When `cfg.snapshot.mode == SnapshotMode::None`, behaves identically to
/// [`prove_build_causation_with_eval`] and returns `None` for snapshot stats.
pub fn prove_build_causation_with_eval_and_snapshots<F>(
    passing_order: &[String],
    failing_order: &[String],
    cfg: &ProveBuildConfig,
    mut eval: F,
) -> Result<(CausalProof, Option<BuildSnapshotStats>)>
where
    F: FnMut(&[String], bool) -> Result<TaskOrderEval>,
{
    if cfg.snapshot.mode == crate::snapshot::SnapshotMode::None {
        let proof = prove_build_causation_with_eval(passing_order, failing_order, cfg, |order| {
            eval(order, true)
        })?;
        return Ok((proof, None));
    }

    let mut cache = BuildPrefixSnapshotCache::new_temp("prove-build-prefix")?;
    if cfg.snapshot.mode == crate::snapshot::SnapshotMode::Turbo {
        let _ = cache.ensure_shared_build_cache()?;
    }
    let (proof, stats) =
        prove_build_causation_with_eval_and_cache(passing_order, failing_order, cfg, &mut cache, eval)?;
    Ok((proof, Some(stats)))
}

fn resolve_targeted_task_name_in(candidate: &str, known: &[String]) -> Option<String> {
    if let Some(exact) = known.iter().find(|t| t.as_str() == candidate) {
        return Some(exact.clone());
    }
    let cand_leaf = candidate.rsplit(':').next().unwrap_or(candidate);
    if cand_leaf.is_empty() {
        return None;
    }
    known
        .iter()
        .find(|t| t.rsplit(':').next() == Some(cand_leaf))
        .cloned()
}

fn resolve_targeted_pairs(
    raw_pairs: &[(String, String)],
    known_tasks: &[String],
) -> Vec<(String, String)> {
    let mut resolved = Vec::new();
    let mut seen = BTreeSet::new();
    for (w, r) in raw_pairs {
        if let (Some(mw), Some(mr)) = (
            resolve_targeted_task_name_in(w, known_tasks),
            resolve_targeted_task_name_in(r, known_tasks),
        ) {
            if mw != mr && seen.insert((mw.clone(), mr.clone())) {
                resolved.push((mw, mr));
            }
        }
    }
    if resolved.is_empty() && known_tasks.len() <= 1 {
        for (w, r) in raw_pairs {
            if w != r && seen.insert((w.clone(), r.clone())) {
                resolved.push((w.clone(), r.clone()));
            }
        }
    }
    resolved
}

fn run_prove_build_orders(
    project_dir: &Path,
    gradlew: &Path,
    bisect_cfg: &BisectTasksConfig,
    eval_cfg: &ProveBuildConfig,
    cache: Option<&mut BuildPrefixSnapshotCache>,
    passing_order: &[String],
    failing_order: &[String],
) -> Result<CausalProof> {
    if eval_cfg.snapshot.mode == crate::snapshot::SnapshotMode::None {
        prove_build_causation_with_eval(passing_order, failing_order, eval_cfg, |order| {
            execute_gradle_task_order(project_dir, gradlew, bisect_cfg, order)
        })
    } else if let Some(cache_ref) = cache {
        let (mut proof, stats) = prove_build_causation_with_eval_and_cache(
            passing_order,
            failing_order,
            eval_cfg,
            cache_ref,
            |tasks_to_run, reset_clean_before_run| {
                execute_gradle_task_order_with_snapshot_control(
                    project_dir,
                    gradlew,
                    bisect_cfg,
                    tasks_to_run,
                    reset_clean_before_run,
                )
            },
        )?;
        if proof.snapshot_stats.is_none() {
            proof.snapshot_stats = Some(stats);
        }
        Ok(proof)
    } else {
        let (mut proof, stats) = prove_build_causation_with_eval_and_snapshots(
            passing_order,
            failing_order,
            eval_cfg,
            |tasks_to_run, reset_clean_before_run| {
                execute_gradle_task_order_with_snapshot_control(
                    project_dir,
                    gradlew,
                    bisect_cfg,
                    tasks_to_run,
                    reset_clean_before_run,
                )
            },
        )?;
        if proof.snapshot_stats.is_none() {
            proof.snapshot_stats = stats;
        }
        Ok(proof)
    }
}

/// Discover passing and failing Gradle task orders (if omitted) and prove the minimal
/// adjacent task swap (`PROVEN_BUILD_CAUSAL`) against `./gradlew`.
pub fn prove_build_causation(cfg: &ProveBuildConfig) -> Result<CausalProof> {
    let raw_dir = Path::new(&cfg.project_dir);
    if !raw_dir.is_dir() {
        bail!("project_dir '{}' does not exist", raw_dir.display());
    }
    let project_dir = fs::canonicalize(raw_dir).with_context(|| {
        format!("failed to canonicalize project_dir '{}'", raw_dir.display())
    })?;
    let gradlew = resolve_gradlew(&project_dir)?;

    let effective_out = cfg.out_path.clone().or_else(|| {
        project_dir
            .join("build")
            .is_dir()
            .then(|| project_dir.join("build/reports/rewind/proof.json"))
    });

    let mut bisect_cfg = BisectTasksConfig {
        project_dir: project_dir.to_string_lossy().into_owned(),
        tasks: cfg.tasks.clone(),
        passing_order: cfg.passing_order.clone(),
        failing_order: cfg.failing_order.clone(),
        output_files: cfg.output_files.clone(),
        gradle_args: cfg.gradle_args.clone(),
        check_seeds: cfg.check_seeds,
        base_seed: cfg.task_order_seed.unwrap_or(0),
        max_runs: cfg.max_probes.max(1),
        snapshot: cfg.snapshot.clone(),
    };
    let mut eval_cfg = cfg.clone();
    eval_cfg.project_dir = project_dir.to_string_lossy().into_owned();
    eval_cfg.out_path = effective_out.clone();

    let mut snapshot_cache = if cfg.snapshot.mode != crate::snapshot::SnapshotMode::None {
        let mut cache = BuildPrefixSnapshotCache::new_temp("prove-build-prefix")?;
        if cfg.snapshot.mode == crate::snapshot::SnapshotMode::Turbo
            && !bisect_cfg
                .gradle_args
                .iter()
                .any(|a| a == "--build-cache" || a == "--no-build-cache")
        {
            let turbo_args = cache.turbo_cache_gradle_args()?;
            bisect_cfg.gradle_args.extend(turbo_args.iter().cloned());
            eval_cfg.gradle_args.extend(turbo_args);
        }
        Some(cache)
    } else {
        None
    };

    if cfg.targeted {
        let raw_pairs = crate::gradle::discover_targeted_overlap_pairs(&project_dir);
        let known_tasks: Vec<String> = cfg
            .passing_order
            .as_ref()
            .filter(|p| !p.is_empty())
            .cloned()
            .unwrap_or_else(|| cfg.tasks.clone());
        for (writer, reader) in resolve_targeted_pairs(&raw_pairs, &known_tasks) {
            let order_wr = vec![writer.clone(), reader.clone()];
            let order_rw = vec![reader, writer];
            let eval_wr = if cfg.snapshot.mode == crate::snapshot::SnapshotMode::None {
                execute_gradle_task_order(&project_dir, &gradlew, &bisect_cfg, &order_wr)?
            } else {
                execute_gradle_task_order_with_snapshot_control(
                    &project_dir,
                    &gradlew,
                    &bisect_cfg,
                    &order_wr,
                    true,
                )?
            };
            let eval_rw = if cfg.snapshot.mode == crate::snapshot::SnapshotMode::None {
                execute_gradle_task_order(&project_dir, &gradlew, &bisect_cfg, &order_rw)?
            } else {
                execute_gradle_task_order_with_snapshot_control(
                    &project_dir,
                    &gradlew,
                    &bisect_cfg,
                    &order_rw,
                    true,
                )?
            };
            let matched = if eval_wr.passed && build_eval_diverges(&eval_rw, &eval_wr) {
                Some((order_wr, order_rw))
            } else if eval_rw.passed && build_eval_diverges(&eval_wr, &eval_rw) {
                Some((order_rw, order_wr))
            } else {
                None
            };
            if let Some((direct_pass, direct_fail)) = matched {
                let mut proof = run_prove_build_orders(
                    &project_dir,
                    &gradlew,
                    &bisect_cfg,
                    &eval_cfg,
                    snapshot_cache.as_mut(),
                    &direct_pass,
                    &direct_fail,
                )?;
                proof.probes_executed += 2;
                if proof.verdict == ProofVerdict::ProvenBuildCausal {
                    persist_if_requested(&proof, effective_out.as_deref())?;
                    return Ok(proof);
                }
            }
        }
    }

    let (passing_order, failing_order) = match (&cfg.passing_order, &cfg.failing_order) {
        (Some(p), Some(f)) if !p.is_empty() && !f.is_empty() => (p.clone(), f.clone()),
        _ => {
            if cfg.tasks.is_empty() {
                bail!("'tasks' must be non-empty when passing_order or failing_order is omitted");
            }
            let check_report = run_gradle_check_build(&GradleCheckBuildParams {
                project_dir: project_dir.to_string_lossy().into_owned(),
                tasks: cfg.tasks.clone(),
                seeds: cfg.check_seeds.max(2),
                base_seed: cfg.task_order_seed.unwrap_or(0),
                gradle_args: cfg.gradle_args.clone(),
                output_files: cfg.output_files.clone(),
                stop_on_conflict: Some(true),
                pairwise: true,
                parallel_clones: false,
                jobs: None,
                snapshot: cfg.snapshot.clone(),
                vm_offline: false,
                targeted: cfg.targeted,
            })?;

            let p_opt = cfg
                .passing_order
                .clone()
                .or_else(|| check_report.first_passing.as_ref().map(|p| p.task_order.clone()));
            let mut f_opt = cfg
                .failing_order
                .clone()
                .or_else(|| check_report.first_failure.as_ref().map(|f| f.task_order.clone()));

            if f_opt.is_none() && check_report.output_variants > 1 {
                if let (Some(ref p), Some(pair)) =
                    (&p_opt, check_report.conflicting_task_pairs.first())
                {
                    if let (Some(ia), Some(ib)) = (
                        p.iter().position(|t| t == &pair.earlier_in_pass),
                        p.iter().position(|t| t == &pair.later_in_pass),
                    ) {
                        if ia < ib {
                            let mut flipped = p.clone();
                            flipped.swap(ia, ib);
                            f_opt = Some(flipped);
                        }
                    }
                }
            }

            match (p_opt, f_opt) {
                (Some(p), Some(f)) if !p.is_empty() && !f.is_empty() => (p, f),
                (None, Some(f)) => {
                    let recheck =
                        execute_gradle_task_order(&project_dir, &gradlew, &bisect_cfg, &f)?;
                    if !recheck.passed {
                        let proof = CausalProof {
                            schema_version: PROOF_SCHEMA_VERSION.to_string(),
                            verdict: ProofVerdict::ProvenDeterministic,
                            cause_kind: "deterministic_build_failure".to_string(),
                            common_prefix_steps: 0,
                            minimal_diff_size: 0,
                            pivot: None,
                            flipped_order: None,
                            minimal_events_diff: Vec::new(),
                            pass_twin: None,
                            fail_twin: None,
                            necessity_proven: true,
                            sufficiency_proven: true,
                            verification: ProofVerification {
                                pass_replayed_identical: false,
                                fail_replayed_identical: true,
                                prefix_identical: true,
                            },
                            explanation: format!(
                                "All {} task-order seeds failed; re-running '{}' failed deterministically.",
                                check_report.total_seeds,
                                f.join(", ")
                            ),
                            original_run_id: None,
                            target: Some(cfg.tasks.join(" ")),
                            seed: cfg.task_order_seed,
                            factor: None,
                            build_evidence: Some(BuildCausalEvidence {
                                project_dir: project_dir.to_string_lossy().into_owned(),
                                tasks: cfg.tasks.clone(),
                                pass_order: Vec::new(),
                                fail_order: f,
                                swapped_pair: (String::new(), String::new()),
                                kotlin_fix: String::new(),
                                groovy_fix: String::new(),
                                inputs_fix: String::new(),
                                pass_output_hashes: BTreeMap::new(),
                                fail_output_hashes: recheck.output_hashes,
                                failure_excerpt: (!recheck.excerpt.trim().is_empty())
                                    .then(|| recheck.excerpt.trim().to_string()),
                            }),
                            probes_executed: check_report.total_seeds + 1,
                            outcome_breakdown: OutcomeBreakdown::default(),
                            snapshot_stats: None,
                            replay_target: None,
                            replay_config: None,
                            signature_matched: None,
                        };
                        persist_if_requested(&proof, effective_out.as_deref())?;
                        return Ok(proof);
                    }
                    let proof = build_inconclusive_proof(
                        "no_conflict",
                        check_report.diagnosis,
                        None,
                        Some(cfg.tasks.join(" ")),
                        cfg.task_order_seed,
                        check_report.total_seeds + 1,
                    );
                    persist_if_requested(&proof, effective_out.as_deref())?;
                    return Ok(proof);
                }
                _ => {
                    let proof = build_inconclusive_proof(
                        "no_conflict",
                        check_report.diagnosis,
                        None,
                        Some(cfg.tasks.join(" ")),
                        cfg.task_order_seed,
                        check_report.total_seeds,
                    );
                    persist_if_requested(&proof, effective_out.as_deref())?;
                    return Ok(proof);
                }
            }
        }
    };

    let proof = run_prove_build_orders(
        &project_dir,
        &gradlew,
        &bisect_cfg,
        &eval_cfg,
        snapshot_cache.as_mut(),
        &passing_order,
        &failing_order,
    )?;
    persist_if_requested(&proof, effective_out.as_deref())?;
    Ok(proof)
}

/// Automatically select the causal proof pipeline matching `fail_run_id`'s configuration
/// (perturbation -> environment/input -> schedule causation).
pub fn prove_auto(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    fail_run_id: &str,
    config: &ProveConfig,
) -> Result<CausalProof> {
    let (raw_fail_rec, fail_dir) = store.read_run_record(fail_run_id)?;
    let fail_rec = effective_fail_record(&raw_fail_rec, config);
    if fail_rec.status.is_pass() {
        bail!(
            "run '{}' has status '{}'; expected a failing run",
            fail_rec.run_id,
            fail_rec.status
        );
    }

    let proof_path = default_proof_path(&fail_dir, config);
    if let Some(proof) = check_non_provable_outcome(&fail_rec, "a causal proof") {
        let proof = proof.with_signature_match(config.expected_signature.as_ref(), Some(&fail_rec));
        proof.write_proof_file(&proof_path)?;
        return Ok(proof);
    }

    if is_deterministic_perturbation_failure(&fail_rec)
        || !enumerate_active_perturbations(&fail_rec).is_empty()
    {
        let pert_proof = prove_perturbation_causation(store, adapter, fail_run_id, config)?;
        if pert_proof.verdict == ProofVerdict::ProvenPerturbationCausal {
            return Ok(pert_proof);
        }
    }

    if !non_default_env_dimensions(&fail_rec).is_empty() {
        let env_proof = prove_env_causation(store, adapter, fail_run_id, config)?;
        if env_proof.verdict == ProofVerdict::ProvenInputCausal {
            return Ok(env_proof);
        }
    }

    prove_schedule_causation(store, adapter, fail_run_id, config)
}

fn fallback_request_for_proof(
    store: Option<&RunStore>,
    proof: &CausalProof,
) -> Result<RunRequest> {
    if let Some(store) = store {
        for candidate_id in [
            proof.original_run_id.as_deref(),
            proof.fail_twin.as_ref().map(|t| t.run_id.as_str()),
            proof.pass_twin.as_ref().map(|t| t.run_id.as_str()),
        ]
        .into_iter()
        .flatten()
        {
            if let Ok((rec, _)) = store.read_run_record(candidate_id) {
                let mut req = build_request_from_record(&rec, &ProveConfig::default());
                if let Some(seed) = proof.seed {
                    req.seed = seed;
                }
                return Ok(req);
            }
        }
    }

    if let Some(rc) = &proof.replay_config {
        let target = proof
            .replay_target
            .clone()
            .or_else(|| (!rc.target.is_empty()).then(|| rc.target.clone()))
            .or_else(|| proof.target.clone())
            .context("proof replayConfig has no target for verification")?;
        return Ok(rc.to_run_request(target, proof.seed.unwrap_or(rc.seed)));
    }

    let target = proof
        .replay_target
        .clone()
        .or_else(|| proof.target.clone())
        .context("proof has neither store records nor target for verification")?;
    Ok(RunRequest {
        runtime: RuntimeKind::Python,
        target,
        mode: RunMode::Check,
        strategy: StrategyKind::Pct,
        seed: proof.seed.unwrap_or(0),
        depth: 3,
        max_steps: 100_000,
        timeout_virtual_ns: 30_000_000_000,
        debug: false,
        inputs_hash: String::new(),
        runtime_version: String::new(),
        unmanaged_block_ms: 2000,
        target_kind: String::new(),
        preempt_on: String::new(),
        detect_external_io: false,
        fail_on_external_io: false,
        fault_inject: Vec::new(),
        granularity: "full".to_string(),
        virtual_cpus: DEFAULT_VIRTUAL_CPUS,
        timezone: DEFAULT_TIMEZONE.to_string(),
        locale: DEFAULT_LOCALE.to_string(),
        perturbations: PerturbationConfig::default(),
        pct_horizon: None,
        conflict_sites: Vec::new(),
        first_concurrent_step: None,
        last_concurrent_step: None,
        pass_fast: false,
        no_cache: true,
        wall_timeout_ms: DEFAULT_WALL_TIMEOUT_MS,
        forced_step: None,
        forced_tid: None,
        record_branch_points: false,
        port_isolation: false,
        port_range_base: None,
        port_range_size: None,
        netns: false,
        snapshot: crate::snapshot::SnapshotRunConfig::default(),
        no_warm_pool: false,
    })
}

fn parse_fault_rule_for_factor(raw: &str) -> Option<crate::fault_spec::FaultRule> {
    crate::fault_spec::parse_inline_fault_rule(raw)
        .ok()
        .or_else(|| serde_json::from_str::<crate::fault_spec::FaultRule>(raw).ok())
}

fn apply_factor_value(req: &mut RunRequest, factor: &FactorIntervention, is_fail: bool) -> Vec<(String, String)> {
    let val = if is_fail {
        &factor.fail_value
    } else {
        &factor.pass_value
    };
    let mut env_vars = Vec::new();
    if factor.kind == "perturbation" {
        let enabled = val != "false" && val != "none";
        let pert = match factor.name.as_str() {
            "clockChaos" => Some(ActivePerturbation::ClockChaos),
            "clockEpoch" => ClockEpoch::from_str_name(val).map(ActivePerturbation::ClockEpoch),
            "listdirShuffle" => Some(ActivePerturbation::ListdirShuffle),
            "hermeticFs" => Some(ActivePerturbation::HermeticFs),
            "failOnUnhermeticFs" => Some(ActivePerturbation::FailOnUnhermeticFs),
            "scrubEnv" => Some(ActivePerturbation::ScrubEnv),
            "gcChaos" => Some(ActivePerturbation::GcChaos),
            "testOrderSeed" => val.parse::<u64>().ok().map(ActivePerturbation::TestOrderSeed),
            "checkStateLeak" => Some(ActivePerturbation::CheckStateLeak),
            "detectSubprocess" => Some(ActivePerturbation::DetectSubprocess),
            "detectLockCycles" => Some(ActivePerturbation::DetectLockCycles),
            "detectRaces" => Some(ActivePerturbation::DetectRaces),
            "checkResourceLeaks" => Some(ActivePerturbation::CheckResourceLeaks),
            "cancelChaos" => Some(ActivePerturbation::CancelChaos),
            "seedEntropy" => Some(ActivePerturbation::SeedEntropy),
            "spuriousWakeups" => Some(ActivePerturbation::SpuriousWakeups),
            "staleReads" => Some(ActivePerturbation::StaleReads),
            "timeoutChaos" => Some(ActivePerturbation::TimeoutChaos),
            "interruptChaos" => Some(ActivePerturbation::InterruptChaos),
            "collectionShuffle" => Some(ActivePerturbation::CollectionShuffle),
            "checkStaticMutation" => Some(ActivePerturbation::CheckStaticMutation),
            "detectPortLeaks" => Some(ActivePerturbation::DetectPortLeaks),
            "detectCheckThenAct" => Some(ActivePerturbation::DetectCheckThenAct),
            "detectFragileAsserts" => Some(ActivePerturbation::DetectFragileAsserts),
            "shuffleClasspath" => Some(ActivePerturbation::ShuffleClasspath),
            "stepCostNs" => val.parse::<u64>().ok().map(ActivePerturbation::StepCostNs),
            "sleepJitterPct" => val.parse::<u32>().ok().map(ActivePerturbation::SleepJitterPct),
            "failOnUnmanaged" => Some(ActivePerturbation::FailOnUnmanaged),
            "failOnExternalIo" => Some(ActivePerturbation::FailOnExternalIo),
            "faultInject" => Some(ActivePerturbation::FaultInject(factor.fail_value.clone())),
            "unmanagedPolicy" => crate::schema::UnmanagedPolicy::from_str_name(val)
                .map(ActivePerturbation::UnmanagedPolicy),
            "executorDescriptors" => {
                enabled.then(|| ActivePerturbation::ExecutorDescriptors(val.clone()))
            }
            "queueDelayMaxMs" => val.parse::<u64>().ok().map(ActivePerturbation::QueueDelayMaxMs),
            "faultSpecs" => parse_fault_rule_for_factor(&factor.fail_value)
                .map(ActivePerturbation::FaultSpec),
            _ => None,
        };
        if let Some(p) = pert {
            p.set_enabled(req, enabled);
        } else if !enabled {
            // Resetting option fields when pass_value is "none".
            match factor.name.as_str() {
                "clockEpoch" => req.perturbations.clock_epoch = None,
                "testOrderSeed" => req.perturbations.test_order_seed = None,
                "stepCostNs" => req.perturbations.step_cost_ns = None,
                "sleepJitterPct" => req.perturbations.sleep_jitter_pct = None,
                "faultInject" => req.fault_inject.clear(),
                "unmanagedPolicy" => req.perturbations.unmanaged_policy = None,
                "executorDescriptors" => req.perturbations.executor_descriptors = None,
                "queueDelayMaxMs" => req.perturbations.queue_delay_max_ms = None,
                "faultSpecs" => req.perturbations.fault_specs.clear(),
                _ => {}
            }
        }
    } else {
        match factor.name.as_str() {
            "timezone" => {
                req.timezone = val.clone();
                env_vars.push(("TZ".to_string(), val.clone()));
            }
            "locale" => {
                req.locale = val.clone();
                env_vars.push(("LANG".to_string(), val.clone()));
                env_vars.push(("LC_ALL".to_string(), val.clone()));
            }
            "virtualCpus" | "virtual_cpus" => {
                req.virtual_cpus = val.parse::<u32>().unwrap_or(DEFAULT_VIRTUAL_CPUS);
                env_vars.push(("REWIND_VIRTUAL_CPUS".to_string(), val.clone()));
            }
            "listdirShuffle" | "listdir_shuffle" => {
                let b = val == "true";
                req.perturbations.listdir_shuffle = b;
                env_vars.push((
                    "REWIND_LISTDIR_SHUFFLE".to_string(),
                    if b { "true" } else { "false" }.to_string(),
                ));
            }
            "scrubEnv" | "scrub_env" => {
                req.perturbations.scrub_env = val == "true";
            }
            "empty_home" => {
                if !is_fail {
                    // Leave default HOME
                } else {
                    env_vars.push(("HOME".to_string(), String::new()));
                }
            }
            "empty_path" => {
                if is_fail {
                    env_vars.push(("PATH".to_string(), String::new()));
                }
            }
            other => {
                env_vars.push((other.to_string(), val.clone()));
            }
        }
    }
    env_vars
}

/// Re-verify an existing [`CausalProof`] against the current codebase or build to determine
/// whether the bug still reproduces or is now `FIXED`.
pub fn verify_proof(
    store_opt: Option<&RunStore>,
    adapter_opt: Option<&dyn WorkerAdapter>,
    proof: &CausalProof,
    build_eval_opt: Option<&mut dyn FnMut(&[String]) -> Result<TaskOrderEval>>,
) -> Result<CausalProof> {
    match proof.verdict {
        ProofVerdict::Fixed | ProofVerdict::Inconclusive => Ok(proof.clone()),
        ProofVerdict::ProvenCausal => {
            let store = store_opt.context("RunStore is required to verify PROVEN_CAUSAL proof")?;
            let adapter =
                adapter_opt.context("WorkerAdapter is required to verify PROVEN_CAUSAL proof")?;
            let pivot = proof
                .pivot
                .as_ref()
                .context("PROVEN_CAUSAL proof missing pivot")?;

            let mut probes = 0usize;
            let base_req = fallback_request_for_proof(Some(store), proof)?;

            // Try exact Replay if both twin runs are present in store.
            if let (Some(pt), Some(ft)) = (&proof.pass_twin, &proof.fail_twin) {
                if let (Ok((p_rec, p_dir)), Ok((f_rec, f_dir))) = (
                    store.read_run_record(&pt.run_id),
                    store.read_run_record(&ft.run_id),
                ) {
                    if p_dir.join("schedule.bin").is_file() && f_dir.join("schedule.bin").is_file() {
                        let p_req = build_request_from_record(&p_rec, &ProveConfig::default());
                        let f_req = build_request_from_record(&f_rec, &ProveConfig::default());
                        let p_ok = replay_run_and_verify(
                            store,
                            adapter,
                            &p_rec,
                            &p_req,
                            &mut probes,
                            None,
                        )?;
                        let f_ok = replay_run_and_verify(
                            store,
                            adapter,
                            &f_rec,
                            &f_req,
                            &mut probes,
                            None,
                        )?;
                        if p_ok && f_ok {
                            let mut out = proof.clone();
                            out.verdict = ProofVerdict::ProvenCausal;
                            out.verification.pass_replayed_identical = true;
                            out.verification.fail_replayed_identical = true;
                            out.probes_executed = probes;
                            return Ok(out);
                        }
                    }
                }
            }

            // Replays diverged (e.g., code changed) or twins absent: re-run forced schedules.
            let pass_tid = parse_tid_str(&pivot.pass_tid);
            let fail_tid = parse_tid_str(&pivot.fail_tid);

            let mut pass_req = base_req.clone();
            pass_req.mode = RunMode::Check;
            pass_req.no_cache = true;
            pass_req.forced_step = Some(pivot.step);
            pass_req.forced_tid = pass_tid;
            probes += 1;
            let pass_cand = execute_single_run(store, adapter, &pass_req)?;
            let _ = store.delete_run(&pass_cand.run_id);

            let mut fail_req = base_req.clone();
            fail_req.mode = RunMode::Check;
            fail_req.no_cache = true;
            fail_req.forced_step = Some(pivot.step);
            fail_req.forced_tid = fail_tid;
            probes += 1;
            let fail_cand = execute_single_run(store, adapter, &fail_req)?;
            let _ = store.delete_run(&fail_cand.run_id);

            let pass_oc = classify_outcome(&pass_cand);
            let fail_oc = classify_outcome(&fail_cand);
            let mut bd = OutcomeBreakdown::default();
            bd.add_outcome(pass_oc);
            bd.add_outcome(fail_oc);

            if pass_oc == OutcomeClass::TargetPass && fail_oc == OutcomeClass::TargetPass {
                let mut unforced_req = base_req;
                unforced_req.mode = RunMode::Check;
                unforced_req.no_cache = true;
                probes += 1;
                let unforced = execute_single_run(store, adapter, &unforced_req)?;
                let _ = store.delete_run(&unforced.run_id);
                let unforced_oc = classify_outcome(&unforced);
                bd.add_outcome(unforced_oc);

                if unforced_oc == OutcomeClass::TargetPass {
                    let mut out = proof.clone();
                    out.verdict = ProofVerdict::Fixed;
                    out.cause_kind = "fixed".to_string();
                    out.explanation = format!(
                        "Both the previously passing ({}) and previously failing ({}) schedule choices at step {} plus an unforced check now PASS; the causal bug is fixed.",
                        pivot.pass_tid, pivot.fail_tid, pivot.step
                    );
                    out.probes_executed = probes;
                    out.outcome_breakdown = bd;
                    return Ok(out);
                }
            }

            if pass_oc == OutcomeClass::TargetPass && fail_oc == OutcomeClass::TargetFailure {
                let mut out = proof.clone();
                out.verdict = ProofVerdict::ProvenCausal;
                out.probes_executed = probes;
                out.outcome_breakdown = bd;
                return Ok(out);
            }

            let mut out = proof.clone();
            out.verdict = ProofVerdict::Inconclusive;
            out.cause_kind = "verification_unexpected_failure".to_string();
            out.explanation = format!(
                "Schedule verification produced unexpected outcomes (pass_probe={}, fail_probe={}).",
                pass_oc, fail_oc
            );
            out.probes_executed = probes;
            out.outcome_breakdown = bd;
            Ok(out)
        }
        ProofVerdict::ProvenPerturbationCausal | ProofVerdict::ProvenInputCausal => {
            let store = store_opt.context("RunStore is required to verify factor proof")?;
            let adapter =
                adapter_opt.context("WorkerAdapter is required to verify factor proof")?;
            let factor = proof
                .factor
                .as_ref()
                .context("factor proof missing factor intervention")?;

            let base_req = fallback_request_for_proof(Some(store), proof)?;
            let mut pass_req = if let Some(pt) = &proof.pass_twin {
                if let Ok((rec, _)) = store.read_run_record(&pt.run_id) {
                    build_request_from_record(&rec, &ProveConfig::default())
                } else {
                    base_req.clone()
                }
            } else {
                base_req.clone()
            };
            let pass_env = apply_factor_value(&mut pass_req, factor, false);
            pass_req.mode = RunMode::Check;
            pass_req.no_cache = true;
            if let Some(seed) = proof.seed {
                pass_req.seed = seed;
            }

            let mut fail_req = if let Some(ft) = &proof.fail_twin {
                if let Ok((rec, _)) = store.read_run_record(&ft.run_id) {
                    build_request_from_record(&rec, &ProveConfig::default())
                } else {
                    base_req
                }
            } else {
                base_req
            };
            let fail_env = apply_factor_value(&mut fail_req, factor, true);
            fail_req.mode = RunMode::Check;
            fail_req.no_cache = true;
            if let Some(seed) = proof.seed {
                fail_req.seed = seed;
            }

            let pass_overlay = EnvOverlayAdapter {
                inner: adapter,
                env_overrides: pass_env,
            };
            let fail_overlay = EnvOverlayAdapter {
                inner: adapter,
                env_overrides: fail_env,
            };

            let pass_cand = execute_single_run(store, &pass_overlay, &pass_req)?;
            let _ = store.delete_run(&pass_cand.run_id);
            let fail_cand = execute_single_run(store, &fail_overlay, &fail_req)?;
            let _ = store.delete_run(&fail_cand.run_id);

            let pass_oc = classify_outcome(&pass_cand);
            let fail_oc = classify_outcome(&fail_cand);
            let mut bd = OutcomeBreakdown::default();
            bd.add_outcome(pass_oc);
            bd.add_outcome(fail_oc);

            let mut out = proof.clone();
            out.probes_executed = 2;
            out.outcome_breakdown = bd;
            if pass_oc == OutcomeClass::TargetPass && fail_oc == OutcomeClass::TargetPass {
                out.verdict = ProofVerdict::Fixed;
                out.cause_kind = "fixed".to_string();
                out.explanation = format!(
                    "Both {}='{}' and {}='{}' now PASS; the causal factor bug is fixed.",
                    factor.name, factor.pass_value, factor.name, factor.fail_value
                );
            } else if pass_oc == OutcomeClass::TargetPass && fail_oc == OutcomeClass::TargetFailure {
                out.verdict = proof.verdict;
            } else {
                out.verdict = ProofVerdict::Inconclusive;
                out.cause_kind = "verification_unexpected_failure".to_string();
            }
            Ok(out)
        }
        ProofVerdict::ProvenBuildCausal => {
            let evidence = proof
                .build_evidence
                .as_ref()
                .context("PROVEN_BUILD_CAUSAL proof missing buildEvidence")?;
            let output_files: Vec<String> = evidence.pass_output_hashes.keys().cloned().collect();

            let mut default_eval = |order: &[String]| -> Result<TaskOrderEval> {
                let project_dir = Path::new(&evidence.project_dir);
                let gradlew = resolve_gradlew(project_dir)?;
                let bisect_cfg = BisectTasksConfig {
                    project_dir: evidence.project_dir.clone(),
                    tasks: evidence.tasks.clone(),
                    passing_order: None,
                    failing_order: None,
                    output_files: output_files.clone(),
                    gradle_args: Vec::new(),
                    check_seeds: 2,
                    base_seed: 0,
                    max_runs: 10,
                    snapshot: Default::default(),
                };
                execute_gradle_task_order(project_dir, &gradlew, &bisect_cfg, order)
            };

            let eval: &mut dyn FnMut(&[String]) -> Result<TaskOrderEval> = match build_eval_opt {
                Some(e) => e,
                None => &mut default_eval,
            };

            let pass_eval = eval(&evidence.pass_order)?;
            let fail_eval = eval(&evidence.fail_order)?;

            let mut out = proof.clone();
            out.probes_executed = 2;
            if pass_eval.passed && !build_eval_diverges(&fail_eval, &pass_eval) {
                out.verdict = ProofVerdict::Fixed;
                out.cause_kind = "fixed".to_string();
                out.explanation = format!(
                    "Both task order [{}] and swapped order [{}] now PASS with identical output hashes; the build-order bug is fixed.",
                    evidence.pass_order.join(", "),
                    evidence.fail_order.join(", ")
                );
            } else if pass_eval.passed && build_eval_diverges(&fail_eval, &pass_eval) {
                out.verdict = ProofVerdict::ProvenBuildCausal;
            } else {
                out.verdict = ProofVerdict::Inconclusive;
                out.cause_kind = "verification_unexpected_failure".to_string();
            }
            Ok(out)
        }
        ProofVerdict::ProvenDeterministic => {
            if let Some(evidence) = &proof.build_evidence {
                let output_files: Vec<String> =
                    evidence.fail_output_hashes.keys().cloned().collect();
                let mut default_eval = |order: &[String]| -> Result<TaskOrderEval> {
                    let project_dir = Path::new(&evidence.project_dir);
                    let gradlew = resolve_gradlew(project_dir)?;
                    let bisect_cfg = BisectTasksConfig {
                        project_dir: evidence.project_dir.clone(),
                        tasks: evidence.tasks.clone(),
                        passing_order: None,
                        failing_order: None,
                        output_files: output_files.clone(),
                        gradle_args: Vec::new(),
                        check_seeds: 2,
                        base_seed: 0,
                        max_runs: 10,
                        snapshot: Default::default(),
                    };
                    execute_gradle_task_order(project_dir, &gradlew, &bisect_cfg, order)
                };
                let eval: &mut dyn FnMut(&[String]) -> Result<TaskOrderEval> = match build_eval_opt {
                    Some(e) => e,
                    None => &mut default_eval,
                };
                let ev = eval(&evidence.fail_order)?;
                let mut out = proof.clone();
                out.probes_executed = 1;
                if ev.passed {
                    out.verdict = ProofVerdict::Fixed;
                    out.cause_kind = "fixed".to_string();
                }
                return Ok(out);
            }

            let store =
                store_opt.context("RunStore is required to verify PROVEN_DETERMINISTIC proof")?;
            let adapter = adapter_opt
                .context("WorkerAdapter is required to verify PROVEN_DETERMINISTIC proof")?;
            let mut req = fallback_request_for_proof(Some(store), proof)?;
            req.mode = RunMode::Check;
            req.strategy = StrategyKind::Pct;
            req.depth = 1;
            req.no_cache = true;
            let cand = execute_single_run(store, adapter, &req)?;
            let _ = store.delete_run(&cand.run_id);
            let oc = classify_outcome(&cand);
            let mut bd = OutcomeBreakdown::default();
            bd.add_outcome(oc);

            let mut out = proof.clone();
            out.probes_executed = 1;
            out.outcome_breakdown = bd;
            if oc == OutcomeClass::TargetPass {
                out.verdict = ProofVerdict::Fixed;
                out.cause_kind = "fixed".to_string();
                out.explanation = "Deterministic baseline run now PASSES; the bug is fixed.".to_string();
            }
            Ok(out)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::serialize_events;
    use crate::runner::WorkerCommand;
    use crate::schedule::ScheduleStep;
    use crate::schema::FailureInfo;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use tempfile::tempdir;

    fn make_event(
        step: u64,
        tid: &str,
        kind: EventKind,
        op: &str,
        loc: &str,
        res: &str,
    ) -> CanonicalEvent {
        CanonicalEvent {
            step,
            t: step * 1000,
            tid: tid.to_string(),
            kind,
            op: op.to_string(),
            loc: loc.to_string(),
            res: res.to_string(),
            detail: String::new(),
        }
    }

    fn write_mock_run(
        store: &RunStore,
        run_id: &str,
        status: RunStatus,
        steps: u64,
        events: &[CanonicalEvent],
        schedule: Option<&Schedule>,
        replayable: Option<bool>,
    ) -> PathBuf {
        let dir = store.root().join(run_id);
        fs::create_dir_all(&dir).unwrap();
        let bytes = serialize_events(events).unwrap();
        fs::write(dir.join("events.jsonl"), &bytes).unwrap();
        let event_hash = crate::events::compute_event_hash(&bytes);
        if let Some(sched) = schedule {
            sched.write_to_file(&dir.join("schedule.bin")).unwrap();
        }
        let rec = RunRecord {
            format_version: 1,
            run_id: run_id.to_string(),
            runtime: RuntimeKind::Python,
            runtime_version: "3.13.0".to_string(),
            target: "tests/test_race.py::test_counter".to_string(),
            command: vec!["python".to_string()],
            inputs_hash: "sha256:00".to_string(),
            strategy: StrategyKind::Pct,
            seed: 7,
            depth: 3,
            max_steps: 1000,
            timeout_virtual_ns: 30_000_000_000,
            parent_run_id: None,
            fork_from_step: None,
            status,
            exit_code: if status.is_pass() { 0 } else { 1 },
            steps,
            virtual_time_ns: steps * 1000,
            event_count: events.len() as u64,
            event_hash,
            failure: (!status.is_pass()).then(|| FailureInfo {
                kind: "assertion".to_string(),
                message: "counter mismatch".to_string(),
                step: Some(steps),
                thread: Some("T0".to_string()),
                location: None,
                deadlock: None,
                divergence: None,
            }),
            started_at_utc: "2026-12-10T00:00:00Z".to_string(),
            duration_ms: 5,
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            granularity: "full".to_string(),
            virtual_cpus: DEFAULT_VIRTUAL_CPUS,
            timezone: DEFAULT_TIMEZONE.to_string(),
            locale: DEFAULT_LOCALE.to_string(),
            replayable,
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
        };
        store.write_run_record(&dir, &rec).unwrap();
        dir
    }

    struct ScheduleMockAdapter {
        bug_fixed: Arc<AtomicBool>,
        pivot_step: u64,
    }

    impl WorkerAdapter for ScheduleMockAdapter {
        fn build_command(
            &self,
            _req: &RunRequest,
            run_dir: &Path,
            config_path: &Path,
        ) -> Result<WorkerCommand> {
            let fixed = if self.bug_fixed.load(Ordering::Relaxed) {
                "1"
            } else {
                "0"
            };
            let script = format!(
                r#"
import json, os, sys
with open(sys.argv[1]) as f:
    cfg = json.load(f)
run_dir = cfg["runDir"]
mode = cfg["mode"]
forced_step = cfg.get("forcedStep")
forced_tid = cfg.get("forcedTid")
fixed = {fixed} == 1

def emit(events):
    with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
        for ev in events:
            out.write(json.dumps(ev, separators=(",", ":")) + "\n")

def write_sched(tids):
    # Write a minimal valid RWND v1 schedule
    data = bytearray(b"RWND")
    data += (1).to_bytes(2, "little")
    data += (0).to_bytes(2, "little")
    data += int(cfg["seed"]).to_bytes(8, "little")
    for tid in tids:
        data.append(tid & 0x7F)
        data.append(0)
    with open(os.path.join(run_dir, "schedule.bin"), "wb") as f:
        f.write(data)

# Determine tid at pivot step {pivot}
# Default (unforced) chooses T0 (fails unless fixed).
# Forcing T1 at pivot step passes; forcing T0 at pivot step fails unless fixed.
if mode == "replay":
    with open(cfg["parentEventsPath"], "r") as pf:
        lines = [json.loads(line) for line in pf if line.strip()]
    # Detect whether code changed relative to parent failure
    has_fail = any(ev.get("detail") == "wrong" for ev in lines)
    if fixed and has_fail:
        # Code changed -> replay diverges!
        lines[-1]["detail"] = "fixed_now"
        with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
            for ev in lines:
                out.write(json.dumps(ev, separators=(",", ":")) + "\n")
        res = {{"status": "pass", "exitCode": 0, "steps": len(lines)-1, "virtualTimeNs": 4000}}
    else:
        with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
            for ev in lines:
                out.write(json.dumps(ev, separators=(",", ":")) + "\n")
        status = "fail" if has_fail else "pass"
        res = {{"status": status, "exitCode": 0 if status == "pass" else 1, "steps": len(lines)-1, "virtualTimeNs": 4000,
               "failure": None if status == "pass" else {{"kind": "assertion", "message": "race lost", "step": 4}}}}
else:
    chose_t1 = (forced_step == {pivot} and forced_tid == 1)
    passed = True if fixed else chose_t1
    events = [
        {{"step": 0, "t": 0, "tid": "T0", "kind": "RUN_START", "op": "start", "loc": "", "res": "", "detail": "seed=7"}},
        {{"step": 1, "t": 1000, "tid": "T0", "kind": "THREAD_CREATE", "op": "thread.start", "loc": "race.py:5", "res": "T1", "detail": ""}},
        {{"step": 2, "t": 2000, "tid": "T0", "kind": "STEP", "op": "prep", "loc": "race.py:8", "res": "", "detail": ""}},
    ]
    if chose_t1:
        events.append({{"step": 3, "t": 3000, "tid": "T1", "kind": "MEM_WRITE", "op": "write", "loc": "race.py:21", "res": "shared_x", "detail": "ok"}})
        events.append({{"step": 4, "t": 4000, "tid": "T0", "kind": "MEM_READ", "op": "read", "loc": "race.py:12", "res": "shared_x", "detail": "ok"}})
        write_sched([0, 0, 1, 0])
    else:
        detail = "ok" if fixed else "wrong"
        events.append({{"step": 3, "t": 3000, "tid": "T0", "kind": "MEM_READ", "op": "read", "loc": "race.py:12", "res": "shared_x", "detail": detail}})
        events.append({{"step": 4, "t": 4000, "tid": "T1", "kind": "MEM_WRITE", "op": "write", "loc": "race.py:21", "res": "shared_x", "detail": detail}})
        write_sched([0, 0, 0, 1])
    emit(events)
    res = {{
        "status": "pass" if passed else "fail",
        "exitCode": 0 if passed else 1,
        "steps": 4,
        "virtualTimeNs": 4000,
        "failure": None if passed else {{"kind": "assertion", "message": "race lost", "step": 4}}
    }}

with open(os.path.join(run_dir, ".worker_result.json"), "w") as out:
    json.dump(res, out)
"#,
                pivot = self.pivot_step
            );
            Ok(WorkerCommand {
                program: "python3".to_string(),
                args: vec!["-c".to_string(), script, config_path.to_string_lossy().into_owned()],
                env: Vec::new(),
                cwd: Some(run_dir.to_path_buf()),
            })
        }
    }

    #[test]
    fn branch_point_deserializes_int_and_string_tids_and_derives_overlapping_spans() {
        let json = r#"{
            "schemaVersion": "rewind-branch-points/v1",
            "points": [
                {"step": 2, "chosenTid": "T0", "alternatives": ["T1", 2], "loc": "a.py:10", "op": "read"},
                {"step": 3, "chosenTid": 1, "alternatives": ["0"], "loc": null, "op": "write"}
            ]
        }"#;
        let parsed: BranchPointsFile = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.schema_version, BRANCH_POINTS_SCHEMA_VERSION);
        assert_eq!(parsed.points[0].chosen_tid, 0);
        assert_eq!(parsed.points[0].alternatives, vec![1, 2]);
        assert_eq!(parsed.points[1].chosen_tid, 1);
        assert_eq!(parsed.points[1].alternatives, vec![0]);
        assert_eq!(parsed.points[1].loc, "");

        let reserialized = serde_json::to_string(&parsed).unwrap();
        assert!(reserialized.contains("\"chosenTid\":0"));
        assert!(reserialized.contains("\"alternatives\":[1,2]"));

        // Derive without THREAD_CREATE using overlapping spans: T0 on steps 1..3, T1 on step 2..2.
        let events = vec![
            make_event(1, "T0", EventKind::Step, "step", "a.py:1", ""),
            make_event(2, "T1", EventKind::MemWrite, "write", "a.py:2", "x"),
            make_event(3, "T0", EventKind::MemRead, "read", "a.py:3", "x"),
        ];
        let pts = derive_branch_points_from_trace(None, &events);
        assert_eq!(pts.len(), 1);
        assert_eq!(pts[0].step, 2);
        assert_eq!(pts[0].chosen_tid, 1);
        assert_eq!(pts[0].alternatives, vec![0]);
    }

    #[test]
    fn branch_points_file_accepts_java_python_branch_points_alias_and_metadata() {
        let json = r#"{
            "schemaVersion": "rewind-branch-points/v1",
            "totalBranchPoints": 1,
            "truncated": false,
            "branchPoints": [
                {"step": 2, "chosenTid": "T0", "alternatives": ["T1"], "loc": "Counter.java:18", "op": "MEM_READ"}
            ]
        }"#;

        let parsed: BranchPointsFile = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.schema_version, BRANCH_POINTS_SCHEMA_VERSION);
        assert_eq!(
            parsed.points,
            vec![BranchPoint {
                step: 2,
                chosen_tid: 0,
                alternatives: vec![1],
                loc: "Counter.java:18".to_string(),
                op: "MEM_READ".to_string(),
            }]
        );

        let tmp = tempdir().unwrap();
        let bp_path = tmp.path().join("branch_points.json");
        fs::write(&bp_path, json).unwrap();
        let via_file = parse_branch_points_file(&bp_path).unwrap();
        assert_eq!(via_file, parsed.points);

        // Round-trip serialization/deserialization succeeds cleanly.
        let serialized = serde_json::to_string(&parsed).unwrap();
        let round_trip: BranchPointsFile = serde_json::from_str(&serialized).unwrap();
        assert_eq!(round_trip, parsed);

        // Omitted schemaVersion, loc/op omitted or null, and integer/string tids.
        let minimal_json = r#"{
            "branchPoints": [
                {"step": 5, "chosenTid": 0, "alternatives": [1]},
                {"step": 6, "chosenTid": "T1", "alternatives": ["T0"], "loc": null, "op": null}
            ]
        }"#;
        let minimal: BranchPointsFile = serde_json::from_str(minimal_json).unwrap();
        assert_eq!(minimal.schema_version, BRANCH_POINTS_SCHEMA_VERSION);
        assert_eq!(minimal.points.len(), 2);
        assert_eq!(minimal.points[0].loc, "");
        assert_eq!(minimal.points[0].op, "");
        assert_eq!(minimal.points[1].loc, "");
        assert_eq!(minimal.points[1].op, "");
    }

    #[test]
    fn prove_schedule_causation_with_branch_points_and_verify_proof_fixed() {
        let tmp = tempdir().unwrap();
        let store = RunStore::new(tmp.path().join("runs"));
        let events = vec![
            make_event(0, "T0", EventKind::RunStart, "start", "", ""),
            make_event(1, "T0", EventKind::ThreadCreate, "thread.start", "race.py:5", "T1"),
            make_event(2, "T0", EventKind::Step, "prep", "race.py:8", ""),
            make_event(3, "T0", EventKind::MemRead, "read", "race.py:12", "shared_x"),
            make_event(4, "T1", EventKind::MemWrite, "write", "race.py:21", "shared_x"),
        ];
        let sched = Schedule::new(
            7,
            vec![
                ScheduleStep { thread_id: 0, kind: DecisionKind::Run, clock_advance_ns: None },
                ScheduleStep { thread_id: 0, kind: DecisionKind::Run, clock_advance_ns: None },
                ScheduleStep { thread_id: 0, kind: DecisionKind::Run, clock_advance_ns: None },
                ScheduleStep { thread_id: 1, kind: DecisionKind::Run, clock_advance_ns: None },
            ],
        );
        let fail_dir = write_mock_run(&store, "fail0001", RunStatus::Fail, 4, &events, Some(&sched), Some(true));
        let bp_file = BranchPointsFile {
            schema_version: BRANCH_POINTS_SCHEMA_VERSION.to_string(),
            points: vec![
                BranchPoint { step: 2, chosen_tid: 0, alternatives: vec![1], loc: "race.py:8".into(), op: "prep".into() },
                BranchPoint { step: 3, chosen_tid: 0, alternatives: vec![1], loc: "race.py:12".into(), op: "read".into() },
            ],
        };
        fs::write(
            fail_dir.join("branch_points.json"),
            serde_json::to_string_pretty(&bp_file).unwrap(),
        )
        .unwrap();

        let bug_fixed = Arc::new(AtomicBool::new(false));
        let adapter = ScheduleMockAdapter {
            bug_fixed: bug_fixed.clone(),
            pivot_step: 3,
        };
        let proof = prove_schedule_causation(&store, &adapter, "fail0001", &ProveConfig::default()).unwrap();

        assert_eq!(proof.schema_version, PROOF_SCHEMA_VERSION);
        assert_eq!(proof.verdict, ProofVerdict::ProvenCausal);
        assert_eq!(proof.cause_kind, "single_schedule_switch");
        assert_eq!(proof.minimal_diff_size, 1);
        assert_eq!(proof.common_prefix_steps, 3);
        assert!(proof.necessity_proven);
        assert!(proof.sufficiency_proven);
        assert!(proof.verification.pass_replayed_identical);
        assert!(proof.verification.fail_replayed_identical);
        assert!(proof.verification.prefix_identical);

        let pivot = proof.pivot.as_ref().unwrap();
        assert_eq!(pivot.step, 3);
        assert_eq!(pivot.pass_tid, "T1");
        assert_eq!(pivot.fail_tid, "T0");
        let flipped = proof.flipped_order.as_ref().unwrap();
        assert_eq!(flipped.shared_resource, "shared_x");
        assert!(!proof.minimal_events_diff.is_empty());
        assert!(fail_dir.join("proof.json").is_file());

        // verify_proof before fix -> PROVEN_CAUSAL
        let before = verify_proof(Some(&store), Some(&adapter), &proof, None).unwrap();
        assert_eq!(before.verdict, ProofVerdict::ProvenCausal);

        // verify_proof after fix -> FIXED
        bug_fixed.store(true, Ordering::Relaxed);
        let after = verify_proof(Some(&store), Some(&adapter), &proof, None).unwrap();
        assert_eq!(after.verdict, ProofVerdict::Fixed);
    }

    #[test]
    fn prove_schedule_causation_falls_back_when_branch_points_absent_and_handles_non_replayable() {
        let tmp = tempdir().unwrap();
        let store = RunStore::new(tmp.path().join("runs"));
        let events = vec![
            make_event(0, "T0", EventKind::RunStart, "start", "", ""),
            make_event(1, "T0", EventKind::ThreadCreate, "thread.start", "race.py:5", "T1"),
            make_event(2, "T0", EventKind::Step, "prep", "race.py:8", ""),
            make_event(3, "T0", EventKind::MemRead, "read", "race.py:12", "shared_x"),
            make_event(4, "T1", EventKind::MemWrite, "write", "race.py:21", "shared_x"),
        ];
        let sched = Schedule::new(
            7,
            vec![
                ScheduleStep { thread_id: 0, kind: DecisionKind::Run, clock_advance_ns: None },
                ScheduleStep { thread_id: 0, kind: DecisionKind::Run, clock_advance_ns: None },
                ScheduleStep { thread_id: 0, kind: DecisionKind::Run, clock_advance_ns: None },
                ScheduleStep { thread_id: 1, kind: DecisionKind::Run, clock_advance_ns: None },
            ],
        );
        // No branch_points.json written -> falls back to replay/trace derivation.
        write_mock_run(&store, "fail_nobp", RunStatus::Fail, 4, &events, Some(&sched), Some(true));
        let adapter = ScheduleMockAdapter {
            bug_fixed: Arc::new(AtomicBool::new(false)),
            pivot_step: 3,
        };
        let proof = prove_schedule_causation(&store, &adapter, "fail_nobp", &ProveConfig::default()).unwrap();
        assert_eq!(proof.verdict, ProofVerdict::ProvenCausal);
        assert_eq!(proof.pivot.as_ref().unwrap().step, 3);

        // Non-replayable -> INCONCLUSIVE
        write_mock_run(&store, "fail_unmanaged", RunStatus::Fail, 4, &events, Some(&sched), Some(false));
        let inc = prove_schedule_causation(&store, &adapter, "fail_unmanaged", &ProveConfig::default()).unwrap();
        assert_eq!(inc.verdict, ProofVerdict::Inconclusive);
        assert_eq!(inc.cause_kind, "non_replayable");
    }

    #[test]
    fn prove_schedule_causation_returns_proven_deterministic_on_zero_switch_bug() {
        let tmp = tempdir().unwrap();
        let store = RunStore::new(tmp.path().join("runs"));
        let mut ev0 = make_event(0, "T0", EventKind::RunStart, "start", "", "");
        ev0.detail = "seed=7".to_string();
        let mut ev1 = make_event(1, "T0", EventKind::Step, "compute", "det.py:4", "");
        ev1.detail = "boom".to_string();
        let events = vec![ev0, ev1];
        let sched = Schedule::new(
            7,
            vec![ScheduleStep { thread_id: 0, kind: DecisionKind::Run, clock_advance_ns: None }],
        );
        write_mock_run(&store, "det_fail", RunStatus::Fail, 1, &events, Some(&sched), Some(true));

        struct DetFailAdapter {
            fixed: Arc<AtomicBool>,
        }
        impl WorkerAdapter for DetFailAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                run_dir: &Path,
                config_path: &Path,
            ) -> Result<WorkerCommand> {
                let fixed = if self.fixed.load(Ordering::Relaxed) { "1" } else { "0" };
                let script = format!(
                    r#"
import json, os, sys
with open(sys.argv[1]) as f:
    cfg = json.load(f)
run_dir = cfg["runDir"]
fixed = {fixed} == 1
events = [
    {{"step": 0, "t": 0, "tid": "T0", "kind": "RUN_START", "op": "start", "loc": "", "res": "", "detail": "seed=7"}},
    {{"step": 1, "t": 1000, "tid": "T0", "kind": "STEP", "op": "compute", "loc": "det.py:4", "res": "", "detail": "ok" if fixed else "boom"}}
]
with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
    for ev in events:
        out.write(json.dumps(ev, separators=(",", ":")) + "\n")
data = bytearray(b"RWND") + (1).to_bytes(2, "little") + (0).to_bytes(2, "little") + int(cfg["seed"]).to_bytes(8, "little") + bytes([0, 0])
with open(os.path.join(run_dir, "schedule.bin"), "wb") as f:
    f.write(data)
with open(os.path.join(run_dir, ".worker_result.json"), "w") as out:
    json.dump({{"status": "pass" if fixed else "fail", "exitCode": 0 if fixed else 1, "steps": 1, "virtualTimeNs": 1000,
               "failure": None if fixed else {{"kind": "assertion", "message": "always fails", "step": 1}}}}, out)
"#
                );
                Ok(WorkerCommand {
                    program: "python3".to_string(),
                    args: vec!["-c".to_string(), script, config_path.to_string_lossy().into_owned()],
                    env: Vec::new(),
                    cwd: Some(run_dir.to_path_buf()),
                })
            }
        }

        let fixed = Arc::new(AtomicBool::new(false));
        let adapter = DetFailAdapter { fixed: fixed.clone() };
        let proof = prove_schedule_causation(&store, &adapter, "det_fail", &ProveConfig::default()).unwrap();
        assert_eq!(proof.verdict, ProofVerdict::ProvenDeterministic);
        assert_eq!(proof.cause_kind, "deterministic_bug");
        assert_eq!(proof.minimal_diff_size, 0);
        assert!(proof.necessity_proven);
        assert!(proof.sufficiency_proven);
        assert!(proof.verification.fail_replayed_identical);

        fixed.store(true, Ordering::Relaxed);
        let verified = verify_proof(Some(&store), Some(&adapter), &proof, None).unwrap();
        assert_eq!(verified.verdict, ProofVerdict::Fixed);
    }

    #[test]
    fn prove_perturbation_causation_isolates_single_flag_and_verifies_fix() {
        let tmp = tempdir().unwrap();
        let store = RunStore::new(tmp.path().join("runs"));
        let events = vec![make_event(0, "T0", EventKind::RunStart, "start", "", "")];
        let fail_dir = write_mock_run(&store, "pert_fail", RunStatus::Fail, 1, &events, None, Some(true));
        let (mut rec, _) = store.read_run_record("pert_fail").unwrap();
        rec.perturbations.clock_chaos = true;
        rec.perturbations.gc_chaos = true;
        rec.perturbations.stale_reads = true;
        store.write_run_record(&fail_dir, &rec).unwrap();

        struct PertMockAdapter {
            fixed: Arc<AtomicBool>,
        }
        impl WorkerAdapter for PertMockAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                run_dir: &Path,
                config_path: &Path,
            ) -> Result<WorkerCommand> {
                let fixed = if self.fixed.load(Ordering::Relaxed) { "1" } else { "0" };
                let script = format!(
                    r#"
import json, os, sys
with open(sys.argv[1]) as f:
    cfg = json.load(f)
run_dir = cfg["runDir"]
failed = ({fixed} == 0) and bool(cfg.get("staleReads", False))
events = [
    {{"step": 0, "t": 0, "tid": "T0", "kind": "RUN_START", "op": "start", "loc": "", "res": "", "detail": "seed=7"}},
    {{"step": 1, "t": 1000, "tid": "T0", "kind": "STEP", "op": "read", "loc": "cache.py:9", "res": "", "detail": "stale" if failed else "fresh"}}
]
with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
    for ev in events:
        out.write(json.dumps(ev, separators=(",", ":")) + "\n")
data = bytearray(b"RWND") + (1).to_bytes(2, "little") + (0).to_bytes(2, "little") + int(cfg["seed"]).to_bytes(8, "little") + bytes([0, 0])
with open(os.path.join(run_dir, "schedule.bin"), "wb") as f:
    f.write(data)
with open(os.path.join(run_dir, ".worker_result.json"), "w") as out:
    json.dump({{"status": "fail" if failed else "pass", "exitCode": 1 if failed else 0, "steps": 1, "virtualTimeNs": 1000}}, out)
"#
                );
                Ok(WorkerCommand {
                    program: "python3".to_string(),
                    args: vec!["-c".to_string(), script, config_path.to_string_lossy().into_owned()],
                    env: Vec::new(),
                    cwd: Some(run_dir.to_path_buf()),
                })
            }
        }

        let fixed = Arc::new(AtomicBool::new(false));
        let adapter = PertMockAdapter { fixed: fixed.clone() };
        let proof = prove_auto(&store, &adapter, "pert_fail", &ProveConfig::default()).unwrap();

        assert_eq!(proof.verdict, ProofVerdict::ProvenPerturbationCausal);
        assert_eq!(proof.cause_kind, "single_perturbation");
        assert_eq!(proof.minimal_diff_size, 1);
        let factor = proof.factor.as_ref().unwrap();
        assert_eq!(factor.name, "staleReads");
        assert_eq!(factor.pass_value, "false");
        assert_eq!(factor.fail_value, "true");
        assert!(proof.necessity_proven && proof.sufficiency_proven);

        fixed.store(true, Ordering::Relaxed);
        let verified = verify_proof(Some(&store), Some(&adapter), &proof, None).unwrap();
        assert_eq!(verified.verdict, ProofVerdict::Fixed);
    }

    #[test]
    fn prove_env_causation_and_env_factor_causation_return_proven_input_causal() {
        let tmp = tempdir().unwrap();
        let store = RunStore::new(tmp.path().join("runs"));
        let events = vec![make_event(0, "T0", EventKind::RunStart, "start", "", "")];
        let fail_dir = write_mock_run(&store, "env_fail", RunStatus::Fail, 1, &events, None, Some(true));
        let (mut rec, _) = store.read_run_record("env_fail").unwrap();
        rec.locale = "tr_TR.UTF-8".to_string();
        rec.timezone = "Asia/Tokyo".to_string();
        store.write_run_record(&fail_dir, &rec).unwrap();

        struct EnvMockAdapter;
        impl WorkerAdapter for EnvMockAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                run_dir: &Path,
                config_path: &Path,
            ) -> Result<WorkerCommand> {
                let script = r#"
import json, os, sys
with open(sys.argv[1]) as f:
    cfg = json.load(f)
run_dir = cfg["runDir"]
loc = cfg.get("locale", "ROOT")
undec = os.environ.get("UNDECLARED_MODE", "")
failed = (loc == "tr_TR.UTF-8") or (undec == "bad")
events = [
    {"step": 0, "t": 0, "tid": "T0", "kind": "RUN_START", "op": "start", "loc": "", "res": "", "detail": "seed=7"},
    {"step": 1, "t": 1000, "tid": "T0", "kind": "STEP", "op": "upper", "loc": "fmt.py:3", "res": "", "detail": "fail" if failed else "ok"}
]
with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
    for ev in events:
        out.write(json.dumps(ev, separators=(",", ":")) + "\n")
data = bytearray(b"RWND") + (1).to_bytes(2, "little") + (0).to_bytes(2, "little") + int(cfg["seed"]).to_bytes(8, "little") + bytes([0, 0])
with open(os.path.join(run_dir, "schedule.bin"), "wb") as f:
    f.write(data)
with open(os.path.join(run_dir, ".worker_result.json"), "w") as out:
    json.dump({"status": "fail" if failed else "pass", "exitCode": 1 if failed else 0, "steps": 1, "virtualTimeNs": 1000}, out)
"#;
                Ok(WorkerCommand {
                    program: "python3".to_string(),
                    args: vec!["-c".to_string(), script.to_string(), config_path.to_string_lossy().into_owned()],
                    env: Vec::new(),
                    cwd: Some(run_dir.to_path_buf()),
                })
            }
        }

        let proof = prove_env_causation(&store, &EnvMockAdapter, "env_fail", &ProveConfig::default()).unwrap();
        assert_eq!(proof.verdict, ProofVerdict::ProvenInputCausal);
        assert_eq!(proof.cause_kind, "single_env_factor");
        let factor = proof.factor.as_ref().unwrap();
        assert_eq!(factor.name, "locale");
        assert_eq!(factor.pass_value, "ROOT");
        assert_eq!(factor.fail_value, "tr_TR.UTF-8");

        let base_req = build_request_from_record(&rec, &ProveConfig::default());
        let clean = clean_env_request(&base_req);
        let undec_proof = prove_env_factor_causation(
            &store,
            &EnvMockAdapter,
            &clean,
            "UNDECLARED_MODE",
            EnvFactorOverride {
                value_label: "good".to_string(),
                env_vars: vec![("UNDECLARED_MODE".to_string(), "good".to_string())],
                ..Default::default()
            },
            EnvFactorOverride {
                value_label: "bad".to_string(),
                env_vars: vec![("UNDECLARED_MODE".to_string(), "bad".to_string())],
                ..Default::default()
            },
            true,
            &ProveConfig::default(),
        )
        .unwrap();
        assert_eq!(undec_proof.verdict, ProofVerdict::ProvenInputCausal);
        assert_eq!(undec_proof.cause_kind, "single_undeclared_input");
        assert_eq!(undec_proof.factor.as_ref().unwrap().name, "UNDECLARED_MODE");
    }

    #[test]
    fn prove_build_causation_with_eval_and_verify_proof_fixed() {
        let s = |xs: &[&str]| xs.iter().map(|v| (*v).to_string()).collect::<Vec<_>>();
        let passing = s(&[":prep", ":gen", ":lint", ":use", ":pkg"]);
        let failing = s(&[":pkg", ":use", ":lint", ":gen", ":prep"]);
        let cfg = ProveBuildConfig {
            project_dir: "/tmp/proj".to_string(),
            tasks: s(&[":gen", ":use"]),
            ..Default::default()
        };

        let proof = prove_build_causation_with_eval(&passing, &failing, &cfg, |order| {
            let g = order.iter().position(|t| t == ":gen");
            let u = order.iter().position(|t| t == ":use");
            let ok = matches!((g, u), (Some(gi), Some(ui)) if gi < ui) || g.is_none() || u.is_none();
            Ok(TaskOrderEval {
                passed: ok,
                output_hashes: BTreeMap::new(),
                excerpt: if ok { String::new() } else { "missing gen output".to_string() },
            })
        })
        .unwrap();

        assert_eq!(proof.verdict, ProofVerdict::ProvenBuildCausal);
        assert_eq!(proof.cause_kind, "single_adjacent_task_swap");
        assert_eq!(proof.minimal_diff_size, 1);
        let ev = proof.build_evidence.as_ref().unwrap();
        assert_eq!(ev.swapped_pair, (":gen".to_string(), ":use".to_string()));
        assert_eq!(find_single_adjacent_swap(&ev.pass_order, &ev.fail_order), Some((0, ":gen".to_string(), ":use".to_string())));

        // Before fix -> PROVEN_BUILD_CAUSAL
        let mut before_eval = |order: &[String]| -> Result<TaskOrderEval> {
            let g = order.iter().position(|t| t == ":gen");
            let u = order.iter().position(|t| t == ":use");
            let ok = matches!((g, u), (Some(gi), Some(ui)) if gi < ui);
            Ok(TaskOrderEval {
                passed: ok,
                output_hashes: BTreeMap::new(),
                excerpt: String::new(),
            })
        };
        let before = verify_proof(None, None, &proof, Some(&mut before_eval)).unwrap();
        assert_eq!(before.verdict, ProofVerdict::ProvenBuildCausal);

        // After fix -> FIXED
        let mut after_eval = |_order: &[String]| -> Result<TaskOrderEval> {
            Ok(TaskOrderEval {
                passed: true,
                output_hashes: BTreeMap::new(),
                excerpt: String::new(),
            })
        };
        let after = verify_proof(None, None, &proof, Some(&mut after_eval)).unwrap();
        assert_eq!(after.verdict, ProofVerdict::Fixed);
    }

    #[cfg(unix)]
    #[test]
    fn prove_build_causation_runs_mock_gradlew_and_writes_proof() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let proj = dir.path();
        let gradlew = proj.join("gradlew");
        let build_dir = proj.join("build");
        fs::create_dir_all(&build_dir).unwrap();

        let script = r#"#!/usr/bin/env bash
set -euo pipefail
order=""
for arg in "$@"; do
  case "$arg" in
    -Prewind.taskOrder=*) order="${arg#-Prewind.taskOrder=}" ;;
  esac
done
if [[ "$order" == *":sub-b:use"*":sub-a:gen"* ]]; then
  echo "Task :sub-b:use missing output of :sub-a:gen" >&2
  exit 1
fi
exit 0
"#;
        fs::write(&gradlew, script).unwrap();
        let mut perms = fs::metadata(&gradlew).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&gradlew, perms).unwrap();

        let cfg = ProveBuildConfig {
            project_dir: proj.to_string_lossy().into_owned(),
            tasks: vec![":sub-a:gen".into(), ":sub-b:use".into()],
            passing_order: Some(vec![":prep".into(), ":sub-a:gen".into(), ":sub-b:use".into()]),
            failing_order: Some(vec![":sub-b:use".into(), ":sub-a:gen".into(), ":prep".into()]),
            ..Default::default()
        };

        let proof = prove_build_causation(&cfg).unwrap();
        assert_eq!(proof.verdict, ProofVerdict::ProvenBuildCausal);
        assert!(proj.join("build/reports/rewind/proof.json").is_file());
        let loaded = CausalProof::read_proof_file(&proj.join("build/reports/rewind/proof.json")).unwrap();
        assert_eq!(loaded, proof);
    }

    #[cfg(unix)]
    #[test]
    fn prove_build_config_legacy_json_compat_and_snapshot_forwarding() {
        use crate::snapshot::{SnapshotMode, SnapshotRunConfig};
        use std::os::unix::fs::PermissionsExt;

        // 1. Legacy JSON without `snapshot` deserializes cleanly.
        let legacy_json = r#"{"projectDir": "/tmp/proj", "tasks": ["build"]}"#;
        let parsed: ProveBuildConfig = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(parsed.snapshot, SnapshotRunConfig::default());

        // 2. Explicit `snapshot` JSON deserializes cleanly.
        let snap_json = r#"{
            "projectDir": "/tmp/proj",
            "tasks": ["build"],
            "snapshot": {"mode": "turbo", "thresholdSteps": 1}
        }"#;
        let snap_parsed: ProveBuildConfig = serde_json::from_str(snap_json).unwrap();
        assert_eq!(snap_parsed.snapshot.mode, SnapshotMode::Turbo);
        assert_eq!(snap_parsed.snapshot.threshold_steps, Some(1));

        // 3. `prove_build_causation_with_eval_and_snapshots` hits CoW prefix cache while proving swap.
        let dir = tempdir().unwrap();
        let proj = dir.path();
        let cfg = ProveBuildConfig {
            project_dir: proj.to_string_lossy().into_owned(),
            tasks: vec![":p1".into(), ":p2".into(), ":gen".into(), ":use".into(), ":post".into()],
            snapshot: SnapshotRunConfig {
                mode: SnapshotMode::Turbo,
                threshold_steps: Some(1),
                ..Default::default()
            },
            ..Default::default()
        };
        let passing: Vec<String> = vec![":p1", ":p2", ":gen", ":use", ":post"]
            .into_iter()
            .map(String::from)
            .collect();
        let failing: Vec<String> = vec![":p1", ":p2", ":post", ":use", ":gen"]
            .into_iter()
            .map(String::from)
            .collect();

        let (proof, stats_opt) = prove_build_causation_with_eval_and_snapshots(
            &passing,
            &failing,
            &cfg,
            |tasks_to_run, reset_clean| {
                let marker = proj.join("build/prefix.txt");
                if reset_clean {
                    let b = proj.join("build");
                    if b.exists() {
                        fs::remove_dir_all(&b).unwrap();
                    }
                    if tasks_to_run.iter().any(|t| t == ":p1") {
                        fs::create_dir_all(&b).unwrap();
                        fs::write(&marker, "warm").unwrap();
                    }
                }
                let u = tasks_to_run.iter().position(|t| t == ":use");
                let g = tasks_to_run.iter().position(|t| t == ":gen");
                let ok = match (g, u) {
                    (Some(gi), Some(ui)) => gi < ui,
                    _ => true,
                };
                Ok(TaskOrderEval {
                    passed: ok,
                    output_hashes: BTreeMap::new(),
                    excerpt: if ok {
                        String::new()
                    } else {
                        "gen after use".to_string()
                    },
                })
            },
        )
        .unwrap();
        assert_eq!(proof.verdict, ProofVerdict::ProvenBuildCausal);
        assert_eq!(
            proof.build_evidence.as_ref().unwrap().swapped_pair,
            (":gen".to_string(), ":use".to_string())
        );
        let stats = stats_opt.expect("expected snapshot stats");
        assert!(stats.prefix_hits > 0, "expected prefix_hits > 0, got {stats:?}");
        assert!(
            stats.suffix_only_runs > 0,
            "expected suffix_only_runs > 0, got {stats:?}"
        );

        // 4. End-to-end `prove_build_causation` forwards `snapshot` to `./gradlew`.
        let gw_dir = tempdir().unwrap();
        let gw_proj = gw_dir.path();
        let gw = gw_proj.join("gradlew");
        let script = r#"#!/usr/bin/env bash
set -euo pipefail
order=""
for arg in "$@"; do
  case "$arg" in
    -Prewind.taskOrder=*) order="${arg#-Prewind.taskOrder=}" ;;
  esac
done
case ",$order," in
  *",:p1,"*) mkdir -p build; printf "ok" > build/p.txt ;;
esac
if [[ "$order" == *":use"*":gen"* ]]; then
  echo "Task :use failed because :gen ran later" >&2
  exit 1
fi
exit 0
"#;
        fs::write(&gw, script).unwrap();
        let mut perms = fs::metadata(&gw).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&gw, perms).unwrap();

        let e2e_cfg = ProveBuildConfig {
            project_dir: gw_proj.to_string_lossy().into_owned(),
            tasks: vec![":p1".into(), ":p2".into(), ":gen".into(), ":use".into(), ":post".into()],
            passing_order: Some(passing),
            failing_order: Some(failing),
            snapshot: SnapshotRunConfig {
                mode: SnapshotMode::Turbo,
                threshold_steps: Some(1),
                ..Default::default()
            },
            ..Default::default()
        };
        let e2e_proof = prove_build_causation(&e2e_cfg).unwrap();
        assert_eq!(e2e_proof.verdict, ProofVerdict::ProvenBuildCausal);
        assert_eq!(
            e2e_proof.build_evidence.as_ref().unwrap().swapped_pair,
            (":gen".to_string(), ":use".to_string())
        );
        let e2e_stats = e2e_proof
            .snapshot_stats
            .expect("expected snapshot_stats on prove_build_causation proof");
        assert!(e2e_stats.prefix_hits > 0);
        let e2e_json = serde_json::to_value(&e2e_proof).unwrap();
        assert!(
            e2e_json.get("snapshotStats").is_some(),
            "expected snapshotStats in JSON: {e2e_json}"
        );
        assert!(proof.snapshot_stats.is_some());
    }

    #[test]
    fn prove_schedule_causation_binary_searches_long_branch_list_to_latest_pivot() {
        let tmp = tempdir().unwrap();
        let store = RunStore::new(tmp.path().join("runs"));
        let mut events = vec![
            make_event(0, "T0", EventKind::RunStart, "start", "", ""),
            make_event(1, "T0", EventKind::ThreadCreate, "thread.start", "long.py:1", "T1"),
        ];
        let mut sched_steps = vec![ScheduleStep { thread_id: 0, kind: DecisionKind::Run, clock_advance_ns: None }];
        let mut points = Vec::new();
        for step in 2..=13u64 {
            events.push(make_event(step, "T0", EventKind::Step, "work", "long.py:5", "res"));
            sched_steps.push(ScheduleStep { thread_id: 0, kind: DecisionKind::Run, clock_advance_ns: None });
            points.push(BranchPoint {
                step,
                chosen_tid: 0,
                alternatives: vec![1],
                loc: "long.py:5".to_string(),
                op: "work".to_string(),
            });
        }
        let sched = Schedule::new(7, sched_steps);
        let fail_dir = write_mock_run(&store, "long_fail", RunStatus::Fail, 13, &events, Some(&sched), Some(true));
        let bp_file = BranchPointsFile {
            schema_version: BRANCH_POINTS_SCHEMA_VERSION.to_string(),
            points,
        };
        fs::write(fail_dir.join("branch_points.json"), serde_json::to_string_pretty(&bp_file).unwrap()).unwrap();

        struct LongBinaryAdapter;
        impl WorkerAdapter for LongBinaryAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                run_dir: &Path,
                config_path: &Path,
            ) -> Result<WorkerCommand> {
                let script = r#"
import json, os, sys
with open(sys.argv[1]) as f:
    cfg = json.load(f)
run_dir = cfg["runDir"]
mode = cfg["mode"]
if mode == "replay":
    with open(cfg["parentEventsPath"], "r") as pf:
        lines = [json.loads(line) for line in pf if line.strip()]
    with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
        for ev in lines:
            out.write(json.dumps(ev, separators=(",", ":")) + "\n")
    is_pass = any(ev.get("detail") == "pass_branch" for ev in lines)
    res = {"status": "pass" if is_pass else "fail", "exitCode": 0 if is_pass else 1, "steps": 13, "virtualTimeNs": 13000}
else:
    fs_step = cfg.get("forcedStep")
    ft = cfg.get("forcedTid")
    # Branch points steps 2..=7 pass when forced to T1; steps 8..=13 fail even if forced to T1.
    passed = (fs_step is not None and fs_step <= 7 and ft == 1)
    events = [
        {"step": 0, "t": 0, "tid": "T0", "kind": "RUN_START", "op": "start", "loc": "", "res": "", "detail": ""},
        {"step": 1, "t": 1000, "tid": "T0", "kind": "THREAD_CREATE", "op": "thread.start", "loc": "long.py:1", "res": "T1", "detail": ""},
    ]
    for s in range(2, 14):
        if fs_step == s and ft == 1:
            events.append({"step": s, "t": s*1000, "tid": "T1", "kind": "STEP", "op": "work", "loc": "long.py:5", "res": "res", "detail": "pass_branch" if passed else "too_late"})
        else:
            events.append({"step": s, "t": s*1000, "tid": "T0", "kind": "STEP", "op": "work", "loc": "long.py:5", "res": "res", "detail": ""})
    with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
        for ev in events:
            out.write(json.dumps(ev, separators=(",", ":")) + "\n")
    data = bytearray(b"RWND") + (1).to_bytes(2, "little") + (0).to_bytes(2, "little") + int(cfg["seed"]).to_bytes(8, "little")
    for s in range(1, 14):
        tid = 1 if (fs_step == s and ft == 1) else 0
        data += bytes([tid, 0])
    with open(os.path.join(run_dir, "schedule.bin"), "wb") as f:
        f.write(data)
    res = {"status": "pass" if passed else "fail", "exitCode": 0 if passed else 1, "steps": 13, "virtualTimeNs": 13000}

with open(os.path.join(run_dir, ".worker_result.json"), "w") as out:
    json.dump(res, out)
"#;
                Ok(WorkerCommand {
                    program: "python3".to_string(),
                    args: vec!["-c".to_string(), script.to_string(), config_path.to_string_lossy().into_owned()],
                    env: Vec::new(),
                    cwd: Some(run_dir.to_path_buf()),
                })
            }
        }

        let proof = prove_schedule_causation(&store, &LongBinaryAdapter, "long_fail", &ProveConfig::default()).unwrap();
        assert_eq!(proof.verdict, ProofVerdict::ProvenCausal);
        assert_eq!(proof.pivot.as_ref().unwrap().step, 7);
        assert_eq!(proof.common_prefix_steps, 7);
    }

    #[test]
    fn prove_build_causation_with_eval_handles_all_fail_and_no_conflict() {
        let s = |xs: &[&str]| xs.iter().map(|v| (*v).to_string()).collect::<Vec<_>>();
        let cfg = ProveBuildConfig {
            project_dir: "/tmp/proj".to_string(),
            tasks: s(&[":a", ":b"]),
            ..Default::default()
        };

        let det = prove_build_causation_with_eval(&s(&[":a", ":b"]), &s(&[":b", ":a"]), &cfg, |_| {
            Ok(TaskOrderEval {
                passed: false,
                output_hashes: BTreeMap::new(),
                excerpt: "compile error".to_string(),
            })
        })
        .unwrap();
        assert_eq!(det.verdict, ProofVerdict::ProvenDeterministic);
        assert_eq!(det.cause_kind, "deterministic_build_failure");

        let inc = prove_build_causation_with_eval(&s(&[":a", ":b"]), &s(&[":b", ":a"]), &cfg, |_| {
            Ok(TaskOrderEval {
                passed: true,
                output_hashes: BTreeMap::new(),
                excerpt: String::new(),
            })
        })
        .unwrap();
        assert_eq!(inc.verdict, ProofVerdict::Inconclusive);
    }

    #[test]
    fn prove_schedule_causation_prioritizes_deciding_step_hint() {
        let tmp = tempdir().unwrap();
        let store = RunStore::new(tmp.path().join("runs"));
        let mut events = vec![
            make_event(0, "T0", EventKind::RunStart, "start", "", ""),
            make_event(1, "T0", EventKind::ThreadCreate, "thread.start", "long.py:1", "T1"),
        ];
        let mut sched_steps = vec![ScheduleStep {
            thread_id: 0,
            kind: DecisionKind::Run,
            clock_advance_ns: None,
        }];
        let mut points = Vec::new();
        for step in 2..=13u64 {
            events.push(make_event(step, "T0", EventKind::Step, "work", "long.py:5", "res"));
            sched_steps.push(ScheduleStep {
                thread_id: 0,
                kind: DecisionKind::Run,
                clock_advance_ns: None,
            });
            points.push(BranchPoint {
                step,
                chosen_tid: 0,
                alternatives: vec![1],
                loc: "long.py:5".to_string(),
                op: "work".to_string(),
            });
        }
        let sched = Schedule::new(7, sched_steps);
        let fail_dir = write_mock_run(
            &store,
            "long_fail_hint",
            RunStatus::Fail,
            13,
            &events,
            Some(&sched),
            Some(true),
        );
        let bp_file = BranchPointsFile {
            schema_version: BRANCH_POINTS_SCHEMA_VERSION.to_string(),
            points,
        };
        fs::write(
            fail_dir.join("branch_points.json"),
            serde_json::to_string_pretty(&bp_file).unwrap(),
        )
        .unwrap();

        struct HintLongBinaryAdapter;
        impl WorkerAdapter for HintLongBinaryAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                run_dir: &Path,
                config_path: &Path,
            ) -> Result<WorkerCommand> {
                let script = r#"
import json, os, sys
with open(sys.argv[1]) as f:
    cfg = json.load(f)
run_dir = cfg["runDir"]
mode = cfg["mode"]
if mode == "replay":
    with open(cfg["parentEventsPath"], "r") as pf:
        lines = [json.loads(line) for line in pf if line.strip()]
    with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
        for ev in lines:
            out.write(json.dumps(ev, separators=(",", ":")) + "\n")
    is_pass = any(ev.get("detail") == "pass_branch" for ev in lines)
    res = {"status": "pass" if is_pass else "fail", "exitCode": 0 if is_pass else 1, "steps": 13, "virtualTimeNs": 13000}
else:
    fs_step = cfg.get("forcedStep")
    ft = cfg.get("forcedTid")
    passed = (fs_step is not None and fs_step <= 7 and ft == 1)
    events = [
        {"step": 0, "t": 0, "tid": "T0", "kind": "RUN_START", "op": "start", "loc": "", "res": "", "detail": ""},
        {"step": 1, "t": 1000, "tid": "T0", "kind": "THREAD_CREATE", "op": "thread.start", "loc": "long.py:1", "res": "T1", "detail": ""},
    ]
    for s in range(2, 14):
        if fs_step == s and ft == 1:
            events.append({"step": s, "t": s*1000, "tid": "T1", "kind": "STEP", "op": "work", "loc": "long.py:5", "res": "res", "detail": "pass_branch" if passed else "too_late"})
        else:
            events.append({"step": s, "t": s*1000, "tid": "T0", "kind": "STEP", "op": "work", "loc": "long.py:5", "res": "res", "detail": ""})
    with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
        for ev in events:
            out.write(json.dumps(ev, separators=(",", ":")) + "\n")
    data = bytearray(b"RWND") + (1).to_bytes(2, "little") + (0).to_bytes(2, "little") + int(cfg["seed"]).to_bytes(8, "little")
    for s in range(1, 14):
        tid = 1 if (fs_step == s and ft == 1) else 0
        data += bytes([tid, 0])
    with open(os.path.join(run_dir, "schedule.bin"), "wb") as f:
        f.write(data)
    res = {"status": "pass" if passed else "fail", "exitCode": 0 if passed else 1, "steps": 13, "virtualTimeNs": 13000}

with open(os.path.join(run_dir, ".worker_result.json"), "w") as out:
    json.dump(res, out)
"#;
                Ok(WorkerCommand {
                    program: "python3".to_string(),
                    args: vec![
                        "-c".to_string(),
                        script.to_string(),
                        config_path.to_string_lossy().into_owned(),
                    ],
                    env: Vec::new(),
                    cwd: Some(run_dir.to_path_buf()),
                })
            }
        }

        // Compare probe count with deciding_step hint = Some(7): checks ds-1 (6) and ds (7),
        // picks latest witness (step 7), and stops immediately!
        let baseline_proof = prove_schedule_causation(
            &store,
            &HintLongBinaryAdapter,
            "long_fail_hint",
            &ProveConfig::default(),
        )
        .unwrap();
        let hinted_proof = prove_schedule_causation(
            &store,
            &HintLongBinaryAdapter,
            "long_fail_hint",
            &ProveConfig {
                deciding_step: Some(7),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(hinted_proof.verdict, ProofVerdict::ProvenCausal);
        assert_eq!(hinted_proof.pivot.as_ref().unwrap().step, 7);
        assert!(
            hinted_proof.probes_executed <= baseline_proof.probes_executed,
            "hinted probes ({}) should not exceed baseline ({})",
            hinted_proof.probes_executed,
            baseline_proof.probes_executed
        );
        // Step 6 hits (4 probes: pass, fail, replay pass, replay fail) + Step 7 hits (4 probes) = 8 probes total
        assert_eq!(hinted_proof.probes_executed, 8);
    }

    #[test]
    fn prove_perturbation_and_verify_preserve_nonzero_seed_42() {
        let tmp = tempdir().unwrap();
        let store = RunStore::new(tmp.path().join("runs"));
        let events = vec![
            make_event(0, "T0", EventKind::RunStart, "start", "", ""),
            make_event(1, "T0", EventKind::Step, "work", "app.py:10", "x"),
        ];
        let fail_dir = write_mock_run(
            &store,
            "pert_seed42",
            RunStatus::Fail,
            1,
            &events,
            None,
            Some(true),
        );
        let (mut rec, _) = store.read_run_record("pert_seed42").unwrap();
        rec.seed = 42;
        rec.perturbations.gc_chaos = true;
        store.write_run_record(&fail_dir, &rec).unwrap();

        struct SeedCheckedPertAdapter {
            fixed: Arc<AtomicBool>,
        }
        impl WorkerAdapter for SeedCheckedPertAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                run_dir: &Path,
                config_path: &Path,
            ) -> Result<WorkerCommand> {
                let fixed_flag = if self.fixed.load(Ordering::Acquire) {
                    "True"
                } else {
                    "False"
                };
                let script = format!(
                    r#"
import json, os, sys
FIXED = {fixed_flag}
with open(sys.argv[1]) as f:
    cfg = json.load(f)
run_dir = cfg["runDir"]
seed = int(cfg["seed"])
# Fail ONLY when seed == 42 AND gcChaos == True AND not FIXED.
# If seed is accidentally reset to 0, fail unconditionally to catch the bug!
if seed != 42:
    passed = False
else:
    passed = FIXED or (not cfg.get("gcChaos", False))
events = [
    {{"step": 0, "t": 0, "tid": "T0", "kind": "RUN_START", "op": "start", "loc": "", "res": "", "detail": ""}},
    {{"step": 1, "t": 1000, "tid": "T0", "kind": "STEP", "op": "work", "loc": "app.py:10", "res": "x", "detail": "pass" if passed else "fail"}},
]
with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
    for ev in events:
        out.write(json.dumps(ev, separators=(",", ":")) + "\n")
data = bytearray(b"RWND") + (1).to_bytes(2, "little") + (0).to_bytes(2, "little") + seed.to_bytes(8, "little") + bytes([0, 0])
with open(os.path.join(run_dir, "schedule.bin"), "wb") as f:
    f.write(data)
res = {{"status": "pass" if passed else "fail", "exitCode": 0 if passed else 1, "steps": 1, "virtualTimeNs": 1000}}
with open(os.path.join(run_dir, ".worker_result.json"), "w") as out:
    json.dump(res, out)
"#
                );
                Ok(WorkerCommand {
                    program: "python3".to_string(),
                    args: vec![
                        "-c".to_string(),
                        script,
                        config_path.to_string_lossy().into_owned(),
                    ],
                    env: Vec::new(),
                    cwd: Some(run_dir.to_path_buf()),
                })
            }
        }

        let fixed = Arc::new(AtomicBool::new(false));
        let adapter = SeedCheckedPertAdapter {
            fixed: fixed.clone(),
        };
        let proof = prove_perturbation_causation(
            &store,
            &adapter,
            "pert_seed42",
            &ProveConfig::default(),
        )
        .unwrap();
        assert_eq!(proof.verdict, ProofVerdict::ProvenPerturbationCausal);
        assert_eq!(proof.seed, Some(42));
        assert_eq!(proof.factor.as_ref().unwrap().name, "gcChaos");

        // Remove twin records from store so verify_proof exercises fallback_request_for_proof + proof.seed
        if let Some(pt) = &proof.pass_twin {
            let _ = store.delete_run(&pt.run_id);
        }
        if let Some(ft) = &proof.fail_twin {
            let _ = store.delete_run(&ft.run_id);
        }
        let _ = store.delete_run("pert_seed42");

        let still_causal = verify_proof(Some(&store), Some(&adapter), &proof, None).unwrap();
        assert_eq!(still_causal.verdict, ProofVerdict::ProvenPerturbationCausal);

        fixed.store(true, Ordering::Release);
        let now_fixed = verify_proof(Some(&store), Some(&adapter), &proof, None).unwrap();
        assert_eq!(now_fixed.verdict, ProofVerdict::Fixed);
    }

    #[test]
    fn enumerate_active_perturbations_prioritizes_detect_port_leaks_and_harness_error_short_circuits() {
        let tmp = tempdir().unwrap();
        let store = RunStore::new(tmp.path().join("runs"));
        let events = vec![make_event(0, "T0", EventKind::RunStart, "start", "", "")];
        let dir = write_mock_run(
            &store,
            "port_leak_run",
            RunStatus::Fail,
            0,
            &events,
            None,
            Some(true),
        );
        let (mut rec, _) = store.read_run_record("port_leak_run").unwrap();
        rec.perturbations.clock_chaos = true;
        rec.perturbations.gc_chaos = true;
        rec.perturbations.detect_port_leaks = true;
        rec.failure = Some(FailureInfo {
            kind: "port_leak".to_string(),
            message: "java.net.BindException: Address already in use (unclosed socket)".to_string(),
            step: None,
            thread: None,
            location: None,
            deadlock: None,
            divergence: None,
        });
        let active = enumerate_active_perturbations(&rec);
        assert_eq!(active.first(), Some(&ActivePerturbation::DetectPortLeaks));

        // HarnessError short-circuits to INCONCLUSIVE (cause_kind = "harness_error")
        rec.status = RunStatus::HarnessError;
        rec.failure = Some(FailureInfo {
            kind: "harness_spawn_failed".to_string(),
            message: "No module named 'rewindpy'".to_string(),
            step: None,
            thread: None,
            location: None,
            deadlock: None,
            divergence: None,
        });
        store.write_run_record(&dir, &rec).unwrap();

        struct NeverCalledAdapter;
        impl WorkerAdapter for NeverCalledAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                panic!("WorkerAdapter should not be invoked for HarnessError");
            }
        }

        for proof in [
            prove_auto(&store, &NeverCalledAdapter, "port_leak_run", &ProveConfig::default()).unwrap(),
            prove_schedule_causation(&store, &NeverCalledAdapter, "port_leak_run", &ProveConfig::default()).unwrap(),
            prove_perturbation_causation(&store, &NeverCalledAdapter, "port_leak_run", &ProveConfig::default()).unwrap(),
            prove_env_causation(&store, &NeverCalledAdapter, "port_leak_run", &ProveConfig::default()).unwrap(),
        ] {
            assert_eq!(proof.verdict, ProofVerdict::Inconclusive);
            assert_eq!(proof.cause_kind, "harness_error");
            assert_eq!(proof.probes_executed, 0);
        }
    }

    #[test]
    fn prove_entry_and_counterfactual_probes_respect_all_six_outcome_classes() {
        struct NeverCalledAdapter;
        impl WorkerAdapter for NeverCalledAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                panic!("WorkerAdapter should not be invoked for non-provable outcome");
            }
        }

        let tmp = tempdir().unwrap();
        let store = RunStore::new(tmp.path().join("runs"));
        let events = vec![
            make_event(0, "T0", EventKind::RunStart, "start", "", ""),
            make_event(1, "T0", EventKind::Step, "work", "app.py:1", ""),
        ];

        // 1) TargetPass -> bails (expects a failing run)
        write_mock_run(&store, "oc_pass", RunStatus::Pass, 1, &events, None, Some(true));
        assert!(prove_schedule_causation(&store, &NeverCalledAdapter, "oc_pass", &ProveConfig::default()).is_err());

        // 2) HarnessError -> "harness_error"
        write_mock_run(&store, "oc_harn", RunStatus::HarnessError, 0, &events, None, Some(true));
        let p_h = prove_auto(&store, &NeverCalledAdapter, "oc_harn", &ProveConfig::default()).unwrap();
        assert_eq!(p_h.verdict, ProofVerdict::Inconclusive);
        assert_eq!(p_h.cause_kind, "harness_error");
        assert_eq!(p_h.outcome_breakdown.harness_error, 1);

        // 3) EnvironmentFailure -> "environment_failure"
        let env_dir = write_mock_run(&store, "oc_env", RunStatus::Fail, 1, &events, None, Some(true));
        let (mut env_rec, _) = store.read_run_record("oc_env").unwrap();
        env_rec.failure = Some(FailureInfo {
            kind: "bind_collision".to_string(),
            message: "Address already in use".to_string(),
            step: Some(1),
            thread: Some("T0".to_string()),
            location: None,
            deadlock: None,
            divergence: None,
        });
        store.write_run_record(&env_dir, &env_rec).unwrap();
        let p_e = prove_schedule_causation(&store, &NeverCalledAdapter, "oc_env", &ProveConfig::default()).unwrap();
        assert_eq!(p_e.verdict, ProofVerdict::Inconclusive);
        assert_eq!(p_e.cause_kind, "environment_failure");
        assert_eq!(p_e.probes_executed, 0);
        assert_eq!(p_e.outcome_breakdown.environment_failure, 1);

        // 4) InstrumentationAbort (replayable=true, status=UnmanagedError) -> "instrumentation_abort"
        write_mock_run(&store, "oc_abort", RunStatus::UnmanagedError, 1, &events, None, Some(true));
        let p_a = prove_auto(&store, &NeverCalledAdapter, "oc_abort", &ProveConfig::default()).unwrap();
        assert_eq!(p_a.verdict, ProofVerdict::Inconclusive);
        assert_eq!(p_a.cause_kind, "instrumentation_abort");
        assert_eq!(p_a.probes_executed, 0);
        assert_eq!(p_a.outcome_breakdown.instrumentation_abort, 1);

        // 5) TargetNotReached -> "target_not_reached"
        let tnr_dir = write_mock_run(&store, "oc_tnr", RunStatus::Fail, 0, &events, None, Some(true));
        let (mut tnr_rec, _) = store.read_run_record("oc_tnr").unwrap();
        tnr_rec.target_reached = Some(false);
        store.write_run_record(&tnr_dir, &tnr_rec).unwrap();
        let p_tnr = prove_perturbation_causation(&store, &NeverCalledAdapter, "oc_tnr", &ProveConfig::default()).unwrap();
        assert_eq!(p_tnr.verdict, ProofVerdict::Inconclusive);
        assert_eq!(p_tnr.cause_kind, "target_not_reached");
        assert_eq!(p_tnr.outcome_breakdown.target_not_reached, 1);

        // 6) TargetFailure where counterfactual pass probe returns TargetNotReached (status=pass, targetReached=false):
        // must NOT accept TargetNotReached as a passing twin!
        let tf_events = vec![
            make_event(0, "T0", EventKind::RunStart, "start", "", ""),
            make_event(1, "T0", EventKind::ThreadCreate, "spawn", "app.py:2", "T1"),
            make_event(2, "T0", EventKind::MemRead, "read", "app.py:4", "x"),
            make_event(3, "T1", EventKind::MemWrite, "write", "app.py:8", "x"),
        ];
        let tf_sched = Schedule::new(
            7,
            vec![
                ScheduleStep { thread_id: 0, kind: DecisionKind::Run, clock_advance_ns: None },
                ScheduleStep { thread_id: 0, kind: DecisionKind::Run, clock_advance_ns: None },
                ScheduleStep { thread_id: 1, kind: DecisionKind::Run, clock_advance_ns: None },
            ],
        );
        let tf_dir = write_mock_run(&store, "oc_tf", RunStatus::Fail, 3, &tf_events, Some(&tf_sched), Some(true));
        let (mut tf_rec, _) = store.read_run_record("oc_tf").unwrap();
        tf_rec.failure = Some(FailureInfo {
            kind: "assertion".to_string(),
            message: "race".to_string(),
            step: Some(3),
            thread: Some("T1".to_string()),
            location: None,
            deadlock: None,
            divergence: None,
        });
        store.write_run_record(&tf_dir, &tf_rec).unwrap();

        struct TargetNotReachedPassProbeAdapter;
        impl WorkerAdapter for TargetNotReachedPassProbeAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                let script = r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
mode=$(sed -n 's/.*"mode": *"\([^"]*\)".*/\1/p' "$cfg")
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}
{"step":1,"t":1000,"tid":"T0","kind":"THREAD_CREATE","op":"spawn","loc":"app.py:2","res":"T1","detail":""}
{"step":2,"t":2000,"tid":"T0","kind":"MEM_READ","op":"read","loc":"app.py:4","res":"x","detail":""}
{"step":3,"t":3000,"tid":"T1","kind":"MEM_WRITE","op":"write","loc":"app.py:8","res":"x","detail":""}
EOF
if [ "$mode" = "fork" ]; then
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":0,"virtualTimeNs":0,"targetReached":false,"failure":null}
EOF
  exit 0
else
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"fail","exitCode":1,"steps":3,"virtualTimeNs":3000,"failure":{"kind":"assertion","message":"race","step":3,"thread":"T1","location":null,"deadlock":null,"divergence":null}}
EOF
  exit 1
fi
"#;
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script.to_string()],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        let p_tf = prove_schedule_causation(
            &store,
            &TargetNotReachedPassProbeAdapter,
            "oc_tf",
            &ProveConfig {
                max_probes: 8,
                record_branch_points: false,
                ..Default::default()
            },
        )
        .unwrap();
        assert_ne!(p_tf.verdict, ProofVerdict::ProvenCausal);
        assert!(p_tf.outcome_breakdown.target_failure >= 1);
        assert!(p_tf.outcome_breakdown.target_not_reached >= 1);
    }

    #[test]
    fn prove_perturbation_causation_isolates_fault_spec_and_verifies() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().to_path_buf());
        let rule =
            crate::fault_spec::parse_inline_fault_rule("http:api.example.com:/v1/orders:1=stream_reset")
                .unwrap();

        let mut fail_req = RunRequest {
            runtime: RuntimeKind::Jvm,
            target: "com.example.OrderClientTest#testRetry".to_string(),
            mode: RunMode::Check,
            strategy: StrategyKind::Pct,
            seed: 4,
            depth: 2,
            max_steps: 500,
            timeout_virtual_ns: 10_000_000_000,
            debug: false,
            inputs_hash: "sha256:faultspec".to_string(),
            runtime_version: "21".to_string(),
            unmanaged_block_ms: 2000,
            target_kind: "junit".to_string(),
            preempt_on: "line".to_string(),
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            granularity: "full".to_string(),
            virtual_cpus: DEFAULT_VIRTUAL_CPUS,
            timezone: DEFAULT_TIMEZONE.to_string(),
            locale: DEFAULT_LOCALE.to_string(),
            perturbations: PerturbationConfig {
                clock_chaos: true,
                fault_specs: vec![rule.clone()],
                ..PerturbationConfig::default()
            },
            pct_horizon: None,
            conflict_sites: Vec::new(),
            first_concurrent_step: None,
            last_concurrent_step: None,
            pass_fast: false,
            no_cache: true,
            wall_timeout_ms: DEFAULT_WALL_TIMEOUT_MS,
            forced_step: None,
            forced_tid: None,
            record_branch_points: false,
            port_isolation: false,
            port_range_base: None,
            port_range_size: None,
            netns: false,
            snapshot: crate::snapshot::SnapshotRunConfig::default(),
            no_warm_pool: false,
        };

        struct FaultSpecMockAdapter;
        impl WorkerAdapter for FaultSpecMockAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                let script = r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}
{"step":1,"t":1000,"tid":"T0","kind":"STEP","op":"line","loc":"OrderClientTest.java:15","res":"","detail":""}
EOF
printf 'RWND\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00' > "$run_dir/schedule.bin"
if grep -q '"stream_reset"' "$cfg"; then
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":1000,"failure":{"kind":"exception","message":"HTTP/2 stream_reset RST_STREAM on /v1/orders","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}
EOF
  exit 1
else
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":1000,"failure":null}
EOF
  exit 0
fi
"#;
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script.to_string()],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        let fail_rec = execute_single_run(&store, &FaultSpecMockAdapter, &fail_req).unwrap();
        assert_eq!(fail_rec.status, RunStatus::Fail);

        fail_req.seed = 4;
        let proof = prove_perturbation_causation(
            &store,
            &FaultSpecMockAdapter,
            &fail_rec.run_id,
            &ProveConfig::default(),
        )
        .unwrap();

        assert_eq!(proof.verdict, ProofVerdict::ProvenPerturbationCausal);
        let factor = proof.factor.as_ref().unwrap();
        assert_eq!(factor.name, "faultSpecs");
        assert_eq!(factor.pass_value, "none");
        assert_eq!(factor.fail_value, rule.to_inline_string());

        let verified = verify_proof(Some(&store), Some(&FaultSpecMockAdapter), &proof, None).unwrap();
        assert_eq!(verified.verdict, ProofVerdict::ProvenPerturbationCausal);
    }

    #[test]
    fn prove_perturbation_causation_isolates_queue_delay_and_verifies() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().to_path_buf());

        let fail_req = RunRequest {
            runtime: RuntimeKind::Jvm,
            target: "com.example.ExecutorTest#testOrdering".to_string(),
            mode: RunMode::Check,
            strategy: StrategyKind::Pct,
            seed: 9,
            depth: 2,
            max_steps: 500,
            timeout_virtual_ns: 10_000_000_000,
            debug: false,
            inputs_hash: "sha256:qdelay".to_string(),
            runtime_version: "21".to_string(),
            unmanaged_block_ms: 2000,
            target_kind: "junit".to_string(),
            preempt_on: "line".to_string(),
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            granularity: "full".to_string(),
            virtual_cpus: DEFAULT_VIRTUAL_CPUS,
            timezone: DEFAULT_TIMEZONE.to_string(),
            locale: DEFAULT_LOCALE.to_string(),
            perturbations: PerturbationConfig {
                clock_chaos: true,
                queue_delay_max_ms: Some(250),
                ..PerturbationConfig::default()
            },
            pct_horizon: None,
            conflict_sites: Vec::new(),
            first_concurrent_step: None,
            last_concurrent_step: None,
            pass_fast: false,
            no_cache: true,
            wall_timeout_ms: DEFAULT_WALL_TIMEOUT_MS,
            forced_step: None,
            forced_tid: None,
            record_branch_points: false,
            port_isolation: false,
            port_range_base: None,
            port_range_size: None,
            netns: false,
            snapshot: crate::snapshot::SnapshotRunConfig::default(),
            no_warm_pool: false,
        };

        struct QueueDelayMockAdapter;
        impl WorkerAdapter for QueueDelayMockAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                let script = r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}
{"step":1,"t":1000,"tid":"T0","kind":"STEP","op":"line","loc":"ExecutorTest.java:22","res":"","detail":""}
EOF
printf 'RWND\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00' > "$run_dir/schedule.bin"
delay="${REWIND_QUEUE_DELAY_MAX_MS:-0}"
if [ "$delay" -ge 200 ]; then
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":1000,"failure":{"kind":"assertion","message":"timed out waiting for async task (queueDelay=$delay)","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}
EOF
  exit 1
else
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":1000,"failure":null}
EOF
  exit 0
fi
"#;
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script.to_string()],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        let fail_rec = execute_single_run(&store, &QueueDelayMockAdapter, &fail_req).unwrap();
        assert_eq!(fail_rec.status, RunStatus::Fail);

        let proof = prove_perturbation_causation(
            &store,
            &QueueDelayMockAdapter,
            &fail_rec.run_id,
            &ProveConfig::default(),
        )
        .unwrap();

        assert_eq!(proof.verdict, ProofVerdict::ProvenPerturbationCausal);
        let factor = proof.factor.as_ref().unwrap();
        assert_eq!(factor.name, "queueDelayMaxMs");
        assert_eq!(factor.pass_value, "none");
        assert_eq!(factor.fail_value, "250");

        let verified = verify_proof(Some(&store), Some(&QueueDelayMockAdapter), &proof, None).unwrap();
        assert_eq!(verified.verdict, ProofVerdict::ProvenPerturbationCausal);
    }

    #[test]
    fn prove_config_forwards_snapshot_in_build_request_from_record() {
        let tmp = tempdir().unwrap();
        let store = RunStore::new(tmp.path().join("runs"));
        let events = vec![
            make_event(0, "T0", EventKind::RunStart, "start", "", ""),
            make_event(1, "T0", EventKind::Step, "work", "app.py:1", ""),
        ];
        write_mock_run(&store, "prov_snap", RunStatus::Fail, 1, &events, None, Some(true));
        let (rec, _) = store.read_run_record("prov_snap").unwrap();

        let default_req = build_request_from_record(&rec, &ProveConfig::default());
        assert_eq!(default_req.snapshot.mode, crate::snapshot::SnapshotMode::None);

        let turbo_cfg = ProveConfig {
            snapshot: crate::snapshot::SnapshotRunConfig {
                mode: crate::snapshot::SnapshotMode::Turbo,
                threshold_steps: Some(25),
                ..Default::default()
            },
            ..Default::default()
        };
        let turbo_req = build_request_from_record(&rec, &turbo_cfg);
        assert_eq!(turbo_req.snapshot.mode, crate::snapshot::SnapshotMode::Turbo);
        assert_eq!(turbo_req.snapshot.threshold_steps, Some(25));
    }

    #[test]
    fn prove_auto_tries_perturbation_first_for_port_leak_static_mutation_and_state_leak() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct DetPertAdapter {
            fork_calls: AtomicUsize,
            total_calls: AtomicUsize,
        }
        impl WorkerAdapter for DetPertAdapter {
            fn build_command(
                &self,
                req: &RunRequest,
                run_dir: &Path,
                config_path: &Path,
            ) -> Result<WorkerCommand> {
                self.total_calls.fetch_add(1, Ordering::Relaxed);
                if matches!(req.mode, RunMode::Fork { .. }) {
                    self.fork_calls.fetch_add(1, Ordering::Relaxed);
                }
                let script = r#"
import json, os, sys
with open(sys.argv[1]) as f:
    cfg = json.load(f)
run_dir = cfg["runDir"]
kind = None
if cfg.get("detectPortLeaks", False):
    kind = "port_leak"
elif cfg.get("checkStaticMutation", False):
    kind = "static_mutation"
elif cfg.get("checkStateLeak", False):
    kind = "state_leak"
failed = kind is not None
events = [
    {"step": 0, "t": 0, "tid": "T0", "kind": "RUN_START", "op": "start", "loc": "", "res": "", "detail": ""},
    {"step": 1, "t": 100, "tid": "T0", "kind": "STEP", "op": "work", "loc": "Test.java:10", "res": kind or "ok", "detail": ""},
]
with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
    for ev in events:
        out.write(json.dumps(ev, separators=(",", ":")) + "\n")
data = bytearray(b"RWND") + (1).to_bytes(2, "little") + (0).to_bytes(2, "little") + int(cfg["seed"]).to_bytes(8, "little") + bytes([0, 0])
with open(os.path.join(run_dir, "schedule.bin"), "wb") as f:
    f.write(data)
res = {
    "status": "fail" if failed else "pass",
    "exitCode": 1 if failed else 0,
    "steps": 1,
    "virtualTimeNs": 100,
    "failure": {"kind": kind, "message": f"{kind} detected", "step": 1, "thread": "T0", "location": None, "deadlock": None, "divergence": None} if failed else None,
}
with open(os.path.join(run_dir, ".worker_result.json"), "w") as out:
    json.dump(res, out)
"#;
                Ok(WorkerCommand {
                    program: "python3".to_string(),
                    args: vec![
                        "-c".to_string(),
                        script.to_string(),
                        config_path.to_string_lossy().into_owned(),
                    ],
                    env: Vec::new(),
                    cwd: Some(run_dir.to_path_buf()),
                })
            }
        }

        let cases = [
            ("port_leak", "detectPortLeaks"),
            ("static_mutation", "checkStaticMutation"),
            ("state_leak", "checkStateLeak"),
        ];

        for (kind, expected_factor) in cases {
            let tmp = tempdir().unwrap();
            let store = RunStore::new(tmp.path().join("runs"));
            let events = vec![
                make_event(0, "T0", EventKind::RunStart, "start", "", ""),
                make_event(1, "T0", EventKind::ThreadCreate, "spawn", "Test.java:1", "T1"),
                make_event(2, "T0", EventKind::Step, "work", "Test.java:10", kind),
            ];
            let sched = Schedule::new(
                7,
                vec![
                    ScheduleStep { thread_id: 0, kind: DecisionKind::Run, clock_advance_ns: None },
                    ScheduleStep { thread_id: 0, kind: DecisionKind::Run, clock_advance_ns: None },
                ],
            );
            let run_id = format!("run_{kind}");
            let dir = write_mock_run(&store, &run_id, RunStatus::Fail, 2, &events, Some(&sched), Some(true));
            let (mut rec, _) = store.read_run_record(&run_id).unwrap();
            rec.perturbations.clock_chaos = true;
            rec.perturbations.gc_chaos = true;
            match kind {
                "port_leak" => rec.perturbations.detect_port_leaks = true,
                "static_mutation" => rec.perturbations.check_static_mutation = true,
                "state_leak" => rec.perturbations.check_state_leak = true,
                _ => unreachable!(),
            }
            rec.failure = Some(FailureInfo {
                kind: kind.to_string(),
                message: format!("{kind} detected"),
                step: Some(2),
                thread: Some("T0".to_string()),
                location: None,
                deadlock: None,
                divergence: None,
            });
            store.write_run_record(&dir, &rec).unwrap();

            let adapter = DetPertAdapter {
                fork_calls: AtomicUsize::new(0),
                total_calls: AtomicUsize::new(0),
            };
            let proof = prove_auto(&store, &adapter, &run_id, &ProveConfig::default()).unwrap();
            assert_eq!(proof.verdict, ProofVerdict::ProvenPerturbationCausal);
            assert_eq!(proof.factor.as_ref().unwrap().name, expected_factor);
            assert_eq!(adapter.fork_calls.load(Ordering::Relaxed), 0);
            assert!(
                adapter.total_calls.load(Ordering::Relaxed) <= 5,
                "expected <= 5 perturbation probes, got {}",
                adapter.total_calls.load(Ordering::Relaxed)
            );
        }
    }

    #[test]
    fn prove_schedule_uses_warm_worker_pool_and_cleans_transient_probe_dirs() {
        let _keep_lock = crate::runner::KEEP_PROBES_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let warm_pid_log = tmp.path().join("warm_pids.log");
        let cold_pid_log = tmp.path().join("cold_pids.log");
        let warm_log_str = warm_pid_log.to_string_lossy().replace('\\', "\\\\");
        let cold_log_str = cold_pid_log.to_string_lossy().replace('\\', "\\\\");

        struct WarmScheduleMockAdapter {
            warm_log_str: String,
            cold_log_str: String,
        }

        impl WorkerAdapter for WarmScheduleMockAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                run_dir: &Path,
                config_path: &Path,
            ) -> Result<WorkerCommand> {
                let script = format!(
                    r#"
import json, os, sys
with open("{cold_log}", "a") as pf:
    pf.write(f"{{os.getpid()}}\n")
with open(sys.argv[1]) as f:
    cfg = json.load(f)
run_dir = cfg["runDir"]
mode = cfg["mode"]
if mode == "replay":
    with open(cfg["parentEventsPath"]) as pf:
        lines = [json.loads(l) for l in pf if l.strip()]
    with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
        for ev in lines:
            out.write(json.dumps(ev, separators=(",", ":")) + "\n")
    with open(cfg["parentSchedulePath"], "rb") as sf:
        sched = sf.read()
    with open(os.path.join(run_dir, "schedule.bin"), "wb") as sf:
        sf.write(sched)
    is_pass = len(lines) >= 4 and lines[3]["tid"] == "T1"
    res = {{"status": "pass" if is_pass else "fail", "exitCode": 0 if is_pass else 1, "steps": 4, "virtualTimeNs": 4000}}
else:
    fs_step = cfg.get("forcedStep")
    ft = cfg.get("forcedTid")
    is_pass = (fs_step == 3 and ft == 1)
    events = [
        {{"step": 0, "t": 0, "tid": "T0", "kind": "RUN_START", "op": "start", "loc": "", "res": "", "detail": ""}},
        {{"step": 1, "t": 1000, "tid": "T0", "kind": "THREAD_CREATE", "op": "thread.start", "loc": "race.py:5", "res": "T1", "detail": ""}},
        {{"step": 2, "t": 2000, "tid": "T0", "kind": "STEP", "op": "prep", "loc": "race.py:8", "res": "", "detail": ""}},
        {{"step": 3, "t": 3000, "tid": "T1" if is_pass else "T0", "kind": "MEM_WRITE" if is_pass else "MEM_READ", "op": "write" if is_pass else "read", "loc": "race.py:12", "res": "shared_x", "detail": ""}},
        {{"step": 4, "t": 4000, "tid": "T0" if is_pass else "T1", "kind": "MEM_READ" if is_pass else "MEM_WRITE", "op": "read" if is_pass else "write", "loc": "race.py:21", "res": "shared_x", "detail": ""}},
    ]
    with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
        for ev in events:
            out.write(json.dumps(ev, separators=(",", ":")) + "\n")
    data = bytearray(b"RWND") + (1).to_bytes(2, "little") + (0).to_bytes(2, "little") + int(cfg["seed"]).to_bytes(8, "little")
    tids = [0, 0, 1, 0] if is_pass else [0, 0, 0, 1]
    for tid in tids:
        data += bytes([tid, 0])
    with open(os.path.join(run_dir, "schedule.bin"), "wb") as f:
        f.write(data)
    res = {{"status": "pass" if is_pass else "fail", "exitCode": 0 if is_pass else 1, "steps": 4, "virtualTimeNs": 4000}}
with open(os.path.join(run_dir, ".worker_result.json"), "w") as out:
    json.dump(res, out)
"#,
                    cold_log = self.cold_log_str
                );
                Ok(WorkerCommand {
                    program: "python3".to_string(),
                    args: vec!["-c".to_string(), script, config_path.to_string_lossy().into_owned()],
                    env: Vec::new(),
                    cwd: Some(run_dir.to_path_buf()),
                })
            }

            fn build_server_command(&self, _req: &RunRequest) -> Result<Option<WorkerCommand>> {
                let server_script = format!(
                    r#"
import sys, json, os, hashlib, pathlib
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    op = msg.get("op")
    if op == "ping":
        print(json.dumps({{"op": "pong"}}), flush=True)
    elif op == "run":
        with open("{warm_log}", "a") as pf:
            pf.write(f"{{os.getpid()}}\n")
        cfg = msg["config"]
        run_dir = pathlib.Path(cfg["runDir"])
        fs_step = cfg.get("forcedStep")
        ft = cfg.get("forcedTid")
        is_pass = (fs_step == 3 and ft == 1)
        events = [
            {{"step": 0, "t": 0, "tid": "T0", "kind": "RUN_START", "op": "start", "loc": "", "res": "", "detail": ""}},
            {{"step": 1, "t": 1000, "tid": "T0", "kind": "THREAD_CREATE", "op": "thread.start", "loc": "race.py:5", "res": "T1", "detail": ""}},
            {{"step": 2, "t": 2000, "tid": "T0", "kind": "STEP", "op": "prep", "loc": "race.py:8", "res": "", "detail": ""}},
            {{"step": 3, "t": 3000, "tid": "T1" if is_pass else "T0", "kind": "MEM_WRITE" if is_pass else "MEM_READ", "op": "write" if is_pass else "read", "loc": "race.py:12", "res": "shared_x", "detail": ""}},
            {{"step": 4, "t": 4000, "tid": "T0" if is_pass else "T1", "kind": "MEM_READ" if is_pass else "MEM_WRITE", "op": "read" if is_pass else "write", "loc": "race.py:21", "res": "shared_x", "detail": ""}},
        ]
        ev_text = "".join(json.dumps(ev, separators=(",", ":")) + "\n" for ev in events)
        (run_dir / "events.jsonl").write_text(ev_text, encoding="utf-8")
        h = "sha256:" + hashlib.sha256(ev_text.encode("utf-8")).hexdigest()
        data = bytearray(b"RWND") + (1).to_bytes(2, "little") + (0).to_bytes(2, "little") + int(cfg["seed"]).to_bytes(8, "little")
        for tid in ([0, 0, 1, 0] if is_pass else [0, 0, 0, 1]):
            data += bytes([tid, 0])
        (run_dir / "schedule.bin").write_bytes(bytes(data))
        res = {{
            "status": "pass" if is_pass else "fail",
            "exitCode": 0 if is_pass else 1,
            "steps": 4,
            "virtualTimeNs": 4000,
            "eventCount": len(events),
            "eventHash": h,
            "failure": None,
        }}
        print(json.dumps({{"op": "result", "result": res}}), flush=True)
    elif op == "shutdown":
        break
"#,
                    warm_log = self.warm_log_str
                );
                Ok(Some(WorkerCommand {
                    program: "python3".to_string(),
                    args: vec!["-u".to_string(), "-c".to_string(), server_script],
                    env: Vec::new(),
                    cwd: None,
                }))
            }
        }

        let seed_fixture = |store: &RunStore, run_id: &str| {
            let events = vec![
                make_event(0, "T0", EventKind::RunStart, "start", "", ""),
                make_event(1, "T0", EventKind::ThreadCreate, "thread.start", "race.py:5", "T1"),
                make_event(2, "T0", EventKind::Step, "prep", "race.py:8", ""),
                make_event(3, "T0", EventKind::MemRead, "read", "race.py:12", "shared_x"),
                make_event(4, "T1", EventKind::MemWrite, "write", "race.py:21", "shared_x"),
            ];
            let sched = Schedule::new(
                7,
                vec![
                    ScheduleStep { thread_id: 0, kind: DecisionKind::Run, clock_advance_ns: None },
                    ScheduleStep { thread_id: 0, kind: DecisionKind::Run, clock_advance_ns: None },
                    ScheduleStep { thread_id: 0, kind: DecisionKind::Run, clock_advance_ns: None },
                    ScheduleStep { thread_id: 1, kind: DecisionKind::Run, clock_advance_ns: None },
                ],
            );
            let fail_dir = write_mock_run(store, run_id, RunStatus::Fail, 4, &events, Some(&sched), Some(true));
            // Branch point at step 4 fails so at least one transient cand_pass fails and must be cleaned,
            // followed by step 3 passing.
            let bp_file = BranchPointsFile {
                schema_version: BRANCH_POINTS_SCHEMA_VERSION.to_string(),
                points: vec![
                    BranchPoint { step: 3, chosen_tid: 0, alternatives: vec![1], loc: "race.py:12".into(), op: "read".into() },
                    BranchPoint { step: 4, chosen_tid: 1, alternatives: vec![0], loc: "race.py:21".into(), op: "write".into() },
                ],
            };
            fs::write(fail_dir.join("branch_points.json"), serde_json::to_string_pretty(&bp_file).unwrap()).unwrap();
        };

        let store_clean = RunStore::new(tmp.path().join("runs_clean"));
        seed_fixture(&store_clean, "orig_clean");
        let adapter = WarmScheduleMockAdapter {
            warm_log_str,
            cold_log_str,
        };
        let proof = prove_schedule_causation(
            &store_clean,
            &adapter,
            "orig_clean",
            &ProveConfig {
                jobs: Some(1),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(proof.verdict, ProofVerdict::ProvenCausal);
        assert_eq!(proof.pivot.as_ref().unwrap().step, 3);

        // Single warm worker PID reused across all candidate probes (step 4 cand_pass, step 3 cand_pass, step 3 cand_fail).
        let warm_pids: Vec<String> = fs::read_to_string(&warm_pid_log)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert!(warm_pids.len() >= 3, "expected >= 3 warm probes, got {warm_pids:?}");
        let unique_warm: BTreeSet<&str> = warm_pids.iter().map(String::as_str).collect();
        assert_eq!(unique_warm.len(), 1, "expected single warm worker PID reused, got {warm_pids:?}");

        // replay_run_and_verify executed via fresh cold worker processes (distinct from warm PID).
        let cold_pids: Vec<String> = fs::read_to_string(&cold_pid_log)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(cold_pids.len(), 2, "expected 2 cold replay verifications, got {cold_pids:?}");
        for cp in &cold_pids {
            assert!(!unique_warm.contains(cp.as_str()), "cold replay should not use warm worker PID");
        }

        // Only original_run_id + pass_twin + fail_twin remain in store_clean; all transient probe dirs were deleted.
        let mut expected_kept: BTreeSet<String> = BTreeSet::new();
        expected_kept.insert("orig_clean".to_string());
        expected_kept.insert(proof.pass_twin.as_ref().unwrap().run_id.clone());
        expected_kept.insert(proof.fail_twin.as_ref().unwrap().run_id.clone());
        let actual_dirs: BTreeSet<String> = fs::read_dir(store_clean.root())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().is_dir())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(actual_dirs, expected_kept);

        // With debug=true, transient probe directories (failed step 4 + replay runs) are retained.
        let store_debug = RunStore::new(tmp.path().join("runs_debug"));
        seed_fixture(&store_debug, "orig_debug");
        let debug_proof = prove_schedule_causation(
            &store_debug,
            &adapter,
            "orig_debug",
            &ProveConfig {
                jobs: Some(1),
                debug: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(debug_proof.verdict, ProofVerdict::ProvenCausal);
        let debug_dirs: BTreeSet<String> = fs::read_dir(store_debug.root())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().is_dir())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            debug_dirs.len() > 3,
            "debug=true should retain transient probe dirs beyond the 3 twins/original, got {debug_dirs:?}"
        );
    }

    #[test]
    fn prove_schedule_parallel_jobs_matches_sequential_deterministically() {
        let _keep_lock = crate::runner::KEEP_PROBES_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempdir().unwrap();
        let events = vec![
            make_event(0, "T0", EventKind::RunStart, "start", "", ""),
            make_event(1, "T0", EventKind::ThreadCreate, "thread.start", "multi.py:1", "T1"),
            make_event(2, "T0", EventKind::Step, "s2", "multi.py:2", "r"),
            make_event(3, "T0", EventKind::Step, "s3", "multi.py:3", "r"),
            make_event(4, "T0", EventKind::MemRead, "read", "multi.py:4", "shared_k"),
            make_event(5, "T0", EventKind::MemRead, "read", "multi.py:5", "shared_k"),
            make_event(6, "T0", EventKind::Step, "s6", "multi.py:6", "r"),
            make_event(7, "T1", EventKind::MemWrite, "write", "multi.py:7", "shared_k"),
        ];
        let sched = Schedule::new(
            7,
            vec![
                ScheduleStep { thread_id: 0, kind: DecisionKind::Run, clock_advance_ns: None },
                ScheduleStep { thread_id: 0, kind: DecisionKind::Run, clock_advance_ns: None },
                ScheduleStep { thread_id: 0, kind: DecisionKind::Run, clock_advance_ns: None },
                ScheduleStep { thread_id: 0, kind: DecisionKind::Run, clock_advance_ns: None },
                ScheduleStep { thread_id: 0, kind: DecisionKind::Run, clock_advance_ns: None },
                ScheduleStep { thread_id: 0, kind: DecisionKind::Run, clock_advance_ns: None },
                ScheduleStep { thread_id: 1, kind: DecisionKind::Run, clock_advance_ns: None },
            ],
        );

        let seed_store = |name: &str| {
            let store = RunStore::new(tmp.path().join(name));
            let fail_dir = write_mock_run(&store, "multi_fail", RunStatus::Fail, 7, &events, Some(&sched), Some(true));
            let points: Vec<BranchPoint> = (2..=7u64)
                .map(|step| BranchPoint {
                    step,
                    chosen_tid: if step == 7 { 1 } else { 0 },
                    alternatives: vec![if step == 7 { 0 } else { 1 }],
                    loc: format!("multi.py:{step}"),
                    op: if step == 4 || step == 5 { "read".into() } else { format!("s{step}") },
                })
                .collect();
            let bp_file = BranchPointsFile {
                schema_version: BRANCH_POINTS_SCHEMA_VERSION.to_string(),
                points,
            };
            fs::write(fail_dir.join("branch_points.json"), serde_json::to_string_pretty(&bp_file).unwrap()).unwrap();
            store
        };

        struct MultiPassAdapter;
        impl WorkerAdapter for MultiPassAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                config_path: &Path,
            ) -> Result<WorkerCommand> {
                let script = r#"
import json, os, sys
with open(sys.argv[1]) as f:
    cfg = json.load(f)
run_dir = cfg["runDir"]
mode = cfg["mode"]
if mode == "replay":
    with open(cfg["parentEventsPath"]) as pf:
        lines = [json.loads(l) for l in pf if l.strip()]
    with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
        for ev in lines:
            out.write(json.dumps(ev, separators=(",", ":")) + "\n")
    with open(cfg["parentSchedulePath"], "rb") as sf:
        sched = sf.read()
    with open(os.path.join(run_dir, "schedule.bin"), "wb") as sf:
        sf.write(sched)
    is_pass = any(ev.get("detail") == "pass_flip" for ev in lines)
    res = {"status": "pass" if is_pass else "fail", "exitCode": 0 if is_pass else 1, "steps": 7, "virtualTimeNs": 7000}
else:
    fs_step = cfg.get("forcedStep")
    ft = cfg.get("forcedTid")
    # Multiple candidates pass: steps 2, 3, 4, 5 all pass when forced to T1; steps 6, 7 fail.
    # Latest passing counterfactual pivot MUST be step 5!
    is_pass = (fs_step is not None and fs_step <= 5 and ft == 1)
    events = [
        {"step": 0, "t": 0, "tid": "T0", "kind": "RUN_START", "op": "start", "loc": "", "res": "", "detail": ""},
        {"step": 1, "t": 1000, "tid": "T0", "kind": "THREAD_CREATE", "op": "thread.start", "loc": "multi.py:1", "res": "T1", "detail": ""},
    ]
    for s in range(2, 8):
        if fs_step == s and ft == 1:
            events.append({"step": s, "t": s*1000, "tid": "T1", "kind": "MEM_WRITE", "op": "write", "loc": f"multi.py:{s}", "res": "shared_k", "detail": "pass_flip" if is_pass else "late"})
        else:
            tid = "T1" if s == 7 else "T0"
            kind = "MEM_WRITE" if s == 7 else ("MEM_READ" if s in (4, 5) else "STEP")
            op = "write" if s == 7 else ("read" if s in (4, 5) else f"s{s}")
            res_name = "shared_k" if s in (4, 5, 7) else "r"
            events.append({"step": s, "t": s*1000, "tid": tid, "kind": kind, "op": op, "loc": f"multi.py:{s}", "res": res_name, "detail": ""})
    with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
        for ev in events:
            out.write(json.dumps(ev, separators=(",", ":")) + "\n")
    data = bytearray(b"RWND") + (1).to_bytes(2, "little") + (0).to_bytes(2, "little") + int(cfg["seed"]).to_bytes(8, "little")
    for s in range(1, 8):
        tid = 1 if (fs_step == s and ft == 1) or (s == 7 and fs_step != 7) else 0
        data += bytes([tid, 0])
    with open(os.path.join(run_dir, "schedule.bin"), "wb") as f:
        f.write(data)
    res = {"status": "pass" if is_pass else "fail", "exitCode": 0 if is_pass else 1, "steps": 7, "virtualTimeNs": 7000}
with open(os.path.join(run_dir, ".worker_result.json"), "w") as out:
    json.dump(res, out)
"#;
                Ok(WorkerCommand {
                    program: "python3".to_string(),
                    args: vec!["-c".to_string(), script.to_string(), config_path.to_string_lossy().into_owned()],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        let seq_store = seed_store("seq_runs");
        let par_store = seed_store("par_runs");
        let seq_proof = prove_schedule_causation(
            &seq_store,
            &MultiPassAdapter,
            "multi_fail",
            &ProveConfig {
                jobs: Some(1),
                ..Default::default()
            },
        )
        .unwrap();
        let par_proof = prove_schedule_causation(
            &par_store,
            &MultiPassAdapter,
            "multi_fail",
            &ProveConfig {
                jobs: Some(4),
                ..Default::default()
            },
        )
        .unwrap();

        assert_eq!(seq_proof.verdict, ProofVerdict::ProvenCausal);
        assert_eq!(par_proof.verdict, seq_proof.verdict);
        assert_eq!(par_proof.pivot.as_ref().unwrap().step, 5);
        assert_eq!(par_proof.pivot, seq_proof.pivot);
        assert_eq!(par_proof.flipped_order, seq_proof.flipped_order);
        assert_eq!(par_proof.common_prefix_steps, seq_proof.common_prefix_steps);
        assert_eq!(par_proof.minimal_events_diff, seq_proof.minimal_events_diff);

        // Also ensure parallel store cleaned up all non-twin transient wave probes.
        let mut expected_kept: BTreeSet<String> = BTreeSet::new();
        expected_kept.insert("multi_fail".to_string());
        expected_kept.insert(par_proof.pass_twin.as_ref().unwrap().run_id.clone());
        expected_kept.insert(par_proof.fail_twin.as_ref().unwrap().run_id.clone());
        let par_dirs: BTreeSet<String> = fs::read_dir(par_store.root())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().is_dir())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(par_dirs, expected_kept);
    }

    #[test]
    fn verify_proof_succeeds_from_self_contained_proof_after_original_run_pruned() {
        let tmp = tempdir().unwrap();
        let store = RunStore::new(tmp.path().join("runs"));
        let events = vec![
            make_event(0, "T0", EventKind::RunStart, "start", "", ""),
            make_event(1, "T0", EventKind::ThreadCreate, "thread.start", "race.py:5", "T1"),
            make_event(2, "T0", EventKind::Step, "prep", "race.py:8", ""),
            make_event(3, "T0", EventKind::MemRead, "read", "race.py:12", "shared_x"),
            make_event(4, "T1", EventKind::MemWrite, "write", "race.py:21", "shared_x"),
        ];
        let sched = Schedule::new(
            7,
            vec![
                ScheduleStep { thread_id: 0, kind: DecisionKind::Run, clock_advance_ns: None },
                ScheduleStep { thread_id: 0, kind: DecisionKind::Run, clock_advance_ns: None },
                ScheduleStep { thread_id: 0, kind: DecisionKind::Run, clock_advance_ns: None },
                ScheduleStep { thread_id: 1, kind: DecisionKind::Run, clock_advance_ns: None },
            ],
        );
        let fail_dir = write_mock_run(&store, "prune_fail", RunStatus::Fail, 4, &events, Some(&sched), Some(true));
        let bp_file = BranchPointsFile {
            schema_version: BRANCH_POINTS_SCHEMA_VERSION.to_string(),
            points: vec![
                BranchPoint { step: 3, chosen_tid: 0, alternatives: vec![1], loc: "race.py:12".into(), op: "read".into() },
            ],
        };
        fs::write(fail_dir.join("branch_points.json"), serde_json::to_string_pretty(&bp_file).unwrap()).unwrap();

        let bug_fixed = Arc::new(AtomicBool::new(false));
        let adapter = ScheduleMockAdapter {
            bug_fixed: bug_fixed.clone(),
            pivot_step: 3,
        };
        let proof_path = tmp.path().join("proof.json");
        let proof = prove_schedule_causation(
            &store,
            &adapter,
            "prune_fail",
            &ProveConfig {
                out_path: Some(proof_path.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(proof.verdict, ProofVerdict::ProvenCausal);

        // Verify replayTarget and replayConfig are persisted in proof.json.
        let proof_val: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&proof_path).unwrap()).unwrap();
        assert_eq!(
            proof_val.get("replayTarget").and_then(|v| v.as_str()),
            Some("tests/test_race.py::test_counter")
        );
        assert!(proof_val.get("replayConfig").is_some(), "missing replayConfig in {proof_val}");
        assert_eq!(
            proof_val["replayConfig"]["runtime"],
            serde_json::json!("python")
        );
        assert_eq!(proof_val["replayConfig"]["seed"], serde_json::json!(7));

        let loaded = CausalProof::read_proof_file(&proof_path).unwrap();
        let synth = loaded.synthesize_run_record().expect("expected synthesized RunRecord");
        assert_eq!(synth.target, "tests/test_race.py::test_counter");
        assert_eq!(synth.runtime, RuntimeKind::Python);
        assert_eq!(synth.seed, 7);

        // Delete ALL run directories from store (including original_run_id, pass_twin, fail_twin).
        fs::remove_dir_all(store.root()).unwrap();
        fs::create_dir_all(store.root()).unwrap();

        let still_causal = verify_proof(Some(&store), Some(&adapter), &loaded, None).unwrap();
        assert_eq!(still_causal.verdict, ProofVerdict::ProvenCausal);

        bug_fixed.store(true, Ordering::Relaxed);
        let now_fixed = verify_proof(Some(&store), Some(&adapter), &loaded, None).unwrap();
        assert_eq!(now_fixed.verdict, ProofVerdict::Fixed);
    }

    #[cfg(unix)]
    #[test]
    fn prove_build_targeted_uses_hermeticity_overlap_pair() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let proj = dir.path();
        let gradlew = proj.join("gradlew");
        let calls_log = proj.join("calls.log");
        let reports_dir = proj.join("build/reports/rewind");
        fs::create_dir_all(&reports_dir).unwrap();

        let report_json = serde_json::json!({
            "schemaVersion": "rewind-hermeticity/v1",
            "taskOverlaps": [
                {
                    "taskA": ":sub-a:gen",
                    "taskB": ":sub-b:use",
                    "path": "build/generated/out.txt"
                }
            ]
        });
        fs::write(
            reports_dir.join("hermeticity-report.json"),
            serde_json::to_string_pretty(&report_json).unwrap(),
        )
        .unwrap();

        let script = format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
order=""
for arg in "$@"; do
  case "$arg" in
    -Prewind.taskOrder=*) order="${{arg#-Prewind.taskOrder=}}" ;;
  esac
done
printf '%s\n' "$order" >> "{calls_log}"
if [[ "$order" == *":sub-b:use"*":sub-a:gen"* ]]; then
  echo "Task :sub-b:use missing output of :sub-a:gen" >&2
  exit 1
fi
exit 0
"#,
            calls_log = calls_log.display()
        );
        fs::write(&gradlew, script).unwrap();
        let mut perms = fs::metadata(&gradlew).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&gradlew, perms).unwrap();

        let cfg = ProveBuildConfig {
            project_dir: proj.to_string_lossy().into_owned(),
            tasks: vec![
                ":prep".into(),
                ":sub-a:gen".into(),
                ":lint".into(),
                ":sub-b:use".into(),
                ":pkg".into(),
            ],
            targeted: true,
            ..Default::default()
        };

        let proof = prove_build_causation(&cfg).unwrap();
        assert_eq!(proof.verdict, ProofVerdict::ProvenBuildCausal);
        let ev = proof.build_evidence.as_ref().unwrap();
        assert_eq!(
            ev.swapped_pair,
            (":sub-a:gen".to_string(), ":sub-b:use".to_string())
        );

        let calls: Vec<String> = fs::read_to_string(&calls_log)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert!(!calls.is_empty());
        assert_eq!(
            calls[0], ":sub-a:gen,:sub-b:use",
            "expected targeted mode to probe overlap pair first, calls={calls:?}"
        );
        assert_eq!(
            calls[1], ":sub-b:use,:sub-a:gen",
            "expected targeted mode to probe swapped overlap pair second, calls={calls:?}"
        );
    }

    #[test]
    fn prove_config_expected_signature_populates_signature_matched() {
        let tmp = tempdir().unwrap();
        let store = RunStore::new(tmp.path().join("runs"));
        let events = vec![
            make_event(0, "T0", EventKind::RunStart, "start", "", ""),
            make_event(1, "T0", EventKind::ThreadCreate, "thread.start", "race.py:5", "T1"),
            make_event(2, "T0", EventKind::Step, "prep", "race.py:8", ""),
            make_event(3, "T0", EventKind::MemRead, "read", "race.py:12", "shared_x"),
            make_event(4, "T1", EventKind::MemWrite, "write", "race.py:21", "shared_x"),
        ];
        let sched = Schedule::new(
            7,
            vec![
                ScheduleStep { thread_id: 0, kind: DecisionKind::Run, clock_advance_ns: None },
                ScheduleStep { thread_id: 0, kind: DecisionKind::Run, clock_advance_ns: None },
                ScheduleStep { thread_id: 0, kind: DecisionKind::Run, clock_advance_ns: None },
                ScheduleStep { thread_id: 1, kind: DecisionKind::Run, clock_advance_ns: None },
            ],
        );
        let fail_dir = write_mock_run(&store, "sig_fail", RunStatus::Fail, 4, &events, Some(&sched), Some(true));
        let (mut sig_rec, _) = store.read_run_record("sig_fail").unwrap();
        if let Some(ref mut f) = sig_rec.failure {
            f.message = "race lost".to_string();
        }
        store.write_run_record(&fail_dir, &sig_rec).unwrap();
        let bp_file = BranchPointsFile {
            schema_version: BRANCH_POINTS_SCHEMA_VERSION.to_string(),
            points: vec![
                BranchPoint { step: 3, chosen_tid: 0, alternatives: vec![1], loc: "race.py:12".into(), op: "read".into() },
            ],
        };
        fs::write(fail_dir.join("branch_points.json"), serde_json::to_string_pretty(&bp_file).unwrap()).unwrap();

        let adapter = ScheduleMockAdapter {
            bug_fixed: Arc::new(AtomicBool::new(false)),
            pivot_step: 3,
        };

        let matching_sig = ExpectedSignature {
            assertion_contains: vec!["race lost".to_string()],
            ..Default::default()
        };
        let matched_proof = prove_schedule_causation(
            &store,
            &adapter,
            "sig_fail",
            &ProveConfig {
                expected_signature: Some(matching_sig),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(matched_proof.verdict, ProofVerdict::ProvenCausal);
        assert_eq!(matched_proof.signature_matched, Some(true));

        let non_matching_sig = ExpectedSignature {
            assertion_contains: vec!["unrelated failure".to_string()],
            ..Default::default()
        };
        let unmatched_proof = prove_schedule_causation(
            &store,
            &adapter,
            "sig_fail",
            &ProveConfig {
                expected_signature: Some(non_matching_sig),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(unmatched_proof.verdict, ProofVerdict::ProvenCausal);
        assert_eq!(unmatched_proof.signature_matched, Some(false));
    }

    #[test]
    fn prove_rejects_blocker_and_incomplete_runs_without_false_proven_verdict() {
        let tmp = tempdir().unwrap();
        let store = RunStore::new(tmp.path().join("runs"));
        let events = vec![
            make_event(0, "T0", EventKind::RunStart, "start", "", ""),
        ];
        let blocker_dir = write_mock_run(&store, "blocker_run", RunStatus::Fail, 0, &events, None, Some(true));
        let (mut blocker_rec, _) = store.read_run_record("blocker_run").unwrap();
        blocker_rec.first_blocker = Some(crate::schema::BlockerInfo {
            phase: "clinit".to_string(),
            class_name: Some("com.example.BrokenInit".to_string()),
            exception_type: Some("java.lang.ExceptionInInitializerError".to_string()),
            message: "clinit failed".to_string(),
            stack_top: None,
        });
        store.write_run_record(&blocker_dir, &blocker_rec).unwrap();

        let incomplete_dir = write_mock_run(&store, "incomplete_run", RunStatus::Fail, 0, &events, None, Some(true));
        let (mut incomplete_rec, _) = store.read_run_record("incomplete_run").unwrap();
        incomplete_rec.valid_completion = Some(false);
        store.write_run_record(&incomplete_dir, &incomplete_rec).unwrap();

        struct FailIfCalledAdapter;
        impl WorkerAdapter for FailIfCalledAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                panic!("adapter should not be invoked for blocker/incomplete runs");
            }
        }

        let p_sched = prove_schedule_causation(&store, &FailIfCalledAdapter, "blocker_run", &ProveConfig::default()).unwrap();
        assert_eq!(p_sched.verdict, ProofVerdict::Inconclusive);
        assert_eq!(p_sched.cause_kind, "blocker_failure");
        assert!(p_sched.explanation.contains("clinit"), "{}", p_sched.explanation);
        assert_eq!(p_sched.probes_executed, 0);

        let p_auto = prove_auto(&store, &FailIfCalledAdapter, "blocker_run", &ProveConfig::default()).unwrap();
        assert_eq!(p_auto.verdict, ProofVerdict::Inconclusive);
        assert_eq!(p_auto.cause_kind, "blocker_failure");

        let p_inc = prove_schedule_causation(&store, &FailIfCalledAdapter, "incomplete_run", &ProveConfig::default()).unwrap();
        assert_eq!(p_inc.verdict, ProofVerdict::Inconclusive);
        assert_eq!(p_inc.cause_kind, "incomplete_target_execution");
        assert_eq!(p_inc.probes_executed, 0);
    }
}
