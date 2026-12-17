//! Counterfactual causal proof engine (`rewind-proof/v1`) across schedule,
//! perturbation, environment/input, and Gradle build-order failures, plus
//! proof re-verification (`verify_proof`).

use crate::bisect_tasks::{
    bisect_task_order_with_eval_and_outcome, build_failure_identity_matches,
    execute_gradle_task_order_with_cc_mode, execute_gradle_task_order_with_snapshot_control,
    execute_gradle_with_task_control_options_with_cc, find_single_adjacent_swap,
    has_substantive_build_failure_identity, validate_real_gradle_project_dir, BisectTasksConfig,
    BuildDiscoveryOutcomeKind, GradleSignalTerminated, PreservedFileGuard, TaskOrderEval,
};
use crate::build_snapshot::{
    evaluate_task_order_with_snapshot_cache, AcceleratedEvalRequest, BuildPrefixSnapshotCache,
    BuildSnapshotStats,
};
use crate::events::{format_event_summary, read_and_validate_events, serialize_events};
use crate::gradle::{run_gradle_check_build, GradleCheckBuildParams};
use crate::runner::{
    create_warm_pool_with_options, execute_run_with_optional_warm_pool, execute_single_run,
    keep_probes_enabled, load_recorded_launch_policy, LaunchPolicyRefAdapter, RecordedLaunchPolicy,
    RunMode, RunRequest, WarmWorkerPool, WorkerAdapter,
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
    /// Number of decisions the worker saw; workers keep only the newest 5,000 points.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_branch_points: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
}

impl Default for BranchPointsFile {
    fn default() -> Self {
        Self {
            schema_version: default_branch_points_schema_version(),
            points: Vec::new(),
            total_branch_points: None,
            truncated: None,
        }
    }
}

impl BranchPointsFile {
    /// `Ok` only when this manifest provably lists every decision of its run: supported schema,
    /// `truncated == false` and `totalBranchPoints` equal to the number of listed points.
    pub fn completeness(&self) -> std::result::Result<(), String> {
        let listed = self.points.len() as u64;
        if self.schema_version != BRANCH_POINTS_SCHEMA_VERSION {
            return Err(format!(
                "unsupported decision manifest schema {:?} (expected {BRANCH_POINTS_SCHEMA_VERSION})",
                self.schema_version
            ));
        }
        if self.truncated == Some(true) {
            let total = self
                .total_branch_points
                .map_or_else(|| "unknown".to_string(), |t| t.to_string());
            return Err(format!(
                "decision manifest truncated: {listed} of {total} branch points recorded"
            ));
        }
        let Some(total) = self.total_branch_points else {
            return Err("decision manifest lacks totalBranchPoints (legacy or empty manifest)".to_string());
        };
        if self.truncated.is_none() {
            return Err("decision manifest lacks the truncated flag".to_string());
        }
        if total != listed {
            return Err(format!(
                "decision manifest inconsistent: totalBranchPoints={total} but {listed} listed"
            ));
        }
        Ok(())
    }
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
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BuildCausalEvidence {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gradle_args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub configuration_cache_enabled: Option<bool>,
    pub project_dir: String,
    pub tasks: Vec<String>,
    pub pass_order: Vec<String>,
    pub fail_order: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub second_fail_order: Vec<String>,
    pub swapped_pair: (String, String),
    pub kotlin_fix: String,
    pub groovy_fix: String,
    pub inputs_fix: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub divergent_output_paths: Vec<String>,
    pub pass_output_hashes: BTreeMap<String, String>,
    pub fail_output_hashes: BTreeMap<String, String>,
    pub failure_excerpt: Option<String>,
}

fn is_false(b: &bool) -> bool {
    !*b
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pct_horizon: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflict_sites: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_concurrent_step: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_concurrent_step: Option<u64>,
    #[serde(default)]
    pub port_isolation: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port_range_base: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port_range_size: Option<u16>,
    #[serde(default)]
    pub netns: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wall_timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unmanaged_block_ms: Option<u64>,
    #[serde(default)]
    pub no_warm_pool: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub empty_home: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub empty_path: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sufficiency_pass_twin: Option<TwinRunSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sufficiency_fail_twin: Option<TwinRunSummary>,
}

fn infer_target_kind(runtime: RuntimeKind, target: &str, command: &[String]) -> String {
    let (inner_cmd, _) = crate::runner::strip_netns_command_wrapper(command);
    match runtime {
        RuntimeKind::Jvm => {
            if inner_cmd.iter().any(|c| c == "-Drewind.junit=true") || target.contains('#') {
                "junit".to_string()
            } else if !inner_cmd.is_empty() {
                "main".to_string()
            } else {
                String::new()
            }
        }
        RuntimeKind::Python => {
            if target.contains("::") || target.ends_with(".py") {
                "pytest".to_string()
            } else {
                String::new()
            }
        }
    }
}

impl ProofReplayConfig {
    /// Capture the full replay configuration from a [`RunRequest`] and optional [`RunRecord`].
    pub fn from_request_and_record(req: &RunRequest, rec: Option<&RunRecord>) -> Self {
        Self::from_request_and_policy(req, rec, None)
    }

    /// Capture the full replay configuration from a [`RunRequest`], optional [`RunRecord`], and
    /// optional [`RecordedLaunchPolicy`].
    pub fn from_request_and_policy(
        req: &RunRequest,
        rec: Option<&RunRecord>,
        policy: Option<&RecordedLaunchPolicy>,
    ) -> Self {
        let netns = req.netns
            || policy.is_some_and(|p| p.netns)
            || rec.is_some_and(|r| crate::runner::strip_netns_command_wrapper(&r.command).1);
        let empty_home = policy.is_some_and(|p| p.empty_home);
        let empty_path = policy.is_some_and(|p| p.empty_path);
        let perturbations = req.perturbations.clone();
        let target_kind = (!req.target_kind.trim().is_empty())
            .then(|| req.target_kind.clone())
            .or_else(|| {
                rec.and_then(|r| r.target_kind())
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| {
                let cmd = rec.map(|r| r.command.as_slice()).unwrap_or(&[]);
                infer_target_kind(req.runtime, &req.target, cmd)
            });
        let preempt_on = (!req.preempt_on.trim().is_empty())
            .then(|| req.preempt_on.clone())
            .or_else(|| {
                rec.and_then(|r| r.preempt_on())
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_string)
            })
            .unwrap_or_default();
        Self {
            runtime: req.runtime,
            target: req.target.clone(),
            target_kind,
            preempt_on,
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
            perturbations,
            pct_horizon: req
                .pct_horizon
                .or_else(|| rec.and_then(|r| r.perturbations.calibration.pct_horizon)),
            conflict_sites: req.conflict_sites.clone(),
            first_concurrent_step: req
                .first_concurrent_step
                .or_else(|| rec.and_then(|r| r.perturbations.calibration.first_concurrent_step)),
            last_concurrent_step: req
                .last_concurrent_step
                .or_else(|| rec.and_then(|r| r.perturbations.calibration.last_concurrent_step)),
            port_isolation: req.port_isolation,
            port_range_base: req.port_range_base,
            port_range_size: req.port_range_size,
            netns,
            wall_timeout_ms: (req.wall_timeout_ms > 0).then_some(req.wall_timeout_ms),
            unmanaged_block_ms: (req.unmanaged_block_ms > 0).then_some(req.unmanaged_block_ms),
            no_warm_pool: req.no_warm_pool || netns || empty_home || empty_path,
            empty_home,
            empty_path,
            sufficiency_pass_twin: None,
            sufficiency_fail_twin: None,
        }
    }

    /// Launch policy implied by this replay configuration (`empty_home`, `empty_path`, `no_warm_pool`).
    pub fn launch_policy(&self) -> RecordedLaunchPolicy {
        RecordedLaunchPolicy {
            empty_home: self.empty_home,
            empty_path: self.empty_path,
            no_warm_pool: self.no_warm_pool || self.netns || self.empty_home || self.empty_path,
            netns: self.netns,
            port_isolation: self.port_isolation,
            port_range_base: self.port_range_base,
            port_range_size: self.port_range_size,
            target_kind: (!self.target_kind.trim().is_empty()).then(|| self.target_kind.clone()),
            preempt_on: (!self.preempt_on.trim().is_empty()).then(|| self.preempt_on.clone()),
            unmanaged_block_ms: self.unmanaged_block_ms,
            conflict_sites: self.conflict_sites.clone(),
            pct_horizon: self.pct_horizon,
            first_concurrent_step: self.first_concurrent_step,
            last_concurrent_step: self.last_concurrent_step,
            clock_epoch_ms: self.perturbations.clock_epoch_ms,
        }
    }

    fn to_run_request(&self, target: String, seed: u64) -> RunRequest {
        let netns = self.netns || crate::runner::strip_netns_command_wrapper(&self.command).1;
        let target_kind = (!self.target_kind.trim().is_empty())
            .then(|| self.target_kind.clone())
            .or_else(|| {
                self.perturbations
                    .target_kind
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| infer_target_kind(self.runtime, &target, &self.command));
        let preempt_on = (!self.preempt_on.trim().is_empty())
            .then(|| self.preempt_on.clone())
            .or_else(|| {
                self.perturbations
                    .preempt_on
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_string)
            })
            .unwrap_or_default();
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
            unmanaged_block_ms: self.unmanaged_block_ms.unwrap_or(2000),
            target_kind,
            preempt_on,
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
            pct_horizon: self
                .pct_horizon
                .or(self.perturbations.calibration.pct_horizon),
            conflict_sites: self.conflict_sites.clone(),
            first_concurrent_step: self
                .first_concurrent_step
                .or(self.perturbations.calibration.first_concurrent_step),
            last_concurrent_step: self
                .last_concurrent_step
                .or(self.perturbations.calibration.last_concurrent_step),
            pass_fast: false,
            no_cache: true,
            wall_timeout_ms: self.wall_timeout_ms.unwrap_or(DEFAULT_WALL_TIMEOUT_MS),
            forced_step: None,
            forced_tid: None,
            record_branch_points: false,
            port_isolation: self.port_isolation,
            port_range_base: self.port_range_base,
            port_range_size: self.port_range_size,
            netns,
            snapshot: crate::snapshot::SnapshotRunConfig::default(),
            no_warm_pool: self.no_warm_pool || netns || self.empty_home || self.empty_path,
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
        use std::io::Write;
        use std::sync::atomic::{AtomicU64, Ordering};
        static PROOF_TMP_SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("proof.json");
        let (tmp, mut file) = loop {
            let seq = PROOF_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let candidate = dir.join(format!(".{file_name}.{}.{}.tmp", std::process::id(), seq));
            let mut opts = fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o644);
            }
            match opts.open(&candidate) {
                Ok(f) => break (candidate, f),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!(
                            "failed to create temporary proof file {}",
                            candidate.display()
                        )
                    });
                }
            }
        };
        let res = (|| -> Result<()> {
            writeln!(file, "{json}")?;
            file.flush()?;
            drop(file);
            fs::rename(&tmp, path).with_context(|| {
                format!("failed to rename {} -> {}", tmp.display(), path.display())
            })?;
            Ok(())
        })();
        if res.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        res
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
            perturbations: {
                let mut p = rc.perturbations.clone();
                if p.target_kind.is_none() && !rc.target_kind.trim().is_empty() {
                    p.target_kind = Some(rc.target_kind.clone());
                }
                if p.preempt_on.is_none() && !rc.preempt_on.trim().is_empty() {
                    p.preempt_on = Some(rc.preempt_on.clone());
                }
                if let Some(h) = rc.pct_horizon {
                    p.calibration.pct_horizon = Some(h);
                }
                if let Some(s) = rc.first_concurrent_step {
                    p.calibration.first_concurrent_step = Some(s);
                }
                if let Some(s) = rc.last_concurrent_step {
                    p.calibration.last_concurrent_step = Some(s);
                }
                if !rc.conflict_sites.is_empty() && p.calibration.conflict_site_count == 0 {
                    let cal_from_sites = crate::schema::RunCalibration::from_parts(
                        p.calibration.pct_horizon,
                        &rc.conflict_sites,
                        p.calibration.first_concurrent_step,
                        p.calibration.last_concurrent_step,
                    );
                    p.calibration.conflict_site_count = cal_from_sites.conflict_site_count;
                    p.calibration.conflict_sites_digest = cal_from_sites.conflict_sites_digest;
                }
                p
            },
        })
    }

    fn with_replay_metadata(self, req: &RunRequest, rec: Option<&RunRecord>) -> Self {
        self.with_replay_metadata_and_policy(req, rec, None)
    }

    fn with_replay_metadata_and_policy(
        mut self,
        req: &RunRequest,
        rec: Option<&RunRecord>,
        policy: Option<&RecordedLaunchPolicy>,
    ) -> Self {
        self.replay_target = Some(req.target.clone());
        self.replay_config = Some(ProofReplayConfig::from_request_and_policy(req, rec, policy));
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

fn apply_replay_policy_to_request_inner(
    req: &mut RunRequest,
    rec: Option<&RunRecord>,
    rc: Option<&ProofReplayConfig>,
    tmpl: Option<&RunRequest>,
    authoritative_seed_and_depth: bool,
) {
    if let Some(rc) = rc {
        // Embedded replayConfig is authoritative over any colliding/stale store record or template.
        req.runtime = rc.runtime;
        if !rc.target.trim().is_empty() {
            req.target = rc.target.clone();
        }
        req.strategy = rc.strategy;
        if authoritative_seed_and_depth {
            req.seed = rc.seed;
            req.depth = rc.depth;
        }
        if rc.max_steps > 0 {
            req.max_steps = rc.max_steps;
        }
        if rc.timeout_virtual_ns > 0 {
            req.timeout_virtual_ns = rc.timeout_virtual_ns;
        }
        if !rc.granularity.trim().is_empty() {
            req.granularity = rc.granularity.clone();
        }
        if rc.virtual_cpus > 0 {
            req.virtual_cpus = rc.virtual_cpus;
        }
        if !rc.timezone.trim().is_empty() {
            req.timezone = rc.timezone.clone();
        }
        if !rc.locale.trim().is_empty() {
            req.locale = rc.locale.clone();
        }
        req.detect_external_io = rc.detect_external_io;
        req.fail_on_external_io = rc.fail_on_external_io;
        req.fault_inject = rc.fault_inject.clone();
        req.perturbations = rc.perturbations.clone();
        if let Some(h) = rc
            .pct_horizon
            .or(rc.perturbations.calibration.pct_horizon)
        {
            req.pct_horizon = Some(h);
        }
        if !rc.conflict_sites.is_empty() {
            req.conflict_sites = rc.conflict_sites.clone();
        }
        if let Some(s) = rc
            .first_concurrent_step
            .or(rc.perturbations.calibration.first_concurrent_step)
        {
            req.first_concurrent_step = Some(s);
        }
        if let Some(s) = rc
            .last_concurrent_step
            .or(rc.perturbations.calibration.last_concurrent_step)
        {
            req.last_concurrent_step = Some(s);
        }
        let kind = (!rc.target_kind.trim().is_empty())
            .then(|| rc.target_kind.clone())
            .or_else(|| {
                rc.perturbations
                    .target_kind
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| infer_target_kind(req.runtime, &req.target, &rc.command));
        if !kind.is_empty() {
            req.target_kind = kind;
        }
        if let Some(po) = (!rc.preempt_on.trim().is_empty())
            .then(|| rc.preempt_on.clone())
            .or_else(|| {
                rc.perturbations
                    .preempt_on
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_string)
            })
        {
            req.preempt_on = po;
        }
        if rc.port_isolation {
            req.port_isolation = true;
        }
        if rc.port_range_base.is_some() {
            req.port_range_base = rc.port_range_base;
        }
        if rc.port_range_size.is_some() {
            req.port_range_size = rc.port_range_size;
        }
        if rc.netns || crate::runner::strip_netns_command_wrapper(&rc.command).1 {
            req.netns = true;
            req.no_warm_pool = true;
        }
        if let Some(wt) = rc.wall_timeout_ms {
            req.wall_timeout_ms = wt;
        }
        if let Some(ub) = rc.unmanaged_block_ms {
            req.unmanaged_block_ms = ub;
        }
        if rc.no_warm_pool || rc.empty_home || rc.empty_path {
            req.no_warm_pool = true;
        }
        if req.inputs_hash.trim().is_empty() && !rc.inputs_hash.trim().is_empty() {
            req.inputs_hash = rc.inputs_hash.clone();
        }
        if req.runtime_version.trim().is_empty() && !rc.runtime_version.trim().is_empty() {
            req.runtime_version = rc.runtime_version.clone();
        }
    }
    if let Some(rec) = rec {
        if req.target_kind.trim().is_empty() {
            if let Some(kind) = rec.target_kind().filter(|s| !s.trim().is_empty()) {
                req.target_kind = kind.to_string();
            }
        }
        if req.preempt_on.trim().is_empty() {
            if let Some(po) = rec.preempt_on().filter(|s| !s.trim().is_empty()) {
                req.preempt_on = po.to_string();
            }
        }
        if crate::runner::strip_netns_command_wrapper(&rec.command).1 {
            req.netns = true;
            req.no_warm_pool = true;
        }
    }
    if let Some(t) = tmpl {
        if req.target_kind.trim().is_empty() && !t.target_kind.trim().is_empty() {
            req.target_kind = t.target_kind.clone();
        }
        if req.preempt_on.trim().is_empty() && !t.preempt_on.trim().is_empty() {
            req.preempt_on = t.preempt_on.clone();
        }
        if t.port_isolation {
            req.port_isolation = true;
        }
        if req.port_range_base.is_none() {
            req.port_range_base = t.port_range_base;
        }
        if req.port_range_size.is_none() {
            req.port_range_size = t.port_range_size;
        }
        if t.netns {
            req.netns = true;
            req.no_warm_pool = true;
        }
        if (req.wall_timeout_ms == DEFAULT_WALL_TIMEOUT_MS || req.wall_timeout_ms == 0)
            && t.wall_timeout_ms > 0
        {
            req.wall_timeout_ms = t.wall_timeout_ms;
        }
        if (req.unmanaged_block_ms == 2000 || req.unmanaged_block_ms == 0)
            && t.unmanaged_block_ms > 0
        {
            req.unmanaged_block_ms = t.unmanaged_block_ms;
        }
        if t.no_warm_pool {
            req.no_warm_pool = true;
        }
        if req.pct_horizon.is_none() {
            req.pct_horizon = t.pct_horizon;
        }
        if req.conflict_sites.is_empty() && !t.conflict_sites.is_empty() {
            req.conflict_sites = t.conflict_sites.clone();
        }
        if req.first_concurrent_step.is_none() {
            req.first_concurrent_step = t.first_concurrent_step;
        }
        if req.last_concurrent_step.is_none() {
            req.last_concurrent_step = t.last_concurrent_step;
        }
        if !t.inputs_hash.trim().is_empty() && t.inputs_hash != req.inputs_hash {
            req.inputs_hash = t.inputs_hash.clone();
        }
        if !t.runtime_version.trim().is_empty() && t.runtime_version != req.runtime_version {
            req.runtime_version = t.runtime_version.clone();
        }
        if t.debug {
            req.debug = true;
        }
        if t.snapshot != crate::snapshot::SnapshotRunConfig::default() {
            req.snapshot = t.snapshot.clone();
        }
    }
    if req.target_kind.trim().is_empty() {
        let cmd = rc.map(|c| c.command.as_slice()).unwrap_or(&[]);
        req.target_kind = infer_target_kind(req.runtime, &req.target, cmd);
    }
}

fn apply_replay_policy_to_request(
    req: &mut RunRequest,
    rec: Option<&RunRecord>,
    rc: Option<&ProofReplayConfig>,
    tmpl: Option<&RunRequest>,
) {
    apply_replay_policy_to_request_inner(req, rec, rc, tmpl, true);
}

fn apply_replay_policy_to_twin_request(
    req: &mut RunRequest,
    rec: Option<&RunRecord>,
    rc: Option<&ProofReplayConfig>,
    tmpl: Option<&RunRequest>,
) {
    apply_replay_policy_to_request_inner(req, rec, rc, tmpl, false);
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

/// `candidate` is the same failure as `original`: equal [`crate::evidence::FailureFingerprint`]
/// (status, failure kind, exception type, site) and, when an expected signature is configured,
/// it matches that signature too (strict: a configured signature is never switched off).
fn is_same_failure(
    expected_signature: Option<&ExpectedSignature>,
    original: &RunRecord,
    candidate: &RunRecord,
) -> bool {
    crate::evidence::failure_identity_matches(original, candidate)
        && expected_signature_matches_run(expected_signature, candidate) != Some(false)
}

/// INCONCLUSIVE `signature_mismatch` (0 probes) when a configured expected signature does not
/// match the original failing run: that run is not evidence of the expected failure.
fn signature_mismatch_proof(fail_rec: &RunRecord, config: &ProveConfig) -> Option<CausalProof> {
    if expected_signature_matches_run(config.expected_signature.as_ref(), fail_rec) != Some(false) {
        return None;
    }
    let mut bd = OutcomeBreakdown::default();
    bd.add_outcome(classify_outcome(fail_rec));
    let mut proof = build_inconclusive_proof(
        "signature_mismatch",
        format!(
            "Run '{}' does not match the configured expected failure signature, so it is not evidence of that failure; no probes were run. Prove a run that shows the expected failure, or correct the signature.",
            fail_rec.run_id
        ),
        Some(fail_rec.run_id.clone()),
        Some(fail_rec.target.clone()),
        Some(fail_rec.seed),
        0,
    );
    proof.outcome_breakdown = bd;
    let req = build_request_from_record(fail_rec, config);
    Some(
        proof
            .with_replay_metadata(&req, Some(fail_rec))
            .with_signature_match(config.expected_signature.as_ref(), Some(fail_rec)),
    )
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
    max_probes: usize,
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
            max_probes: config.max_probes,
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
        OutcomeClass::StepBudgetExhausted => (
            "step_budget_exhausted",
            format!(
                "Run '{}' exhausted the step budget (--max-steps {}); it is censored, not a product failure, so {context_label} cannot be constructed.",
                fail_rec.run_id, fail_rec.max_steps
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
        // Scheduler deadlock / virtual-time timeout inside the target: the agent's
        // `firstBlocker` echo of the abort is not a setup blocker, so attempt the proof.
        OutcomeClass::TargetFailure if crate::schema::is_schedule_verdict_failure(fail_rec) => {
            return None;
        }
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
    build_request_from_record_with_dir(rec, cfg, None)
}

fn build_request_from_record_with_dir(
    rec: &RunRecord,
    cfg: &ProveConfig,
    run_dir: Option<&Path>,
) -> RunRequest {
    let tmpl = cfg.template_req.as_ref();
    let effective_rec = effective_fail_record(rec, cfg);
    let policy = crate::runner::load_recorded_launch_policy(&effective_rec, run_dir);
    let pct_horizon = tmpl
        .and_then(|t| t.pct_horizon)
        .or(policy.pct_horizon);
    let conflict_sites = if let Some(sites) = tmpl
        .map(|t| &t.conflict_sites)
        .filter(|s| !s.is_empty())
    {
        sites.clone()
    } else if !policy.conflict_sites.is_empty() {
        policy.conflict_sites.clone()
    } else {
        Vec::new()
    };
    let first_concurrent_step = tmpl
        .and_then(|t| t.first_concurrent_step)
        .or(policy.first_concurrent_step);
    let last_concurrent_step = tmpl
        .and_then(|t| t.last_concurrent_step)
        .or(policy.last_concurrent_step);
    let target_kind = tmpl
        .map(|t| t.target_kind.clone())
        .filter(|s| !s.is_empty())
        .or(policy.target_kind)
        .unwrap_or_else(|| infer_target_kind(rec.runtime, &rec.target, &effective_rec.command));
    let preempt_on = tmpl
        .map(|t| t.preempt_on.clone())
        .filter(|s| !s.is_empty())
        .or(policy.preempt_on)
        .unwrap_or_default();
    let port_isolation = tmpl.map_or(policy.port_isolation, |t| {
        t.port_isolation || policy.port_isolation
    });
    let netns = tmpl.map_or(policy.netns, |t| t.netns || policy.netns);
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
        unmanaged_block_ms: tmpl
            .map(|t| t.unmanaged_block_ms)
            .filter(|&ms| ms > 0 && (policy.unmanaged_block_ms.is_none() || ms != 2000))
            .or(policy.unmanaged_block_ms)
            .unwrap_or_else(|| tmpl.map_or(2000, |t| t.unmanaged_block_ms)),
        target_kind,
        preempt_on,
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
        perturbations: {
            let mut p = effective_rec.perturbations;
            if p.clock_epoch_ms.is_none() {
                p.clock_epoch_ms = policy.clock_epoch_ms;
            }
            p
        },
        pct_horizon,
        conflict_sites,
        first_concurrent_step,
        last_concurrent_step,
        pass_fast: false,
        no_cache: true,
        wall_timeout_ms: tmpl.map_or(DEFAULT_WALL_TIMEOUT_MS, |t| t.wall_timeout_ms),
        forced_step: None,
        forced_tid: None,
        record_branch_points: false,
        port_isolation,
        port_range_base: tmpl
            .and_then(|t| t.port_range_base)
            .or(policy.port_range_base),
        port_range_size: tmpl
            .and_then(|t| t.port_range_size)
            .or(policy.port_range_size),
        netns,
        snapshot: if cfg.snapshot != crate::snapshot::SnapshotRunConfig::default() {
            cfg.snapshot.clone()
        } else {
            tmpl.map(|t| t.snapshot.clone()).unwrap_or_default()
        },
        no_warm_pool: cfg.no_warm_pool
            || tmpl.is_some_and(|t| t.no_warm_pool)
            || policy.no_warm_pool
            || netns,
    }
}

fn read_events_or_empty(run_dir: &Path) -> Result<Vec<CanonicalEvent>> {
    let path = run_dir.join("events.jsonl");
    if !path.is_file() {
        return Ok(Vec::new());
    }
    Ok(read_and_validate_events(&path)?.0)
}

/// Why `replay` is not an identical re-execution of `original`, or `None` when it is. Identical
/// means: no divergence, the same status, the same NON-EMPTY event hash (two empty traces prove
/// nothing) and, for a failing run, the same failure identity.
fn replay_mismatch(original: &RunRecord, replay: &RunRecord) -> Option<String> {
    crate::evidence::replay_equivalence_mismatch(original, replay)
}

/// Structured result of replaying a recorded run during verification/proof construction.
struct ReplayVerification {
    #[allow(dead_code)]
    executed: bool,
    equivalent: bool,
    #[allow(dead_code)]
    mismatch: Option<String>,
    #[allow(dead_code)]
    outcome: Option<OutcomeClass>,
    record: Option<RunRecord>,
}

fn replay_run_and_verify_detailed(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    target_rec: &RunRecord,
    base_req: &RunRequest,
    probes_executed: &mut usize,
    guard: Option<&ProveProbeGuard<'_>>,
    outcome_breakdown: &mut OutcomeBreakdown,
    delete_record: bool,
) -> Result<ReplayVerification> {
    if guard.is_some_and(|g| *probes_executed >= g.max_probes) {
        return Ok(ReplayVerification {
            executed: false,
            equivalent: false,
            mismatch: Some("probe budget exhausted".to_string()),
            outcome: None,
            record: None,
        });
    }
    let target_dir = store.root().join(&target_rec.run_id);
    if !target_dir.join("schedule.bin").is_file() {
        return Ok(ReplayVerification {
            executed: false,
            equivalent: false,
            mismatch: Some("parent schedule.bin is missing".to_string()),
            outcome: None,
            record: None,
        });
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
    let outcome = classify_outcome(&replay_rec);
    outcome_breakdown.add_outcome(outcome);
    let mismatch = replay_mismatch(target_rec, &replay_rec);
    let equivalent = mismatch.is_none();
    if delete_record {
        if let Some(g) = guard {
            g.track_and_discard(replay_rec.run_id);
        } else {
            let _ = store.delete_run(&replay_rec.run_id);
        }
        return Ok(ReplayVerification {
            executed: true,
            equivalent,
            mismatch,
            outcome: Some(outcome),
            record: None,
        });
    }
    Ok(ReplayVerification {
        executed: true,
        equivalent,
        mismatch,
        outcome: Some(outcome),
        record: Some(replay_rec),
    })
}

#[allow(dead_code)]
fn replay_run_and_verify(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    target_rec: &RunRecord,
    base_req: &RunRequest,
    probes_executed: &mut usize,
    guard: Option<&ProveProbeGuard<'_>>,
) -> Result<bool> {
    replay_run_and_verify_counted(
        store,
        adapter,
        target_rec,
        base_req,
        probes_executed,
        guard,
        &mut OutcomeBreakdown::default(),
    )
}

/// [`replay_run_and_verify`] that also records the replay's outcome in `outcome_breakdown`, so
/// every executed run of a proof is in its outcome ledger exactly once.
fn replay_run_and_verify_counted(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    target_rec: &RunRecord,
    base_req: &RunRequest,
    probes_executed: &mut usize,
    guard: Option<&ProveProbeGuard<'_>>,
    outcome_breakdown: &mut OutcomeBreakdown,
) -> Result<bool> {
    Ok(replay_run_and_verify_detailed(
        store,
        adapter,
        target_rec,
        base_req,
        probes_executed,
        guard,
        outcome_breakdown,
        true,
    )?
    .equivalent)
}

#[cfg(test)]
pub(crate) fn parse_branch_points_file(path: &Path) -> Result<Vec<BranchPoint>> {
    Ok(read_branch_points_manifest(path)?.points)
}

/// Read `branch_points.json` with its completeness metadata. A legacy bare array parses with
/// `total_branch_points` and `truncated` both `None` (so `completeness()` rejects it).
pub(crate) fn read_branch_points_manifest(path: &Path) -> Result<BranchPointsFile> {
    let text = fs::read_to_string(path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    if let Ok(file) = serde_json::from_str::<BranchPointsFile>(&text) {
        return Ok(file);
    }
    let points: Vec<BranchPoint> = serde_json::from_str(&text)
        .with_context(|| format!("failed to parse branch points in {}", path.display()))?;
    Ok(BranchPointsFile { points, ..Default::default() })
}

fn extract_flipped_order(
    pass_events: &[CanonicalEvent],
    fail_events: &[CanonicalEvent],
    pivot_step: u64,
    _pivot_pass_ev: Option<&CanonicalEvent>,
    _pivot_fail_ev: Option<&CanonicalEvent>,
) -> Option<FlippedOrder> {
    // A flip is reported only for two stable operation occurrences present in BOTH twins. Occurrence key =
    // (tid, kind, op, loc, res, n), n = ordinal of that tuple within its whole trace (prefixes are identical, so
    // ordinals line up). Nothing is ever fabricated from the pivot events.
    const WINDOW_PER_RESOURCE: usize = 512;
    type Occ<'a> = (&'a str, EventKind, &'a str, &'a str, usize);

    /// Tail events (step >= pivot, non-empty tid/res, no RunStart/RunEnd) grouped by resource, each with its
    /// occurrence key (res implied by the group) and trace position; at most WINDOW_PER_RESOURCE per resource.
    fn index_tail(events: &[CanonicalEvent], pivot_step: u64) -> HashMap<&str, Vec<(Occ<'_>, usize)>> {
        let mut ordinals: HashMap<(&str, EventKind, &str, &str, &str), usize> = HashMap::new();
        let mut by_res: HashMap<&str, Vec<(Occ<'_>, usize)>> = HashMap::new();
        for (pos, ev) in events.iter().enumerate() {
            let n = ordinals
                .entry((ev.tid.as_str(), ev.kind, ev.op.as_str(), ev.loc.as_str(), ev.res.as_str()))
                .and_modify(|c| *c += 1)
                .or_insert(1);
            let n = *n;
            if ev.step < pivot_step
                || ev.res.is_empty()
                || ev.tid.is_empty()
                || matches!(ev.kind, EventKind::RunStart | EventKind::RunEnd)
            {
                continue;
            }
            let slot = by_res.entry(ev.res.as_str()).or_default();
            if slot.len() < WINDOW_PER_RESOURCE {
                slot.push(((ev.tid.as_str(), ev.kind, ev.op.as_str(), ev.loc.as_str(), n), pos));
            }
        }
        by_res
    }

    let fail_idx = index_tail(fail_events, pivot_step);
    let pass_idx = index_tail(pass_events, pivot_step);
    // Best flip so far: (fail position of b, fail position of a, resource).
    let mut best: Option<(usize, usize, &str)> = None;
    for (res, fail_list) in &fail_idx {
        let Some(pass_list) = pass_idx.get(res) else {
            continue;
        };
        let pass_pos: HashMap<Occ<'_>, usize> = pass_list.iter().copied().collect();
        let common: Vec<(Occ<'_>, usize, usize)> = fail_list
            .iter()
            .filter_map(|&(k, fp)| pass_pos.get(&k).map(|&pp| (k, fp, pp)))
            .collect();
        'scan: for j in 1..common.len() {
            let (kb, fb, pb) = common[j];
            if best.is_some_and(|(bb, _, _)| fb > bb) {
                break;
            }
            for &(ka, fa, pa) in &common[..j] {
                let both_reads = ka.1 == EventKind::MemRead && kb.1 == EventKind::MemRead;
                if ka.0 == kb.0 || both_reads || pb > pa {
                    continue;
                }
                // a before b in the fail twin, b before a in the pass twin.
                if !best.is_some_and(|(bb, ba, _)| (bb, ba) <= (fb, fa)) {
                    best = Some((fb, fa, *res));
                }
                break 'scan;
            }
        }
    }
    best.map(|(fb, fa, res)| FlippedOrder {
        first_event: format_event_summary(&fail_events[fa]),
        second_event: format_event_summary(&fail_events[fb]),
        shared_resource: res.to_string(),
    })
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
    // Keep the prefix fixed, but decorrelate the continuation after the forced switch.
    pass_req.seed = crate::prng::derive_seed(
        fail_rec.seed,
        step,
        ((u64::from(probe_depth) << 32) | u64::from(alt_tid)) as usize,
    );
    pass_req.no_cache = true;
    pass_req
}

/// Probes a candidate needs before it can become a witness: the candidate itself, its negative
/// control, and one cold replay of each twin.
const CANDIDATE_PROBE_COST: usize = 4;
/// Probes that must remain after a passing candidate to verify it (control + 2 replays).
const CANDIDATE_VERIFY_COST: usize = CANDIDATE_PROBE_COST - 1;

/// Rejection reasons that, when they are the only reason seen, become the INCONCLUSIVE cause.
const SINGLE_REASON_CAUSES: [&str; 4] = [
    "control_passed",
    "incidental_failure",
    "forced_choice_not_observed",
    "control_invalid",
];

/// Why passing schedule candidates were not accepted as witnesses, tallied per reason, and
/// whether the probe budget stopped the search with candidates left.
#[derive(Debug, Default)]
struct CandidateRejections {
    counts: BTreeMap<&'static str, usize>,
    budget_stopped: bool,
}

impl CandidateRejections {
    fn reject(&mut self, reason: &'static str) {
        *self.counts.entry(reason).or_default() += 1;
    }

    /// `reason=count` pairs, e.g. `control_passed=2, incidental_failure=1`.
    fn summary(&self) -> String {
        self.counts
            .iter()
            .map(|(reason, n)| format!("{reason}={n}"))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// The INCONCLUSIVE cause when no witness was found, if candidate verification decides it:
    /// `probe_budget_exhausted` when the budget stopped the search, the single shared rejection
    /// reason when there is exactly one, else `passing_candidates_unverified`.
    fn inconclusive_cause(&self) -> Option<&'static str> {
        if self.budget_stopped {
            return Some("probe_budget_exhausted");
        }
        let mut reasons = self.counts.keys();
        match (reasons.next(), reasons.next()) {
            (None, _) => None,
            (Some(&only), None) if SINGLE_REASON_CAUSES.contains(&only) => Some(only),
            _ => Some("passing_candidates_unverified"),
        }
    }
}

/// Verify an evidence-eligible passing candidate `cand_pass` (alternative `alt_tid` forced at
/// branch point `bp`). The negative control - the same request with only `forced_tid` set back to
/// `bp.chosen_tid` - is always executed and must be an eligible failing twin with the original
/// failure's identity; it becomes the fail twin (the original run is never substituted). Then
/// strict prefix identity and cold replays of both twins. Rejections are tallied in `rejections`.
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
    rejections: &mut CandidateRejections,
) -> Result<Option<ScheduleWitness>> {
    use crate::evidence::{is_evidence_eligible, read_decision_receipt, EvidenceRole};

    let k = bp.step;
    if !is_evidence_eligible(&cand_pass, EvidenceRole::PassingTwin) {
        guard.discard(&cand_pass.run_id);
        return Ok(None);
    }
    // Decision receipts: a forced-choice request is not evidence (workers silently ignore a
    // forced thread that is not runnable). The twin's own schedule.bin must show `tid` scheduled
    // at decision `k`, after exactly the original run's decision prefix.
    let pass_dir = store.root().join(&cand_pass.run_id);
    let parent_receipt =
        read_decision_receipt(&store.root().join(&fail_rec.run_id), k).ok().flatten();
    let receipt_matches = |dir: &Path, tid: u32| -> bool {
        match (&parent_receipt, read_decision_receipt(dir, k).ok().flatten()) {
            (Some(parent), Some(r)) => {
                r.observed_tid == tid && r.prefix_digest == parent.prefix_digest
            }
            _ => false,
        }
    };
    if !receipt_matches(&pass_dir, alt_tid) {
        rejections.reject("forced_choice_not_observed");
        guard.discard(&cand_pass.run_id);
        return Ok(None);
    }
    // The control and both cold replays must fit in the budget; never verify on credit.
    if *probes_executed + CANDIDATE_VERIFY_COST > max_probes {
        guard.discard(&cand_pass.run_id);
        rejections.budget_stopped = true;
        return Ok(None);
    }
    let mut fail_req = pass_req.clone();
    fail_req.forced_tid = Some(bp.chosen_tid);
    *probes_executed += 1;
    let run_idx = *warm_run_idx;
    *warm_run_idx += 1;
    let cand_fail =
        execute_run_with_optional_warm_pool(store, adapter, &fail_req, run_idx, warm_pool)?;
    guard.track(cand_fail.run_id.clone());
    outcome_breakdown.add_outcome(classify_outcome(&cand_fail));
    let control_rejection = if is_evidence_eligible(&cand_fail, EvidenceRole::PassingTwin) {
        Some("control_passed")
    } else if !is_evidence_eligible(&cand_fail, EvidenceRole::FailingTwin) {
        Some("control_invalid")
    } else if !is_same_failure(expected_signature, fail_rec, &cand_fail) {
        Some("incidental_failure")
    } else if !receipt_matches(&store.root().join(&cand_fail.run_id), bp.chosen_tid) {
        Some("forced_choice_not_observed")
    } else {
        None
    };
    if let Some(reason) = control_rejection {
        rejections.reject(reason);
        guard.discard(&cand_pass.run_id);
        guard.discard(&cand_fail.run_id);
        return Ok(None);
    }

    let fail_twin_dir = store.root().join(&cand_fail.run_id);
    // Both twins must have recorded a non-empty trace; two missing/empty traces prove nothing.
    let read_twin_events = |dir: &Path| -> Result<Vec<CanonicalEvent>> {
        let path = dir.join("events.jsonl");
        if !path.is_file() {
            return Ok(Vec::new());
        }
        Ok(read_and_validate_events(&path)?.0)
    };
    let pass_events = read_twin_events(&pass_dir)?;
    let fail_events = read_twin_events(&fail_twin_dir)?;
    if pass_events.is_empty() || fail_events.is_empty() {
        rejections.reject("twin_events_missing");
        guard.discard(&cand_pass.run_id);
        guard.discard(&cand_fail.run_id);
        return Ok(None);
    }

    let pass_prefix: Vec<CanonicalEvent> =
        pass_events.iter().filter(|e| e.step < k).cloned().collect();
    let fail_prefix: Vec<CanonicalEvent> =
        fail_events.iter().filter(|e| e.step < k).cloned().collect();
    let prefix_identical = !pass_prefix.is_empty()
        && serialize_events(&pass_prefix)? == serialize_events(&fail_prefix)?;
    if !prefix_identical {
        rejections.reject("prefix_mismatch");
        guard.discard(&cand_pass.run_id);
        guard.discard(&cand_fail.run_id);
        return Ok(None);
    }

    let pass_replayed_identical = replay_run_and_verify_counted(
        store,
        adapter,
        &cand_pass,
        pass_req,
        probes_executed,
        Some(guard),
        outcome_breakdown,
    )?;
    let fail_replayed_identical = replay_run_and_verify_counted(
        store,
        adapter,
        &cand_fail,
        &fail_req,
        probes_executed,
        Some(guard),
        outcome_breakdown,
    )?;

    if !pass_replayed_identical || !fail_replayed_identical {
        rejections.reject("replay_mismatch");
        guard.discard(&cand_pass.run_id);
        guard.discard(&cand_fail.run_id);
        return Ok(None);
    }

    // Pivot labels come only from the scheduled thread's own first event at/after decision `k`
    // (JVM labels it k+1, Python may label it k); empty when that thread emitted nothing - never
    // another thread's event and never the branch point's yield location.
    let pass_tid_str = format!("T{alt_tid}");
    let fail_tid_str = format!("T{}", bp.chosen_tid);
    let pivot_pass_ev = pass_events
        .iter()
        .find(|e| e.step >= k && e.tid == pass_tid_str);
    let pivot_fail_ev = fail_events
        .iter()
        .find(|e| e.step >= k && e.tid == fail_tid_str);

    let pass_loc = pivot_pass_ev.map(|e| e.loc.clone()).unwrap_or_default();
    let pass_op = pivot_pass_ev.map(|e| e.op.clone()).unwrap_or_default();
    let fail_loc = pivot_fail_ev.map(|e| e.loc.clone()).unwrap_or_default();
    let fail_op = pivot_fail_ev.map(|e| e.op.clone()).unwrap_or_default();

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
    rejections: &mut CandidateRejections,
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
    while offset < candidates.len() {
        // A wave may only spend what leaves the first winner's control + 2 replays affordable,
        // so a first-candidate win verifies with the same budget for jobs=1 and jobs=N.
        let remaining_budget = max_probes.saturating_sub(*probes_executed);
        let wave_len = effective_jobs
            .min(remaining_budget.saturating_sub(CANDIDATE_VERIFY_COST))
            .min(candidates.len() - offset);
        if wave_len == 0 {
            rejections.budget_stopped = true;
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
            if !crate::evidence::is_evidence_eligible(
                &cand_pass,
                crate::evidence::EvidenceRole::PassingTwin,
            ) {
                if cand_pass.status.is_pass() {
                    // A PASS that is not evidence is reported, never dropped silently.
                    rejections.reject("pass_not_evidence_eligible");
                }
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
                rejections,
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

/// Decision points with two or more runnable threads listed in `run_dir`'s `branch_points.json`,
/// or why that number is unknown (manifest missing, unreadable or incomplete).
fn recorded_decision_count(run_dir: &Path) -> std::result::Result<u64, String> {
    let path = run_dir.join("branch_points.json");
    if !path.is_file() {
        return Err("no decision manifest was written".to_string());
    }
    let manifest = read_branch_points_manifest(&path)
        .map_err(|e| format!("unreadable decision manifest: {e:#}"))?;
    manifest.completeness()?;
    Ok(manifest.points.len() as u64)
}

/// An asyncio ready-queue choice among two or more callbacks. The Python worker records one as
/// `op == "asyncio.ready"` with `res == "idx=<i>/<n>"` (`pick_asyncio_ready_index`); a `res`
/// that does not parse counts as a choice.
fn is_asyncio_ready_choice(ev: &CanonicalEvent) -> bool {
    if ev.op != "asyncio.ready" {
        return false;
    }
    ev.res
        .strip_prefix("idx=")
        .and_then(|r| r.split_once('/'))
        .and_then(|(_, n)| n.trim().parse::<u64>().ok())
        .is_none_or(|n| n > 1)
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
    if let Some(proof) = signature_mismatch_proof(&fail_rec, config) {
        proof.write_proof_file(&proof_path)?;
        return Ok(proof);
    }

    let merged_launch_policy = {
        let mut p = load_recorded_launch_policy(&fail_rec, Some(&fail_dir));
        let ap = adapter.launch_policy_override();
        if ap.empty_home {
            p.empty_home = true;
            p.no_warm_pool = true;
        }
        if ap.empty_path {
            p.empty_path = true;
            p.no_warm_pool = true;
        }
        p
    };
    let wrapped_adapter;
    let adapter: &dyn WorkerAdapter =
        if merged_launch_policy.empty_home || merged_launch_policy.empty_path {
            wrapped_adapter = LaunchPolicyRefAdapter::new(adapter, merged_launch_policy.clone());
            &wrapped_adapter
        } else {
            adapter
        };

    let guard = ProveProbeGuard::new(store, config, &[&fail_rec.run_id]);
    let mut outcome_breakdown = OutcomeBreakdown::default();
    outcome_breakdown.add_outcome(classify_outcome(&fail_rec));

    let base_req = build_request_from_record_with_dir(&fail_rec, config, Some(&fail_dir));
    let warm_pool = create_warm_pool_with_options(
        adapter,
        &base_req,
        config.max_probes.max(2),
        config.jobs,
        config.no_warm_pool || merged_launch_policy.no_warm_pool,
        false,
    )?;
    let mut probes_executed = 0usize;
    let mut warm_run_idx = 0usize;

    // Step 2: Load or derive candidate branch points.
    // `coverage_note`: a sentence appended to INCONCLUSIVE explanations when the candidate points
    // may not list every decision, so "no witness" never reads as "every decision was tried".
    let mut coverage_note = String::new();
    let incomplete_note = |reason: String| {
        format!(" The decision manifest is incomplete ({reason}), so earlier decisions were not searched.")
    };
    let inferred_note = " No decision manifest was recorded, so the candidate branch points were inferred from the trace and may not include every decision.";
    let bp_path = fail_dir.join("branch_points.json");
    let has_schedule = fail_dir.join("schedule.bin").is_file();
    let mut branch_points = if bp_path.is_file() {
        let manifest = read_branch_points_manifest(&bp_path)?;
        if let Err(reason) = manifest.completeness() {
            coverage_note = incomplete_note(reason);
        }
        manifest.points
    } else if config.max_probes > 0 && config.record_branch_points && has_schedule {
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

        // Only a replay identical to the original (status, non-empty event hash, failure identity)
        // may supply its recorded branch points; otherwise they describe another execution.
        if let Some(what) = replay_mismatch(&fail_rec, &replay_rec) {
            guard.discard(&replay_rec.run_id);
            let mut proof = build_inconclusive_proof(
                "non_deterministic_replay",
                format!(
                    "Replaying run '{}' to record branch points did not reproduce it: {what}. This indicates uncaptured non-determinism, so the replay's branch points were not used.",
                    fail_rec.run_id,
                ),
                Some(fail_rec.run_id.clone()),
                Some(fail_rec.target.clone()),
                Some(fail_rec.seed),
                probes_executed,
            )
            .with_replay_metadata_and_policy(&base_req, Some(&fail_rec), Some(&merged_launch_policy))
            .with_signature_match(config.expected_signature.as_ref(), Some(&fail_rec));
            proof.outcome_breakdown = outcome_breakdown;
            proof.write_proof_file(&proof_path)?;
            return Ok(proof);
        }

        let replay_bp_path = replay_dir.join("branch_points.json");
        let pts = if replay_bp_path.is_file() {
            let manifest = read_branch_points_manifest(&replay_bp_path)?;
            if let Err(reason) = manifest.completeness() {
                coverage_note = incomplete_note(reason);
            }
            manifest.points
        } else {
            coverage_note = inferred_note.to_string();
            let sched = Schedule::read_from_file(&fail_dir.join("schedule.bin")).ok();
            let events = read_events_or_empty(&fail_dir)?;
            derive_branch_points_from_trace(sched.as_ref(), &events)
        };
        guard.discard(&replay_rec.run_id);
        pts
    } else {
        coverage_note = inferred_note.to_string();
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
    let mut rejections = CandidateRejections::default();

    let try_probe_idx = |idx: usize,
                         best_ref: &mut Option<ScheduleWitness>,
                         probed_cache: &mut HashMap<usize, bool>,
                         probes_executed: &mut usize,
                         outcome_breakdown: &mut OutcomeBreakdown,
                         warm_run_idx: &mut usize,
                         rejections: &mut CandidateRejections|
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
                // Launch a candidate only when it, its control and both replays fit.
                if *probes_executed + CANDIDATE_PROBE_COST > config.max_probes {
                    rejections.budget_stopped = true;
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
                if !crate::evidence::is_evidence_eligible(
                    &cand_pass,
                    crate::evidence::EvidenceRole::PassingTwin,
                ) {
                    if cand_pass.status.is_pass() {
                        // A PASS that is not evidence is reported, never dropped silently.
                        rejections.reject("pass_not_evidence_eligible");
                    }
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
                    rejections,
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
        // A passing pivot can be surrounded on both sides by failures. Visit
        // the entire near-failure window before switches or midpoint probes.
        let tail_start = len.saturating_sub(16);
        let mut order = Vec::with_capacity(len);
        if let Some(ds) = config.deciding_step {
            order.extend(
                branch_points
                    .iter()
                    .enumerate()
                    .rev()
                    .filter_map(|(idx, bp)| {
                        (bp.step == ds || bp.step == ds.saturating_sub(1)).then_some(idx)
                    }),
            );
        }
        order.extend((tail_start..len).rev());
        order.extend(switch_indices.into_iter().rev().filter(|&i| i < tail_start));
        // Split both halves regardless of the midpoint result. A failing
        // midpoint gives no information about either neighboring interval.
        let mut intervals = std::collections::VecDeque::from([(0, tail_start)]);
        while let Some((lo, hi)) = intervals.pop_front() {
            if lo >= hi {
                continue;
            }
            let mid = lo + (hi - lo) / 2;
            order.push(mid);
            intervals.push_back((mid + 1, hi));
            intervals.push_back((lo, mid));
        }

        if let Some(jobs) = effective_jobs {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(jobs)
                .build()
                .context("failed to build rayon thread pool for prove")?;
            search_linear_phase_parallel(
                &order,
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
                &mut rejections,
            )?;
        } else {
            for idx in order {
                if probed_cache.contains_key(&idx) {
                    continue;
                }
                if probes_executed + CANDIDATE_PROBE_COST > config.max_probes {
                    rejections.budget_stopped = true;
                    break;
                }
                if try_probe_idx(
                    idx,
                    &mut best_witness,
                    &mut probed_cache,
                    &mut probes_executed,
                    &mut outcome_breakdown,
                    &mut warm_run_idx,
                    &mut rejections,
                )? {
                    break;
                }
            }
        }
    } else if !branch_points.is_empty() {
        rejections.budget_stopped = true;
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
        .with_replay_metadata_and_policy(&base_req, Some(&fail_rec), Some(&merged_launch_policy))
        .with_signature_match(config.expected_signature.as_ref(), Some(&fail_rec));
        proof.write_proof_file(&proof_path)?;
        return Ok(proof);
    }

    let rejection_summary = if rejections.counts.is_empty() {
        String::new()
    } else {
        format!(" Rejected passing candidates: {}.", rejections.summary())
    };

    // Step 4: Is the failure schedule-independent? One run with zero preemptions (PCT depth 1,
    // same seed) that records its decision manifest. Depth 1 removes preemptions only: which
    // runnable thread goes next after a thread start or a block still varies, so a reproduction
    // certifies determinism only when that run had no decision with two or more runnable threads.
    let budget_exhausted = probes_executed >= config.max_probes;
    // Launched only when its cold replay fits too (never on credit).
    if probes_executed + 2 <= config.max_probes {
        let mut det_req = base_req.clone();
        det_req.mode = RunMode::Check;
        det_req.strategy = StrategyKind::Pct;
        det_req.depth = 1;
        det_req.seed = fail_rec.seed;
        det_req.no_cache = true;
        det_req.record_branch_points = true;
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
        if crate::evidence::is_evidence_eligible(
            &det_rec,
            crate::evidence::EvidenceRole::FailingTwin,
        ) && is_same_failure(config.expected_signature.as_ref(), &fail_rec, &det_rec)
            && replay_run_and_verify_counted(
                store,
                adapter,
                &det_rec,
                &det_req,
                &mut probes_executed,
                Some(&guard),
                &mut outcome_breakdown,
            )?
        {
            guard.protect(&det_rec.run_id);
            let det_dir = store.root().join(&det_rec.run_id);
            let decisions = recorded_decision_count(&det_dir);
            let det_events = read_events_or_empty(&det_dir)?;
            let asyncio_choices = det_events.iter().filter(|e| is_asyncio_ready_choice(e)).count();
            if matches!(decisions, Ok(0)) && asyncio_choices == 0 && !det_events.is_empty() {
                let explanation = format!(
                    "The failure reproduces with 0 preemptions (PCT depth 1, seed {}) and replays identically ({}); that run's complete decision manifest shows no decision with two or more runnable threads and its trace no asyncio ready-queue choice, so exactly one schedule exists: a deterministic, non-scheduling bug.",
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
                .with_replay_metadata_and_policy(
                    &base_req,
                    Some(&fail_rec),
                    Some(&merged_launch_policy),
                )
                .with_signature_match(config.expected_signature.as_ref(), Some(&fail_rec));
                proof.write_proof_file(&proof_path)?;
                return Ok(proof);
            }
            let det_sched = Schedule::read_from_file(&det_dir.join("schedule.bin")).ok();
            let switches = crate::exhaustive::count_preemptions(&det_events, det_sched.as_ref());
            let decisions_text = match &decisions {
                Ok(n) => n.to_string(),
                Err(why) => format!("unknown: {why}"),
            };
            let asyncio_text = if asyncio_choices > 0 {
                format!("; asyncio ready-queue choices among two or more callbacks: {asyncio_choices}")
            } else {
                String::new()
            };
            let explanation = format!(
                "The failure reproduces with 0 preemptions (PCT depth 1, seed {}) in run '{}', which replays identically, but schedule-independence is not certified. Measured in that run: decision points with two or more runnable threads: {decisions_text}{asyncio_text}; preemptive context switches: {switches}. Another order at those decisions may pass. No verified single-switch witness was found within {} probes (candidate branch points: {}).{rejection_summary}{coverage_note}",
                det_rec.seed,
                det_rec.run_id,
                probes_executed,
                branch_points.len()
            );
            let mut proof = build_inconclusive_proof(
                "reproduced_at_depth_1",
                explanation,
                Some(fail_rec.run_id.clone()),
                Some(fail_rec.target.clone()),
                Some(fail_rec.seed),
                probes_executed,
            )
            .with_replay_metadata_and_policy(&base_req, Some(&fail_rec), Some(&merged_launch_policy))
            .with_signature_match(config.expected_signature.as_ref(), Some(&fail_rec));
            proof.fail_twin = Some(TwinRunSummary::from_record(&det_rec));
            proof.verification.fail_replayed_identical = true;
            proof.outcome_breakdown = outcome_breakdown;
            proof.write_proof_file(&proof_path)?;
            return Ok(proof);
        }
        guard.discard(&det_rec.run_id);
    }

    // Probes that ended as neither PASS nor a product failure (divergence, harness error, target
    // not reached, step budget) exercised nothing: say so instead of "no flip passed".
    let invalid_probes = outcome_breakdown.invalid_runs();
    let invalid_note = if invalid_probes > 0 {
        format!(
            " {invalid_probes} probe(s) ended in a non-target outcome (divergence, harness error, target not reached or step budget; see outcomeBreakdown) and count as neither PASS nor the original failure, so the decisions they forced were not exercised."
        )
    } else {
        String::new()
    };
    let (cause_kind, explanation) = if let Some(cause) = rejections.inconclusive_cause() {
        let reason = match cause {
            "probe_budget_exhausted" => format!(
                "the probe budget ({}) stopped the single-flip search with candidates left (a candidate is only probed when its negative control and both cold replays also fit)",
                config.max_probes
            ),
            "control_passed" => "forcing the ORIGINAL choice under the same continuation also passed, so the forced switch is not what decides the outcome".to_string(),
            "incidental_failure" => "the negative control failed with a different failure identity than the original run".to_string(),
            "forced_choice_not_observed" => "the worker did not actually schedule the forced thread (decision receipt from schedule.bin)".to_string(),
            "control_invalid" => "the negative control was not an eligible failing run".to_string(),
            _ => "no passing candidate satisfied evidence-eligibility, control, decision-receipt, prefix-identity and cold-replay verification".to_string(),
        };
        (
            cause,
            format!(
                "No verified single-switch witness for '{}' within {} probes (candidate branch points: {}): {reason}.{rejection_summary}{invalid_note}",
                fail_rec.run_id,
                probes_executed,
                branch_points.len()
            ),
        )
    } else if invalid_probes > 0 {
        (
            "candidate_probes_invalid",
            format!(
                "The single-flip search for '{}' is incomplete after {} probes (candidate branch points: {}): no probe produced an evidence-eligible PASS.{invalid_note}",
                fail_rec.run_id,
                probes_executed,
                branch_points.len()
            ),
        )
    } else if budget_exhausted && !branch_points.is_empty() {
        (
            "probe_budget_exhausted",
            format!(
                "No single scheduling branch-point flip turned '{}' into PASS within {} probes (candidate branch points: {}).",
                fail_rec.run_id,
                probes_executed,
                branch_points.len()
            ),
        )
    } else {
        (
            "no_single_switch_witness",
            format!(
                "No single scheduling branch-point flip turned '{}' into PASS within {} probes (candidate branch points: {}).",
                fail_rec.run_id,
                probes_executed,
                branch_points.len()
            ),
        )
    };
    let mut proof = build_inconclusive_proof(
        cause_kind,
        format!("{explanation}{coverage_note}"),
        Some(fail_rec.run_id.clone()),
        Some(fail_rec.target.clone()),
        Some(fail_rec.seed),
        probes_executed,
    )
    .with_replay_metadata_and_policy(&base_req, Some(&fail_rec), Some(&merged_launch_policy))
    .with_signature_match(config.expected_signature.as_ref(), Some(&fail_rec));
    proof.outcome_breakdown = outcome_breakdown;
    proof.write_proof_file(&proof_path)?;
    Ok(proof)
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum ActivePerturbation {
    ClockChaos,
    ClockEpoch(ClockEpoch),
    ClockEpochMs(i64),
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
    SqlRowShuffle,
    DetectFsCaseMismatch,
    CheckObstructionFreedom,
    TzChaos,
    LocaleChaos,
    FsChaos,
    DnsChaos,
    NetRecord,
    NetReplay,
    PropagateChildren,
    SleepScaleFactor(String),
    SleepScaleSite(String),
}

impl ActivePerturbation {
    fn name(&self) -> &'static str {
        match self {
            ActivePerturbation::ClockChaos => "clockChaos",
            ActivePerturbation::ClockEpoch(_) => "clockEpoch",
            ActivePerturbation::ClockEpochMs(_) => "clockEpochMs",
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
            ActivePerturbation::SqlRowShuffle => "sqlRowShuffle",
            ActivePerturbation::DetectFsCaseMismatch => "detectFsCaseMismatch",
            ActivePerturbation::CheckObstructionFreedom => "checkObstructionFreedom",
            ActivePerturbation::TzChaos => "tzChaos",
            ActivePerturbation::LocaleChaos => "localeChaos",
            ActivePerturbation::FsChaos => "fsChaos",
            ActivePerturbation::DnsChaos => "dnsChaos",
            ActivePerturbation::NetRecord => "netRecord",
            ActivePerturbation::NetReplay => "netReplay",
            ActivePerturbation::PropagateChildren => "propagateChildren",
            ActivePerturbation::SleepScaleFactor(_) => "sleepScaleFactor",
            ActivePerturbation::SleepScaleSite(_) => "sleepScaleSite",
        }
    }

    fn pass_value(&self) -> String {
        match self {
            ActivePerturbation::ClockEpoch(_)
            | ActivePerturbation::ClockEpochMs(_)
            | ActivePerturbation::TestOrderSeed(_)
            | ActivePerturbation::StepCostNs(_)
            | ActivePerturbation::SleepJitterPct(_)
            | ActivePerturbation::FaultInject(_)
            | ActivePerturbation::UnmanagedPolicy(_)
            | ActivePerturbation::ExecutorDescriptors(_)
            | ActivePerturbation::QueueDelayMaxMs(_)
            | ActivePerturbation::FaultSpec(_)
            | ActivePerturbation::SleepScaleFactor(_)
            | ActivePerturbation::SleepScaleSite(_) => "none".to_string(),
            _ => "false".to_string(),
        }
    }

    fn fail_value(&self) -> String {
        match self {
            ActivePerturbation::ClockEpoch(e) => e.to_string(),
            ActivePerturbation::ClockEpochMs(ms) => ms.to_string(),
            ActivePerturbation::TestOrderSeed(s) => s.to_string(),
            ActivePerturbation::StepCostNs(ns) => ns.to_string(),
            ActivePerturbation::SleepJitterPct(pct) => pct.to_string(),
            ActivePerturbation::FaultInject(spec) => spec.clone(),
            ActivePerturbation::UnmanagedPolicy(p) => p.as_str().to_string(),
            ActivePerturbation::ExecutorDescriptors(path) => path.clone(),
            ActivePerturbation::QueueDelayMaxMs(ms) => ms.to_string(),
            ActivePerturbation::FaultSpec(rule) => rule.to_inline_string(),
            ActivePerturbation::SleepScaleFactor(val) => val.clone(),
            ActivePerturbation::SleepScaleSite(val) => val.clone(),
            _ => "true".to_string(),
        }
    }

    fn set_enabled(&self, req: &mut RunRequest, enabled: bool) {
        let p = &mut req.perturbations;
        match self {
            ActivePerturbation::ClockChaos => p.clock_chaos = enabled,
            ActivePerturbation::ClockEpoch(e) => p.clock_epoch = enabled.then_some(*e),
            ActivePerturbation::ClockEpochMs(ms) => p.clock_epoch_ms = enabled.then_some(*ms),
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
            ActivePerturbation::SqlRowShuffle => p.sql_row_shuffle = enabled,
            ActivePerturbation::DetectFsCaseMismatch => p.detect_fs_case_mismatch = enabled,
            ActivePerturbation::CheckObstructionFreedom => p.check_obstruction_freedom = enabled,
            ActivePerturbation::TzChaos => p.tz_chaos = enabled,
            ActivePerturbation::LocaleChaos => p.locale_chaos = enabled,
            ActivePerturbation::FsChaos => p.fs_chaos = enabled,
            ActivePerturbation::DnsChaos => p.dns_chaos = enabled,
            ActivePerturbation::NetRecord => p.net_record = enabled,
            ActivePerturbation::NetReplay => p.net_replay = enabled,
            ActivePerturbation::PropagateChildren => p.propagate_children = enabled,
            ActivePerturbation::SleepScaleFactor(val) => {
                p.sleep_scale_factor = enabled.then(|| val.clone());
            }
            ActivePerturbation::SleepScaleSite(val) => {
                p.sleep_scale_site = enabled.then(|| val.clone());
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

fn enumerate_active_perturbations_parts(
    p: &PerturbationConfig,
    fail_on_external_io: bool,
    fault_inject: &[String],
) -> Vec<ActivePerturbation> {
    // Exhaustive destructuring guarantees any field added to PerturbationConfig must be classified.
    let PerturbationConfig {
        target_kind: _, // launch metadata, not a perturbation
        preempt_on: _,  // launch metadata, not a perturbation
        clock_chaos,
        clock_epoch,
        clock_epoch_ms,
        listdir_shuffle,
        hermetic_fs,
        fail_on_unhermetic_fs,
        scrub_env,
        gc_chaos,
        test_order_seed,
        check_state_leak,
        detect_subprocess,
        detect_lock_cycles,
        detect_races,
        check_resource_leaks,
        cancel_chaos,
        seed_entropy,
        spurious_wakeups,
        stale_reads,
        timeout_chaos,
        interrupt_chaos,
        collection_shuffle,
        check_static_mutation,
        detect_port_leaks,
        detect_check_then_act,
        detect_fragile_asserts,
        shuffle_classpath,
        step_cost_ns,
        sleep_jitter_pct,
        fail_on_unmanaged,
        unmanaged_policy,
        ref executor_descriptors,
        queue_delay_max_ms,
        ref fault_specs,
        sql_row_shuffle,
        detect_fs_case_mismatch,
        check_obstruction_freedom,
        tz_chaos,
        locale_chaos,
        fs_chaos,
        dns_chaos,
        net_record,
        net_replay,
        propagate_children,
        ref sleep_scale_factor,
        ref sleep_scale_site,
        calibration: _, // record-only scheduler calibration, not a perturbation
    } = *p;

    let mut active = Vec::new();
    let bool_fields = [
        (clock_chaos, ActivePerturbation::ClockChaos),
        (listdir_shuffle, ActivePerturbation::ListdirShuffle),
        (hermetic_fs, ActivePerturbation::HermeticFs),
        (
            fail_on_unhermetic_fs,
            ActivePerturbation::FailOnUnhermeticFs,
        ),
        (scrub_env, ActivePerturbation::ScrubEnv),
        (gc_chaos, ActivePerturbation::GcChaos),
        (check_state_leak, ActivePerturbation::CheckStateLeak),
        (detect_subprocess, ActivePerturbation::DetectSubprocess),
        (detect_lock_cycles, ActivePerturbation::DetectLockCycles),
        (detect_races, ActivePerturbation::DetectRaces),
        (check_resource_leaks, ActivePerturbation::CheckResourceLeaks),
        (cancel_chaos, ActivePerturbation::CancelChaos),
        (seed_entropy, ActivePerturbation::SeedEntropy),
        (spurious_wakeups, ActivePerturbation::SpuriousWakeups),
        (stale_reads, ActivePerturbation::StaleReads),
        (timeout_chaos, ActivePerturbation::TimeoutChaos),
        (interrupt_chaos, ActivePerturbation::InterruptChaos),
        (collection_shuffle, ActivePerturbation::CollectionShuffle),
        (
            check_static_mutation,
            ActivePerturbation::CheckStaticMutation,
        ),
        (detect_port_leaks, ActivePerturbation::DetectPortLeaks),
        (
            detect_check_then_act,
            ActivePerturbation::DetectCheckThenAct,
        ),
        (
            detect_fragile_asserts,
            ActivePerturbation::DetectFragileAsserts,
        ),
        (shuffle_classpath, ActivePerturbation::ShuffleClasspath),
        (fail_on_unmanaged, ActivePerturbation::FailOnUnmanaged),
        (fail_on_external_io, ActivePerturbation::FailOnExternalIo),
        (sql_row_shuffle, ActivePerturbation::SqlRowShuffle),
        (
            detect_fs_case_mismatch,
            ActivePerturbation::DetectFsCaseMismatch,
        ),
        (
            check_obstruction_freedom,
            ActivePerturbation::CheckObstructionFreedom,
        ),
        (tz_chaos, ActivePerturbation::TzChaos),
        (locale_chaos, ActivePerturbation::LocaleChaos),
        (fs_chaos, ActivePerturbation::FsChaos),
        (dns_chaos, ActivePerturbation::DnsChaos),
        (net_record, ActivePerturbation::NetRecord),
        (net_replay, ActivePerturbation::NetReplay),
        (propagate_children, ActivePerturbation::PropagateChildren),
    ];
    for (is_on, variant) in bool_fields {
        if is_on {
            active.push(variant);
        }
    }
    if let Some(e) = clock_epoch {
        active.push(ActivePerturbation::ClockEpoch(e));
    }
    if let Some(ms) = clock_epoch_ms {
        active.push(ActivePerturbation::ClockEpochMs(ms));
    }
    if let Some(s) = test_order_seed {
        active.push(ActivePerturbation::TestOrderSeed(s));
    }
    if let Some(ns) = step_cost_ns {
        active.push(ActivePerturbation::StepCostNs(ns));
    }
    if let Some(pct) = sleep_jitter_pct {
        active.push(ActivePerturbation::SleepJitterPct(pct));
    }
    for spec in fault_inject {
        active.push(ActivePerturbation::FaultInject(spec.clone()));
    }
    if let Some(policy) = unmanaged_policy {
        active.push(ActivePerturbation::UnmanagedPolicy(policy));
    }
    if let Some(ref path) = executor_descriptors {
        active.push(ActivePerturbation::ExecutorDescriptors(path.clone()));
    }
    if let Some(ms) = queue_delay_max_ms {
        active.push(ActivePerturbation::QueueDelayMaxMs(ms));
    }
    for rule in fault_specs {
        active.push(ActivePerturbation::FaultSpec(rule.clone()));
    }
    if let Some(ref factor) = sleep_scale_factor {
        active.push(ActivePerturbation::SleepScaleFactor(factor.clone()));
    }
    if let Some(ref site) = sleep_scale_site {
        active.push(ActivePerturbation::SleepScaleSite(site.clone()));
    }
    active
}

fn enumerate_active_perturbations(rec: &RunRecord) -> Vec<ActivePerturbation> {
    let mut active = enumerate_active_perturbations_parts(
        &rec.perturbations,
        rec.fail_on_external_io,
        &rec.fault_inject,
    );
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

fn enumerate_active_perturbations_for_request(req: &RunRequest) -> Vec<ActivePerturbation> {
    enumerate_active_perturbations_parts(
        &req.perturbations,
        req.fail_on_external_io,
        &req.fault_inject,
    )
}

/// If `req.timezone` / `req.locale` only came from resolving `tz_chaos`, `locale_chaos`, or
/// `clock_epoch == Dst` in `runner.rs`, revert them to defaults so toggling those flags off
/// actually reverts the effective zone/locale in `normalize_run_env_defaults`.
fn normalize_perturbation_chaos_zone_locale(req: &mut RunRequest) {
    if req.perturbations.tz_chaos
        && req.timezone
            == crate::prng::perturbation_caps::chaos_timezone_for_seed(req.seed)
    {
        req.timezone = DEFAULT_TIMEZONE.to_string();
    }
    if req.perturbations.locale_chaos
        && req.locale == crate::prng::perturbation_caps::chaos_locale_for_seed(req.seed)
    {
        req.locale = DEFAULT_LOCALE.to_string();
    }
    if req.perturbations.clock_epoch == Some(ClockEpoch::Dst)
        && req.timezone == crate::prng::perturbation_caps::DST_TIMEZONE
    {
        req.timezone = DEFAULT_TIMEZONE.to_string();
    }
}

/// One run configuration of a single-factor contrast: the request and the environment overlay it
/// is launched with (empty for perturbation factors).
#[derive(Clone, Debug)]
struct ContrastSpec {
    req: RunRequest,
    env: Vec<(String, String)>,
}

/// Names of the factor-relevant fields in which `a` and `b` differ: `seed`, every differing
/// `PerturbationConfig` key (camelCase, as serialized), `failOnExternalIo`, `faultInject`,
/// `timezone`, `locale`, `virtualCpus`, and `env:<NAME>` for every differing overlay variable.
fn factor_contrast_fields(a: &ContrastSpec, b: &ContrastSpec) -> Vec<String> {
    let mut out = Vec::new();
    if a.req.seed != b.req.seed {
        out.push("seed".to_string());
    }
    let pa = serde_json::to_value(&a.req.perturbations).unwrap_or(serde_json::Value::Null);
    let pb = serde_json::to_value(&b.req.perturbations).unwrap_or(serde_json::Value::Null);
    match (pa.as_object(), pb.as_object()) {
        (Some(ma), Some(mb)) => {
            let keys: BTreeSet<&String> = ma.keys().chain(mb.keys()).collect();
            for key in keys {
                if ma.get(key) != mb.get(key) {
                    out.push(key.clone());
                }
            }
        }
        _ => {
            if a.req.perturbations != b.req.perturbations {
                out.push("perturbations".to_string());
            }
        }
    }
    if a.req.fail_on_external_io != b.req.fail_on_external_io {
        out.push("failOnExternalIo".to_string());
    }
    if a.req.fault_inject != b.req.fault_inject {
        out.push("faultInject".to_string());
    }
    if a.req.timezone != b.req.timezone {
        out.push("timezone".to_string());
    }
    if a.req.locale != b.req.locale {
        out.push("locale".to_string());
    }
    if a.req.virtual_cpus != b.req.virtual_cpus {
        out.push("virtualCpus".to_string());
    }
    let env_a: BTreeMap<&str, &str> = a.env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let env_b: BTreeMap<&str, &str> = b.env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let env_keys: BTreeSet<&str> = env_a.keys().chain(env_b.keys()).copied().collect();
    for key in env_keys {
        if env_a.get(key) != env_b.get(key) {
            out.push(format!("env:{key}"));
        }
    }
    out
}

/// A candidate factor A of a single-factor proof, with the two runs it adds to FULL and CLEAN.
struct FactorCandidate {
    /// The [`factor_contrast_fields`] name of A.
    field: String,
    /// Overlay variables that only carry A's value (allowed beside `field` as `env:<NAME>`).
    env_keys: Vec<String>,
    /// FULL with only A at its pass value.
    full_minus: ContrastSpec,
    /// CLEAN with only A at its fail value.
    clean_plus: ContrastSpec,
}

/// `diff` (from [`factor_contrast_fields`]) names `cand.field` and nothing but A's own overlay keys.
fn is_single_factor_contrast(diff: &[String], cand: &FactorCandidate) -> bool {
    diff.iter().any(|f| *f == cand.field)
        && diff.iter().all(|f| {
            *f == cand.field
                || f
                    .strip_prefix("env:")
                    .is_some_and(|k| cand.env_keys.iter().any(|e| e == k))
        })
}

/// The four runs a single-factor verdict rests on (two of them the same runs when one factor is active).
struct FactorWitness {
    candidate: usize,
    full: RunRecord,
    full_minus: RunRecord,
    clean: RunRecord,
    clean_plus: RunRecord,
    single_active: bool,
}

enum FactorSearchOutcome {
    Witness(Box<FactorWitness>),
    Inconclusive {
        cause_kind: String,
        explanation: String,
    },
}

/// Run `spec` with `adapter`, through an [`EnvOverlayAdapter`] when it carries overlay variables.
fn execute_contrast_spec(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    spec: &ContrastSpec,
) -> Result<RunRecord> {
    if spec.env.is_empty() {
        execute_single_run(store, adapter, &spec.req)
    } else {
        let overlay = EnvOverlayAdapter {
            inner: adapter,
            env_overrides: spec.env.clone(),
        };
        execute_single_run(store, &overlay, &spec.req)
    }
}

/// Cold replay of `rec` under the configuration it was executed with
/// ([`replay_run_and_verify_counted`]: the replay enters `outcome_breakdown`).
fn replay_contrast_run(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    rec: &RunRecord,
    spec: &ContrastSpec,
    probes_executed: &mut usize,
    guard: &ProveProbeGuard<'_>,
    outcome_breakdown: &mut OutcomeBreakdown,
) -> Result<bool> {
    if spec.env.is_empty() {
        replay_run_and_verify_counted(
            store,
            adapter,
            rec,
            &spec.req,
            probes_executed,
            Some(guard),
            outcome_breakdown,
        )
    } else {
        let overlay = EnvOverlayAdapter {
            inner: adapter,
            env_overrides: spec.env.clone(),
        };
        replay_run_and_verify_counted(
            store,
            &overlay,
            rec,
            &spec.req,
            probes_executed,
            Some(guard),
            outcome_breakdown,
        )
    }
}

/// Execute one contrast run: counted, tracked by the guard, and entered in `outcome_breakdown` once.
fn run_contrast_probe(
    spec: &ContrastSpec,
    execute: &mut dyn FnMut(&ContrastSpec) -> Result<RunRecord>,
    guard: &ProveProbeGuard<'_>,
    outcome_breakdown: &mut OutcomeBreakdown,
    probes_executed: &mut usize,
) -> Result<RunRecord> {
    *probes_executed += 1;
    let rec = execute(spec)?;
    guard.track(rec.run_id.clone());
    outcome_breakdown.add_outcome(classify_outcome(&rec));
    Ok(rec)
}

/// Search `candidates` for a factor A with two single-field contrasts against the original failure:
/// necessity (FULL, re-executed, fails the same way; FULL minus A is an eligible pass) and
/// sufficiency (CLEAN is an eligible pass; CLEAN plus A fails the same way). FULL and CLEAN run
/// at most once; with one active factor they are the whole witness. A candidate starts only when
/// every run and replay it still needs fits in `config.max_probes`.
#[allow(clippy::too_many_arguments)]
fn search_single_factor_witness(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    fail_rec: &RunRecord,
    config: &ProveConfig,
    full: &ContrastSpec,
    clean: &ContrastSpec,
    candidates: &[FactorCandidate],
    execute: &mut dyn FnMut(&ContrastSpec) -> Result<RunRecord>,
    guard: &ProveProbeGuard<'_>,
    outcome_breakdown: &mut OutcomeBreakdown,
    probes_executed: &mut usize,
    no_witness_cause: &str,
) -> Result<FactorSearchOutcome> {
    use crate::evidence::{evidence_eligibility, is_evidence_eligible, EvidenceRole};
    let sig = config.expected_signature.as_ref();
    let mut full_rec: Option<RunRecord> = None;
    let mut clean_rec: Option<RunRecord> = None;
    let mut full_replayed: Option<bool> = None;
    let mut clean_replayed: Option<bool> = None;
    let mut rejections: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut budget_stopped = false;

    for (idx, cand) in candidates.iter().enumerate() {
        let necessity_diff = factor_contrast_fields(full, &cand.full_minus);
        let sufficiency_diff = factor_contrast_fields(clean, &cand.clean_plus);
        if !is_single_factor_contrast(&necessity_diff, cand)
            || !is_single_factor_contrast(&sufficiency_diff, cand)
        {
            return Ok(FactorSearchOutcome::Inconclusive {
                cause_kind: "twin_contrast_not_single_factor".to_string(),
                explanation: format!(
                    "Refusing to compare twins for factor '{}': the full configuration and full-minus-factor differ in [{}], the clean baseline and clean-plus-factor differ in [{}]; each pair must differ in that factor alone.",
                    cand.field,
                    necessity_diff.join(", "),
                    sufficiency_diff.join(", ")
                ),
            });
        }
        let single_active = factor_contrast_fields(&cand.full_minus, clean).is_empty()
            && factor_contrast_fields(&cand.clean_plus, full).is_empty();
        let needed = usize::from(full_rec.is_none())
            + usize::from(full_replayed.is_none())
            + usize::from(clean_rec.is_none())
            + usize::from(clean_replayed.is_none())
            + if single_active { 0 } else { 4 };
        if *probes_executed + needed > config.max_probes {
            budget_stopped = true;
            break;
        }

        if full_rec.is_none() {
            let rec = run_contrast_probe(full, execute, guard, outcome_breakdown, probes_executed)?;
            if !is_evidence_eligible(&rec, EvidenceRole::FailingTwin)
                || !is_same_failure(sig, fail_rec, &rec)
            {
                let reference = crate::evidence::FailureFingerprint::of(fail_rec)
                    .map(|f| f.describe())
                    .unwrap_or_else(|| "none".to_string());
                return Ok(FactorSearchOutcome::Inconclusive {
                    cause_kind: "original_not_reproduced".to_string(),
                    explanation: format!(
                        "Re-executing the original configuration of '{}' (every active factor, seed {}) did not reproduce its failure ({reference}): {}. No factor can be shown necessary for a failure the full configuration does not produce.",
                        fail_rec.run_id,
                        full.req.seed,
                        describe_fresh_run(&rec)
                    ),
                });
            }
            full_rec = Some(rec);
        }
        if clean_rec.is_none() {
            let rec = run_contrast_probe(clean, execute, guard, outcome_breakdown, probes_executed)?;
            if let Err(why) = evidence_eligibility(&rec, EvidenceRole::PassingTwin) {
                let cause_kind = if rec.status.is_pass() {
                    "clean_baseline_invalid"
                } else {
                    "baseline_also_fails"
                };
                return Ok(FactorSearchOutcome::Inconclusive {
                    cause_kind: cause_kind.to_string(),
                    explanation: format!(
                        "The clean baseline (every active factor reverted, seed {}) is not an evidence-eligible pass ({why}): {}. No single active factor can be shown sufficient.",
                        clean.req.seed,
                        describe_fresh_run(&rec)
                    ),
                });
            }
            clean_rec = Some(rec);
        }
        let (Some(full_run), Some(clean_run)) = (full_rec.as_ref(), clean_rec.as_ref()) else {
            bail!("internal error: full/clean contrast runs missing after execution");
        };

        let (minus_run, plus_run) = if single_active {
            (clean_run.clone(), full_run.clone())
        } else {
            let minus = run_contrast_probe(
                &cand.full_minus,
                execute,
                guard,
                outcome_breakdown,
                probes_executed,
            )?;
            if !is_evidence_eligible(&minus, EvidenceRole::PassingTwin) {
                let reason = if minus.status.is_pass() {
                    "full_minus_factor_invalid"
                } else {
                    "factor_not_necessary"
                };
                *rejections.entry(reason).or_default() += 1;
                guard.discard(&minus.run_id);
                continue;
            }
            let plus = run_contrast_probe(
                &cand.clean_plus,
                execute,
                guard,
                outcome_breakdown,
                probes_executed,
            )?;
            let plus_eligible = is_evidence_eligible(&plus, EvidenceRole::FailingTwin);
            if !plus_eligible || !is_same_failure(sig, fail_rec, &plus) {
                let reason = if plus.status.is_pass() {
                    "factor_not_sufficient"
                } else if plus_eligible {
                    "incidental_failure"
                } else {
                    "clean_plus_factor_invalid"
                };
                *rejections.entry(reason).or_default() += 1;
                guard.discard(&minus.run_id);
                guard.discard(&plus.run_id);
                continue;
            }
            (minus, plus)
        };

        if full_replayed.is_none() {
            full_replayed = Some(replay_contrast_run(
                store,
                adapter,
                full_run,
                full,
                probes_executed,
                guard,
                outcome_breakdown,
            )?);
        }
        if clean_replayed.is_none() {
            clean_replayed = Some(replay_contrast_run(
                store,
                adapter,
                clean_run,
                clean,
                probes_executed,
                guard,
                outcome_breakdown,
            )?);
        }
        if full_replayed != Some(true) || clean_replayed != Some(true) {
            return Ok(FactorSearchOutcome::Inconclusive {
                cause_kind: "non_deterministic_replay".to_string(),
                explanation: format!(
                    "The re-executed full configuration (run '{}', replay identical: {}) or the clean baseline (run '{}', replay identical: {}) did not replay identically, so neither contrast is reproducible evidence.",
                    full_run.run_id,
                    full_replayed == Some(true),
                    clean_run.run_id,
                    clean_replayed == Some(true)
                ),
            });
        }
        if !single_active {
            let minus_replayed = replay_contrast_run(
                store,
                adapter,
                &minus_run,
                &cand.full_minus,
                probes_executed,
                guard,
                outcome_breakdown,
            )?;
            let plus_replayed = replay_contrast_run(
                store,
                adapter,
                &plus_run,
                &cand.clean_plus,
                probes_executed,
                guard,
                outcome_breakdown,
            )?;
            if !minus_replayed || !plus_replayed {
                *rejections.entry("non_deterministic_replay").or_default() += 1;
                guard.discard(&minus_run.run_id);
                guard.discard(&plus_run.run_id);
                continue;
            }
        }

        for id in [
            &full_run.run_id,
            &clean_run.run_id,
            &minus_run.run_id,
            &plus_run.run_id,
        ] {
            guard.protect(id);
        }
        return Ok(FactorSearchOutcome::Witness(Box::new(FactorWitness {
            candidate: idx,
            full: full_run.clone(),
            full_minus: minus_run,
            clean: clean_run.clone(),
            clean_plus: plus_run,
            single_active,
        })));
    }

    let tally = rejections
        .iter()
        .map(|(reason, n)| format!("{reason}={n}"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut explanation = format!(
        "No single factor out of {} candidates was shown both necessary (the full configuration fails, the full configuration minus the factor passes) and sufficient (the clean baseline passes, the clean baseline plus the factor fails the same way) for '{}'.",
        candidates.len(),
        fail_rec.run_id
    );
    if !tally.is_empty() {
        explanation.push_str(&format!(" Rejected candidates: {tally}."));
    }
    let cause_kind = if budget_stopped {
        explanation.push_str(&format!(
            " Stopped after {} probes: the next candidate's runs and replays did not fit max_probes={}.",
            *probes_executed, config.max_probes
        ));
        "probe_budget_exhausted"
    } else {
        no_witness_cause
    };
    Ok(FactorSearchOutcome::Inconclusive {
        cause_kind: cause_kind.to_string(),
        explanation,
    })
}

fn merged_launch_policy_for_record(
    rec: &RunRecord,
    run_dir: Option<&Path>,
    adapter: &dyn WorkerAdapter,
) -> RecordedLaunchPolicy {
    let mut p = load_recorded_launch_policy(rec, run_dir);
    let ap = adapter.launch_policy_override();
    if ap.empty_home {
        p.empty_home = true;
        p.no_warm_pool = true;
    }
    if ap.empty_path {
        p.empty_path = true;
        p.no_warm_pool = true;
    }
    p
}

/// Overlay variables for the env dimensions `dims` at the values `req` carries, plus active
/// `empty_home` / `empty_path` launch-policy overrides, so every run of an env contrast is
/// launched with the overlay its own configuration implies.
fn env_dims_overlay_with_policy(
    req: &RunRequest,
    dims: &[EnvDimension],
    empty_home: bool,
    empty_path: bool,
) -> Vec<(String, String)> {
    let mut vars = Vec::new();
    for dim in dims {
        let current = match dim {
            EnvDimension::Timezone(_) => EnvFactorOverride {
                timezone: Some(req.timezone.clone()),
                ..Default::default()
            },
            EnvDimension::Locale(_) => EnvFactorOverride {
                locale: Some(req.locale.clone()),
                ..Default::default()
            },
            EnvDimension::VirtualCpus(_) => EnvFactorOverride {
                virtual_cpus: Some(req.virtual_cpus),
                ..Default::default()
            },
            EnvDimension::ListdirShuffle => EnvFactorOverride {
                listdir_shuffle: Some(req.perturbations.listdir_shuffle),
                ..Default::default()
            },
            EnvDimension::ScrubEnv => EnvFactorOverride {
                scrub_env: Some(req.perturbations.scrub_env),
                ..Default::default()
            },
            EnvDimension::EmptyHome => EnvFactorOverride {
                empty_home: Some(empty_home),
                ..Default::default()
            },
            EnvDimension::EmptyPath => EnvFactorOverride {
                empty_path: Some(empty_path),
                ..Default::default()
            },
        };
        vars.extend(current.effective_env_vars());
    }
    if empty_home && !vars.iter().any(|(k, _)| k == "HOME") {
        vars.push(("HOME".to_string(), String::new()));
    }
    if empty_path && !vars.iter().any(|(k, _)| k == "PATH") {
        vars.push(("PATH".to_string(), String::new()));
    }
    vars
}

/// Isolate the single active perturbation A that is both necessary (the original configuration,
/// re-executed, fails the same way and differs from a passing run in A alone) and sufficient (a
/// clean baseline passes and differs in A alone from a run that fails the same way).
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
    if let Some(proof) = signature_mismatch_proof(&fail_rec, config) {
        proof.write_proof_file(&proof_path)?;
        return Ok(proof);
    }

    let merged_launch_policy = merged_launch_policy_for_record(&fail_rec, Some(&fail_dir), adapter);
    let wrapped_adapter;
    let adapter: &dyn WorkerAdapter =
        if merged_launch_policy.empty_home || merged_launch_policy.empty_path {
            wrapped_adapter = LaunchPolicyRefAdapter::new(adapter, merged_launch_policy.clone());
            &wrapped_adapter
        } else {
            adapter
        };

    let guard = ProveProbeGuard::new(store, config, &[&fail_rec.run_id]);
    let mut outcome_breakdown = OutcomeBreakdown::default();
    outcome_breakdown.add_outcome(classify_outcome(&fail_rec));

    let mut full_req = build_request_from_record_with_dir(&fail_rec, config, Some(&fail_dir));
    full_req.seed = fail_rec.seed;
    normalize_perturbation_chaos_zone_locale(&mut full_req);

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
        .with_replay_metadata_and_policy(&full_req, Some(&fail_rec), Some(&merged_launch_policy))
        .with_signature_match(config.expected_signature.as_ref(), Some(&fail_rec));
        proof.outcome_breakdown = outcome_breakdown;
        proof.write_proof_file(&proof_path)?;
        return Ok(proof);
    }

    // CLEAN = FULL with every active factor reverted; everything else (target kind, preemption
    // points, non-factor perturbation settings) stays as the original ran it.
    let mut clean_req = full_req.clone();
    for pert in &active {
        pert.set_enabled(&mut clean_req, false);
    }
    let full = ContrastSpec {
        req: full_req.clone(),
        env: Vec::new(),
    };
    let clean = ContrastSpec {
        req: clean_req.clone(),
        env: Vec::new(),
    };
    let candidates: Vec<FactorCandidate> = active
        .iter()
        .map(|pert| {
            let mut minus = full_req.clone();
            pert.set_enabled(&mut minus, false);
            let mut plus = clean_req.clone();
            pert.set_enabled(&mut plus, true);
            FactorCandidate {
                field: pert.name().to_string(),
                env_keys: Vec::new(),
                full_minus: ContrastSpec {
                    req: minus,
                    env: Vec::new(),
                },
                clean_plus: ContrastSpec {
                    req: plus,
                    env: Vec::new(),
                },
            }
        })
        .collect();

    let warm_pool = create_warm_pool_with_options(
        adapter,
        &full_req,
        config.max_probes.max(2),
        config.jobs,
        config.no_warm_pool || merged_launch_policy.no_warm_pool,
        false,
    )?;
    let mut warm_run_idx = 0usize;
    let mut execute = |spec: &ContrastSpec| -> Result<RunRecord> {
        let rec = execute_run_with_optional_warm_pool(
            store,
            adapter,
            &spec.req,
            warm_run_idx,
            warm_pool.as_ref(),
        );
        warm_run_idx += 1;
        rec
    };

    let mut probes_executed = 0usize;
    let outcome = search_single_factor_witness(
        store,
        adapter,
        &fail_rec,
        config,
        &full,
        &clean,
        &candidates,
        &mut execute,
        &guard,
        &mut outcome_breakdown,
        &mut probes_executed,
        "no_single_perturbation_witness",
    )?;
    let w = match outcome {
        FactorSearchOutcome::Witness(w) => w,
        FactorSearchOutcome::Inconclusive {
            cause_kind,
            explanation,
        } => {
            let mut proof = build_inconclusive_proof(
                &cause_kind,
                explanation,
                Some(fail_rec.run_id.clone()),
                Some(fail_rec.target.clone()),
                Some(fail_rec.seed),
                probes_executed,
            )
            .with_replay_metadata_and_policy(&full_req, Some(&fail_rec), Some(&merged_launch_policy))
            .with_signature_match(config.expected_signature.as_ref(), Some(&fail_rec));
            proof.outcome_breakdown = outcome_breakdown;
            proof.write_proof_file(&proof_path)?;
            return Ok(proof);
        }
    };

    let pert = &active[w.candidate];
    let pass_events = read_events_or_empty(&store.root().join(&w.full_minus.run_id))?;
    let fail_events = read_events_or_empty(&store.root().join(&w.full.run_id))?;
    let (common_prefix_steps, minimal_events_diff) =
        build_minimal_events_diff(&pass_events, &fail_events, 1);

    let name = pert.name().to_string();
    let pass_value = pert.pass_value();
    let fail_value = pert.fail_value();
    let fingerprint = crate::evidence::FailureFingerprint::of(&w.full)
        .map(|f| f.describe())
        .unwrap_or_default();
    let explanation = if w.single_active {
        format!(
            "Perturbation '{name}={fail_value}' is necessary and sufficient for '{}' ({fingerprint}): it is the only active factor; the original configuration re-executed (run '{}') fails the same way and the same configuration with only '{name}' disabled (run '{}') passes. Both runs differ in '{name}' alone and replayed identically.",
            w.full.status, w.full.run_id, w.full_minus.run_id
        )
    } else {
        format!(
            "Perturbation '{name}={fail_value}' is necessary and sufficient for '{}' ({fingerprint}). Necessity: the original configuration re-executed (run '{}') fails the same way and the same configuration with only '{name}' disabled (run '{}') passes. Sufficiency: the clean baseline with every active factor disabled (run '{}') passes and the same baseline with only '{name}={fail_value}' enabled (run '{}') fails the same way. Each pair differs in '{name}' alone; all four runs replayed identically.",
            w.full.status, w.full.run_id, w.full_minus.run_id, w.clean.run_id, w.clean_plus.run_id
        )
    };

    let mut proof = CausalProof {
        schema_version: PROOF_SCHEMA_VERSION.to_string(),
        verdict: ProofVerdict::ProvenPerturbationCausal,
        cause_kind: "single_perturbation".to_string(),
        common_prefix_steps,
        minimal_diff_size: 1,
        pivot: None,
        flipped_order: None,
        minimal_events_diff,
        pass_twin: Some(TwinRunSummary::from_record(&w.full_minus)),
        fail_twin: Some(TwinRunSummary::from_record(&w.full)),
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
    .with_replay_metadata_and_policy(&full_req, Some(&fail_rec), Some(&merged_launch_policy))
    .with_signature_match(config.expected_signature.as_ref(), Some(&fail_rec));
    if !w.single_active {
        if let Some(ref mut rc) = proof.replay_config {
            rc.sufficiency_pass_twin = Some(TwinRunSummary::from_record(&w.clean));
            rc.sufficiency_fail_twin = Some(TwinRunSummary::from_record(&w.clean_plus));
        }
    }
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
    pub empty_home: Option<bool>,
    pub empty_path: Option<bool>,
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
        if self.empty_home == Some(true) && !has_key(&vars, "HOME") {
            vars.push(("HOME".to_string(), String::new()));
        }
        if self.empty_path == Some(true) && !has_key(&vars, "PATH") {
            vars.push(("PATH".to_string(), String::new()));
        }
        vars
    }
}

/// Run `base_req` with `override_cfg` and cold-replay it. The replay's outcome is recorded in
/// `outcome_breakdown`; the caller records the run itself.
fn execute_and_replay_env_override_counted(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    base_req: &RunRequest,
    override_cfg: &EnvFactorOverride,
    probes_executed: &mut usize,
    guard: &ProveProbeGuard<'_>,
    outcome_breakdown: &mut OutcomeBreakdown,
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
    let replayed = replay_run_and_verify_counted(
        store,
        &overlay,
        &rec,
        &req,
        probes_executed,
        Some(guard),
        outcome_breakdown,
    )?;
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
    let (pass_rec, pass_replayed) = execute_and_replay_env_override_counted(
        store,
        adapter,
        baseline_req,
        &pass_override,
        &mut probes_executed,
        &guard,
        &mut outcome_breakdown,
    )?;
    outcome_breakdown.add_outcome(classify_outcome(&pass_rec));

    if !crate::evidence::is_evidence_eligible(&pass_rec, crate::evidence::EvidenceRole::PassingTwin) {
        guard.discard(&pass_rec.run_id);
        let mut proof = build_inconclusive_proof(
            if pass_rec.status.is_pass() {
                "clean_baseline_invalid"
            } else {
                "baseline_also_fails"
            },
            format!(
                "Baseline with {}='{}' is not an evidence-eligible pass ({}), so factor '{}' alone could not be proved causal.",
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

    let (fail_rec, fail_replayed) = execute_and_replay_env_override_counted(
        store,
        adapter,
        baseline_req,
        &fail_override,
        &mut probes_executed,
        &guard,
        &mut outcome_breakdown,
    )?;
    outcome_breakdown.add_outcome(classify_outcome(&fail_rec));

    // A configured expected signature is enforced on the failing side, not just annotated.
    if !crate::evidence::is_evidence_eligible(&fail_rec, crate::evidence::EvidenceRole::FailingTwin)
        || expected_signature_matches_run(config.expected_signature.as_ref(), &fail_rec)
            == Some(false)
    {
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
    EmptyHome,
    EmptyPath,
}

impl EnvDimension {
    fn name(&self) -> &'static str {
        match self {
            EnvDimension::Timezone(_) => "timezone",
            EnvDimension::Locale(_) => "locale",
            EnvDimension::VirtualCpus(_) => "virtualCpus",
            EnvDimension::ListdirShuffle => "listdirShuffle",
            EnvDimension::ScrubEnv => "scrubEnv",
            EnvDimension::EmptyHome => "empty_home",
            EnvDimension::EmptyPath => "empty_path",
        }
    }

    fn contrast_field(&self) -> &'static str {
        match self {
            EnvDimension::EmptyHome => "env:HOME",
            EnvDimension::EmptyPath => "env:PATH",
            _ => self.name(),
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
            EnvDimension::EmptyHome => (
                EnvFactorOverride {
                    value_label: "default".to_string(),
                    empty_home: Some(false),
                    ..Default::default()
                },
                EnvFactorOverride {
                    value_label: "<empty>".to_string(),
                    env_vars: vec![("HOME".to_string(), String::new())],
                    empty_home: Some(true),
                    ..Default::default()
                },
            ),
            EnvDimension::EmptyPath => (
                EnvFactorOverride {
                    value_label: "default".to_string(),
                    empty_path: Some(false),
                    ..Default::default()
                },
                EnvFactorOverride {
                    value_label: "<empty>".to_string(),
                    env_vars: vec![("PATH".to_string(), String::new())],
                    empty_path: Some(true),
                    ..Default::default()
                },
            ),
        }
    }
}

fn non_default_env_dimensions_with_policy(
    rec: &RunRecord,
    policy: &RecordedLaunchPolicy,
) -> Vec<EnvDimension> {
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
    if policy.empty_home {
        dims.push(EnvDimension::EmptyHome);
    }
    if policy.empty_path {
        dims.push(EnvDimension::EmptyPath);
    }
    dims
}

fn env_dimensions_of_request(req: &RunRequest) -> Vec<EnvDimension> {
    let mut dims = Vec::new();
    if !req.timezone.is_empty() && req.timezone != DEFAULT_TIMEZONE {
        dims.push(EnvDimension::Timezone(req.timezone.clone()));
    }
    if !req.locale.is_empty() && req.locale != DEFAULT_LOCALE {
        dims.push(EnvDimension::Locale(req.locale.clone()));
    }
    if req.virtual_cpus != 0 && req.virtual_cpus != DEFAULT_VIRTUAL_CPUS {
        dims.push(EnvDimension::VirtualCpus(req.virtual_cpus));
    }
    if req.perturbations.listdir_shuffle {
        dims.push(EnvDimension::ListdirShuffle);
    }
    if req.perturbations.scrub_env {
        dims.push(EnvDimension::ScrubEnv);
    }
    dims
}

fn merge_env_overrides(
    mut base: Vec<(String, String)>,
    extra: Vec<(String, String)>,
) -> Vec<(String, String)> {
    for (k, v) in extra {
        if let Some(existing) = base.iter_mut().find(|(ek, _)| *ek == k) {
            existing.1 = v;
        } else {
            base.push((k, v));
        }
    }
    base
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
    if let Some(proof) = signature_mismatch_proof(&fail_rec, config) {
        proof.write_proof_file(&proof_path)?;
        return Ok(proof);
    }

    let guard = ProveProbeGuard::new(store, config, &[&fail_rec.run_id]);
    let mut outcome_breakdown = OutcomeBreakdown::default();
    outcome_breakdown.add_outcome(classify_outcome(&fail_rec));

    let fail_policy = merged_launch_policy_for_record(&fail_rec, Some(&fail_dir), adapter);
    let full_req = build_request_from_record_with_dir(&fail_rec, config, Some(&fail_dir));
    let clean_req = clean_env_request(&full_req);
    let dims = non_default_env_dimensions_with_policy(&fail_rec, &fail_policy);
    let mut probes_executed = 0usize;

    if !dims.is_empty() {
        // Every run carries the overlay its own request implies, so FULL/CLEAN and their one-factor
        // variants differ in the factor's field and that factor's overlay variables only.
        let spec_for = |req: RunRequest, empty_home: bool, empty_path: bool| ContrastSpec {
            env: env_dims_overlay_with_policy(&req, &dims, empty_home, empty_path),
            req,
        };
        let full = spec_for(full_req.clone(), fail_policy.empty_home, fail_policy.empty_path);
        let clean = spec_for(clean_req.clone(), false, false);
        let candidates: Vec<FactorCandidate> = dims
            .iter()
            .map(|dim| {
                let (pass_ov, fail_ov) = dim.overrides();
                let mut minus = full_req.clone();
                pass_ov.apply_to_request(&mut minus);
                let minus_eh = !matches!(dim, EnvDimension::EmptyHome) && fail_policy.empty_home;
                let minus_ep = !matches!(dim, EnvDimension::EmptyPath) && fail_policy.empty_path;
                let mut plus = clean_req.clone();
                fail_ov.apply_to_request(&mut plus);
                let plus_eh = matches!(dim, EnvDimension::EmptyHome);
                let plus_ep = matches!(dim, EnvDimension::EmptyPath);
                FactorCandidate {
                    field: dim.contrast_field().to_string(),
                    env_keys: pass_ov
                        .effective_env_vars()
                        .into_iter()
                        .chain(fail_ov.effective_env_vars())
                        .map(|(k, _)| k)
                        .collect(),
                    full_minus: spec_for(minus, minus_eh, minus_ep),
                    clean_plus: spec_for(plus, plus_eh, plus_ep),
                }
            })
            .collect();
        let mut execute =
            |spec: &ContrastSpec| -> Result<RunRecord> { execute_contrast_spec(store, adapter, spec) };
        let outcome = search_single_factor_witness(
            store,
            adapter,
            &fail_rec,
            config,
            &full,
            &clean,
            &candidates,
            &mut execute,
            &guard,
            &mut outcome_breakdown,
            &mut probes_executed,
            "no_single_env_factor",
        )?;
        let w = match outcome {
            FactorSearchOutcome::Witness(w) => w,
            FactorSearchOutcome::Inconclusive {
                cause_kind,
                explanation,
            } => {
                let mut proof = build_inconclusive_proof(
                    &cause_kind,
                    explanation,
                    Some(fail_rec.run_id.clone()),
                    Some(fail_rec.target.clone()),
                    Some(fail_rec.seed),
                    probes_executed,
                )
                .with_replay_metadata_and_policy(&full_req, Some(&fail_rec), Some(&fail_policy))
                .with_signature_match(config.expected_signature.as_ref(), Some(&fail_rec));
                proof.outcome_breakdown = outcome_breakdown;
                proof.write_proof_file(&proof_path)?;
                return Ok(proof);
            }
        };

        let dim = &dims[w.candidate];
        let (pass_ov, fail_ov) = dim.overrides();
        let pass_events = read_events_or_empty(&store.root().join(&w.full_minus.run_id))?;
        let fail_events = read_events_or_empty(&store.root().join(&w.full.run_id))?;
        let (common_prefix_steps, minimal_events_diff) =
            build_minimal_events_diff(&pass_events, &fail_events, 1);

        let name = dim.name().to_string();
        let fail_label = &fail_ov.value_label;
        let pass_label = &pass_ov.value_label;
        let sufficiency = if w.single_active {
            "it is the only non-default environment factor, so these two runs are also the clean baseline and the clean baseline plus the factor".to_string()
        } else {
            format!(
                "the default-environment baseline (run '{}') passes and the same baseline with only '{name}={fail_label}' (run '{}') fails the same way",
                w.clean.run_id, w.clean_plus.run_id
            )
        };
        let explanation = format!(
            "Environment factor '{name}={fail_label}' is necessary and sufficient for '{}'. Necessity: the original configuration re-executed (run '{}') fails the same way and the same configuration with only '{name}' reverted to '{pass_label}' (run '{}') passes. Sufficiency: {sufficiency}. Each pair differs in '{name}' alone and every run replayed identically.",
            w.full.status, w.full.run_id, w.full_minus.run_id
        );
        let mut proof = CausalProof {
            schema_version: PROOF_SCHEMA_VERSION.to_string(),
            verdict: ProofVerdict::ProvenInputCausal,
            cause_kind: "single_env_factor".to_string(),
            common_prefix_steps,
            minimal_diff_size: 1,
            pivot: None,
            flipped_order: None,
            minimal_events_diff,
            pass_twin: Some(TwinRunSummary::from_record(&w.full_minus)),
            fail_twin: Some(TwinRunSummary::from_record(&w.full)),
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
                pass_value: pass_ov.value_label.clone(),
                fail_value: fail_ov.value_label.clone(),
            }),
            build_evidence: None,
            probes_executed,
            outcome_breakdown,
            snapshot_stats: None,
            replay_target: None,
            replay_config: None,
            signature_matched: None,
        }
        .with_replay_metadata_and_policy(&full_req, Some(&fail_rec), Some(&fail_policy))
        .with_signature_match(config.expected_signature.as_ref(), Some(&fail_rec));
        if !w.single_active {
            if let Some(ref mut rc) = proof.replay_config {
                rc.sufficiency_pass_twin = Some(TwinRunSummary::from_record(&w.clean));
                rc.sufficiency_fail_twin = Some(TwinRunSummary::from_record(&w.clean_plus));
            }
        }
        proof.write_proof_file(&proof_path)?;
        return Ok(proof);
    } else if probes_executed < config.max_probes {
        let sweep = execute_sweep_env(store, adapter, &clean_req, None, false)?;
        probes_executed += 1 + sweep.factors_tested.len();
        let flipping = sweep.flipping_factors.clone();
        for id in &sweep.retained_run_ids {
            guard.track_and_discard(id.clone());
        }

        if sweep.baseline_outcome == Some(OutcomeClass::TargetPass) {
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
                            empty_home: Some(false),
                            ..Default::default()
                        },
                        EnvFactorOverride {
                            value_label: "<empty>".to_string(),
                            env_vars: vec![("HOME".to_string(), String::new())],
                            empty_home: Some(true),
                            ..Default::default()
                        },
                    ),
                    EnvFactorKind::EmptyPath => (
                        EnvFactorOverride {
                            value_label: "default".to_string(),
                            empty_path: Some(false),
                            ..Default::default()
                        },
                        EnvFactorOverride {
                            value_label: "<empty>".to_string(),
                            env_vars: vec![("PATH".to_string(), String::new())],
                            empty_path: Some(true),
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
                probes_executed = proof.probes_executed;
                // The sweep factor explains this run only if it produces this run's failure.
                let same_failure = proof
                    .fail_twin
                    .as_ref()
                    .and_then(|t| store.read_run_record(&t.run_id).ok())
                    .is_some_and(|(twin, _)| {
                        is_same_failure(config.expected_signature.as_ref(), &fail_rec, &twin)
                    });
                if proof.verdict == ProofVerdict::ProvenInputCausal && !same_failure {
                    for twin in [proof.pass_twin.as_ref(), proof.fail_twin.as_ref()]
                        .into_iter()
                        .flatten()
                    {
                        let _ = store.delete_run(&twin.run_id);
                    }
                    continue;
                }
                if proof.verdict == ProofVerdict::ProvenInputCausal {
                    proof.original_run_id = Some(fail_rec.run_id.clone());
                    proof.outcome_breakdown.add_outcome(classify_outcome(&fail_rec));
                    let proof = proof
                        .with_replay_metadata_and_policy(&full_req, Some(&fail_rec), Some(&fail_policy))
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
    .with_replay_metadata_and_policy(&full_req, Some(&fail_rec), Some(&fail_policy))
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

fn missing_expected_outputs(eval: &TaskOrderEval, expected_files: &[String]) -> Vec<String> {
    let mut missing = BTreeSet::new();
    for file in expected_files {
        if eval
            .output_hashes
            .get(file)
            .is_none_or(|hash| hash.trim().is_empty() || hash == "missing")
        {
            missing.insert(file.clone());
        }
    }
    for (file, hash) in &eval.output_hashes {
        if hash.trim().is_empty() || hash == "missing" {
            missing.insert(file.clone());
        }
    }
    missing.into_iter().collect()
}

fn infer_cc_from_gradle_args(gradle_args: &[String]) -> Option<bool> {
    if gradle_args.iter().any(|a| a == "--no-configuration-cache") {
        Some(false)
    } else if gradle_args.iter().any(|a| a == "--configuration-cache") {
        Some(true)
    } else {
        None
    }
}

/// Isolate and verify a single adjacent task swap `(TaskA, TaskB)` from `(passing_order, failing_order)`
/// using a custom task-order evaluator (`PROVEN_BUILD_CAUSAL`, `PROVEN_DETERMINISTIC`, or `INCONCLUSIVE`).
pub fn prove_build_causation_with_eval<F>(
    passing_order: &[String],
    failing_order: &[String],
    cfg: &ProveBuildConfig,
    eval: F,
) -> Result<CausalProof>
where
    F: FnMut(&[String]) -> Result<TaskOrderEval>,
{
    let eval = std::cell::RefCell::new(eval);
    let cc = infer_cc_from_gradle_args(&cfg.gradle_args);
    prove_build_causation_with_eval_verify_and_cc(
        passing_order,
        failing_order,
        cfg,
        |order| (*eval.borrow_mut())(order),
        |order| (*eval.borrow_mut())(order),
        &|| cc,
    )
}

/// Like [`prove_build_causation_with_eval`], but the final confirmations (pass/fail twins, and the
/// re-check of a failing "passing" order) go through `verify` instead of the discovery `eval`, so
/// an accelerated discovery evaluator never confirms its own evidence.
fn prove_build_causation_with_eval_and_verify<F, V>(
    passing_order: &[String],
    failing_order: &[String],
    cfg: &ProveBuildConfig,
    eval: F,
    verify: V,
) -> Result<CausalProof>
where
    F: FnMut(&[String]) -> Result<TaskOrderEval>,
    V: FnMut(&[String]) -> Result<TaskOrderEval>,
{
    let cc = infer_cc_from_gradle_args(&cfg.gradle_args);
    prove_build_causation_with_eval_verify_and_cc(
        passing_order,
        failing_order,
        cfg,
        eval,
        verify,
        &|| cc,
    )
}

fn prove_build_causation_with_eval_verify_and_cc<F, V>(
    passing_order: &[String],
    failing_order: &[String],
    cfg: &ProveBuildConfig,
    mut eval: F,
    mut verify: V,
    get_cc: &dyn Fn() -> Option<bool>,
) -> Result<CausalProof>
where
    F: FnMut(&[String]) -> Result<TaskOrderEval>,
    V: FnMut(&[String]) -> Result<TaskOrderEval>,
{
    let bisect_outcome = bisect_task_order_with_eval_and_outcome(
        passing_order,
        failing_order,
        cfg.max_probes.max(1),
        &mut eval,
    )?;
    let report = bisect_outcome.report;
    let discovery_outcome = bisect_outcome.discovery_outcome;
    if bisect_outcome.signal_terminated {
        let proof = build_inconclusive_proof(
            "interrupted_by_signal",
            report.diagnosis,
            None,
            (!cfg.tasks.is_empty()).then(|| cfg.tasks.join(" ")),
            cfg.task_order_seed,
            report.runs_executed,
        );
        persist_if_requested(&proof, cfg.out_path.as_deref())?;
        return Ok(proof);
    }

    let make_signal_proof = |sig_err: &GradleSignalTerminated, probes: usize| -> Result<CausalProof> {
        let proof = build_inconclusive_proof(
            "interrupted_by_signal",
            sig_err.summary(),
            None,
            (!cfg.tasks.is_empty()).then(|| cfg.tasks.join(" ")),
            cfg.task_order_seed,
            probes,
        );
        persist_if_requested(&proof, cfg.out_path.as_deref())?;
        Ok(proof)
    };

    match report.status.as_str() {
        "both_orders_failed" | "passing_order_failed" | "baseline_failed" => {
            if report.passing_order == report.failing_order {
                let proof = build_inconclusive_proof(
                    "no_conflict",
                    "Passing and failing task orders are identical; two distinct orders are required to establish deterministic build failure.".to_string(),
                    None,
                    (!cfg.tasks.is_empty()).then(|| cfg.tasks.join(" ")),
                    cfg.task_order_seed,
                    report.runs_executed,
                );
                persist_if_requested(&proof, cfg.out_path.as_deref())?;
                return Ok(proof);
            }
            let mut probes = report.runs_executed;
            let mut recheck_a = match verify(&report.passing_order) {
                Ok(ev) => {
                    probes += 1;
                    ev
                }
                Err(err) => {
                    if let Some(sig_err) = err.downcast_ref::<GradleSignalTerminated>() {
                        return make_signal_proof(sig_err, probes);
                    }
                    return Err(err);
                }
            };
            let cc_a = get_cc();
            let mut recheck_b = match verify(&report.failing_order) {
                Ok(ev) => {
                    probes += 1;
                    ev
                }
                Err(err) => {
                    if let Some(sig_err) = err.downcast_ref::<GradleSignalTerminated>() {
                        return make_signal_proof(sig_err, probes);
                    }
                    return Err(err);
                }
            };
            let cc_b = get_cc();
            // If either witness triggered CC fallback, re-evaluate both under the fallback mode
            // so the proof never mixes CC-on and CC-off across the two distinct orders.
            if cc_a != cc_b {
                recheck_a = match verify(&report.passing_order) {
                    Ok(ev) => {
                        probes += 1;
                        ev
                    }
                    Err(err) => {
                        if let Some(sig_err) = err.downcast_ref::<GradleSignalTerminated>() {
                            return make_signal_proof(sig_err, probes);
                        }
                        return Err(err);
                    }
                };
                recheck_b = match verify(&report.failing_order) {
                    Ok(ev) => {
                        probes += 1;
                        ev
                    }
                    Err(err) => {
                        if let Some(sig_err) = err.downcast_ref::<GradleSignalTerminated>() {
                            return make_signal_proof(sig_err, probes);
                        }
                        return Err(err);
                    }
                };
            }
            let orig_fail_eval = report.failure_excerpt.as_deref().map(|ex| TaskOrderEval {
                passed: false,
                output_hashes: BTreeMap::new(),
                excerpt: ex.to_string(),
            });
            let matches_orig = orig_fail_eval
                .as_ref()
                .is_none_or(|orig| build_failure_identity_matches(orig, &recheck_a));
            if !recheck_a.passed
                && !recheck_b.passed
                && build_failure_identity_matches(&recheck_a, &recheck_b)
                && matches_orig
            {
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
                        "Both distinct task orders ([{}] and [{}]) failed deterministically with matching failure identity ({}), indicating a task-order-independent build failure.",
                        report.passing_order.join(", "),
                        report.failing_order.join(", "),
                        recheck_a.excerpt.trim()
                    ),
                    original_run_id: None,
                    target: (!cfg.tasks.is_empty()).then(|| cfg.tasks.join(" ")),
                    seed: cfg.task_order_seed,
                    factor: None,
                    build_evidence: Some(BuildCausalEvidence {
                        gradle_args: cfg.gradle_args.clone(),
                        configuration_cache_enabled: get_cc(),
                        project_dir: cfg.project_dir.clone(),
                        tasks: cfg.tasks.clone(),
                        pass_order: Vec::new(),
                        fail_order: report.failing_order,
                        second_fail_order: report.passing_order,
                        swapped_pair: (String::new(), String::new()),
                        kotlin_fix: String::new(),
                        groovy_fix: String::new(),
                        inputs_fix: String::new(),
                        pass_output_hashes: BTreeMap::new(),
                        fail_output_hashes: recheck_b.output_hashes,
                        divergent_output_paths: Vec::new(),
                        failure_excerpt: (!recheck_b.excerpt.trim().is_empty())
                            .then(|| recheck_b.excerpt.trim().to_string())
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
            let (cause_kind, explanation) = if !recheck_a.passed && !recheck_b.passed {
                if !has_substantive_build_failure_identity(&recheck_a.excerpt)
                    || !has_substantive_build_failure_identity(&recheck_b.excerpt)
                    || orig_fail_eval
                        .as_ref()
                        .is_some_and(|orig| !has_substantive_build_failure_identity(&orig.excerpt))
                {
                    (
                        "insufficient_failure_identity",
                        "Both distinct task orders failed, but substantive failure identity could not be established (empty or Gradle boilerplate-only output); cannot conclude a deterministic build failure.".to_string(),
                    )
                } else {
                    (
                        "different_failures",
                        "Both distinct task orders failed on re-evaluation, but with different failure identities; cannot conclude a deterministic build failure.".to_string(),
                    )
                }
            } else {
                (
                    "non_deterministic_build",
                    "At least one task order passed on re-evaluation; build failure is not deterministic.".to_string(),
                )
            };
            let proof = build_inconclusive_proof(
                cause_kind,
                explanation,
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
            let mut probes = report.runs_executed;
            let mut verify_witness = |order: &[String]| -> Result<std::result::Result<TaskOrderEval, CausalProof>> {
                match verify(order) {
                    Ok(ev) => {
                        probes += 1;
                        Ok(Ok(ev))
                    }
                    Err(err) => {
                        if let Some(sig_err) = err.downcast_ref::<GradleSignalTerminated>() {
                            Ok(Err(make_signal_proof(sig_err, probes)?))
                        } else {
                            Err(err)
                        }
                    }
                }
            };
            let mut p1 = match verify_witness(&order_pass)? {
                Ok(ev) => ev,
                Err(proof) => return Ok(proof),
            };
            let cc_p1 = get_cc();
            let mut p2 = match verify_witness(&order_pass)? {
                Ok(ev) => ev,
                Err(proof) => return Ok(proof),
            };
            let cc_p2 = get_cc();
            let mut f1 = match verify_witness(&order_fail)? {
                Ok(ev) => ev,
                Err(proof) => return Ok(proof),
            };
            let cc_f1 = get_cc();
            let mut f2 = match verify_witness(&order_fail)? {
                Ok(ev) => ev,
                Err(proof) => return Ok(proof),
            };
            let cc_f2 = get_cc();
            // If either twin triggered CC fallback during confirmation, re-evaluate all four
            // confirmation runs under the fallback mode so both twins share one CC mode.
            if cc_p1 != cc_f2 || cc_p2 != cc_f2 || cc_f1 != cc_f2 {
                p1 = match verify_witness(&order_pass)? {
                    Ok(ev) => ev,
                    Err(proof) => return Ok(proof),
                };
                p2 = match verify_witness(&order_pass)? {
                    Ok(ev) => ev,
                    Err(proof) => return Ok(proof),
                };
                f1 = match verify_witness(&order_fail)? {
                    Ok(ev) => ev,
                    Err(proof) => return Ok(proof),
                };
                f2 = match verify_witness(&order_fail)? {
                    Ok(ev) => ev,
                    Err(proof) => return Ok(proof),
                };
            }

            let pass_missing: Vec<String> = missing_expected_outputs(&p1, &cfg.output_files)
                .into_iter()
                .chain(missing_expected_outputs(&p2, &cfg.output_files))
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let fail_missing: Vec<String> = missing_expected_outputs(&f1, &cfg.output_files)
                .into_iter()
                .chain(missing_expected_outputs(&f2, &cfg.output_files))
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();

            if !pass_missing.is_empty()
                && (!fail_missing.is_empty() || (f1.passed && f2.passed))
            {
                let all_missing: Vec<String> = pass_missing
                    .into_iter()
                    .chain(fail_missing)
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect();
                let proof = build_inconclusive_proof(
                    "missing_expected_outputs",
                    format!(
                        "Critical task swap ({task_a}, {task_b}) could not be confirmed because expected output file(s) were missing: {}.",
                        all_missing.join(", ")
                    ),
                    None,
                    (!cfg.tasks.is_empty()).then(|| cfg.tasks.join(" ")),
                    cfg.task_order_seed,
                    probes,
                );
                persist_if_requested(&proof, cfg.out_path.as_deref())?;
                return Ok(proof);
            }

            let discovery_kind = discovery_outcome.unwrap_or_else(|| {
                if report.failure_excerpt.is_some() {
                    BuildDiscoveryOutcomeKind::BuildFailure
                } else {
                    BuildDiscoveryOutcomeKind::OutputDivergence
                }
            });
            let orig_fail_eval = report.failure_excerpt.as_deref().map(|ex| TaskOrderEval {
                passed: false,
                output_hashes: BTreeMap::new(),
                excerpt: ex.to_string(),
            });
            let expected_divergent_paths = &report.divergent_output_paths;
            let f1_divergent_paths = if f1.passed {
                crate::bisect_tasks::divergent_output_paths(&p1.output_hashes, &f1.output_hashes)
            } else {
                Vec::new()
            };
            let f2_divergent_paths = if f2.passed {
                crate::bisect_tasks::divergent_output_paths(&p1.output_hashes, &f2.output_hashes)
            } else {
                Vec::new()
            };
            let pass_replayed_identical = p1.passed
                && p2.passed
                && p1.output_hashes == p2.output_hashes
                && pass_missing.is_empty();
            let matches_original_fail = match discovery_kind {
                BuildDiscoveryOutcomeKind::BuildFailure => {
                    orig_fail_eval.as_ref().is_some_and(|orig| {
                        !f1.passed
                            && !f2.passed
                            && build_failure_identity_matches(orig, &f1)
                            && build_failure_identity_matches(orig, &f2)
                    })
                }
                BuildDiscoveryOutcomeKind::OutputDivergence => {
                    f1.passed
                        && f2.passed
                        && !expected_divergent_paths.is_empty()
                        && f1_divergent_paths == *expected_divergent_paths
                        && f2_divergent_paths == *expected_divergent_paths
                }
            };
            let fail_replayed_identical = build_eval_diverges(&f1, &p1)
                && build_eval_diverges(&f2, &p1)
                && f1.passed == f2.passed
                && f1.output_hashes == f2.output_hashes
                && matches_original_fail;

            if !pass_replayed_identical || !fail_replayed_identical {
                let (cause_kind, explanation) = if pass_replayed_identical
                    && !f1.passed
                    && !f2.passed
                    && f1.output_hashes == f2.output_hashes
                    && discovery_kind == BuildDiscoveryOutcomeKind::BuildFailure
                    && (!build_failure_identity_matches(&f1, &f2)
                        || orig_fail_eval.as_ref().is_some_and(|orig| {
                            !build_failure_identity_matches(orig, &f1)
                                || !build_failure_identity_matches(orig, &f2)
                        })
                        || orig_fail_eval.is_none())
                {
                    (
                        "different_failures",
                        format!(
                            "Critical task swap ({task_a}, {task_b}) failed twice on the failing order, but with different, unexpected, or empty failure identities; cannot confirm deterministic failure replay."
                        ),
                    )
                } else if pass_replayed_identical
                    && discovery_kind == BuildDiscoveryOutcomeKind::BuildFailure
                    && f1.passed
                    && f2.passed
                    && build_eval_diverges(&f1, &p1)
                {
                    (
                        "different_failures",
                        format!(
                            "Critical task swap ({task_a}, {task_b}) diverged on output hashes during confirmation instead of reproducing the original build failure."
                        ),
                    )
                } else if pass_replayed_identical
                    && discovery_kind == BuildDiscoveryOutcomeKind::OutputDivergence
                    && !f1.passed
                    && !f2.passed
                {
                    (
                        "different_failures",
                        format!(
                            "Critical task swap ({task_a}, {task_b}) failed during confirmation instead of reproducing the original output-hash divergence."
                        ),
                    )
                } else if pass_replayed_identical
                    && discovery_kind == BuildDiscoveryOutcomeKind::OutputDivergence
                    && f1.passed
                    && f2.passed
                    && f1.output_hashes == f2.output_hashes
                    && build_eval_diverges(&f1, &p1)
                    && !expected_divergent_paths.is_empty()
                    && f1_divergent_paths != *expected_divergent_paths
                {
                    (
                        "different_failures",
                        format!(
                            "Critical task swap ({task_a}, {task_b}) diverged on different output path(s) [{}] during confirmation than the originally discovered divergence [{}].",
                            f1_divergent_paths.join(", "),
                            expected_divergent_paths.join(", ")
                        ),
                    )
                } else {
                    (
                        "non_deterministic_build",
                        format!(
                            "Critical task swap ({task_a}, {task_b}) did not reproduce deterministically across repeated verification builds."
                        ),
                    )
                };
                let proof = build_inconclusive_proof(
                    cause_kind,
                    explanation,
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
            let divergent_output_paths = if f1.passed {
                crate::bisect_tasks::divergent_output_paths(&p1.output_hashes, &f1.output_hashes)
            } else {
                Vec::new()
            };
            let shared_resource = if let Some(first_div) = divergent_output_paths.first() {
                first_div.clone()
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
                    gradle_args: cfg.gradle_args.clone(),
                    configuration_cache_enabled: get_cc(),
                    project_dir: cfg.project_dir.clone(),
                    tasks: if cfg.tasks.is_empty() {
                        order_pass.clone()
                    } else {
                        cfg.tasks.clone()
                    },
                    pass_order: order_pass,
                    fail_order: order_fail,
                    second_fail_order: Vec::new(),
                    swapped_pair: (task_a, task_b),
                    kotlin_fix: cp.kotlin_fix,
                    groovy_fix: cp.groovy_fix,
                    inputs_fix,
                    pass_output_hashes: p1.output_hashes,
                    fail_output_hashes: f1.output_hashes,
                    divergent_output_paths,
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
    eval: F,
) -> Result<(CausalProof, BuildSnapshotStats)>
where
    F: FnMut(&[String], bool) -> Result<TaskOrderEval>,
{
    let project_dir = Path::new(&cfg.project_dir);
    let stats = std::cell::RefCell::new(BuildSnapshotStats::default());
    let eval = std::cell::RefCell::new(eval);
    // Snapshots accelerate discovery (bisection) only; every final confirmation is an independent
    // cold unsplit run: clean build dir, full task list, one invocation, no prefix cache.
    let mut proof = prove_build_causation_with_eval_and_verify(
        passing_order,
        failing_order,
        cfg,
        |order| {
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
                &mut *stats.borrow_mut(),
                &req,
                |tasks_to_run, reset_clean_before_run| {
                    (*eval.borrow_mut())(tasks_to_run, reset_clean_before_run)
                },
            )
        },
        |order| {
            {
                let mut st = stats.borrow_mut();
                st.full_runs += 1;
                st.independent_confirmations += 1;
            }
            (*eval.borrow_mut())(order, true)
        },
    )?;
    let stats = stats.into_inner();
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
        let pinned_cc = std::cell::Cell::new(infer_cc_from_gradle_args(&eval_cfg.gradle_args));
        let eval = std::cell::RefCell::new(|order: &[String]| -> Result<TaskOrderEval> {
            let (ev, cc) = execute_gradle_task_order_with_cc_mode(
                project_dir,
                gradlew,
                bisect_cfg,
                order,
                pinned_cc.get(),
            )?;
            if let Some(mode) = cc {
                // Once CC fallback disables configuration cache, keep it pinned off across twins.
                if pinned_cc.get() != Some(false) {
                    pinned_cc.set(Some(mode));
                }
            }
            Ok(ev)
        });
        prove_build_causation_with_eval_verify_and_cc(
            passing_order,
            failing_order,
            eval_cfg,
            |order| (*eval.borrow_mut())(order),
            |order| (*eval.borrow_mut())(order),
            &|| pinned_cc.get(),
        )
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
        if let Some(ref mut be) = proof.build_evidence {
            if be.configuration_cache_enabled.is_none() {
                be.configuration_cache_enabled =
                    Some(bisect_cfg.gradle_args.iter().any(|a| a == "--configuration-cache")
                        && !bisect_cfg
                            .gradle_args
                            .iter()
                            .any(|a| a == "--no-configuration-cache"));
            }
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
        if let Some(ref mut be) = proof.build_evidence {
            if be.configuration_cache_enabled.is_none() {
                be.configuration_cache_enabled =
                    Some(bisect_cfg.gradle_args.iter().any(|a| a == "--configuration-cache")
                        && !bisect_cfg
                            .gradle_args
                            .iter()
                            .any(|a| a == "--no-configuration-cache"));
            }
        }
        Ok(proof)
    }
}

fn distinct_task_order(order: &[String]) -> Vec<String> {
    let mut alt = order.to_vec();
    alt.reverse();
    if alt != order {
        return alt;
    }
    for shift in 1..order.len() {
        let mut rotated = order.to_vec();
        rotated.rotate_left(shift);
        if rotated != order {
            return rotated;
        }
    }
    order.to_vec()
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
    let gradlew = validate_real_gradle_project_dir(&project_dir)?;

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
        let mut targeted_probes = 0usize;
        for (writer, reader) in resolve_targeted_pairs(&raw_pairs, &known_tasks) {
            let order_wr = vec![writer.clone(), reader.clone()];
            let order_rw = vec![reader, writer];
            let eval_order = |ord: &[String]| {
                if cfg.snapshot.mode == crate::snapshot::SnapshotMode::None {
                    execute_gradle_task_order_with_cc_mode(
                        &project_dir,
                        &gradlew,
                        &bisect_cfg,
                        ord,
                        infer_cc_from_gradle_args(&eval_cfg.gradle_args),
                    )
                    .map(|(ev, _)| ev)
                } else {
                    execute_gradle_task_order_with_snapshot_control(
                        &project_dir,
                        &gradlew,
                        &bisect_cfg,
                        ord,
                        true,
                    )
                }
            };
            let eval_wr = match eval_order(&order_wr) {
                Ok(ev) => {
                    targeted_probes += 1;
                    ev
                }
                Err(err) => {
                    if let Some(sig_err) = err.downcast_ref::<GradleSignalTerminated>() {
                        let proof = build_inconclusive_proof(
                            "interrupted_by_signal",
                            sig_err.summary(),
                            None,
                            (!cfg.tasks.is_empty()).then(|| cfg.tasks.join(" ")),
                            cfg.task_order_seed,
                            targeted_probes,
                        );
                        persist_if_requested(&proof, effective_out.as_deref())?;
                        return Ok(proof);
                    }
                    return Err(err);
                }
            };
            let eval_rw = match eval_order(&order_rw) {
                Ok(ev) => {
                    targeted_probes += 1;
                    ev
                }
                Err(err) => {
                    if let Some(sig_err) = err.downcast_ref::<GradleSignalTerminated>() {
                        let proof = build_inconclusive_proof(
                            "interrupted_by_signal",
                            sig_err.summary(),
                            None,
                            (!cfg.tasks.is_empty()).then(|| cfg.tasks.join(" ")),
                            cfg.task_order_seed,
                            targeted_probes,
                        );
                        persist_if_requested(&proof, effective_out.as_deref())?;
                        return Ok(proof);
                    }
                    return Err(err);
                }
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
                proof.probes_executed += targeted_probes;
                if proof.verdict == ProofVerdict::ProvenBuildCausal {
                    persist_if_requested(&proof, effective_out.as_deref())?;
                    return Ok(proof);
                }
            }
        }
    }

    let mut discovery_probes = 0usize;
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

            discovery_probes = check_report.total_seeds;
            match (p_opt, f_opt) {
                (Some(p), Some(f)) if !p.is_empty() && !f.is_empty() => (p, f),
                (None, Some(f))
                    if !f.is_empty()
                        && check_report.status != crate::gradle::CheckBuildStatus::HarnessError =>
                {
                    // Route all-failed discovery through the distinct-order identity check so two
                    // distinct task orders must both fail with matching failure identity (and both
                    // orders are persisted in `BuildCausalEvidence`).
                    (distinct_task_order(&f), f)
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

    let mut proof = run_prove_build_orders(
        &project_dir,
        &gradlew,
        &bisect_cfg,
        &eval_cfg,
        snapshot_cache.as_mut(),
        &passing_order,
        &failing_order,
    )?;
    proof.probes_executed += discovery_probes;
    persist_if_requested(&proof, effective_out.as_deref())?;
    Ok(proof)
}

fn merge_phase_outcome_breakdown(
    acc: &mut OutcomeBreakdown,
    phase_bd: &OutcomeBreakdown,
    orig_class: OutcomeClass,
) {
    let mut phase = phase_bd.clone();
    // Each proof phase seeds its own `outcome_breakdown` with the original failing run once.
    match orig_class {
        OutcomeClass::TargetPass => phase.target_pass = phase.target_pass.saturating_sub(1),
        OutcomeClass::TargetFailure => {
            phase.target_failure = phase.target_failure.saturating_sub(1);
        }
        OutcomeClass::InstrumentationAbort => {
            phase.instrumentation_abort = phase.instrumentation_abort.saturating_sub(1);
        }
        OutcomeClass::EnvironmentFailure => {
            phase.environment_failure = phase.environment_failure.saturating_sub(1);
        }
        OutcomeClass::HarnessError => phase.harness_error = phase.harness_error.saturating_sub(1),
        OutcomeClass::TargetNotReached => {
            phase.target_not_reached = phase.target_not_reached.saturating_sub(1);
        }
        OutcomeClass::StepBudgetExhausted => {
            phase.step_budget_exhausted = phase.step_budget_exhausted.saturating_sub(1);
        }
    }
    acc.target_pass += phase.target_pass;
    acc.target_failure += phase.target_failure;
    acc.instrumentation_abort += phase.instrumentation_abort;
    acc.environment_failure += phase.environment_failure;
    acc.harness_error += phase.harness_error;
    acc.target_not_reached += phase.target_not_reached;
    acc.step_budget_exhausted += phase.step_budget_exhausted;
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

    let orig_class = classify_outcome(&fail_rec);
    let mut accumulated_breakdown = OutcomeBreakdown::default();
    accumulated_breakdown.add_outcome(orig_class);

    let mut remaining = config.clone();
    let mut spent = 0usize;
    if remaining.max_probes > 0
        && (is_deterministic_perturbation_failure(&fail_rec)
            || !enumerate_active_perturbations(&fail_rec).is_empty())
    {
        let mut proof = prove_perturbation_causation(store, adapter, fail_run_id, &remaining)?;
        merge_phase_outcome_breakdown(&mut accumulated_breakdown, &proof.outcome_breakdown, orig_class);
        if proof.verdict == ProofVerdict::ProvenPerturbationCausal
            || proof.probes_executed >= remaining.max_probes
        {
            proof.outcome_breakdown = accumulated_breakdown;
            proof.write_proof_file(&proof_path)?;
            return Ok(proof);
        }
        spent += proof.probes_executed;
        remaining.max_probes = remaining.max_probes.saturating_sub(proof.probes_executed);
    }

    let fail_policy = load_recorded_launch_policy(&fail_rec, Some(&fail_dir));
    if remaining.max_probes > 0
        && !non_default_env_dimensions_with_policy(&fail_rec, &fail_policy).is_empty()
    {
        let mut proof = prove_env_causation(store, adapter, fail_run_id, &remaining)?;
        merge_phase_outcome_breakdown(&mut accumulated_breakdown, &proof.outcome_breakdown, orig_class);
        if proof.verdict == ProofVerdict::ProvenInputCausal
            || proof.probes_executed >= remaining.max_probes
        {
            proof.probes_executed += spent;
            proof.outcome_breakdown = accumulated_breakdown;
            proof.write_proof_file(&proof_path)?;
            return Ok(proof);
        }
        spent += proof.probes_executed;
        remaining.max_probes = remaining.max_probes.saturating_sub(proof.probes_executed);
    }

    let mut proof = prove_schedule_causation(store, adapter, fail_run_id, &remaining)?;
    merge_phase_outcome_breakdown(&mut accumulated_breakdown, &proof.outcome_breakdown, orig_class);
    proof.probes_executed += spent;
    proof.outcome_breakdown = accumulated_breakdown;
    proof.write_proof_file(&proof_path)?;
    Ok(proof)
}

#[derive(Debug)]
struct UnreconstructiblePolicyError(String);

impl UnreconstructiblePolicyError {
    fn new(msg: impl Into<String>) -> Self {
        Self(msg.into())
    }
}

impl fmt::Display for UnreconstructiblePolicyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UnreconstructiblePolicyError {}

fn validate_reconstructed_policy(
    req: &RunRequest,
    has_store_record: bool,
    rc: Option<&ProofReplayConfig>,
    tmpl: Option<&RunRequest>,
) -> std::result::Result<(), UnreconstructiblePolicyError> {
    if req.target.trim().is_empty() {
        return Err(UnreconstructiblePolicyError::new(
            "proof has no target; original execution policy cannot be reconstructed",
        ));
    }
    if req.max_steps == 0 || req.timeout_virtual_ns == 0 || req.wall_timeout_ms == 0 {
        return Err(UnreconstructiblePolicyError::new(
            "proof execution bounds (max_steps, timeout_virtual_ns, or wall_timeout_ms) are missing or zero",
        ));
    }
    if rc.is_some_and(|c| c.wall_timeout_ms == Some(0)) {
        return Err(UnreconstructiblePolicyError::new(
            "proof replayConfig specifies wallTimeoutMs=0",
        ));
    }
    if req.port_isolation || req.port_range_base.is_some() || req.port_range_size.is_some() {
        crate::runner::compute_port_range_for_attempt(
            req.port_range_base,
            req.port_range_size,
            0,
        )
        .map_err(|e| {
            UnreconstructiblePolicyError::new(format!(
                "invalid port isolation configuration in proof replayConfig: {e:#}"
            ))
        })?;
    }
    if !has_store_record && rc.is_none() && tmpl.is_none() {
        return Err(UnreconstructiblePolicyError::new(
            "proof has neither stored run records nor embedded replayConfig; original execution policy cannot be reconstructed",
        ));
    }
    if !has_store_record
        && tmpl.is_none()
        && req.runtime == RuntimeKind::Jvm
        && req.target_kind.trim().is_empty()
    {
        return Err(UnreconstructiblePolicyError::new(
            "JVM proof target_kind is missing and cannot be reconstructed",
        ));
    }
    if !has_store_record
        && tmpl.is_none()
        && rc.is_some_and(|c| c.target_kind.trim().is_empty())
        && req.target_kind.trim().is_empty()
    {
        return Err(UnreconstructiblePolicyError::new(
            "proof replayConfig is missing target_kind and it cannot be inferred from target/command",
        ));
    }
    Ok(())
}

/// Role of a stored [`RunRecord`] being matched against a [`CausalProof`] before reuse.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StoredRecordRole {
    Original,
    PassTwin,
    FailTwin,
    SufficiencyPassTwin,
    SufficiencyFailTwin,
}

fn normalized_granularity(g: &str) -> &str {
    let trimmed = g.trim();
    if trimmed.is_empty() {
        "full"
    } else {
        trimmed
    }
}

fn normalized_vcpus(v: u32) -> u32 {
    if v == 0 {
        DEFAULT_VIRTUAL_CPUS
    } else {
        v
    }
}

fn normalized_timezone_for_compare<'a>(
    tz: &'a str,
    p: &PerturbationConfig,
    seed: u64,
) -> &'a str {
    let trimmed = tz.trim();
    if trimmed.is_empty() {
        return DEFAULT_TIMEZONE;
    }
    if p.tz_chaos && trimmed == crate::prng::perturbation_caps::chaos_timezone_for_seed(seed) {
        return DEFAULT_TIMEZONE;
    }
    if p.clock_epoch == Some(ClockEpoch::Dst)
        && trimmed == crate::prng::perturbation_caps::DST_TIMEZONE
    {
        return DEFAULT_TIMEZONE;
    }
    trimmed
}

fn normalized_locale_for_compare<'a>(
    loc: &'a str,
    p: &PerturbationConfig,
    seed: u64,
) -> &'a str {
    let trimmed = loc.trim();
    if trimmed.is_empty() {
        return DEFAULT_LOCALE;
    }
    if p.locale_chaos && trimmed == crate::prng::perturbation_caps::chaos_locale_for_seed(seed) {
        return DEFAULT_LOCALE;
    }
    trimmed
}

fn normalized_perturbations_for_compare(p: &PerturbationConfig) -> PerturbationConfig {
    let mut out = p.clone();
    out.target_kind = None;
    out.preempt_on = None;
    out.calibration = Default::default();
    out
}

/// Validate that a stored [`RunRecord`] matches `proof` (and its embedded `replayConfig`, when
/// present) for `role` before trusting it in verification or adapter resolution.
pub fn validate_stored_record_against_proof(
    proof: &CausalProof,
    rec: &RunRecord,
    role: StoredRecordRole,
) -> std::result::Result<(), String> {
    let expected_target = proof
        .replay_config
        .as_ref()
        .and_then(|rc| (!rc.target.trim().is_empty()).then_some(rc.target.as_str()))
        .or(proof.replay_target.as_deref())
        .or(proof.target.as_deref())
        .filter(|s| !s.trim().is_empty());
    if let Some(target) = expected_target {
        if rec.target != target {
            return Err(format!(
                "stored run '{}' target '{}' does not match proof target '{}'",
                rec.run_id, rec.target, target
            ));
        }
    }

    match role {
        StoredRecordRole::PassTwin => {
            if let Some(pt) = proof.pass_twin.as_ref() {
                if rec.run_id == pt.run_id && rec.status != pt.status {
                    return Err(format!(
                        "stored pass twin '{}' status '{}' does not match proof status '{}'",
                        rec.run_id, rec.status, pt.status
                    ));
                }
            }
        }
        StoredRecordRole::FailTwin => {
            if let Some(ft) = proof.fail_twin.as_ref() {
                if rec.run_id == ft.run_id && rec.status != ft.status {
                    return Err(format!(
                        "stored fail twin '{}' status '{}' does not match proof status '{}'",
                        rec.run_id, rec.status, ft.status
                    ));
                }
            }
        }
        StoredRecordRole::Original
        | StoredRecordRole::SufficiencyPassTwin
        | StoredRecordRole::SufficiencyFailTwin => {}
    }

    let Some(rc) = proof.replay_config.as_ref() else {
        if matches!(role, StoredRecordRole::Original) || proof.pivot.is_none() {
            if let Some(seed) = proof.seed {
                if rec.seed != seed {
                    return Err(format!(
                        "stored run '{}' seed {} does not match proof seed {}",
                        rec.run_id, rec.seed, seed
                    ));
                }
            }
        }
        return Ok(());
    };

    if rec.runtime != rc.runtime {
        return Err(format!(
            "stored run '{}' runtime '{}' does not match replayConfig runtime '{}'",
            rec.run_id, rec.runtime, rc.runtime
        ));
    }
    if rc.max_steps > 0 && rec.max_steps != rc.max_steps {
        return Err(format!(
            "stored run '{}' maxSteps {} does not match replayConfig {}",
            rec.run_id, rec.max_steps, rc.max_steps
        ));
    }
    if rc.timeout_virtual_ns > 0 && rec.timeout_virtual_ns != rc.timeout_virtual_ns {
        return Err(format!(
            "stored run '{}' timeoutVirtualNs {} does not match replayConfig {}",
            rec.run_id, rec.timeout_virtual_ns, rc.timeout_virtual_ns
        ));
    }
    if normalized_granularity(&rec.granularity) != normalized_granularity(&rc.granularity) {
        return Err(format!(
            "stored run '{}' granularity '{}' does not match replayConfig '{}'",
            rec.run_id, rec.granularity, rc.granularity
        ));
    }
    if rec.detect_external_io != rc.detect_external_io
        || rec.fail_on_external_io != rc.fail_on_external_io
    {
        return Err(format!(
            "stored run '{}' external I/O flags do not match replayConfig",
            rec.run_id
        ));
    }
    if !rc.inputs_hash.trim().is_empty()
        && !rec.inputs_hash.trim().is_empty()
        && rec.inputs_hash != rc.inputs_hash
    {
        return Err(format!(
            "stored run '{}' inputsHash '{}' does not match replayConfig '{}'",
            rec.run_id, rec.inputs_hash, rc.inputs_hash
        ));
    }

    let proof_kind = verification_kind(proof).ok();
    let expected_seed = proof.seed.unwrap_or(rc.seed);

    if role == StoredRecordRole::Original {
        if rec.strategy != rc.strategy {
            return Err(format!(
                "stored run '{}' strategy '{}' does not match replayConfig '{}'",
                rec.run_id, rec.strategy, rc.strategy
            ));
        }
        if rec.seed != expected_seed {
            return Err(format!(
                "stored run '{}' seed {} does not match proof seed {}",
                rec.run_id, rec.seed, expected_seed
            ));
        }
        if rec.depth != rc.depth {
            return Err(format!(
                "stored run '{}' depth {} does not match replayConfig {}",
                rec.run_id, rec.depth, rc.depth
            ));
        }
        if rec.fault_inject != rc.fault_inject {
            return Err(format!(
                "stored run '{}' faultInject does not match replayConfig",
                rec.run_id
            ));
        }
        if normalized_perturbations_for_compare(&rec.perturbations)
            != normalized_perturbations_for_compare(&rc.perturbations)
        {
            return Err(format!(
                "stored run '{}' perturbations/clockEpochMs do not match replayConfig",
                rec.run_id
            ));
        }
        if normalized_vcpus(rec.virtual_cpus) != normalized_vcpus(rc.virtual_cpus)
            || normalized_timezone_for_compare(&rec.timezone, &rec.perturbations, rec.seed)
                != normalized_timezone_for_compare(&rc.timezone, &rc.perturbations, expected_seed)
            || normalized_locale_for_compare(&rec.locale, &rec.perturbations, rec.seed)
                != normalized_locale_for_compare(&rc.locale, &rc.perturbations, expected_seed)
        {
            return Err(format!(
                "stored run '{}' virtual environment does not match replayConfig",
                rec.run_id
            ));
        }
        return Ok(());
    }

    if proof_kind == Some(VerifyKind::Factor) {
        let factor = proof
            .factor
            .as_ref()
            .ok_or_else(|| "factor proof missing factor".to_string())?;
        if rec.strategy != rc.strategy || rec.seed != expected_seed || rec.depth != rc.depth {
            return Err(format!(
                "stored factor twin '{}' strategy/seed/depth does not match replayConfig",
                rec.run_id
            ));
        }
        let mut exp = rc.to_run_request(rec.target.clone(), expected_seed);
        if matches!(
            role,
            StoredRecordRole::SufficiencyPassTwin | StoredRecordRole::SufficiencyFailTwin
        ) {
            if factor.kind == "perturbation" {
                normalize_perturbation_chaos_zone_locale(&mut exp);
                for p in enumerate_active_perturbations_for_request(&exp) {
                    p.set_enabled(&mut exp, false);
                }
                normalize_perturbation_chaos_zone_locale(&mut exp);
            } else if factor.kind == "env" {
                exp = clean_env_request(&exp);
            }
        } else if factor.kind == "perturbation" {
            normalize_perturbation_chaos_zone_locale(&mut exp);
        }
        let is_fail = matches!(
            role,
            StoredRecordRole::FailTwin | StoredRecordRole::SufficiencyFailTwin
        );
        let _ = apply_factor_value(&mut exp, factor, is_fail);
        if factor.kind == "perturbation" {
            normalize_perturbation_chaos_zone_locale(&mut exp);
        }
        if rec.fault_inject != exp.fault_inject
            || normalized_perturbations_for_compare(&rec.perturbations)
                != normalized_perturbations_for_compare(&exp.perturbations)
            || normalized_vcpus(rec.virtual_cpus) != normalized_vcpus(exp.virtual_cpus)
            || normalized_timezone_for_compare(&rec.timezone, &rec.perturbations, rec.seed)
                != normalized_timezone_for_compare(&exp.timezone, &exp.perturbations, expected_seed)
            || normalized_locale_for_compare(&rec.locale, &rec.perturbations, rec.seed)
                != normalized_locale_for_compare(&exp.locale, &exp.perturbations, expected_seed)
        {
            return Err(format!(
                "stored factor twin '{}' config/perturbations do not match proof factor",
                rec.run_id
            ));
        }
        return Ok(());
    }

    if proof_kind == Some(VerifyKind::Deterministic)
        || (proof.pivot.is_none() && proof.factor.is_none())
    {
        let valid_det_sched = (rec.strategy == StrategyKind::Pct && rec.depth == 1)
            || (rec.strategy == rc.strategy && rec.depth == rc.depth);
        if !valid_det_sched || rec.seed != expected_seed {
            return Err(format!(
                "stored deterministic twin '{}' schedule/seed does not match replayConfig",
                rec.run_id
            ));
        }
    } else {
        // Schedule twin: fork searches `[base_req.depth, 0]` with `derive_seed` continuations.
        if rec.strategy != rc.strategy || (rec.depth != rc.depth && rec.depth != 0) {
            return Err(format!(
                "stored schedule twin '{}' strategy/depth does not match replayConfig",
                rec.run_id
            ));
        }
    }

    if rec.fault_inject != rc.fault_inject
        || normalized_perturbations_for_compare(&rec.perturbations)
            != normalized_perturbations_for_compare(&rc.perturbations)
        || normalized_vcpus(rec.virtual_cpus) != normalized_vcpus(rc.virtual_cpus)
        || normalized_timezone_for_compare(&rec.timezone, &rec.perturbations, rec.seed)
            != normalized_timezone_for_compare(&rc.timezone, &rc.perturbations, expected_seed)
        || normalized_locale_for_compare(&rec.locale, &rec.perturbations, rec.seed)
            != normalized_locale_for_compare(&rc.locale, &rc.perturbations, expected_seed)
    {
        return Err(format!(
            "stored twin '{}' perturbations/clockEpochMs/env do not match replayConfig",
            rec.run_id
        ));
    }
    Ok(())
}

fn find_validated_store_record(
    store: &RunStore,
    proof: &CausalProof,
) -> Option<(RunRecord, PathBuf)> {
    for (candidate_opt, role) in [
        (proof.original_run_id.as_deref(), StoredRecordRole::Original),
        (
            proof.fail_twin.as_ref().map(|t| t.run_id.as_str()),
            StoredRecordRole::FailTwin,
        ),
        (
            proof.pass_twin.as_ref().map(|t| t.run_id.as_str()),
            StoredRecordRole::PassTwin,
        ),
    ] {
        let Some(candidate_id) = candidate_opt else {
            continue;
        };
        if let Ok((rec, run_dir)) = store.read_run_record(candidate_id) {
            if validate_stored_record_against_proof(proof, &rec, role).is_ok() {
                return Some((rec, run_dir));
            }
        }
    }
    None
}

#[cfg(test)]
fn fallback_request_for_proof(
    store: Option<&RunStore>,
    proof: &CausalProof,
) -> Result<RunRequest> {
    Ok(fallback_request_for_proof_with_template(store, proof, None)?)
}

fn fallback_request_for_proof_with_template(
    store: Option<&RunStore>,
    proof: &CausalProof,
    template_req: Option<&RunRequest>,
) -> std::result::Result<RunRequest, UnreconstructiblePolicyError> {
    let valid_store_rec = store.and_then(|s| find_validated_store_record(s, proof));

    if let Some(rc) = &proof.replay_config {
        let target = proof
            .replay_target
            .clone()
            .or_else(|| (!rc.target.trim().is_empty()).then(|| rc.target.clone()))
            .or_else(|| proof.target.clone())
            .ok_or_else(|| {
                UnreconstructiblePolicyError::new(
                    "proof replayConfig has no target for verification",
                )
            })?;
        // Authoritatively reconstruct from embedded replayConfig first.
        let mut req = rc.to_run_request(target, proof.seed.unwrap_or(rc.seed));
        let valid_rec_ref = valid_store_rec.as_ref().map(|(r, _)| r);
        apply_replay_policy_to_request(&mut req, valid_rec_ref, Some(rc), template_req);
        if let Some((rec, run_dir)) = valid_store_rec.as_ref() {
            let policy = load_recorded_launch_policy(rec, Some(run_dir));
            if req.unmanaged_block_ms == 2000 && policy.unmanaged_block_ms.is_some() {
                req.unmanaged_block_ms = policy.unmanaged_block_ms.unwrap_or(2000);
            }
            if policy.port_isolation && !req.port_isolation {
                req.port_isolation = true;
            }
            if req.port_range_base.is_none() {
                req.port_range_base = policy.port_range_base;
            }
            if req.port_range_size.is_none() {
                req.port_range_size = policy.port_range_size;
            }
            if policy.netns {
                req.netns = true;
                req.no_warm_pool = true;
            }
            if policy.no_warm_pool {
                req.no_warm_pool = true;
            }
        }
        validate_reconstructed_policy(
            &req,
            valid_store_rec.is_some(),
            Some(rc),
            template_req,
        )?;
        return Ok(req);
    }

    if let Some((rec, run_dir)) = valid_store_rec {
        let mut prove_cfg = ProveConfig::default();
        prove_cfg.template_req = template_req.cloned();
        let mut req = build_request_from_record_with_dir(&rec, &prove_cfg, Some(&run_dir));
        apply_replay_policy_to_request(&mut req, Some(&rec), None, template_req);
        if let Some(seed) = proof.seed {
            req.seed = seed;
        }
        validate_reconstructed_policy(&req, true, None, template_req)?;
        return Ok(req);
    }

    if let Some(tmpl) = template_req {
        let mut req = tmpl.clone();
        if req.target.trim().is_empty() {
            if let Some(target) = proof.replay_target.clone().or_else(|| proof.target.clone()) {
                req.target = target;
            }
        }
        if let Some(seed) = proof.seed {
            req.seed = seed;
        }
        validate_reconstructed_policy(&req, false, None, template_req)?;
        return Ok(req);
    }

    Err(UnreconstructiblePolicyError::new(
        "proof has neither valid stored runs nor embedded replayConfig; original execution policy cannot be reconstructed",
    ))
}

fn parse_fault_rule_for_factor(raw: &str) -> Option<crate::fault_spec::FaultRule> {
    crate::fault_spec::parse_inline_fault_rule(raw)
        .ok()
        .or_else(|| serde_json::from_str::<crate::fault_spec::FaultRule>(raw).ok())
}

fn parse_strict_bool(val: &str, name: &str) -> std::result::Result<bool, String> {
    match val {
        "true" => Ok(true),
        "false" | "none" => Ok(false),
        _ => Err(format!(
            "invalid boolean value '{val}' for perturbation factor '{name}' (expected 'true' or 'false')"
        )),
    }
}

fn apply_factor_value(
    req: &mut RunRequest,
    factor: &FactorIntervention,
    is_fail: bool,
) -> std::result::Result<Vec<(String, String)>, String> {
    let val = if is_fail {
        &factor.fail_value
    } else {
        &factor.pass_value
    };
    let mut env_vars = Vec::new();
    match factor.kind.as_str() {
        "perturbation" => {
            let is_disable = val == "false" || val == "none";
            let name = factor.name.as_str();
            let bool_pert = match name {
                "clockChaos" => Some(ActivePerturbation::ClockChaos),
                "listdirShuffle" => Some(ActivePerturbation::ListdirShuffle),
                "hermeticFs" => Some(ActivePerturbation::HermeticFs),
                "failOnUnhermeticFs" => Some(ActivePerturbation::FailOnUnhermeticFs),
                "scrubEnv" => Some(ActivePerturbation::ScrubEnv),
                "gcChaos" => Some(ActivePerturbation::GcChaos),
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
                "failOnUnmanaged" => Some(ActivePerturbation::FailOnUnmanaged),
                "failOnExternalIo" => Some(ActivePerturbation::FailOnExternalIo),
                "sqlRowShuffle" => Some(ActivePerturbation::SqlRowShuffle),
                "detectFsCaseMismatch" => Some(ActivePerturbation::DetectFsCaseMismatch),
                "checkObstructionFreedom" => Some(ActivePerturbation::CheckObstructionFreedom),
                "tzChaos" => Some(ActivePerturbation::TzChaos),
                "localeChaos" => Some(ActivePerturbation::LocaleChaos),
                "fsChaos" => Some(ActivePerturbation::FsChaos),
                "dnsChaos" => Some(ActivePerturbation::DnsChaos),
                "netRecord" => Some(ActivePerturbation::NetRecord),
                "netReplay" => Some(ActivePerturbation::NetReplay),
                "propagateChildren" => Some(ActivePerturbation::PropagateChildren),
                _ => None,
            };
            if let Some(p) = bool_pert {
                let enabled = parse_strict_bool(val, name)?;
                p.set_enabled(req, enabled);
                return Ok(env_vars);
            }
            match name {
                "clockEpoch" => {
                    if is_disable {
                        req.perturbations.clock_epoch = None;
                    } else {
                        let epoch = ClockEpoch::from_str_name(val).ok_or_else(|| {
                            format!("invalid clockEpoch value '{val}'")
                        })?;
                        req.perturbations.clock_epoch = Some(epoch);
                    }
                }
                "clockEpochMs" => {
                    if is_disable {
                        req.perturbations.clock_epoch_ms = None;
                    } else {
                        let ms = val.parse::<i64>().map_err(|e| {
                            format!("invalid clockEpochMs value '{val}': {e}")
                        })?;
                        req.perturbations.clock_epoch_ms = Some(ms);
                    }
                }
                "testOrderSeed" => {
                    if is_disable {
                        req.perturbations.test_order_seed = None;
                    } else {
                        let seed = val.parse::<u64>().map_err(|e| {
                            format!("invalid testOrderSeed value '{val}': {e}")
                        })?;
                        req.perturbations.test_order_seed = Some(seed);
                    }
                }
                "stepCostNs" => {
                    if is_disable {
                        req.perturbations.step_cost_ns = None;
                    } else {
                        let ns = val.parse::<u64>().map_err(|e| {
                            format!("invalid stepCostNs value '{val}': {e}")
                        })?;
                        req.perturbations.step_cost_ns = Some(ns);
                    }
                }
                "sleepJitterPct" => {
                    if is_disable {
                        req.perturbations.sleep_jitter_pct = None;
                    } else {
                        let pct = val.parse::<u32>().map_err(|e| {
                            format!("invalid sleepJitterPct value '{val}': {e}")
                        })?;
                        req.perturbations.sleep_jitter_pct = Some(pct);
                    }
                }
                "faultInject" => {
                    if is_disable {
                        req.fault_inject.retain(|f| f != &factor.fail_value);
                    } else {
                        if val.trim().is_empty() {
                            return Err("faultInject value cannot be empty".to_string());
                        }
                        ActivePerturbation::FaultInject(val.clone()).set_enabled(req, true);
                    }
                }
                "unmanagedPolicy" => {
                    if is_disable {
                        req.perturbations.unmanaged_policy = None;
                    } else {
                        let policy = crate::schema::UnmanagedPolicy::from_str_name(val)
                            .ok_or_else(|| format!("invalid unmanagedPolicy value '{val}'"))?;
                        req.perturbations.unmanaged_policy = Some(policy);
                    }
                }
                "executorDescriptors" => {
                    if is_disable {
                        req.perturbations.executor_descriptors = None;
                    } else {
                        if val.trim().is_empty() {
                            return Err("executorDescriptors value cannot be empty".to_string());
                        }
                        req.perturbations.executor_descriptors = Some(val.clone());
                    }
                }
                "queueDelayMaxMs" => {
                    if is_disable {
                        req.perturbations.queue_delay_max_ms = None;
                    } else {
                        let ms = val.parse::<u64>().map_err(|e| {
                            format!("invalid queueDelayMaxMs value '{val}': {e}")
                        })?;
                        req.perturbations.queue_delay_max_ms = Some(ms);
                    }
                }
                "faultSpecs" => {
                    if is_disable {
                        if let Some(rule) = parse_fault_rule_for_factor(&factor.fail_value) {
                            req.perturbations.fault_specs.retain(|r| r != &rule);
                        } else {
                            req.perturbations.fault_specs.clear();
                        }
                    } else {
                        let rule = parse_fault_rule_for_factor(val).ok_or_else(|| {
                            format!("invalid faultSpecs rule '{val}'")
                        })?;
                        ActivePerturbation::FaultSpec(rule).set_enabled(req, true);
                    }
                }
                "sleepScaleFactor" => {
                    if is_disable {
                        req.perturbations.sleep_scale_factor = None;
                    } else {
                        if val.trim().is_empty() {
                            return Err("sleepScaleFactor value cannot be empty".to_string());
                        }
                        req.perturbations.sleep_scale_factor = Some(val.clone());
                    }
                }
                "sleepScaleSite" => {
                    if is_disable {
                        req.perturbations.sleep_scale_site = None;
                    } else {
                        if val.trim().is_empty() {
                            return Err("sleepScaleSite value cannot be empty".to_string());
                        }
                        req.perturbations.sleep_scale_site = Some(val.clone());
                    }
                }
                other => {
                    return Err(format!("unknown perturbation factor '{other}'"));
                }
            }
        }
        "env" => match factor.name.as_str() {
            "timezone" => {
                if val.trim().is_empty() {
                    return Err("timezone factor value cannot be empty".to_string());
                }
                req.timezone = val.clone();
                env_vars.push(("TZ".to_string(), val.clone()));
            }
            "locale" => {
                if val.trim().is_empty() {
                    return Err("locale factor value cannot be empty".to_string());
                }
                req.locale = val.clone();
                env_vars.push(("LANG".to_string(), val.clone()));
                env_vars.push(("LC_ALL".to_string(), val.clone()));
            }
            "virtualCpus" | "virtual_cpus" => {
                let cpus = val.parse::<u32>().map_err(|e| {
                    format!("invalid virtualCpus value '{val}': {e}")
                })?;
                if cpus == 0 {
                    return Err("virtualCpus must be >= 1".to_string());
                }
                req.virtual_cpus = cpus;
                env_vars.push(("REWIND_VIRTUAL_CPUS".to_string(), val.clone()));
            }
            "listdirShuffle" | "listdir_shuffle" => {
                let b = match val.as_str() {
                    "true" => true,
                    "false" => false,
                    _ => {
                        return Err(format!(
                            "invalid listdirShuffle value '{val}' (expected 'true' or 'false')"
                        ));
                    }
                };
                req.perturbations.listdir_shuffle = b;
                env_vars.push((
                    "REWIND_LISTDIR_SHUFFLE".to_string(),
                    if b { "true" } else { "false" }.to_string(),
                ));
            }
            "scrubEnv" | "scrub_env" => {
                let b = match val.as_str() {
                    "true" => true,
                    "false" => false,
                    _ => {
                        return Err(format!(
                            "invalid scrubEnv value '{val}' (expected 'true' or 'false')"
                        ));
                    }
                };
                req.perturbations.scrub_env = b;
            }
            "empty_home" => {
                if !is_fail {
                    if val != "default" && val != "false" {
                        return Err(format!("invalid empty_home pass value '{val}'"));
                    }
                } else {
                    if val != "<empty>" && val != "true" && !val.is_empty() {
                        return Err(format!("invalid empty_home fail value '{val}'"));
                    }
                    env_vars.push(("HOME".to_string(), String::new()));
                }
            }
            "empty_path" => {
                if !is_fail {
                    if val != "default" && val != "false" {
                        return Err(format!("invalid empty_path pass value '{val}'"));
                    }
                } else {
                    if val != "<empty>" && val != "true" && !val.is_empty() {
                        return Err(format!("invalid empty_path fail value '{val}'"));
                    }
                    env_vars.push(("PATH".to_string(), String::new()));
                }
            }
            other => {
                if other.trim().is_empty()
                    || other.contains('=')
                    || other.contains(char::is_whitespace)
                {
                    return Err(format!("invalid environment factor name '{other}'"));
                }
                env_vars.push((other.to_string(), val.clone()));
            }
        },
        "undeclared_input" => {
            let name = factor.name.as_str();
            if name.trim().is_empty()
                || name.contains('=')
                || name.contains(char::is_whitespace)
            {
                return Err(format!("invalid undeclared_input factor name '{name}'"));
            }
            env_vars.push((name.to_string(), val.clone()));
        }
        other => {
            return Err(format!("unsupported factor kind '{other}'"));
        }
    }
    Ok(env_vars)
}

fn validate_factor_contrast(
    factor: &FactorIntervention,
    pass_spec: &ContrastSpec,
    fail_spec: &ContrastSpec,
    context_label: &str,
) -> std::result::Result<(), String> {
    let diff = factor_contrast_fields(pass_spec, fail_spec);
    if diff.is_empty() {
        return Err(format!(
            "{context_label} pass and fail configurations for '{}' ('{}') are identical",
            factor.name, factor.kind
        ));
    }
    let valid_diff = match (factor.kind.as_str(), factor.name.as_str()) {
        ("perturbation", name) => {
            let expected_field = normalized_factor_field_name(name);
            diff.iter().all(|f| f == expected_field)
        }
        ("env", "empty_home") => {
            diff.iter().any(|f| f == "env:HOME") && diff.iter().all(|f| f == "env:HOME")
        }
        ("env", "empty_path") => {
            diff.iter().any(|f| f == "env:PATH") && diff.iter().all(|f| f == "env:PATH")
        }
        (
            "env",
            "timezone"
            | "locale"
            | "virtualCpus"
            | "virtual_cpus"
            | "listdirShuffle"
            | "listdir_shuffle"
            | "scrubEnv"
            | "scrub_env",
        ) => {
            let expected_field = normalized_factor_field_name(&factor.name);
            diff.iter().any(|f| f == expected_field)
                && diff
                    .iter()
                    .all(|f| f == expected_field || f.starts_with("env:"))
        }
        ("env" | "undeclared_input", var_name) => {
            let expected_env = format!("env:{var_name}");
            diff.len() == 1 && diff[0] == expected_env
        }
        _ => false,
    };
    if !valid_diff {
        return Err(format!(
            "{context_label} contrast differs in [{}] instead of '{}' alone",
            diff.join(", "),
            factor.name
        ));
    }
    Ok(())
}

/// `causeKind` values only verification produces, and only for an input that was proven once, so
/// re-verifying an INCONCLUSIVE proof carrying one of them re-executes the original proof kind.
/// Not listed on purpose: `verification_skipped` (the input was never proven) and
/// `incidental_failure` (`prove` reports it for a search that never found a witness).
const VERIFICATION_CAUSE_KINDS: &[&str] = &[
    "not_reproduced",
    "still_failing",
    "verification_unexpected_failure",
    "verification_incidental_failure",
    "verification_missing_outputs",
    "verification_sufficiency_not_proven",
    "verification_sufficiency_unverifiable",
    "verification_policy_unreconstructible",
];

/// The proof kind `verify_proof` re-executes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum VerifyKind {
    Schedule,
    Factor,
    Deterministic,
    BuildCausal,
    BuildDeterministic,
}

impl VerifyKind {
    fn needs_runtime(self) -> bool {
        matches!(
            self,
            VerifyKind::Schedule | VerifyKind::Factor | VerifyKind::Deterministic
        )
    }
}

/// Which proof kind to re-execute, or why nothing can be executed. `FIXED` and
/// verification-produced `INCONCLUSIVE` inputs are re-verified from the evidence still in the file.
fn verification_kind(proof: &CausalProof) -> std::result::Result<VerifyKind, String> {
    let infer = || {
        if let Some(evidence) = &proof.build_evidence {
            return Ok(
                if evidence.pass_order.is_empty()
                    && evidence.swapped_pair.0.is_empty()
                    && evidence.swapped_pair.1.is_empty()
                {
                    VerifyKind::BuildDeterministic
                } else {
                    VerifyKind::BuildCausal
                },
            );
        }
        if proof.pivot.is_some() {
            return Ok(VerifyKind::Schedule);
        }
        if proof.factor.is_some() {
            return Ok(VerifyKind::Factor);
        }
        if proof.fail_twin.is_some() {
            return Ok(VerifyKind::Deterministic);
        }
        Err("the proof file carries no evidence to re-execute (no build evidence, schedule pivot, causal factor or failing twin)".to_string())
    };
    match proof.verdict {
        ProofVerdict::ProvenCausal => Ok(VerifyKind::Schedule),
        ProofVerdict::ProvenPerturbationCausal | ProofVerdict::ProvenInputCausal => {
            Ok(VerifyKind::Factor)
        }
        ProofVerdict::ProvenBuildCausal => Ok(VerifyKind::BuildCausal),
        ProofVerdict::ProvenDeterministic if proof.build_evidence.is_some() => {
            Ok(VerifyKind::BuildDeterministic)
        }
        ProofVerdict::ProvenDeterministic => Ok(VerifyKind::Deterministic),
        ProofVerdict::Fixed => infer(),
        ProofVerdict::Inconclusive
            if VERIFICATION_CAUSE_KINDS.contains(&proof.cause_kind.as_str()) =>
        {
            infer()
        }
        ProofVerdict::Inconclusive => Err(format!(
            "the input proof is INCONCLUSIVE ('{}') and was never proven, so there is no counterfactual to re-check",
            proof.cause_kind
        )),
    }
}

/// Whether [`verify_proof`] needs a run store and a worker adapter for `proof`: runtime proofs
/// (schedule, factor, deterministic) do; build proofs and proofs with nothing to re-execute do not.
pub fn verify_needs_runtime(proof: &CausalProof) -> bool {
    verification_kind(proof).is_ok_and(VerifyKind::needs_runtime)
}

fn verification_skipped_proof(proof: &CausalProof, reason: &str) -> CausalProof {
    let mut out = proof.clone();
    out.verdict = ProofVerdict::Inconclusive;
    out.cause_kind = "verification_skipped".to_string();
    out.necessity_proven = false;
    out.sufficiency_proven = false;
    out.verification = ProofVerification::default();
    out.probes_executed = 0;
    out.outcome_breakdown = OutcomeBreakdown::default();
    out.explanation = format!(
        "Verification skipped: nothing was executed because {reason}. Construct a proof with `rewind prove <RUN_ID>` first."
    );
    out
}

/// Copy of `proof` turned INCONCLUSIVE: the recorded evidence (pivot, twins) stays for a later
/// re-verification but no verification flag claims it was re-checked.
fn inconclusive_verification(
    proof: &CausalProof,
    cause_kind: &str,
    explanation: String,
    probes: usize,
    bd: OutcomeBreakdown,
) -> CausalProof {
    let mut out = proof.clone();
    out.verdict = ProofVerdict::Inconclusive;
    out.cause_kind = cause_kind.to_string();
    out.necessity_proven = false;
    out.sufficiency_proven = false;
    out.verification = ProofVerification::default();
    out.explanation = explanation;
    out.probes_executed = probes;
    out.outcome_breakdown = bd;
    out
}

/// The proof's twin summaries are the immutable reference: a stored run stands in for a twin only
/// when it is evidence-eligible in `role` and matches the recorded status, non-empty trace hash,
/// and failure fingerprint.
fn twin_summary_matches(
    summary: &TwinRunSummary,
    rec: &RunRecord,
    role: crate::evidence::EvidenceRole,
) -> bool {
    crate::evidence::replay_summary_matches(
        summary.status,
        &summary.event_hash,
        summary.failure.as_ref(),
        role,
        rec,
    )
}

fn proof_failure_fingerprint(proof: &CausalProof) -> Option<crate::evidence::FailureFingerprint> {
    proof.fail_twin.as_ref().and_then(|t| {
        crate::evidence::FailureFingerprint::from_parts(t.status, t.failure.as_ref())
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FreshRunClass {
    /// Evidence-eligible pass.
    Pass,
    /// Evidence-eligible failure with the proof's fingerprint (lines ignored).
    MatchingFailure,
    /// Evidence-eligible failure with another fingerprint.
    OtherFailure,
    /// Harness error, non-target outcome, ineligible run.
    Unexpected,
}

fn classify_fresh_run(
    rec: &RunRecord,
    reference: Option<&crate::evidence::FailureFingerprint>,
) -> FreshRunClass {
    use crate::evidence::{is_evidence_eligible, EvidenceRole, FailureFingerprint};
    if is_evidence_eligible(rec, EvidenceRole::PassingTwin) {
        return FreshRunClass::Pass;
    }
    if !is_evidence_eligible(rec, EvidenceRole::FailingTwin) {
        return FreshRunClass::Unexpected;
    }
    match (reference, FailureFingerprint::of(rec)) {
        (Some(want), Some(got)) if want.matches_ignoring_lines(&got) => {
            FreshRunClass::MatchingFailure
        }
        _ => FreshRunClass::OtherFailure,
    }
}

fn describe_fresh_run(rec: &RunRecord) -> String {
    let fingerprint = crate::evidence::FailureFingerprint::of(rec)
        .map(|f| f.describe())
        .unwrap_or_else(|| "none".to_string());
    let eligibility = crate::evidence::evidence_eligibility(
        rec,
        if rec.status.is_pass() {
            crate::evidence::EvidenceRole::PassingTwin
        } else {
            crate::evidence::EvidenceRole::FailingTwin
        },
    )
    .err()
    .map(|why| format!(", not evidence-eligible: {why}"))
    .unwrap_or_default();
    format!(
        "run '{}' (seed {}, outcome {}, status {}, fingerprint {fingerprint}{eligibility})",
        rec.run_id,
        rec.seed,
        classify_outcome(rec),
        rec.status
    )
}

fn describe_reference_fingerprint(fp: Option<&crate::evidence::FailureFingerprint>) -> String {
    fp.map(|f| f.describe())
        .unwrap_or_else(|| "unknown: the proof records no failing twin".to_string())
}

fn delete_transient_runs(store: &RunStore, ids: &[String]) {
    if keep_probes_enabled() {
        return;
    }
    for id in ids {
        let _ = store.delete_run(id);
    }
}

/// Split a `file:line` location into its file and line.
fn split_loc_line(loc: &str) -> Option<(&str, u64)> {
    let (file, line) = loc.rsplit_once(':')?;
    let line = line.trim().parse::<u64>().ok()?;
    (!file.is_empty()).then_some((file, line))
}

fn normalize_res_identity(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.trim().chars().peekable();
    while let Some(c) = chars.next() {
        if c == '@' && chars.peek().is_some_and(|n| n.is_ascii_hexdigit()) {
            out.push('@');
            while chars.peek().is_some_and(|n| n.is_ascii_hexdigit()) {
                chars.next();
            }
            out.push_str("...");
        } else if c == '0' && chars.peek().is_some_and(|&n| n == 'x' || n == 'X') {
            out.push(c);
            let x = chars.next().expect("checked");
            if chars.peek().is_some_and(|n| n.is_ascii_hexdigit()) {
                out.push(x);
                while chars.peek().is_some_and(|n| n.is_ascii_hexdigit()) {
                    chars.next();
                }
                out.push_str("...");
            } else {
                out.push(x);
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn resources_compatible(event_res: &str, shared_res: &str) -> bool {
    let ev_r = event_res.trim();
    let sh_r = shared_res.trim();
    if ev_r.is_empty() || sh_r.is_empty() {
        return false;
    }
    ev_r == sh_r || normalize_res_identity(ev_r) == normalize_res_identity(sh_r)
}

fn tid_mismatch_rank(ev: &CanonicalEvent, expected_tid: &str) -> u8 {
    let want = expected_tid.trim();
    if want.is_empty() || ev.tid.trim() == want {
        0
    } else {
        1
    }
}

fn is_read_only_event(ev: &CanonicalEvent) -> bool {
    ev.kind == EventKind::MemRead
        || matches!(
            ev.op.trim().to_ascii_lowercase().as_str(),
            "read" | "mem_read" | "load"
        )
}

fn is_conflict_capable_event(ev: &CanonicalEvent) -> bool {
    !matches!(
        ev.kind,
        EventKind::RunStart
            | EventKind::RunEnd
            | EventKind::ThreadCreate
            | EventKind::ThreadStart
            | EventKind::ThreadEnd
    )
}

fn events_have_conflict_evidence(ev_fail: &CanonicalEvent, ev_pass: &CanonicalEvent) -> bool {
    ev_fail.step != ev_pass.step
        && !ev_fail.tid.trim().is_empty()
        && !ev_pass.tid.trim().is_empty()
        && ev_fail.tid.trim() != ev_pass.tid.trim()
        && is_conflict_capable_event(ev_fail)
        && is_conflict_capable_event(ev_pass)
        && !(is_read_only_event(ev_fail) && is_read_only_event(ev_pass))
}

struct PivotAnchorCoverage<'a> {
    anchors: Vec<&'a CanonicalEvent>,
    uncovered_sites: Vec<(String, String)>,
    diagnostic_notes: Vec<String>,
    conflict_gap: Option<String>,
}

/// Events of a fresh trace at the proof's pivot sites, tracked separately per original pivot side
/// (`fail` and `pass`) so two matches at only one site can never satisfy coverage for both,
/// including when one or both pivot locations are empty.
///
/// Sufficient anchors require:
/// (i) exact `(loc, op)` + compatible thread role (and `resources_compatible` with
///     `flipped.shared_resource` when present); or
/// (ii) when `loc` is empty and `shared_resource` is present, `(shared_resource, op)` + compatible
///     thread role.
/// When both sides match, distinct conflicting thread roles (and conflict evidence under
/// `shared_resource`) are required. Location-only and nearby-line (`+-8`) matches are collected as
/// diagnostic candidates only and never suffice for `FIXED`.
fn pivot_anchor_events<'a>(
    events: &'a [CanonicalEvent],
    pivot: &ProofPivot,
    flipped: Option<&FlippedOrder>,
) -> PivotAnchorCoverage<'a> {
    let candidates = || {
        events
            .iter()
            .filter(|e| e.step > 0 && !matches!(e.kind, EventKind::RunStart | EventKind::RunEnd))
    };
    let sites: [(&str, &str, &str); 2] = [
        (pivot.fail_loc.as_str(), pivot.fail_op.as_str(), pivot.fail_tid.as_str()),
        (pivot.pass_loc.as_str(), pivot.pass_op.as_str(), pivot.pass_tid.as_str()),
    ];

    let distinct_sites = (sites[0].0, sites[0].1) != (sites[1].0, sites[1].1);
    let distinct_tids_required = sites[0].2.trim() != sites[1].2.trim();
    let shared_res = flipped
        .map(|f| f.shared_resource.trim())
        .filter(|r| !r.is_empty());

    let mut matched: [Option<&'a CanonicalEvent>; 2] = [None, None];
    let mut used_steps: BTreeSet<u64> = BTreeSet::new();
    let mut claimed_locs: Vec<(&str, &str)> = Vec::new();

    // Pass 1 — Tier (i): exact `(loc, op)` + non-empty thread + compatible resource (if any)
    // when `loc` is non-empty. Prefers matching original thread role and distinct threads across
    // the pair while allowing thread-number drift (e.g. T0/T1 renumbering after refactor).
    for (idx, &(loc, op, expected_tid)) in sites.iter().enumerate() {
        if loc.is_empty() {
            continue;
        }
        let other_tid = matched[1 - idx].map(|e| e.tid.trim());
        let mut exact: Vec<&CanonicalEvent> = candidates()
            .filter(|e| {
                !used_steps.contains(&e.step)
                    && !e.tid.trim().is_empty()
                    && e.loc == loc
                    && e.op == op
                    && shared_res.is_none_or(|res| resources_compatible(&e.res, res))
            })
            .collect();
        exact.sort_by_key(|e| {
            let same_tid_penalty = if (distinct_tids_required || shared_res.is_some())
                && other_tid.is_some_and(|t| t == e.tid.trim())
            {
                1u8
            } else {
                0u8
            };
            (
                same_tid_penalty,
                tid_mismatch_rank(e, expected_tid),
                e.step.abs_diff(pivot.step),
                e.step,
            )
        });
        if let Some(ev) = exact.into_iter().next() {
            used_steps.insert(ev.step);
            if distinct_sites && !ev.loc.is_empty() {
                claimed_locs.push((ev.loc.as_str(), ev.op.as_str()));
            }
            matched[idx] = Some(ev);
        }
    }

    // Pass 2 — Tier (ii): empty pivot locations matched via compatible shared resource + op.
    if let Some(res) = shared_res {
        for (idx, &(loc, op, expected_tid)) in sites.iter().enumerate() {
            if matched[idx].is_some() || !loc.is_empty() || op.is_empty() {
                continue;
            }
            let other_tid = matched[1 - idx].map(|e| e.tid.trim());
            let other = sites[1 - idx];
            let is_excluded = |e: &CanonicalEvent| -> bool {
                if used_steps.contains(&e.step) {
                    return true;
                }
                if !distinct_sites {
                    return false;
                }
                if e.loc == other.0 && e.op == other.1 {
                    return true;
                }
                claimed_locs
                    .iter()
                    .any(|&(cloc, cop)| e.loc == cloc && e.op == cop)
            };
            let mut shared: Vec<&CanonicalEvent> = candidates()
                .filter(|e| {
                    !e.tid.trim().is_empty()
                        && resources_compatible(&e.res, res)
                        && e.op == op
                        && !is_excluded(e)
                })
                .collect();
            shared.sort_by_key(|e| {
                let same_tid_penalty = if (distinct_tids_required || shared_res.is_some())
                    && other_tid.is_some_and(|t| t == e.tid.trim())
                {
                    1u8
                } else {
                    0u8
                };
                (
                    same_tid_penalty,
                    tid_mismatch_rank(e, expected_tid),
                    e.step.abs_diff(pivot.step),
                    e.step,
                )
            });
            if let Some(ev) = shared.into_iter().next() {
                used_steps.insert(ev.step);
                if distinct_sites && !ev.loc.is_empty() {
                    claimed_locs.push((ev.loc.as_str(), ev.op.as_str()));
                }
                matched[idx] = Some(ev);
            }
        }
    }

    // Pass 3 — Diagnostic candidates only (location-only, wrong resource/thread, or nearby +-8 lines):
    // surfaced in explanations, never sufficient for `FIXED`.
    let mut diagnostic_notes: Vec<String> = Vec::new();
    for (idx, &(loc, op, expected_tid)) in sites.iter().enumerate() {
        if matched[idx].is_some() || loc.is_empty() {
            continue;
        }
        let other = sites[1 - idx];
        let is_other_claimed_loc = |e: &CanonicalEvent| -> bool {
            distinct_sites
                && ((e.loc == other.0 && e.op == other.1)
                    || claimed_locs
                        .iter()
                        .any(|&(cloc, cop)| e.loc == cloc && e.op == cop))
        };
        if let Some(ev) = candidates()
            .filter(|e| !used_steps.contains(&e.step) && !is_other_claimed_loc(e) && e.loc == loc && e.op == op)
            .min_by_key(|e| (e.step.abs_diff(pivot.step), e.step))
        {
            diagnostic_notes.push(format!(
                "diagnostic candidate at '{loc}' ({op}) had incompatible resource {:?} / thread '{}' (expected resource {:?}, thread '{}')",
                ev.res,
                ev.tid,
                shared_res.unwrap_or(""),
                if expected_tid.is_empty() { "*" } else { expected_tid }
            ));
        } else if let Some(ev) = candidates()
            .filter(|e| !used_steps.contains(&e.step) && e.loc == loc)
            .min_by_key(|e| (e.step.abs_diff(pivot.step), e.step))
        {
            diagnostic_notes.push(format!(
                "diagnostic location-only candidate at '{loc}' (observed op='{}', res={:?}, tid='{}')",
                ev.op, ev.res, ev.tid
            ));
        } else if let Some((sf, sl)) = split_loc_line(loc) {
            let mut nearby: Vec<&CanonicalEvent> = candidates()
                .filter(|e| {
                    !used_steps.contains(&e.step)
                        && !is_other_claimed_loc(e)
                        && split_loc_line(&e.loc)
                            .is_some_and(|(file, line)| file == sf && line.abs_diff(sl) <= 8)
                })
                .collect();
            nearby.sort_by_key(|e| {
                let op_mismatch = u8::from(e.op != op);
                let res_mismatch = u8::from(
                    shared_res.is_some_and(|res| !resources_compatible(&e.res, res)),
                );
                let line_diff = split_loc_line(&e.loc)
                    .map(|(_, line)| line.abs_diff(sl))
                    .unwrap_or(u64::MAX);
                (op_mismatch, res_mismatch, line_diff, e.step.abs_diff(pivot.step), e.step)
            });
            if let Some(ev) = nearby.into_iter().next() {
                diagnostic_notes.push(format!(
                    "diagnostic nearby-line candidate near '{loc}' at '{}' (op='{}', res={:?}, tid='{}') is not sufficient for FIXED",
                    ev.loc, ev.op, ev.res, ev.tid
                ));
            }
        }
    }

    let mut conflict_gap = None;
    if let [Some(ev_fail), Some(ev_pass)] = matched {
        if (distinct_tids_required || shared_res.is_some())
            && ev_fail.tid.trim() == ev_pass.tid.trim()
        {
            conflict_gap = Some(format!(
                "both pivot anchors executed on '{}' instead of distinct conflicting threads",
                ev_fail.tid
            ));
        } else if let Some(res) = shared_res {
            if !events_have_conflict_evidence(ev_fail, ev_pass) {
                conflict_gap = Some(format!(
                    "matched anchors on shared resource '{}' lack conflicting access/sync evidence ({} vs {})",
                    res,
                    format_event_summary(ev_fail),
                    format_event_summary(ev_pass)
                ));
            }
        }
    }

    let mut anchors = Vec::new();
    let mut uncovered_sites = Vec::new();
    for (site, ev_opt) in sites.into_iter().zip(matched) {
        match ev_opt {
            Some(ev) => anchors.push(ev),
            None => uncovered_sites.push((site.0.to_string(), site.1.to_string())),
        }
    }
    anchors.sort_by_key(|e| (e.step.abs_diff(pivot.step), e.step));
    PivotAnchorCoverage {
        anchors,
        uncovered_sites,
        diagnostic_notes,
        conflict_gap,
    }
}

fn merge_outcome_breakdown(dst: &mut OutcomeBreakdown, src: &OutcomeBreakdown) {
    dst.target_pass += src.target_pass;
    dst.target_failure += src.target_failure;
    dst.instrumentation_abort += src.instrumentation_abort;
    dst.environment_failure += src.environment_failure;
    dst.harness_error += src.harness_error;
    dst.target_not_reached += src.target_not_reached;
    dst.step_budget_exhausted += src.step_budget_exhausted;
}

fn validate_exact_replay_pivot_evidence(
    pivot: &ProofPivot,
    p_dir: &Path,
    f_dir: &Path,
) -> std::result::Result<(), String> {
    if pivot.step == 0 {
        return Err("pivot step must be >= 1".to_string());
    }
    let pass_tid = parse_tid_str(&pivot.pass_tid)
        .ok_or_else(|| format!("unparseable pivot passTid '{}'", pivot.pass_tid))?;
    let fail_tid = parse_tid_str(&pivot.fail_tid)
        .ok_or_else(|| format!("unparseable pivot failTid '{}'", pivot.fail_tid))?;
    if pass_tid == fail_tid {
        return Err(format!(
            "pivot passTid and failTid cannot both resolve to T{pass_tid}"
        ));
    }
    let idx = usize::try_from(pivot.step - 1)
        .map_err(|_| format!("pivot step {} exceeds addressable range", pivot.step))?;

    let p_sched = Schedule::read_from_file(&p_dir.join("schedule.bin"))
        .map_err(|e| format!("stored passTwin schedule.bin unreadable: {e:#}"))?;
    let f_sched = Schedule::read_from_file(&f_dir.join("schedule.bin"))
        .map_err(|e| format!("stored failTwin schedule.bin unreadable: {e:#}"))?;

    if p_sched.steps.len() <= idx {
        return Err(format!(
            "stored passTwin schedule has {} step(s), shorter than pivot step {}",
            p_sched.steps.len(),
            pivot.step
        ));
    }
    if f_sched.steps.len() <= idx {
        return Err(format!(
            "stored failTwin schedule has {} step(s), shorter than pivot step {}",
            f_sched.steps.len(),
            pivot.step
        ));
    }
    if p_sched.steps[idx].thread_id != pass_tid {
        return Err(format!(
            "stored passTwin schedule chose T{} at step {}, contradicting pivot passTid T{}",
            p_sched.steps[idx].thread_id, pivot.step, pass_tid
        ));
    }
    if f_sched.steps[idx].thread_id != fail_tid {
        return Err(format!(
            "stored failTwin schedule chose T{} at step {}, contradicting pivot failTid T{}",
            f_sched.steps[idx].thread_id, pivot.step, fail_tid
        ));
    }
    if p_sched.steps[..idx] != f_sched.steps[..idx] {
        return Err(format!(
            "stored twin schedules have mismatching pre-pivot prefixes before step {}",
            pivot.step
        ));
    }

    let p_receipt = crate::evidence::read_decision_receipt(p_dir, pivot.step)
        .map_err(|e| format!("stored passTwin decision receipt unreadable: {e:#}"))?
        .ok_or_else(|| {
            format!(
                "stored passTwin has no decision receipt at pivot step {}",
                pivot.step
            )
        })?;
    let f_receipt = crate::evidence::read_decision_receipt(f_dir, pivot.step)
        .map_err(|e| format!("stored failTwin decision receipt unreadable: {e:#}"))?
        .ok_or_else(|| {
            format!(
                "stored failTwin has no decision receipt at pivot step {}",
                pivot.step
            )
        })?;
    if p_receipt.observed_tid != pass_tid {
        return Err(format!(
            "passTwin decision receipt observed T{} at step {}, expected T{}",
            p_receipt.observed_tid, pivot.step, pass_tid
        ));
    }
    if f_receipt.observed_tid != fail_tid {
        return Err(format!(
            "failTwin decision receipt observed T{} at step {}, expected T{}",
            f_receipt.observed_tid, pivot.step, fail_tid
        ));
    }
    if p_receipt.prefix_digest != f_receipt.prefix_digest {
        return Err(format!(
            "stored twin decision receipts disagree on pre-pivot prefix before step {}",
            pivot.step
        ));
    }
    Ok(())
}

/// A fresh run of the current code failed with the proof's fingerprint. Try to establish a fresh
/// single-switch witness on it; never hand back the input proof's twins as re-verified.
fn still_failing_result(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    proof: &CausalProof,
    fail_rec: &RunRecord,
    deciding_step: Option<u64>,
    probes: usize,
    bd: OutcomeBreakdown,
    template_req: Option<&RunRequest>,
) -> Result<CausalProof> {
    let cfg = ProveConfig {
        max_probes: 24,
        deciding_step,
        template_req: template_req.cloned(),
        ..ProveConfig::default()
    };
    let fresh = prove_schedule_causation(store, adapter, &fail_rec.run_id, &cfg)?;
    let fingerprint = crate::evidence::FailureFingerprint::of(fail_rec)
        .map(|f| f.describe())
        .unwrap_or_default();
    if fresh.verdict == ProofVerdict::ProvenCausal {
        let mut out = fresh;
        out.probes_executed += probes;
        merge_outcome_breakdown(&mut out.outcome_breakdown, &bd);
        out.explanation = format!(
            "Not fixed: the failure still reproduces on the current code (fresh run '{}', {fingerprint}) and a fresh single-switch witness was established. {}",
            fail_rec.run_id, out.explanation
        );
        return Ok(out);
    }
    let mut combined_bd = bd;
    merge_outcome_breakdown(&mut combined_bd, &fresh.outcome_breakdown);
    let mut out = inconclusive_verification(
        proof,
        "still_failing",
        format!(
            "Not fixed: the failure still reproduces on the current code (fresh run '{}', {fingerprint}), but no fresh single-switch witness was established ({}: {}). The twins recorded in the input proof were not re-verified.",
            fail_rec.run_id, fresh.cause_kind, fresh.explanation
        ),
        probes + fresh.probes_executed,
        combined_bd,
    );
    out.fail_twin = Some(TwinRunSummary::from_record(fail_rec));
    out.pass_twin = None;
    out.minimal_events_diff.clear();
    Ok(out)
}

/// Re-verify a `PROVEN_CAUSAL` (or re-verifiable schedule) proof against the current code.
fn verify_schedule_proof(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    proof: &CausalProof,
    template_req: Option<&RunRequest>,
) -> Result<CausalProof> {
    use crate::evidence::{read_decision_receipt, EvidenceRole};
    let pivot = proof
        .pivot
        .as_ref()
        .context("schedule proof missing pivot")?;
    let mut probes = 0usize;
    let mut bd = OutcomeBreakdown::default();
    let mut transient: Vec<String> = Vec::new();
    let reference = proof_failure_fingerprint(proof);
    let reference_text = describe_reference_fingerprint(reference.as_ref());

    let proof_launch_policy = {
        let mut p = proof
            .replay_config
            .as_ref()
            .map(ProofReplayConfig::launch_policy)
            .unwrap_or_default();
        if let Some((rec, dir)) = find_validated_store_record(store, proof) {
            let dp = load_recorded_launch_policy(&rec, Some(&dir));
            if dp.empty_home {
                p.empty_home = true;
                p.no_warm_pool = true;
            }
            if dp.empty_path {
                p.empty_path = true;
                p.no_warm_pool = true;
            }
        }
        let ap = adapter.launch_policy_override();
        if ap.empty_home {
            p.empty_home = true;
            p.no_warm_pool = true;
        }
        if ap.empty_path {
            p.empty_path = true;
            p.no_warm_pool = true;
        }
        p
    };
    let wrapped_adapter;
    let adapter: &dyn WorkerAdapter =
        if proof_launch_policy.empty_home || proof_launch_policy.empty_path {
            wrapped_adapter = LaunchPolicyRefAdapter::new(adapter, proof_launch_policy.clone());
            &wrapped_adapter
        } else {
            adapter
        };

    // A. Exact path: the stored twins are the proof's twins (eligible, matching status, non-empty
    // event hash, failure fingerprint, AND matching replayConfig metadata), their stored schedules and
    // decision receipts agree with the claimed pivot, and both still replay identically under
    // reconstructed policy.
    if let (Some(pt), Some(ft)) = (&proof.pass_twin, &proof.fail_twin) {
        if let (Ok((p_rec, p_dir)), Ok((f_rec, f_dir))) = (
            store.read_run_record(&pt.run_id),
            store.read_run_record(&ft.run_id),
        ) {
            if twin_summary_matches(pt, &p_rec, EvidenceRole::PassingTwin)
                && twin_summary_matches(ft, &f_rec, EvidenceRole::FailingTwin)
                && validate_stored_record_against_proof(proof, &p_rec, StoredRecordRole::PassTwin)
                    .is_ok()
                && validate_stored_record_against_proof(proof, &f_rec, StoredRecordRole::FailTwin)
                    .is_ok()
                && p_dir.join("schedule.bin").is_file()
                && f_dir.join("schedule.bin").is_file()
            {
                if let Err(reason) = validate_exact_replay_pivot_evidence(pivot, &p_dir, &f_dir) {
                    return Ok(inconclusive_verification(
                        proof,
                        "inconsistent_pivot_evidence",
                        format!("Schedule verification is inconclusive: {reason}."),
                        probes,
                        bd,
                    ));
                }
                let mut prove_cfg = ProveConfig::default();
                prove_cfg.template_req = template_req.cloned();
                let mut p_req =
                    build_request_from_record_with_dir(&p_rec, &prove_cfg, Some(&p_dir));
                let mut f_req =
                    build_request_from_record_with_dir(&f_rec, &prove_cfg, Some(&f_dir));
                apply_replay_policy_to_twin_request(
                    &mut p_req,
                    Some(&p_rec),
                    proof.replay_config.as_ref(),
                    template_req,
                );
                apply_replay_policy_to_twin_request(
                    &mut f_req,
                    Some(&f_rec),
                    proof.replay_config.as_ref(),
                    template_req,
                );
                if let Err(err) = validate_reconstructed_policy(
                    &f_req,
                    true,
                    proof.replay_config.as_ref(),
                    template_req,
                ) {
                    return Ok(inconclusive_verification(
                        proof,
                        "verification_policy_unreconstructible",
                        format!("Schedule verification is inconclusive: {err}."),
                        probes,
                        bd,
                    ));
                }
                let p_res = replay_run_and_verify_detailed(
                    store,
                    adapter,
                    &p_rec,
                    &p_req,
                    &mut probes,
                    None,
                    &mut bd,
                    false,
                )?;
                if let Some(ref p_replay_rec) = p_res.record {
                    match classify_fresh_run(p_replay_rec, reference.as_ref()) {
                        FreshRunClass::MatchingFailure => {
                            return still_failing_result(
                                store,
                                adapter,
                                proof,
                                p_replay_rec,
                                None,
                                probes,
                                bd,
                                Some(&f_req),
                            );
                        }
                        FreshRunClass::OtherFailure => {
                            return Ok(inconclusive_verification(
                                proof,
                                "verification_unexpected_failure",
                                format!(
                                    "Pass-twin replay during verification failed unexpectedly ({reference_text}): {}. Nothing about the fix can be concluded; inspect that run.",
                                    describe_fresh_run(p_replay_rec)
                                ),
                                probes,
                                bd,
                            ));
                        }
                        FreshRunClass::Unexpected
                            if p_replay_rec.status != RunStatus::Divergence =>
                        {
                            return Ok(inconclusive_verification(
                                proof,
                                "verification_unexpected_failure",
                                format!(
                                    "Pass-twin replay during verification produced an unexpected outcome ({reference_text}): {}. Nothing about the fix can be concluded; inspect that run.",
                                    describe_fresh_run(p_replay_rec)
                                ),
                                probes,
                                bd,
                            ));
                        }
                        FreshRunClass::Pass | FreshRunClass::Unexpected => {}
                    }
                }

                let f_res = replay_run_and_verify_detailed(
                    store,
                    adapter,
                    &f_rec,
                    &f_req,
                    &mut probes,
                    None,
                    &mut bd,
                    false,
                )?;
                if p_res.equivalent && f_res.equivalent {
                    if let Some(ref rec) = p_res.record {
                        transient.push(rec.run_id.clone());
                    }
                    if let Some(ref rec) = f_res.record {
                        transient.push(rec.run_id.clone());
                    }
                    delete_transient_runs(store, &transient);
                    let mut out = proof.clone();
                    out.verdict = ProofVerdict::ProvenCausal;
                    out.cause_kind = "single_schedule_switch".to_string();
                    out.necessity_proven = true;
                    out.sufficiency_proven = true;
                    out.verification.pass_replayed_identical = true;
                    out.verification.fail_replayed_identical = true;
                    out.probes_executed = probes;
                    out.outcome_breakdown = bd;
                    out.explanation = format!(
                        "Not fixed: both twins recorded in the proof ('{}' and '{}') replayed bit-identically on the current code (same status and event hash), so the code under test is unchanged and the bug is still present. Pivot: at step {} scheduling {} instead of {} turns {} into PASS.",
                        pt.run_id, ft.run_id, pivot.step, pivot.pass_tid, pivot.fail_tid, ft.status
                    );
                    return Ok(out);
                }

                if let Some(ref p_replay_rec) = p_res.record {
                    transient.push(p_replay_rec.run_id.clone());
                }
                if let Some(ref f_replay_rec) = f_res.record {
                    match classify_fresh_run(f_replay_rec, reference.as_ref()) {
                        FreshRunClass::MatchingFailure => {
                            delete_transient_runs(store, &transient);
                            return still_failing_result(
                                store,
                                adapter,
                                proof,
                                f_replay_rec,
                                None,
                                probes,
                                bd,
                                Some(&f_req),
                            );
                        }
                        FreshRunClass::OtherFailure => {
                            delete_transient_runs(store, &transient);
                            return Ok(inconclusive_verification(
                                proof,
                                "verification_unexpected_failure",
                                format!(
                                    "Fail-twin replay during verification failed with a different failure ({reference_text}): {}. Nothing about the fix can be concluded; inspect that run.",
                                    describe_fresh_run(f_replay_rec)
                                ),
                                probes,
                                bd,
                            ));
                        }
                        FreshRunClass::Unexpected
                            if f_replay_rec.status != RunStatus::Divergence =>
                        {
                            delete_transient_runs(store, &transient);
                            return Ok(inconclusive_verification(
                                proof,
                                "verification_unexpected_failure",
                                format!(
                                    "Fail-twin replay during verification produced an unexpected outcome ({reference_text}): {}. Nothing about the fix can be concluded; inspect that run.",
                                    describe_fresh_run(f_replay_rec)
                                ),
                                probes,
                                bd,
                            ));
                        }
                        FreshRunClass::Pass | FreshRunClass::Unexpected => {
                            transient.push(f_replay_rec.run_id.clone());
                        }
                    }
                }
            }
        }
    }

    // B. Fresh campaign on the current code.
    let mut base_req = match fallback_request_for_proof_with_template(Some(store), proof, template_req)
    {
        Ok(req) => req,
        Err(err) => {
            delete_transient_runs(store, &transient);
            return Ok(inconclusive_verification(
                proof,
                "verification_policy_unreconstructible",
                format!("Schedule verification is inconclusive: {err}."),
                probes,
                bd,
            ));
        }
    };
    let still_failing_template = base_req.clone();
    base_req.mode = RunMode::Check;
    base_req.no_cache = true;
    base_req.pass_fast = false;
    base_req.forced_step = None;
    base_req.forced_tid = None;
    base_req.record_branch_points = true;

    let mut fresh_runs = 0usize;
    let mut runs_reaching = 0usize;
    let mut anchors_exercised = 0usize;
    let mut anchors_excluded = 0usize;
    let mut forced_confirmed = 0usize;
    let mut gaps: Vec<String> = Vec::new();
    let mut still_failing: Option<(RunRecord, Option<u64>)> = None;
    let mut unexpected: Option<String> = None;

    'seeds: for offset in 0..3u64 {
        let mut req = base_req.clone();
        req.seed = base_req.seed.wrapping_add(offset);
        probes += 1;
        fresh_runs += 1;
        let rec = execute_single_run(store, adapter, &req)?;
        bd.add_outcome(classify_outcome(&rec));
        match classify_fresh_run(&rec, reference.as_ref()) {
            FreshRunClass::Pass => {}
            FreshRunClass::MatchingFailure => {
                still_failing = Some((rec, None));
                break;
            }
            FreshRunClass::OtherFailure | FreshRunClass::Unexpected => {
                unexpected = Some(describe_fresh_run(&rec));
                break;
            }
        }
        let t_dir = store.root().join(&rec.run_id);
        transient.push(rec.run_id.clone());
        let events = read_events_or_empty(&t_dir)?;
        let coverage = pivot_anchor_events(&events, pivot, proof.flipped_order.as_ref());
        for note in &coverage.diagnostic_notes {
            gaps.push(format!(
                "fresh run '{}' (seed {}): {note}",
                rec.run_id, rec.seed
            ));
        }
        if let Some(conflict_gap) = &coverage.conflict_gap {
            gaps.push(format!(
                "fresh run '{}' (seed {}): {conflict_gap}",
                rec.run_id, rec.seed
            ));
        }
        if coverage.anchors.is_empty() {
            gaps.push(format!(
                "fresh run '{}' (seed {}) never reached the pivot sites",
                rec.run_id, rec.seed
            ));
            continue;
        }
        if coverage.uncovered_sites.is_empty()
            && coverage.anchors.len() == 2
            && coverage.conflict_gap.is_none()
        {
            runs_reaching += 1;
        } else {
            for (loc, op) in &coverage.uncovered_sites {
                let loc_disp = if loc.is_empty() { "<empty>" } else { loc.as_str() };
                let op_disp = if op.is_empty() { "<empty>" } else { op.as_str() };
                gaps.push(format!(
                    "fresh run '{}' (seed {}) never reached pivot site '{}' ({})",
                    rec.run_id, rec.seed, loc_disp, op_disp
                ));
            }
        }
        let anchors = coverage.anchors;
        let bp_path = t_dir.join("branch_points.json");
        let manifest = bp_path
            .is_file()
            .then(|| read_branch_points_manifest(&bp_path));
        // Unconditionally verify decision-manifest completeness even when anchors matched a listed point.
        match &manifest {
            Some(Ok(m)) => {
                if let Err(reason) = m.completeness() {
                    gaps.push(format!(
                        "fresh run '{}' (seed {}) has an incomplete decision manifest ({reason})",
                        rec.run_id, rec.seed
                    ));
                }
            }
            Some(Err(err)) => gaps.push(format!(
                "fresh run '{}' (seed {}) has an unreadable decision manifest ({err:#})",
                rec.run_id, rec.seed
            )),
            None => gaps.push(format!(
                "fresh run '{}' (seed {}) has no decision manifest, so alternative schedules were not recorded",
                rec.run_id, rec.seed
            )),
        }
        let points: &[BranchPoint] = match &manifest {
            Some(Ok(m)) => &m.points,
            _ => &[],
        };
        let mut forked_steps: BTreeSet<u64> = BTreeSet::new();
        // JVM labels the chosen thread's first event k+1, Python sometimes k: when both decisions
        // are branch points, both are exercised (an anchor with neither maps to `None`).
        let anchor_decisions: Vec<(&CanonicalEvent, Option<&BranchPoint>)> = anchors
            .into_iter()
            .flat_map(|e| {
                let bps: Vec<&BranchPoint> = [e.step.checked_sub(1), Some(e.step)]
                    .into_iter()
                    .flatten()
                    .filter(|&s| s > 0)
                    .filter_map(|s| points.iter().find(|bp| bp.step == s))
                    .collect();
                if bps.is_empty() {
                    vec![(e, None)]
                } else {
                    bps.into_iter().map(|bp| (e, Some(bp))).collect()
                }
            })
            .collect();
        for (_e, bp) in anchor_decisions {
            let Some(bp) = bp else {
                if let Some(Ok(m)) = &manifest {
                    if m.completeness().is_ok() {
                        anchors_excluded += 1;
                    }
                }
                continue;
            };
            let d = bp.step;
            if !forked_steps.insert(d) {
                continue;
            }
            let parent_receipt = read_decision_receipt(&t_dir, d).ok().flatten();
            let mut tids = vec![bp.chosen_tid];
            for &alt in &bp.alternatives {
                if !tids.contains(&alt) {
                    tids.push(alt);
                }
            }
            let mut exercised = true;
            if tids.len() > 8 {
                // An order that was not exercised is a gap, never a silent pass.
                exercised = false;
                gaps.push(format!(
                    "decision at step {d} of run '{}' has {} enabled threads; only the first 8 were exercised",
                    rec.run_id,
                    tids.len()
                ));
                tids.truncate(8);
            }
            for tid in tids {
                let fork_req = build_pass_fork_request(&req, &rec, &t_dir, d, tid, req.depth);
                probes += 1;
                let child = execute_single_run(store, adapter, &fork_req)?;
                bd.add_outcome(classify_outcome(&child));
                let child_receipt =
                    read_decision_receipt(&store.root().join(&child.run_id), d)
                        .ok()
                        .flatten();
                let receipt_matches = matches!(
                    (&parent_receipt, &child_receipt),
                    (Some(parent), Some(r))
                        if r.observed_tid == tid && r.prefix_digest == parent.prefix_digest
                );
                match classify_fresh_run(&child, reference.as_ref()) {
                    FreshRunClass::MatchingFailure => {
                        still_failing = Some((child, Some(d)));
                        break 'seeds;
                    }
                    FreshRunClass::Pass if receipt_matches => {
                        forced_confirmed += 1;
                        transient.push(child.run_id);
                    }
                    FreshRunClass::Pass => {
                        exercised = false;
                        let detail = match (&parent_receipt, &child_receipt) {
                            (None, _) => "parent decision receipt missing".to_string(),
                            (_, None) => "the schedule shows no decision".to_string(),
                            (Some(_), Some(r)) if r.observed_tid != tid => {
                                format!("the schedule shows T{}", r.observed_tid)
                            }
                            (Some(_), Some(_)) => {
                                format!("child schedule prefix diverged before step {d}")
                            }
                        };
                        gaps.push(format!(
                            "forced choice T{tid} at step {d} of run '{}' was not observed ({detail})",
                            rec.run_id
                        ));
                        transient.push(child.run_id);
                    }
                    FreshRunClass::OtherFailure | FreshRunClass::Unexpected => {
                        exercised = false;
                        gaps.push(format!(
                            "forced choice T{tid} at step {d} of run '{}' did not pass: {}",
                            rec.run_id,
                            describe_fresh_run(&child)
                        ));
                    }
                }
            }
            if exercised {
                anchors_exercised += 1;
            }
        }
    }

    let reference_text = describe_reference_fingerprint(reference.as_ref());
    if let Some((fail_rec, deciding_step)) = still_failing {
        delete_transient_runs(store, &transient);
        return still_failing_result(
            store,
            adapter,
            proof,
            &fail_rec,
            deciding_step,
            probes,
            bd,
            Some(&still_failing_template),
        );
    }
    delete_transient_runs(store, &transient);
    if let Some(desc) = unexpected {
        return Ok(inconclusive_verification(
            proof,
            "verification_unexpected_failure",
            format!(
                "Verification produced an outcome that is neither an evidence-eligible pass nor the proof's failure ({reference_text}): {desc}. Nothing about the fix can be concluded; inspect that run."
            ),
            probes,
            bd,
        ));
    }
    if fresh_runs == 3
        && runs_reaching == fresh_runs
        && gaps.is_empty()
        && (anchors_exercised > 0 || anchors_excluded > 0)
    {
        let mut out = proof.clone();
        out.verdict = ProofVerdict::Fixed;
        out.cause_kind = "fixed".to_string();
        out.necessity_proven = false;
        out.sufficiency_proven = false;
        out.verification = ProofVerification::default();
        out.probes_executed = probes;
        out.outcome_breakdown = bd;
        out.explanation = format!(
            "Fixed on the current code: {fresh_runs} fresh schedules passed and each reached the pivot sites; {forced_confirmed} forced choice(s) at {anchors_exercised} pivot decision(s) passed with confirmed decision receipts; {anchors_excluded} pivot site(s) had no alternative thread enabled (complete decision manifest). The twins in this file are the original bug evidence. Confirm statistically with `rewind check --seeds 200`."
        );
        return Ok(out);
    }
    Ok(inconclusive_verification(
        proof,
        "not_reproduced",
        format!(
            "The failure ({reference_text}) did not reproduce, but the fix is not established: the pivot sites were reached in {runs_reaching}/{fresh_runs} fresh runs; {}. Run `rewind check --seeds 200` to measure the fix statistically.",
            if gaps.is_empty() {
                "no gap recorded".to_string()
            } else {
                gaps.join("; ")
            }
        ),
        probes,
        bd,
    ))
}

/// Re-verify a deterministic (depth-1) runtime proof.
fn verify_deterministic_proof(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    proof: &CausalProof,
    template_req: Option<&RunRequest>,
) -> Result<CausalProof> {
    let proof_launch_policy = {
        let mut p = proof
            .replay_config
            .as_ref()
            .map(ProofReplayConfig::launch_policy)
            .unwrap_or_default();
        if let Some((rec, dir)) = find_validated_store_record(store, proof) {
            let dp = load_recorded_launch_policy(&rec, Some(&dir));
            if dp.empty_home {
                p.empty_home = true;
                p.no_warm_pool = true;
            }
            if dp.empty_path {
                p.empty_path = true;
                p.no_warm_pool = true;
            }
        }
        let ap = adapter.launch_policy_override();
        if ap.empty_home {
            p.empty_home = true;
            p.no_warm_pool = true;
        }
        if ap.empty_path {
            p.empty_path = true;
            p.no_warm_pool = true;
        }
        p
    };
    let wrapped_adapter;
    let adapter: &dyn WorkerAdapter =
        if proof_launch_policy.empty_home || proof_launch_policy.empty_path {
            wrapped_adapter = LaunchPolicyRefAdapter::new(adapter, proof_launch_policy);
            &wrapped_adapter
        } else {
            adapter
        };
    let reference = proof_failure_fingerprint(proof);
    let reference_text = describe_reference_fingerprint(reference.as_ref());
    let mut req = match fallback_request_for_proof_with_template(Some(store), proof, template_req)
    {
        Ok(req) => req,
        Err(err) => {
            return Ok(inconclusive_verification(
                proof,
                "verification_policy_unreconstructible",
                format!("Deterministic verification is inconclusive: {err}."),
                0,
                OutcomeBreakdown::default(),
            ));
        }
    };
    req.mode = RunMode::Check;
    req.strategy = StrategyKind::Pct;
    req.depth = 1;
    req.no_cache = true;
    req.pass_fast = false;
    req.forced_step = None;
    req.forced_tid = None;
    req.record_branch_points = true;

    let mut probes = 0usize;
    let mut bd = OutcomeBreakdown::default();
    let mut transient: Vec<String> = Vec::new();
    let mut seeds_passed = 0usize;
    // Schedule-independence certificate of a fresh depth-1 run (same as `prove_schedule_causation`
    // step 4): a complete decision manifest with zero decision points and no asyncio ready-queue
    // choice. Without it one serial order per seed says nothing about the other orders.
    let certify = |run_id: &str| -> std::result::Result<(), String> {
        let dir = store.root().join(run_id);
        let decisions = recorded_decision_count(&dir)
            .map_err(|why| format!("decision points unknown: {why}"))?;
        if decisions > 0 {
            return Err(format!("{decisions} decision point(s) recorded"));
        }
        let events = read_events_or_empty(&dir).map_err(|e| format!("trace unreadable: {e:#}"))?;
        if events.is_empty() {
            return Err("trace is empty (no events recorded)".to_string());
        }
        let ready = events.iter().filter(|e| is_asyncio_ready_choice(e)).count();
        if ready > 0 {
            return Err(format!("{ready} asyncio ready-queue choice(s) recorded"));
        }
        Ok(())
    };
    let mut pass_certificate: Option<std::result::Result<(), String>> = None;
    for offset in 0..3u64 {
        let mut run_req = req.clone();
        run_req.seed = req.seed.wrapping_add(offset);
        probes += 1;
        let rec = execute_single_run(store, adapter, &run_req)?;
        bd.add_outcome(classify_outcome(&rec));
        match classify_fresh_run(&rec, reference.as_ref()) {
            FreshRunClass::Pass => {
                seeds_passed += 1;
                if offset == 0 {
                    let cert = certify(&rec.run_id);
                    let certified = cert.is_ok();
                    pass_certificate = Some(cert);
                    transient.push(rec.run_id.clone());
                    if certified {
                        break;
                    }
                } else {
                    transient.push(rec.run_id.clone());
                }
            }
            FreshRunClass::MatchingFailure if offset == 0 => {
                delete_transient_runs(store, &transient);
                let replayed = replay_run_and_verify_counted(
                    store,
                    adapter,
                    &rec,
                    &run_req,
                    &mut probes,
                    None,
                    &mut bd,
                )?;
                let certificate = if replayed { certify(&rec.run_id) } else { Err(String::new()) };
                let proven = replayed && certificate.is_ok();
                let mut out = proof.clone();
                out.verdict = if proven {
                    ProofVerdict::ProvenDeterministic
                } else {
                    ProofVerdict::Inconclusive
                };
                out.cause_kind = if proven {
                    "deterministic_bug".to_string()
                } else {
                    "still_failing".to_string()
                };
                out.necessity_proven = proven;
                out.sufficiency_proven = proven;
                out.pass_twin = None;
                out.fail_twin = Some(TwinRunSummary::from_record(&rec));
                out.verification = ProofVerification {
                    pass_replayed_identical: false,
                    fail_replayed_identical: replayed,
                    prefix_identical: replayed,
                };
                out.common_prefix_steps = rec.steps;
                out.probes_executed = probes;
                out.outcome_breakdown = bd;
                out.explanation = if proven {
                    format!(
                        "Not fixed: the failure ({reference_text}) still reproduces with 0 schedule switches (PCT depth=1, seed={}) in fresh run '{}', which replays identically, and its complete decision manifest records zero decision points.",
                        rec.seed, rec.run_id
                    )
                } else if replayed {
                    let why = certificate.as_ref().err().cloned().unwrap_or_default();
                    format!(
                        "Not fixed: the failure ({reference_text}) still reproduces at depth 1 (seed={}) in fresh run '{}' and replays identically, but schedule-independence is not certified ({why}), so the bug is not re-proven deterministic.",
                        rec.seed, rec.run_id
                    )
                } else {
                    format!(
                        "Not fixed: the failure ({reference_text}) still reproduces in fresh run '{}' (depth=1, seed={}), but that run did not replay identically, so determinism is not re-established.",
                        rec.run_id, rec.seed
                    )
                };
                return Ok(out);
            }
            FreshRunClass::MatchingFailure => {
                delete_transient_runs(store, &transient);
                let mut out = inconclusive_verification(
                    proof,
                    "still_failing",
                    format!(
                        "Not fixed: the depth-1 run with the proof seed passed, but seed {} still fails with the proof's failure ({reference_text}) in fresh run '{}'.",
                        rec.seed, rec.run_id
                    ),
                    probes,
                    bd,
                );
                out.fail_twin = Some(TwinRunSummary::from_record(&rec));
                return Ok(out);
            }
            FreshRunClass::OtherFailure | FreshRunClass::Unexpected => {
                delete_transient_runs(store, &transient);
                return Ok(inconclusive_verification(
                    proof,
                    "verification_unexpected_failure",
                    format!(
                        "Verification produced an outcome that is neither an evidence-eligible pass nor the proof's failure ({reference_text}): {}. Nothing about the fix can be concluded; inspect that run.",
                        describe_fresh_run(&rec)
                    ),
                    probes,
                    bd,
                ));
            }
        }
    }
    delete_transient_runs(store, &transient);
    let why = match pass_certificate {
        Some(Ok(())) => None,
        Some(Err(why)) => Some(why),
        None => Some("no certified depth-1 pass".to_string()),
    };
    if let Some(why) = why {
        return Ok(inconclusive_verification(
            proof,
            "not_reproduced",
            format!(
                "The failure ({reference_text}) did not reproduce in {seeds_passed} depth-1 run(s), but the fix is not established: the current run with the proof seed has {why}, whose alternative orders were not exercised. Measure with `rewind check --seeds 200`."
            ),
            probes,
            bd,
        ));
    }
    let mut out = proof.clone();
    out.verdict = ProofVerdict::Fixed;
    out.cause_kind = "fixed".to_string();
    out.necessity_proven = false;
    out.sufficiency_proven = false;
    out.verification = ProofVerification::default();
    out.probes_executed = probes;
    out.outcome_breakdown = bd;
    out.explanation = "Fixed on the current code: the depth-1 run with the proof seed is an evidence-eligible pass, its complete decision manifest has zero decision points and its trace has no asyncio ready-queue choice, so no schedule can differ.".to_string();
    Ok(out)
}

fn collect_env_dims_for_factor_verify(
    reqs: &[&RunRequest],
    factor_name: &str,
) -> Vec<EnvDimension> {
    let mut by_name: BTreeMap<&'static str, EnvDimension> = BTreeMap::new();
    for req in reqs {
        for dim in env_dimensions_of_request(req) {
            by_name.entry(dim.name()).or_insert(dim);
        }
    }
    match factor_name {
        "timezone" => {
            by_name
                .entry("timezone")
                .or_insert_with(|| EnvDimension::Timezone(DEFAULT_TIMEZONE.to_string()));
        }
        "locale" => {
            by_name
                .entry("locale")
                .or_insert_with(|| EnvDimension::Locale(DEFAULT_LOCALE.to_string()));
        }
        "virtualCpus" | "virtual_cpus" => {
            by_name
                .entry("virtualCpus")
                .or_insert(EnvDimension::VirtualCpus(DEFAULT_VIRTUAL_CPUS));
        }
        "listdirShuffle" | "listdir_shuffle" => {
            by_name
                .entry("listdirShuffle")
                .or_insert(EnvDimension::ListdirShuffle);
        }
        "scrubEnv" | "scrub_env" => {
            by_name
                .entry("scrubEnv")
                .or_insert(EnvDimension::ScrubEnv);
        }
        _ => {}
    }
    by_name.into_values().collect()
}

fn normalized_factor_field_name(name: &str) -> &str {
    match name {
        "virtual_cpus" => "virtualCpus",
        "listdir_shuffle" => "listdirShuffle",
        "scrub_env" => "scrubEnv",
        other => other,
    }
}

fn reconstruct_sufficiency_contrast(
    store: &RunStore,
    proof: &CausalProof,
    factor: &FactorIntervention,
    pass_req: &RunRequest,
    fail_req: &RunRequest,
    base_req: &RunRequest,
    all_env_dims: &[EnvDimension],
) -> std::result::Result<(ContrastSpec, ContrastSpec), String> {
    let rc_opt = proof.replay_config.as_ref();
    let stored_suff_pass = rc_opt
        .and_then(|rc| rc.sufficiency_pass_twin.as_ref())
        .and_then(|t| store.read_run_record(&t.run_id).ok())
        .filter(|(rec, _)| {
            validate_stored_record_against_proof(
                proof,
                rec,
                StoredRecordRole::SufficiencyPassTwin,
            )
            .is_ok()
        });
    let has_stored_context = stored_suff_pass.is_some()
        || proof.original_run_id.as_deref().is_some_and(|id| {
            store.read_run_record(id).ok().is_some_and(|(rec, _)| {
                validate_stored_record_against_proof(proof, &rec, StoredRecordRole::Original)
                    .is_ok()
            })
        })
        || proof.fail_twin.as_ref().is_some_and(|t| {
            store.read_run_record(&t.run_id).ok().is_some_and(|(rec, _)| {
                validate_stored_record_against_proof(proof, &rec, StoredRecordRole::FailTwin)
                    .is_ok()
            })
        })
        || proof.pass_twin.as_ref().is_some_and(|t| {
            store.read_run_record(&t.run_id).ok().is_some_and(|(rec, _)| {
                validate_stored_record_against_proof(proof, &rec, StoredRecordRole::PassTwin)
                    .is_ok()
            })
        });
    if rc_opt.is_none() && !has_stored_context {
        return Err(
            "replayConfig and valid stored runs are missing, so the clean baseline cannot be reconstructed"
                .to_string(),
        );
    }

    let mut clean_req = if let Some((rec, dir)) = stored_suff_pass.as_ref() {
        let mut req = build_request_from_record_with_dir(rec, &ProveConfig::default(), Some(dir));
        apply_replay_policy_to_twin_request(&mut req, Some(rec), rc_opt, None);
        req
    } else {
        match factor.kind.as_str() {
            "perturbation" => pass_req.clone(),
            "env" => pass_req.clone(),
            _ => {
                return Err(format!(
                    "multi-factor '{}' proof has no stored clean baseline twin",
                    factor.kind
                ));
            }
        }
    };

    if factor.kind == "perturbation" {
        normalize_perturbation_chaos_zone_locale(&mut clean_req);
        for p in enumerate_active_perturbations_for_request(&clean_req) {
            p.set_enabled(&mut clean_req, false);
        }
        normalize_perturbation_chaos_zone_locale(&mut clean_req);
    } else if factor.kind == "env" {
        clean_req = clean_env_request(&clean_req);
    }

    let clean_factor_env = apply_factor_value(&mut clean_req, factor, false)?;
    clean_req.mode = RunMode::Check;
    clean_req.no_cache = true;
    clean_req.pass_fast = false;
    if let Some(seed) = proof.seed {
        clean_req.seed = seed;
    }

    if factor.kind == "perturbation" && !enumerate_active_perturbations_for_request(&clean_req).is_empty() {
        return Err("clean baseline still contains active perturbations after stripping".to_string());
    }
    if factor.kind == "env" && !env_dimensions_of_request(&clean_req).is_empty() {
        return Err("clean baseline still contains non-default environment dimensions".to_string());
    }

    let mut clean_plus_req = if let Some(t) = rc_opt.and_then(|rc| rc.sufficiency_fail_twin.as_ref()) {
        if let Ok((rec, dir)) = store.read_run_record(&t.run_id) {
            if validate_stored_record_against_proof(
                proof,
                &rec,
                StoredRecordRole::SufficiencyFailTwin,
            )
            .is_ok()
            {
                let mut r =
                    build_request_from_record_with_dir(&rec, &ProveConfig::default(), Some(&dir));
                apply_replay_policy_to_twin_request(&mut r, Some(&rec), rc_opt, None);
                if factor.kind == "perturbation" {
                    normalize_perturbation_chaos_zone_locale(&mut r);
                    for p in enumerate_active_perturbations_for_request(&r) {
                        p.set_enabled(&mut r, false);
                    }
                    normalize_perturbation_chaos_zone_locale(&mut r);
                } else if factor.kind == "env" {
                    r = clean_env_request(&r);
                }
                r
            } else {
                clean_req.clone()
            }
        } else {
            clean_req.clone()
        }
    } else {
        clean_req.clone()
    };
    let clean_plus_factor_env = apply_factor_value(&mut clean_plus_req, factor, true)?;
    clean_plus_req.mode = RunMode::Check;
    clean_plus_req.no_cache = true;
    clean_plus_req.pass_fast = false;
    if let Some(seed) = proof.seed {
        clean_plus_req.seed = seed;
    }

    let env_dims = if factor.kind == "env" {
        if all_env_dims.is_empty() {
            collect_env_dims_for_factor_verify(&[base_req, fail_req, pass_req], &factor.name)
        } else {
            all_env_dims.to_vec()
        }
    } else {
        Vec::new()
    };
    let clean_env = if factor.kind == "env" {
        merge_env_overrides(
            env_dims_overlay_with_policy(&clean_req, &env_dims, false, false),
            clean_factor_env,
        )
    } else {
        clean_factor_env
    };
    let clean_plus_env = if factor.kind == "env" {
        merge_env_overrides(
            env_dims_overlay_with_policy(&clean_plus_req, &env_dims, false, false),
            clean_plus_factor_env,
        )
    } else {
        clean_plus_factor_env
    };

    let clean_spec = ContrastSpec {
        req: clean_req,
        env: clean_env,
    };
    let clean_plus_spec = ContrastSpec {
        req: clean_plus_req,
        env: clean_plus_env,
    };
    validate_factor_contrast(factor, &clean_spec, &clean_plus_spec, "reconstructed clean")?;
    Ok((clean_spec, clean_plus_spec))
}

fn run_contrast_spec(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    spec: &ContrastSpec,
) -> Result<RunRecord> {
    if spec.env.is_empty() {
        execute_single_run(store, adapter, &spec.req)
    } else {
        let overlay = EnvOverlayAdapter {
            inner: adapter,
            env_overrides: spec.env.clone(),
        };
        execute_single_run(store, &overlay, &spec.req)
    }
}

/// Re-verify a perturbation / environment factor proof with fresh pass and fail runs.
fn verify_factor_proof(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    proof: &CausalProof,
    template_req: Option<&RunRequest>,
) -> Result<CausalProof> {
    use crate::evidence::{is_evidence_eligible, EvidenceRole};
    let factor = proof
        .factor
        .as_ref()
        .context("factor proof missing factor intervention")?;

    let claims_sufficiency = proof.sufficiency_proven || !proof.verdict.is_proven();
    let has_stored_suff_twins = proof.replay_config.as_ref().is_some_and(|rc| {
        rc.sufficiency_pass_twin.is_some() || rc.sufficiency_fail_twin.is_some()
    });
    let claims_separate_clean_baseline = proof
        .explanation
        .contains("clean baseline with every active factor disabled")
        || proof
            .explanation
            .contains("the default-environment baseline (");

    let base_req = match fallback_request_for_proof_with_template(Some(store), proof, template_req)
    {
        Ok(req) => req,
        Err(err) => {
            let cause_kind =
                if claims_sufficiency && (has_stored_suff_twins || claims_separate_clean_baseline) {
                    "verification_sufficiency_unverifiable"
                } else {
                    "verification_policy_unreconstructible"
                };
            return Ok(inconclusive_verification(
                proof,
                cause_kind,
                format!("Factor verification is inconclusive: {err}."),
                0,
                OutcomeBreakdown::default(),
            ));
        }
    };
    let validated_pass_twin = proof.pass_twin.as_ref().and_then(|pt| {
        store.read_run_record(&pt.run_id).ok().filter(|(rec, _)| {
            validate_stored_record_against_proof(proof, rec, StoredRecordRole::PassTwin).is_ok()
        })
    });
    let mut pass_req = if let Some((rec, dir)) = &validated_pass_twin {
        let mut prove_cfg = ProveConfig::default();
        prove_cfg.template_req = template_req.cloned();
        let mut req = build_request_from_record_with_dir(rec, &prove_cfg, Some(dir));
        apply_replay_policy_to_twin_request(
            &mut req,
            Some(rec),
            proof.replay_config.as_ref(),
            template_req,
        );
        req
    } else {
        base_req.clone()
    };
    if factor.kind == "perturbation" {
        normalize_perturbation_chaos_zone_locale(&mut pass_req);
    }

    let validated_fail_twin = proof.fail_twin.as_ref().and_then(|ft| {
        store.read_run_record(&ft.run_id).ok().filter(|(rec, _)| {
            validate_stored_record_against_proof(proof, rec, StoredRecordRole::FailTwin).is_ok()
        })
    });
    let mut fail_req = if let Some((rec, dir)) = &validated_fail_twin {
        let mut prove_cfg = ProveConfig::default();
        prove_cfg.template_req = template_req.cloned();
        let mut req = build_request_from_record_with_dir(rec, &prove_cfg, Some(dir));
        apply_replay_policy_to_twin_request(
            &mut req,
            Some(rec),
            proof.replay_config.as_ref(),
            template_req,
        );
        req
    } else {
        base_req.clone()
    };
    if factor.kind == "perturbation" {
        normalize_perturbation_chaos_zone_locale(&mut fail_req);
    }

    let rc_empty_home = proof.replay_config.as_ref().is_some_and(|rc| rc.empty_home);
    let rc_empty_path = proof.replay_config.as_ref().is_some_and(|rc| rc.empty_path);
    let fail_twin_policy = validated_fail_twin
        .as_ref()
        .map(|(rec, dir)| load_recorded_launch_policy(rec, Some(dir)))
        .or_else(|| {
            find_validated_store_record(store, proof)
                .map(|(rec, dir)| load_recorded_launch_policy(&rec, Some(&dir)))
        });
    let base_empty_home =
        (rc_empty_home || fail_twin_policy.as_ref().is_some_and(|p| p.empty_home))
            && factor.name != "empty_home";
    let base_empty_path =
        (rc_empty_path || fail_twin_policy.as_ref().is_some_and(|p| p.empty_path))
            && factor.name != "empty_path";

    let all_env_dims = if factor.kind == "env" {
        collect_env_dims_for_factor_verify(&[&base_req, &pass_req, &fail_req], &factor.name)
    } else {
        Vec::new()
    };

    let pass_factor_env = match apply_factor_value(&mut pass_req, factor, false) {
        Ok(env) => env,
        Err(why) => {
            return Ok(inconclusive_verification(
                proof,
                "verification_unexpected_failure",
                format!("Factor verification is inconclusive: {why}."),
                0,
                OutcomeBreakdown::default(),
            ));
        }
    };
    pass_req.mode = RunMode::Check;
    pass_req.no_cache = true;
    pass_req.pass_fast = false;
    if let Some(seed) = proof.seed {
        pass_req.seed = seed;
    }

    let fail_factor_env = match apply_factor_value(&mut fail_req, factor, true) {
        Ok(env) => env,
        Err(why) => {
            return Ok(inconclusive_verification(
                proof,
                "verification_unexpected_failure",
                format!("Factor verification is inconclusive: {why}."),
                0,
                OutcomeBreakdown::default(),
            ));
        }
    };
    fail_req.mode = RunMode::Check;
    fail_req.no_cache = true;
    fail_req.pass_fast = false;
    if let Some(seed) = proof.seed {
        fail_req.seed = seed;
    }

    let pass_env = if factor.kind == "env" {
        merge_env_overrides(
            env_dims_overlay_with_policy(&pass_req, &all_env_dims, base_empty_home, base_empty_path),
            pass_factor_env,
        )
    } else if base_empty_home || base_empty_path {
        merge_env_overrides(
            env_dims_overlay_with_policy(&pass_req, &[], base_empty_home, base_empty_path),
            pass_factor_env,
        )
    } else {
        pass_factor_env
    };
    let fail_env = if factor.kind == "env" {
        merge_env_overrides(
            env_dims_overlay_with_policy(&fail_req, &all_env_dims, base_empty_home, base_empty_path),
            fail_factor_env,
        )
    } else if base_empty_home || base_empty_path {
        merge_env_overrides(
            env_dims_overlay_with_policy(&fail_req, &[], base_empty_home, base_empty_path),
            fail_factor_env,
        )
    } else {
        fail_factor_env
    };

    let pass_spec = ContrastSpec {
        req: pass_req.clone(),
        env: pass_env,
    };
    let fail_spec = ContrastSpec {
        req: fail_req.clone(),
        env: fail_env,
    };
    if let Err(why) = validate_factor_contrast(factor, &pass_spec, &fail_spec, "factor verification")
    {
        return Ok(inconclusive_verification(
            proof,
            "verification_unexpected_failure",
            format!("Factor verification is inconclusive: {why}."),
            0,
            OutcomeBreakdown::default(),
        ));
    }

    let pass_cand = run_contrast_spec(store, adapter, &pass_spec)?;
    let fail_cand = run_contrast_spec(store, adapter, &fail_spec)?;

    let mut probes = 2usize;
    let mut bd = OutcomeBreakdown::default();
    bd.add_outcome(classify_outcome(&pass_cand));
    bd.add_outcome(classify_outcome(&fail_cand));

    let reference = proof_failure_fingerprint(proof);
    let reference_text = describe_reference_fingerprint(reference.as_ref());
    let pass_ok = is_evidence_eligible(&pass_cand, EvidenceRole::PassingTwin);
    let fail_class = classify_fresh_run(&fail_cand, reference.as_ref());
    let delete_passes = |recs: &[&RunRecord]| {
        let ids: Vec<String> = recs
            .iter()
            .filter(|r| r.status.is_pass())
            .map(|r| r.run_id.clone())
            .collect();
        delete_transient_runs(store, &ids);
    };
    let setting = |value: &str| format!("{}='{}'", factor.name, value);
    let pass_setting = setting(&factor.pass_value);
    let fail_setting = setting(&factor.fail_value);

    let has_remaining_other_factors = match factor.kind.as_str() {
        "perturbation" => !enumerate_active_perturbations_for_request(&pass_req).is_empty(),
        "env" => {
            !env_dimensions_of_request(&pass_req).is_empty() || base_empty_home || base_empty_path
        }
        _ => false,
    };
    let is_multi_factor =
        has_remaining_other_factors || has_stored_suff_twins || claims_separate_clean_baseline;

    if pass_ok && fail_class == FreshRunClass::Pass {
        if is_multi_factor && claims_sufficiency {
            let (clean_spec, clean_plus_spec) = match reconstruct_sufficiency_contrast(
                store,
                proof,
                factor,
                &pass_req,
                &fail_req,
                &base_req,
                &all_env_dims,
            ) {
                Ok(specs) => specs,
                Err(why) => {
                    delete_passes(&[&pass_cand, &fail_cand]);
                    return Ok(inconclusive_verification(
                        proof,
                        "verification_sufficiency_unverifiable",
                        format!(
                            "Factor verification is inconclusive: {pass_setting} and {fail_setting} passed on the full configuration, but the clean baseline contrast could not be reconstructed ({why})."
                        ),
                        probes,
                        bd,
                    ));
                }
            };
            let clean_cand = run_contrast_spec(store, adapter, &clean_spec)?;
            let clean_plus_cand = run_contrast_spec(store, adapter, &clean_plus_spec)?;
            probes += 2;
            bd.add_outcome(classify_outcome(&clean_cand));
            bd.add_outcome(classify_outcome(&clean_plus_cand));
            let clean_ok = is_evidence_eligible(&clean_cand, EvidenceRole::PassingTwin);
            let clean_plus_class = classify_fresh_run(&clean_plus_cand, reference.as_ref());
            delete_passes(&[&pass_cand, &fail_cand, &clean_cand, &clean_plus_cand]);
            if clean_ok && clean_plus_class == FreshRunClass::Pass {
                let mut out = proof.clone();
                out.verdict = ProofVerdict::Fixed;
                out.cause_kind = "fixed".to_string();
                out.necessity_proven = false;
                out.sufficiency_proven = false;
                out.verification = ProofVerification::default();
                out.probes_executed = probes;
                out.outcome_breakdown = bd;
                out.explanation = format!(
                    "Fixed on the current code: both necessity ({pass_setting}, {fail_setting}) and isolated sufficiency (clean baseline, clean+{fail_setting}) pairs are now evidence-eligible passes; the causal factor no longer triggers the failure."
                );
                return Ok(out);
            }
            if clean_plus_class == FreshRunClass::MatchingFailure {
                let mut out = inconclusive_verification(
                    proof,
                    "still_failing",
                    format!(
                        "Not fixed: although {fail_setting} passed with other factors active (run '{}'), isolated clean+{fail_setting} STILL fails with the proof's failure ({reference_text}, run '{}').",
                        fail_cand.run_id, clean_plus_cand.run_id
                    ),
                    probes,
                    bd,
                );
                out.fail_twin = Some(TwinRunSummary::from_record(&clean_plus_cand));
                return Ok(out);
            }
            let (cause_kind, detail) = if clean_ok && clean_plus_class == FreshRunClass::OtherFailure
            {
                (
                    "verification_incidental_failure",
                    format!(
                        "clean+{fail_setting} failed with a different failure than the proof's ({reference_text}): {}",
                        describe_fresh_run(&clean_plus_cand)
                    ),
                )
            } else {
                (
                    "verification_unexpected_failure",
                    format!(
                        "clean baseline: {}; clean+{fail_setting}: {}",
                        describe_fresh_run(&clean_cand),
                        describe_fresh_run(&clean_plus_cand)
                    ),
                )
            };
            return Ok(inconclusive_verification(
                proof,
                cause_kind,
                format!("Factor verification is inconclusive: {detail}."),
                probes,
                bd,
            ));
        }

        delete_passes(&[&pass_cand, &fail_cand]);
        let mut out = proof.clone();
        out.verdict = ProofVerdict::Fixed;
        out.cause_kind = "fixed".to_string();
        out.necessity_proven = false;
        out.sufficiency_proven = false;
        out.verification = ProofVerification::default();
        out.probes_executed = probes;
        out.outcome_breakdown = bd;
        out.explanation = format!(
            "Fixed on the current code: both {pass_setting} and {fail_setting} are now evidence-eligible passes; the causal factor no longer triggers the failure."
        );
        return Ok(out);
    }

    if pass_ok && fail_class == FreshRunClass::MatchingFailure {
        if !is_multi_factor || !claims_sufficiency {
            let mut out = proof.clone();
            if !proof.verdict.is_proven() {
                out.verdict = if factor.kind == "perturbation" {
                    ProofVerdict::ProvenPerturbationCausal
                } else {
                    ProofVerdict::ProvenInputCausal
                };
                out.cause_kind = if factor.kind == "perturbation" {
                    "single_perturbation".to_string()
                } else {
                    "single_env_factor".to_string()
                };
            }
            out.necessity_proven = true;
            out.sufficiency_proven = if is_multi_factor {
                false
            } else {
                claims_sufficiency
            };
            out.pass_twin = Some(TwinRunSummary::from_record(&pass_cand));
            out.fail_twin = Some(TwinRunSummary::from_record(&fail_cand));
            out.verification = ProofVerification::default();
            out.minimal_events_diff.clear();
            out.probes_executed = probes;
            out.outcome_breakdown = bd;
            out.explanation = format!(
                "Not fixed: on the current code {pass_setting} passes (run '{}') while {fail_setting} still fails with the proof's failure ({reference_text}, run '{}').",
                pass_cand.run_id, fail_cand.run_id
            );
            return Ok(out);
        }

        let (clean_spec, clean_plus_spec) = match reconstruct_sufficiency_contrast(
            store,
            proof,
            factor,
            &pass_req,
            &fail_req,
            &base_req,
            &all_env_dims,
        ) {
            Ok(specs) => specs,
            Err(why) => {
                delete_passes(&[&pass_cand, &fail_cand]);
                return Ok(inconclusive_verification(
                    proof,
                    "verification_sufficiency_unverifiable",
                    format!(
                        "Factor verification is inconclusive: necessity held ({pass_setting} passed in '{}', {fail_setting} failed in '{}'), but the clean baseline sufficiency contrast could not be reconstructed ({why}).",
                        pass_cand.run_id, fail_cand.run_id
                    ),
                    probes,
                    bd,
                ));
            }
        };

        let clean_cand = run_contrast_spec(store, adapter, &clean_spec)?;
        let clean_plus_cand = run_contrast_spec(store, adapter, &clean_plus_spec)?;
        probes += 2;
        bd.add_outcome(classify_outcome(&clean_cand));
        bd.add_outcome(classify_outcome(&clean_plus_cand));
        let clean_ok = is_evidence_eligible(&clean_cand, EvidenceRole::PassingTwin);
        let clean_plus_class = classify_fresh_run(&clean_plus_cand, reference.as_ref());

        if clean_ok && clean_plus_class == FreshRunClass::MatchingFailure {
            let mut out = proof.clone();
            if !proof.verdict.is_proven() {
                out.verdict = if factor.kind == "perturbation" {
                    ProofVerdict::ProvenPerturbationCausal
                } else {
                    ProofVerdict::ProvenInputCausal
                };
                out.cause_kind = if factor.kind == "perturbation" {
                    "single_perturbation".to_string()
                } else {
                    "single_env_factor".to_string()
                };
            }
            out.necessity_proven = true;
            out.sufficiency_proven = true;
            out.pass_twin = Some(TwinRunSummary::from_record(&pass_cand));
            out.fail_twin = Some(TwinRunSummary::from_record(&fail_cand));
            out.verification = ProofVerification::default();
            out.minimal_events_diff.clear();
            out.probes_executed = probes;
            out.outcome_breakdown = bd;
            let rc = out.replay_config.get_or_insert_with(|| {
                ProofReplayConfig::from_request_and_record(&fail_req, None)
            });
            rc.sufficiency_pass_twin = Some(TwinRunSummary::from_record(&clean_cand));
            rc.sufficiency_fail_twin = Some(TwinRunSummary::from_record(&clean_plus_cand));
            out.explanation = format!(
                "Not fixed: on the current code both necessity ({pass_setting} passes in '{}', {fail_setting} fails in '{}') and sufficiency (clean baseline passes in '{}', clean+{fail_setting} fails with {reference_text} in '{}') still hold.",
                pass_cand.run_id, fail_cand.run_id, clean_cand.run_id, clean_plus_cand.run_id
            );
            return Ok(out);
        }

        delete_passes(&[&pass_cand, &fail_cand, &clean_cand, &clean_plus_cand]);
        let detail = if !clean_ok {
            format!(
                "the clean baseline did not produce an evidence-eligible pass ({})",
                describe_fresh_run(&clean_cand)
            )
        } else {
            format!(
                "clean+{fail_setting} did not reproduce the proof's failure ({reference_text}): {}",
                describe_fresh_run(&clean_plus_cand)
            )
        };
        return Ok(inconclusive_verification(
            proof,
            "verification_sufficiency_not_proven",
            format!(
                "Factor verification is inconclusive: necessity held ({pass_setting} passed, {fail_setting} failed), but isolated sufficiency is not proven because {detail}."
            ),
            probes,
            bd,
        ));
    }

    delete_passes(&[&pass_cand, &fail_cand]);
    let (cause_kind, what) = if pass_ok && fail_class == FreshRunClass::OtherFailure {
        (
            "verification_incidental_failure",
            format!(
                "{fail_setting} failed with a different failure than the proof's ({reference_text}): {}",
                describe_fresh_run(&fail_cand)
            ),
        )
    } else {
        (
            "verification_unexpected_failure",
            format!(
                "{pass_setting}: {}; {fail_setting}: {}",
                describe_fresh_run(&pass_cand),
                describe_fresh_run(&fail_cand)
            ),
        )
    };
    Ok(inconclusive_verification(
        proof,
        cause_kind,
        format!("Factor verification is inconclusive: {what}."),
        probes,
        bd,
    ))
}

fn restore_build_evidence_config(evidence: &BuildCausalEvidence) -> (Vec<String>, Option<bool>) {
    let mut args = evidence.gradle_args.clone();
    match evidence.configuration_cache_enabled {
        Some(true) => {
            args.retain(|a| a != "--no-configuration-cache");
            if !args.iter().any(|a| a == "--configuration-cache") {
                args.push("--configuration-cache".to_string());
            }
        }
        Some(false) => {
            args.retain(|a| a != "--configuration-cache");
            if !args.iter().any(|a| a == "--no-configuration-cache") {
                args.push("--no-configuration-cache".to_string());
            }
        }
        None => {}
    }
    (args, evidence.configuration_cache_enabled)
}

/// Re-verify an existing [`CausalProof`] against the current codebase or build to determine
/// whether the bug still reproduces or is now `FIXED`.
///
/// Runtime schedule proofs re-execute on fresh schedules: FIXED requires that every fresh run is
/// an evidence-eligible pass that reaches the pivot sites and that every alternative order there
/// was exercised (decision receipts) or was not enabled; a matching failure re-proves the bug
/// with fresh twins. `FIXED` and verification-produced `INCONCLUSIVE` inputs are re-executed;
/// anything else yields `INCONCLUSIVE` / `verification_skipped` without executing.
pub fn verify_proof(
    store_opt: Option<&RunStore>,
    adapter_opt: Option<&dyn WorkerAdapter>,
    proof: &CausalProof,
    build_eval_opt: Option<&mut dyn FnMut(&[String]) -> Result<TaskOrderEval>>,
) -> Result<CausalProof> {
    verify_proof_with_template(store_opt, adapter_opt, proof, None, build_eval_opt)
}

/// Like [`verify_proof`], supplying an optional fallback/overlay [`RunRequest`] template
/// (e.g. reconstructed by the CLI from adapter flags) when verifying runtime proofs.
pub fn verify_proof_with_template(
    store_opt: Option<&RunStore>,
    adapter_opt: Option<&dyn WorkerAdapter>,
    proof: &CausalProof,
    template_req: Option<&RunRequest>,
    build_eval_opt: Option<&mut dyn FnMut(&[String]) -> Result<TaskOrderEval>>,
) -> Result<CausalProof> {
    let kind = match verification_kind(proof) {
        Ok(kind) => kind,
        Err(reason) => return Ok(verification_skipped_proof(proof, &reason)),
    };
    if kind.needs_runtime() {
        let store = store_opt.with_context(|| {
            format!("RunStore is required to verify a {} proof", proof.verdict)
        })?;
        let adapter = adapter_opt.with_context(|| {
            format!("WorkerAdapter is required to verify a {} proof", proof.verdict)
        })?;
        return match kind {
            VerifyKind::Schedule => verify_schedule_proof(store, adapter, proof, template_req),
            VerifyKind::Factor => verify_factor_proof(store, adapter, proof, template_req),
            _ => verify_deterministic_proof(store, adapter, proof, template_req),
        };
    }
    match kind {
        VerifyKind::Schedule | VerifyKind::Factor | VerifyKind::Deterministic => {
            unreachable!("runtime proofs are dispatched above")
        }
        VerifyKind::BuildCausal => {
            let evidence = proof
                .build_evidence
                .as_ref()
                .context("PROVEN_BUILD_CAUSAL proof missing buildEvidence")?;
            verify_build_causal_proof(proof, evidence, build_eval_opt)
        }
        VerifyKind::BuildDeterministic => {
            let evidence = proof
                .build_evidence
                .as_ref()
                .context("deterministic build proof missing buildEvidence")?;
            verify_build_deterministic_proof(proof, evidence, build_eval_opt)
        }
    }
}

enum BuildVerifyRunner<'a, 'f> {
    Custom(&'f mut dyn FnMut(&[String]) -> Result<TaskOrderEval>),
    Gradle {
        project_dir: &'a Path,
        gradlew: PathBuf,
        tasks: &'a [String],
        gradle_args: Vec<String>,
        output_files: &'a [String],
        pinned_cc: Option<bool>,
        required_cc: Option<bool>,
        _preserve_proof: Option<PreservedFileGuard>,
    },
}

impl<'a, 'f> BuildVerifyRunner<'a, 'f> {
    fn new(
        evidence: &'a BuildCausalEvidence,
        output_files: &'a [String],
        build_eval_opt: Option<&'f mut dyn FnMut(&[String]) -> Result<TaskOrderEval>>,
    ) -> Result<Self> {
        match build_eval_opt {
            Some(eval) => Ok(Self::Custom(eval)),
            None => {
                let project_dir = Path::new(&evidence.project_dir);
                let gradlew = validate_real_gradle_project_dir(project_dir)?;
                let preserve_proof = PreservedFileGuard::capture(
                    &project_dir.join("build/reports/rewind/proof.json"),
                );
                let (gradle_args, cc_mode) = restore_build_evidence_config(evidence);
                Ok(Self::Gradle {
                    project_dir,
                    gradlew,
                    tasks: &evidence.tasks,
                    gradle_args,
                    output_files,
                    pinned_cc: cc_mode,
                    required_cc: (evidence.configuration_cache_enabled == Some(true)).then_some(true),
                    _preserve_proof: preserve_proof,
                })
            }
        }
    }

    fn eval(&mut self, order: &[String]) -> Result<(TaskOrderEval, Option<bool>)> {
        match self {
            Self::Custom(eval) => Ok((eval(order)?, None)),
            Self::Gradle {
                project_dir,
                gradlew,
                tasks,
                gradle_args,
                output_files,
                pinned_cc,
                ..
            } => {
                validate_real_gradle_project_dir(project_dir)?;
                let (ev, eff_cc) = execute_gradle_with_task_control_options_with_cc(
                    project_dir,
                    gradlew,
                    tasks,
                    gradle_args,
                    output_files,
                    Some(order),
                    None,
                    None,
                    crate::bisect_tasks::TaskControlOptions {
                        configuration_cache: *pinned_cc,
                        ..Default::default()
                    },
                )?;
                if let Some(mode) = eff_cc {
                    if *pinned_cc != Some(false) {
                        *pinned_cc = Some(mode);
                    }
                }
                Ok((ev, eff_cc))
            }
        }
    }

    fn eval_pair_consistent_cc(
        &mut self,
        order_a: &[String],
        order_b: Option<&[String]>,
    ) -> Result<
        std::result::Result<
            (TaskOrderEval, Option<TaskOrderEval>, usize),
            (&'static str, String, usize),
        >,
    > {
        let mut probes = 0usize;
        let eval_handling_signal = |runner: &mut Self, ord: &[String], probes: &mut usize| {
            match runner.eval(ord) {
                Ok(res) => Ok(Ok(res)),
                Err(err) => {
                    if let Some(sig_err) = err.downcast_ref::<GradleSignalTerminated>() {
                        Ok(Err(("interrupted_by_signal", sig_err.summary(), *probes)))
                    } else {
                        Err(err)
                    }
                }
            }
        };

        let (mut ev_a, cc_a) = match eval_handling_signal(self, order_a, &mut probes)? {
            Ok(res) => {
                probes += 1;
                res
            }
            Err(err_tuple) => return Ok(Err(err_tuple)),
        };

        let required_cc = match self {
            Self::Gradle { required_cc, .. } => *required_cc,
            Self::Custom(_) => None,
        };
        if required_cc == Some(true) && cc_a == Some(false) {
            return Ok(Err((
                "verification_unexpected_failure",
                "Build verification aborted: Configuration Cache was enabled in the proof, but Gradle unexpectedly fell back to --no-configuration-cache during verification.".to_string(),
                probes,
            )));
        }

        let mut ev_b_and_cc = match order_b {
            Some(b) => match eval_handling_signal(self, b, &mut probes)? {
                Ok(res) => {
                    probes += 1;
                    Some(res)
                }
                Err(err_tuple) => return Ok(Err(err_tuple)),
            },
            None => None,
        };

        if let Some((_, cc_b)) = ev_b_and_cc {
            if required_cc == Some(true) && cc_b == Some(false) {
                return Ok(Err((
                    "verification_unexpected_failure",
                    "Build verification aborted: Configuration Cache was enabled in the proof, but Gradle unexpectedly fell back to --no-configuration-cache during verification.".to_string(),
                    probes,
                )));
            }
            if cc_a != cc_b {
                if let Self::Gradle { pinned_cc, .. } = self {
                    let fallback = if cc_a == Some(false) || cc_b == Some(false) {
                        Some(false)
                    } else {
                        cc_b
                    };
                    *pinned_cc = fallback;
                }
                let (re_a, re_cc_a) = match eval_handling_signal(self, order_a, &mut probes)? {
                    Ok(res) => {
                        probes += 1;
                        res
                    }
                    Err(err_tuple) => return Ok(Err(err_tuple)),
                };
                let (re_b, re_cc_b) =
                    match eval_handling_signal(self, order_b.unwrap(), &mut probes)? {
                        Ok(res) => {
                            probes += 1;
                            res
                        }
                        Err(err_tuple) => return Ok(Err(err_tuple)),
                    };
                if re_cc_a != re_cc_b {
                    return Ok(Err((
                        "verification_unexpected_failure",
                        "Build verification aborted: witness evaluations could not complete under one consistent Configuration Cache mode.".to_string(),
                        probes,
                    )));
                }
                ev_a = re_a;
                ev_b_and_cc = Some((re_b, re_cc_b));
            }
        }
        Ok(Ok((ev_a, ev_b_and_cc.map(|(ev, _)| ev), probes)))
    }
}

fn build_verify_inconclusive(
    proof: &CausalProof,
    cause_kind: &str,
    explanation: String,
    probes_executed: usize,
) -> CausalProof {
    let mut out = proof.clone();
    out.verdict = ProofVerdict::Inconclusive;
    out.cause_kind = cause_kind.to_string();
    out.necessity_proven = false;
    out.sufficiency_proven = false;
    out.verification = ProofVerification::default();
    out.probes_executed = probes_executed;
    out.explanation = explanation;
    out
}

fn build_stored_fail_eval(evidence: &BuildCausalEvidence) -> Option<TaskOrderEval> {
    evidence
        .failure_excerpt
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|ex| TaskOrderEval {
            passed: false,
            output_hashes: BTreeMap::new(),
            excerpt: ex.to_string(),
        })
}

fn validate_build_causal_evidence(
    evidence: &BuildCausalEvidence,
) -> std::result::Result<(), String> {
    if evidence.swapped_pair.0.trim().is_empty() || evidence.swapped_pair.1.trim().is_empty() {
        return Err(
            "Build verification is inconclusive: buildEvidence.swappedPair is missing or empty."
                .to_string(),
        );
    }
    match find_single_adjacent_swap(&evidence.pass_order, &evidence.fail_order) {
        Some((_, ref task_a, ref task_b))
            if (task_a.as_str(), task_b.as_str())
                == (
                    evidence.swapped_pair.0.as_str(),
                    evidence.swapped_pair.1.as_str(),
                ) =>
        {
            Ok(())
        }
        Some((_, task_a, task_b)) => Err(format!(
            "Build verification is inconclusive: buildEvidence passOrder [{}] and failOrder [{}] swap ({}, {}), which does not match swappedPair ({}, {}).",
            evidence.pass_order.join(", "),
            evidence.fail_order.join(", "),
            task_a,
            task_b,
            evidence.swapped_pair.0,
            evidence.swapped_pair.1,
        )),
        None => Err(format!(
            "Build verification is inconclusive: buildEvidence passOrder [{}] and failOrder [{}] do not differ by a single adjacent swap matching swappedPair ({}, {}).",
            evidence.pass_order.join(", "),
            evidence.fail_order.join(", "),
            evidence.swapped_pair.0,
            evidence.swapped_pair.1,
        )),
    }
}

fn verify_build_causal_proof(
    proof: &CausalProof,
    evidence: &BuildCausalEvidence,
    build_eval_opt: Option<&mut dyn FnMut(&[String]) -> Result<TaskOrderEval>>,
) -> Result<CausalProof> {
    if let Err(reason) = validate_build_causal_evidence(evidence) {
        return Ok(build_verify_inconclusive(
            proof,
            "inconsistent_build_evidence",
            reason,
            0,
        ));
    }
    let output_files: Vec<String> = evidence
        .pass_output_hashes
        .keys()
        .chain(evidence.fail_output_hashes.keys())
        .chain(evidence.divergent_output_paths.iter())
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    let mut runner = BuildVerifyRunner::new(evidence, &output_files, build_eval_opt)?;
    let (pass_eval, fail_eval, probes) =
        match runner.eval_pair_consistent_cc(&evidence.pass_order, Some(&evidence.fail_order))? {
            Ok((p, Some(f), probes)) => (p, f, probes),
            Ok((_, None, _)) => unreachable!("pair eval always evaluates second order when Some"),
            Err((cause_kind, reason, probes)) => {
                return Ok(build_verify_inconclusive(
                    proof,
                    cause_kind,
                    reason,
                    probes,
                ));
            }
        };

    let pass_missing = missing_expected_outputs(&pass_eval, &output_files);
    let fail_missing = missing_expected_outputs(&fail_eval, &output_files);

    if !pass_eval.passed {
        return Ok(build_verify_inconclusive(
            proof,
            "verification_unexpected_failure",
            format!(
                "Build verification is inconclusive: passing task order [{}] unexpectedly failed ({}).",
                evidence.pass_order.join(", "),
                if pass_eval.excerpt.trim().is_empty() {
                    "no error output".to_string()
                } else {
                    pass_eval.excerpt.trim().to_string()
                }
            ),
            probes,
        ));
    }

    if !pass_missing.is_empty()
        || (!fail_missing.is_empty() && !build_eval_diverges(&fail_eval, &pass_eval))
    {
        let all_missing: Vec<String> = pass_missing
            .into_iter()
            .chain(fail_missing)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        return Ok(build_verify_inconclusive(
            proof,
            "verification_missing_outputs",
            format!(
                "Cannot certify build-order fix: expected output file(s) missing during verification ({}).",
                all_missing.join(", ")
            ),
            probes,
        ));
    }

    if !build_eval_diverges(&fail_eval, &pass_eval) {
        let mut out = proof.clone();
        out.probes_executed = probes;
        out.verdict = ProofVerdict::Fixed;
        out.cause_kind = "fixed".to_string();
        out.explanation = format!(
            "Both task order [{}] and swapped order [{}] now PASS with identical output hashes; the build-order bug is fixed.",
            evidence.pass_order.join(", "),
            evidence.fail_order.join(", ")
        );
        return Ok(out);
    }

    let stored_fail_eval = build_stored_fail_eval(evidence);
    let expected_divergent_paths = if !evidence.divergent_output_paths.is_empty() {
        evidence.divergent_output_paths.clone()
    } else {
        crate::bisect_tasks::divergent_output_paths(
            &evidence.pass_output_hashes,
            &evidence.fail_output_hashes,
        )
    };
    let stored_was_hash_divergence =
        stored_fail_eval.is_none() && !expected_divergent_paths.is_empty();

    if let Some(ref orig_fail) = stored_fail_eval {
        if fail_eval.passed || !build_failure_identity_matches(orig_fail, &fail_eval) {
            let reason = if fail_eval.passed {
                format!(
                    "Build verification is inconclusive: swapped task order [{}] passed with divergent output hashes instead of reproducing the stored failure ({}).",
                    evidence.fail_order.join(", "),
                    orig_fail.excerpt
                )
            } else {
                format!(
                    "Build verification is inconclusive: swapped task order [{}] failed with an unrelated or empty failure ({}) instead of the stored failure ({}).",
                    evidence.fail_order.join(", "),
                    if fail_eval.excerpt.trim().is_empty() {
                        "<empty>".to_string()
                    } else {
                        fail_eval.excerpt.trim().to_string()
                    },
                    orig_fail.excerpt
                )
            };
            return Ok(build_verify_inconclusive(
                proof,
                "verification_unexpected_failure",
                reason,
                probes,
            ));
        }
    } else if stored_was_hash_divergence {
        if !fail_eval.passed {
            return Ok(build_verify_inconclusive(
                proof,
                "verification_unexpected_failure",
                format!(
                    "Build verification is inconclusive: swapped task order [{}] failed ({}) instead of reproducing the stored output-hash divergence.",
                    evidence.fail_order.join(", "),
                    if fail_eval.excerpt.trim().is_empty() {
                        "<empty>".to_string()
                    } else {
                        fail_eval.excerpt.trim().to_string()
                    }
                ),
                probes,
            ));
        }
        let actual_divergent_paths = crate::bisect_tasks::divergent_output_paths(
            &pass_eval.output_hashes,
            &fail_eval.output_hashes,
        );
        if actual_divergent_paths != expected_divergent_paths {
            return Ok(build_verify_inconclusive(
                proof,
                "verification_unexpected_failure",
                format!(
                    "Build verification is inconclusive: swapped task order [{}] diverged on output path(s) [{}] instead of the stored affected path(s) [{}].",
                    evidence.fail_order.join(", "),
                    actual_divergent_paths.join(", "),
                    expected_divergent_paths.join(", "),
                ),
                probes,
            ));
        }
    } else if !fail_eval.passed && !has_substantive_build_failure_identity(&fail_eval.excerpt) {
        return Ok(build_verify_inconclusive(
            proof,
            "verification_unexpected_failure",
            format!(
                "Build verification is inconclusive: swapped task order [{}] failed without establishing substantive failure identity ({}).",
                evidence.fail_order.join(", "),
                if fail_eval.excerpt.trim().is_empty() {
                    "<empty>".to_string()
                } else {
                    fail_eval.excerpt.trim().to_string()
                },
            ),
            probes,
        ));
    }

    let mut out = proof.clone();
    out.probes_executed = probes;
    if !proof.verdict.is_proven() {
        out.cause_kind = "single_adjacent_task_swap".to_string();
        out.necessity_proven = true;
        out.sufficiency_proven = true;
        out.verification = ProofVerification {
            pass_replayed_identical: true,
            fail_replayed_identical: true,
            prefix_identical: true,
        };
    }
    out.verdict = ProofVerdict::ProvenBuildCausal;
    Ok(out)
}

fn validate_build_deterministic_evidence(
    evidence: &BuildCausalEvidence,
) -> std::result::Result<(), String> {
    if evidence.fail_order.is_empty() || evidence.fail_order.iter().any(|t| t.trim().is_empty()) {
        return Err(
            "Build verification is inconclusive: buildEvidence.failOrder is missing or empty."
                .to_string(),
        );
    }
    if !evidence.second_fail_order.is_empty()
        && evidence.second_fail_order.iter().any(|t| t.trim().is_empty())
    {
        return Err(
            "Build verification is inconclusive: buildEvidence.secondFailOrder contains an empty task."
                .to_string(),
        );
    }
    Ok(())
}

fn verify_build_deterministic_proof(
    proof: &CausalProof,
    evidence: &BuildCausalEvidence,
    build_eval_opt: Option<&mut dyn FnMut(&[String]) -> Result<TaskOrderEval>>,
) -> Result<CausalProof> {
    if let Err(reason) = validate_build_deterministic_evidence(evidence) {
        return Ok(build_verify_inconclusive(
            proof,
            "inconsistent_build_evidence",
            reason,
            0,
        ));
    }

    let output_files: Vec<String> = evidence
        .pass_output_hashes
        .keys()
        .chain(evidence.fail_output_hashes.keys())
        .chain(evidence.divergent_output_paths.iter())
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    let has_second = !evidence.second_fail_order.is_empty()
        && evidence.second_fail_order != evidence.fail_order;
    let second_order = has_second.then_some(evidence.second_fail_order.as_slice());

    let mut runner = BuildVerifyRunner::new(evidence, &output_files, build_eval_opt)?;
    let (ev1, ev2_opt, probes) =
        match runner.eval_pair_consistent_cc(&evidence.fail_order, second_order)? {
            Ok(res) => res,
            Err((cause_kind, reason, probes)) => {
                return Ok(build_verify_inconclusive(
                    proof,
                    cause_kind,
                    reason,
                    probes,
                ));
            }
        };

    let all_passed = ev1.passed && ev2_opt.as_ref().is_none_or(|e| e.passed);
    if all_passed {
        let mut missing = missing_expected_outputs(&ev1, &output_files);
        if let Some(ref ev2) = ev2_opt {
            for m in missing_expected_outputs(ev2, &output_files) {
                if !missing.contains(&m) {
                    missing.push(m);
                }
            }
            missing.sort();
        }
        if !missing.is_empty() {
            return Ok(build_verify_inconclusive(
                proof,
                "verification_missing_outputs",
                format!(
                    "Cannot certify deterministic build fix: expected output file(s) missing during verification ({}).",
                    missing.join(", ")
                ),
                probes,
            ));
        }
        let mut out = proof.clone();
        out.probes_executed = probes;
        out.verdict = ProofVerdict::Fixed;
        out.cause_kind = "fixed".to_string();
        if has_second {
            out.explanation = format!(
                "Both witness task orders ([{}] and [{}]) now PASS with expected outputs present; the deterministic build failure is fixed.",
                evidence.fail_order.join(", "),
                evidence.second_fail_order.join(", ")
            );
        } else {
            out.explanation = format!(
                "Witness task order [{}] now PASSES with expected outputs present; the deterministic build failure is fixed.",
                evidence.fail_order.join(", ")
            );
        }
        return Ok(out);
    }

    let stored_fail_eval = build_stored_fail_eval(evidence);
    if let Some(ref ev2) = ev2_opt {
        let witnesses_match = !ev1.passed && !ev2.passed && build_failure_identity_matches(&ev1, ev2);
        let matches_stored = stored_fail_eval.as_ref().is_none_or(|orig| {
            build_failure_identity_matches(orig, &ev1) && build_failure_identity_matches(orig, ev2)
        });
        if witnesses_match && matches_stored {
            let mut out = proof.clone();
            out.probes_executed = probes;
            if !proof.verdict.is_proven() {
                out.verdict = ProofVerdict::ProvenDeterministic;
                out.cause_kind = "deterministic_build_failure".to_string();
                out.necessity_proven = true;
                out.sufficiency_proven = true;
                out.verification.fail_replayed_identical = true;
            }
            return Ok(out);
        }
        let reason = if ev1.passed != ev2.passed {
            format!(
                "Deterministic build verification is inconclusive: one witness order passed while the other failed ([{}] passed={}, [{}] passed={}).",
                evidence.fail_order.join(", "),
                ev1.passed,
                evidence.second_fail_order.join(", "),
                ev2.passed
            )
        } else if !witnesses_match {
            format!(
                "Deterministic build verification is inconclusive: both witness orders ([{}] and [{}]) failed, but with different or empty failure identities.",
                evidence.fail_order.join(", "),
                evidence.second_fail_order.join(", ")
            )
        } else {
            format!(
                "Deterministic build verification is inconclusive: both witness orders ([{}] and [{}]) failed with an unrelated failure ({}) instead of the stored failure ({}).",
                evidence.fail_order.join(", "),
                evidence.second_fail_order.join(", "),
                ev1.excerpt.trim(),
                stored_fail_eval
                    .as_ref()
                    .map(|e| e.excerpt.as_str())
                    .unwrap_or("")
            )
        };
        return Ok(build_verify_inconclusive(
            proof,
            "verification_unexpected_failure",
            reason,
            probes,
        ));
    }

    let matches_stored = has_substantive_build_failure_identity(&ev1.excerpt)
        && stored_fail_eval
            .as_ref()
            .is_none_or(|orig| build_failure_identity_matches(orig, &ev1));
    if !matches_stored {
        return Ok(build_verify_inconclusive(
            proof,
            "verification_unexpected_failure",
            format!(
                "Deterministic build verification is inconclusive: witness order [{}] failed with an unrelated or empty failure ({}) instead of the stored failure ({}).",
                evidence.fail_order.join(", "),
                if ev1.excerpt.trim().is_empty() {
                    "<empty>".to_string()
                } else {
                    ev1.excerpt.trim().to_string()
                },
                stored_fail_eval
                    .as_ref()
                    .map(|e| e.excerpt.as_str())
                    .unwrap_or("")
            ),
            probes,
        ));
    }

    let mut out = proof.clone();
    out.probes_executed = probes;
    if !proof.verdict.is_proven() {
        out.verdict = ProofVerdict::ProvenDeterministic;
        out.cause_kind = "deterministic_build_failure".to_string();
        out.necessity_proven = true;
        out.sufficiency_proven = true;
        out.verification.fail_replayed_identical = true;
    }
    Ok(out)
}

#[cfg(test)]
mod adv_depth1;

#[cfg(test)]
mod adv_factor;

#[cfg(test)]
mod adv_flip;

#[cfg(test)]
mod adv_schedule;

#[cfg(test)]
mod adv_verify;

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

    pub(super) fn make_event(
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

    pub(super) fn write_mock_run(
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
    # Like real workers: a complete decision manifest when requested or on failure.
    if cfg.get("recordBranchPoints") or not passed:
        bp = {{"step": {pivot}, "chosenTid": 1 if chose_t1 else 0, "alternatives": [0 if chose_t1 else 1],
              "loc": "race.py:8", "op": "prep"}}
        with open(os.path.join(run_dir, "branch_points.json"), "w") as out:
            json.dump({{"schemaVersion": "rewind-branch-points/v1", "runId": cfg.get("runId"),
                       "totalBranchPoints": 1, "truncated": False, "branchPoints": [bp]}}, out)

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
            total_branch_points: None, truncated: None,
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
        assert_eq!(
            proof.verdict,
            ProofVerdict::ProvenCausal,
            "{}: {}",
            proof.cause_kind,
            proof.explanation
        );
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

        let mut shifted = proof.clone();
        shifted.pass_twin = None;
        shifted.pivot.as_mut().unwrap().step = 99;
        let checked = verify_proof(Some(&store), Some(&adapter), &shifted, None).unwrap();
        assert_eq!(checked.verdict, ProofVerdict::ProvenCausal);
        assert_eq!(checked.pivot.unwrap().step, 3);

        // verify_proof after fix -> FIXED
        bug_fixed.store(true, Ordering::Relaxed);
        let after = verify_proof(Some(&store), Some(&adapter), &proof, None).unwrap();
        assert_eq!(after.verdict, ProofVerdict::Fixed);
    }

    #[test]
    fn prove_schedule_causation_falls_back_when_branch_points_absent_and_handles_non_replayable() {
        let tmp = tempdir().unwrap();
        let store = RunStore::new(tmp.path().join("runs"));
        // Exactly what ScheduleMockAdapter's unforced failing run emits (detail "wrong"), so the
        // recording replay reproduces the failure and may supply branch points.
        let mut events = vec![
            make_event(0, "T0", EventKind::RunStart, "start", "", ""),
            make_event(1, "T0", EventKind::ThreadCreate, "thread.start", "race.py:5", "T1"),
            make_event(2, "T0", EventKind::Step, "prep", "race.py:8", ""),
            make_event(3, "T0", EventKind::MemRead, "read", "race.py:12", "shared_x"),
            make_event(4, "T1", EventKind::MemWrite, "write", "race.py:21", "shared_x"),
        ];
        events[0].detail = "seed=7".to_string();
        events[3].detail = "wrong".to_string();
        events[4].detail = "wrong".to_string();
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
        assert_eq!(proof.verdict, ProofVerdict::ProvenCausal, "{}", proof.explanation);
        assert_eq!(proof.pivot.as_ref().unwrap().step, 3);
        // Every executed run (recording replay, candidates, control, both cold replays) is in the
        // outcome ledger exactly once, next to the original.
        assert_eq!(proof.outcome_breakdown.total_runs(), 1 + proof.probes_executed);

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
# Like a real worker: one thread, so a complete decision manifest with no decision points.
if cfg.get("recordBranchPoints") or not fixed:
    with open(os.path.join(run_dir, "branch_points.json"), "w") as out:
        json.dump({{"schemaVersion": "rewind-branch-points/v1", "runId": cfg.get("runId"),
                   "totalBranchPoints": 0, "truncated": False, "branchPoints": []}}, out)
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
    json.dump({{"status": "fail" if failed else "pass", "exitCode": 1 if failed else 0, "steps": 1, "virtualTimeNs": 1000,
               "failure": {{"kind": "assertion", "message": "counter mismatch", "step": 1}} if failed else None}}, out)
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
        for max_probes in 0..=3 {
            let limited = prove_auto(
                &store,
                &adapter,
                "pert_fail",
                &ProveConfig {
                    max_probes,
                    ..Default::default()
                },
            )
            .unwrap();
            assert!(limited.probes_executed <= max_probes);
        }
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
    json.dump({"status": "fail" if failed else "pass", "exitCode": 1 if failed else 0, "steps": 1, "virtualTimeNs": 1000,
               "failure": {"kind": "assertion", "message": "counter mismatch", "step": 1} if failed else None}, out)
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
                excerpt: if ok { String::new() } else { "missing gen output".to_string() },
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
        fs::write(proj.join("settings.gradle.kts"), "rootProject.name = \"demo\"\n").unwrap();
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
mkdir -p build/reports/rewind
printf '%s\n' "$order" | tr ',' '\n' > build/reports/rewind/task-order.txt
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
            gradle_args: vec!["--no-configuration-cache".to_string()],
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
        std::fs::write(proj.join("settings.gradle"), "rootProject.name = 'demo'\n").unwrap();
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
        fs::write(gw_proj.join("settings.gradle.kts"), "rootProject.name = \"snap\"\n").unwrap();
        let gw = gw_proj.join("gradlew");
        let script = r#"#!/usr/bin/env bash
set -euo pipefail
order=""
for arg in "$@"; do
  case "$arg" in
    -Prewind.taskOrder=*) order="${arg#-Prewind.taskOrder=}" ;;
  esac
done
mkdir -p build/reports/rewind
printf '%s\n' "$order" | tr ',' '\n' > build/reports/rewind/task-order.txt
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
    fn prove_schedule_causation_finds_isolated_nonmonotone_tail_pivot() {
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
            total_branch_points: None, truncated: None,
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
    res = {"status": "pass" if is_pass else "fail", "exitCode": 0 if is_pass else 1, "steps": 13, "virtualTimeNs": 13000,
           "failure": None if is_pass else {"kind": "assertion", "message": "counter mismatch", "step": 13}}
else:
    fs_step = cfg.get("forcedStep")
    ft = cfg.get("forcedTid")
    # Branch points steps 2..=7 pass when forced to T1; steps 8..=13 fail even if forced to T1.
    passed = (fs_step is not None and fs_step == 7 and ft == 1)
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
    res = {"status": "pass" if passed else "fail", "exitCode": 0 if passed else 1, "steps": 13, "virtualTimeNs": 13000,
           "failure": None if passed else {"kind": "assertion", "message": "counter mismatch", "step": 13}}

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

        let mut rec = store.read_run_record("long_fail").unwrap().0;
        rec.target = "tests/test_x.py".into();
        let req = build_request_from_record(&rec, &ProveConfig::default());
        assert_eq!(req.target_kind, "pytest");
        assert_ne!(
            build_pass_fork_request(&req, &rec, &fail_dir, 7, 1, 2).seed,
            rec.seed
        );
        let proof = prove_schedule_causation(
            &store,
            &LongBinaryAdapter,
            "long_fail",
            &ProveConfig::default(),
        )
        .unwrap();
        assert_eq!(
            proof.verdict,
            ProofVerdict::ProvenCausal,
            "{}: {}",
            proof.cause_kind,
            proof.explanation
        );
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

        let cfg = ProveBuildConfig {
            gradle_args: s(&["-Pflag=true", "--init-script", "init.gradle"]),
            ..cfg
        };
        let det =
            prove_build_causation_with_eval(&s(&[":a", ":b"]), &s(&[":b", ":a"]), &cfg, |_| {
                Ok(TaskOrderEval {
                    passed: false,
                    output_hashes: BTreeMap::new(),
                    excerpt: "compile error".to_string(),
                })
            })
        .unwrap();
        assert_eq!(det.verdict, ProofVerdict::ProvenDeterministic);
        assert_eq!(det.cause_kind, "deterministic_build_failure");
        assert_eq!(det.build_evidence.unwrap().gradle_args, cfg.gradle_args);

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
            total_branch_points: None, truncated: None,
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
    res = {"status": "pass" if is_pass else "fail", "exitCode": 0 if is_pass else 1, "steps": 13, "virtualTimeNs": 13000,
           "failure": None if is_pass else {"kind": "assertion", "message": "counter mismatch", "step": 13}}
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
    res = {"status": "pass" if passed else "fail", "exitCode": 0 if passed else 1, "steps": 13, "virtualTimeNs": 13000,
           "failure": None if passed else {"kind": "assertion", "message": "counter mismatch", "step": 13}}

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
        // Direct deciding_step=7 hit proves in 4 probes (pass, fail, replay pass, replay fail), <= 8.
        assert!(
            hinted_proof.probes_executed <= 8,
            "expected hinted proof in <= 8 probes, got {}",
            hinted_proof.probes_executed
        );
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
res = {{"status": "pass" if passed else "fail", "exitCode": 0 if passed else 1, "steps": 1, "virtualTimeNs": 1000,
       "failure": None if passed else {{"kind": "assertion", "message": "counter mismatch", "step": 1}}}}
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
                config_path: &Path,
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
                config_path: &Path,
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
                config_path: &Path,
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
                config_path: &Path,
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
                config_path: &Path,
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
            // FULL re-executed, CLEAN, FULL minus the factor, CLEAN plus the factor, and a replay of each.
            assert!(
                adapter.total_calls.load(Ordering::Relaxed) <= 8,
                "expected <= 8 perturbation probes (4 runs + 4 replays), got {}",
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
    res = {{"status": "pass" if is_pass else "fail", "exitCode": 0 if is_pass else 1, "steps": 4, "virtualTimeNs": 4000,
           "failure": None if is_pass else {{"kind": "assertion", "message": "counter mismatch", "step": 4}}}}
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
    res = {{"status": "pass" if is_pass else "fail", "exitCode": 0 if is_pass else 1, "steps": 4, "virtualTimeNs": 4000,
           "failure": None if is_pass else {{"kind": "assertion", "message": "counter mismatch", "step": 4}}}}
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
            "failure": None if is_pass else {{"kind": "assertion", "message": "counter mismatch", "step": 4}},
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
                total_branch_points: None, truncated: None,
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
        assert_eq!(
            proof.verdict,
            ProofVerdict::ProvenCausal,
            "{}: {}",
            proof.cause_kind,
            proof.explanation
        );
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
                total_branch_points: None, truncated: None,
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
    res = {"status": "pass" if is_pass else "fail", "exitCode": 0 if is_pass else 1, "steps": 7, "virtualTimeNs": 7000,
           "failure": None if is_pass else {"kind": "assertion", "message": "counter mismatch", "step": 7}}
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
    res = {"status": "pass" if is_pass else "fail", "exitCode": 0 if is_pass else 1, "steps": 7, "virtualTimeNs": 7000,
           "failure": None if is_pass else {"kind": "assertion", "message": "counter mismatch", "step": 7}}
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
            total_branch_points: None, truncated: None,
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
        assert_eq!(
            proof.verdict,
            ProofVerdict::ProvenCausal,
            "{}: {}",
            proof.cause_kind,
            proof.explanation
        );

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
        fs::write(proj.join("settings.gradle.kts"), "rootProject.name = \"targeted\"\n").unwrap();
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
mkdir -p build/reports/rewind
printf '%s\n' "$order" | tr ',' '\n' > build/reports/rewind/task-order.txt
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
            gradle_args: vec!["--no-configuration-cache".to_string()],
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
            total_branch_points: None, truncated: None,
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
        // F-PROOF-03: a configured signature that misses the original run refuses the proof
        // (previously matching was silently switched off and the proof went ahead).
        assert_eq!(unmatched_proof.verdict, ProofVerdict::Inconclusive);
        assert_eq!(unmatched_proof.cause_kind, "signature_mismatch");
        assert_eq!(unmatched_proof.probes_executed, 0);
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
                config_path: &Path,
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

    #[test]
    fn prove_schedule_verdict_deadlock_with_abort_echo_is_not_blocker_failure() {
        let tmp = tempdir().unwrap();
        let store = RunStore::new(tmp.path().join("runs"));
        let events = vec![make_event(0, "T0", EventKind::RunStart, "start", "", "")];
        let msg = "deadlock detected: T1 (holds [lock:1], waits for lock:2) -> T2 (holds [lock:2], waits for lock:1)";
        let dir = write_mock_run(&store, "dl_run", RunStatus::Deadlock, 17, &events, None, Some(true));
        let (mut rec, _) = store.read_run_record("dl_run").unwrap();
        rec.target_reached = Some(true);
        rec.target_entry = Some(true);
        rec.valid_completion = Some(false);
        rec.failure = Some(FailureInfo {
            kind: "deadlock".to_string(),
            message: msg.to_string(),
            step: Some(17),
            thread: Some("T1".to_string()),
            location: None,
            deadlock: None,
            divergence: None,
        });
        rec.first_blocker = Some(crate::schema::BlockerInfo {
            phase: "target".to_string(),
            class_name: Some("com.example.TransferTest#transferBuggy".to_string()),
            exception_type: Some("dev.rewind.rt.RewindAbortError".to_string()),
            message: msg.to_string(),
            stack_top: None,
        });
        store.write_run_record(&dir, &rec).unwrap();
        assert!(check_non_provable_outcome(&rec, "a causal proof").is_none());

        let mut vt = rec.clone();
        vt.status = RunStatus::Timeout;
        let vt_msg = "virtual timeout exceeded (30000000000ns)";
        vt.failure.as_mut().unwrap().kind = "timeout".to_string();
        vt.failure.as_mut().unwrap().message = vt_msg.to_string();
        vt.first_blocker.as_mut().unwrap().exception_type = Some("timeout".to_string());
        vt.first_blocker.as_mut().unwrap().message = vt_msg.to_string();
        assert!(check_non_provable_outcome(&vt, "a causal proof").is_none());

        // A genuine earlier blocker on a deadlock run still refuses with blocker_failure.
        let mut genuine = rec.clone();
        genuine.first_blocker = Some(crate::schema::BlockerInfo {
            phase: "setup".to_string(),
            class_name: Some("com.example.TransferTest".to_string()),
            exception_type: Some("java.lang.IllegalStateException".to_string()),
            message: "fixture broken".to_string(),
            stack_top: None,
        });
        let p = check_non_provable_outcome(&genuine, "a causal proof").expect("blocker proof");
        assert_eq!(p.cause_kind, "blocker_failure");
        assert_eq!(p.verdict, ProofVerdict::Inconclusive);

        // Wall-clock watchdog kills and non-replayable deadlocks are never provable.
        let mut wall = rec.clone();
        wall.status = RunStatus::Timeout;
        wall.first_blocker = None;
        wall.failure.as_mut().unwrap().kind = "wall_timeout".to_string();
        wall.failure.as_mut().unwrap().message = "exceeded 60000ms".to_string();
        let p_wall = check_non_provable_outcome(&wall, "a causal proof").expect("wall proof");
        assert_eq!(p_wall.cause_kind, "environment_failure");

        let mut non_replayable = rec.clone();
        non_replayable.replayable = Some(false);
        let p_nr = check_non_provable_outcome(&non_replayable, "a causal proof").expect("nr proof");
        assert_eq!(p_nr.cause_kind, "non_replayable");
    }

    #[test]
    fn prove_build_confirmations_are_cold_unsplit_runs_not_snapshot_restores() {
        let dir = tempdir().unwrap();
        let proj = dir.path();
        fs::create_dir_all(proj.join("build")).unwrap();
        let passing: Vec<String> = vec![":gen".to_string(), ":use".to_string()];
        let failing: Vec<String> = vec![":use".to_string(), ":gen".to_string()];
        let cfg = ProveBuildConfig {
            project_dir: proj.to_string_lossy().into_owned(),
            tasks: passing.clone(),
            snapshot: crate::snapshot::SnapshotRunConfig {
                mode: crate::snapshot::SnapshotMode::Turbo,
                threshold_steps: Some(1),
                ..Default::default()
            },
            ..Default::default()
        };
        // Pre-populated cache whose prefixes equal both complete orders.
        let cache_dir = tempdir().unwrap();
        let mut cache = BuildPrefixSnapshotCache::new(cache_dir.path().to_path_buf());
        cache
            .capture_prefix_snapshot(&passing, &proj.join("build"), None)
            .unwrap();
        cache
            .capture_prefix_snapshot(&failing, &proj.join("build"), None)
            .unwrap();

        let calls: std::cell::RefCell<Vec<(Vec<String>, bool)>> = Default::default();
        let (proof, stats) = prove_build_causation_with_eval_and_cache(
            &passing,
            &failing,
            &cfg,
            &mut cache,
            |tasks, reset_clean| {
                calls.borrow_mut().push((tasks.to_vec(), reset_clean));
                let g = tasks.iter().position(|t| t == ":gen");
                let u = tasks.iter().position(|t| t == ":use");
                let ok = !matches!((g, u), (Some(gi), Some(ui)) if gi > ui);
                Ok(TaskOrderEval {
                    passed: ok,
                    output_hashes: BTreeMap::new(),
                    excerpt: if ok { String::new() } else { "use before gen".to_string() },
                })
            },
        )
        .unwrap();
        assert_eq!(proof.verdict, ProofVerdict::ProvenBuildCausal);
        let calls = calls.into_inner();
        assert!(calls.len() >= 4, "{calls:?}");
        // The 4 confirmations (p1, p2, f1, f2) each invoke the runner with the full order and a
        // clean build dir: none of them is a restored snapshot or a prefix+suffix split.
        assert_eq!(
            calls[calls.len() - 4..].to_vec(),
            vec![
                (passing.clone(), true),
                (passing.clone(), true),
                (failing.clone(), true),
                (failing.clone(), true),
            ]
        );
        assert_eq!(stats.independent_confirmations, 4);
        assert_eq!(
            proof.snapshot_stats.as_ref().unwrap().independent_confirmations,
            4
        );
    }

    fn make_build_causal_proof_with_outputs(project_dir: &str, out_path: &str) -> CausalProof {
        let mut pass_hashes = BTreeMap::new();
        pass_hashes.insert(out_path.to_string(), "sha256:clean001".to_string());
        let mut fail_hashes = BTreeMap::new();
        fail_hashes.insert(out_path.to_string(), "sha256:dirty999".to_string());
        let mut proof = build_inconclusive_proof(
            "single_adjacent_task_swap",
            "Swapping :gen and :use changes output hash.".to_string(),
            None,
            Some(":gen :use".to_string()),
            None,
            6,
        );
        proof.verdict = ProofVerdict::ProvenBuildCausal;
        proof.minimal_diff_size = 1;
        proof.necessity_proven = true;
        proof.sufficiency_proven = true;
        proof.build_evidence = Some(BuildCausalEvidence {
            gradle_args: Vec::new(),
            project_dir: project_dir.to_string(),
            tasks: vec![":gen".to_string(), ":use".to_string()],
            pass_order: vec![":gen".to_string(), ":use".to_string()],
            fail_order: vec![":use".to_string(), ":gen".to_string()],
            swapped_pair: (":gen".to_string(), ":use".to_string()),
            pass_output_hashes: pass_hashes,
            fail_output_hashes: fail_hashes,
            ..Default::default()
        });
        proof
    }

    #[test]
    fn verify_build_causal_never_returns_fixed_when_expected_outputs_missing() {
        let proof = make_build_causal_proof_with_outputs("/tmp/proj", "build/libs/app.jar");

        // Both orders pass, but both report "missing" for the tracked output -> INCONCLUSIVE, never FIXED.
        let mut both_missing = |_order: &[String]| -> Result<TaskOrderEval> {
            let mut hashes = BTreeMap::new();
            hashes.insert("build/libs/app.jar".to_string(), "missing".to_string());
            Ok(TaskOrderEval {
                passed: true,
                output_hashes: hashes,
                excerpt: String::new(),
            })
        };
        let res = verify_proof(None, None, &proof, Some(&mut both_missing)).unwrap();
        assert_eq!(res.verdict, ProofVerdict::Inconclusive);
        assert_eq!(res.cause_kind, "verification_missing_outputs");
        assert!(
            res.explanation.contains("build/libs/app.jar"),
            "expected missing file name in explanation: {}",
            res.explanation
        );

        // Re-verifying the INCONCLUSIVE(verification_missing_outputs) proof once outputs are present -> FIXED.
        let mut now_present = |_order: &[String]| -> Result<TaskOrderEval> {
            let mut hashes = BTreeMap::new();
            hashes.insert("build/libs/app.jar".to_string(), "sha256:fixed123".to_string());
            Ok(TaskOrderEval {
                passed: true,
                output_hashes: hashes,
                excerpt: String::new(),
            })
        };
        let rechecked = verify_proof(None, None, &res, Some(&mut now_present)).unwrap();
        assert_eq!(rechecked.verdict, ProofVerdict::Fixed);
        assert_eq!(rechecked.cause_kind, "fixed");

        // Omitting the tracked output key altogether also yields INCONCLUSIVE, never FIXED.
        let mut omitted_keys = |_order: &[String]| -> Result<TaskOrderEval> {
            Ok(TaskOrderEval {
                passed: true,
                output_hashes: BTreeMap::new(),
                excerpt: String::new(),
            })
        };
        let omitted = verify_proof(None, None, &proof, Some(&mut omitted_keys)).unwrap();
        assert_eq!(omitted.verdict, ProofVerdict::Inconclusive);
        assert_eq!(omitted.cause_kind, "verification_missing_outputs");

        // If pass_order produces the real artifact while fail_order is missing it -> still PROVEN_BUILD_CAUSAL.
        let mut fail_only_missing = |order: &[String]| -> Result<TaskOrderEval> {
            let mut hashes = BTreeMap::new();
            let val = if order.first().map(String::as_str) == Some(":gen") {
                "sha256:clean001"
            } else {
                "missing"
            };
            hashes.insert("build/libs/app.jar".to_string(), val.to_string());
            Ok(TaskOrderEval {
                passed: true,
                output_hashes: hashes,
                excerpt: String::new(),
            })
        };
        let still_buggy = verify_proof(None, None, &proof, Some(&mut fail_only_missing)).unwrap();
        assert_eq!(still_buggy.verdict, ProofVerdict::ProvenBuildCausal);
    }

    #[test]
    fn verify_build_causal_fixed_on_matching_hashes_and_proven_on_divergence() {
        let proof = make_build_causal_proof_with_outputs("/tmp/proj", "build/libs/app.jar");

        let mut same_hashes = |_order: &[String]| -> Result<TaskOrderEval> {
            let mut hashes = BTreeMap::new();
            hashes.insert("build/libs/app.jar".to_string(), "sha256:fixed999".to_string());
            Ok(TaskOrderEval {
                passed: true,
                output_hashes: hashes,
                excerpt: String::new(),
            })
        };
        let fixed = verify_proof(None, None, &proof, Some(&mut same_hashes)).unwrap();
        assert_eq!(fixed.verdict, ProofVerdict::Fixed);
        assert_eq!(fixed.cause_kind, "fixed");

        let mut diverging_hashes = |order: &[String]| -> Result<TaskOrderEval> {
            let mut hashes = BTreeMap::new();
            let val = if order.first().map(String::as_str) == Some(":gen") {
                "sha256:clean001"
            } else {
                "sha256:dirty999"
            };
            hashes.insert("build/libs/app.jar".to_string(), val.to_string());
            Ok(TaskOrderEval {
                passed: true,
                output_hashes: hashes,
                excerpt: String::new(),
            })
        };
        let still_causal = verify_proof(None, None, &proof, Some(&mut diverging_hashes)).unwrap();
        assert_eq!(still_causal.verdict, ProofVerdict::ProvenBuildCausal);
    }

    #[test]
    fn verify_build_deterministic_returns_inconclusive_when_expected_outputs_missing() {
        let mut fail_hashes = BTreeMap::new();
        fail_hashes.insert("build/libs/app.jar".to_string(), "missing".to_string());
        let mut proof = build_inconclusive_proof(
            "deterministic_build_failure",
            "Build failed deterministically.".to_string(),
            None,
            Some(":compile :jar".to_string()),
            None,
            2,
        );
        proof.verdict = ProofVerdict::ProvenDeterministic;
        proof.necessity_proven = true;
        proof.sufficiency_proven = true;
        proof.build_evidence = Some(BuildCausalEvidence {
            project_dir: "/tmp/proj".to_string(),
            tasks: vec![":compile".to_string(), ":jar".to_string()],
            pass_order: Vec::new(),
            fail_order: vec![":compile".to_string(), ":jar".to_string()],
            fail_output_hashes: fail_hashes,
            ..Default::default()
        });

        let mut pass_but_missing = |_order: &[String]| -> Result<TaskOrderEval> {
            let mut hashes = BTreeMap::new();
            hashes.insert("build/libs/app.jar".to_string(), "missing".to_string());
            Ok(TaskOrderEval {
                passed: true,
                output_hashes: hashes,
                excerpt: String::new(),
            })
        };
        let missing_res = verify_proof(None, None, &proof, Some(&mut pass_but_missing)).unwrap();
        assert_eq!(missing_res.verdict, ProofVerdict::Inconclusive);
        assert_eq!(missing_res.cause_kind, "verification_missing_outputs");
        assert!(missing_res.explanation.contains("build/libs/app.jar"));

        let mut pass_with_output = |_order: &[String]| -> Result<TaskOrderEval> {
            let mut hashes = BTreeMap::new();
            hashes.insert("build/libs/app.jar".to_string(), "sha256:built123".to_string());
            Ok(TaskOrderEval {
                passed: true,
                output_hashes: hashes,
                excerpt: String::new(),
            })
        };
        let fixed_res = verify_proof(None, None, &proof, Some(&mut pass_with_output)).unwrap();
        assert_eq!(fixed_res.verdict, ProofVerdict::Fixed);
        assert_eq!(fixed_res.cause_kind, "fixed");
    }

    #[test]
    fn prove_build_causation_rejects_missing_expected_outputs_on_confirmation() {
        let passing = vec![":gen".to_string(), ":use".to_string()];
        let failing = vec![":use".to_string(), ":gen".to_string()];
        let cfg = ProveBuildConfig {
            project_dir: "/tmp/proj".to_string(),
            tasks: passing.clone(),
            output_files: vec!["build/libs/app.jar".to_string()],
            ..Default::default()
        };

        // Discovery sees clean vs dirty, while confirmation sees "missing" on both orders.
        let proof = prove_build_causation_with_eval_and_verify(
            &passing,
            &failing,
            &cfg,
            |order| {
                let mut hashes = BTreeMap::new();
                let val = if order.first().map(String::as_str) == Some(":gen") {
                    "sha256:clean001"
                } else {
                    "sha256:dirty999"
                };
                hashes.insert("build/libs/app.jar".to_string(), val.to_string());
                Ok(TaskOrderEval {
                    passed: true,
                    output_hashes: hashes,
                    excerpt: String::new(),
                })
            },
            |_order| {
                let mut hashes = BTreeMap::new();
                hashes.insert("build/libs/app.jar".to_string(), "missing".to_string());
                Ok(TaskOrderEval {
                    passed: true,
                    output_hashes: hashes,
                    excerpt: String::new(),
                })
            },
        )
        .unwrap();
        assert_eq!(proof.verdict, ProofVerdict::Inconclusive);
        assert_eq!(proof.cause_kind, "missing_expected_outputs");
        assert!(proof.explanation.contains("build/libs/app.jar"));
    }

    #[cfg(unix)]
    #[test]
    fn verify_build_causal_default_eval_cleans_subprojects_and_disables_cc() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let proj = dir.path();
        let gradlew = proj.join("gradlew");
        let args_log = proj.join("verify-args.log");

        fs::write(proj.join("settings.gradle.kts"), "rootProject.name = \"demo\"\n").unwrap();
        fs::create_dir_all(proj.join("build")).unwrap();
        fs::write(proj.join("build/stale.txt"), "root-stale").unwrap();
        fs::create_dir_all(proj.join("buildSrc/build")).unwrap();
        fs::write(proj.join("buildSrc/build/stale.jar"), "buildsrc-stale").unwrap();
        fs::create_dir_all(proj.join("sub-a/build")).unwrap();
        fs::write(proj.join("sub-a/build.gradle.kts"), "// subproject a\n").unwrap();
        fs::write(proj.join("sub-a/build/stale.txt"), "sub-a-stale").unwrap();
        let pkg_build_java = proj.join("src/main/java/com/example/build/BuildConfig.java");
        fs::create_dir_all(pkg_build_java.parent().unwrap()).unwrap();
        fs::write(&pkg_build_java, "package com.example.build;\nclass BuildConfig {}\n").unwrap();

        let script = r#"#!/usr/bin/env bash
set -euo pipefail
echo "$*" >> verify-args.log
for stale in build/stale.txt buildSrc/build/stale.jar sub-a/build/stale.txt sub-a/build/out.txt; do
  if [ -e "$stale" ]; then
    echo "stale output not cleaned before verify run: $stale" >&2
    exit 1
  fi
done
order=""
for arg in "$@"; do
  case "$arg" in
    -Prewind.taskOrder=*) order="${arg#-Prewind.taskOrder=}" ;;
  esac
done
mkdir -p build/reports/rewind sub-a/build
printf '%s\n' "$order" | tr ',' '\n' > build/reports/rewind/task-order.txt
printf 'deterministic-fixed-output' > sub-a/build/out.txt
exit 0
"#;
        fs::write(&gradlew, script).unwrap();
        let mut perms = fs::metadata(&gradlew).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&gradlew, perms).unwrap();

        let mut proof = make_build_causal_proof_with_outputs(
            &proj.to_string_lossy(),
            "sub-a/build/out.txt",
        );
        let ev = proof.build_evidence.as_mut().unwrap();
        ev.gradle_args = vec!["--configuration-cache".to_string()];
        ev.configuration_cache_enabled = Some(false);

        let verified = verify_proof(None, None, &proof, None).unwrap();
        assert_eq!(verified.verdict, ProofVerdict::Fixed);
        assert_eq!(verified.cause_kind, "fixed");
        assert!(
            pkg_build_java.is_file(),
            "source package directory named 'build' must never be deleted"
        );

        let logged = fs::read_to_string(&args_log).unwrap();
        let lines: Vec<&str> = logged.lines().collect();
        assert_eq!(lines.len(), 2, "expected pass_order and fail_order runs: {logged}");
        for line in lines {
            assert!(
                line.contains("--no-configuration-cache"),
                "expected --no-configuration-cache when configuration_cache_enabled=Some(false): {line}"
            );
            assert!(
                !line.split_whitespace().any(|t| t == "--configuration-cache"),
                "verify run must not keep --configuration-cache when disabled: {line}"
            );
        }
    }

    #[test]
    fn rt03_enumerate_and_roundtrip_all_supported_perturbations() {
        let p = PerturbationConfig {
            clock_chaos: true,
            clock_epoch: Some(ClockEpoch::Dst),
            clock_epoch_ms: Some(1_750_000_000_000),
            listdir_shuffle: true,
            hermetic_fs: true,
            fail_on_unhermetic_fs: true,
            scrub_env: true,
            gc_chaos: true,
            test_order_seed: Some(77),
            check_state_leak: true,
            detect_subprocess: true,
            detect_lock_cycles: true,
            detect_races: true,
            check_resource_leaks: true,
            cancel_chaos: true,
            seed_entropy: true,
            spurious_wakeups: true,
            stale_reads: true,
            timeout_chaos: true,
            interrupt_chaos: true,
            collection_shuffle: true,
            check_static_mutation: true,
            detect_port_leaks: true,
            detect_check_then_act: true,
            detect_fragile_asserts: true,
            shuffle_classpath: true,
            step_cost_ns: Some(250),
            sleep_jitter_pct: Some(15),
            fail_on_unmanaged: true,
            unmanaged_policy: Some(crate::schema::UnmanagedPolicy::Fail),
            executor_descriptors: Some("executors.json".to_string()),
            queue_delay_max_ms: Some(120),
            fault_specs: vec![
                crate::fault_spec::parse_inline_fault_rule("http:api.example.com=status:503")
                    .unwrap(),
            ],
            sql_row_shuffle: true,
            detect_fs_case_mismatch: true,
            check_obstruction_freedom: true,
            tz_chaos: true,
            locale_chaos: true,
            fs_chaos: true,
            dns_chaos: true,
            net_record: true,
            net_replay: true,
            propagate_children: true,
            sleep_scale_factor: Some("2x".to_string()),
            sleep_scale_site: Some("Sleeper.java:14".to_string()),
            ..PerturbationConfig::default()
        };

        let tmp = tempdir().unwrap();
        let store = RunStore::new(tmp.path().join("runs"));
        let events = vec![make_event(0, "T0", EventKind::RunStart, "start", "", "")];
        let dir = write_mock_run(&store, "all_perts", RunStatus::Fail, 1, &events, None, Some(true));
        let (mut rec, _) = store.read_run_record("all_perts").unwrap();
        rec.perturbations = p.clone();
        rec.fail_on_external_io = true;
        rec.fault_inject = vec!["io:timeout".to_string()];
        store.write_run_record(&dir, &rec).unwrap();

        let active = enumerate_active_perturbations(&rec);
        let active_names: BTreeSet<&str> = active.iter().map(ActivePerturbation::name).collect();
        for expected in [
            "clockEpochMs",
            "sqlRowShuffle",
            "detectFsCaseMismatch",
            "checkObstructionFreedom",
            "tzChaos",
            "localeChaos",
            "fsChaos",
            "dnsChaos",
            "netRecord",
            "netReplay",
            "propagateChildren",
            "sleepScaleFactor",
            "sleepScaleSite",
        ] {
            assert!(
                active_names.contains(expected),
                "missing active perturbation {expected}: {active_names:?}"
            );
        }

        // Every PerturbationConfig-backed Capability in perturbation_caps::CAPABILITIES must map
        // through enumerate_active_perturbations and round-trip through apply_factor_value.
        for &(cap, _, _, _) in crate::prng::perturbation_caps::CAPABILITIES {
            if cap == crate::prng::perturbation_caps::Capability::PortIsolation {
                continue;
            }
            let cap_name = match cap {
                crate::prng::perturbation_caps::Capability::TzChaos => "tzChaos",
                crate::prng::perturbation_caps::Capability::LocaleChaos => "localeChaos",
                crate::prng::perturbation_caps::Capability::FsChaos => "fsChaos",
                crate::prng::perturbation_caps::Capability::DnsChaos => "dnsChaos",
                crate::prng::perturbation_caps::Capability::SqlRowShuffle => "sqlRowShuffle",
                crate::prng::perturbation_caps::Capability::DetectFsCaseMismatch => {
                    "detectFsCaseMismatch"
                }
                crate::prng::perturbation_caps::Capability::NetRecord => "netRecord",
                crate::prng::perturbation_caps::Capability::NetReplay => "netReplay",
                crate::prng::perturbation_caps::Capability::CancelChaos => "cancelChaos",
                crate::prng::perturbation_caps::Capability::CheckObstructionFreedom => {
                    "checkObstructionFreedom"
                }
                crate::prng::perturbation_caps::Capability::PropagateChildren => {
                    "propagateChildren"
                }
                crate::prng::perturbation_caps::Capability::FaultSpec => "faultSpecs",
                crate::prng::perturbation_caps::Capability::QueueDelayMaxMs => "queueDelayMaxMs",
                crate::prng::perturbation_caps::Capability::ExecutorDescriptors => {
                    "executorDescriptors"
                }
                crate::prng::perturbation_caps::Capability::PortIsolation => unreachable!(),
            };
            assert!(
                active_names.contains(cap_name),
                "capability {cap:?} ({cap_name}) missing from enumerate_active_perturbations"
            );
        }

        // Clean baseline disabling reverts every single active perturbation.
        let base_req = build_request_from_record(&rec, &ProveConfig::default());
        let mut clean_req = base_req.clone();
        for pert in &active {
            pert.set_enabled(&mut clean_req, false);
        }
        assert!(enumerate_active_perturbations_for_request(&clean_req).is_empty());
        assert_eq!(clean_req.perturbations, PerturbationConfig::default());
        assert!(!clean_req.fail_on_external_io);
        assert!(clean_req.fault_inject.is_empty());

        // Serialization via ProofReplayConfig preserves all perturbation fields.
        let rc = ProofReplayConfig::from_request_and_record(&base_req, Some(&rec));
        let json = serde_json::to_string(&rc).unwrap();
        let decoded: ProofReplayConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.perturbations, p);

        // apply_factor_value toggles every active perturbation off and back on cleanly.
        for pert in &active {
            let factor = FactorIntervention {
                kind: "perturbation".to_string(),
                name: pert.name().to_string(),
                pass_value: pert.pass_value(),
                fail_value: pert.fail_value(),
            };
            let mut toggled = clean_req.clone();
            apply_factor_value(&mut toggled, &factor, true).unwrap();
            assert!(
                !enumerate_active_perturbations_for_request(&toggled).is_empty(),
                "apply_factor_value failed to enable {}",
                factor.name
            );
            apply_factor_value(&mut toggled, &factor, false).unwrap();
            assert!(
                enumerate_active_perturbations_for_request(&toggled).is_empty(),
                "apply_factor_value failed to disable {}",
                factor.name
            );
        }

        // End-to-end isolation + verification of sqlRowShuffle, detectFsCaseMismatch, fsChaos, dnsChaos.
        struct FieldToggleAdapter;
        impl WorkerAdapter for FieldToggleAdapter {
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
target_flag = cfg["target"]
triggered = bool(cfg.get(target_flag, False))
events = [
    {"step": 0, "t": 0, "tid": "T0", "kind": "RUN_START", "op": "start", "loc": "", "res": "", "detail": ""},
    {"step": 1, "t": 100, "tid": "T0", "kind": "STEP", "op": "check", "loc": "mod.py:5", "res": "bad" if triggered else "ok", "detail": ""},
]
with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
    for ev in events:
        out.write(json.dumps(ev, separators=(",", ":")) + "\n")
data = bytearray(b"RWND") + (1).to_bytes(2, "little") + (0).to_bytes(2, "little") + int(cfg["seed"]).to_bytes(8, "little") + bytes([0, 0])
with open(os.path.join(run_dir, "schedule.bin"), "wb") as f:
    f.write(data)
with open(os.path.join(run_dir, ".worker_result.json"), "w") as out:
    json.dump({"status": "fail" if triggered else "pass", "exitCode": 1 if triggered else 0, "steps": 1, "virtualTimeNs": 100,
               "failure": {"kind": "assertion", "message": f"{target_flag} triggered", "step": 1} if triggered else None}, out)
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

        for flag in ["sqlRowShuffle", "detectFsCaseMismatch", "fsChaos", "dnsChaos"] {
            let run_id = format!("orig_{flag}");
            let run_dir = write_mock_run(&store, &run_id, RunStatus::Fail, 1, &events, None, Some(true));
            let (mut fail_rec, _) = store.read_run_record(&run_id).unwrap();
            fail_rec.target = flag.to_string();
            fail_rec.perturbations.clock_chaos = true;
            match flag {
                "sqlRowShuffle" => fail_rec.perturbations.sql_row_shuffle = true,
                "detectFsCaseMismatch" => fail_rec.perturbations.detect_fs_case_mismatch = true,
                "fsChaos" => fail_rec.perturbations.fs_chaos = true,
                "dnsChaos" => fail_rec.perturbations.dns_chaos = true,
                _ => unreachable!(),
            }
            fail_rec.failure = Some(FailureInfo {
                kind: "assertion".to_string(),
                message: format!("{flag} triggered"),
                step: Some(1),
                thread: Some("T0".to_string()),
                location: None,
                deadlock: None,
                divergence: None,
            });
            store.write_run_record(&run_dir, &fail_rec).unwrap();

            let proof = prove_perturbation_causation(
                &store,
                &FieldToggleAdapter,
                &run_id,
                &ProveConfig::default(),
            )
            .unwrap();
            assert_eq!(proof.verdict, ProofVerdict::ProvenPerturbationCausal, "{flag}: {}", proof.explanation);
            assert_eq!(proof.factor.as_ref().unwrap().name, flag);
            assert!(proof.sufficiency_proven);

            let verified = verify_proof(Some(&store), Some(&FieldToggleAdapter), &proof, None).unwrap();
            assert_eq!(verified.verdict, ProofVerdict::ProvenPerturbationCausal, "{flag}: {}", verified.explanation);
            assert!(verified.sufficiency_proven);
        }
    }

    #[test]
    fn rt04_verify_factor_proof_checks_sufficiency_for_multi_factor_configs() {
        use std::sync::Mutex;

        // Mode 0: staleReads alone fails (both necessity & sufficiency hold).
        // Mode 1: conjunction (staleReads && clockChaos required): necessity holds, sufficiency FAILS (clean+staleReads passes).
        // Mode 2: clockChaos masks staleReads: full passes, isolated clean+staleReads STILL fails.
        struct MultiFactorVerifyAdapter {
            mode: Mutex<u8>,
        }
        impl WorkerAdapter for MultiFactorVerifyAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                run_dir: &Path,
                config_path: &Path,
            ) -> Result<WorkerCommand> {
                let m = *self.mode.lock().unwrap();
                let script = format!(
                    r#"
import json, os, sys
mode = {m}
with open(sys.argv[1]) as f:
    cfg = json.load(f)
run_dir = cfg["runDir"]
sr = bool(cfg.get("staleReads", False))
cc = bool(cfg.get("clockChaos", False))
if mode == 0:
    fail = sr
elif mode == 1:
    fail = sr and cc
else:
    fail = sr and (not cc)
events = [
    {{"step": 0, "t": 0, "tid": "T0", "kind": "RUN_START", "op": "start", "loc": "", "res": "", "detail": ""}},
    {{"step": 1, "t": 100, "tid": "T0", "kind": "STEP", "op": "read", "loc": "cache.py:9", "res": "bad" if fail else "ok", "detail": ""}},
]
with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
    for ev in events:
        out.write(json.dumps(ev, separators=(",", ":")) + "\n")
data = bytearray(b"RWND") + (1).to_bytes(2, "little") + (0).to_bytes(2, "little") + int(cfg["seed"]).to_bytes(8, "little") + bytes([0, 0])
with open(os.path.join(run_dir, "schedule.bin"), "wb") as f:
    f.write(data)
with open(os.path.join(run_dir, ".worker_result.json"), "w") as out:
    json.dump({{"status": "fail" if fail else "pass", "exitCode": 1 if fail else 0, "steps": 1, "virtualTimeNs": 100,
               "failure": {{"kind": "assertion", "message": "counter mismatch", "step": 1}} if fail else None}}, out)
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

        let tmp = tempdir().unwrap();
        let store = RunStore::new(tmp.path().join("runs"));
        let events = vec![make_event(0, "T0", EventKind::RunStart, "start", "", "")];
        let dir = write_mock_run(&store, "mf_orig", RunStatus::Fail, 1, &events, None, Some(true));
        let (mut rec, _) = store.read_run_record("mf_orig").unwrap();
        rec.perturbations.clock_chaos = true;
        rec.perturbations.stale_reads = true;
        rec.failure = Some(FailureInfo {
            kind: "assertion".to_string(),
            message: "counter mismatch".to_string(),
            step: Some(1),
            thread: Some("T0".to_string()),
            location: None,
            deadlock: None,
            divergence: None,
        });
        store.write_run_record(&dir, &rec).unwrap();

        let adapter = MultiFactorVerifyAdapter {
            mode: Mutex::new(0),
        };
        let proof = prove_perturbation_causation(
            &store,
            &adapter,
            "mf_orig",
            &ProveConfig::default(),
        )
        .unwrap();
        assert_eq!(proof.verdict, ProofVerdict::ProvenPerturbationCausal);
        assert!(proof.sufficiency_proven);

        // Delete twins and original from store so verify_proof must reconstruct from replay_config.
        if let Some(pt) = &proof.pass_twin {
            let _ = store.delete_run(&pt.run_id);
        }
        if let Some(ft) = &proof.fail_twin {
            let _ = store.delete_run(&ft.run_id);
        }
        let _ = store.delete_run("mf_orig");

        // 1) Sufficiency holds: verifies both necessity and sufficiency (4 probes).
        let still_ok = verify_proof(Some(&store), Some(&adapter), &proof, None).unwrap();
        assert_eq!(still_ok.verdict, ProofVerdict::ProvenPerturbationCausal);
        assert!(still_ok.necessity_proven && still_ok.sufficiency_proven);
        assert_eq!(still_ok.probes_executed, 4);
        assert!(still_ok
            .replay_config
            .as_ref()
            .and_then(|rc| rc.sufficiency_pass_twin.as_ref())
            .is_some());
        assert!(still_ok
            .replay_config
            .as_ref()
            .and_then(|rc| rc.sufficiency_fail_twin.as_ref())
            .is_some());

        // 2) Necessity passes while isolated sufficiency fails (clean+staleReads passes).
        *adapter.mode.lock().unwrap() = 1;
        let suff_failed = verify_proof(Some(&store), Some(&adapter), &proof, None).unwrap();
        assert_eq!(suff_failed.verdict, ProofVerdict::Inconclusive);
        assert_eq!(suff_failed.cause_kind, "verification_sufficiency_not_proven");
        assert!(!suff_failed.sufficiency_proven);
        assert_eq!(suff_failed.probes_executed, 4);

        // Re-verifying verification_sufficiency_not_proven while mode=0 recovers ProvenPerturbationCausal.
        *adapter.mode.lock().unwrap() = 0;
        let recovered = verify_proof(Some(&store), Some(&adapter), &suff_failed, None).unwrap();
        assert_eq!(recovered.verdict, ProofVerdict::ProvenPerturbationCausal);
        assert!(recovered.sufficiency_proven);

        // 3) Full configuration passes while clean+staleReads STILL fails -> not fixed!
        *adapter.mode.lock().unwrap() = 2;
        let hidden_bug = verify_proof(Some(&store), Some(&adapter), &proof, None).unwrap();
        assert_eq!(hidden_bug.verdict, ProofVerdict::Inconclusive);
        assert_eq!(hidden_bug.cause_kind, "still_failing");
        assert!(!hidden_bug.sufficiency_proven);
        assert!(hidden_bug.fail_twin.is_some());

        // 4) Un-reconstructible clean contrast (replay_config stripped, runs gone):
        let mut unreconstructible = proof.clone();
        unreconstructible.replay_config = None;
        if let Some(pt) = &unreconstructible.pass_twin {
            let _ = store.delete_run(&pt.run_id);
        }
        if let Some(ft) = &unreconstructible.fail_twin {
            let _ = store.delete_run(&ft.run_id);
        }
        *adapter.mode.lock().unwrap() = 0;
        let unverified =
            verify_proof(Some(&store), Some(&adapter), &unreconstructible, None).unwrap();
        assert_eq!(unverified.verdict, ProofVerdict::Inconclusive);
        assert_eq!(
            unverified.cause_kind,
            "verification_sufficiency_unverifiable"
        );
        assert!(!unverified.sufficiency_proven);
    }

    #[test]
    fn rt05_prove_build_handles_reversed_orders_and_distinct_failure_identities() {
        let s = |xs: &[&str]| xs.iter().map(|v| (*v).to_string()).collect::<Vec<_>>();
        let cfg = ProveBuildConfig {
            project_dir: "/tmp/proj".to_string(),
            tasks: s(&[":gen", ":use"]),
            ..Default::default()
        };

        // 1) "passing_order" fails and "failing_order" passes -> swap and isolate causal pair, never ProvenDeterministic.
        let reversed = prove_build_causation_with_eval(
            &s(&[":use", ":gen"]),
            &s(&[":gen", ":use"]),
            &cfg,
            |order| {
                let g = order.iter().position(|t| t == ":gen").unwrap();
                let u = order.iter().position(|t| t == ":use").unwrap();
                let ok = g < u;
                Ok(TaskOrderEval {
                    passed: ok,
                    output_hashes: BTreeMap::new(),
                    excerpt: if ok {
                        String::new()
                    } else {
                        "missing output from :gen".to_string()
                    },
                })
            },
        )
        .unwrap();
        assert_eq!(reversed.verdict, ProofVerdict::ProvenBuildCausal);
        let ev = reversed.build_evidence.as_ref().unwrap();
        assert_eq!(ev.pass_order, s(&[":gen", ":use"]));
        assert_eq!(ev.fail_order, s(&[":use", ":gen"]));

        // 2) Both distinct orders fail with DIFFERENT failure identities -> Inconclusive, never ProvenDeterministic.
        let diff_fail = prove_build_causation_with_eval(
            &s(&[":gen", ":use"]),
            &s(&[":use", ":gen"]),
            &cfg,
            |order| {
                let excerpt = if order.first().map(String::as_str) == Some(":gen") {
                    "Task :gen FAILED\nerror: bad input\nBUILD FAILED in 1s"
                } else {
                    "Task :use FAILED\nerror: missing output\nBUILD FAILED in 1s"
                };
                Ok(TaskOrderEval {
                    passed: false,
                    output_hashes: BTreeMap::new(),
                    excerpt: excerpt.to_string(),
                })
            },
        )
        .unwrap();
        assert_eq!(diff_fail.verdict, ProofVerdict::Inconclusive);
        assert_eq!(diff_fail.cause_kind, "different_failures");

        // 3) Both distinct orders fail with matching normalized failure (differing only in duration) -> ProvenDeterministic.
        let same_fail = prove_build_causation_with_eval(
            &s(&[":gen", ":use"]),
            &s(&[":use", ":gen"]),
            &cfg,
            |order| {
                let secs = if order.first().map(String::as_str) == Some(":gen") {
                    "1s"
                } else {
                    "9s"
                };
                Ok(TaskOrderEval {
                    passed: false,
                    output_hashes: BTreeMap::new(),
                    excerpt: format!("Execution failed for task ':use'.\nBUILD FAILED in {secs}"),
                })
            },
        )
        .unwrap();
        assert_eq!(same_fail.verdict, ProofVerdict::ProvenDeterministic);

        // 4) Identical passing and failing orders failing -> Inconclusive ("no_conflict").
        let identical = prove_build_causation_with_eval(
            &s(&[":gen", ":use"]),
            &s(&[":gen", ":use"]),
            &cfg,
            |_| {
                Ok(TaskOrderEval {
                    passed: false,
                    output_hashes: BTreeMap::new(),
                    excerpt: "compile error".to_string(),
                })
            },
        )
        .unwrap();
        assert_eq!(identical.verdict, ProofVerdict::Inconclusive);
        assert_eq!(identical.cause_kind, "no_conflict");
    }

    #[cfg(unix)]
    #[test]
    fn rt06_build_causal_persists_and_restores_configuration_cache_mode() {
        use std::os::unix::fs::PermissionsExt;

        // Legacy BuildCausalEvidence without configurationCacheEnabled deserializes as None
        // and preserves gradle_args during verify_proof.
        let legacy_json = r#"{
            "schemaVersion": "rewind-proof/v1",
            "verdict": "PROVEN_BUILD_CAUSAL",
            "causeKind": "single_adjacent_task_swap",
            "commonPrefixSteps": 0,
            "minimalDiffSize": 1,
            "pivot": null,
            "flippedOrder": null,
            "minimalEventsDiff": [],
            "passTwin": null,
            "failTwin": null,
            "necessityProven": true,
            "sufficiencyProven": true,
            "verification": {"passReplayedIdentical": true, "failReplayedIdentical": true, "prefixIdentical": true},
            "explanation": "legacy",
            "buildEvidence": {
                "projectDir": "/tmp/legacy",
                "tasks": [":gen", ":use"],
                "gradleArgs": ["--configuration-cache"],
                "passOrder": [":gen", ":use"],
                "failOrder": [":use", ":gen"],
                "swappedPair": [":gen", ":use"],
                "kotlinFix": "",
                "groovyFix": "",
                "inputsFix": "",
                "passOutputHashes": {},
                "failOutputHashes": {},
                "failureExcerpt": null
            },
            "probesExecuted": 4
        }"#;
        let legacy: CausalProof = serde_json::from_str(legacy_json).unwrap();
        let legacy_ev = legacy.build_evidence.as_ref().unwrap();
        assert_eq!(legacy_ev.configuration_cache_enabled, None);
        assert_eq!(
            restore_build_evidence_config(legacy_ev),
            (vec!["--configuration-cache".to_string()], None)
        );

        // Helper for building a mock CC-aware Gradle project.
        let setup_proj = |cc_incompatible: bool| {
            let dir = tempdir().unwrap();
            let proj = dir.path();
            fs::write(proj.join("settings.gradle.kts"), "rootProject.name = \"cc-demo\"\n").unwrap();
            fs::write(proj.join("build.gradle.kts"), "// root\n").unwrap();
            let script = format!(
                r#"#!/usr/bin/env bash
set -euo pipefail
echo "$*" >> args.log
has_cc=0
has_no_cc=0
for arg in "$@"; do
  case "$arg" in
    --configuration-cache) has_cc=1 ;;
    --no-configuration-cache) has_no_cc=1 ;;
  esac
done
if [ "{cc_incompatible}" = "true" ] && [ "$has_cc" -eq 1 ] && [ "$has_no_cc" -eq 0 ]; then
  echo "Configuration cache problems found in this build." >&2
  exit 1
fi
order=""
for arg in "$@"; do
  case "$arg" in
    -Prewind.taskOrder=*) order="${{arg#-Prewind.taskOrder=}}" ;;
  esac
done
if [ -z "$order" ] && [ -f .rewind/active-task-order.bin ]; then
  # Extract task names in active-task-order.bin order cleanly via python3 (RWTO0001 format).
  order=$(python3 -c '
import struct
with open(".rewind/active-task-order.bin", "rb") as f:
    data = f.read()
assert data[:8] == b"RWTO0001"
n = struct.unpack("<I", data[24:28])[0]
pos = 28
out = []
for _ in range(n):
    l = struct.unpack("<I", data[pos:pos+4])[0]
    pos += 4
    out.append(data[pos:pos+l].decode())
    pos += l
print(",".join(out))
')
fi
mkdir -p build/reports/rewind
printf '%s\n' "$order" | tr ',' '\n' > build/reports/rewind/task-order.txt
if [ "$order" = ":use,:gen" ]; then
  echo "missing generated artifact" >&2
  exit 1
fi
exit 0
"#
            );
            let gradlew = proj.join("gradlew");
            fs::write(&gradlew, script).unwrap();
            let mut perms = fs::metadata(&gradlew).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&gradlew, perms).unwrap();
            dir
        };

        // Case A: CC works cleanly -> persisted Some(true) and restored with --configuration-cache.
        let dir_cc = setup_proj(false);
        let cfg_cc = ProveBuildConfig {
            project_dir: dir_cc.path().to_string_lossy().into_owned(),
            tasks: vec![":gen".to_string(), ":use".to_string()],
            passing_order: Some(vec![":gen".to_string(), ":use".to_string()]),
            failing_order: Some(vec![":use".to_string(), ":gen".to_string()]),
            gradle_args: vec!["--configuration-cache".to_string()],
            ..Default::default()
        };
        let proof_cc = prove_build_causation(&cfg_cc).unwrap();
        assert_eq!(proof_cc.verdict, ProofVerdict::ProvenBuildCausal);
        assert_eq!(
            proof_cc.build_evidence.as_ref().unwrap().configuration_cache_enabled,
            Some(true)
        );
        let log_path_cc = dir_cc.path().join("args.log");
        fs::write(&log_path_cc, "").unwrap();
        let verified_cc = verify_proof(None, None, &proof_cc, None).unwrap();
        assert_eq!(verified_cc.verdict, ProofVerdict::ProvenBuildCausal);
        let verify_log_cc = fs::read_to_string(&log_path_cc).unwrap();
        assert_eq!(verify_log_cc.lines().count(), 2);
        for line in verify_log_cc.lines() {
            assert!(line.contains("--configuration-cache"), "expected --configuration-cache: {line}");
            assert!(!line.contains("--no-configuration-cache"), "unexpected --no-configuration-cache: {line}");
        }

        // Case B: CC fails incompatibility and falls back -> persisted Some(false) and verify disables CC.
        let dir_nocc = setup_proj(true);
        let cfg_nocc = ProveBuildConfig {
            project_dir: dir_nocc.path().to_string_lossy().into_owned(),
            tasks: vec![":gen".to_string(), ":use".to_string()],
            passing_order: Some(vec![":gen".to_string(), ":use".to_string()]),
            failing_order: Some(vec![":use".to_string(), ":gen".to_string()]),
            gradle_args: vec!["--configuration-cache".to_string()],
            ..Default::default()
        };
        let proof_nocc = prove_build_causation(&cfg_nocc).unwrap();
        assert_eq!(proof_nocc.verdict, ProofVerdict::ProvenBuildCausal);
        assert_eq!(
            proof_nocc.build_evidence.as_ref().unwrap().configuration_cache_enabled,
            Some(false)
        );
        let log_path_nocc = dir_nocc.path().join("args.log");
        fs::write(&log_path_nocc, "").unwrap();
        let verified_nocc = verify_proof(None, None, &proof_nocc, None).unwrap();
        assert_eq!(verified_nocc.verdict, ProofVerdict::ProvenBuildCausal);
        let verify_log_nocc = fs::read_to_string(&log_path_nocc).unwrap();
        assert_eq!(verify_log_nocc.lines().count(), 2);
        for line in verify_log_nocc.lines() {
            assert!(line.contains("--no-configuration-cache"), "expected --no-configuration-cache: {line}");
            assert!(!line.split_whitespace().any(|t| t == "--configuration-cache"), "unexpected --configuration-cache: {line}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn rt07_verify_build_rejects_partial_pass_and_empty_fail_task_order_logs() {
        use std::os::unix::fs::PermissionsExt;

        let setup = |script: &str| {
            let dir = tempdir().unwrap();
            let proj = dir.path();
            fs::write(proj.join("settings.gradle.kts"), "rootProject.name = \"rt07\"\n").unwrap();
            fs::write(proj.join("build.gradle.kts"), "// root\n").unwrap();
            let gradlew = proj.join("gradlew");
            fs::write(&gradlew, script).unwrap();
            let mut perms = fs::metadata(&gradlew).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&gradlew, perms).unwrap();
            dir
        };

        // Passing build emits only ':gen' when [':gen', ':use'] were requested -> OrderNotEnforced.
        let dir_partial = setup(
            r#"#!/usr/bin/env bash
mkdir -p build/reports/rewind
printf '# rewind\n:gen\n' > build/reports/rewind/task-order.txt
exit 0
"#,
        );
        let partial_proof = make_build_causal_proof_with_outputs(
            &dir_partial.path().to_string_lossy(),
            "build/out.txt",
        );
        let err_partial = verify_proof(None, None, &partial_proof, None).unwrap_err();
        assert!(
            err_partial
                .downcast_ref::<crate::bisect_tasks::OrderNotEnforced>()
                .is_some(),
            "expected OrderNotEnforced for partial passing log: {err_partial}"
        );

        // Failing build emits header-only empty task-order.txt -> OrderNotEnforced.
        let dir_empty_fail = setup(
            r#"#!/usr/bin/env bash
mkdir -p build/reports/rewind
if [[ "$*" == *":gen,:use"* ]] || python3 -c '
import struct, sys
try:
    d = open(".rewind/active-task-order.bin","rb").read()
    assert d[:8] == b"RWTO0001"
    n = struct.unpack("<I", d[24:28])[0]
    p = 28; out = []
    for _ in range(n):
        l = struct.unpack("<I", d[p:p+4])[0]; p += 4
        out.append(d[p:p+l].decode()); p += l
    sys.exit(0 if out == [":gen", ":use"] else 1)
except Exception:
    sys.exit(1)
'; then
  printf '# rewind\n:gen\n:use\n' > build/reports/rewind/task-order.txt
  mkdir -p build && printf 'ok' > build/out.txt
  exit 0
else
  printf '# rewind header-only log\n' > build/reports/rewind/task-order.txt
  exit 1
fi
"#,
        );
        let empty_fail_proof = make_build_causal_proof_with_outputs(
            &dir_empty_fail.path().to_string_lossy(),
            "build/out.txt",
        );
        let err_empty_fail = verify_proof(None, None, &empty_fail_proof, None).unwrap_err();
        assert!(
            err_empty_fail
                .downcast_ref::<crate::bisect_tasks::OrderNotEnforced>()
                .is_some(),
            "expected OrderNotEnforced for empty failing log: {err_empty_fail}"
        );

        // Failing build emitting non-empty valid prefix [":use"] passes verification as ProvenBuildCausal.
        let dir_valid_prefix = setup(
            r#"#!/usr/bin/env bash
mkdir -p build/reports/rewind build
if python3 -c '
import struct, sys
d = open(".rewind/active-task-order.bin","rb").read()
assert d[:8] == b"RWTO0001"
n = struct.unpack("<I", d[24:28])[0]
p = 28; out = []
for _ in range(n):
    l = struct.unpack("<I", d[p:p+4])[0]; p += 4
    out.append(d[p:p+l].decode()); p += l
sys.exit(0 if out == [":gen", ":use"] else 1)
'; then
  printf '# rewind\n:gen\n:use\n' > build/reports/rewind/task-order.txt
  printf 'ok' > build/out.txt
  exit 0
else
  printf '# rewind failed on first task\n:use\n' > build/reports/rewind/task-order.txt
  echo "Task :use failed" >&2
  exit 1
fi
"#,
        );
        let mut valid_prefix_proof = make_build_causal_proof_with_outputs(
            &dir_valid_prefix.path().to_string_lossy(),
            "build/out.txt",
        );
        valid_prefix_proof
            .build_evidence
            .as_mut()
            .unwrap()
            .failure_excerpt = Some("Task :use failed".to_string());
        let verified = verify_proof(None, None, &valid_prefix_proof, None).unwrap();
        assert_eq!(verified.verdict, ProofVerdict::ProvenBuildCausal);
    }

    #[test]
    fn rt10_build_request_and_replay_metadata_preserve_calibration_and_conflict_sites() {
        let tmp = tempdir().unwrap();
        let store = RunStore::new(tmp.path().join("runs"));
        let events = vec![
            make_event(0, "T0", EventKind::RunStart, "start", "", ""),
            make_event(1, "T0", EventKind::ThreadCreate, "spawn", "app.py:2", "T1"),
            make_event(2, "T0", EventKind::MemRead, "read", "app.py:10", "x"),
            make_event(3, "T1", EventKind::MemWrite, "write", "app.py:20", "x"),
        ];
        let sched = Schedule::new(
            7,
            vec![
                ScheduleStep { thread_id: 0, kind: DecisionKind::Run, clock_advance_ns: None },
                ScheduleStep { thread_id: 0, kind: DecisionKind::Run, clock_advance_ns: None },
                ScheduleStep { thread_id: 1, kind: DecisionKind::Run, clock_advance_ns: None },
            ],
        );
        let dir = write_mock_run(&store, "rt10_orig", RunStatus::Fail, 3, &events, Some(&sched), Some(true));
        let (mut rec, _) = store.read_run_record("rt10_orig").unwrap();
        rec.perturbations.calibration = crate::schema::RunCalibration::from_parts(
            Some(99),
            &["cal_site.py:1".to_string()],
            Some(10),
            Some(90),
        );
        store.write_run_record(&dir, &rec).unwrap();

        // 1) Without .worker_config.json or template_req: preserves RunCalibration values.
        let req_cal = build_request_from_record_with_dir(&rec, &ProveConfig::default(), Some(&dir));
        assert_eq!(req_cal.pct_horizon, Some(99));
        assert_eq!(req_cal.first_concurrent_step, Some(10));
        assert_eq!(req_cal.last_concurrent_step, Some(90));
        assert!(req_cal.conflict_sites.is_empty());

        // 2) With .worker_config.json: preserves conflict_sites & overrides/fills calibration.
        let wc = crate::schema::WorkerConfig {
            run_id: "rt10_orig".to_string(),
            run_dir: dir.to_string_lossy().into_owned(),
            mode: "run".to_string(),
            strategy: StrategyKind::Pct,
            seed: 7,
            depth: 3,
            max_steps: 1000,
            timeout_virtual_ns: 30_000_000_000,
            fork_from_step: None,
            parent_schedule_path: None,
            parent_events_path: None,
            target: rec.target.clone(),
            target_kind: "pytest".to_string(),
            preempt_on: "shared-op".to_string(),
            debug: false,
            unmanaged_block_ms: 2000,
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            granularity: "full".to_string(),
            virtual_cpus: DEFAULT_VIRTUAL_CPUS,
            timezone: DEFAULT_TIMEZONE.to_string(),
            locale: DEFAULT_LOCALE.to_string(),
            clock_chaos: false,
            clock_epoch: None,
            clock_epoch_preset: None,
            listdir_shuffle: false,
            hermetic_fs: false,
            fail_on_unhermetic_fs: false,
            scrub_env: false,
            gc_chaos: false,
            test_order_seed: None,
            check_state_leak: false,
            detect_subprocess: false,
            detect_lock_cycles: false,
            detect_races: false,
            check_resource_leaks: false,
            cancel_chaos: false,
            seed_entropy: false,
            spurious_wakeups: false,
            stale_reads: false,
            timeout_chaos: false,
            interrupt_chaos: false,
            collection_shuffle: false,
            check_static_mutation: false,
            detect_port_leaks: false,
            detect_check_then_act: false,
            detect_fragile_asserts: false,
            shuffle_classpath: false,
            step_cost_ns: None,
            sleep_jitter_pct: None,
            fail_on_unmanaged: false,
            unmanaged_policy: None,
            executor_descriptors: None,
            queue_delay_max_ms: None,
            fault_specs: Vec::new(),
            sql_row_shuffle: false,
            detect_fs_case_mismatch: false,
            check_obstruction_freedom: false,
            tz_chaos: false,
            locale_chaos: false,
            fs_chaos: false,
            dns_chaos: false,
            net_record: false,
            net_replay: false,
            propagate_children: false,
            port_isolation: false,
            port_range_start: None,
            port_range_end: None,
            pass_fast: false,
            first_concurrent_step: Some(2),
            last_concurrent_step: Some(42),
            pct_horizon: Some(55),
            conflict_sites: vec!["app.py:10".to_string(), "app.py:20".to_string()],
            forced_step: None,
            forced_tid: None,
            record_branch_points: false,
            turbo_prefix_until_step: None,
            protocol_version: None,
        };
        fs::write(
            dir.join(".worker_config.json"),
            serde_json::to_string_pretty(&wc).unwrap(),
        )
        .unwrap();

        let req_wc = build_request_from_record_with_dir(&rec, &ProveConfig::default(), Some(&dir));
        assert_eq!(req_wc.pct_horizon, Some(55));
        assert_eq!(req_wc.first_concurrent_step, Some(2));
        assert_eq!(req_wc.last_concurrent_step, Some(42));
        assert_eq!(
            req_wc.conflict_sites,
            vec!["app.py:10".to_string(), "app.py:20".to_string()]
        );

        // 3) template_req overrides worker config / calibration cleanly.
        let mut tmpl = req_wc.clone();
        tmpl.pct_horizon = Some(77);
        tmpl.first_concurrent_step = Some(1);
        tmpl.last_concurrent_step = Some(88);
        tmpl.conflict_sites = vec!["tmpl.py:5".to_string()];
        let cfg = ProveConfig {
            template_req: Some(tmpl.clone()),
            ..Default::default()
        };
        let req_tmpl = build_request_from_record_with_dir(&rec, &cfg, Some(&dir));
        assert_eq!(req_tmpl.pct_horizon, Some(77));
        assert_eq!(req_tmpl.first_concurrent_step, Some(1));
        assert_eq!(req_tmpl.last_concurrent_step, Some(88));
        assert_eq!(req_tmpl.conflict_sites, vec!["tmpl.py:5".to_string()]);

        // 4) ProofReplayConfig persists all 4 fields and fallback_request_for_proof /
        // synthesize_run_record / verify_proof restore them even after store runs are deleted.
        let mut proof = build_inconclusive_proof(
            "single_schedule_switch",
            "switch".to_string(),
            Some("rt10_orig".to_string()),
            Some(rec.target.clone()),
            Some(rec.seed),
            1,
        )
        .with_replay_metadata(&req_tmpl, Some(&rec));
        proof.verdict = ProofVerdict::ProvenCausal;
        proof.pivot = Some(ProofPivot {
            step: 2,
            pass_tid: "T1".to_string(),
            pass_loc: "app.py:20".to_string(),
            pass_op: "write".to_string(),
            fail_tid: "T0".to_string(),
            fail_loc: "app.py:10".to_string(),
            fail_op: "read".to_string(),
        });
        let rc = proof.replay_config.as_ref().unwrap();
        assert_eq!(rc.pct_horizon, Some(77));
        assert_eq!(rc.first_concurrent_step, Some(1));
        assert_eq!(rc.last_concurrent_step, Some(88));
        assert_eq!(rc.conflict_sites, vec!["tmpl.py:5".to_string()]);

        let synth = proof.synthesize_run_record().unwrap();
        assert_eq!(synth.perturbations.calibration.pct_horizon, Some(77));
        assert_eq!(synth.perturbations.calibration.first_concurrent_step, Some(1));
        assert_eq!(synth.perturbations.calibration.last_concurrent_step, Some(88));

        let _ = store.delete_run("rt10_orig");
        let restored = fallback_request_for_proof(Some(&store), &proof).unwrap();
        assert_eq!(restored.pct_horizon, Some(77));
        assert_eq!(restored.first_concurrent_step, Some(1));
        assert_eq!(restored.last_concurrent_step, Some(88));
        assert_eq!(restored.conflict_sites, vec!["tmpl.py:5".to_string()]);

        // Capture what verify_proof actually passes to the worker config!
        struct CaptureAdapter {
            seen: std::sync::Mutex<Vec<(Option<u64>, Vec<String>, Option<u64>, Option<u64>)>>,
        }
        impl WorkerAdapter for CaptureAdapter {
            fn build_command(
                &self,
                req: &RunRequest,
                run_dir: &Path,
                config_path: &Path,
            ) -> Result<WorkerCommand> {
                self.seen.lock().unwrap().push((
                    req.pct_horizon,
                    req.conflict_sites.clone(),
                    req.first_concurrent_step,
                    req.last_concurrent_step,
                ));
                let script = r#"
import json, os, sys
with open(sys.argv[1]) as f:
    cfg = json.load(f)
run_dir = cfg["runDir"]
events = [
    {"step": 0, "t": 0, "tid": "T0", "kind": "RUN_START", "op": "start", "loc": "", "res": "", "detail": ""},
    {"step": 1, "t": 100, "tid": "T0", "kind": "STEP", "op": "done", "loc": "ok.py:1", "res": "", "detail": ""},
]
with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
    for ev in events:
        out.write(json.dumps(ev, separators=(",", ":")) + "\n")
data = bytearray(b"RWND") + (1).to_bytes(2, "little") + (0).to_bytes(2, "little") + int(cfg["seed"]).to_bytes(8, "little") + bytes([0, 0])
with open(os.path.join(run_dir, "schedule.bin"), "wb") as f:
    f.write(data)
with open(os.path.join(run_dir, ".worker_result.json"), "w") as out:
    json.dump({"status": "pass", "exitCode": 0, "steps": 1, "virtualTimeNs": 100, "failure": None}, out)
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
        let adapter = CaptureAdapter {
            seen: Default::default(),
        };
        let _ = verify_proof(Some(&store), Some(&adapter), &proof, None).unwrap();
        let seen = adapter.seen.lock().unwrap();
        assert!(!seen.is_empty());
        for entry in seen.iter() {
            assert_eq!(
                entry,
                &(
                    Some(77),
                    vec!["tmpl.py:5".to_string()],
                    Some(1),
                    Some(88)
                )
            );
        }
    }

    #[test]
    fn rt04_verify_env_factor_proof_checks_multi_factor_sufficiency() {
        use std::sync::Mutex;

        // Mode 0: TZ=America/Los_Angeles triggers bug regardless of LANG (both necessity and sufficiency pass).
        // Mode 1: bug only triggers when TZ=America/Los_Angeles AND LANG=de-DE (necessity holds, sufficiency fails).
        struct MultiEnvAdapter {
            mode: Mutex<u8>,
        }
        impl WorkerAdapter for MultiEnvAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                run_dir: &Path,
                config_path: &Path,
            ) -> Result<WorkerCommand> {
                let m = *self.mode.lock().unwrap();
                let script = format!(
                    r#"
import json, os, sys
mode = {m}
with open(sys.argv[1]) as f:
    cfg = json.load(f)
run_dir = cfg["runDir"]
tz = os.environ.get("TZ", cfg.get("timezone", "UTC"))
lang = os.environ.get("LANG", cfg.get("locale", "C.UTF-8"))
if mode == 0:
    fail = (tz == "America/Los_Angeles")
else:
    fail = (tz == "America/Los_Angeles" and lang == "de-DE")
events = [
    {{"step": 0, "t": 0, "tid": "T0", "kind": "RUN_START", "op": "start", "loc": "", "res": "", "detail": ""}},
    {{"step": 1, "t": 100, "tid": "T0", "kind": "STEP", "op": "tz", "loc": "tz.py:3", "res": "bad" if fail else "ok", "detail": ""}},
]
with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
    for ev in events:
        out.write(json.dumps(ev, separators=(",", ":")) + "\n")
data = bytearray(b"RWND") + (1).to_bytes(2, "little") + (0).to_bytes(2, "little") + int(cfg["seed"]).to_bytes(8, "little") + bytes([0, 0])
with open(os.path.join(run_dir, "schedule.bin"), "wb") as f:
    f.write(data)
with open(os.path.join(run_dir, ".worker_result.json"), "w") as out:
    json.dump({{"status": "fail" if fail else "pass", "exitCode": 1 if fail else 0, "steps": 1, "virtualTimeNs": 100,
               "failure": {{"kind": "assertion", "message": "tz failure", "step": 1}} if fail else None}}, out)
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

        let tmp = tempdir().unwrap();
        let store = RunStore::new(tmp.path().join("runs"));
        let events = vec![make_event(0, "T0", EventKind::RunStart, "start", "", "")];
        let dir = write_mock_run(&store, "env_mf", RunStatus::Fail, 1, &events, None, Some(true));
        let (mut rec, _) = store.read_run_record("env_mf").unwrap();
        rec.timezone = "America/Los_Angeles".to_string();
        rec.locale = "de-DE".to_string();
        rec.failure = Some(FailureInfo {
            kind: "assertion".to_string(),
            message: "tz failure".to_string(),
            step: Some(1),
            thread: Some("T0".to_string()),
            location: None,
            deadlock: None,
            divergence: None,
        });
        store.write_run_record(&dir, &rec).unwrap();

        let adapter = MultiEnvAdapter {
            mode: Mutex::new(0),
        };
        let proof = prove_env_causation(&store, &adapter, "env_mf", &ProveConfig::default()).unwrap();
        assert_eq!(proof.verdict, ProofVerdict::ProvenInputCausal);
        assert_eq!(proof.factor.as_ref().unwrap().name, "timezone");
        assert!(proof.sufficiency_proven);

        // Delete twins & original run so verify_proof reconstructs from replayConfig.
        if let Some(pt) = &proof.pass_twin {
            let _ = store.delete_run(&pt.run_id);
        }
        if let Some(ft) = &proof.fail_twin {
            let _ = store.delete_run(&ft.run_id);
        }
        let _ = store.delete_run("env_mf");

        let ok = verify_proof(Some(&store), Some(&adapter), &proof, None).unwrap();
        assert_eq!(ok.verdict, ProofVerdict::ProvenInputCausal);
        assert!(ok.sufficiency_proven);
        assert_eq!(ok.probes_executed, 4);

        *adapter.mode.lock().unwrap() = 1;
        let broken_suff = verify_proof(Some(&store), Some(&adapter), &proof, None).unwrap();
        assert_eq!(broken_suff.verdict, ProofVerdict::Inconclusive);
        assert_eq!(broken_suff.cause_kind, "verification_sufficiency_not_proven");
        assert!(!broken_suff.sufficiency_proven);
    }

    #[test]
    fn f01_verify_schedule_proof_requires_both_pivot_sites_covered() {
        let tmp = tempdir().unwrap();
        let store = RunStore::new(tmp.path().join("runs"));

        // Two matches at ONLY the first pivot site (`race.py:12` read) must not cover the second
        // pivot site (`race.py:21` write).
        let pivot = ProofPivot {
            step: 3,
            pass_tid: "T1".to_string(),
            pass_loc: "race.py:21".to_string(),
            pass_op: "write".to_string(),
            fail_tid: "T0".to_string(),
            fail_loc: "race.py:12".to_string(),
            fail_op: "read".to_string(),
        };
        let flipped = FlippedOrder {
            first_event: "T0 read shared_x".to_string(),
            second_event: "T1 write shared_x".to_string(),
            shared_resource: "shared_x".to_string(),
        };
        let only_first_site_events = vec![
            make_event(0, "T0", EventKind::RunStart, "start", "", ""),
            make_event(2, "T0", EventKind::MemRead, "read", "race.py:12", "shared_x"),
            make_event(3, "T1", EventKind::MemRead, "read", "race.py:12", "shared_x"),
        ];
        let cov_partial = pivot_anchor_events(&only_first_site_events, &pivot, Some(&flipped));
        assert_eq!(cov_partial.anchors.len(), 1);
        assert_eq!(
            cov_partial.uncovered_sites,
            vec![("race.py:21".to_string(), "write".to_string())]
        );

        // Same op ("write") on both distinct sites, with only site 1 repeated twice -> still uncovered!
        let same_op_pivot = ProofPivot {
            step: 3,
            pass_tid: "T1".to_string(),
            pass_loc: "race.py:21".to_string(),
            pass_op: "write".to_string(),
            fail_tid: "T0".to_string(),
            fail_loc: "race.py:12".to_string(),
            fail_op: "write".to_string(),
        };
        let only_first_write = vec![
            make_event(0, "T0", EventKind::RunStart, "start", "", ""),
            make_event(2, "T0", EventKind::MemWrite, "write", "race.py:12", "shared_x"),
            make_event(3, "T1", EventKind::MemWrite, "write", "race.py:12", "shared_x"),
        ];
        let cov_same_op = pivot_anchor_events(&only_first_write, &same_op_pivot, Some(&flipped));
        assert_eq!(cov_same_op.anchors.len(), 1);
        assert_eq!(
            cov_same_op.uncovered_sites,
            vec![("race.py:21".to_string(), "write".to_string())]
        );

        // End-to-end verify_schedule_proof: fresh runs pass and hit `race.py:12` twice with a
        // complete branch_points manifest, but never execute `race.py:21` -> INCONCLUSIVE, never FIXED.
        struct FirstSiteOnlyAdapter;
        impl WorkerAdapter for FirstSiteOnlyAdapter {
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
events = [
    {"step": 0, "t": 0, "tid": "T0", "kind": "RUN_START", "op": "start", "loc": "", "res": "", "detail": ""},
    {"step": 1, "t": 100, "tid": "T0", "kind": "THREAD_CREATE", "op": "thread.start", "loc": "race.py:5", "res": "T1", "detail": ""},
    {"step": 2, "t": 200, "tid": "T0", "kind": "MEM_READ", "op": "read", "loc": "race.py:12", "res": "shared_x", "detail": ""},
    {"step": 3, "t": 300, "tid": "T1", "kind": "MEM_READ", "op": "read", "loc": "race.py:12", "res": "shared_x", "detail": ""},
]
with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
    for ev in events:
        out.write(json.dumps(ev, separators=(",", ":")) + "\n")
data = bytearray(b"RWND") + (1).to_bytes(2, "little") + (0).to_bytes(2, "little") + int(cfg["seed"]).to_bytes(8, "little") + bytes([0, 0, 0, 0, 1, 0])
with open(os.path.join(run_dir, "schedule.bin"), "wb") as f:
    f.write(data)
with open(os.path.join(run_dir, "branch_points.json"), "w") as out:
    json.dump({"schemaVersion": "rewind-branch-points/v1", "runId": cfg.get("runId"), "totalBranchPoints": 0, "truncated": False, "branchPoints": []}, out)
with open(os.path.join(run_dir, ".worker_result.json"), "w") as out:
    json.dump({"status": "pass", "exitCode": 0, "steps": 3, "virtualTimeNs": 300}, out)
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

        let events = vec![make_event(0, "T0", EventKind::RunStart, "start", "", "")];
        write_mock_run(&store, "f01_orig", RunStatus::Fail, 3, &events, None, Some(true));
        let (rec, _) = store.read_run_record("f01_orig").unwrap();
        let req = build_request_from_record(&rec, &ProveConfig::default());
        store.delete_run("f01_orig").unwrap();

        let mut proof = build_inconclusive_proof(
            "single_schedule_switch",
            "pivot".to_string(),
            Some("f01_orig".to_string()),
            Some(rec.target.clone()),
            Some(7),
            4,
        )
        .with_replay_metadata(&req, Some(&rec));
        proof.verdict = ProofVerdict::ProvenCausal;
        proof.pivot = Some(pivot);
        proof.flipped_order = Some(flipped);
        proof.fail_twin = Some(TwinRunSummary {
            run_id: "f01_fail".to_string(),
            event_hash: "sha256:gone".to_string(),
            status: RunStatus::Fail,
            steps: 4,
            failure: Some(FailureInfo {
                kind: "assertion".to_string(),
                message: "lost update".to_string(),
                step: Some(4),
                thread: Some("T0".to_string()),
                location: None,
                deadlock: None,
                divergence: None,
            }),
        });

        let out = verify_proof(Some(&store), Some(&FirstSiteOnlyAdapter), &proof, None).unwrap();
        assert_eq!(out.verdict, ProofVerdict::Inconclusive);
        assert_eq!(out.cause_kind, "not_reproduced");
        assert!(
            out.explanation.contains("race.py:21"),
            "expected uncovered second pivot site in explanation: {}",
            out.explanation
        );
    }

    #[test]
    fn f02_build_deterministic_persists_and_verifies_both_witness_orders() {
        let s = |xs: &[&str]| xs.iter().map(|v| (*v).to_string()).collect::<Vec<_>>();
        let ord_a = s(&[":gen", ":use"]);
        let ord_b = s(&[":use", ":gen"]);
        let cfg = ProveBuildConfig {
            project_dir: "/tmp/proj".to_string(),
            tasks: ord_a.clone(),
            ..Default::default()
        };

        let proof = prove_build_causation_with_eval(&ord_a, &ord_b, &cfg, |_| {
            Ok(TaskOrderEval {
                passed: false,
                output_hashes: BTreeMap::new(),
                excerpt: "Execution failed for task ':use'".to_string(),
            })
        })
        .unwrap();
        assert_eq!(proof.verdict, ProofVerdict::ProvenDeterministic);
        let ev = proof.build_evidence.as_ref().unwrap();
        assert_eq!(ev.fail_order, ord_b);
        assert_eq!(ev.second_fail_order, ord_a);

        let json = serde_json::to_string(&proof).unwrap();
        let reloaded: CausalProof = serde_json::from_str(&json).unwrap();
        assert_eq!(
            reloaded.build_evidence.as_ref().unwrap().second_fail_order,
            ord_a
        );

        // Only fail_order passes while second_fail_order still fails -> NOT FIXED (INCONCLUSIVE).
        let mut partial_fix = |order: &[String]| -> Result<TaskOrderEval> {
            let pass = order == ord_b.as_slice();
            Ok(TaskOrderEval {
                passed: pass,
                output_hashes: BTreeMap::new(),
                excerpt: if pass {
                    String::new()
                } else {
                    "Execution failed for task ':use'".to_string()
                },
            })
        };
        let partial = verify_proof(None, None, &reloaded, Some(&mut partial_fix)).unwrap();
        assert_eq!(partial.verdict, ProofVerdict::Inconclusive);
        assert_eq!(partial.cause_kind, "verification_unexpected_failure");
        assert_eq!(partial.probes_executed, 2);

        // Both orders pass -> FIXED.
        let mut both_pass = |_order: &[String]| -> Result<TaskOrderEval> {
            Ok(TaskOrderEval {
                passed: true,
                output_hashes: BTreeMap::new(),
                excerpt: String::new(),
            })
        };
        let fixed = verify_proof(None, None, &reloaded, Some(&mut both_pass)).unwrap();
        assert_eq!(fixed.verdict, ProofVerdict::Fixed);
        assert_eq!(fixed.cause_kind, "fixed");
        assert_eq!(fixed.probes_executed, 2);
    }

    #[test]
    fn f03_adjacent_swap_checks_failure_identity_and_auto_all_failed_checks_distinct_orders() {
        let s = |xs: &[&str]| xs.iter().map(|v| (*v).to_string()).collect::<Vec<_>>();
        let cfg = ProveBuildConfig {
            project_dir: "/tmp/proj".to_string(),
            tasks: s(&[":gen", ":use"]),
            ..Default::default()
        };

        // Adjacent swap whose failing-order confirmations fail with DIFFERENT error messages must
        // NOT certify ProvenBuildCausal.
        let calls = std::cell::Cell::new(0usize);
        let diff_replay = prove_build_causation_with_eval_and_verify(
            &s(&[":gen", ":use"]),
            &s(&[":use", ":gen"]),
            &cfg,
            |order| {
                let ok = order == [":gen", ":use"];
                Ok(TaskOrderEval {
                    passed: ok,
                    output_hashes: BTreeMap::new(),
                    excerpt: if ok {
                        String::new()
                    } else {
                        "missing output from :gen".to_string()
                    },
                })
            },
            |order| {
                let n = calls.get();
                calls.set(n + 1);
                if order == [":gen", ":use"] {
                    return Ok(TaskOrderEval {
                        passed: true,
                        output_hashes: BTreeMap::new(),
                        excerpt: String::new(),
                    });
                }
                Ok(TaskOrderEval {
                    passed: false,
                    output_hashes: BTreeMap::new(),
                    excerpt: if n % 2 == 0 {
                        "Task :use FAILED: missing output".to_string()
                    } else {
                        "Connection timed out".to_string()
                    },
                })
            },
        )
        .unwrap();
        assert_eq!(diff_replay.verdict, ProofVerdict::Inconclusive);
        assert_eq!(diff_replay.cause_kind, "different_failures");

        // Automatic all-failed discovery via mock gradlew with two distinct orders failing with
        // DIFFERENT errors must NOT certify ProvenDeterministic.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let dir = tempdir().unwrap();
            let proj = dir.path();
            fs::write(proj.join("settings.gradle.kts"), "rootProject.name = \"auto\"\n").unwrap();
            let gradlew = proj.join("gradlew");
            let script = r#"#!/usr/bin/env bash
set -euo pipefail
order=""
for arg in "$@"; do
  case "$arg" in
    -Prewind.taskOrder=*) order="${arg#-Prewind.taskOrder=}" ;;
  esac
done
if [ -z "$order" ]; then
  order=":a,:b"
fi
mkdir -p build/reports/rewind
printf '%s\n' "$order" | tr ',' '\n' > build/reports/rewind/task-order.txt
if [[ "$order" == :a,* ]]; then
  echo "Task :a FAILED: error alpha" >&2
else
  echo "Task :b FAILED: error beta" >&2
fi
exit 1
"#;
            fs::write(&gradlew, script).unwrap();
            let mut perms = fs::metadata(&gradlew).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&gradlew, perms).unwrap();

            let auto_cfg = ProveBuildConfig {
                project_dir: proj.to_string_lossy().into_owned(),
                tasks: s(&[":a", ":b"]),
                gradle_args: vec!["--no-configuration-cache".to_string()],
                check_seeds: 2,
                ..Default::default()
            };
            let res = prove_build_causation(&auto_cfg).unwrap();
            assert_eq!(res.verdict, ProofVerdict::Inconclusive);
            assert_eq!(res.cause_kind, "different_failures");
        }
    }

    #[cfg(unix)]
    #[test]
    fn f04_cc_fallback_on_one_twin_reevaluates_both_twins_under_fallback_mode() {
        use std::os::unix::fs::PermissionsExt;

        // 1. End-to-end gradlew where failing order triggers CC fallback -> confirmation twins share CC=off.
        let dir = tempdir().unwrap();
        let proj = dir.path();
        fs::write(proj.join("settings.gradle.kts"), "rootProject.name = \"f04\"\n").unwrap();
        fs::write(proj.join("build.gradle.kts"), "// root\n").unwrap();
        let log_path = proj.join("runs.log");
        let script = format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
has_cc=0
has_no_cc=0
for arg in "$@"; do
  case "$arg" in
    --configuration-cache) has_cc=1 ;;
    --no-configuration-cache) has_no_cc=1 ;;
  esac
done
order=""
if [ -f .rewind/active-task-order.bin ]; then
  order=$(python3 -c '
import struct
with open(".rewind/active-task-order.bin", "rb") as f:
    data = f.read()
n = struct.unpack("<I", data[24:28])[0]
pos = 28
out = []
for _ in range(n):
    l = struct.unpack("<I", data[pos:pos+4])[0]
    pos += 4
    out.append(data[pos:pos+l].decode())
    pos += l
print(",".join(out))
')
fi
echo "order=$order cc=$has_cc nocc=$has_no_cc" >> "{log}"
mkdir -p build/reports/rewind
printf '%s\n' "$order" | tr ',' '\n' > build/reports/rewind/task-order.txt
if [ "$order" = ":use,:gen" ] && [ "$has_cc" -eq 1 ] && [ "$has_no_cc" -eq 0 ]; then
  echo "Configuration cache problems found in this build." >&2
  exit 1
fi
if [ "$order" = ":use,:gen" ]; then
  echo "missing generated output" >&2
  exit 1
fi
exit 0
"#,
            log = log_path.display()
        );
        let gradlew = proj.join("gradlew");
        fs::write(&gradlew, script).unwrap();
        let mut perms = fs::metadata(&gradlew).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&gradlew, perms).unwrap();

        let cfg = ProveBuildConfig {
            project_dir: proj.to_string_lossy().into_owned(),
            tasks: vec![":gen".to_string(), ":use".to_string()],
            passing_order: Some(vec![":gen".to_string(), ":use".to_string()]),
            failing_order: Some(vec![":use".to_string(), ":gen".to_string()]),
            gradle_args: vec!["--configuration-cache".to_string()],
            ..Default::default()
        };
        let proof = prove_build_causation(&cfg).unwrap();
        assert_eq!(proof.verdict, ProofVerdict::ProvenBuildCausal);
        assert_eq!(
            proof.build_evidence.as_ref().unwrap().configuration_cache_enabled,
            Some(false)
        );
        let logged = fs::read_to_string(&log_path).unwrap();
        let lines: Vec<&str> = logged.lines().collect();
        assert!(lines.len() >= 4, "expected >= 4 runs: {logged}");
        for line in &lines[lines.len() - 4..] {
            assert!(
                line.contains("cc=0 nocc=1"),
                "confirmation twin must run under fallback CC-off mode: {line}\nfull log:\n{logged}"
            );
        }

        // 2. Confirmation campaign where CC fallback happens midway through confirmation (`f1`)
        // must re-evaluate BOTH passing and failing twins under the fallback mode (never mixing
        // CC-on pass with CC-off fail).
        let cc_mode = std::cell::Cell::new(Some(true));
        let confirm_log: std::cell::RefCell<Vec<(Vec<String>, Option<bool>)>> = Default::default();
        let confirm_calls = std::cell::Cell::new(0usize);
        let s = |xs: &[&str]| xs.iter().map(|v| (*v).to_string()).collect::<Vec<_>>();
        let reeval_proof = prove_build_causation_with_eval_verify_and_cc(
            &s(&[":gen", ":use"]),
            &s(&[":use", ":gen"]),
            &ProveBuildConfig {
                project_dir: "/tmp/proj".to_string(),
                tasks: s(&[":gen", ":use"]),
                gradle_args: vec!["--configuration-cache".to_string()],
                ..Default::default()
            },
            |order| {
                let ok = order == [":gen", ":use"];
                Ok(TaskOrderEval {
                    passed: ok,
                    output_hashes: BTreeMap::new(),
                    excerpt: if ok {
                        String::new()
                    } else {
                        "missing output".to_string()
                    },
                })
            },
            |order| {
                let idx = confirm_calls.get();
                confirm_calls.set(idx + 1);
                if idx == 2 {
                    // Simulate f1 triggering CC fallback during confirmation.
                    cc_mode.set(Some(false));
                }
                let mode = cc_mode.get();
                confirm_log.borrow_mut().push((order.to_vec(), mode));
                // Under CC-off, the bug disappears so both orders pass!
                let ok = mode == Some(false) || order == [":gen", ":use"];
                Ok(TaskOrderEval {
                    passed: ok,
                    output_hashes: BTreeMap::new(),
                    excerpt: if ok {
                        String::new()
                    } else {
                        "missing output".to_string()
                    },
                })
            },
            &|| cc_mode.get(),
        )
        .unwrap();
        assert_eq!(reeval_proof.verdict, ProofVerdict::Inconclusive);
        assert_eq!(reeval_proof.cause_kind, "non_deterministic_build");
        let calls = confirm_log.into_inner();
        assert_eq!(calls.len(), 8, "expected 4 initial + 4 re-evaluated calls: {calls:?}");
        for (_, mode) in &calls[4..] {
            assert_eq!(*mode, Some(false));
        }
    }

    #[cfg(unix)]
    #[test]
    fn f05_verify_proof_preserves_input_proof_inside_cleaned_build_dir() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let proj = dir.path();
        fs::write(proj.join("settings.gradle.kts"), "rootProject.name = \"f05\"\n").unwrap();
        fs::write(proj.join("build.gradle.kts"), "// root\n").unwrap();
        let gradlew = proj.join("gradlew");
        let script = r#"#!/usr/bin/env bash
set -euo pipefail
order=$(python3 -c '
import struct
with open(".rewind/active-task-order.bin", "rb") as f:
    d = f.read()
n = struct.unpack("<I", d[24:28])[0]
p = 28
out = []
for _ in range(n):
    l = struct.unpack("<I", d[p:p+4])[0]; p += 4
    out.append(d[p:p+l].decode()); p += l
print("\n".join(out))
')
mkdir -p build/reports/rewind
printf '# rewind\n%s\n' "$order" > build/reports/rewind/task-order.txt
printf 'deterministic-ok\n' > build/out.txt
exit 0
"#;
        fs::write(&gradlew, script).unwrap();
        let mut perms = fs::metadata(&gradlew).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&gradlew, perms).unwrap();

        let proof = make_build_causal_proof_with_outputs(
            &proj.to_string_lossy(),
            "build/out.txt",
        );
        let proof_path = proj.join("build/reports/rewind/proof.json");
        proof.write_proof_file(&proof_path).unwrap();

        let verified = verify_proof(None, None, &proof, None).unwrap();
        assert_eq!(verified.verdict, ProofVerdict::Fixed);
        assert!(
            proof_path.is_file(),
            "verify_proof must preserve and restore build/reports/rewind/proof.json"
        );
        let restored = CausalProof::read_proof_file(&proof_path).unwrap();
        assert_eq!(restored, proof);
    }

    #[test]
    fn r01_verify_build_proof_validates_real_gradle_project_before_cleaning_build_dir() {
        let non_gradle = tempdir().unwrap();
        let non_gradle_keep = non_gradle.path().join("build/keep.txt");
        fs::create_dir_all(non_gradle_keep.parent().unwrap()).unwrap();
        fs::write(&non_gradle_keep, "must-survive").unwrap();
        fs::write(non_gradle.path().join("gradlew"), "#!/bin/sh\nexit 0\n").unwrap();

        let causal_non_gradle = make_build_causal_proof_with_outputs(
            &non_gradle.path().to_string_lossy(),
            "build/keep.txt",
        );
        let err = verify_proof(None, None, &causal_non_gradle, None).unwrap_err();
        assert!(
            err.to_string().contains("not a real Gradle project"),
            "expected non-Gradle rejection: {err:#}"
        );
        assert_eq!(fs::read_to_string(&non_gradle_keep).unwrap(), "must-survive");

        let mut det_non_gradle = build_inconclusive_proof(
            "deterministic_build_failure",
            "Failed deterministically.".to_string(),
            None,
            Some(":gen :use".to_string()),
            None,
            2,
        );
        det_non_gradle.verdict = ProofVerdict::ProvenDeterministic;
        det_non_gradle.necessity_proven = true;
        det_non_gradle.sufficiency_proven = true;
        det_non_gradle.build_evidence = Some(BuildCausalEvidence {
            project_dir: non_gradle.path().to_string_lossy().into_owned(),
            tasks: vec![":gen".to_string(), ":use".to_string()],
            fail_order: vec![":gen".to_string(), ":use".to_string()],
            second_fail_order: vec![":use".to_string(), ":gen".to_string()],
            failure_excerpt: Some("Task :use failed".to_string()),
            ..Default::default()
        });
        let det_err = verify_proof(None, None, &det_non_gradle, None).unwrap_err();
        assert!(
            det_err.to_string().contains("not a real Gradle project"),
            "expected non-Gradle rejection for deterministic proof: {det_err:#}"
        );
        assert_eq!(fs::read_to_string(&non_gradle_keep).unwrap(), "must-survive");

        // Even with settings.gradle.kts present, missing gradlew must fail BEFORE cleaning build/.
        let no_wrapper = tempdir().unwrap();
        fs::write(no_wrapper.path().join("settings.gradle.kts"), "rootProject.name = \"r01\"\n").unwrap();
        let no_wrapper_keep = no_wrapper.path().join("build/keep.txt");
        fs::create_dir_all(no_wrapper_keep.parent().unwrap()).unwrap();
        fs::write(&no_wrapper_keep, "must-survive-no-wrapper").unwrap();
        let no_wrapper_proof = make_build_causal_proof_with_outputs(
            &no_wrapper.path().to_string_lossy(),
            "build/keep.txt",
        );
        assert!(verify_proof(None, None, &no_wrapper_proof, None).is_err());
        assert_eq!(
            fs::read_to_string(&no_wrapper_keep).unwrap(),
            "must-survive-no-wrapper"
        );
    }

    #[test]
    fn r02_pivot_anchor_events_and_verify_schedule_tracks_empty_pivot_locations_independently() {
        let flipped = FlippedOrder {
            first_event: "T0 read shared_x".to_string(),
            second_event: "T1 write shared_x".to_string(),
            shared_resource: "shared_x".to_string(),
        };

        // 1. One empty pivot location (`pass_loc = ""`) + missing matching event -> uncovered site.
        let one_empty_pivot = ProofPivot {
            step: 3,
            pass_tid: "T1".to_string(),
            pass_loc: String::new(),
            pass_op: "write".to_string(),
            fail_tid: "T0".to_string(),
            fail_loc: "race.py:12".to_string(),
            fail_op: "read".to_string(),
        };
        let only_read = vec![
            make_event(0, "T0", EventKind::RunStart, "start", "", ""),
            make_event(2, "T0", EventKind::MemRead, "read", "race.py:12", "shared_x"),
            make_event(3, "T1", EventKind::MemRead, "read", "race.py:12", "shared_x"),
        ];
        let cov_one_empty = pivot_anchor_events(&only_read, &one_empty_pivot, Some(&flipped));
        assert_eq!(cov_one_empty.anchors.len(), 1);
        assert_eq!(
            cov_one_empty.uncovered_sites,
            vec![(String::new(), "write".to_string())]
        );

        // 2. Both pivot locations empty: 1 event must NEVER satisfy both empty-location sides.
        let both_empty_pivot = ProofPivot {
            step: 3,
            pass_tid: "T1".to_string(),
            pass_loc: String::new(),
            pass_op: "write".to_string(),
            fail_tid: "T0".to_string(),
            fail_loc: String::new(),
            fail_op: "write".to_string(),
        };
        let one_write = vec![
            make_event(0, "T0", EventKind::RunStart, "start", "", ""),
            make_event(2, "T0", EventKind::MemWrite, "write", "", "shared_x"),
        ];
        let cov_single = pivot_anchor_events(&one_write, &both_empty_pivot, Some(&flipped));
        assert_eq!(cov_single.anchors.len(), 1);
        assert_eq!(cov_single.uncovered_sites.len(), 1);

        let two_writes = vec![
            make_event(0, "T0", EventKind::RunStart, "start", "", ""),
            make_event(2, "T0", EventKind::MemWrite, "write", "", "shared_x"),
            make_event(3, "T1", EventKind::MemWrite, "write", "", "shared_x"),
        ];
        let cov_two = pivot_anchor_events(&two_writes, &both_empty_pivot, Some(&flipped));
        assert_eq!(cov_two.anchors.len(), 2);
        assert!(cov_two.uncovered_sites.is_empty());

        // 3. End-to-end verify_schedule_proof with one empty pivot location that is never observed
        // must return INCONCLUSIVE (`not_reproduced`), NEVER FIXED.
        struct ReadOnlyAdapter;
        impl WorkerAdapter for ReadOnlyAdapter {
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
events = [
    {"step": 0, "t": 0, "tid": "T0", "kind": "RUN_START", "op": "start", "loc": "", "res": "", "detail": ""},
    {"step": 1, "t": 100, "tid": "T0", "kind": "THREAD_CREATE", "op": "thread.start", "loc": "race.py:5", "res": "T1", "detail": ""},
    {"step": 2, "t": 200, "tid": "T0", "kind": "MEM_READ", "op": "read", "loc": "race.py:12", "res": "shared_x", "detail": ""},
]
with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
    for ev in events:
        out.write(json.dumps(ev, separators=(",", ":")) + "\n")
data = bytearray(b"RWND") + (1).to_bytes(2, "little") + (0).to_bytes(2, "little") + int(cfg["seed"]).to_bytes(8, "little") + bytes([0, 0, 0, 0, 1, 0])
with open(os.path.join(run_dir, "schedule.bin"), "wb") as f:
    f.write(data)
with open(os.path.join(run_dir, "branch_points.json"), "w") as out:
    json.dump({"schemaVersion": "rewind-branch-points/v1", "runId": cfg.get("runId"), "totalBranchPoints": 0, "truncated": False, "branchPoints": []}, out)
with open(os.path.join(run_dir, ".worker_result.json"), "w") as out:
    json.dump({"status": "pass", "exitCode": 0, "steps": 2, "virtualTimeNs": 200}, out)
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

        let tmp = tempdir().unwrap();
        let store = RunStore::new(tmp.path().join("runs"));
        let events = vec![make_event(0, "T0", EventKind::RunStart, "start", "", "")];
        write_mock_run(&store, "r02_orig", RunStatus::Fail, 3, &events, None, Some(true));
        let (rec, _) = store.read_run_record("r02_orig").unwrap();
        let req = build_request_from_record(&rec, &ProveConfig::default());
        store.delete_run("r02_orig").unwrap();

        let mut proof = build_inconclusive_proof(
            "single_schedule_switch",
            "pivot".to_string(),
            Some("r02_orig".to_string()),
            Some(rec.target.clone()),
            Some(7),
            4,
        )
        .with_replay_metadata(&req, Some(&rec));
        proof.verdict = ProofVerdict::ProvenCausal;
        proof.pivot = Some(one_empty_pivot);
        proof.flipped_order = Some(flipped);
        proof.fail_twin = Some(TwinRunSummary {
            run_id: "r02_fail".to_string(),
            event_hash: "sha256:gone".to_string(),
            status: RunStatus::Fail,
            steps: 4,
            failure: Some(FailureInfo {
                kind: "assertion".to_string(),
                message: "lost update".to_string(),
                step: Some(4),
                thread: Some("T0".to_string()),
                location: None,
                deadlock: None,
                divergence: None,
            }),
        });

        let out = verify_proof(Some(&store), Some(&ReadOnlyAdapter), &proof, None).unwrap();
        assert_eq!(out.verdict, ProofVerdict::Inconclusive);
        assert_eq!(out.cause_kind, "not_reproduced");
        assert!(out.explanation.contains("<empty>"), "{}", out.explanation);
    }

    #[cfg(unix)]
    #[test]
    fn r03_verify_build_proof_rejects_required_cc_fallback_and_keeps_consistent_cc_mode() {
        use std::os::unix::fs::PermissionsExt;

        let setup_cc_project = |script_body: &str| {
            let dir = tempdir().unwrap();
            let proj = dir.path();
            fs::write(proj.join("settings.gradle.kts"), "rootProject.name = \"r03\"\n").unwrap();
            fs::write(proj.join("build.gradle.kts"), "// root\n").unwrap();
            let gradlew = proj.join("gradlew");
            fs::write(&gradlew, script_body).unwrap();
            let mut perms = fs::metadata(&gradlew).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&gradlew, perms).unwrap();
            dir
        };

        // 1. When proof recorded configuration_cache_enabled=Some(true), unexpected CC fallback
        // during verify_proof MUST abort as Inconclusive (never mix CC-on pass + CC-off fail/pass).
        let dir_req = setup_cc_project(
            r#"#!/usr/bin/env bash
set -euo pipefail
has_cc=0; has_no_cc=0
for arg in "$@"; do
  case "$arg" in
    --configuration-cache) has_cc=1 ;;
    --no-configuration-cache) has_no_cc=1 ;;
  esac
done
order=$(python3 -c '
import struct
d = open(".rewind/active-task-order.bin","rb").read()
n = struct.unpack("<I", d[24:28])[0]
p = 28; out = []
for _ in range(n):
    l = struct.unpack("<I", d[p:p+4])[0]; p += 4
    out.append(d[p:p+l].decode()); p += l
print(",".join(out))
')
mkdir -p build/reports/rewind build
printf '%s\n' "$order" | tr ',' '\n' > build/reports/rewind/task-order.txt
printf 'ok' > build/out.txt
if [ "$order" = ":use,:gen" ] && [ "$has_cc" -eq 1 ] && [ "$has_no_cc" -eq 0 ]; then
  echo "Configuration cache problems found in this build." >&2
  exit 1
fi
exit 0
"#,
        );
        let mut req_proof = make_build_causal_proof_with_outputs(
            &dir_req.path().to_string_lossy(),
            "build/out.txt",
        );
        req_proof.build_evidence.as_mut().unwrap().configuration_cache_enabled = Some(true);
        let req_res = verify_proof(None, None, &req_proof, None).unwrap();
        assert_eq!(req_res.verdict, ProofVerdict::Inconclusive);
        assert_eq!(req_res.cause_kind, "verification_unexpected_failure");
        assert!(req_res.explanation.contains("Configuration Cache"), "{}", req_res.explanation);

        // 2. When configuration_cache_enabled=None and fail_order falls back to CC-off while
        // pass_order ran CC-on, eval_pair_consistent_cc restarts BOTH witnesses under CC-off.
        let dir_restart = setup_cc_project(
            r#"#!/usr/bin/env bash
set -euo pipefail
has_cc=0; has_no_cc=0
for arg in "$@"; do
  case "$arg" in
    --configuration-cache) has_cc=1 ;;
    --no-configuration-cache) has_no_cc=1 ;;
  esac
done
order=$(python3 -c '
import struct
d = open(".rewind/active-task-order.bin","rb").read()
n = struct.unpack("<I", d[24:28])[0]
p = 28; out = []
for _ in range(n):
    l = struct.unpack("<I", d[p:p+4])[0]; p += 4
    out.append(d[p:p+l].decode()); p += l
print(",".join(out))
')
echo "order=$order cc=$has_cc nocc=$has_no_cc" >> runs.log
mkdir -p build/reports/rewind build
printf '%s\n' "$order" | tr ',' '\n' > build/reports/rewind/task-order.txt
printf 'ok' > build/out.txt
if [ "$order" = ":use,:gen" ] && [ "$has_cc" -eq 1 ] && [ "$has_no_cc" -eq 0 ]; then
  echo "Configuration cache problems found in this build." >&2
  exit 1
fi
if [ "$order" = ":use,:gen" ]; then
  echo "Task :use failed: missing output" >&2
  exit 1
fi
exit 0
"#,
        );
        let mut restart_proof = make_build_causal_proof_with_outputs(
            &dir_restart.path().to_string_lossy(),
            "build/out.txt",
        );
        let ev = restart_proof.build_evidence.as_mut().unwrap();
        ev.configuration_cache_enabled = None;
        ev.failure_excerpt = Some("Task :use failed: missing output".to_string());
        let restarted = verify_proof(None, None, &restart_proof, None).unwrap();
        assert_eq!(restarted.verdict, ProofVerdict::ProvenBuildCausal);
        assert_eq!(restarted.probes_executed, 4);
        let log = fs::read_to_string(dir_restart.path().join("runs.log")).unwrap();
        let log_lines: Vec<&str> = log.lines().collect();
        // Run 1: :gen,:use cc=1; Run 2: :use,:gen cc=1 (triggers fallback) + :use,:gen nocc=1;
        // Run 3 & 4 (restarted pair): both :gen,:use and :use,:gen execute with nocc=1.
        assert_eq!(log_lines.len(), 5, "unexpected runs.log:\n{log}");
        assert!(log_lines[3].contains("order=:gen,:use") && log_lines[3].contains("nocc=1"), "{log}");
        assert!(log_lines[4].contains("order=:use,:gen") && log_lines[4].contains("nocc=1"), "{log}");
    }

    #[test]
    fn r04_prove_build_causation_preserves_original_failure_identity_through_confirmation() {
        let s = |xs: &[&str]| xs.iter().map(|v| (*v).to_string()).collect::<Vec<_>>();
        let cfg = ProveBuildConfig {
            project_dir: "/tmp/proj".to_string(),
            tasks: s(&[":gen", ":use"]),
            ..Default::default()
        };

        // 1. Critical adjacent swap where both confirmation fail runs produce the SAME unrelated
        // error (`OutOfMemoryError`) instead of original `"missing generated output"` -> Inconclusive.
        let unrelated_swap = prove_build_causation_with_eval_and_verify(
            &s(&[":gen", ":use"]),
            &s(&[":use", ":gen"]),
            &cfg,
            |order| {
                let ok = order == [":gen", ":use"];
                Ok(TaskOrderEval {
                    passed: ok,
                    output_hashes: BTreeMap::new(),
                    excerpt: if ok {
                        String::new()
                    } else {
                        "missing generated output".to_string()
                    },
                })
            },
            |order| {
                let ok = order == [":gen", ":use"];
                Ok(TaskOrderEval {
                    passed: ok,
                    output_hashes: BTreeMap::new(),
                    excerpt: if ok {
                        String::new()
                    } else {
                        "java.lang.OutOfMemoryError: Java heap space".to_string()
                    },
                })
            },
        )
        .unwrap();
        assert_eq!(unrelated_swap.verdict, ProofVerdict::Inconclusive);
        assert_eq!(unrelated_swap.cause_kind, "different_failures");

        // 2. both_orders_failed where recheck fails identically with an unrelated failure -> Inconclusive.
        let unrelated_det = prove_build_causation_with_eval_and_verify(
            &s(&[":gen", ":use"]),
            &s(&[":use", ":gen"]),
            &cfg,
            |_| {
                Ok(TaskOrderEval {
                    passed: false,
                    output_hashes: BTreeMap::new(),
                    excerpt: "missing generated output".to_string(),
                })
            },
            |_| {
                Ok(TaskOrderEval {
                    passed: false,
                    output_hashes: BTreeMap::new(),
                    excerpt: "Connection reset by peer".to_string(),
                })
            },
        )
        .unwrap();
        assert_eq!(unrelated_det.verdict, ProofVerdict::Inconclusive);
        assert_eq!(unrelated_det.cause_kind, "different_failures");
    }

    #[test]
    fn r05_verify_build_proof_rejects_unrelated_failure_excerpt_and_crash_replacing_hash_divergence() {
        // 1. BuildCausal proof with stored failure_excerpt rejected when verify_proof fails with unrelated error.
        let mut causal_excerpt_proof =
            make_build_causal_proof_with_outputs("/tmp/proj", "build/out.txt");
        causal_excerpt_proof
            .build_evidence
            .as_mut()
            .unwrap()
            .failure_excerpt = Some("Task :use failed: missing input".to_string());
        let mut unrelated_eval = |order: &[String]| -> Result<TaskOrderEval> {
            let mut hashes = BTreeMap::new();
            hashes.insert("build/out.txt".to_string(), "sha256:aaa".to_string());
            let pass = order == [":gen", ":use"];
            Ok(TaskOrderEval {
                passed: pass,
                output_hashes: hashes,
                excerpt: if pass {
                    String::new()
                } else {
                    "java.lang.OutOfMemoryError: Java heap space".to_string()
                },
            })
        };
        let res_unrelated =
            verify_proof(None, None, &causal_excerpt_proof, Some(&mut unrelated_eval)).unwrap();
        assert_eq!(res_unrelated.verdict, ProofVerdict::Inconclusive);
        assert_eq!(res_unrelated.cause_kind, "verification_unexpected_failure");

        // 2. BuildCausal stored as hash divergence (failure_excerpt=None, different output hashes)
        // must NOT accept a crashing fail_order (passed=false) as reproducing ProvenBuildCausal.
        let causal_hash_proof =
            make_build_causal_proof_with_outputs("/tmp/proj", "build/libs/app.jar");
        let mut crash_on_fail_order = |order: &[String]| -> Result<TaskOrderEval> {
            let pass = order == [":gen", ":use"];
            let mut hashes = BTreeMap::new();
            hashes.insert("build/libs/app.jar".to_string(), "sha256:clean001".to_string());
            Ok(TaskOrderEval {
                passed: pass,
                output_hashes: hashes,
                excerpt: if pass {
                    String::new()
                } else {
                    "NullPointerException in unrelated plugin".to_string()
                },
            })
        };
        let res_crash =
            verify_proof(None, None, &causal_hash_proof, Some(&mut crash_on_fail_order)).unwrap();
        assert_eq!(res_crash.verdict, ProofVerdict::Inconclusive);
        assert_eq!(res_crash.cause_kind, "verification_unexpected_failure");

        // 3. BuildDeterministic (both 2-order and legacy 1-order) rejects unrelated failure excerpt.
        let mut det_two = build_inconclusive_proof(
            "deterministic_build_failure",
            "Failed deterministically.".to_string(),
            None,
            Some(":gen :use".to_string()),
            None,
            2,
        );
        det_two.verdict = ProofVerdict::ProvenDeterministic;
        det_two.necessity_proven = true;
        det_two.sufficiency_proven = true;
        det_two.build_evidence = Some(BuildCausalEvidence {
            project_dir: "/tmp/proj".to_string(),
            tasks: vec![":gen".to_string(), ":use".to_string()],
            fail_order: vec![":use".to_string(), ":gen".to_string()],
            second_fail_order: vec![":gen".to_string(), ":use".to_string()],
            failure_excerpt: Some("Task :use failed: missing generated file".to_string()),
            ..Default::default()
        });
        let mut socket_timeout_eval = |_order: &[String]| -> Result<TaskOrderEval> {
            Ok(TaskOrderEval {
                passed: false,
                output_hashes: BTreeMap::new(),
                excerpt: "SocketTimeoutException downloading dependency".to_string(),
            })
        };
        let res_det2 =
            verify_proof(None, None, &det_two, Some(&mut socket_timeout_eval)).unwrap();
        assert_eq!(res_det2.verdict, ProofVerdict::Inconclusive);
        assert_eq!(res_det2.cause_kind, "verification_unexpected_failure");

        let mut det_legacy = det_two.clone();
        det_legacy
            .build_evidence
            .as_mut()
            .unwrap()
            .second_fail_order
            .clear();
        let res_det1 =
            verify_proof(None, None, &det_legacy, Some(&mut socket_timeout_eval)).unwrap();
        assert_eq!(res_det1.verdict, ProofVerdict::Inconclusive);
        assert_eq!(res_det1.cause_kind, "verification_unexpected_failure");
    }

    #[test]
    fn carbon_i01_replay_config_persists_policy_and_rejects_unreconstructible() {
        let tmp = tempdir().unwrap();
        let store = RunStore::new(tmp.path().join("runs"));
        let events = vec![
            make_event(0, "T0", EventKind::RunStart, "start", "", ""),
            make_event(1, "T0", EventKind::Step, "work", "app.py:4", ""),
        ];
        let fail_dir = write_mock_run(&store, "pol_orig", RunStatus::Fail, 1, &events, None, Some(true));
        let (mut rec, _) = store.read_run_record("pol_orig").unwrap();
        rec.runtime = RuntimeKind::Python;
        rec.set_target_kind(Some("script".to_string()));
        rec.set_preempt_on(Some("line".to_string()));
        rec.command = vec![
            "unshare".into(),
            "-rn".into(),
            "sh".into(),
            "-c".into(),
            "exec \"$@\"".into(),
            "_".into(),
            "/opt/venv/bin/python".into(),
            "-m".into(),
            "rewindpy.worker".into(),
        ];
        store.write_run_record(&fail_dir, &rec).unwrap();

        let mut tmpl = build_request_from_record(&rec, &ProveConfig::default());
        tmpl.port_isolation = true;
        tmpl.port_range_base = Some(22_000);
        tmpl.port_range_size = Some(16);
        tmpl.netns = true;
        tmpl.wall_timeout_ms = 45_000;
        tmpl.unmanaged_block_ms = 3500;
        tmpl.no_warm_pool = true;

        let rc = ProofReplayConfig::from_request_and_record(&tmpl, Some(&rec));
        assert_eq!(rc.target_kind, "script");
        assert_eq!(rc.preempt_on, "line");
        assert!(rc.port_isolation);
        assert_eq!(rc.port_range_base, Some(22_000));
        assert_eq!(rc.port_range_size, Some(16));
        assert!(rc.netns);
        assert_eq!(rc.wall_timeout_ms, Some(45_000));
        assert_eq!(rc.unmanaged_block_ms, Some(3500));
        assert!(rc.no_warm_pool);

        let mut proof = build_inconclusive_proof(
            "single_schedule_switch",
            "pivot".into(),
            Some("pol_orig".into()),
            Some(rec.target.clone()),
            Some(7),
            1,
        )
        .with_replay_metadata(&tmpl, Some(&rec));
        proof.verdict = ProofVerdict::ProvenCausal;
        proof.pivot = Some(ProofPivot {
            step: 2,
            pass_tid: "T1".into(),
            pass_loc: "app.py:2".into(),
            pass_op: "write".into(),
            fail_tid: "T0".into(),
            fail_loc: "app.py:4".into(),
            fail_op: "read".into(),
        });
        let _ = store.delete_run("pol_orig");

        let restored = fallback_request_for_proof(Some(&store), &proof).unwrap();
        assert_eq!(restored.target_kind, "script");
        assert_eq!(restored.preempt_on, "line");
        assert!(restored.port_isolation);
        assert_eq!(restored.port_range_base, Some(22_000));
        assert_eq!(restored.port_range_size, Some(16));
        assert!(restored.netns);
        assert_eq!(restored.wall_timeout_ms, 45_000);
        assert_eq!(restored.unmanaged_block_ms, 3500);
        assert!(restored.no_warm_pool);

        // Stripping replay_config with no store records must yield Inconclusive, never default Python.
        struct UnusedAdapter;
        impl WorkerAdapter for UnusedAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                config_path: &Path,
            ) -> Result<WorkerCommand> {
                panic!("adapter must not run when execution policy cannot be reconstructed");
            }
        }
        let mut bare = proof.clone();
        bare.replay_config = None;
        let inc = verify_proof(Some(&store), Some(&UnusedAdapter), &bare, None).unwrap();
        assert_eq!(inc.verdict, ProofVerdict::Inconclusive);
        assert_eq!(inc.cause_kind, "verification_policy_unreconstructible");
        assert_eq!(inc.probes_executed, 0);
    }

    #[test]
    fn carbon_i02_i03_schedule_verify_checks_completeness_unconditionally_and_prefix_digest() {
        // I-RUST-02: fresh run reaches pivot and matches a BranchPoint, but branch_points.json has
        // truncated=true -> must return Inconclusive ("not_reproduced"), never FIXED.
        // I-RUST-03: child fork reports right observed_tid at step D, but its schedule prefix
        // before step D differs from the fresh parent's -> must return Inconclusive, never FIXED.
        struct SwitchVerifyMock {
            mode: &'static str, // "truncated" | "diverged_prefix"
        }
        impl WorkerAdapter for SwitchVerifyMock {
            fn build_command(
                &self,
                _req: &RunRequest,
                run_dir: &Path,
                config_path: &Path,
            ) -> Result<WorkerCommand> {
                let mode = self.mode;
                let script = format!(
                    r#"
import json, os, sys
mode = "{mode}"
with open(sys.argv[1]) as f:
    cfg = json.load(f)
run_dir = cfg["runDir"]
forced_step = cfg.get("forcedStep")
forced_tid = cfg.get("forcedTid")
chosen = forced_tid if (forced_step == 3 and forced_tid is not None) else 0
other = 1 - chosen
events = [
    {{"step": 0, "t": 0, "tid": "T0", "kind": "RUN_START", "op": "start", "loc": "", "res": "", "detail": ""}},
    {{"step": 1, "t": 100, "tid": "T0", "kind": "THREAD_CREATE", "op": "thread.start", "loc": "r.py:5", "res": "T1", "detail": ""}},
    {{"step": 2, "t": 200, "tid": "T0", "kind": "STEP", "op": "prep", "loc": "r.py:8", "res": "", "detail": ""}},
    {{"step": 3, "t": 300, "tid": "T%d" % chosen, "kind": "MEM_WRITE" if chosen == 1 else "MEM_READ",
      "op": "write" if chosen == 1 else "read", "loc": "r.py:21" if chosen == 1 else "r.py:12", "res": "x", "detail": ""}},
    {{"step": 4, "t": 400, "tid": "T%d" % other, "kind": "MEM_READ" if chosen == 1 else "MEM_WRITE",
      "op": "read" if chosen == 1 else "write", "loc": "r.py:12" if chosen == 1 else "r.py:21", "res": "x", "detail": ""}},
]
with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
    for e in events:
        out.write(json.dumps(e, separators=(",", ":")) + "\n")
# In diverged_prefix mode, child fork alters step 2 thread_id (1 instead of 0) before step 3!
prefix = [0, 1] if (mode == "diverged_prefix" and forced_step == 3) else [0, 0]
tids = prefix + [chosen, other]
sched = bytearray(b"RWND") + (1).to_bytes(2, "little") + (0).to_bytes(2, "little") + int(cfg["seed"]).to_bytes(8, "little")
for t in tids:
    sched += bytes([t, 0])
with open(os.path.join(run_dir, "schedule.bin"), "wb") as f:
    f.write(sched)
with open(os.path.join(run_dir, "branch_points.json"), "w") as out:
    json.dump({{
        "schemaVersion": "rewind-branch-points/v1",
        "totalBranchPoints": 2 if mode == "truncated" else 1,
        "truncated": (mode == "truncated"),
        "branchPoints": [{{"step": 3, "chosenTid": chosen, "alternatives": [other], "loc": "r.py:12", "op": "read"}}]
    }}, out)
with open(os.path.join(run_dir, ".worker_result.json"), "w") as out:
    json.dump({{"status": "pass", "exitCode": 0, "steps": 4, "virtualTimeNs": 400}}, out)
"#
                );
                Ok(WorkerCommand {
                    program: "python3".into(),
                    args: vec!["-c".into(), script, config_path.to_string_lossy().into_owned()],
                    env: Vec::new(),
                    cwd: Some(run_dir.to_path_buf()),
                })
            }
        }

        let tmp = tempdir().unwrap();
        let store = RunStore::new(tmp.path().join("runs"));
        let events = vec![make_event(0, "T0", EventKind::RunStart, "start", "", "")];
        write_mock_run(&store, "sw_orig", RunStatus::Fail, 4, &events, None, Some(true));
        let (rec, _) = store.read_run_record("sw_orig").unwrap();
        let req = build_request_from_record(&rec, &ProveConfig::default());
        store.delete_run("sw_orig").unwrap();

        let mut proof = build_inconclusive_proof(
            "single_schedule_switch",
            "pivot".into(),
            Some("sw_orig".into()),
            Some(rec.target.clone()),
            Some(7),
            1,
        )
        .with_replay_metadata(&req, Some(&rec));
        proof.verdict = ProofVerdict::ProvenCausal;
        proof.pivot = Some(ProofPivot {
            step: 3,
            pass_tid: "T1".into(),
            pass_loc: "r.py:21".into(),
            pass_op: "write".into(),
            fail_tid: "T0".into(),
            fail_loc: "r.py:12".into(),
            fail_op: "read".into(),
        });
        proof.flipped_order = Some(FlippedOrder {
            first_event: "T0 read x".into(),
            second_event: "T1 write x".into(),
            shared_resource: "x".into(),
        });

        let trunc_out =
            verify_proof(Some(&store), Some(&SwitchVerifyMock { mode: "truncated" }), &proof, None)
                .unwrap();
        assert_eq!(trunc_out.verdict, ProofVerdict::Inconclusive);
        assert_eq!(trunc_out.cause_kind, "not_reproduced");
        assert!(trunc_out.explanation.contains("truncated"), "{}", trunc_out.explanation);

        let div_out = verify_proof(
            Some(&store),
            Some(&SwitchVerifyMock {
                mode: "diverged_prefix",
            }),
            &proof,
            None,
        )
        .unwrap();
        assert_eq!(div_out.verdict, ProofVerdict::Inconclusive);
        assert_eq!(div_out.cause_kind, "not_reproduced");
        assert!(
            div_out.explanation.contains("prefix diverged"),
            "{}",
            div_out.explanation
        );
    }

    #[test]
    fn carbon_i04_i05_twin_summary_and_replay_reject_empty_trace_hash_and_ineligible() {
        let tmp = tempdir().unwrap();
        let store = RunStore::new(tmp.path().join("runs"));
        let empty_hash = crate::events::compute_event_hash(b"");
        let sched = Schedule::new(
            7,
            vec![ScheduleStep {
                thread_id: 0,
                kind: DecisionKind::Run,
                clock_advance_ns: None,
            }],
        );
        let p_dir = write_mock_run(&store, "tw_pass", RunStatus::Pass, 1, &[], Some(&sched), Some(true));
        let (p_rec, _) = store.read_run_record("tw_pass").unwrap();
        assert_eq!(p_rec.event_hash, empty_hash);

        let events = vec![make_event(0, "T0", EventKind::RunStart, "start", "", "")];
        let mut f_dir =
            write_mock_run(&store, "tw_fail", RunStatus::Fail, 1, &events, Some(&sched), Some(true));
        let (mut f_rec, _) = store.read_run_record("tw_fail").unwrap();

        // Empty-trace SHA-256 (`compute_event_hash(b"")`) must never match twin summaries or replay.
        let p_sum = TwinRunSummary::from_record(&p_rec);
        assert!(!twin_summary_matches(
            &p_sum,
            &p_rec,
            crate::evidence::EvidenceRole::PassingTwin
        ));
        assert!(replay_mismatch(&p_rec, &p_rec).is_some());

        // Ineligible run (e.g. unmanaged_threads_observed > 0) must not match twin summaries.
        f_rec.unmanaged_threads_observed = Some(1);
        store.write_run_record(&f_dir, &f_rec).unwrap();
        let f_sum = TwinRunSummary::from_record(&f_rec);
        assert!(!twin_summary_matches(
            &f_sum,
            &f_rec,
            crate::evidence::EvidenceRole::FailingTwin
        ));
        assert!(replay_mismatch(&f_rec, &f_rec).is_some());
        let _ = (p_dir, &mut f_dir);
    }

    #[test]
    fn carbon_i08_apply_factor_value_validates_and_verify_factor_rejects_noop_contrast() {
        let mut req = RunRequest {
            runtime: RuntimeKind::Python,
            target: "t.py::test_a".into(),
            mode: RunMode::Check,
            strategy: StrategyKind::Pct,
            seed: 1,
            depth: 3,
            max_steps: 100,
            timeout_virtual_ns: 1_000_000,
            debug: false,
            inputs_hash: String::new(),
            runtime_version: String::new(),
            unmanaged_block_ms: 2000,
            target_kind: "pytest".into(),
            preempt_on: "shared-op".into(),
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            granularity: "full".into(),
            virtual_cpus: DEFAULT_VIRTUAL_CPUS,
            timezone: DEFAULT_TIMEZONE.into(),
            locale: DEFAULT_LOCALE.into(),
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
            snapshot: Default::default(),
            no_warm_pool: false,
        };

        for bad in [
            FactorIntervention {
                kind: "bogus".into(),
                name: "clockChaos".into(),
                pass_value: "false".into(),
                fail_value: "true".into(),
            },
            FactorIntervention {
                kind: "perturbation".into(),
                name: "notARealPerturbation".into(),
                pass_value: "false".into(),
                fail_value: "true".into(),
            },
            FactorIntervention {
                kind: "perturbation".into(),
                name: "clockEpoch".into(),
                pass_value: "none".into(),
                fail_value: "not_an_epoch".into(),
            },
            FactorIntervention {
                kind: "perturbation".into(),
                name: "clockEpochMs".into(),
                pass_value: "none".into(),
                fail_value: "not_an_epoch_ms".into(),
            },
            FactorIntervention {
                kind: "env".into(),
                name: "virtualCpus".into(),
                pass_value: "4".into(),
                fail_value: "0".into(),
            },
        ] {
            assert!(
                apply_factor_value(&mut req, &bad, true).is_err(),
                "expected invalid factor {bad:?} to error"
            );
        }

        // Identical pass/fail factor values must fail verification BEFORE running probes.
        let tmp = tempdir().unwrap();
        let store = RunStore::new(tmp.path().join("runs"));
        struct NeverAdapter;
        impl WorkerAdapter for NeverAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                config_path: &Path,
            ) -> Result<WorkerCommand> {
                panic!("adapter must not run on invalid/no-op factor contrast");
            }
        }
        let mut proof = build_inconclusive_proof(
            "single_perturbation",
            "factor".into(),
            None,
            Some("t.py::test_a".into()),
            Some(1),
            2,
        )
        .with_replay_metadata(&req, None);
        proof.verdict = ProofVerdict::ProvenPerturbationCausal;
        proof.factor = Some(FactorIntervention {
            kind: "perturbation".into(),
            name: "staleReads".into(),
            pass_value: "false".into(),
            fail_value: "false".into(),
        });
        let out = verify_proof(Some(&store), Some(&NeverAdapter), &proof, None).unwrap();
        assert_eq!(out.verdict, ProofVerdict::Inconclusive);
        assert_eq!(out.cause_kind, "verification_unexpected_failure");
        assert_eq!(out.probes_executed, 0);
    }

    #[test]
    fn carbon_i09_build_causal_proof_requires_matching_divergent_output_paths() {
        let s = |xs: &[&str]| xs.iter().map(|v| (*v).to_string()).collect::<Vec<_>>();
        let cfg = ProveBuildConfig {
            project_dir: "/tmp/proj".into(),
            tasks: s(&[":gen", ":use"]),
            output_files: s(&["build/a.jar", "build/b.jar"]),
            ..Default::default()
        };
        let mut hashes_clean = BTreeMap::new();
        hashes_clean.insert("build/a.jar".to_string(), "sha256:aaa".to_string());
        hashes_clean.insert("build/b.jar".to_string(), "sha256:bbb".to_string());
        let mut hashes_dirty_a = hashes_clean.clone();
        hashes_dirty_a.insert("build/a.jar".to_string(), "sha256:dirty_a".to_string());

        let proof = prove_build_causation_with_eval(
            &s(&[":gen", ":use"]),
            &s(&[":use", ":gen"]),
            &cfg,
            |order| {
                let ok = order == [":gen", ":use"];
                Ok(TaskOrderEval {
                    passed: true,
                    output_hashes: if ok {
                        hashes_clean.clone()
                    } else {
                        hashes_dirty_a.clone()
                    },
                    excerpt: String::new(),
                })
            },
        )
        .unwrap();
        assert_eq!(proof.verdict, ProofVerdict::ProvenBuildCausal);
        let ev = proof.build_evidence.as_ref().unwrap();
        assert_eq!(ev.divergent_output_paths, vec!["build/a.jar".to_string()]);

        // Verification fails on a DIFFERENT path (`build/b.jar` instead of `build/a.jar`) -> Inconclusive.
        let mut hashes_dirty_b = hashes_clean.clone();
        hashes_dirty_b.insert("build/b.jar".to_string(), "sha256:dirty_b".to_string());
        let mut unrelated_div_eval = |order: &[String]| -> Result<TaskOrderEval> {
            let ok = order == [":gen", ":use"];
            Ok(TaskOrderEval {
                passed: true,
                output_hashes: if ok {
                    hashes_clean.clone()
                } else {
                    hashes_dirty_b.clone()
                },
                excerpt: String::new(),
            })
        };
        let verified =
            verify_proof(None, None, &proof, Some(&mut unrelated_div_eval)).unwrap();
        assert_eq!(verified.verdict, ProofVerdict::Inconclusive);
        assert_eq!(verified.cause_kind, "verification_unexpected_failure");
        assert!(verified.explanation.contains("build/b.jar"));
        assert!(verified.explanation.contains("build/a.jar"));
    }

    #[test]
    fn j_rust_01_prove_and_verify_reject_contradictory_passing_worker_results() {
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
        let fail_dir = write_mock_run(&store, "j01_fail", RunStatus::Fail, 4, &events, Some(&sched), Some(true));
        let (rec, _) = store.read_run_record("j01_fail").unwrap();
        let req = build_request_from_record(&rec, &ProveConfig::default());

        // Worker emits status="pass" alongside a contradiction (non-zero exitCode).
        struct ContradictoryPassVerifyAdapter;
        impl WorkerAdapter for ContradictoryPassVerifyAdapter {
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
events = [
    {"step": 0, "t": 0, "tid": "T0", "kind": "RUN_START", "op": "start", "loc": "", "res": "", "detail": ""},
    {"step": 1, "t": 100, "tid": "T0", "kind": "STEP", "op": "compute", "loc": "race.py:4", "res": "", "detail": ""},
]
with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
    for ev in events:
        out.write(json.dumps(ev, separators=(",", ":")) + "\n")
data = bytearray(b"RWND") + (1).to_bytes(2, "little") + (0).to_bytes(2, "little") + int(cfg["seed"]).to_bytes(8, "little") + bytes([0, 0])
with open(os.path.join(run_dir, "schedule.bin"), "wb") as f:
    f.write(data)
with open(os.path.join(run_dir, "branch_points.json"), "w") as out:
    json.dump({"schemaVersion": "rewind-branch-points/v1", "totalBranchPoints": 0, "truncated": False, "branchPoints": []}, out)
with open(os.path.join(run_dir, ".worker_result.json"), "w") as out:
    json.dump({"status": "pass", "exitCode": 2, "steps": 1, "virtualTimeNs": 100, "targetReached": True, "validCompletion": True}, out)
"#;
                Ok(WorkerCommand {
                    program: "python3".into(),
                    args: vec!["-c".into(), script.into(), config_path.to_string_lossy().into_owned()],
                    env: Vec::new(),
                    cwd: Some(run_dir.to_path_buf()),
                })
            }
        }

        // 1. Deterministic proof verification cannot accept a contradictory pass as FIXED.
        let mut det_proof = build_inconclusive_proof(
            "deterministic_bug",
            "det".into(),
            Some("j01_fail".into()),
            Some(rec.target.clone()),
            Some(7),
            1,
        )
        .with_replay_metadata(&req, Some(&rec));
        det_proof.verdict = ProofVerdict::ProvenDeterministic;
        det_proof.fail_twin = Some(TwinRunSummary::from_record(&rec));
        store.delete_run("j01_fail").unwrap();
        let det_out = verify_proof(Some(&store), Some(&ContradictoryPassVerifyAdapter), &det_proof, None).unwrap();
        assert_eq!(det_out.verdict, ProofVerdict::Inconclusive);
        assert_eq!(det_out.cause_kind, "verification_unexpected_failure");
        let _ = fail_dir;

        // 2. Deterministic certify rejects empty trace even if record status was forged.
        let p_empty_dir = write_mock_run(&store, "j01_empty", RunStatus::Pass, 0, &[], Some(&sched), Some(true));
        let (p_empty_rec, _) = store.read_run_record("j01_empty").unwrap();
        assert!(!crate::evidence::is_evidence_eligible(
            &p_empty_rec,
            crate::evidence::EvidenceRole::PassingTwin
        ));
        let _ = p_empty_dir;
    }

    #[test]
    fn j_rust_05_schedule_verify_requires_resource_thread_and_conflict_compatible_anchors() {
        let pivot = ProofPivot {
            step: 3,
            pass_tid: "T1".into(),
            pass_loc: "race.py:21".into(),
            pass_op: "write".into(),
            fail_tid: "T0".into(),
            fail_loc: "race.py:12".into(),
            fail_op: "read".into(),
        };
        let flipped = FlippedOrder {
            first_event: "T0 read shared_x".into(),
            second_event: "T1 write shared_x".into(),
            shared_resource: "shared_x".into(),
        };

        // 1. Exact locations + ops on incompatible/local resource -> diagnostic only, not sufficient!
        let local_events = vec![
            make_event(0, "T0", EventKind::RunStart, "start", "", ""),
            make_event(2, "T0", EventKind::MemRead, "read", "race.py:12", "local_y"),
            make_event(3, "T1", EventKind::MemWrite, "write", "race.py:21", "other_z"),
        ];
        let cov_local = pivot_anchor_events(&local_events, &pivot, Some(&flipped));
        assert!(cov_local.anchors.is_empty());
        assert_eq!(cov_local.uncovered_sites.len(), 2);
        assert_eq!(cov_local.diagnostic_notes.len(), 2);
        assert!(cov_local
            .diagnostic_notes
            .iter()
            .all(|n| n.contains("diagnostic candidate")));

        // 2. Nearby-line match (+2 lines) is diagnostic only (both with and without shared_resource).
        let nearby_events = vec![
            make_event(0, "T0", EventKind::RunStart, "start", "", ""),
            make_event(2, "T0", EventKind::MemRead, "read", "race.py:14", "shared_x"),
            make_event(3, "T1", EventKind::MemWrite, "write", "race.py:23", "shared_x"),
        ];
        let cov_nearby = pivot_anchor_events(&nearby_events, &pivot, Some(&flipped));
        assert!(cov_nearby.anchors.is_empty());
        assert_eq!(cov_nearby.uncovered_sites.len(), 2);
        assert!(cov_nearby
            .diagnostic_notes
            .iter()
            .all(|n| n.contains("nearby-line candidate")));
        let cov_nearby_no_res = pivot_anchor_events(&nearby_events, &pivot, None);
        assert!(cov_nearby_no_res.anchors.is_empty());
        assert_eq!(cov_nearby_no_res.uncovered_sites.len(), 2);

        // 3. Compatible identity-scrubbed object resource (`Buf@deadbeef` vs `Buf@cafebabe`) -> sufficient!
        let obj_flipped = FlippedOrder {
            first_event: "T0 read Buf@deadbeef".into(),
            second_event: "T1 write Buf@deadbeef".into(),
            shared_resource: "Buf@deadbeef".into(),
        };
        let obj_events = vec![
            make_event(0, "T0", EventKind::RunStart, "start", "", ""),
            make_event(2, "T0", EventKind::MemRead, "read", "race.py:12", "Buf@cafebabe"),
            make_event(3, "T1", EventKind::MemWrite, "write", "race.py:21", "Buf@cafebabe"),
        ];
        let cov_obj = pivot_anchor_events(&obj_events, &pivot, Some(&obj_flipped));
        assert_eq!(cov_obj.anchors.len(), 2);
        assert!(cov_obj.uncovered_sites.is_empty());
        assert!(cov_obj.conflict_gap.is_none());

        // 4. Both sites are MemRead (non-conflicting read-only) on shared_x -> conflict_gap rejected!
        let ro_events = vec![
            make_event(0, "T0", EventKind::RunStart, "start", "", ""),
            make_event(2, "T0", EventKind::MemRead, "read", "race.py:12", "shared_x"),
            make_event(3, "T1", EventKind::MemRead, "write", "race.py:21", "shared_x"),
        ];
        let cov_ro = pivot_anchor_events(&ro_events, &pivot, Some(&flipped));
        assert!(cov_ro.conflict_gap.is_some());

        // 5. Collapsed to single thread -> conflict gap rejects FIXED!
        let collapsed_events = vec![
            make_event(0, "T0", EventKind::RunStart, "start", "", ""),
            make_event(2, "T0", EventKind::MemRead, "read", "race.py:12", "shared_x"),
            make_event(3, "T0", EventKind::MemWrite, "write", "race.py:21", "shared_x"),
        ];
        let cov_collapsed = pivot_anchor_events(&collapsed_events, &pivot, Some(&flipped));
        assert!(cov_collapsed.conflict_gap.is_some());

        // 6. End-to-end verify_schedule_proof with local_y / nearby-line / collapsed-thread -> INCONCLUSIVE!
        struct NonConflictingAdapter {
            mode: &'static str,
        }
        impl WorkerAdapter for NonConflictingAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                run_dir: &Path,
                config_path: &Path,
            ) -> Result<WorkerCommand> {
                let mode = self.mode;
                let script = format!(
                    r#"
import json, os, sys
mode = "{mode}"
with open(sys.argv[1]) as f:
    cfg = json.load(f)
run_dir = cfg["runDir"]
events = [
    {{"step": 0, "t": 0, "tid": "T0", "kind": "RUN_START", "op": "start", "loc": "", "res": "", "detail": ""}},
    {{"step": 1, "t": 100, "tid": "T0", "kind": "THREAD_CREATE", "op": "thread.start", "loc": "race.py:5", "res": "T1", "detail": ""}},
    {{"step": 2, "t": 200, "tid": "T0", "kind": "STEP", "op": "prep", "loc": "race.py:8", "res": "", "detail": ""}},
]
if mode == "wrong_res":
    events.append({{"step": 3, "t": 300, "tid": "T0", "kind": "MEM_READ", "op": "read", "loc": "race.py:12", "res": "local_y", "detail": ""}})
    events.append({{"step": 4, "t": 400, "tid": "T1", "kind": "MEM_WRITE", "op": "write", "loc": "race.py:21", "res": "other_z", "detail": ""}})
elif mode == "nearby":
    events.append({{"step": 3, "t": 300, "tid": "T0", "kind": "MEM_READ", "op": "read", "loc": "race.py:14", "res": "shared_x", "detail": ""}})
    events.append({{"step": 4, "t": 400, "tid": "T1", "kind": "MEM_WRITE", "op": "write", "loc": "race.py:23", "res": "shared_x", "detail": ""}})
elif mode == "single_tid":
    events.append({{"step": 3, "t": 300, "tid": "T0", "kind": "MEM_READ", "op": "read", "loc": "race.py:12", "res": "shared_x", "detail": ""}})
    events.append({{"step": 4, "t": 400, "tid": "T0", "kind": "MEM_WRITE", "op": "write", "loc": "race.py:21", "res": "shared_x", "detail": ""}})
with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
    for e in events:
        out.write(json.dumps(e, separators=(",", ":")) + "\n")
sched = bytearray(b"RWND") + (1).to_bytes(2, "little") + (0).to_bytes(2, "little") + int(cfg["seed"]).to_bytes(8, "little") + bytes([0, 0, 0, 0, 0, 0, 1, 0])
with open(os.path.join(run_dir, "schedule.bin"), "wb") as f:
    f.write(sched)
with open(os.path.join(run_dir, "branch_points.json"), "w") as out:
    json.dump({{"schemaVersion": "rewind-branch-points/v1", "totalBranchPoints": 0, "truncated": False, "branchPoints": []}}, out)
with open(os.path.join(run_dir, ".worker_result.json"), "w") as out:
    json.dump({{"status": "pass", "exitCode": 0, "steps": 4, "virtualTimeNs": 400}}, out)
"#
                );
                Ok(WorkerCommand {
                    program: "python3".into(),
                    args: vec!["-c".into(), script, config_path.to_string_lossy().into_owned()],
                    env: Vec::new(),
                    cwd: Some(run_dir.to_path_buf()),
                })
            }
        }

        let tmp = tempdir().unwrap();
        let store = RunStore::new(tmp.path().join("runs"));
        let events = vec![make_event(0, "T0", EventKind::RunStart, "start", "", "")];
        write_mock_run(&store, "j05_orig", RunStatus::Fail, 4, &events, None, Some(true));
        let (rec, _) = store.read_run_record("j05_orig").unwrap();
        let req = build_request_from_record(&rec, &ProveConfig::default());
        store.delete_run("j05_orig").unwrap();

        let mut proof = build_inconclusive_proof(
            "single_schedule_switch",
            "pivot".into(),
            Some("j05_orig".into()),
            Some(rec.target.clone()),
            Some(7),
            1,
        )
        .with_replay_metadata(&req, Some(&rec));
        proof.verdict = ProofVerdict::ProvenCausal;
        proof.pivot = Some(pivot);
        proof.flipped_order = Some(flipped);

        for mode in ["wrong_res", "nearby", "single_tid"] {
            let out = verify_proof(
                Some(&store),
                Some(&NonConflictingAdapter { mode }),
                &proof,
                None,
            )
            .unwrap();
            assert_eq!(out.verdict, ProofVerdict::Inconclusive, "{mode}: {}", out.explanation);
            assert_eq!(out.cause_kind, "not_reproduced", "{mode}: {}", out.explanation);
            if mode == "single_tid" {
                assert!(
                    out.explanation.contains("distinct conflicting threads"),
                    "{mode} should explain single-thread collapse: {}",
                    out.explanation
                );
            } else {
                assert!(
                    out.explanation.contains("diagnostic"),
                    "{mode} should surface diagnostic candidate note: {}",
                    out.explanation
                );
            }
        }
    }

    #[test]
    fn k_rust_01_verify_rejects_colliding_store_records_and_honors_authoritative_replay_config() {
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
        let fail_dir =
            write_mock_run(&store, "k01_orig", RunStatus::Fail, 4, &events, Some(&sched), Some(true));
        let (mut orig_rec, _) = store.read_run_record("k01_orig").unwrap();
        orig_rec.perturbations.clock_epoch_ms = Some(1_750_000_000_000);
        store.write_run_record(&fail_dir, &orig_rec).unwrap();
        let bp_file = BranchPointsFile {
            total_branch_points: Some(1),
            truncated: Some(false),
            schema_version: BRANCH_POINTS_SCHEMA_VERSION.to_string(),
            points: vec![BranchPoint {
                step: 3,
                chosen_tid: 0,
                alternatives: vec![1],
                loc: "race.py:12".into(),
                op: "read".into(),
            }],
        };
        fs::write(
            fail_dir.join("branch_points.json"),
            serde_json::to_string_pretty(&bp_file).unwrap(),
        )
        .unwrap();

        // Adapter ONLY exhibits the race when target == "tests/test_race.py::test_counter" and
        // clockEpochMs == 1_750_000_000_000; any colliding wrong-target / wrong-epoch request passes.
        struct EpochAndTargetAwareRaceAdapter;
        impl WorkerAdapter for EpochAndTargetAwareRaceAdapter {
            fn build_command(
                &self,
                req: &RunRequest,
                run_dir: &Path,
                config_path: &Path,
            ) -> Result<WorkerCommand> {
                let wrong_target = req.target != "tests/test_race.py::test_counter";
                let wrong_epoch = req.perturbations.clock_epoch_ms != Some(1_750_000_000_000);
                let always_pass = if wrong_target || wrong_epoch { "1" } else { "0" };
                let script = format!(
                    r#"
import json, os, sys
with open(sys.argv[1]) as f:
    cfg = json.load(f)
run_dir = cfg["runDir"]
mode = cfg["mode"]
forced_step = cfg.get("forcedStep")
forced_tid = cfg.get("forcedTid")
always_pass = {always_pass} == 1
def write_bp(chosen, alt):
    with open(os.path.join(run_dir, "branch_points.json"), "w") as out:
        json.dump({{"schemaVersion":"rewind-branch-points/v1","totalBranchPoints":1,"truncated":False,"branchPoints":[{{"step":3,"chosenTid":chosen,"alternatives":[alt],"loc":"race.py:12","op":"read"}}]}}, out)
if mode == "replay" and cfg.get("parentEventsPath") and os.path.isfile(cfg["parentEventsPath"]):
    with open(cfg["parentEventsPath"]) as pf:
        ev = [json.loads(line) for line in pf if line.strip()]
    if cfg.get("parentSchedulePath") and os.path.isfile(cfg["parentSchedulePath"]):
        with open(cfg["parentSchedulePath"], "rb") as sf:
            sched = sf.read()
    else:
        sched = bytearray(b"RWND") + (1).to_bytes(2, "little") + (0).to_bytes(2, "little") + int(cfg["seed"]).to_bytes(8, "little") + bytes([0,0,0,0,0,0,1,0])
    replayed_pass = always_pass or any(e.get("tid") == "T1" and e.get("step") == 3 for e in ev)
    if replayed_pass:
        write_bp(1, 0)
        res = {{"status":"pass","exitCode":0,"steps":len(ev)-1,"virtualTimeNs":4000}}
    else:
        write_bp(0, 1)
        res = {{"status":"fail","exitCode":1,"steps":len(ev)-1,"virtualTimeNs":4000,"failure":{{"kind":"assertion","message":"counter mismatch","step":4,"thread":"T0"}}}}
elif always_pass or (forced_step == 3 and forced_tid == 1):
    ev = [
        {{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}},
        {{"step":1,"t":1000,"tid":"T0","kind":"THREAD_CREATE","op":"thread.start","loc":"race.py:5","res":"T1","detail":""}},
        {{"step":2,"t":2000,"tid":"T0","kind":"STEP","op":"prep","loc":"race.py:8","res":"","detail":""}},
        {{"step":3,"t":3000,"tid":"T1","kind":"MEM_WRITE","op":"write","loc":"race.py:21","res":"shared_x","detail":""}},
        {{"step":4,"t":4000,"tid":"T0","kind":"MEM_READ","op":"read","loc":"race.py:12","res":"shared_x","detail":""}},
    ]
    sched = bytearray(b"RWND") + (1).to_bytes(2, "little") + (0).to_bytes(2, "little") + int(cfg["seed"]).to_bytes(8, "little") + bytes([0,0,0,0,1,0,0,0])
    write_bp(1, 0)
    res = {{"status":"pass","exitCode":0,"steps":4,"virtualTimeNs":4000}}
else:
    ev = [
        {{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}},
        {{"step":1,"t":1000,"tid":"T0","kind":"THREAD_CREATE","op":"thread.start","loc":"race.py:5","res":"T1","detail":""}},
        {{"step":2,"t":2000,"tid":"T0","kind":"STEP","op":"prep","loc":"race.py:8","res":"","detail":""}},
        {{"step":3,"t":3000,"tid":"T0","kind":"MEM_READ","op":"read","loc":"race.py:12","res":"shared_x","detail":""}},
        {{"step":4,"t":4000,"tid":"T1","kind":"MEM_WRITE","op":"write","loc":"race.py:21","res":"shared_x","detail":""}},
    ]
    sched = bytearray(b"RWND") + (1).to_bytes(2, "little") + (0).to_bytes(2, "little") + int(cfg["seed"]).to_bytes(8, "little") + bytes([0,0,0,0,0,0,1,0])
    write_bp(0, 1)
    res = {{"status":"fail","exitCode":1,"steps":4,"virtualTimeNs":4000,"failure":{{"kind":"assertion","message":"counter mismatch","step":4,"thread":"T0"}}}}
with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
    for e in ev:
        out.write(json.dumps(e, separators=(",", ":")) + "\n")
with open(os.path.join(run_dir, "schedule.bin"), "wb") as f:
    f.write(sched)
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

        let proof = prove_schedule_causation(
            &store,
            &EpochAndTargetAwareRaceAdapter,
            "k01_orig",
            &ProveConfig::default(),
        )
        .unwrap();
        assert_eq!(
            proof.verdict,
            ProofVerdict::ProvenCausal,
            "{}: {}",
            proof.cause_kind,
            proof.explanation
        );
        assert_eq!(
            proof.replay_config.as_ref().unwrap().perturbations.clock_epoch_ms,
            Some(1_750_000_000_000)
        );

        // Plant colliding PASSING records under the proof's embedded IDs in a separate store
        // with mismatched target and missing clockEpochMs.
        let poison_dir = tempdir().unwrap();
        let poison_store = RunStore::new(poison_dir.path().join("poison"));
        for id in [
            Some("k01_orig"),
            proof.pass_twin.as_ref().map(|t| t.run_id.as_str()),
            proof.fail_twin.as_ref().map(|t| t.run_id.as_str()),
        ]
        .into_iter()
        .flatten()
        {
            let p_dir =
                write_mock_run(&poison_store, id, RunStatus::Pass, 1, &events[..1], Some(&sched), Some(true));
            let (mut r, _) = poison_store.read_run_record(id).unwrap();
            r.target = "tests/other.py::test_always_pass".to_string();
            r.seed = 999;
            r.perturbations.clock_epoch_ms = None;
            poison_store.write_run_record(&p_dir, &r).unwrap();
        }

        // Verification MUST reject the colliding poisoned store records, honor replayConfig,
        // reproduce the failure on unchanged code, and never certify FIXED.
        let verified = verify_proof(
            Some(&poison_store),
            Some(&EpochAndTargetAwareRaceAdapter),
            &proof,
            None,
        )
        .unwrap();
        assert_eq!(
            verified.verdict,
            ProofVerdict::ProvenCausal,
            "colliding store records must never allow false FIXED: {verified:?}"
        );
    }

    #[test]
    fn k_rust_05_prove_env_and_verify_persist_and_enforce_empty_home_and_empty_path() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));

        struct EmptyHomePathAdapter;
        impl WorkerAdapter for EmptyHomePathAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                let script = r#"
run_dir="$1"
echo '{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}' > "$run_dir/events.jsonl"
printf 'RWND\001\000\000\000\000\000\000\000\000\000\000\000\000\000\000\000' > "$run_dir/schedule.bin"
if [ "${HOME-unset}" = "" ]; then
  echo '{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":10,"failure":{"kind":"assertion","message":"empty HOME broke config lookup","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}' > "$run_dir/.worker_result.json"
  exit 1
fi
echo '{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":10,"failure":null}' > "$run_dir/.worker_result.json"
exit 0
"#;
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec![
                        "-c".to_string(),
                        script.to_string(),
                        "sh".to_string(),
                        run_dir.display().to_string(),
                    ],
                    env: vec![
                        ("HOME".to_string(), "/tmp/default_home".to_string()),
                        ("PATH".to_string(), "/usr/bin:/bin".to_string()),
                    ],
                    cwd: None,
                })
            }
        }

        let fail_req = RunRequest {
            runtime: RuntimeKind::Jvm,
            target: "com.example.HomeTest#testHome".to_string(),
            mode: RunMode::Check,
            strategy: StrategyKind::Pct,
            seed: 2,
            depth: 2,
            max_steps: 500,
            timeout_virtual_ns: 10_000_000_000,
            debug: false,
            inputs_hash: "sha256:home".to_string(),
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
            no_warm_pool: true,
        };
        let policy_adapter = LaunchPolicyRefAdapter::new(
            &EmptyHomePathAdapter,
            RecordedLaunchPolicy {
                empty_home: true,
                empty_path: false,
                no_warm_pool: true,
                ..RecordedLaunchPolicy::default()
            },
        );
        let fail_rec = execute_single_run(&store, &policy_adapter, &fail_req).unwrap();
        assert_eq!(fail_rec.status, RunStatus::Fail);
        let fail_dir = store.root().join(&fail_rec.run_id);
        let _ = fs::remove_file(fail_dir.join(".worker_config.json"));

        let proof = prove_env_causation(
            &store,
            &EmptyHomePathAdapter,
            &fail_rec.run_id,
            &ProveConfig::default(),
        )
        .unwrap();
        assert_eq!(proof.verdict, ProofVerdict::ProvenInputCausal, "{}", proof.explanation);
        assert_eq!(proof.factor.as_ref().unwrap().name, "empty_home");
        assert!(proof.replay_config.as_ref().unwrap().empty_home);
        assert!(!proof.replay_config.as_ref().unwrap().empty_path);

        // Delete store completely and verify purely from self-contained proof.
        fs::remove_dir_all(store.root()).unwrap();
        fs::create_dir_all(store.root()).unwrap();

        let verified = verify_proof(Some(&store), Some(&EmptyHomePathAdapter), &proof, None).unwrap();
        assert_eq!(
            verified.verdict,
            ProofVerdict::ProvenInputCausal,
            "{}",
            verified.explanation
        );
    }

    #[cfg(unix)]
    #[test]
    fn k_rust_03_verify_build_proof_preserves_included_build_inside_build_dir() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let proj = dir.path();
        fs::write(
            proj.join("settings.gradle.kts"),
            "rootProject.name = \"inc\"\nincludeBuild(\"build\")\n",
        )
        .unwrap();
        fs::create_dir_all(proj.join("build/src/main/kotlin")).unwrap();
        fs::write(proj.join("build/settings.gradle.kts"), "rootProject.name = \"inc_sub\"").unwrap();
        fs::write(proj.join("build/build.gradle.kts"), "// included build").unwrap();
        fs::write(proj.join("build/src/main/kotlin/Keep.kt"), "object Keep {}").unwrap();
        fs::create_dir_all(proj.join("build/build")).unwrap();
        fs::write(proj.join("build/build/stale.txt"), "stale").unwrap();
        fs::create_dir_all(proj.join("out")).unwrap();
        fs::write(proj.join("out/result.txt"), "ok").unwrap();

        let gradlew = proj.join("gradlew");
        fs::write(
            &gradlew,
            r#"#!/usr/bin/env bash
set -euo pipefail
order=$(python3 -c '
import struct
with open(".rewind/active-task-order.bin", "rb") as f:
    d = f.read()
n = struct.unpack("<I", d[24:28])[0]
p = 28
out = []
for _ in range(n):
    l = struct.unpack("<I", d[p:p+4])[0]; p += 4
    out.append(d[p:p+l].decode()); p += l
print("\n".join(out))
')
mkdir -p out build/reports/rewind
printf '# rewind\n%s\n' "$order" > build/reports/rewind/task-order.txt
printf 'ok\n' > out/result.txt
exit 0
"#,
        )
        .unwrap();
        let mut perms = fs::metadata(&gradlew).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&gradlew, perms).unwrap();

        let proof = make_build_causal_proof_with_outputs(&proj.to_string_lossy(), "out/result.txt");
        let verified = verify_proof(None, None, &proof, None).unwrap();
        assert_eq!(verified.verdict, ProofVerdict::Fixed, "{}", verified.explanation);
        assert!(proj.join("build/build.gradle.kts").is_file());
        assert!(proj.join("build/settings.gradle.kts").is_file());
        assert!(proj.join("build/src/main/kotlin/Keep.kt").is_file());
    }

    #[cfg(unix)]
    #[test]
    fn write_proof_file_does_not_clobber_predictable_tmp_symlink() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let target = dir.path().join("victim.txt");
        fs::write(&target, "DO NOT OVERWRITE").unwrap();

        let proof_path = dir.path().join("out.json");
        let predictable_tmp = proof_path.with_extension("json.tmp");
        symlink(&target, &predictable_tmp).unwrap();

        let proof = CausalProof {
            schema_version: PROOF_SCHEMA_VERSION.to_string(),
            verdict: ProofVerdict::Fixed,
            cause_kind: "atomic_write".to_string(),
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
            explanation: "atomic write test".to_string(),
            original_run_id: None,
            target: Some("test_target".to_string()),
            seed: None,
            factor: None,
            build_evidence: None,
            probes_executed: 0,
            outcome_breakdown: OutcomeBreakdown::default(),
            snapshot_stats: None,
            replay_target: None,
            replay_config: None,
            signature_matched: None,
        };
        proof.write_proof_file(&proof_path).unwrap();

        assert_eq!(fs::read_to_string(&target).unwrap(), "DO NOT OVERWRITE");
        let loaded = CausalProof::read_proof_file(&proof_path).unwrap();
        assert_eq!(loaded.explanation, "atomic write test");
    }

    #[test]
    fn verify_schedule_proof_preserves_reproduced_twin_replay_failure_and_counts_replay_probes() {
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
        let fail_dir =
            write_mock_run(&store, "orig_twin", RunStatus::Fail, 4, &events, Some(&sched), Some(true));
        let bp_file = BranchPointsFile {
            total_branch_points: Some(1),
            truncated: Some(false),
            schema_version: BRANCH_POINTS_SCHEMA_VERSION.to_string(),
            points: vec![BranchPoint {
                step: 3,
                chosen_tid: 0,
                alternatives: vec![1],
                loc: "race.py:12".into(),
                op: "read".into(),
            }],
        };
        fs::write(
            fail_dir.join("branch_points.json"),
            serde_json::to_string_pretty(&bp_file).unwrap(),
        )
        .unwrap();

        let bug_fixed = Arc::new(AtomicBool::new(false));
        let initial_adapter = ScheduleMockAdapter {
            bug_fixed: bug_fixed.clone(),
            pivot_step: 3,
        };
        let proof = prove_schedule_causation(
            &store,
            &initial_adapter,
            "orig_twin",
            &ProveConfig::default(),
        )
        .unwrap();
        assert_eq!(proof.verdict, ProofVerdict::ProvenCausal);

        // 1. Exact replay PROVEN_CAUSAL shortcut records both replay attempts in outcome_breakdown.
        let unchanged = verify_proof(Some(&store), Some(&initial_adapter), &proof, None).unwrap();
        assert_eq!(unchanged.verdict, ProofVerdict::ProvenCausal);
        assert_eq!(unchanged.probes_executed, 2);
        assert_eq!(unchanged.outcome_breakdown.target_pass, 1);
        assert_eq!(unchanged.outcome_breakdown.target_failure, 1);

        // 2. When passTwin replay reproduces the matching failure while fresh Check runs would pass
        //    (e.g. bug only manifests on the twin's replay schedule), verify_schedule_proof MUST NOT
        //    discard the reproduced failure or return FIXED, and must preserve the failing replay run!
        struct TwinReplayFailsFreshPassesAdapter;
        impl WorkerAdapter for TwinReplayFailsFreshPassesAdapter {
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
    with open(cfg["parentEventsPath"], "r") as pf:
        lines = [json.loads(line) for line in pf if line.strip()]
    is_fail_twin = any(ev.get("detail") == "wrong" for ev in lines)
    with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
        for ev in lines:
            out.write(json.dumps(ev, separators=(",", ":")) + "\n")
    if is_fail_twin:
        # Reproduce matching failure cleanly without divergence while fresh unforced runs would pass!
        tids = [0, 0, 0, 1]
        res = {"status": "fail", "exitCode": 1, "steps": 4, "virtualTimeNs": 4000,
               "failure": {"kind": "assertion", "message": "race lost", "step": 4}}
    else:
        # passTwin fails on replay (or diverges), so exact-replay shortcut cannot apply.
        tids = [0, 0, 1, 0]
        res = {"status": "fail", "exitCode": 1, "steps": 4, "virtualTimeNs": 4000,
               "failure": {"kind": "assertion", "message": "race lost", "step": 4}}
else:
    events = [
        {"step": 0, "t": 0, "tid": "T0", "kind": "RUN_START", "op": "start", "loc": "", "res": "", "detail": "seed=7"},
        {"step": 1, "t": 1000, "tid": "T0", "kind": "THREAD_CREATE", "op": "thread.start", "loc": "race.py:5", "res": "T1", "detail": ""},
        {"step": 2, "t": 2000, "tid": "T0", "kind": "STEP", "op": "prep", "loc": "race.py:8", "res": "", "detail": ""},
        {"step": 3, "t": 3000, "tid": "T0", "kind": "MEM_READ", "op": "read", "loc": "race.py:12", "res": "shared_x", "detail": "ok"},
        {"step": 4, "t": 4000, "tid": "T1", "kind": "MEM_WRITE", "op": "write", "loc": "race.py:21", "res": "shared_x", "detail": "ok"},
    ]
    with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
        for ev in events:
            out.write(json.dumps(ev, separators=(",", ":")) + "\n")
    tids = [0, 0, 0, 1]
    res = {"status": "pass", "exitCode": 0, "steps": 4, "virtualTimeNs": 4000}
data = bytearray(b"RWND") + (1).to_bytes(2, "little") + (0).to_bytes(2, "little") + int(cfg["seed"]).to_bytes(8, "little")
for tid in tids:
    data += bytes([tid, 0])
with open(os.path.join(run_dir, "schedule.bin"), "wb") as f:
    f.write(data)
if cfg.get("recordBranchPoints") or res["status"] != "pass":
    with open(os.path.join(run_dir, "branch_points.json"), "w") as out:
        json.dump({"schemaVersion": "rewind-branch-points/v1", "totalBranchPoints": 1, "truncated": False,
                   "branchPoints": [{"step": 3, "chosenTid": tids[2], "alternatives": [1 - tids[2]], "loc": "race.py:8", "op": "prep"}]}, out)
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

        let runs_before = store.list_runs(None, None, 0).unwrap().len();
        let reproduced_out =
            verify_proof(Some(&store), Some(&TwinReplayFailsFreshPassesAdapter), &proof, None)
                .unwrap();
        assert_ne!(
            reproduced_out.verdict,
            ProofVerdict::Fixed,
            "reproduced twin replay failure must NEVER become FIXED: {reproduced_out:?}"
        );
        let preserved_fail = reproduced_out.fail_twin.as_ref().unwrap();
        assert!(
            store.read_run_record(&preserved_fail.run_id).is_ok(),
            "reproduced failing replay record {} must be preserved in store",
            preserved_fail.run_id
        );
        assert!(
            store.list_runs(None, None, 0).unwrap().len() > runs_before,
            "expected preserved failing replay run in store"
        );
        assert!(reproduced_out.outcome_breakdown.target_failure >= 1);

        // 3. After genuine fix, verification returns FIXED and outcome_breakdown includes the Section A
        //    replay attempts as well as Section B runs.
        bug_fixed.store(true, Ordering::Relaxed);
        let fixed_out = verify_proof(Some(&store), Some(&initial_adapter), &proof, None).unwrap();
        assert_eq!(fixed_out.verdict, ProofVerdict::Fixed);
        assert_eq!(fixed_out.outcome_breakdown.total_runs(), fixed_out.probes_executed);
        assert!(
            fixed_out.outcome_breakdown.instrumentation_abort >= 1,
            "Section A diverging fail-twin replay must be recorded in outcome_breakdown: {:?}",
            fixed_out.outcome_breakdown
        );
    }

    #[test]
    fn verify_schedule_proof_rejects_inconsistent_exact_replay_pivot_evidence() {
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
        let fail_dir = write_mock_run(
            &store,
            "orig_piv",
            RunStatus::Fail,
            4,
            &events,
            Some(&sched),
            Some(true),
        );
        let bp_file = BranchPointsFile {
            total_branch_points: Some(1),
            truncated: Some(false),
            schema_version: BRANCH_POINTS_SCHEMA_VERSION.to_string(),
            points: vec![BranchPoint {
                step: 3,
                chosen_tid: 0,
                alternatives: vec![1],
                loc: "race.py:12".into(),
                op: "read".into(),
            }],
        };
        fs::write(
            fail_dir.join("branch_points.json"),
            serde_json::to_string_pretty(&bp_file).unwrap(),
        )
        .unwrap();

        let adapter = ScheduleMockAdapter {
            bug_fixed: Arc::new(AtomicBool::new(false)),
            pivot_step: 3,
        };
        let proof =
            prove_schedule_causation(&store, &adapter, "orig_piv", &ProveConfig::default())
                .unwrap();
        assert_eq!(proof.verdict, ProofVerdict::ProvenCausal);

        // Case A: claimed pivot TIDs swapped / don't match stored schedule & receipts.
        let mut wrong_tid = proof.clone();
        wrong_tid.pivot.as_mut().unwrap().pass_tid = "T0".to_string();
        let out_wrong_tid = verify_proof(Some(&store), Some(&adapter), &wrong_tid, None).unwrap();
        assert_eq!(out_wrong_tid.verdict, ProofVerdict::Inconclusive);
        assert_eq!(out_wrong_tid.cause_kind, "inconsistent_pivot_evidence");

        // Case B: pivot.step == 0 (invalid) or out of stored schedule bounds.
        let mut step_zero = proof.clone();
        step_zero.pivot.as_mut().unwrap().step = 0;
        let out_step_zero = verify_proof(Some(&store), Some(&adapter), &step_zero, None).unwrap();
        assert_eq!(out_step_zero.verdict, ProofVerdict::Inconclusive);
        assert_eq!(out_step_zero.cause_kind, "inconsistent_pivot_evidence");

        // Case C: stored passTwin pre-pivot schedule prefix differs from failTwin before pivot step.
        let pass_dir = store.root().join(&proof.pass_twin.as_ref().unwrap().run_id);
        let altered_pass_sched = Schedule::new(
            7,
            vec![
                ScheduleStep { thread_id: 1, kind: DecisionKind::Run, clock_advance_ns: None },
                ScheduleStep { thread_id: 0, kind: DecisionKind::Run, clock_advance_ns: None },
                ScheduleStep { thread_id: 1, kind: DecisionKind::Run, clock_advance_ns: None },
                ScheduleStep { thread_id: 0, kind: DecisionKind::Run, clock_advance_ns: None },
            ],
        );
        altered_pass_sched
            .write_to_file(&pass_dir.join("schedule.bin"))
            .unwrap();
        let out_prefix = verify_proof(Some(&store), Some(&adapter), &proof, None).unwrap();
        assert_eq!(out_prefix.verdict, ProofVerdict::Inconclusive);
        assert_eq!(out_prefix.cause_kind, "inconsistent_pivot_evidence");
    }

    #[test]
    fn verify_build_deterministic_proof_single_witness_updates_fixed_explanation() {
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
            verification: ProofVerification::default(),
            explanation: "Old stale failure explanation: Task :compileJava FAILED".to_string(),
            original_run_id: None,
            target: Some(":test".to_string()),
            seed: None,
            factor: None,
            build_evidence: Some(BuildCausalEvidence {
                project_dir: ".".to_string(),
                tasks: vec![":a".to_string(), ":b".to_string()],
                swapped_pair: (String::new(), String::new()),
                pass_order: Vec::new(),
                fail_order: vec![":a".to_string(), ":b".to_string()],
                second_fail_order: Vec::new(),
                pass_output_hashes: BTreeMap::new(),
                fail_output_hashes: BTreeMap::new(),
                divergent_output_paths: Vec::new(),
                kotlin_fix: String::new(),
                groovy_fix: String::new(),
                inputs_fix: String::new(),
                failure_excerpt: Some("Task :a FAILED".to_string()),
                configuration_cache_enabled: None,
                ..Default::default()
            }),
            probes_executed: 1,
            outcome_breakdown: OutcomeBreakdown::default(),
            snapshot_stats: None,
            replay_target: None,
            replay_config: None,
            signature_matched: None,
        };
        let mut passing_eval = |_order: &[String]| {
            Ok(TaskOrderEval {
                passed: true,
                output_hashes: BTreeMap::new(),
                excerpt: String::new(),
            })
        };
        let verified = verify_proof(None, None, &proof, Some(&mut passing_eval)).unwrap();
        assert_eq!(verified.verdict, ProofVerdict::Fixed);
        assert!(
            !verified.explanation.contains("Old stale failure explanation"),
            "stale explanation must be updated on FIXED single-witness proof: {}",
            verified.explanation
        );
        assert!(
            verified.explanation.contains("now PASSES"),
            "{}",
            verified.explanation
        );
    }

    #[test]
    fn verify_build_causal_proof_rejects_identical_and_mismatched_order_evidence() {
        use std::sync::atomic::AtomicUsize;
        let base_evidence = BuildCausalEvidence {
            project_dir: ".".to_string(),
            tasks: vec![":a".to_string(), ":b".to_string()],
            swapped_pair: (":a".to_string(), ":b".to_string()),
            pass_order: vec![":a".to_string(), ":b".to_string()],
            fail_order: vec![":b".to_string(), ":a".to_string()],
            second_fail_order: Vec::new(),
            pass_output_hashes: BTreeMap::new(),
            fail_output_hashes: BTreeMap::new(),
            divergent_output_paths: Vec::new(),
            kotlin_fix: String::new(),
            groovy_fix: String::new(),
            inputs_fix: String::new(),
            failure_excerpt: None,
            configuration_cache_enabled: None,
            ..Default::default()
        };
        let make_proof = |verdict: ProofVerdict, evidence: BuildCausalEvidence| CausalProof {
            schema_version: PROOF_SCHEMA_VERSION.to_string(),
            verdict,
            cause_kind: "task_order_conflict".to_string(),
            common_prefix_steps: 0,
            minimal_diff_size: 1,
            pivot: None,
            flipped_order: None,
            minimal_events_diff: Vec::new(),
            pass_twin: None,
            fail_twin: None,
            necessity_proven: true,
            sufficiency_proven: true,
            verification: ProofVerification::default(),
            explanation: "critical swap :a <-> :b".to_string(),
            original_run_id: None,
            target: Some(":a,:b".to_string()),
            seed: None,
            factor: None,
            build_evidence: Some(evidence),
            probes_executed: 2,
            outcome_breakdown: OutcomeBreakdown::default(),
            snapshot_stats: None,
            replay_target: None,
            replay_config: None,
            signature_matched: None,
        };

        // Case A: identical passOrder and failOrder must NOT run witnesses or return FIXED.
        let mut identical = base_evidence.clone();
        identical.fail_order = identical.pass_order.clone();
        // Case B: passOrder/failOrder differ at an adjacent swap, but NOT matching swappedPair.
        let mut mismatched_pair = base_evidence.clone();
        mismatched_pair.pass_order = vec![":a".to_string(), ":b".to_string(), ":c".to_string()];
        mismatched_pair.fail_order = vec![":a".to_string(), ":c".to_string(), ":b".to_string()];
        // Case C: non-adjacent / multi-step permutation.
        let mut non_adjacent = base_evidence.clone();
        non_adjacent.pass_order = vec![":a".to_string(), ":c".to_string(), ":b".to_string()];
        non_adjacent.fail_order = vec![":b".to_string(), ":a".to_string(), ":c".to_string()];
        // Case D: empty swappedPair.
        let mut empty_pair = base_evidence.clone();
        empty_pair.swapped_pair = (String::new(), String::new());
        // Case E: wiped passOrder on FIXED proof while swappedPair is present.
        let mut wiped_pass = base_evidence.clone();
        wiped_pass.pass_order.clear();

        for (verdict, bad) in [
            (ProofVerdict::ProvenBuildCausal, identical.clone()),
            (ProofVerdict::Fixed, identical),
            (ProofVerdict::ProvenBuildCausal, mismatched_pair),
            (ProofVerdict::ProvenBuildCausal, non_adjacent),
            (ProofVerdict::ProvenBuildCausal, empty_pair),
            (ProofVerdict::Fixed, wiped_pass),
        ] {
            let calls = Arc::new(AtomicUsize::new(0));
            let calls_ref = Arc::clone(&calls);
            let mut witness_eval = move |_order: &[String]| {
                calls_ref.fetch_add(1, Ordering::Relaxed);
                Ok(TaskOrderEval {
                    passed: true,
                    output_hashes: BTreeMap::new(),
                    excerpt: String::new(),
                })
            };
            let out =
                verify_proof(None, None, &make_proof(verdict, bad), Some(&mut witness_eval))
                    .unwrap();
            assert_eq!(out.verdict, ProofVerdict::Inconclusive);
            assert_eq!(out.cause_kind, "inconsistent_build_evidence");
            assert_eq!(out.probes_executed, 0);
            assert_eq!(calls.load(Ordering::Relaxed), 0);
        }

        // Valid adjacent swap matching swappedPair runs both witnesses and returns FIXED when passing.
        let valid_calls = Arc::new(AtomicUsize::new(0));
        let valid_calls_ref = Arc::clone(&valid_calls);
        let mut valid_eval = move |_order: &[String]| {
            valid_calls_ref.fetch_add(1, Ordering::Relaxed);
            Ok(TaskOrderEval {
                passed: true,
                output_hashes: BTreeMap::new(),
                excerpt: String::new(),
            })
        };
        let fixed = verify_proof(
            None,
            None,
            &make_proof(ProofVerdict::ProvenBuildCausal, base_evidence),
            Some(&mut valid_eval),
        )
        .unwrap();
        assert_eq!(fixed.verdict, ProofVerdict::Fixed);
        assert_eq!(fixed.probes_executed, 2);
        assert_eq!(valid_calls.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn n_rust_06_build_proof_rejects_different_output_divergence_during_confirmation() {
        let s = |xs: &[&str]| xs.iter().map(|v| (*v).to_string()).collect::<Vec<_>>();
        let cfg = ProveBuildConfig {
            project_dir: "/tmp/proj".into(),
            tasks: s(&[":gen", ":use"]),
            output_files: s(&["build/a.jar", "build/b.jar"]),
            ..Default::default()
        };
        let mut clean = BTreeMap::new();
        clean.insert("build/a.jar".to_string(), "sha256:aaa".to_string());
        clean.insert("build/b.jar".to_string(), "sha256:bbb".to_string());
        let mut dirty_a = clean.clone();
        dirty_a.insert("build/a.jar".to_string(), "sha256:dirty_a".to_string());
        let mut dirty_b = clean.clone();
        dirty_b.insert("build/b.jar".to_string(), "sha256:dirty_b".to_string());

        // Discovery (`eval`) finds divergence on `build/a.jar`, while confirmation (`verify`)
        // diverges on `build/b.jar` instead -> must NOT certify ProvenBuildCausal.
        let mut discover_eval = |order: &[String]| -> Result<TaskOrderEval> {
            let ok = order == [":gen", ":use"];
            Ok(TaskOrderEval {
                passed: true,
                output_hashes: if ok { clean.clone() } else { dirty_a.clone() },
                excerpt: String::new(),
            })
        };
        let mut verify_wrong_path = |order: &[String]| -> Result<TaskOrderEval> {
            let ok = order == [":gen", ":use"];
            Ok(TaskOrderEval {
                passed: true,
                output_hashes: if ok { clean.clone() } else { dirty_b.clone() },
                excerpt: String::new(),
            })
        };
        let rejected = prove_build_causation_with_eval_and_verify(
            &s(&[":gen", ":use"]),
            &s(&[":use", ":gen"]),
            &cfg,
            &mut discover_eval,
            &mut verify_wrong_path,
        )
        .unwrap();
        assert_eq!(rejected.verdict, ProofVerdict::Inconclusive);
        assert_eq!(rejected.cause_kind, "different_failures");
        assert!(rejected.explanation.contains("build/b.jar"), "{}", rejected.explanation);
        assert!(rejected.explanation.contains("build/a.jar"), "{}", rejected.explanation);

        // When confirmation diverges on the same discovered path (`build/a.jar`), proof succeeds.
        let mut verify_same_path = |order: &[String]| -> Result<TaskOrderEval> {
            let ok = order == [":gen", ":use"];
            Ok(TaskOrderEval {
                passed: true,
                output_hashes: if ok { clean.clone() } else { dirty_a.clone() },
                excerpt: String::new(),
            })
        };
        let proven = prove_build_causation_with_eval_and_verify(
            &s(&[":gen", ":use"]),
            &s(&[":use", ":gen"]),
            &cfg,
            &mut discover_eval,
            &mut verify_same_path,
        )
        .unwrap();
        assert_eq!(proven.verdict, ProofVerdict::ProvenBuildCausal);
        assert_eq!(
            proven.build_evidence.as_ref().unwrap().divergent_output_paths,
            vec!["build/a.jar".to_string()]
        );
    }

    #[test]
    fn o_rust_05_silent_build_failure_cannot_be_confirmed_by_passing_output_divergence() {
        let s = |xs: &[&str]| xs.iter().map(|v| (*v).to_string()).collect::<Vec<_>>();
        let cfg = ProveBuildConfig {
            project_dir: "/tmp/proj".into(),
            tasks: s(&[":gen", ":use"]),
            output_files: s(&["build/a.jar"]),
            ..Default::default()
        };
        let mut clean = BTreeMap::new();
        clean.insert("build/a.jar".to_string(), "sha256:aaa".to_string());
        let mut dirty = BTreeMap::new();
        dirty.insert("build/a.jar".to_string(), "sha256:bbb".to_string());

        // Discovery (`eval`) reports a silent build failure (`passed == false`, empty excerpt).
        let mut discover_silent_fail = |order: &[String]| -> Result<TaskOrderEval> {
            let ok = order == [":gen", ":use"];
            Ok(TaskOrderEval {
                passed: ok,
                output_hashes: if ok { clean.clone() } else { BTreeMap::new() },
                excerpt: String::new(),
            })
        };
        // Confirmation (`verify`) passes with output-hash divergence instead of failing.
        let mut verify_passing_div = |order: &[String]| -> Result<TaskOrderEval> {
            let ok = order == [":gen", ":use"];
            Ok(TaskOrderEval {
                passed: true,
                output_hashes: if ok { clean.clone() } else { dirty.clone() },
                excerpt: String::new(),
            })
        };

        let rejected = prove_build_causation_with_eval_and_verify(
            &s(&[":gen", ":use"]),
            &s(&[":use", ":gen"]),
            &cfg,
            &mut discover_silent_fail,
            &mut verify_passing_div,
        )
        .unwrap();
        assert_eq!(rejected.verdict, ProofVerdict::Inconclusive);
        assert_eq!(rejected.cause_kind, "different_failures");

        // Converse: discovery is OutputDivergence while confirmation fails (`passed == false`).
        let mut discover_div = |order: &[String]| -> Result<TaskOrderEval> {
            let ok = order == [":gen", ":use"];
            Ok(TaskOrderEval {
                passed: true,
                output_hashes: if ok { clean.clone() } else { dirty.clone() },
                excerpt: String::new(),
            })
        };
        let mut verify_fail = |order: &[String]| -> Result<TaskOrderEval> {
            let ok = order == [":gen", ":use"];
            Ok(TaskOrderEval {
                passed: ok,
                output_hashes: if ok { clean.clone() } else { dirty.clone() },
                excerpt: if ok {
                    String::new()
                } else {
                    "Task :use FAILED".to_string()
                },
            })
        };
        let rejected_converse = prove_build_causation_with_eval_and_verify(
            &s(&[":gen", ":use"]),
            &s(&[":use", ":gen"]),
            &cfg,
            &mut discover_div,
            &mut verify_fail,
        )
        .unwrap();
        assert_eq!(rejected_converse.verdict, ProofVerdict::Inconclusive);
        assert_eq!(rejected_converse.cause_kind, "different_failures");
    }

    #[test]
    fn q_rust_03_prove_and_verify_reject_boilerplate_only_gradle_failure_tails() {
        let s = |xs: &[&str]| xs.iter().map(|v| (*v).to_string()).collect::<Vec<_>>();
        let cfg = ProveBuildConfig {
            project_dir: "/tmp/proj".to_string(),
            tasks: s(&[":gen", ":use"]),
            ..Default::default()
        };
        let tail_a = "FAILURE: Build failed with an exception.\n\n* Try:\n> Run with --stacktrace option to get the stack trace.\n> Get more help at https://help.gradle.org.\n\nBUILD FAILED in 3s";
        let tail_b = "* Try:\n> Run with --stacktrace option to get the stack trace.\n> Run with --info or --debug option to get more log output.\n> Get more help at https://help.gradle.org.\n\nBUILD FAILED in 8s";

        // 1. Two distinct failing task orders with boilerplate-only tails -> Inconclusive, never ProvenDeterministic.
        let det_boilerplate = prove_build_causation_with_eval(
            &s(&[":gen", ":use"]),
            &s(&[":use", ":gen"]),
            &cfg,
            |order| {
                let excerpt = if order.first().map(String::as_str) == Some(":gen") {
                    tail_a
                } else {
                    tail_b
                };
                Ok(TaskOrderEval {
                    passed: false,
                    output_hashes: BTreeMap::new(),
                    excerpt: excerpt.to_string(),
                })
            },
        )
        .unwrap();
        assert_eq!(det_boilerplate.verdict, ProofVerdict::Inconclusive);

        // 2. Critical swap failing with boilerplate-only tails -> Inconclusive, never ProvenBuildCausal.
        let swap_boilerplate = prove_build_causation_with_eval(
            &s(&[":gen", ":use"]),
            &s(&[":use", ":gen"]),
            &cfg,
            |order| {
                let ok = order == [":gen", ":use"];
                Ok(TaskOrderEval {
                    passed: ok,
                    output_hashes: BTreeMap::new(),
                    excerpt: if ok {
                        String::new()
                    } else {
                        tail_a.to_string()
                    },
                })
            },
        )
        .unwrap();
        assert_eq!(swap_boilerplate.verdict, ProofVerdict::Inconclusive);

        // 3. verify_proof rejects stored boilerplate-only failure_excerpt on ProvenDeterministic and ProvenBuildCausal.
        let mut det_proof = build_inconclusive_proof(
            "deterministic_build_failure",
            "Failed deterministically.".to_string(),
            None,
            Some(":gen :use".to_string()),
            None,
            2,
        );
        det_proof.verdict = ProofVerdict::ProvenDeterministic;
        det_proof.build_evidence = Some(BuildCausalEvidence {
            project_dir: "/tmp/proj".to_string(),
            tasks: s(&[":gen", ":use"]),
            fail_order: s(&[":use", ":gen"]),
            second_fail_order: s(&[":gen", ":use"]),
            failure_excerpt: Some(tail_a.to_string()),
            ..Default::default()
        });
        let mut eval_boilerplate = |_order: &[String]| -> Result<TaskOrderEval> {
            Ok(TaskOrderEval {
                passed: false,
                output_hashes: BTreeMap::new(),
                excerpt: tail_b.to_string(),
            })
        };
        let verified_det2 =
            verify_proof(None, None, &det_proof, Some(&mut eval_boilerplate)).unwrap();
        assert_eq!(verified_det2.verdict, ProofVerdict::Inconclusive);
        assert_eq!(verified_det2.cause_kind, "verification_unexpected_failure");

        // Legacy 1-order deterministic proof with failure_excerpt=None and boilerplate eval -> Inconclusive.
        let mut det_legacy = det_proof.clone();
        let ev = det_legacy.build_evidence.as_mut().unwrap();
        ev.second_fail_order.clear();
        ev.failure_excerpt = None;
        let verified_det1 =
            verify_proof(None, None, &det_legacy, Some(&mut eval_boilerplate)).unwrap();
        assert_eq!(verified_det1.verdict, ProofVerdict::Inconclusive);
        assert_eq!(verified_det1.cause_kind, "verification_unexpected_failure");

        let mut causal_proof = make_build_causal_proof_with_outputs("/tmp/proj", "build/out.txt");
        causal_proof.build_evidence.as_mut().unwrap().failure_excerpt = Some(tail_a.to_string());
        let mut eval_causal_boilerplate = |order: &[String]| -> Result<TaskOrderEval> {
            let mut hashes = BTreeMap::new();
            hashes.insert("build/out.txt".to_string(), "sha256:aaa".to_string());
            let pass = order == [":gen", ":use"];
            Ok(TaskOrderEval {
                passed: pass,
                output_hashes: hashes,
                excerpt: if pass {
                    String::new()
                } else {
                    tail_b.to_string()
                },
            })
        };
        let verified_causal =
            verify_proof(None, None, &causal_proof, Some(&mut eval_causal_boilerplate)).unwrap();
        assert_eq!(verified_causal.verdict, ProofVerdict::Inconclusive);
        assert_eq!(verified_causal.cause_kind, "verification_unexpected_failure");

        // Also reject ProvenBuildCausal when stored failure_excerpt is None, no hash divergence,
        // and re-evaluation fails with only boilerplate.
        let mut causal_no_excerpt = causal_proof;
        let cev = causal_no_excerpt.build_evidence.as_mut().unwrap();
        cev.failure_excerpt = None;
        cev.pass_output_hashes.clear();
        cev.fail_output_hashes.clear();
        cev.divergent_output_paths.clear();
        let verified_causal_no_excerpt = verify_proof(
            None,
            None,
            &causal_no_excerpt,
            Some(&mut eval_causal_boilerplate),
        )
        .unwrap();
        assert_eq!(verified_causal_no_excerpt.verdict, ProofVerdict::Inconclusive);
        assert_eq!(
            verified_causal_no_excerpt.cause_kind,
            "verification_unexpected_failure"
        );
    }

    #[test]
    fn s_rust_04_verify_build_deterministic_proof_rejects_empty_fail_order() {
        use std::sync::atomic::AtomicUsize;

        let make_det_proof = |verdict: ProofVerdict, cause_kind: &str, fail_order: Vec<String>, second_fail_order: Vec<String>| CausalProof {
            schema_version: PROOF_SCHEMA_VERSION.to_string(),
            verdict,
            cause_kind: cause_kind.to_string(),
            common_prefix_steps: 0,
            minimal_diff_size: 0,
            pivot: None,
            flipped_order: None,
            minimal_events_diff: Vec::new(),
            pass_twin: None,
            fail_twin: None,
            necessity_proven: true,
            sufficiency_proven: true,
            verification: ProofVerification::default(),
            explanation: "deterministic build failure".to_string(),
            original_run_id: None,
            target: Some(":a :b".to_string()),
            seed: None,
            factor: None,
            build_evidence: Some(BuildCausalEvidence {
                project_dir: ".".to_string(),
                tasks: vec![":a".to_string(), ":b".to_string()],
                swapped_pair: (String::new(), String::new()),
                pass_order: Vec::new(),
                fail_order,
                second_fail_order,
                pass_output_hashes: BTreeMap::new(),
                fail_output_hashes: BTreeMap::new(),
                divergent_output_paths: Vec::new(),
                kotlin_fix: String::new(),
                groovy_fix: String::new(),
                inputs_fix: String::new(),
                failure_excerpt: Some("Task :a FAILED".to_string()),
                configuration_cache_enabled: None,
                ..Default::default()
            }),
            probes_executed: 2,
            outcome_breakdown: OutcomeBreakdown::default(),
            snapshot_stats: None,
            replay_target: None,
            replay_config: None,
            signature_matched: None,
        };

        for (verdict, cause_kind, fail_order, second_fail_order) in [
            (ProofVerdict::ProvenDeterministic, "deterministic_build_failure", Vec::new(), Vec::new()),
            (ProofVerdict::Fixed, "fixed", Vec::new(), Vec::new()),
            (ProofVerdict::Inconclusive, "still_failing", Vec::new(), Vec::new()),
            (ProofVerdict::ProvenDeterministic, "deterministic_build_failure", vec!["".to_string()], Vec::new()),
            (ProofVerdict::ProvenDeterministic, "deterministic_build_failure", vec![":a".to_string()], vec!["  ".to_string()]),
        ] {
            let calls = Arc::new(AtomicUsize::new(0));
            let calls_ref = Arc::clone(&calls);
            let mut witness_eval = move |_order: &[String]| {
                calls_ref.fetch_add(1, Ordering::Relaxed);
                Ok(TaskOrderEval {
                    passed: true,
                    output_hashes: BTreeMap::new(),
                    excerpt: String::new(),
                })
            };
            let out = verify_proof(
                None,
                None,
                &make_det_proof(verdict, cause_kind, fail_order, second_fail_order),
                Some(&mut witness_eval),
            )
            .unwrap();
            assert_eq!(out.verdict, ProofVerdict::Inconclusive);
            assert_eq!(out.cause_kind, "inconsistent_build_evidence");
            assert_eq!(out.probes_executed, 0);
            assert_eq!(calls.load(Ordering::Relaxed), 0);
        }
    }

    #[cfg(unix)]
    #[test]
    fn ah_rust_10_prove_build_and_verify_treat_signal_terminated_gradle_as_inconclusive() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempdir().unwrap();
        let proj = tmp.path();
        fs::write(proj.join("settings.gradle"), "rootProject.name = 'sig'\n").unwrap();
        fs::write(proj.join("build.gradle"), "plugins { id 'base' }\n").unwrap();
        let gradlew = proj.join("gradlew");
        fs::write(
            &gradlew,
            "#!/bin/sh\necho \"FAILURE: Build failed with an exception.\" >&2\nkill -9 $$\n",
        )
        .unwrap();
        fs::set_permissions(&gradlew, fs::Permissions::from_mode(0o755)).unwrap();

        let cfg = ProveBuildConfig {
            project_dir: proj.display().to_string(),
            tasks: vec![":gen".to_string(), ":use".to_string()],
            passing_order: Some(vec![":gen".to_string(), ":use".to_string()]),
            failing_order: Some(vec![":use".to_string(), ":gen".to_string()]),
            ..Default::default()
        };
        let proof = prove_build_causation(&cfg).unwrap();
        assert_eq!(proof.verdict, ProofVerdict::Inconclusive);
        assert_eq!(proof.cause_kind, "interrupted_by_signal");
        assert!(proof.build_evidence.is_none());

        // Confirmation failure via signal after bisection returned `both_orders_failed` must
        // ALSO yield Inconclusive (`interrupted_by_signal`), never ProvenDeterministic.
        let calls = std::cell::Cell::new(0usize);
        let proof_confirm = prove_build_causation_with_eval_verify_and_cc(
            &[":gen".to_string(), ":use".to_string()],
            &[":use".to_string(), ":gen".to_string()],
            &cfg,
            |_ord| {
                Ok(TaskOrderEval {
                    passed: false,
                    output_hashes: BTreeMap::new(),
                    excerpt: "Execution failed for task ':gen': fail".to_string(),
                })
            },
            |ord| {
                calls.set(calls.get() + 1);
                if calls.get() == 2 {
                    return Err(GradleSignalTerminated {
                        tasks: ord.to_vec(),
                        signal: Some(15),
                        excerpt: String::new(),
                    }
                    .into());
                }
                Ok(TaskOrderEval {
                    passed: false,
                    output_hashes: BTreeMap::new(),
                    excerpt: "Execution failed for task ':gen': fail".to_string(),
                })
            },
            &|| None,
        )
        .unwrap();
        assert_eq!(proof_confirm.verdict, ProofVerdict::Inconclusive);
        assert_eq!(proof_confirm.cause_kind, "interrupted_by_signal");
        assert!(proof_confirm.build_evidence.is_none());

        // `verify_proof` against a stored build proof when Gradle dies by signal must yield
        // Inconclusive (`interrupted_by_signal`), never `Fixed` or `Refuted`.
        let stored_proof = CausalProof {
            schema_version: PROOF_SCHEMA_VERSION.to_string(),
            verdict: ProofVerdict::ProvenBuildCausal,
            cause_kind: "single_adjacent_task_swap".to_string(),
            common_prefix_steps: 0,
            minimal_diff_size: 1,
            pivot: None,
            flipped_order: None,
            minimal_events_diff: Vec::new(),
            pass_twin: None,
            fail_twin: None,
            necessity_proven: true,
            sufficiency_proven: true,
            verification: ProofVerification::default(),
            explanation: "stored".to_string(),
            original_run_id: None,
            target: Some(":gen :use".to_string()),
            seed: None,
            factor: None,
            build_evidence: Some(BuildCausalEvidence {
                project_dir: proj.display().to_string(),
                tasks: vec![":gen".to_string(), ":use".to_string()],
                pass_order: vec![":gen".to_string(), ":use".to_string()],
                fail_order: vec![":use".to_string(), ":gen".to_string()],
                second_fail_order: Vec::new(),
                swapped_pair: (":gen".to_string(), ":use".to_string()),
                ..Default::default()
            }),
            probes_executed: 2,
            outcome_breakdown: OutcomeBreakdown::default(),
            snapshot_stats: None,
            replay_target: None,
            replay_config: None,
            signature_matched: None,
        };
        let verified = verify_proof(None, None, &stored_proof, None).unwrap();
        assert_eq!(verified.verdict, ProofVerdict::Inconclusive);
        assert_eq!(verified.cause_kind, "interrupted_by_signal");
    }

    #[test]
    fn ah_rust_11_prove_auto_accumulates_outcome_breakdown_across_phases_counting_original_once() {
        let tmp = tempdir().unwrap();
        let store = RunStore::new(tmp.path().join("store"));

        // Original failing run has BOTH an active perturbation (`clock_chaos=true`) AND a
        // non-default env factor (`virtual_cpus=4`), neither explaining the failure alone, while
        // schedule replay/fork proves `ProvenCausal` at step 3 (`T1` before `T0`).
        let events = vec![
            make_event(0, "T0", EventKind::RunStart, "start", "", "seed=7"),
            make_event(1, "T0", EventKind::ThreadCreate, "thread.start", "race.py:5", "T1"),
            make_event(2, "T0", EventKind::Step, "prep", "race.py:8", ""),
            CanonicalEvent {
                step: 3,
                t: 3000,
                tid: "T0".to_string(),
                kind: EventKind::MemRead,
                op: "read".to_string(),
                loc: "race.py:12".to_string(),
                res: "shared_x".to_string(),
                detail: "wrong".to_string(),
            },
            CanonicalEvent {
                step: 4,
                t: 4000,
                tid: "T1".to_string(),
                kind: EventKind::MemWrite,
                op: "write".to_string(),
                loc: "race.py:21".to_string(),
                res: "shared_x".to_string(),
                detail: "wrong".to_string(),
            },
        ];
        let sched = Schedule::new(
            7,
            vec![
                ScheduleStep {
                    thread_id: 0,
                    kind: DecisionKind::Run,
                    clock_advance_ns: None,
                },
                ScheduleStep {
                    thread_id: 0,
                    kind: DecisionKind::Run,
                    clock_advance_ns: None,
                },
                ScheduleStep {
                    thread_id: 0,
                    kind: DecisionKind::Run,
                    clock_advance_ns: None,
                },
                ScheduleStep {
                    thread_id: 1,
                    kind: DecisionKind::Run,
                    clock_advance_ns: None,
                },
            ],
        );
        let run_dir = write_mock_run(
            &store,
            "auto_multi_fail",
            RunStatus::Fail,
            4,
            &events,
            Some(&sched),
            Some(true),
        );
        let (mut fail_rec, _) = store.read_run_record("auto_multi_fail").unwrap();
        fail_rec.perturbations = PerturbationConfig {
            clock_chaos: true,
            ..Default::default()
        };
        fail_rec.virtual_cpus = 4;
        fail_rec.failure = Some(FailureInfo {
            kind: "assertion".to_string(),
            message: "race lost".to_string(),
            step: Some(4),
            thread: Some("T0".to_string()),
            location: None,
            deadlock: None,
            divergence: None,
        });
        store.write_run_record(&run_dir, &fail_rec).unwrap();
        let bp_file = BranchPointsFile {
            schema_version: BRANCH_POINTS_SCHEMA_VERSION.to_string(),
            total_branch_points: Some(1),
            truncated: Some(false),
            points: vec![BranchPoint {
                step: 3,
                chosen_tid: 0,
                alternatives: vec![1],
                loc: "race.py:8".to_string(),
                op: "prep".to_string(),
            }],
        };
        fs::write(
            run_dir.join("branch_points.json"),
            serde_json::to_string(&bp_file).unwrap(),
        )
        .unwrap();

        struct MultiPhaseScheduleMock;
        impl WorkerAdapter for MultiPhaseScheduleMock {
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
forced_step = cfg.get("forcedStep")
forced_tid = cfg.get("forcedTid")

def emit(evs):
    with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
        for ev in evs:
            out.write(json.dumps(ev, separators=(",", ":")) + "\n")

def write_sched(tids):
    data = bytearray(b"RWND")
    data += (1).to_bytes(2, "little")
    data += (0).to_bytes(2, "little")
    data += int(cfg["seed"]).to_bytes(8, "little")
    for tid in tids:
        data.append(tid & 0x7F)
        data.append(0)
    with open(os.path.join(run_dir, "schedule.bin"), "wb") as f:
        f.write(data)

if mode == "replay":
    with open(cfg["parentEventsPath"], "r") as pf:
        lines = [json.loads(line) for line in pf if line.strip()]
    has_fail = any(ev.get("detail") == "wrong" for ev in lines)
    emit(lines)
    status = "fail" if has_fail else "pass"
    res = {"status": status, "exitCode": 0 if status == "pass" else 1, "steps": len(lines)-1, "virtualTimeNs": 4000,
           "failure": None if status == "pass" else {"kind": "assertion", "message": "race lost", "step": 4}}
else:
    chose_t1 = (forced_step == 3 and forced_tid == 1)
    evs = [
        {"step": 0, "t": 0, "tid": "T0", "kind": "RUN_START", "op": "start", "loc": "", "res": "", "detail": "seed=7"},
        {"step": 1, "t": 1000, "tid": "T0", "kind": "THREAD_CREATE", "op": "thread.start", "loc": "race.py:5", "res": "T1", "detail": ""},
        {"step": 2, "t": 2000, "tid": "T0", "kind": "STEP", "op": "prep", "loc": "race.py:8", "res": "", "detail": ""},
    ]
    if chose_t1:
        evs.append({"step": 3, "t": 3000, "tid": "T1", "kind": "MEM_WRITE", "op": "write", "loc": "race.py:21", "res": "shared_x", "detail": "ok"})
        evs.append({"step": 4, "t": 4000, "tid": "T0", "kind": "MEM_READ", "op": "read", "loc": "race.py:12", "res": "shared_x", "detail": "ok"})
        write_sched([0, 0, 1, 0])
    else:
        evs.append({"step": 3, "t": 3000, "tid": "T0", "kind": "MEM_READ", "op": "read", "loc": "race.py:12", "res": "shared_x", "detail": "wrong"})
        evs.append({"step": 4, "t": 4000, "tid": "T1", "kind": "MEM_WRITE", "op": "write", "loc": "race.py:21", "res": "shared_x", "detail": "wrong"})
        write_sched([0, 0, 0, 1])
    emit(evs)
    if cfg.get("recordBranchPoints") or not chose_t1:
        bp = {"step": 3, "chosenTid": 1 if chose_t1 else 0, "alternatives": [0 if chose_t1 else 1], "loc": "race.py:8", "op": "prep"}
        with open(os.path.join(run_dir, "branch_points.json"), "w") as out:
            json.dump({"schemaVersion": "rewind-branch-points/v1", "runId": cfg.get("runId"), "totalBranchPoints": 1, "truncated": False, "branchPoints": [bp]}, out)
    res = {"status": "pass" if chose_t1 else "fail", "exitCode": 0 if chose_t1 else 1, "steps": 4, "virtualTimeNs": 4000,
           "failure": None if chose_t1 else {"kind": "assertion", "message": "race lost", "step": 4}}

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

        let cfg = ProveConfig {
            max_probes: 32,
            no_warm_pool: true,
            ..Default::default()
        };
        let proof = prove_auto(&store, &MultiPhaseScheduleMock, &fail_rec.run_id, &cfg).unwrap();
        assert_eq!(proof.verdict, ProofVerdict::ProvenCausal);
        // Phase 1 (perturbation) and Phase 2 (env) each fail to prove after running failing
        // probes; Phase 3 (schedule) executes replay + fork pass/fail probes. All phase breakdowns
        // must be accumulated while counting `auto_multi_fail` once!
        assert!(proof.probes_executed >= 4, "{proof:?}");
        assert_eq!(
            proof.outcome_breakdown.total_runs(),
            1 + proof.probes_executed,
            "breakdown {:?} must equal 1 original + {} probes across all executed phases",
            proof.outcome_breakdown,
            proof.probes_executed
        );
        assert!(
            proof.outcome_breakdown.target_failure >= 4,
            "expected phase 1 + phase 2 failing probes retained in breakdown: {:?}",
            proof.outcome_breakdown
        );
        assert!(proof.outcome_breakdown.target_pass >= 1);

        let disk_raw = fs::read_to_string(run_dir.join("proof.json")).unwrap();
        let disk_proof: CausalProof = serde_json::from_str(&disk_raw).unwrap();
        assert_eq!(disk_proof.outcome_breakdown, proof.outcome_breakdown);
        assert_eq!(disk_proof.probes_executed, proof.probes_executed);
    }
}
