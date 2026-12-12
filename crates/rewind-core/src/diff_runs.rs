use crate::events::format_event_summary;
use crate::schema::{CanonicalEvent, EventKind, RunRecord, RunStatus};
use crate::store::resolve_store_for_run;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunDiffSideSummary {
    pub run_id: String,
    pub status: RunStatus,
    pub strategy: String,
    pub seed: u64,
    pub steps: u64,
    pub virtual_time_ns: u64,
    pub event_count: u64,
    pub target: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventDivergenceDetail {
    pub index: usize,
    pub step: u64,
    pub diff_fields: Vec<String>,
    pub event_a: Option<CanonicalEvent>,
    pub event_b: Option<CanonicalEvent>,
    pub summary_a: String,
    pub summary_b: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlignedEventDiffRow {
    pub index: usize,
    pub is_divergence: bool,
    pub diff_fields: Vec<String>,
    pub event_a: Option<CanonicalEvent>,
    pub event_b: Option<CanonicalEvent>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LockResourceDiff {
    pub res: String,
    pub acquires_a: usize,
    pub acquires_b: usize,
    pub blocks_a: usize,
    pub blocks_b: usize,
    pub releases_a: usize,
    pub releases_b: usize,
    pub threads_a: Vec<String>,
    pub threads_b: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LockDiffSummary {
    pub only_blocked_in_a: Vec<String>,
    pub only_blocked_in_b: Vec<String>,
    pub resource_diffs: Vec<LockResourceDiff>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FieldAccessDiff {
    pub res: String,
    pub reads_a: usize,
    pub writes_a: usize,
    pub reads_b: usize,
    pub writes_b: usize,
    pub writers_a: Vec<String>,
    pub writers_b: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClockDiffSummary {
    pub virtual_time_ns_a: u64,
    pub virtual_time_ns_b: u64,
    pub time_delta_ns: i64,
    pub clock_jumps_a: usize,
    pub clock_jumps_b: usize,
    pub sleeps_a: usize,
    pub sleeps_b: usize,
    pub first_time_mismatch_step: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunDiffReport {
    pub identical: bool,
    pub run_a: RunDiffSideSummary,
    pub run_b: RunDiffSideSummary,
    pub context_size: usize,
    pub first_divergence: Option<EventDivergenceDetail>,
    pub context_rows: Vec<AlignedEventDiffRow>,
    pub locks: LockDiffSummary,
    pub fields: Vec<FieldAccessDiff>,
    pub clock: ClockDiffSummary,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunDiffOutcome {
    pub report: RunDiffReport,
    pub store_dir_a: PathBuf,
    pub store_dir_b: PathBuf,
}

fn side_summary(rec: &RunRecord) -> RunDiffSideSummary {
    RunDiffSideSummary {
        run_id: rec.run_id.clone(),
        status: rec.status,
        strategy: rec.strategy.to_string(),
        seed: rec.seed,
        steps: rec.steps,
        virtual_time_ns: rec.virtual_time_ns,
        event_count: rec.event_count,
        target: rec.target.clone(),
    }
}

/// Return the differing field names between two aligned canonical events.
pub fn diff_event_fields(a: &CanonicalEvent, b: &CanonicalEvent) -> Vec<String> {
    // Ignore seed metadata differences on the initial RUN_START banner so runs
    // explored under different seeds do not spuriously diverge at index 0.
    let ignore_seed_detail = a.step == 0
        && b.step == 0
        && a.kind == EventKind::RunStart
        && b.kind == EventKind::RunStart
        && a.detail.starts_with("seed=")
        && b.detail.starts_with("seed=");

    let mut fields = Vec::new();
    if a.step != b.step {
        fields.push("step".to_string());
    }
    if a.tid != b.tid {
        fields.push("thread".to_string());
    }
    if a.kind != b.kind {
        fields.push("kind".to_string());
    }
    if a.op != b.op {
        fields.push("op".to_string());
    }
    if a.loc != b.loc {
        fields.push("loc".to_string());
    }
    if a.res != b.res {
        fields.push("res".to_string());
    }
    if !ignore_seed_detail && a.detail != b.detail {
        fields.push("detail".to_string());
    }
    fields
}

fn compare_aligned_index<'a>(
    events_a: &'a [CanonicalEvent],
    events_b: &'a [CanonicalEvent],
    idx: usize,
) -> (Option<&'a CanonicalEvent>, Option<&'a CanonicalEvent>, Vec<String>) {
    let ea = events_a.get(idx);
    let eb = events_b.get(idx);
    let diff_fields = match (ea, eb) {
        (Some(a), Some(b)) => diff_event_fields(a, b),
        (Some(_), None) | (None, Some(_)) => vec!["eof".to_string()],
        (None, None) => Vec::new(),
    };
    (ea, eb, diff_fields)
}

#[derive(Default)]
struct LockAccum {
    acquires_a: usize,
    acquires_b: usize,
    blocks_a: usize,
    blocks_b: usize,
    releases_a: usize,
    releases_b: usize,
    threads_a: BTreeSet<String>,
    threads_b: BTreeSet<String>,
}

fn record_lock_events(
    map: &mut BTreeMap<String, LockAccum>,
    events: &[CanonicalEvent],
    is_a: bool,
) {
    for ev in events {
        if !matches!(
            ev.kind,
            EventKind::SyncTry
                | EventKind::SyncAcquire
                | EventKind::SyncBlock
                | EventKind::SyncRelease
        ) || ev.res.is_empty()
        {
            continue;
        }
        let entry = map.entry(ev.res.clone()).or_default();
        let (acquires, blocks, releases, threads) = if is_a {
            (
                &mut entry.acquires_a,
                &mut entry.blocks_a,
                &mut entry.releases_a,
                &mut entry.threads_a,
            )
        } else {
            (
                &mut entry.acquires_b,
                &mut entry.blocks_b,
                &mut entry.releases_b,
                &mut entry.threads_b,
            )
        };
        if !ev.tid.is_empty() {
            threads.insert(ev.tid.clone());
        }
        match ev.kind {
            EventKind::SyncAcquire => *acquires += 1,
            EventKind::SyncBlock => *blocks += 1,
            EventKind::SyncRelease => *releases += 1,
            EventKind::SyncTry => {}
            _ => unreachable!(),
        }
    }
}

fn compute_lock_diff(events_a: &[CanonicalEvent], events_b: &[CanonicalEvent]) -> LockDiffSummary {
    let mut map: BTreeMap<String, LockAccum> = BTreeMap::new();
    record_lock_events(&mut map, events_a, true);
    record_lock_events(&mut map, events_b, false);

    let mut only_blocked_in_a = Vec::new();
    let mut only_blocked_in_b = Vec::new();
    let mut resource_diffs = Vec::new();

    for (res, acc) in map {
        if acc.blocks_a > 0 && acc.blocks_b == 0 {
            only_blocked_in_a.push(res.clone());
        }
        if acc.blocks_b > 0 && acc.blocks_a == 0 {
            only_blocked_in_b.push(res.clone());
        }
        if acc.acquires_a != acc.acquires_b
            || acc.blocks_a != acc.blocks_b
            || acc.releases_a != acc.releases_b
            || acc.threads_a != acc.threads_b
        {
            resource_diffs.push(LockResourceDiff {
                res,
                acquires_a: acc.acquires_a,
                acquires_b: acc.acquires_b,
                blocks_a: acc.blocks_a,
                blocks_b: acc.blocks_b,
                releases_a: acc.releases_a,
                releases_b: acc.releases_b,
                threads_a: acc.threads_a.into_iter().collect(),
                threads_b: acc.threads_b.into_iter().collect(),
            });
        }
    }

    LockDiffSummary {
        only_blocked_in_a,
        only_blocked_in_b,
        resource_diffs,
    }
}

#[derive(Default)]
struct FieldAccum {
    reads_a: usize,
    writes_a: usize,
    reads_b: usize,
    writes_b: usize,
    writers_a: BTreeSet<String>,
    writers_b: BTreeSet<String>,
}

fn record_field_events(
    map: &mut BTreeMap<String, FieldAccum>,
    events: &[CanonicalEvent],
    is_a: bool,
) {
    for ev in events {
        if !matches!(ev.kind, EventKind::MemRead | EventKind::MemWrite) {
            continue;
        }
        let key = if !ev.res.is_empty() {
            &ev.res
        } else {
            &ev.loc
        };
        if key.is_empty() {
            continue;
        }
        let entry = map.entry(key.clone()).or_default();
        let (reads, writes, writers) = if is_a {
            (&mut entry.reads_a, &mut entry.writes_a, &mut entry.writers_a)
        } else {
            (&mut entry.reads_b, &mut entry.writes_b, &mut entry.writers_b)
        };
        match ev.kind {
            EventKind::MemRead => *reads += 1,
            EventKind::MemWrite => {
                *writes += 1;
                if !ev.tid.is_empty() {
                    writers.insert(ev.tid.clone());
                }
            }
            _ => unreachable!(),
        }
    }
}

fn compute_field_diffs(
    events_a: &[CanonicalEvent],
    events_b: &[CanonicalEvent],
) -> Vec<FieldAccessDiff> {
    let mut map: BTreeMap<String, FieldAccum> = BTreeMap::new();
    record_field_events(&mut map, events_a, true);
    record_field_events(&mut map, events_b, false);

    let mut diffs = Vec::new();
    for (res, acc) in map {
        if acc.reads_a != acc.reads_b
            || acc.writes_a != acc.writes_b
            || acc.writers_a != acc.writers_b
        {
            diffs.push(FieldAccessDiff {
                res,
                reads_a: acc.reads_a,
                writes_a: acc.writes_a,
                reads_b: acc.reads_b,
                writes_b: acc.writes_b,
                writers_a: acc.writers_a.into_iter().collect(),
                writers_b: acc.writers_b.into_iter().collect(),
            });
        }
    }
    diffs
}

fn compute_clock_diff(
    rec_a: &RunRecord,
    events_a: &[CanonicalEvent],
    rec_b: &RunRecord,
    events_b: &[CanonicalEvent],
) -> ClockDiffSummary {
    let virtual_time_ns_a = rec_a
        .virtual_time_ns
        .max(events_a.last().map(|e| e.t).unwrap_or(0));
    let virtual_time_ns_b = rec_b
        .virtual_time_ns
        .max(events_b.last().map(|e| e.t).unwrap_or(0));
    let time_delta_ns = (i128::from(virtual_time_ns_b) - i128::from(virtual_time_ns_a))
        .clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64;

    let clock_jumps_a = events_a
        .iter()
        .filter(|e| e.kind == EventKind::ClockJump)
        .count();
    let clock_jumps_b = events_b
        .iter()
        .filter(|e| e.kind == EventKind::ClockJump)
        .count();
    let sleeps_a = events_a
        .iter()
        .filter(|e| e.kind == EventKind::Sleep)
        .count();
    let sleeps_b = events_b
        .iter()
        .filter(|e| e.kind == EventKind::Sleep)
        .count();

    let first_time_mismatch_step = events_a
        .iter()
        .zip(events_b.iter())
        .find(|(a, b)| a.t != b.t)
        .map(|(a, b)| a.step.min(b.step));

    ClockDiffSummary {
        virtual_time_ns_a,
        virtual_time_ns_b,
        time_delta_ns,
        clock_jumps_a,
        clock_jumps_b,
        sleeps_a,
        sleeps_b,
        first_time_mismatch_step,
    }
}

/// Compare two runs and their canonical event traces step-by-step.
pub fn diff_runs(
    rec_a: &RunRecord,
    events_a: &[CanonicalEvent],
    rec_b: &RunRecord,
    events_b: &[CanonicalEvent],
    context: usize,
) -> RunDiffReport {
    let max_len = events_a.len().max(events_b.len());
    let mut first_divergence = None;

    for idx in 0..max_len {
        let (ea, eb, diff_fields) = compare_aligned_index(events_a, events_b, idx);
        if !diff_fields.is_empty() {
            let step = match (ea, eb) {
                (Some(a), Some(b)) => a.step.min(b.step),
                (Some(a), None) => a.step,
                (None, Some(b)) => b.step,
                (None, None) => 0,
            };
            let summary_a = ea
                .map(format_event_summary)
                .unwrap_or_else(|| "<EOF>".to_string());
            let summary_b = eb
                .map(format_event_summary)
                .unwrap_or_else(|| "<EOF>".to_string());
            first_divergence = Some(EventDivergenceDetail {
                index: idx,
                step,
                diff_fields,
                event_a: ea.cloned(),
                event_b: eb.cloned(),
                summary_a,
                summary_b,
            });
            break;
        }
    }

    let context_rows = if let Some(div) = &first_divergence {
        let start = div.index.saturating_sub(context);
        let end = div.index.saturating_add(context).saturating_add(1).min(max_len);
        (start..end)
            .map(|idx| {
                let (ea, eb, diff_fields) = compare_aligned_index(events_a, events_b, idx);
                AlignedEventDiffRow {
                    index: idx,
                    is_divergence: idx == div.index,
                    diff_fields,
                    event_a: ea.cloned(),
                    event_b: eb.cloned(),
                }
            })
            .collect()
    } else {
        Vec::new()
    };

    RunDiffReport {
        identical: first_divergence.is_none(),
        run_a: side_summary(rec_a),
        run_b: side_summary(rec_b),
        context_size: context,
        first_divergence,
        context_rows,
        locks: compute_lock_diff(events_a, events_b),
        fields: compute_field_diffs(events_a, events_b),
        clock: compute_clock_diff(rec_a, events_a, rec_b, events_b),
    }
}

/// Resolve both runs from their respective stores, load their canonical events, and diff them.
pub fn diff_runs_from_store(
    run_a: &str,
    run_b: &str,
    store: Option<&Path>,
    working_dir: Option<&Path>,
    context: usize,
) -> Result<RunDiffOutcome> {
    let (store_a, rec_a, dir_a, store_dir_a) = resolve_store_for_run(run_a, store, working_dir)?;
    let (store_b, rec_b, dir_b, store_dir_b) = resolve_store_for_run(run_b, store, working_dir)?;

    let (events_a, _) = store_a.read_run_events(&dir_a)?;
    let (events_b, _) = store_b.read_run_events(&dir_b)?;

    let report = diff_runs(&rec_a, &events_a, &rec_b, &events_b, context);
    Ok(RunDiffOutcome {
        report,
        store_dir_a,
        store_dir_b,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::serialize_events;
    use crate::schema::{
        PerturbationConfig, RuntimeKind, StrategyKind, DEFAULT_LOCALE, DEFAULT_TIMEZONE,
        DEFAULT_VIRTUAL_CPUS,
    };
    use crate::store::RunStore;
    use std::fs;
    use tempfile::tempdir;

    fn make_record(run_id: &str, status: RunStatus, seed: u64, steps: u64) -> RunRecord {
        RunRecord {
            format_version: 1,
            run_id: run_id.to_string(),
            runtime: RuntimeKind::Jvm,
            runtime_version: "21".to_string(),
            target: "com.example.CounterTest#testRace".to_string(),
            command: vec!["java".to_string()],
            inputs_hash: "sha256:1111".to_string(),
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
            virtual_time_ns: 0,
            event_count: 0,
            event_hash: "sha256:2222".to_string(),
            failure: None,
            started_at_utc: "2026-12-09T00:00:00Z".to_string(),
            duration_ms: 10,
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

    fn make_event(
        step: u64,
        t: u64,
        tid: &str,
        kind: EventKind,
        op: &str,
        loc: &str,
        res: &str,
        detail: &str,
    ) -> CanonicalEvent {
        CanonicalEvent {
            step,
            t,
            tid: tid.to_string(),
            kind,
            op: op.to_string(),
            loc: loc.to_string(),
            res: res.to_string(),
            detail: detail.to_string(),
        }
    }

    #[test]
    fn diff_runs_ignores_run_start_seed_detail_and_reports_identical() {
        let mut rec_a = make_record("run_a", RunStatus::Pass, 101, 3);
        let mut rec_b = make_record("run_b", RunStatus::Pass, 202, 3);
        rec_a.event_count = 4;
        rec_b.event_count = 4;
        rec_a.virtual_time_ns = 1_000;
        rec_b.virtual_time_ns = 1_000;

        let events_a = vec![
            make_event(0, 0, "main", EventKind::RunStart, "start", "", "", "seed=101"),
            make_event(1, 100, "T1", EventKind::SyncAcquire, "lock", "A.java:10", "lockA", ""),
            make_event(2, 200, "T1", EventKind::MemWrite, "putfield", "A.java:11", "Counter.n", ""),
            make_event(3, 1_000, "T1", EventKind::SyncRelease, "unlock", "A.java:12", "lockA", ""),
        ];
        let mut events_b = events_a.clone();
        events_b[0].detail = "seed=202".to_string();

        let report = diff_runs(&rec_a, &events_a, &rec_b, &events_b, 2);
        assert!(report.identical);
        assert!(report.first_divergence.is_none());
        assert!(report.context_rows.is_empty());
        assert!(report.locks.only_blocked_in_a.is_empty());
        assert!(report.locks.only_blocked_in_b.is_empty());
        assert!(report.locks.resource_diffs.is_empty());
        assert!(report.fields.is_empty());
        assert_eq!(report.clock.time_delta_ns, 0);
        assert_eq!(report.clock.first_time_mismatch_step, None);
    }

    #[test]
    fn diff_runs_pinpoints_first_divergence_context_and_lock_field_clock_summaries() {
        let mut rec_a = make_record("run_pass", RunStatus::Pass, 1, 7);
        let mut rec_b = make_record("run_fail", RunStatus::Fail, 2, 7);
        rec_a.virtual_time_ns = 100;
        rec_b.virtual_time_ns = 200;

        let events_a = vec![
            make_event(0, 0, "main", EventKind::RunStart, "start", "", "", "seed=1"),
            make_event(1, 50, "T1", EventKind::SyncTry, "tryLock", "L.java:10", "sharedLock", ""),
            make_event(2, 100, "T1", EventKind::SyncAcquire, "lock", "L.java:10", "sharedLock", ""),
            make_event(3, 150, "T1", EventKind::MemRead, "getfield", "L.java:11", "Counter.val", ""),
            make_event(4, 200, "T1", EventKind::SyncBlock, "wait", "L.java:12", "lockOnlyA", ""),
            make_event(5, 250, "T1", EventKind::Sleep, "sleep", "L.java:13", "", "10ms"),
            make_event(6, 500, "T1", EventKind::SyncRelease, "unlock", "L.java:14", "sharedLock", ""),
        ];
        let events_b = vec![
            make_event(0, 0, "main", EventKind::RunStart, "start", "", "", "seed=2"),
            make_event(1, 50, "T1", EventKind::SyncTry, "tryLock", "L.java:10", "sharedLock", ""),
            make_event(2, 120, "T1", EventKind::SyncAcquire, "lock", "L.java:10", "sharedLock", ""),
            make_event(3, 180, "T2", EventKind::MemWrite, "putfield", "L.java:20", "Counter.val", "val=99"),
            make_event(4, 220, "T2", EventKind::SyncBlock, "wait", "L.java:21", "lockOnlyB", ""),
            make_event(5, 320, "T2", EventKind::ClockJump, "advance", "L.java:22", "", "100ns"),
            make_event(6, 900, "T2", EventKind::MemRead, "getfield", "Fallback.java:7", "", ""),
        ];

        let report = diff_runs(&rec_a, &events_a, &rec_b, &events_b, 1);
        assert!(!report.identical);

        let div = report.first_divergence.as_ref().expect("expected divergence");
        assert_eq!(div.index, 3);
        assert_eq!(div.step, 3);
        assert_eq!(div.diff_fields, vec!["thread", "kind", "op", "loc", "detail"]);
        assert_eq!(div.event_a.as_ref().unwrap().tid, "T1");
        assert_eq!(div.event_b.as_ref().unwrap().tid, "T2");
        assert!(div.summary_a.contains("T1 MEM_READ getfield"));
        assert!(div.summary_b.contains("T2 MEM_WRITE putfield"));

        // Context window of size 1 around index 3 => indices 2, 3, 4.
        assert_eq!(report.context_rows.len(), 3);
        assert_eq!(report.context_rows[0].index, 2);
        assert!(!report.context_rows[0].is_divergence);
        assert!(report.context_rows[0].diff_fields.is_empty());
        assert_eq!(report.context_rows[1].index, 3);
        assert!(report.context_rows[1].is_divergence);
        assert_eq!(report.context_rows[2].index, 4);
        assert!(!report.context_rows[2].is_divergence);
        assert_eq!(report.context_rows[2].diff_fields, vec!["thread", "loc", "res"]);

        // Lock summary checks.
        assert_eq!(report.locks.only_blocked_in_a, vec!["lockOnlyA"]);
        assert_eq!(report.locks.only_blocked_in_b, vec!["lockOnlyB"]);
        assert_eq!(report.locks.resource_diffs.len(), 3);
        assert_eq!(report.locks.resource_diffs[0].res, "lockOnlyA");
        assert_eq!(report.locks.resource_diffs[1].res, "lockOnlyB");
        assert_eq!(report.locks.resource_diffs[2].res, "sharedLock");
        assert_eq!(report.locks.resource_diffs[2].releases_a, 1);
        assert_eq!(report.locks.resource_diffs[2].releases_b, 0);

        // Field summary checks (sorted: Counter.val then Fallback.java:7).
        assert_eq!(report.fields.len(), 2);
        assert_eq!(report.fields[0].res, "Counter.val");
        assert_eq!(report.fields[0].reads_a, 1);
        assert_eq!(report.fields[0].writes_a, 0);
        assert_eq!(report.fields[0].reads_b, 0);
        assert_eq!(report.fields[0].writes_b, 1);
        assert!(report.fields[0].writers_a.is_empty());
        assert_eq!(report.fields[0].writers_b, vec!["T2"]);

        assert_eq!(report.fields[1].res, "Fallback.java:7");
        assert_eq!(report.fields[1].reads_a, 0);
        assert_eq!(report.fields[1].reads_b, 1);

        // Clock summary checks.
        assert_eq!(report.clock.virtual_time_ns_a, 500);
        assert_eq!(report.clock.virtual_time_ns_b, 900);
        assert_eq!(report.clock.time_delta_ns, 400);
        assert_eq!(report.clock.clock_jumps_a, 0);
        assert_eq!(report.clock.clock_jumps_b, 1);
        assert_eq!(report.clock.sleeps_a, 1);
        assert_eq!(report.clock.sleeps_b, 0);
        assert_eq!(report.clock.first_time_mismatch_step, Some(2));
    }

    #[test]
    fn diff_runs_handles_eof_prefix_divergence() {
        let rec_a = make_record("short_a", RunStatus::Pass, 1, 1);
        let rec_b = make_record("long_b", RunStatus::Fail, 1, 2);

        let events_a = vec![
            make_event(0, 0, "main", EventKind::RunStart, "start", "", "", "seed=1"),
            make_event(1, 10, "T1", EventKind::Step, "yield", "App.java:5", "", ""),
        ];
        let mut events_b = events_a.clone();
        events_b.push(make_event(2, 20, "T1", EventKind::RunEnd, "end", "", "", "fail"));

        let report = diff_runs(&rec_a, &events_a, &rec_b, &events_b, 1);
        assert!(!report.identical);

        let div = report.first_divergence.as_ref().expect("expected EOF divergence");
        assert_eq!(div.index, 2);
        assert_eq!(div.step, 2);
        assert_eq!(div.diff_fields, vec!["eof"]);
        assert!(div.event_a.is_none());
        assert!(div.event_b.is_some());
        assert_eq!(div.summary_a, "<EOF>");
        assert!(div.summary_b.contains("T1 RUN_END end"));

        assert_eq!(report.context_rows.len(), 2);
        assert_eq!(report.context_rows[0].index, 1);
        assert!(!report.context_rows[0].is_divergence);
        assert_eq!(report.context_rows[1].index, 2);
        assert!(report.context_rows[1].is_divergence);
        assert_eq!(report.context_rows[1].diff_fields, vec!["eof"]);
        assert!(report.context_rows[1].event_a.is_none());
        assert!(report.context_rows[1].event_b.is_some());
    }

    #[test]
    fn diff_runs_from_store_auto_resolves_across_multiple_stores() {
        let tmp = tempdir().unwrap();
        let store_rt_dir = tmp.path().join(".rewind-rt/runs");
        let store_gradle_dir = tmp.path().join(".rewind/runs");

        let store_rt = RunStore::new(store_rt_dir.clone());
        let store_gradle = RunStore::new(store_gradle_dir.clone());

        let (id_a, dir_a) = store_rt.allocate_run_dir("abcd1111").unwrap();
        let (id_b, dir_b) = store_gradle.allocate_run_dir("efgh2222").unwrap();

        let events_a = vec![
            make_event(0, 0, "main", EventKind::RunStart, "start", "", "", "seed=10"),
            make_event(1, 50, "T1", EventKind::MemWrite, "putfield", "C.java:8", "C.count", ""),
        ];
        let events_b = vec![
            make_event(0, 0, "main", EventKind::RunStart, "start", "", "", "seed=20"),
            make_event(1, 75, "T2", EventKind::MemWrite, "putfield", "C.java:8", "C.count", ""),
        ];

        let mut rec_a = make_record(&id_a, RunStatus::Pass, 10, 1);
        rec_a.event_count = events_a.len() as u64;
        rec_a.virtual_time_ns = 50;
        let mut rec_b = make_record(&id_b, RunStatus::Fail, 20, 1);
        rec_b.event_count = events_b.len() as u64;
        rec_b.virtual_time_ns = 75;

        store_rt.write_run_record(&dir_a, &rec_a).unwrap();
        store_gradle.write_run_record(&dir_b, &rec_b).unwrap();
        fs::write(dir_a.join("events.jsonl"), serialize_events(&events_a).unwrap()).unwrap();
        fs::write(dir_b.join("events.jsonl"), serialize_events(&events_b).unwrap()).unwrap();

        let outcome =
            diff_runs_from_store("abcd", "efgh", None, Some(tmp.path()), 1).unwrap();
        assert_eq!(outcome.store_dir_a, store_rt_dir);
        assert_eq!(outcome.store_dir_b, store_gradle_dir);
        assert_eq!(outcome.report.run_a.run_id, "abcd1111");
        assert_eq!(outcome.report.run_b.run_id, "efgh2222");
        assert!(!outcome.report.identical);

        let div = outcome.report.first_divergence.as_ref().unwrap();
        assert_eq!(div.index, 1);
        assert_eq!(div.diff_fields, vec!["thread"]);
        assert_eq!(outcome.report.clock.time_delta_ns, 25);
        assert_eq!(outcome.report.clock.first_time_mismatch_step, Some(1));
    }
}
