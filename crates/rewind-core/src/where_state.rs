use anyhow::{bail, Context, Result};
use crate::schema::{CanonicalEvent, EventKind, FailureInfo, RunRecord, RunStatus};
use crate::store::RunStore;
use serde::Serialize;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader};

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadStateKind {
    Runnable,
    Blocked,
    Sleeping,
    Finished,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ThreadSnapshot {
    pub state: ThreadStateKind,
    pub last_loc: String,
    pub last_op: String,
    pub held_resources: Vec<String>,
    pub waiting_on: Option<String>,
}

impl Default for ThreadSnapshot {
    fn default() -> Self {
        Self {
            state: ThreadStateKind::Runnable,
            last_loc: String::new(),
            last_op: String::new(),
            held_resources: Vec::new(),
            waiting_on: None,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct WhereSnapshot {
    pub run_id: String,
    pub target: String,
    pub run_status: RunStatus,
    pub max_step: u64,
    pub step: u64,
    pub active_thread: Option<String>,
    pub virtual_time_ns: u64,
    pub event_at_step: Option<CanonicalEvent>,
    pub surrounding_events: Vec<CanonicalEvent>,
    pub threads: BTreeMap<String, ThreadSnapshot>,
    pub failure: Option<FailureInfo>,
}

/// Load `run.json` and reconstruct thread/resource state at `step` by streaming `events.jsonl`.
pub fn reconstruct_where_from_store(
    store: &RunStore,
    run_id_or_prefix: &str,
    step: u64,
    context_window: u64,
) -> Result<WhereSnapshot> {
    let (record, run_dir) = store.read_run_record(run_id_or_prefix)?;
    let events_path = run_dir.join("events.jsonl");
    let file = File::open(&events_path)
        .with_context(|| format!("failed to open {}", events_path.display()))?;
    let reader = BufReader::new(file);

    let win_start = step.saturating_sub(context_window);
    let win_end = step.saturating_add(context_window);

    let events_iter = reader
        .lines()
        .enumerate()
        .filter_map(|(idx, line_res)| match line_res {
            Ok(line) if line.is_empty() => None,
            Ok(line) => Some(
                serde_json::from_str::<CanonicalEvent>(&line)
                    .with_context(|| format!("failed to parse event at line {}", idx + 1)),
            ),
            Err(e) => Some(Err(e).context("failed reading events.jsonl")),
        });

    reconstruct_where_from_iter(&record, step, win_start, win_end, events_iter)
}

/// Reconstruct state at `step` from an iterator of `CanonicalEvent`s.
/// Stops reading once `ev.step > win_end`.
pub fn reconstruct_where_from_iter<I>(
    record: &RunRecord,
    step: u64,
    win_start: u64,
    win_end: u64,
    events: I,
) -> Result<WhereSnapshot>
where
    I: IntoIterator<Item = Result<CanonicalEvent>>,
{
    let mut threads: BTreeMap<String, ThreadSnapshot> = BTreeMap::new();
    let mut active_thread: Option<String> = None;
    let mut virtual_time_ns: u64 = 0;
    let mut event_at_step: Option<CanonicalEvent> = None;
    let mut surrounding_events: Vec<CanonicalEvent> = Vec::new();
    let mut max_seen_step: Option<u64> = None;

    for ev_res in events {
        let ev = ev_res?;
        max_seen_step = Some(max_seen_step.map_or(ev.step, |m| m.max(ev.step)));

        if ev.step > win_end {
            break;
        }

        if ev.step >= win_start && ev.step <= win_end {
            surrounding_events.push(ev.clone());
        }

        if ev.step <= step {
            apply_event(&ev, &mut threads, &mut active_thread, &mut virtual_time_ns);
            if ev.step == step {
                event_at_step = Some(ev);
            }
        }
    }

    let max_observed = max_seen_step.unwrap_or(record.steps);
    if step > record.steps && step > max_observed {
        bail!(
            "requested step {step} exceeds max step {} in run '{}'",
            record.steps.max(max_observed),
            record.run_id
        );
    }

    Ok(WhereSnapshot {
        run_id: record.run_id.clone(),
        target: record.target.clone(),
        run_status: record.status,
        max_step: record.steps,
        step,
        active_thread,
        virtual_time_ns,
        event_at_step,
        surrounding_events,
        threads,
        failure: record.failure.clone(),
    })
}

fn apply_event(
    ev: &CanonicalEvent,
    threads: &mut BTreeMap<String, ThreadSnapshot>,
    active_thread: &mut Option<String>,
    virtual_time_ns: &mut u64,
) {
    *virtual_time_ns = ev.t;
    if !ev.tid.is_empty() {
        *active_thread = Some(ev.tid.clone());
    }

    match ev.kind {
        EventKind::RunStart => {
            if !ev.tid.is_empty() {
                let st = threads.entry(ev.tid.clone()).or_default();
                st.state = ThreadStateKind::Runnable;
                update_loc_op(st, ev);
            }
        }
        EventKind::ThreadCreate => {
            if !ev.tid.is_empty() {
                let st = threads.entry(ev.tid.clone()).or_default();
                st.state = ThreadStateKind::Runnable;
                st.waiting_on = None;
                update_loc_op(st, ev);
            }
            if !ev.res.is_empty() {
                threads.entry(ev.res.clone()).or_insert_with(|| ThreadSnapshot {
                    state: ThreadStateKind::Runnable,
                    last_loc: String::new(),
                    last_op: "thread.created".to_string(),
                    held_resources: Vec::new(),
                    waiting_on: None,
                });
            }
        }
        EventKind::ThreadStart => {
            if !ev.tid.is_empty() {
                let st = threads.entry(ev.tid.clone()).or_default();
                st.state = ThreadStateKind::Runnable;
                st.waiting_on = None;
                update_loc_op(st, ev);
            }
        }
        EventKind::ThreadEnd => {
            if !ev.tid.is_empty() {
                let st = threads.entry(ev.tid.clone()).or_default();
                st.state = ThreadStateKind::Finished;
                st.waiting_on = None;
                update_loc_op(st, ev);

                // Unblock any threads waiting in thread.join on this thread.
                for other in threads.values_mut() {
                    if other.state == ThreadStateKind::Blocked
                        && other.waiting_on.as_deref() == Some(ev.tid.as_str())
                    {
                        other.state = ThreadStateKind::Runnable;
                        other.waiting_on = None;
                    }
                }
            }
        }
        EventKind::Step
        | EventKind::SyncTry
        | EventKind::MemRead
        | EventKind::MemWrite
        | EventKind::Random
        | EventKind::Unmanaged
        | EventKind::ExternalIo => {
            if !ev.tid.is_empty() {
                let st = threads.entry(ev.tid.clone()).or_default();
                st.state = ThreadStateKind::Runnable;
                st.waiting_on = None;
                update_loc_op(st, ev);
            }
        }
        EventKind::SyncAcquire => {
            if !ev.tid.is_empty() {
                let st = threads.entry(ev.tid.clone()).or_default();
                st.state = ThreadStateKind::Runnable;
                st.waiting_on = None;
                update_loc_op(st, ev);
                if !ev.res.is_empty() && !st.held_resources.contains(&ev.res) {
                    st.held_resources.push(ev.res.clone());
                }
            }
        }
        EventKind::SyncBlock => {
            if !ev.tid.is_empty() {
                let st = threads.entry(ev.tid.clone()).or_default();
                st.state = ThreadStateKind::Blocked;
                st.waiting_on = if ev.res.is_empty() {
                    None
                } else {
                    Some(ev.res.clone())
                };
                update_loc_op(st, ev);
            }
        }
        EventKind::SyncRelease => {
            if !ev.tid.is_empty() {
                let st = threads.entry(ev.tid.clone()).or_default();
                st.state = ThreadStateKind::Runnable;
                st.waiting_on = None;
                update_loc_op(st, ev);
                if !ev.res.is_empty() {
                    st.held_resources.retain(|r| r != &ev.res);
                }
            }
            wake_waiters_from_release(ev, threads);
        }
        EventKind::Sleep => {
            if !ev.tid.is_empty() {
                let st = threads.entry(ev.tid.clone()).or_default();
                st.state = ThreadStateKind::Sleeping;
                st.waiting_on = if ev.res.is_empty() {
                    None
                } else {
                    Some(ev.res.clone())
                };
                update_loc_op(st, ev);
            }
        }
        EventKind::ClockJump => {
            // Virtual time already updated; thread execution resumes on subsequent step.
        }
        EventKind::Deadlock | EventKind::Timeout | EventKind::RunEnd => {
            if !ev.tid.is_empty() {
                let st = threads.entry(ev.tid.clone()).or_default();
                if !ev.loc.is_empty() {
                    st.last_loc = ev.loc.clone();
                }
                if ev.kind != EventKind::RunEnd && !ev.op.is_empty() {
                    st.last_op = ev.op.clone();
                }
            }
        }
    }
}

fn update_loc_op(st: &mut ThreadSnapshot, ev: &CanonicalEvent) {
    if !ev.loc.is_empty() {
        st.last_loc = ev.loc.clone();
    }
    if !ev.op.is_empty() {
        st.last_op = ev.op.clone();
    }
}

fn wake_waiters_from_release(ev: &CanonicalEvent, threads: &mut BTreeMap<String, ThreadSnapshot>) {
    if let Some(woke_list) = ev.detail.strip_prefix("woke=") {
        for tid in woke_list.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(w) = threads.get_mut(tid) {
                if w.state == ThreadStateKind::Blocked {
                    w.state = ThreadStateKind::Runnable;
                    w.waiting_on = None;
                }
            }
        }
        return;
    }
    if ev.op == "event.set" && !ev.res.is_empty() {
        for w in threads.values_mut() {
            if w.state == ThreadStateKind::Blocked && w.waiting_on.as_deref() == Some(ev.res.as_str())
            {
                w.state = ThreadStateKind::Runnable;
                w.waiting_on = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::serialize_events;
    use crate::schema::{
        PerturbationConfig, RuntimeKind, StrategyKind, DEFAULT_LOCALE, DEFAULT_TIMEZONE,
        DEFAULT_VIRTUAL_CPUS,
    };
    use std::fs;
    use tempfile::tempdir;

    fn make_record(run_id: &str, steps: u64, status: RunStatus) -> RunRecord {
        RunRecord {
            format_version: 1,
            run_id: run_id.to_string(),
            runtime: RuntimeKind::Python,
            runtime_version: "3.13.0".to_string(),
            target: "tests/test_sync.py::test_deadlock".to_string(),
            command: vec!["python".to_string()],
            inputs_hash: "sha256:0000".to_string(),
            strategy: StrategyKind::Pct,
            seed: 7,
            depth: 3,
            max_steps: 1000,
            timeout_virtual_ns: 30_000_000_000,
            parent_run_id: None,
            fork_from_step: None,
            status,
            exit_code: 1,
            steps,
            virtual_time_ns: 50_000_000,
            event_count: 0,
            event_hash: "sha256:1111".to_string(),
            failure: None,
            started_at_utc: "2026-12-07T00:00:00Z".to_string(),
            duration_ms: 12,
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            granularity: "full".to_string(),
            virtual_cpus: DEFAULT_VIRTUAL_CPUS,
            timezone: DEFAULT_TIMEZONE.to_string(),
            locale: DEFAULT_LOCALE.to_string(),
            replayable: Some(true),
            perturbations: PerturbationConfig::default(),
        }
    }

    fn ev(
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
    fn where_tracks_locks_blocked_sleeping_and_finished_states() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().to_path_buf());
        let (run_id, run_dir) = store.allocate_run_dir("dead10cc").unwrap();

        let events = vec![
            ev(0, 0, "T0", EventKind::RunStart, "start", "", "", ""),
            ev(1, 0, "T0", EventKind::SyncAcquire, "lock.acquire", "app.py:10", "L1", ""),
            ev(1, 0, "T0", EventKind::ThreadCreate, "thread.start", "app.py:11", "T1", ""),
            ev(2, 0, "T0", EventKind::ThreadCreate, "thread.start", "app.py:12", "T2", ""),
            ev(3, 0, "T1", EventKind::ThreadStart, "thread.begin", "app.py:20", "T1", ""),
            ev(4, 0, "T1", EventKind::SyncAcquire, "lock.acquire", "app.py:21", "L2", ""),
            ev(5, 0, "T1", EventKind::SyncBlock, "lock.block", "app.py:22", "L1", "owner=T0"),
            ev(6, 0, "T2", EventKind::ThreadStart, "thread.begin", "app.py:30", "T2", ""),
            ev(7, 0, "T2", EventKind::Sleep, "sleep", "app.py:31", "duration_ns=50000000", ""),
            ev(8, 50_000_000, "T0", EventKind::ClockJump, "advance", "", "", ""),
            ev(9, 50_000_000, "T2", EventKind::Step, "line", "app.py:32", "", ""),
            ev(10, 50_000_000, "T2", EventKind::ThreadEnd, "thread.exit", "app.py:33", "", ""),
            ev(11, 50_000_000, "T0", EventKind::SyncBlock, "lock.block", "app.py:15", "L2", "owner=T1"),
            ev(11, 50_000_000, "T0", EventKind::Deadlock, "deadlock", "app.py:15", "", ""),
            ev(11, 50_000_000, "T0", EventKind::RunEnd, "deadlock", "", "", ""),
        ];

        let mut rec = make_record(&run_id, 11, RunStatus::Deadlock);
        rec.event_count = events.len() as u64;
        store.write_run_record(&run_dir, &rec).unwrap();
        fs::write(run_dir.join("events.jsonl"), serialize_events(&events).unwrap()).unwrap();

        // Snapshot at step 7: T0 holds L1 (runnable), T1 holds L2 and blocked on L1, T2 sleeping.
        let snap7 = reconstruct_where_from_store(&store, &run_id, 7, 2).unwrap();
        assert_eq!(snap7.step, 7);
        assert_eq!(snap7.active_thread.as_deref(), Some("T2"));
        assert_eq!(snap7.virtual_time_ns, 0);
        assert_eq!(snap7.event_at_step.as_ref().unwrap().kind, EventKind::Sleep);
        // Context window 5..=9 should include steps 5..=9.
        assert!(snap7.surrounding_events.iter().all(|e| e.step >= 5 && e.step <= 9));
        assert!(snap7.surrounding_events.iter().any(|e| e.step == 5));
        assert!(snap7.surrounding_events.iter().any(|e| e.step == 9));

        let t0 = &snap7.threads["T0"];
        assert_eq!(t0.state, ThreadStateKind::Runnable);
        assert_eq!(t0.held_resources, vec!["L1"]);
        assert_eq!(t0.waiting_on, None);
        assert_eq!(t0.last_loc, "app.py:12");

        let t1 = &snap7.threads["T1"];
        assert_eq!(t1.state, ThreadStateKind::Blocked);
        assert_eq!(t1.held_resources, vec!["L2"]);
        assert_eq!(t1.waiting_on.as_deref(), Some("L1"));
        assert_eq!(t1.last_loc, "app.py:22");
        assert_eq!(t1.last_op, "lock.block");

        let t2 = &snap7.threads["T2"];
        assert_eq!(t2.state, ThreadStateKind::Sleeping);
        assert_eq!(t2.waiting_on.as_deref(), Some("duration_ns=50000000"));
        assert_eq!(t2.last_loc, "app.py:31");

        // Snapshot at step 11: T2 finished, T0 and T1 both blocked in deadlock, virtual clock jumped.
        let snap11 = reconstruct_where_from_store(&store, "dead10", 11, 1).unwrap();
        assert_eq!(snap11.virtual_time_ns, 50_000_000);
        assert_eq!(snap11.threads["T2"].state, ThreadStateKind::Finished);
        assert_eq!(snap11.threads["T2"].waiting_on, None);
        assert_eq!(snap11.threads["T0"].state, ThreadStateKind::Blocked);
        assert_eq!(snap11.threads["T0"].held_resources, vec!["L1"]);
        assert_eq!(snap11.threads["T0"].waiting_on.as_deref(), Some("L2"));
        assert_eq!(snap11.threads["T1"].state, ThreadStateKind::Blocked);
        assert_eq!(snap11.threads["T1"].held_resources, vec!["L2"]);
        assert_eq!(snap11.threads["T1"].waiting_on.as_deref(), Some("L1"));
    }

    #[test]
    fn where_clears_held_resource_and_wakes_waiter_on_release() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().to_path_buf());
        let (run_id, run_dir) = store.allocate_run_dir("releasetst").unwrap();

        let events = vec![
            ev(0, 0, "T0", EventKind::RunStart, "start", "", "", ""),
            ev(1, 0, "T0", EventKind::SyncAcquire, "lock.acquire", "x.py:1", "L1", ""),
            ev(2, 0, "T1", EventKind::SyncBlock, "lock.block", "x.py:10", "L1", "owner=T0"),
            ev(3, 0, "T0", EventKind::SyncRelease, "lock.release", "x.py:2", "L1", "woke=T1"),
            ev(4, 0, "T1", EventKind::SyncAcquire, "lock.acquire", "x.py:10", "L1", ""),
        ];

        let mut rec = make_record(&run_id, 4, RunStatus::Pass);
        rec.event_count = events.len() as u64;
        store.write_run_record(&run_dir, &rec).unwrap();
        fs::write(run_dir.join("events.jsonl"), serialize_events(&events).unwrap()).unwrap();

        let snap3 = reconstruct_where_from_store(&store, &run_id, 3, 5).unwrap();
        assert!(snap3.threads["T0"].held_resources.is_empty());
        assert_eq!(snap3.threads["T1"].state, ThreadStateKind::Runnable);
        assert_eq!(snap3.threads["T1"].waiting_on, None);

        let snap4 = reconstruct_where_from_store(&store, &run_id, 4, 5).unwrap();
        assert_eq!(snap4.threads["T1"].held_resources, vec!["L1"]);
    }
}
