use crate::evidence::FailureFingerprint;
use crate::runner::{
    create_warm_pool_with_options, execute_run_with_optional_warm_pool, RunMode, RunRequest,
    WorkerAdapter,
};
use crate::schedule::{Schedule, ScheduleStep};
use crate::schema::{
    classify_outcome, FailureInfo, LocationInfo, OutcomeClass, RunRecord, RunStatus, StrategyKind,
    DEFAULT_LOCALE, DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS,
};
use crate::store::RunStore;
use crate::warm_worker::WarmWorkerPool;
use anyhow::{bail, Context, Result};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

static SCRATCH_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextSwitchPoint {
    pub step: u64,
    pub from_tid: String,
    pub to_tid: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleBlock {
    pub thread_id: u32,
    pub start: usize,
    pub end: usize,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MinimizeConfig {
    pub max_runs: usize,
    pub target_kind: String,
    pub preempt_on: String,
    pub unmanaged_block_ms: u64,
    pub debug: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jobs: Option<usize>,
    #[serde(default)]
    pub snapshot: crate::snapshot::SnapshotRunConfig,
    #[serde(default)]
    pub no_warm_pool: bool,
}

impl Default for MinimizeConfig {
    fn default() -> Self {
        Self {
            max_runs: 50,
            target_kind: String::new(),
            preempt_on: String::new(),
            unmanaged_block_ms: 2000,
            debug: false,
            jobs: None,
            snapshot: crate::snapshot::SnapshotRunConfig::default(),
            no_warm_pool: false,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MinimizeReport {
    pub status: String,
    pub original_run_id: String,
    pub minimized_run_id: String,
    pub original_switches: usize,
    pub minimized_switches: usize,
    pub original_steps: u64,
    pub minimized_steps: u64,
    pub runs_executed: usize,
    pub cache_hits: usize,
    pub truncated_by_budget: bool,
    pub original_switch_points: Vec<ContextSwitchPoint>,
    pub minimal_switch_points: Vec<ContextSwitchPoint>,
}

/// Count adjacent steps where `thread_id` changes.
pub fn count_context_switches(steps: &[ScheduleStep]) -> usize {
    if steps.len() <= 1 {
        return 0;
    }
    steps
        .windows(2)
        .filter(|w| w[0].thread_id != w[1].thread_id)
        .count()
}

/// Extract 1-based context switch points from a schedule.
pub fn extract_switch_points(steps: &[ScheduleStep]) -> Vec<ContextSwitchPoint> {
    let mut points = Vec::new();
    for i in 1..steps.len() {
        if steps[i].thread_id != steps[i - 1].thread_id {
            points.push(ContextSwitchPoint {
                step: (i + 1) as u64,
                from_tid: format!("T{}", steps[i - 1].thread_id),
                to_tid: format!("T{}", steps[i].thread_id),
            });
        }
    }
    points
}

/// Partition steps into maximal contiguous blocks sharing the same `thread_id`.
pub fn partition_thread_blocks(steps: &[ScheduleStep]) -> Vec<ScheduleBlock> {
    if steps.is_empty() {
        return Vec::new();
    }
    let mut blocks = Vec::new();
    let mut start = 0usize;
    let mut current_tid = steps[0].thread_id;
    for (i, step) in steps.iter().enumerate().skip(1) {
        if step.thread_id != current_tid {
            blocks.push(ScheduleBlock {
                thread_id: current_tid,
                start,
                end: i,
            });
            start = i;
            current_tid = step.thread_id;
        }
    }
    blocks.push(ScheduleBlock {
        thread_id: current_tid,
        start,
        end: steps.len(),
    });
    blocks
}

fn is_exception_simple_name(name: &str) -> bool {
    let Some(first) = name.chars().next() else {
        return false;
    };
    if !first.is_ascii_uppercase() {
        return false;
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
    {
        return false;
    }
    const SUFFIXES: &[&str] = &[
        "Error",
        "Exception",
        "Throwable",
        "Failure",
        "Fault",
        "Interrupt",
        "Violation",
    ];
    SUFFIXES.iter().any(|s| name.ends_with(s))
}

fn is_valid_dotted_type(tok: &str) -> bool {
    if tok.is_empty() {
        return false;
    }
    let mut last = "";
    for seg in tok.split('.') {
        if seg.is_empty() {
            return false;
        }
        let mut chars = seg.chars();
        let Some(c0) = chars.next() else {
            return false;
        };
        if !(c0.is_ascii_alphabetic() || c0 == '_') {
            return false;
        }
        if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$') {
            return false;
        }
        last = seg;
    }
    last.chars().next().is_some_and(|c| c.is_ascii_uppercase())
}

fn is_exception_class_token(tok: &str, allow_any_qualified: bool) -> bool {
    if !is_valid_dotted_type(tok) {
        return false;
    }
    let simple = tok.rsplit('.').next().unwrap_or(tok);
    if is_exception_simple_name(simple) {
        return true;
    }
    allow_any_qualified && tok.contains('.')
}

/// Extract a Java/Python exception class name from a failure message if present
/// (e.g. `java.lang.AssertionError`, `NullPointerException`, `AssertionError`, `ValueError`).
pub(crate) fn extract_exception_class(message: &str) -> Option<String> {
    let first_line = message.lines().map(str::trim).find(|l| !l.is_empty())?;
    if let Some((head, _)) = first_line.split_once(':') {
        let head = head.trim();
        if is_exception_class_token(head, true) {
            return Some(head.to_string());
        }
        for raw in head.split_whitespace().rev() {
            let tok = raw.trim_matches(|c: char| {
                !c.is_ascii_alphanumeric() && c != '.' && c != '_' && c != '$'
            });
            if is_exception_class_token(tok, false) {
                return Some(tok.to_string());
            }
        }
    } else if is_exception_class_token(first_line, true) {
        return Some(first_line.to_string());
    }
    for raw in first_line.split_whitespace() {
        let tok = raw.trim_matches(|c: char| {
            !c.is_ascii_alphanumeric() && c != '.' && c != '_' && c != '$'
        });
        if is_exception_class_token(tok, false) {
            return Some(tok.to_string());
        }
    }
    None
}

pub(crate) fn exception_classes_match(a: &str, b: &str) -> bool {
    if a.contains('.') && b.contains('.') {
        a.eq_ignore_ascii_case(b)
    } else {
        let sa = a.rsplit('.').next().unwrap_or(a);
        let sb = b.rsplit('.').next().unwrap_or(b);
        sa.eq_ignore_ascii_case(sb)
    }
}

fn normalized_location_key(loc: &LocationInfo) -> Option<(String, Option<u32>, Option<String>)> {
    let file = loc.file.trim().to_string();
    let function = loc
        .function
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if file.is_empty() && loc.line.is_none() && function.is_none() {
        return None;
    }
    Some((file, loc.line, function))
}

fn failure_locations_match(orig: &RunRecord, orig_f: &FailureInfo, cand: &RunRecord, cand_f: &FailureInfo) -> bool {
    let orig_loc = orig_f.location.as_ref().and_then(normalized_location_key);
    let cand_loc = cand_f.location.as_ref().and_then(normalized_location_key);
    match (orig_loc, cand_loc) {
        (Some(a), Some(b)) => {
            if a != b {
                return false;
            }
        }
        (Some(_), None) | (None, Some(_)) => return false,
        (None, None) => {}
    }

    if orig_f.location.is_none() && cand_f.location.is_none() {
        if let (Some(orig_fp), Some(cand_fp)) =
            (FailureFingerprint::of(orig), FailureFingerprint::of(cand))
        {
            if orig_fp.site != cand_fp.site {
                return false;
            }
        }
    }
    true
}

/// Verify that `cand`'s failure signature (kind, extracted exception class, and failure
/// location / `FailureFingerprint` site when present) matches `orig`.
pub(crate) fn failure_signature_matches(orig: &RunRecord, cand: &RunRecord) -> bool {
    let Some(orig_f) = orig.failure.as_ref() else {
        return true;
    };
    let Some(cand_f) = cand.failure.as_ref() else {
        return false;
    };
    let orig_kind = orig_f.kind.trim();
    let cand_kind = cand_f.kind.trim();
    if !orig_kind.is_empty()
        && !cand_kind.is_empty()
        && !orig_kind.eq_ignore_ascii_case(cand_kind)
    {
        return false;
    }
    if let (Some(orig_exc), Some(cand_exc)) = (
        extract_exception_class(&orig_f.message),
        extract_exception_class(&cand_f.message),
    ) {
        if !exception_classes_match(&orig_exc, &cand_exc) {
            return false;
        }
    }
    if !failure_locations_match(orig, orig_f, cand, cand_f) {
        return false;
    }
    true
}

fn is_reproduced_failure(orig: &RunRecord, cand: &RunRecord) -> bool {
    if orig.status == RunStatus::Divergence {
        return cand.status == RunStatus::Divergence;
    }
    if classify_outcome(cand) != OutcomeClass::TargetFailure {
        return false;
    }
    if orig.status.is_test_failure() && cand.status != orig.status {
        return false;
    }
    failure_signature_matches(orig, cand)
}

struct ScratchDir {
    path: PathBuf,
}

impl ScratchDir {
    fn new() -> Result<Self> {
        let pid = std::process::id();
        loop {
            let seq = SCRATCH_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("rewind-minimize-{pid}-{seq}"));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!("failed to create scratch directory {}", path.display())
                    });
                }
            }
        }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn encode_steps_key(steps: &[ScheduleStep]) -> Result<Vec<u8>> {
    Schedule::new(0, steps.to_vec()).encode()
}

struct PendingCandidate {
    index: usize,
    key: (Vec<u8>, u64),
    steps: Vec<ScheduleStep>,
}

struct WaveOutcome {
    index: usize,
    key: (Vec<u8>, u64),
    cand_record: RunRecord,
    reproduced: bool,
    cand_eval: Option<(PathBuf, Schedule, usize)>,
}

struct MinimizeEvaluator<'a> {
    store: &'a RunStore,
    adapter: &'a dyn WorkerAdapter,
    orig_record: &'a RunRecord,
    orig_sched_seed: u64,
    cfg: &'a MinimizeConfig,
    granularity: String,
    virtual_cpus: u32,
    timezone: String,
    locale: String,
    unmanaged_block_ms: u64,
    cache: HashMap<(Vec<u8>, u64), bool>,
    runs_executed: usize,
    cache_hits: usize,
    truncated_by_budget: bool,
    created_run_ids: Vec<String>,
    warm_pool: Option<WarmWorkerPool>,
    warm_run_seq: AtomicUsize,
}

impl<'a> MinimizeEvaluator<'a> {
    fn new(
        store: &'a RunStore,
        adapter: &'a dyn WorkerAdapter,
        orig_record: &'a RunRecord,
        orig_dir: &Path,
        orig_sched_seed: u64,
        cfg: &'a MinimizeConfig,
    ) -> Result<Self> {
        let granularity = if !orig_record.granularity.is_empty() {
            orig_record.granularity.clone()
        } else {
            "full".to_string()
        };
        let virtual_cpus = if orig_record.virtual_cpus == 0 {
            DEFAULT_VIRTUAL_CPUS
        } else {
            orig_record.virtual_cpus
        };
        let timezone = if orig_record.timezone.is_empty() {
            DEFAULT_TIMEZONE.to_string()
        } else {
            orig_record.timezone.clone()
        };
        let locale = if orig_record.locale.is_empty() {
            DEFAULT_LOCALE.to_string()
        } else {
            orig_record.locale.clone()
        };
        let unmanaged_block_ms = if cfg.unmanaged_block_ms == 0 {
            2000
        } else {
            cfg.unmanaged_block_ms
        };

        let mut eval = Self {
            store,
            adapter,
            orig_record,
            orig_sched_seed,
            cfg,
            granularity,
            virtual_cpus,
            timezone,
            locale,
            unmanaged_block_ms,
            cache: HashMap::new(),
            runs_executed: 0,
            cache_hits: 0,
            truncated_by_budget: false,
            created_run_ids: Vec::new(),
            warm_pool: None,
            warm_run_seq: AtomicUsize::new(0),
        };
        if cfg.max_runs > 1 {
            let sample_req = eval.build_fork_request(
                orig_record.run_id.clone(),
                orig_dir.to_path_buf(),
                0,
                orig_record.seed,
            );
            eval.warm_pool = create_warm_pool_with_options(
                adapter,
                &sample_req,
                cfg.max_runs,
                cfg.jobs,
                cfg.no_warm_pool,
                false,
            )?;
        }
        Ok(eval)
    }

    fn build_fork_request(
        &self,
        parent_run_id: String,
        parent_dir: PathBuf,
        from_step: u64,
        seed: u64,
    ) -> RunRequest {
        RunRequest {
            runtime: self.orig_record.runtime,
            target: self.orig_record.target.clone(),
            mode: RunMode::Fork {
                parent_run_id,
                parent_dir,
                from_step,
            },
            strategy: StrategyKind::Pct,
            seed,
            depth: 1,
            max_steps: self.orig_record.max_steps,
            timeout_virtual_ns: self.orig_record.timeout_virtual_ns,
            debug: self.cfg.debug,
            inputs_hash: self.orig_record.inputs_hash.clone(),
            runtime_version: self.orig_record.runtime_version.clone(),
            unmanaged_block_ms: self.unmanaged_block_ms,
            target_kind: self.cfg.target_kind.clone(),
            preempt_on: self.cfg.preempt_on.clone(),
            detect_external_io: self.orig_record.detect_external_io,
            fail_on_external_io: self.orig_record.fail_on_external_io,
            fault_inject: self.orig_record.fault_inject.clone(),
            granularity: self.granularity.clone(),
            virtual_cpus: self.virtual_cpus,
            timezone: self.timezone.clone(),
            locale: self.locale.clone(),
            perturbations: self.orig_record.perturbations.clone(),
            pct_horizon: None,
            conflict_sites: Vec::new(),
            first_concurrent_step: None,
            last_concurrent_step: None,
            pass_fast: false,
            no_cache: false,
            wall_timeout_ms: crate::schema::DEFAULT_WALL_TIMEOUT_MS,
            forced_step: None,
            forced_tid: None,
            record_branch_points: false,
            port_isolation: false,
            port_range_base: None,
            port_range_size: None,
            netns: false,
            snapshot: self.cfg.snapshot.clone(),
            no_warm_pool: self.cfg.no_warm_pool,
        }
    }

    fn load_reproduced_schedule(&self, run_id: &str) -> Option<(PathBuf, Schedule, usize)> {
        let (_, cand_dir) = self.store.resolve_run(run_id).ok()?;
        let cand_sched = Schedule::read_from_file(&cand_dir.join("schedule.bin")).ok()?;
        let cand_switches = count_context_switches(&cand_sched.steps);
        Some((cand_dir, cand_sched, cand_switches))
    }

    #[allow(clippy::too_many_arguments)]
    fn record_candidate_outcome(
        &mut self,
        key: (Vec<u8>, u64),
        cand_record: RunRecord,
        reproduced: bool,
        cand_eval: Option<(PathBuf, Schedule, usize)>,
        allow_best_update: bool,
        best_record: &mut RunRecord,
        best_dir: &mut PathBuf,
        best_sched: &mut Schedule,
        best_switches: &mut usize,
    ) {
        self.runs_executed += 1;
        self.created_run_ids.push(cand_record.run_id.clone());
        self.cache.insert(key, reproduced);

        if allow_best_update && reproduced {
            if let Some((cand_dir, cand_sched, cand_switches)) = cand_eval {
                if cand_switches < *best_switches
                    || (cand_switches == *best_switches
                        && cand_sched.steps.len() < best_sched.steps.len())
                {
                    *best_record = cand_record;
                    *best_dir = cand_dir;
                    *best_sched = cand_sched;
                    *best_switches = cand_switches;
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn run_candidate(
        &mut self,
        key: (Vec<u8>, u64),
        req: RunRequest,
        best_record: &mut RunRecord,
        best_dir: &mut PathBuf,
        best_sched: &mut Schedule,
        best_switches: &mut usize,
    ) -> Result<Option<bool>> {
        if let Some(&cached) = self.cache.get(&key) {
            self.cache_hits += 1;
            return Ok(Some(cached));
        }
        if self.runs_executed >= self.cfg.max_runs {
            self.truncated_by_budget = true;
            return Ok(None);
        }

        let run_index = self.warm_run_seq.fetch_add(1, Ordering::Relaxed);
        let cand_record = execute_run_with_optional_warm_pool(
            self.store,
            self.adapter,
            &req,
            run_index,
            self.warm_pool.as_ref(),
        )?;
        let reproduced = is_reproduced_failure(self.orig_record, &cand_record);
        let cand_eval = if reproduced {
            self.load_reproduced_schedule(&cand_record.run_id)
        } else {
            None
        };
        self.record_candidate_outcome(
            key,
            cand_record,
            reproduced,
            cand_eval,
            true,
            best_record,
            best_dir,
            best_sched,
            best_switches,
        );

        Ok(Some(reproduced))
    }

    /// Evaluate Mode (a): direct `RunMode::Fork` from `parent_dir` at `from_step`.
    #[allow(clippy::too_many_arguments)]
    fn eval_fork(
        &mut self,
        parent_run_id: &str,
        parent_dir: &Path,
        parent_steps: &[ScheduleStep],
        from_step: u64,
        cand_seed: u64,
        best_record: &mut RunRecord,
        best_dir: &mut PathBuf,
        best_sched: &mut Schedule,
        best_switches: &mut usize,
    ) -> Result<Option<bool>> {
        let prefix_len = (from_step as usize).min(parent_steps.len());
        let key = (encode_steps_key(&parent_steps[..prefix_len])?, cand_seed);
        let req = self.build_fork_request(
            parent_run_id.to_string(),
            parent_dir.to_path_buf(),
            from_step,
            cand_seed,
        );
        self.run_candidate(key, req, best_record, best_dir, best_sched, best_switches)
    }

    /// Evaluate Mode (b): reduced `schedule.bin` in an isolated scratch dir (without `events.jsonl`).
    fn eval_reduced(
        &mut self,
        cand_steps: &[ScheduleStep],
        best_record: &mut RunRecord,
        best_dir: &mut PathBuf,
        best_sched: &mut Schedule,
        best_switches: &mut usize,
    ) -> Result<Option<bool>> {
        let cand_seed = self.orig_record.seed;
        let key = (encode_steps_key(cand_steps)?, cand_seed);
        if let Some(&cached) = self.cache.get(&key) {
            self.cache_hits += 1;
            return Ok(Some(cached));
        }
        if self.runs_executed >= self.cfg.max_runs {
            self.truncated_by_budget = true;
            return Ok(None);
        }

        let scratch = ScratchDir::new()?;
        let reduced_sched = Schedule::new(self.orig_sched_seed, cand_steps.to_vec());
        reduced_sched.write_to_file(&scratch.path().join("schedule.bin"))?;

        let req = self.build_fork_request(
            self.orig_record.run_id.clone(),
            scratch.path().to_path_buf(),
            cand_steps.len() as u64,
            cand_seed,
        );
        self.run_candidate(key, req, best_record, best_dir, best_sched, best_switches)
    }

    /// Execute a single uncached reduced candidate inside a worker thread.
    fn execute_reduced_worker(&self, cand: &PendingCandidate) -> Result<WaveOutcome> {
        let scratch = ScratchDir::new()?;
        let reduced_sched = Schedule::new(self.orig_sched_seed, cand.steps.clone());
        reduced_sched.write_to_file(&scratch.path().join("schedule.bin"))?;

        let req = self.build_fork_request(
            self.orig_record.run_id.clone(),
            scratch.path().to_path_buf(),
            cand.steps.len() as u64,
            cand.key.1,
        );
        let run_index = self.warm_run_seq.fetch_add(1, Ordering::Relaxed);
        let cand_record = execute_run_with_optional_warm_pool(
            self.store,
            self.adapter,
            &req,
            run_index,
            self.warm_pool.as_ref(),
        )?;
        let reproduced = is_reproduced_failure(self.orig_record, &cand_record);
        let cand_eval = if reproduced {
            self.load_reproduced_schedule(&cand_record.run_id)
        } else {
            None
        };
        Ok(WaveOutcome {
            index: cand.index,
            key: cand.key.clone(),
            cand_record,
            reproduced,
            cand_eval,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn evaluate_ddmin_pass_sequential(
        &mut self,
        candidates: Vec<Vec<ScheduleStep>>,
        cur_switches: usize,
        best_record: &mut RunRecord,
        best_dir: &mut PathBuf,
        best_sched: &mut Schedule,
        best_switches: &mut usize,
    ) -> Result<bool> {
        for cand_steps in candidates {
            if self
                .eval_reduced(
                    &cand_steps,
                    best_record,
                    best_dir,
                    best_sched,
                    best_switches,
                )?
                .is_none()
            {
                return Ok(false);
            }
            if *best_switches < cur_switches {
                return Ok(true);
            }
        }
        Ok(false)
    }

    #[allow(clippy::too_many_arguments)]
    fn evaluate_ddmin_pass_parallel(
        &mut self,
        pool: &rayon::ThreadPool,
        effective_jobs: usize,
        candidates: Vec<Vec<ScheduleStep>>,
        cur_switches: usize,
        best_record: &mut RunRecord,
        best_dir: &mut PathBuf,
        best_sched: &mut Schedule,
        best_switches: &mut usize,
    ) -> Result<bool> {
        let cand_seed = self.orig_record.seed;
        let mut seen_keys = HashSet::new();
        let mut pending = Vec::new();
        for (index, steps) in candidates.into_iter().enumerate() {
            let key = (encode_steps_key(&steps)?, cand_seed);
            if self.cache.contains_key(&key) {
                self.cache_hits += 1;
                continue;
            }
            if seen_keys.insert(key.clone()) {
                pending.push(PendingCandidate { index, key, steps });
            }
        }

        let mut offset = 0usize;
        while offset < pending.len() {
            let remaining_budget = self.cfg.max_runs.saturating_sub(self.runs_executed);
            if remaining_budget == 0 {
                self.truncated_by_budget = true;
                return Ok(false);
            }
            let wave_len = effective_jobs
                .min(remaining_budget)
                .min(pending.len() - offset);
            let wave = &pending[offset..offset + wave_len];
            offset += wave_len;

            let raw_outcomes: Vec<Result<WaveOutcome>> = pool.install(|| {
                wave.par_iter()
                    .map(|cand| self.execute_reduced_worker(cand))
                    .collect()
            });

            let mut outcomes = Vec::with_capacity(raw_outcomes.len());
            let mut first_err: Option<anyhow::Error> = None;
            for res in raw_outcomes {
                match res {
                    Ok(outcome) => outcomes.push(outcome),
                    Err(err) => {
                        if first_err.is_none() {
                            first_err = Some(err);
                        }
                    }
                }
            }
            if let Some(err) = first_err {
                for outcome in outcomes {
                    self.created_run_ids.push(outcome.cand_record.run_id);
                }
                return Err(err);
            }

            outcomes.sort_by_key(|o| o.index);
            let mut improved = false;
            for outcome in outcomes {
                self.record_candidate_outcome(
                    outcome.key,
                    outcome.cand_record,
                    outcome.reproduced,
                    outcome.cand_eval,
                    !improved,
                    best_record,
                    best_dir,
                    best_sched,
                    best_switches,
                );
                if !improved && *best_switches < cur_switches {
                    improved = true;
                }
            }
            if improved {
                return Ok(true);
            }
        }

        Ok(false)
    }

    fn cleanup(&self, keep_run_id: &str) {
        for run_id in &self.created_run_ids {
            if run_id != keep_run_id {
                let _ = self.store.delete_run(run_id);
            }
        }
    }
}

/// Minimize the number of context switches needed to reproduce a failing run.
pub fn minimize_run(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    orig_record: &RunRecord,
    orig_dir: &Path,
    cfg: &MinimizeConfig,
) -> Result<MinimizeReport> {
    if orig_record.status.is_pass() {
        bail!(
            "run '{}' has status 'pass'; minimize requires a failing run",
            orig_record.run_id
        );
    }
    if cfg.max_runs == 0 {
        bail!("minimize requires max_runs >= 1");
    }

    let orig_sched = Schedule::read_from_file(&orig_dir.join("schedule.bin"))?;
    let orig_switches = count_context_switches(&orig_sched.steps);
    let orig_switch_points = extract_switch_points(&orig_sched.steps);
    let orig_steps = orig_sched.steps.len() as u64;

    if orig_switches == 0 {
        return Ok(MinimizeReport {
            status: "already_minimal".to_string(),
            original_run_id: orig_record.run_id.clone(),
            minimized_run_id: orig_record.run_id.clone(),
            original_switches: 0,
            minimized_switches: 0,
            original_steps: orig_steps,
            minimized_steps: orig_steps,
            runs_executed: 0,
            cache_hits: 0,
            truncated_by_budget: false,
            original_switch_points: orig_switch_points.clone(),
            minimal_switch_points: orig_switch_points,
        });
    }

    let mut best_record = orig_record.clone();
    let mut best_dir = orig_dir.to_path_buf();
    let mut best_sched = orig_sched.clone();
    let mut best_switches = orig_switches;

        let mut eval = MinimizeEvaluator::new(
            store,
            adapter,
            orig_record,
            orig_dir,
            orig_sched.seed,
            cfg,
        )?;

    let result = run_minimization_phases(
        &mut eval,
        orig_record,
        &mut best_record,
        &mut best_dir,
        &mut best_sched,
        &mut best_switches,
    );

    eval.cleanup(&best_record.run_id);
    result?;

    let status = if best_switches == 0 && best_record.run_id == orig_record.run_id {
        "already_minimal"
    } else if best_switches < orig_switches {
        "minimized"
    } else if eval.truncated_by_budget {
        "budget_exhausted"
    } else {
        "unchanged"
    };

    Ok(MinimizeReport {
        status: status.to_string(),
        original_run_id: orig_record.run_id.clone(),
        minimized_run_id: best_record.run_id.clone(),
        original_switches: orig_switches,
        minimized_switches: best_switches,
        original_steps: orig_steps,
        minimized_steps: best_sched.steps.len() as u64,
        runs_executed: eval.runs_executed,
        cache_hits: eval.cache_hits,
        truncated_by_budget: eval.truncated_by_budget,
        original_switch_points: orig_switch_points,
        minimal_switch_points: extract_switch_points(&best_sched.steps),
    })
}

fn build_ddmin_candidates(
    cur_steps: &[ScheduleStep],
    blocks: &[ScheduleBlock],
    n_eff: usize,
    keep_only: bool,
) -> Vec<Vec<ScheduleStep>> {
    let m = blocks.len();
    let mut out = Vec::with_capacity(n_eff);
    for i in 0..n_eff {
        let start = (i * m) / n_eff;
        let end = ((i + 1) * m) / n_eff;
        let mut cand_steps = Vec::with_capacity(cur_steps.len());
        for (bi, b) in blocks.iter().enumerate() {
            let in_chunk = bi >= start && bi < end;
            if in_chunk == keep_only {
                cand_steps.extend_from_slice(&cur_steps[b.start..b.end]);
            }
        }
        if !cand_steps.is_empty() {
            out.push(cand_steps);
        }
    }
    out
}

fn run_minimization_phases(
    eval: &mut MinimizeEvaluator<'_>,
    orig_record: &RunRecord,
    best_record: &mut RunRecord,
    best_dir: &mut PathBuf,
    best_sched: &mut Schedule,
    best_switches: &mut usize,
) -> Result<()> {
    // Phase 1.1: Try `from_step = 0, depth = 1` with deduplicated seeds `[orig_seed, 0, 1]`.
    let mut seed_candidates = Vec::with_capacity(3);
    for s in [orig_record.seed, 0, 1] {
        if !seed_candidates.contains(&s) {
            seed_candidates.push(s);
        }
    }
    for cand_seed in seed_candidates {
        if *best_switches == 0 || eval.truncated_by_budget {
            break;
        }
        let parent_id = best_record.run_id.clone();
        let parent_dir = best_dir.clone();
        let parent_steps = best_sched.steps.clone();
        if eval
            .eval_fork(
                &parent_id,
                &parent_dir,
                &parent_steps,
                0,
                cand_seed,
                best_record,
                best_dir,
                best_sched,
                best_switches,
            )?
            .is_none()
        {
            break;
        }
    }

    // Phase 1.2: Binary search over prefix block end indices.
    if *best_switches > 0 && !eval.truncated_by_budget {
        let blocks = partition_thread_blocks(&best_sched.steps);
        if blocks.len() >= 2 {
            let search_run_id = best_record.run_id.clone();
            let search_dir = best_dir.clone();
            let search_steps = best_sched.steps.clone();

            let mut lo = 0usize;
            let mut hi = blocks.len() - 1;
            while lo < hi && *best_switches > 0 && !eval.truncated_by_budget {
                let mid = lo + (hi - lo) / 2;
                let from_step = blocks[mid].end as u64;
                let use_best = (from_step as usize) <= best_sched.steps.len();
                let (parent_id, parent_dir, parent_steps) = if use_best {
                    (
                        best_record.run_id.clone(),
                        best_dir.clone(),
                        best_sched.steps.clone(),
                    )
                } else {
                    (
                        search_run_id.clone(),
                        search_dir.clone(),
                        search_steps.clone(),
                    )
                };
                match eval.eval_fork(
                    &parent_id,
                    &parent_dir,
                    &parent_steps,
                    from_step,
                    orig_record.seed,
                    best_record,
                    best_dir,
                    best_sched,
                    best_switches,
                )? {
                    Some(true) => hi = mid,
                    Some(false) => lo = mid + 1,
                    None => break,
                }
            }
        }
    }

    // Phase 2: `ddmin` / greedy switch-block elimination.
    let effective_jobs = eval
        .cfg
        .jobs
        .filter(|&n| n > 0)
        .unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
        })
        .max(1);
    let pool = if effective_jobs > 1 && *best_switches > 0 && !eval.truncated_by_budget {
        Some(
            rayon::ThreadPoolBuilder::new()
                .num_threads(effective_jobs)
                .build()
                .context("failed to build rayon thread pool for minimize")?,
        )
    } else {
        None
    };

    while *best_switches > 0 && !eval.truncated_by_budget {
        let cur_steps = best_sched.steps.clone();
        let cur_switches = *best_switches;
        let blocks = partition_thread_blocks(&cur_steps);
        let m = blocks.len();
        if m <= 1 {
            break;
        }

        let mut improved = false;
        let mut n = 2usize;
        loop {
            if eval.truncated_by_budget {
                break;
            }
            let n_eff = n.min(m);

            let run_pass = |eval: &mut MinimizeEvaluator<'_>,
                            cands: Vec<Vec<ScheduleStep>>,
                            best_record: &mut RunRecord,
                            best_dir: &mut PathBuf,
                            best_sched: &mut Schedule,
                            best_switches: &mut usize|
             -> Result<bool> {
                if let Some(pool) = pool.as_ref() {
                    eval.evaluate_ddmin_pass_parallel(
                        pool,
                        effective_jobs,
                        cands,
                        cur_switches,
                        best_record,
                        best_dir,
                        best_sched,
                        best_switches,
                    )
                } else {
                    eval.evaluate_ddmin_pass_sequential(
                        cands,
                        cur_switches,
                        best_record,
                        best_dir,
                        best_sched,
                        best_switches,
                    )
                }
            };

            // Try omitting each chunk `blocks[start..end]`.
            let omission_cands = build_ddmin_candidates(&cur_steps, &blocks, n_eff, false);
            if run_pass(
                eval,
                omission_cands,
                best_record,
                best_dir,
                best_sched,
                best_switches,
            )? {
                improved = true;
                break;
            }
            if eval.truncated_by_budget {
                break;
            }

            // If `n_eff > 2`, also try keeping just each chunk `blocks[start..end]`.
            if n_eff > 2 {
                let keep_cands = build_ddmin_candidates(&cur_steps, &blocks, n_eff, true);
                if run_pass(
                    eval,
                    keep_cands,
                    best_record,
                    best_dir,
                    best_sched,
                    best_switches,
                )? {
                    improved = true;
                    break;
                }
                if eval.truncated_by_budget {
                    break;
                }
            }

            if n_eff >= m {
                break;
            }
            n = n.saturating_mul(2);
        }

        if !improved {
            break;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::serialize_events;
    use crate::runner::WorkerCommand;
    use crate::schedule::DecisionKind;
    use crate::schema::{
        CanonicalEvent, EventKind, FailureInfo, PerturbationConfig, RuntimeKind, WorkerConfig,
        WorkerResult,
    };
    use tempfile::tempdir;

    fn step(thread_id: u32, kind: DecisionKind) -> ScheduleStep {
        ScheduleStep {
            thread_id,
            kind,
            clock_advance_ns: None,
        }
    }

    fn build_events_for_steps(steps: &[ScheduleStep]) -> Vec<CanonicalEvent> {
        let mut events = Vec::with_capacity(steps.len() + 2);
        events.push(CanonicalEvent {
            step: 0,
            t: 0,
            tid: "T0".to_string(),
            kind: EventKind::RunStart,
            op: "start".to_string(),
            loc: String::new(),
            res: String::new(),
            detail: String::new(),
        });
        for (idx, s) in steps.iter().enumerate() {
            events.push(CanonicalEvent {
                step: (idx + 1) as u64,
                t: 0,
                tid: format!("T{}", s.thread_id),
                kind: EventKind::Step,
                op: s.kind.as_str().to_string(),
                loc: format!("test.py:{}", idx + 1),
                res: String::new(),
                detail: String::new(),
            });
        }
        events
    }

    fn seed_initial_run(
        store: &RunStore,
        run_id: &str,
        seed: u64,
        status: RunStatus,
        steps: &[ScheduleStep],
    ) -> (RunRecord, PathBuf) {
        let (allocated_id, dir) = store.allocate_run_dir(run_id).unwrap();
        let sched = Schedule::new(seed, steps.to_vec());
        sched.write_to_file(&dir.join("schedule.bin")).unwrap();

        let events = build_events_for_steps(steps);
        let event_bytes = serialize_events(&events).unwrap();
        let event_hash = crate::events::compute_event_hash(&event_bytes);
        fs::write(dir.join("events.jsonl"), &event_bytes).unwrap();

        let record = RunRecord {
            format_version: 1,
            run_id: allocated_id,
            runtime: RuntimeKind::Python,
            runtime_version: "3.12.0".to_string(),
            target: "tests/test_race.py::test_bug".to_string(),
            command: vec!["mock".to_string()],
            inputs_hash: "sha256:00".to_string(),
            strategy: StrategyKind::Pct,
            seed,
            depth: 3,
            max_steps: 1000,
            timeout_virtual_ns: 30_000_000_000,
            parent_run_id: None,
            fork_from_step: None,
            status,
            exit_code: if status.is_pass() { 0 } else { 1 },
            steps: steps.len() as u64,
            virtual_time_ns: 0,
            event_count: events.len() as u64,
            event_hash,
            failure: if status.is_pass() {
                None
            } else {
                Some(FailureInfo {
                    kind: "assertion".to_string(),
                    message: "boom".to_string(),
                    step: Some(steps.len() as u64),
                    thread: Some("T0".to_string()),
                    location: None,
                    deadlock: None,
                    divergence: None,
                })
            },
            started_at_utc: "2026-12-09T00:00:00Z".to_string(),
            duration_ms: 5,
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
        };
        store.write_run_record(&dir, &record).unwrap();
        (record, dir)
    }

    fn write_mock_outputs(
        run_dir: &Path,
        seed: u64,
        steps: &[ScheduleStep],
        status: RunStatus,
    ) -> Result<()> {
        let sched = Schedule::new(seed, steps.to_vec());
        sched.write_to_file(&run_dir.join("schedule.bin"))?;

        let events = build_events_for_steps(steps);
        let event_bytes = serialize_events(&events)?;
        fs::write(run_dir.join("events.jsonl"), event_bytes)?;

        let result = WorkerResult {
            status,
            exit_code: if status.is_pass() { 0 } else { 1 },
            steps: steps.len() as u64,
            virtual_time_ns: 0,
            event_count: Some(events.len() as u64),
            event_hash: None,
            failure: if status.is_pass() {
                None
            } else {
                Some(FailureInfo {
                    kind: if status == RunStatus::Divergence {
                        "divergence".to_string()
                    } else {
                        "assertion".to_string()
                    },
                    message: "mock failure".to_string(),
                    step: Some(steps.len() as u64),
                    thread: Some("T0".to_string()),
                    location: None,
                    deadlock: None,
                    divergence: None,
                })
            },
            first_concurrent_step: None,
            last_concurrent_step: None,
            had_unmanaged: false,
            had_external_io: false,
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
            instrumentation_gaps: None,
        };
        fs::write(
            run_dir.join(".worker_result.json"),
            serde_json::to_string(&result)?,
        )?;
        Ok(())
    }

    struct MockWorker<F>
    where
        F: Fn(&WorkerConfig, Vec<ScheduleStep>) -> (Vec<ScheduleStep>, RunStatus) + Send + Sync,
    {
        sim: F,
    }

    impl<F> WorkerAdapter for MockWorker<F>
    where
        F: Fn(&WorkerConfig, Vec<ScheduleStep>) -> (Vec<ScheduleStep>, RunStatus) + Send + Sync,
    {
        fn build_command(
            &self,
            _req: &RunRequest,
            run_dir: &Path,
            config_path: &Path,
        ) -> Result<WorkerCommand> {
            let cfg_text = fs::read_to_string(config_path)?;
            let wcfg: WorkerConfig = serde_json::from_str(&cfg_text)?;
            let parent_prefix = if let (Some(parent_path), Some(from_step)) =
                (&wcfg.parent_schedule_path, wcfg.fork_from_step)
            {
                let parent_sched = Schedule::read_from_file(Path::new(parent_path))?;
                let take_len = (from_step as usize).min(parent_sched.steps.len());
                parent_sched.steps[..take_len].to_vec()
            } else {
                Vec::new()
            };

            let (out_steps, out_status) = (self.sim)(&wcfg, parent_prefix);
            write_mock_outputs(run_dir, wcfg.seed, &out_steps, out_status)?;

            Ok(WorkerCommand {
                program: "/bin/sh".to_string(),
                args: vec!["-c".to_string(), "true".to_string()],
                env: Vec::new(),
                cwd: None,
            })
        }
    }

    #[test]
    fn schedule_analysis_helpers_work() {
        assert_eq!(count_context_switches(&[]), 0);
        assert_eq!(extract_switch_points(&[]), Vec::new());
        assert_eq!(partition_thread_blocks(&[]), Vec::new());

        let steps = vec![
            step(0, DecisionKind::Run),
            step(0, DecisionKind::Run),
            step(1, DecisionKind::Run),
            step(2, DecisionKind::Unblock),
            step(2, DecisionKind::Run),
        ];
        assert_eq!(count_context_switches(&steps), 2);
        assert_eq!(
            extract_switch_points(&steps),
            vec![
                ContextSwitchPoint {
                    step: 3,
                    from_tid: "T0".to_string(),
                    to_tid: "T1".to_string(),
                },
                ContextSwitchPoint {
                    step: 4,
                    from_tid: "T1".to_string(),
                    to_tid: "T2".to_string(),
                },
            ]
        );
        assert_eq!(
            partition_thread_blocks(&steps),
            vec![
                ScheduleBlock {
                    thread_id: 0,
                    start: 0,
                    end: 2,
                },
                ScheduleBlock {
                    thread_id: 1,
                    start: 2,
                    end: 3,
                },
                ScheduleBlock {
                    thread_id: 2,
                    start: 3,
                    end: 5,
                },
            ]
        );
    }

    #[test]
    fn phase1_prefix_and_greedy_shrinks_6_to_1_and_cleans_store() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().to_path_buf());

        // 7 blocks (6 switches): T0, T1, T0, T1, T0, T1, T0
        let orig_steps = vec![
            step(0, DecisionKind::Run),
            step(0, DecisionKind::Run),
            step(1, DecisionKind::Run),
            step(1, DecisionKind::Run),
            step(0, DecisionKind::Run),
            step(0, DecisionKind::Run),
            step(1, DecisionKind::Run),
            step(1, DecisionKind::Run),
            step(0, DecisionKind::Run),
            step(0, DecisionKind::Run),
            step(1, DecisionKind::Run),
            step(1, DecisionKind::Run),
            step(0, DecisionKind::Run),
            step(0, DecisionKind::Run),
        ];
        let (orig_rec, orig_dir) =
            seed_initial_run(&store, "orig6sw1", 42, RunStatus::Fail, &orig_steps);

        // Bug reproduces as long as the prefix contains at least one T0->T1 switch;
        // greedy continuation (depth=1) finishes the current thread without extra switches.
        let adapter = MockWorker {
            sim: |_wcfg, mut prefix| {
                if prefix.is_empty() {
                    return (
                        vec![step(0, DecisionKind::Run), step(0, DecisionKind::Run)],
                        RunStatus::Pass,
                    );
                }
                let has_t0_then_t1 = count_context_switches(&prefix) >= 1
                    && prefix.first().map(|s| s.thread_id) == Some(0);
                let tail_tid = prefix.last().unwrap().thread_id;
                prefix.push(step(tail_tid, DecisionKind::ThreadExit));
                let status = if has_t0_then_t1 {
                    RunStatus::Fail
                } else {
                    RunStatus::Pass
                };
                (prefix, status)
            },
        };

        let report =
            minimize_run(&store, &adapter, &orig_rec, &orig_dir, &MinimizeConfig::default())
                .unwrap();

        assert_eq!(report.status, "minimized");
        assert_eq!(report.original_run_id, "orig6sw1");
        assert_ne!(report.minimized_run_id, "orig6sw1");
        assert_eq!(report.original_switches, 6);
        assert_eq!(report.minimized_switches, 1);
        assert!(!report.truncated_by_budget);
        assert!(report.runs_executed > 0);
        assert_eq!(report.minimal_switch_points.len(), 1);
        assert_eq!(report.minimal_switch_points[0].from_tid, "T0");
        assert_eq!(report.minimal_switch_points[0].to_tid, "T1");

        // Store cleanup: only original + minimized remain!
        let remaining = store.list_runs(None, None, 0).unwrap();
        let mut remaining_ids: Vec<String> = remaining.into_iter().map(|r| r.run_id).collect();
        remaining_ids.sort();
        let mut expected_ids = vec![orig_rec.run_id.clone(), report.minimized_run_id.clone()];
        expected_ids.sort();
        assert_eq!(remaining_ids, expected_ids);
    }

    #[test]
    fn phase2_eliminates_middle_detour_and_ignores_divergence() {
        use std::sync::atomic::AtomicBool;

        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().to_path_buf());

        // T0(init) -> T1(detour via Unblock) -> T0 -> T1(bug via Run) -> T0  (4 switches)
        let orig_steps = vec![
            ScheduleStep {
                thread_id: 0,
                kind: DecisionKind::ClockJump,
                clock_advance_ns: Some(1_000),
            },
            step(0, DecisionKind::Run),
            step(1, DecisionKind::Unblock), // middle detour
            step(0, DecisionKind::Run),
            step(1, DecisionKind::Run), // bug
            step(1, DecisionKind::Run), // bug
            step(0, DecisionKind::Run),
        ];
        let (orig_rec, orig_dir) =
            seed_initial_run(&store, "orig4sw2", 7, RunStatus::Fail, &orig_steps);

        let saw_divergence = AtomicBool::new(false);

        // Failure requires:
        // - starts with T0(ClockJump) (otherwise returns Divergence, which must be ignored!)
        // - contains T1(Run) followed later by T0(Run) (the T1(Unblock) detour is unnecessary)
        let adapter = MockWorker {
            sim: |_wcfg, prefix| {
                if prefix.is_empty() {
                    return (
                        vec![step(0, DecisionKind::Run), step(0, DecisionKind::Run)],
                        RunStatus::Pass,
                    );
                }
                if prefix[0].thread_id != 0 || prefix[0].kind != DecisionKind::ClockJump {
                    saw_divergence.store(true, Ordering::Relaxed);
                    return (prefix, RunStatus::Divergence);
                }
                let bug_idx = prefix
                    .iter()
                    .position(|s| s.thread_id == 1 && s.kind == DecisionKind::Run);
                let has_trailing_t0 = bug_idx.is_some_and(|idx| {
                    prefix[idx + 1..]
                        .iter()
                        .any(|s| s.thread_id == 0 && s.kind == DecisionKind::Run)
                });
                let status = if has_trailing_t0 {
                    RunStatus::Fail
                } else {
                    RunStatus::Pass
                };
                (prefix, status)
            },
        };

        let report =
            minimize_run(&store, &adapter, &orig_rec, &orig_dir, &MinimizeConfig::default())
                .unwrap();

        assert!(saw_divergence.load(Ordering::Relaxed));
        assert_eq!(report.status, "minimized");
        assert_eq!(report.original_switches, 4);
        assert_eq!(report.minimized_switches, 2);
        assert_eq!(report.minimal_switch_points.len(), 2);
        assert_eq!(
            report.minimal_switch_points,
            vec![
                ContextSwitchPoint {
                    step: 4,
                    from_tid: "T0".to_string(),
                    to_tid: "T1".to_string(),
                },
                ContextSwitchPoint {
                    step: 6,
                    from_tid: "T1".to_string(),
                    to_tid: "T0".to_string(),
                },
            ]
        );
    }

    #[test]
    fn already_minimal_passing_rejection_unchanged_and_budget_exhausted() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().to_path_buf());

        let single_thread_steps = vec![step(0, DecisionKind::Run), step(0, DecisionKind::Run)];
        let (min_rec, min_dir) = seed_initial_run(
            &store,
            "min0sw01",
            1,
            RunStatus::Fail,
            &single_thread_steps,
        );

        let never_called = MockWorker {
            sim: |_wcfg, prefix| (prefix, RunStatus::Pass),
        };
        let min_report = minimize_run(
            &store,
            &never_called,
            &min_rec,
            &min_dir,
            &MinimizeConfig::default(),
        )
        .unwrap();
        assert_eq!(min_report.status, "already_minimal");
        assert_eq!(min_report.runs_executed, 0);
        assert_eq!(min_report.minimized_run_id, min_rec.run_id);
        assert_eq!(min_report.original_switches, 0);
        assert_eq!(min_report.minimized_switches, 0);

        // Passing run and max_runs == 0 are rejected.
        let (pass_rec, pass_dir) = seed_initial_run(
            &store,
            "pass0001",
            1,
            RunStatus::Pass,
            &single_thread_steps,
        );
        let err = minimize_run(
            &store,
            &never_called,
            &pass_rec,
            &pass_dir,
            &MinimizeConfig::default(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("status 'pass'"));

        let zero_budget_err = minimize_run(
            &store,
            &never_called,
            &min_rec,
            &min_dir,
            &MinimizeConfig {
                max_runs: 0,
                ..MinimizeConfig::default()
            },
        )
        .unwrap_err();
        assert!(zero_budget_err.to_string().contains("max_runs >= 1"));

        // Budget exhausted returns "budget_exhausted" and truncated_by_budget = true.
        let multi_steps = vec![
            step(0, DecisionKind::Run),
            step(1, DecisionKind::Run),
            step(0, DecisionKind::Run),
            step(1, DecisionKind::Run),
        ];
        let (fail_rec, fail_dir) =
            seed_initial_run(&store, "fail3sw1", 5, RunStatus::Fail, &multi_steps);
        let budget_cfg = MinimizeConfig {
            max_runs: 2,
            ..MinimizeConfig::default()
        };
        let budget_report =
            minimize_run(&store, &never_called, &fail_rec, &fail_dir, &budget_cfg).unwrap();
        assert_eq!(budget_report.status, "budget_exhausted");
        assert!(budget_report.truncated_by_budget);
        assert_eq!(budget_report.runs_executed, 2);
        assert_eq!(budget_report.minimized_run_id, fail_rec.run_id);

        // Sufficient budget with no smaller reproducing candidate returns "unchanged".
        let unchanged_report = minimize_run(
            &store,
            &never_called,
            &fail_rec,
            &fail_dir,
            &MinimizeConfig::default(),
        )
        .unwrap();
        assert_eq!(unchanged_report.status, "unchanged");
        assert!(!unchanged_report.truncated_by_budget);
        assert_eq!(unchanged_report.minimized_run_id, fail_rec.run_id);
        assert_eq!(unchanged_report.minimized_switches, 3);
    }

    #[test]
    fn minimize_config_jobs_serde_roundtrip_and_backward_compat() {
        let legacy_json = r#"{
            "maxRuns": 25,
            "targetKind": "junit",
            "preemptOn": "yield",
            "unmanagedBlockMs": 1000,
            "debug": true
        }"#;
        let decoded: MinimizeConfig = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(decoded.jobs, None);
        assert_eq!(decoded.max_runs, 25);

        let serialized_none = serde_json::to_string(&decoded).unwrap();
        assert!(!serialized_none.contains("jobs"));

        let with_jobs = MinimizeConfig {
            jobs: Some(4),
            ..decoded
        };
        let serialized_some = serde_json::to_string(&with_jobs).unwrap();
        assert!(serialized_some.contains(r#""jobs":4"#));
        let roundtrip: MinimizeConfig = serde_json::from_str(&serialized_some).unwrap();
        assert_eq!(roundtrip.jobs, Some(4));
    }

    #[test]
    fn parallel_ddmin_matches_sequential_with_tie_breaking() {
        // 4 blocks (3 switches), distinct step lengths so candidate run_ids are collision-free:
        // B0: T0(ClockJump) [1 step]  - required anchor (else Divergence)
        // B1: T1(Run)       [2 steps] - option A
        // B2: T2(Run)       [3 steps] - option B
        // B3: T0(Run)       [4 steps] - required trailing block
        //
        // Failure requires: B0 at start + at least one of (B1 or B2) + trailing B3.
        // At n_eff = 4:
        //   idx 1 (omit B1 -> [B0, B2, B3], 8 steps, 2 switches) reproduces,
        //   idx 2 (omit B2 -> [B0, B1, B3], 7 steps, 2 switches) ALSO reproduces!
        // idx 1 sleeps 20ms so idx 2 finishes earlier in wall-clock time under jobs=4,
        // yet ascending-index tie-breaking must still pick idx 1 ([B0, B2, B3]) to match jobs=1.
        let orig_steps = vec![
            ScheduleStep {
                thread_id: 0,
                kind: DecisionKind::ClockJump,
                clock_advance_ns: Some(1_000),
            },
            step(1, DecisionKind::Run),
            step(1, DecisionKind::Run),
            step(2, DecisionKind::Run),
            step(2, DecisionKind::Run),
            step(2, DecisionKind::Run),
            step(0, DecisionKind::Run),
            step(0, DecisionKind::Run),
            step(0, DecisionKind::Run),
            step(0, DecisionKind::Run),
        ];

        let run_with_jobs = |jobs: Option<usize>| -> MinimizeReport {
            let dir = tempdir().unwrap();
            let store = RunStore::new(dir.path().to_path_buf());
            let (orig_rec, orig_dir) =
                seed_initial_run(&store, "tie4sw01", 11, RunStatus::Fail, &orig_steps);

            let adapter = MockWorker {
                sim: |_wcfg, prefix| {
                    if prefix.is_empty() {
                        return (vec![step(0, DecisionKind::Run)], RunStatus::Pass);
                    }
                    if prefix[0].thread_id != 0 || prefix[0].kind != DecisionKind::ClockJump {
                        return (prefix, RunStatus::Divergence);
                    }
                    let has_b1 = prefix.iter().any(|s| s.thread_id == 1);
                    let has_b2 = prefix.iter().any(|s| s.thread_id == 2);
                    let has_trailing_t0 = prefix
                        .iter()
                        .rposition(|s| s.thread_id == 1 || s.thread_id == 2)
                        .is_some_and(|idx| {
                            prefix[idx + 1..]
                                .iter()
                                .any(|s| s.thread_id == 0 && s.kind == DecisionKind::Run)
                        });
                    // Make candidate 1 ([B0, B2, B3]) slower than candidate 2 ([B0, B1, B3]).
                    if !has_b1 && has_b2 {
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    }
                    let status = if (has_b1 || has_b2) && has_trailing_t0 {
                        RunStatus::Fail
                    } else {
                        RunStatus::Pass
                    };
                    (prefix, status)
                },
            };

            let cfg = MinimizeConfig {
                jobs,
                ..MinimizeConfig::default()
            };
            minimize_run(&store, &adapter, &orig_rec, &orig_dir, &cfg).unwrap()
        };

        let seq_report = run_with_jobs(Some(1));
        let par_report = run_with_jobs(Some(4));

        assert_eq!(seq_report.status, "minimized");
        assert_eq!(seq_report.minimized_switches, 2);
        assert_eq!(seq_report.minimized_steps, 8);
        assert_eq!(seq_report.minimal_switch_points.len(), 2);
        assert_eq!(seq_report.minimal_switch_points[0].to_tid, "T2");

        assert_eq!(par_report.status, seq_report.status);
        assert_eq!(par_report.minimized_run_id, seq_report.minimized_run_id);
        assert_eq!(par_report.minimized_switches, seq_report.minimized_switches);
        assert_eq!(par_report.minimized_steps, seq_report.minimized_steps);
        assert_eq!(
            par_report.minimal_switch_points,
            seq_report.minimal_switch_points
        );
    }

    #[test]
    fn parallel_ddmin_runs_concurrently_bounded_by_jobs() {
        use std::sync::atomic::AtomicUsize;

        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().to_path_buf());

        let orig_steps = vec![
            ScheduleStep {
                thread_id: 0,
                kind: DecisionKind::ClockJump,
                clock_advance_ns: Some(500),
            },
            step(1, DecisionKind::Run),
            step(2, DecisionKind::Run),
            step(0, DecisionKind::Run),
        ];
        let (orig_rec, orig_dir) =
            seed_initial_run(&store, "conc0001", 19, RunStatus::Fail, &orig_steps);

        let active = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);

        let adapter = MockWorker {
            sim: |_wcfg, prefix| {
                let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(25));
                active.fetch_sub(1, Ordering::SeqCst);
                if prefix.is_empty() {
                    return (vec![step(0, DecisionKind::Run)], RunStatus::Pass);
                }
                (prefix, RunStatus::Pass)
            },
        };

        let cfg = MinimizeConfig {
            jobs: Some(2),
            ..MinimizeConfig::default()
        };
        let report = minimize_run(&store, &adapter, &orig_rec, &orig_dir, &cfg).unwrap();
        assert_eq!(report.status, "unchanged");
        let observed_peak = peak.load(Ordering::SeqCst);
        assert!(
            observed_peak >= 2,
            "expected concurrent worker execution (peak >= 2), observed {observed_peak}"
        );
        assert!(
            observed_peak <= 2,
            "expected concurrency bounded by jobs=2, observed {observed_peak}"
        );
    }

    #[test]
    fn parallel_ddmin_honors_max_runs_budget() {
        use std::sync::atomic::AtomicUsize;

        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().to_path_buf());

        // 6 blocks (5 switches): Phase 1 runs 3 seeds (5, 0, 1) + 3 binary search steps = 6 runs.
        // With max_runs = 9 and jobs = Some(4):
        // - n_eff = 2 executes 2 runs (total 8)
        // - n_eff = 4 has 4 uncached candidates, clamped to remaining budget = 1 run (total 9)
        // - Next wave sees remaining_budget == 0 -> truncated_by_budget = true, runs_executed == 9.
        let orig_steps = vec![
            step(0, DecisionKind::Run),
            step(1, DecisionKind::Run),
            step(2, DecisionKind::Run),
            step(0, DecisionKind::Run),
            step(1, DecisionKind::Run),
            step(2, DecisionKind::Run),
        ];
        let (orig_rec, orig_dir) =
            seed_initial_run(&store, "bdgt0001", 5, RunStatus::Fail, &orig_steps);

        let worker_calls = AtomicUsize::new(0);
        let adapter = MockWorker {
            sim: |_wcfg, prefix| {
                worker_calls.fetch_add(1, Ordering::SeqCst);
                if prefix.is_empty() {
                    return (vec![step(0, DecisionKind::Run)], RunStatus::Pass);
                }
                (prefix, RunStatus::Pass)
            },
        };

        let cfg = MinimizeConfig {
            max_runs: 9,
            jobs: Some(4),
            ..MinimizeConfig::default()
        };
        let report = minimize_run(&store, &adapter, &orig_rec, &orig_dir, &cfg).unwrap();
        assert_eq!(report.status, "budget_exhausted");
        assert!(report.truncated_by_budget);
        assert_eq!(report.runs_executed, 9);
        assert!(report.runs_executed <= cfg.max_runs);
        assert_eq!(worker_calls.load(Ordering::SeqCst), 9);
    }

    #[test]
    fn minimize_config_snapshot_serde_compat_and_forwarding() {
        let legacy_json = r#"{
            "maxRuns": 10,
            "targetKind": "pytest",
            "preemptOn": "line",
            "unmanagedBlockMs": 2000,
            "debug": false
        }"#;
        let decoded: MinimizeConfig = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(decoded.snapshot, crate::snapshot::SnapshotRunConfig::default());

        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let steps = vec![step(0, DecisionKind::Run), step(1, DecisionKind::Run)];
        let (orig_rec, orig_dir) =
            seed_initial_run(&store, "snapmin1", 3, RunStatus::Fail, &steps);

        let seen_turbo = std::sync::atomic::AtomicBool::new(false);
        let adapter = MockWorker {
            sim: |wcfg, prefix| {
                if wcfg.turbo_prefix_until_step.is_some() {
                    seen_turbo.store(true, Ordering::SeqCst);
                }
                (prefix, RunStatus::Pass)
            },
        };
        let cfg = MinimizeConfig {
            max_runs: 5,
            snapshot: crate::snapshot::SnapshotRunConfig {
                mode: crate::snapshot::SnapshotMode::Turbo,
                ..Default::default()
            },
            ..MinimizeConfig::default()
        };
        let _report = minimize_run(&store, &adapter, &orig_rec, &orig_dir, &cfg).unwrap();
        assert!(
            seen_turbo.load(Ordering::SeqCst),
            "expected MinimizeConfig.snapshot Turbo mode to forward turboPrefixUntilStep"
        );
    }

    #[test]
    fn minimize_reuses_warm_worker_pool_and_respects_no_warm_pool() {
        use std::collections::BTreeSet;

        struct WarmMinAdapter {
            pid_log: PathBuf,
        }

        impl WorkerAdapter for WarmMinAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                let script = format!(
                    r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
parent_sched=$(sed -n 's/.*"parentSchedulePath": *"\([^"]*\)".*/\1/p' "$cfg")
echo "oneshot:$$" >> "{log}"
cp "$parent_sched" "$run_dir/schedule.bin"
cat > "$run_dir/events.jsonl" <<EOF
{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}}
EOF
cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":0,"failure":{{"kind":"assertion","message":"boom","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}}}
EOF
exit 1
"#,
                    log = self.pid_log.display()
                );
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script],
                    env: Vec::new(),
                    cwd: None,
                })
            }

            fn build_server_command(&self, _req: &RunRequest) -> Result<Option<WorkerCommand>> {
                let script = format!(
                    r#"
while IFS= read -r line; do
  case "$line" in
    *'"op":"ping"'*)
      printf '{{"op":"pong","ok":true}}\n'
      ;;
    *'"op":"shutdown"'*)
      exit 0
      ;;
    *'"op":"run"'*)
      run_dir=$(printf '%s\n' "$line" | sed -n 's/.*"runDir":"\([^"]*\)".*/\1/p')
      parent_sched=$(printf '%s\n' "$line" | sed -n 's/.*"parentSchedulePath":"\([^"]*\)".*/\1/p')
      echo "warm:$$" >> "{log}"
      cp "$parent_sched" "$run_dir/schedule.bin"
      cat > "$run_dir/events.jsonl" <<EOF
{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}}
EOF
      printf '{{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":0,"failure":{{"kind":"assertion","message":"boom","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}}}\n'
      ;;
  esac
done
"#,
                    log = self.pid_log.display()
                );
                Ok(Some(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script],
                    env: Vec::new(),
                    cwd: None,
                }))
            }
        }

        let dir = tempdir().unwrap();
        let store1 = RunStore::new(dir.path().join("runs1"));
        let steps = vec![
            step(0, DecisionKind::Run),
            step(1, DecisionKind::Run),
            step(0, DecisionKind::Run),
            step(1, DecisionKind::Run),
        ];
        let (orig_rec1, orig_dir1) =
            seed_initial_run(&store1, "warmmin1", 7, RunStatus::Fail, &steps);
        let pid_log1 = dir.path().join("pids1.log");
        let adapter1 = WarmMinAdapter {
            pid_log: pid_log1.clone(),
        };

        let cfg1 = MinimizeConfig {
            max_runs: 10,
            jobs: Some(1),
            ..MinimizeConfig::default()
        };
        let rep1 = minimize_run(&store1, &adapter1, &orig_rec1, &orig_dir1, &cfg1).unwrap();
        assert_eq!(rep1.status, "minimized");
        assert_eq!(rep1.minimized_switches, 0);

        let log1 = fs::read_to_string(&pid_log1).unwrap();
        let warm_pids: BTreeSet<&str> = log1
            .lines()
            .filter_map(|l| l.strip_prefix("warm:"))
            .collect();
        assert_eq!(warm_pids.len(), 1, "expected 1 warm server PID: {log1}");
        assert!(!log1.lines().any(|l| l.starts_with("oneshot:")));

        let store2 = RunStore::new(dir.path().join("runs2"));
        let (orig_rec2, orig_dir2) =
            seed_initial_run(&store2, "warmmin2", 7, RunStatus::Fail, &steps);
        let pid_log2 = dir.path().join("pids2.log");
        let adapter2 = WarmMinAdapter {
            pid_log: pid_log2.clone(),
        };

        let cfg2 = MinimizeConfig {
            max_runs: 10,
            jobs: Some(1),
            no_warm_pool: true,
            ..MinimizeConfig::default()
        };
        let rep2 = minimize_run(&store2, &adapter2, &orig_rec2, &orig_dir2, &cfg2).unwrap();
        assert_eq!(rep2.status, "minimized");
        let log2 = fs::read_to_string(&pid_log2).unwrap();
        assert!(!log2.lines().any(|l| l.starts_with("warm:")));
        assert!(log2.lines().any(|l| l.starts_with("oneshot:")));
    }

    #[test]
    fn is_reproduced_failure_rejects_non_target_outcomes_and_different_exceptions() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().to_path_buf());
        let steps = vec![step(0, DecisionKind::Run), step(1, DecisionKind::Run)];
        let (mut orig, _) = seed_initial_run(&store, "origsig1", 1, RunStatus::Fail, &steps);
        orig.failure = Some(FailureInfo {
            kind: "assertion".to_string(),
            message: "java.lang.AssertionError: expected 1 got 2".to_string(),
            step: Some(2),
            thread: Some("T0".to_string()),
            location: None,
            deadlock: None,
            divergence: None,
        });

        let make_cand = |status: RunStatus, kind: &str, msg: &str| -> RunRecord {
            let mut c = orig.clone();
            c.run_id = "cand".to_string();
            c.status = status;
            c.exit_code = if status.is_pass() { 0 } else { 1 };
            c.failure = if status.is_pass() {
                None
            } else {
                Some(FailureInfo {
                    kind: kind.to_string(),
                    message: msg.to_string(),
                    step: Some(2),
                    thread: Some("T0".to_string()),
                    location: None,
                    deadlock: None,
                    divergence: None,
                })
            };
            c
        };

        // Matching TargetFailure with different dynamic value succeeds.
        let matching_full = make_cand(
            RunStatus::Fail,
            "assertion",
            "java.lang.AssertionError: expected 1 got 3",
        );
        assert!(is_reproduced_failure(&orig, &matching_full));

        // Unqualified matching exception class also succeeds.
        let matching_simple = make_cand(
            RunStatus::Fail,
            "assertion",
            "AssertionError: expected 1 got 99",
        );
        assert!(is_reproduced_failure(&orig, &matching_simple));

        // TargetPass rejected.
        let pass = make_cand(RunStatus::Pass, "", "");
        assert!(!is_reproduced_failure(&orig, &pass));

        // HarnessError rejected.
        let harness = make_cand(RunStatus::HarnessError, "harness_error", "worker crashed");
        assert!(!is_reproduced_failure(&orig, &harness));

        // EnvironmentFailure (wall_timeout) rejected.
        let wall_timeout = make_cand(RunStatus::Timeout, "wall_timeout", "exceeded 60000ms");
        assert!(!is_reproduced_failure(&orig, &wall_timeout));

        // InstrumentationAbort (UnmanagedError and Divergence) rejected.
        let unmanaged = make_cand(RunStatus::UnmanagedError, "unmanaged", "unmanaged thread");
        assert!(!is_reproduced_failure(&orig, &unmanaged));
        let divergence = make_cand(RunStatus::Divergence, "divergence", "schedule diverged");
        assert!(!is_reproduced_failure(&orig, &divergence));

        // StepBudgetExhausted rejected.
        let step_budget = make_cand(
            RunStatus::Timeout,
            "step_budget_exhausted",
            "max_steps exceeded (1000)",
        );
        assert!(!is_reproduced_failure(&orig, &step_budget));

        // TargetNotReached rejected.
        let mut not_reached = matching_full.clone();
        not_reached.target_reached = Some(false);
        assert!(!is_reproduced_failure(&orig, &not_reached));
        let no_tests = make_cand(RunStatus::Fail, "no_tests_executed", "0 tests executed");
        assert!(!is_reproduced_failure(&orig, &no_tests));

        // Different exception class (NullPointerException vs AssertionError) rejected.
        let wrong_exc = make_cand(
            RunStatus::Fail,
            "assertion",
            "java.lang.NullPointerException: null",
        );
        assert!(!is_reproduced_failure(&orig, &wrong_exc));
        let wrong_exc_simple = make_cand(
            RunStatus::Fail,
            "assertion",
            "NullPointerException: dereferenced null",
        );
        assert!(!is_reproduced_failure(&orig, &wrong_exc_simple));

        // Different failure kind rejected.
        let wrong_kind = make_cand(RunStatus::Fail, "exception", "ValueError: bad value");
        assert!(!is_reproduced_failure(&orig, &wrong_kind));

        // Missing failure info when original had failure info is rejected.
        let mut missing_failure = matching_full.clone();
        missing_failure.failure = None;
        assert!(!is_reproduced_failure(&orig, &missing_failure));

        // Different status (Deadlock vs Fail) rejected.
        let deadlock = make_cand(RunStatus::Deadlock, "deadlock", "cycle T0 -> T1");
        assert!(!is_reproduced_failure(&orig, &deadlock));

        // Divergence original only accepts Divergence candidates.
        let mut div_orig = orig.clone();
        div_orig.status = RunStatus::Divergence;
        assert!(is_reproduced_failure(&div_orig, &divergence));
        assert!(!is_reproduced_failure(&div_orig, &matching_full));
        assert!(!is_reproduced_failure(&div_orig, &unmanaged));

        // Original with failure == None accepts TargetFailure but rejects invalid outcomes.
        let mut no_fail_info_orig = orig.clone();
        no_fail_info_orig.failure = None;
        assert!(is_reproduced_failure(&no_fail_info_orig, &matching_full));
        assert!(!is_reproduced_failure(&no_fail_info_orig, &harness));
        assert!(!is_reproduced_failure(&no_fail_info_orig, &wall_timeout));
    }

    #[test]
    fn minimize_run_rejects_unrelated_exception_and_invalid_outcomes() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().to_path_buf());

        // 4 blocks (3 switches): T0, T1, T0, T1
        let orig_steps = vec![
            step(0, DecisionKind::Run),
            step(1, DecisionKind::Run),
            step(0, DecisionKind::Run),
            step(1, DecisionKind::Run),
        ];
        let (mut orig_rec, orig_dir) =
            seed_initial_run(&store, "sigmin01", 9, RunStatus::Fail, &orig_steps);
        orig_rec.failure = Some(FailureInfo {
            kind: "assertion".to_string(),
            message: "AssertionError: expected count 2".to_string(),
            step: Some(4),
            thread: Some("T1".to_string()),
            location: None,
            deadlock: None,
            divergence: None,
        });
        store.write_run_record(&orig_dir, &orig_rec).unwrap();

        struct CustomFailureWorker;
        impl WorkerAdapter for CustomFailureWorker {
            fn build_command(
                &self,
                _req: &RunRequest,
                run_dir: &Path,
                config_path: &Path,
            ) -> Result<WorkerCommand> {
                let cfg_text = fs::read_to_string(config_path)?;
                let wcfg: WorkerConfig = serde_json::from_str(&cfg_text)?;
                let parent_prefix = if let (Some(parent_path), Some(from_step)) =
                    (&wcfg.parent_schedule_path, wcfg.fork_from_step)
                {
                    let parent_sched = Schedule::read_from_file(Path::new(parent_path))?;
                    let take_len = (from_step as usize).min(parent_sched.steps.len());
                    parent_sched.steps[..take_len].to_vec()
                } else {
                    Vec::new()
                };

                let out_steps = if parent_prefix.is_empty() {
                    vec![step(0, DecisionKind::Run)]
                } else {
                    parent_prefix
                };
                let sw = count_context_switches(&out_steps);
                let (status, kind, msg) = match sw {
                    // 0 switches -> bogus NullPointerException (must be rejected!)
                    0 => (
                        RunStatus::Fail,
                        "assertion",
                        "NullPointerException: unrelated",
                    ),
                    // 1 switch -> bogus wall_timeout (must be rejected!)
                    1 => (RunStatus::Timeout, "wall_timeout", "exceeded 60000ms"),
                    // 2 switches -> matching AssertionError (must be accepted!)
                    2 => (
                        RunStatus::Fail,
                        "assertion",
                        "AssertionError: expected count 2 got 1",
                    ),
                    _ => (RunStatus::Pass, "", ""),
                };

                let sched = Schedule::new(wcfg.seed, out_steps.clone());
                sched.write_to_file(&run_dir.join("schedule.bin"))?;
                let events = build_events_for_steps(&out_steps);
                fs::write(run_dir.join("events.jsonl"), serialize_events(&events)?)?;
                let result = WorkerResult {
                    status,
                    exit_code: if status.is_pass() { 0 } else { 1 },
                    steps: out_steps.len() as u64,
                    virtual_time_ns: 0,
                    event_count: Some(events.len() as u64),
                    event_hash: None,
                    failure: if status.is_pass() {
                        None
                    } else {
                        Some(FailureInfo {
                            kind: kind.to_string(),
                            message: msg.to_string(),
                            step: Some(out_steps.len() as u64),
                            thread: Some("T0".to_string()),
                            location: None,
                            deadlock: None,
                            divergence: None,
                        })
                    },
                    first_concurrent_step: None,
                    last_concurrent_step: None,
                    had_unmanaged: false,
                    had_external_io: false,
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
                    instrumentation_gaps: None,
                };
                fs::write(
                    run_dir.join(".worker_result.json"),
                    serde_json::to_string(&result)?,
                )?;
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), "true".to_string()],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        let cfg = MinimizeConfig {
            jobs: Some(1),
            ..MinimizeConfig::default()
        };
        let report = minimize_run(&store, &CustomFailureWorker, &orig_rec, &orig_dir, &cfg).unwrap();
        assert_eq!(report.status, "minimized");
        assert_eq!(report.original_switches, 3);
        // Must stop at 2 switches (matching AssertionError) and NOT accept 1-switch wall_timeout or 0-switch NPE!
        assert_eq!(report.minimized_switches, 2);
    }

    #[test]
    fn v_rust_01_failure_signature_matches_enforces_location_and_deadlock_site() {
        use crate::schema::{DeadlockEdge, DeadlockInfo};

        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().to_path_buf());
        let steps = vec![step(0, DecisionKind::Run), step(1, DecisionKind::Run)];
        let (mut orig, _) = seed_initial_run(&store, "vrust01a", 1, RunStatus::Fail, &steps);
        orig.failure = Some(FailureInfo {
            kind: "assertion".to_string(),
            message: "AssertionError: expected 1 got 2".to_string(),
            step: Some(2),
            thread: Some("T0".to_string()),
            location: Some(LocationInfo {
                file: "tests/test_race.py".to_string(),
                line: Some(42),
                function: Some("test_counter".to_string()),
            }),
            deadlock: None,
            divergence: None,
        });

        let with_loc = |file: &str, line: Option<u32>, function: Option<&str>| {
            let mut c = orig.clone();
            c.run_id = "cand".to_string();
            c.failure.as_mut().unwrap().message =
                "AssertionError: expected 1 got 99".to_string();
            c.failure.as_mut().unwrap().location = Some(LocationInfo {
                file: file.to_string(),
                line,
                function: function.map(str::to_string),
            });
            c
        };

        assert!(is_reproduced_failure(
            &orig,
            &with_loc("tests/test_race.py", Some(42), Some("test_counter"))
        ));
        assert!(!is_reproduced_failure(
            &orig,
            &with_loc("tests/test_race.py", Some(58), Some("test_counter"))
        ));
        assert!(!is_reproduced_failure(
            &orig,
            &with_loc("tests/test_race.py", Some(42), Some("test_other"))
        ));
        assert!(!is_reproduced_failure(
            &orig,
            &with_loc("tests/test_other.py", Some(42), Some("test_counter"))
        ));
        assert!(!is_reproduced_failure(
            &orig,
            &with_loc("tests/test_race.py", Some(42), None)
        ));

        let mut no_loc = orig.clone();
        no_loc.failure.as_mut().unwrap().location = None;
        assert!(!is_reproduced_failure(&orig, &no_loc));
        assert!(!is_reproduced_failure(&no_loc, &orig));

        // Empty function string normalizes identically to None.
        let mut orig_no_fn = orig.clone();
        orig_no_fn.failure.as_mut().unwrap().location.as_mut().unwrap().function = None;
        assert!(is_reproduced_failure(
            &orig_no_fn,
            &with_loc("tests/test_race.py", Some(42), Some(""))
        ));

        // Different deadlock resource cycles must not match each other.
        let (mut dl_orig, _) = seed_initial_run(&store, "vrust01dl", 2, RunStatus::Deadlock, &steps);
        dl_orig.failure = Some(FailureInfo {
            kind: "deadlock".to_string(),
            message: "deadlock detected".to_string(),
            step: Some(2),
            thread: Some("T0".to_string()),
            location: None,
            deadlock: Some(DeadlockInfo {
                cycle: vec![DeadlockEdge {
                    thread: "T0".to_string(),
                    holds: vec!["LockA@11".to_string()],
                    waits_for: "LockB@22".to_string(),
                }],
            }),
            divergence: None,
        });
        let mut dl_other = dl_orig.clone();
        dl_other.failure.as_mut().unwrap().deadlock = Some(DeadlockInfo {
            cycle: vec![DeadlockEdge {
                thread: "T0".to_string(),
                holds: vec!["LockC@33".to_string()],
                waits_for: "LockD@44".to_string(),
            }],
        });
        assert!(!is_reproduced_failure(&dl_orig, &dl_other));
    }

    #[test]
    fn v_rust_01_minimize_run_rejects_same_exception_at_different_location() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().to_path_buf());

        // 4 blocks (3 switches): T0, T1, T0, T1
        let orig_steps = vec![
            step(0, DecisionKind::Run),
            step(1, DecisionKind::Run),
            step(0, DecisionKind::Run),
            step(1, DecisionKind::Run),
        ];
        let (mut orig_rec, orig_dir) =
            seed_initial_run(&store, "vrust01min", 9, RunStatus::Fail, &orig_steps);
        orig_rec.failure = Some(FailureInfo {
            kind: "assertion".to_string(),
            message: "AssertionError: expected count 2".to_string(),
            step: Some(4),
            thread: Some("T1".to_string()),
            location: Some(LocationInfo {
                file: "TestSuite.java".to_string(),
                line: Some(42),
                function: Some("testTarget".to_string()),
            }),
            deadlock: None,
            divergence: None,
        });
        store.write_run_record(&orig_dir, &orig_rec).unwrap();

        struct DifferentLocationWorker;
        impl WorkerAdapter for DifferentLocationWorker {
            fn build_command(
                &self,
                _req: &RunRequest,
                run_dir: &Path,
                config_path: &Path,
            ) -> Result<WorkerCommand> {
                let cfg_text = fs::read_to_string(config_path)?;
                let wcfg: WorkerConfig = serde_json::from_str(&cfg_text)?;
                let parent_prefix = if let (Some(parent_path), Some(from_step)) =
                    (&wcfg.parent_schedule_path, wcfg.fork_from_step)
                {
                    let parent_sched = Schedule::read_from_file(Path::new(parent_path))?;
                    let take_len = (from_step as usize).min(parent_sched.steps.len());
                    parent_sched.steps[..take_len].to_vec()
                } else {
                    Vec::new()
                };

                let out_steps = if parent_prefix.is_empty() {
                    vec![step(0, DecisionKind::Run)]
                } else {
                    parent_prefix
                };
                let sw = count_context_switches(&out_steps);
                let (status, loc) = match sw {
                    // 0 switches -> same AssertionError class, DIFFERENT line in same function (must be rejected!)
                    0 => (
                        RunStatus::Fail,
                        Some(LocationInfo {
                            file: "TestSuite.java".to_string(),
                            line: Some(15),
                            function: Some("testTarget".to_string()),
                        }),
                    ),
                    // 1 switch -> same AssertionError class, DIFFERENT function/file (must be rejected!)
                    1 => (
                        RunStatus::Fail,
                        Some(LocationInfo {
                            file: "Helper.java".to_string(),
                            line: Some(88),
                            function: Some("helperCheck".to_string()),
                        }),
                    ),
                    // 2 switches -> matching AssertionError at exact original location (must be accepted!)
                    2 => (
                        RunStatus::Fail,
                        Some(LocationInfo {
                            file: "TestSuite.java".to_string(),
                            line: Some(42),
                            function: Some("testTarget".to_string()),
                        }),
                    ),
                    _ => (RunStatus::Pass, None),
                };

                let sched = Schedule::new(wcfg.seed, out_steps.clone());
                sched.write_to_file(&run_dir.join("schedule.bin"))?;
                let events = build_events_for_steps(&out_steps);
                fs::write(run_dir.join("events.jsonl"), serialize_events(&events)?)?;
                let result = WorkerResult {
                    status,
                    exit_code: if status.is_pass() { 0 } else { 1 },
                    steps: out_steps.len() as u64,
                    virtual_time_ns: 0,
                    event_count: Some(events.len() as u64),
                    event_hash: None,
                    failure: if status.is_pass() {
                        None
                    } else {
                        Some(FailureInfo {
                            kind: "assertion".to_string(),
                            message: "AssertionError: expected count 2 got 1".to_string(),
                            step: Some(out_steps.len() as u64),
                            thread: Some("T0".to_string()),
                            location: loc,
                            deadlock: None,
                            divergence: None,
                        })
                    },
                    first_concurrent_step: None,
                    last_concurrent_step: None,
                    had_unmanaged: false,
                    had_external_io: false,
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
                    instrumentation_gaps: None,
                };
                fs::write(
                    run_dir.join(".worker_result.json"),
                    serde_json::to_string(&result)?,
                )?;
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), "true".to_string()],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        let cfg = MinimizeConfig {
            jobs: Some(1),
            ..MinimizeConfig::default()
        };
        let report =
            minimize_run(&store, &DifferentLocationWorker, &orig_rec, &orig_dir, &cfg).unwrap();
        assert_eq!(report.status, "minimized");
        assert_eq!(report.original_switches, 3);
        assert_eq!(report.minimized_switches, 2);
    }
}
