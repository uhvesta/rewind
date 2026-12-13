use anyhow::{bail, Context, Result};
use crate::schema::{BlockerInfo, CanonicalEvent, EventKind, FailureInfo, RunRecord, RunStatus};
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

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NetConnectionSnapshot {
    pub conn_id: String,
    pub authority: String,
    pub logical_port: Option<u16>,
    pub local_port: Option<u16>,
    pub state: String,
    pub reused: bool,
    pub reuse_count: u64,
    pub owner_thread: Option<String>,
    pub idle_age_ms: Option<u64>,
    pub last_op: String,
    pub last_loc: String,
    pub last_step: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AsyncChainSnapshot {
    pub chain_id: String,
    pub stage_op: String,
    pub registered_at: Option<String>,
    pub registered_thread: Option<String>,
    pub registered_step: Option<u64>,
    pub completed_at: Option<String>,
    pub completed_thread: Option<String>,
    pub completed_step: Option<u64>,
    pub executed_at: Option<String>,
    pub executed_thread: Option<String>,
    pub callback_start_step: Option<u64>,
    pub callback_end_step: Option<u64>,
    pub state: String,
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
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub connections: BTreeMap<String, NetConnectionSnapshot>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub async_chains: BTreeMap<String, AsyncChainSnapshot>,
    pub failure: Option<FailureInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub localization_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocker_localization: Option<BlockerInfo>,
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
    let win_start = step.saturating_sub(context_window);
    let win_end = step.saturating_add(context_window);

    if !events_path.is_file()
        && (record.first_blocker.is_some()
            || record.valid_completion == Some(false)
            || record.target_entry == Some(false)
            || record.steps == 0)
    {
        return reconstruct_where_from_iter(&record, step, win_start, win_end, std::iter::empty());
    }

    let file = File::open(&events_path)
        .with_context(|| format!("failed to open {}", events_path.display()))?;
    let mut reader = BufReader::with_capacity(1 << 16, file);

    // Same line semantics as `BufRead::lines()` (strip "\n" then one "\r"; invalid UTF-8 is a
    // read error) but with one reused line buffer, and the canonical fast parser first. `where`
    // does not enforce canonical form, so anything the fast parser declines goes to serde.
    let mut line = String::new();
    let mut idx = 0usize;
    let events_iter = std::iter::from_fn(move || loop {
        line.clear();
        let line_no = idx + 1;
        idx += 1;
        match reader.read_line(&mut line) {
            Ok(0) => return None,
            Ok(_) => {
                if line.ends_with('\n') {
                    line.pop();
                    if line.ends_with('\r') {
                        line.pop();
                    }
                }
                if line.is_empty() {
                    continue;
                }
                if let Some(ev) = crate::events::parse_canonical_line(&line) {
                    return Some(Ok(ev));
                }
                return Some(
                    serde_json::from_str::<CanonicalEvent>(&line)
                        .with_context(|| format!("failed to parse event at line {line_no}")),
                );
            }
            Err(e) => return Some(Err(e).context("failed reading events.jsonl")),
        }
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
    let mut connections: BTreeMap<String, NetConnectionSnapshot> = BTreeMap::new();
    let mut conn_return_ts: BTreeMap<String, u64> = BTreeMap::new();
    let mut async_chains: BTreeMap<String, AsyncChainSnapshot> = BTreeMap::new();
    let mut active_thread: Option<String> = None;
    let mut virtual_time_ns: u64 = 0;
    let mut event_at_step: Option<CanonicalEvent> = None;
    let mut surrounding_events: Vec<CanonicalEvent> = Vec::new();
    let mut max_seen_step: Option<u64> = None;
    let mut has_non_start_end_event = false;

    let mut depths = BTreeMap::new();
    for ev_res in events {
        let ev = ev_res?;
        max_seen_step = Some(max_seen_step.map_or(ev.step, |m| m.max(ev.step)));
        if !matches!(ev.kind, EventKind::RunStart | EventKind::RunEnd)
            && !ev.op.eq_ignore_ascii_case("TARGET_START")
        {
            has_non_start_end_event = true;
        }

        if ev.step > win_end {
            break;
        }

        if ev.step >= win_start && ev.step <= win_end {
            surrounding_events.push(ev.clone());
        }

        if ev.step <= step {
            apply_event(
                &ev,
                &mut depths,
                &mut threads,
                &mut active_thread,
                &mut virtual_time_ns,
            );
            apply_connection_event(&ev, &mut connections, &mut conn_return_ts);
            apply_async_chain_event(&ev, &mut async_chains);
            if ev.step == step {
                event_at_step = Some(ev);
            }
        }
    }

    for (conn_id, returned_t) in &conn_return_ts {
        if let Some(entry) = connections.get_mut(conn_id) {
            if entry.state == "idle" && entry.idle_age_ms == Some(0) {
                entry.idle_age_ms = Some(virtual_time_ns.saturating_sub(*returned_t) / 1_000_000);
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

    // A scheduler deadlock / virtual-time timeout / step-budget stop inside the target is
    // localized at a schedule step, not as a setup blocker, even though the agent echoes the
    // abort into `firstBlocker` (a budget stop is investigated as a possible livelock).
    let is_setup_blocker = !crate::schema::is_in_target_scheduler_abort(record)
        && (record.first_blocker.is_some()
            || record.valid_completion == Some(false)
            || record.target_entry == Some(false)
            || (step == 0 && !record.status.is_pass() && !has_non_start_end_event));

    let (localization_kind, blocker_localization) = if is_setup_blocker {
        let blocker = record.first_blocker.clone().or_else(|| {
            record.failure.as_ref().map(|f| BlockerInfo {
                phase: "setup".to_string(),
                class_name: f.location.as_ref().map(|l| l.file.clone()),
                exception_type: Some(f.kind.clone()),
                message: f.message.clone(),
                stack_top: f.location.as_ref().map(|l| match l.line {
                    Some(ln) => format!("{}:{ln}", l.file),
                    None => l.file.clone(),
                }),
            })
        });
        (Some("setup_blocker".to_string()), blocker)
    } else {
        (Some("schedule_step".to_string()), None)
    };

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
        connections,
        async_chains,
        failure: record.failure.clone(),
        localization_kind,
        blocker_localization,
    })
}

fn apply_event(
    ev: &CanonicalEvent,
    depths: &mut BTreeMap<(String, String), usize>,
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
                        && other
                            .waiting_on
                            .as_deref()
                            .is_some_and(|w| w.strip_prefix("join:").unwrap_or(w) == ev.tid)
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
                if !ev.res.is_empty() {
                    *depths.entry((ev.tid.clone(), ev.res.clone())).or_default() += 1;
                }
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
                    let key = (ev.tid.clone(), ev.res.clone());
                    if let Some(depth) = depths.get_mut(&key) {
                        *depth -= 1;
                        if *depth > 0 {
                            return;
                        }
                        depths.remove(&key);
                    }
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

fn non_empty_str(s: &str) -> Option<String> {
    let t = s.trim();
    if t.is_empty() {
        None
    } else {
        Some(t.to_string())
    }
}

fn collect_kv_pairs(ev: &CanonicalEvent) -> Vec<(&str, &str)> {
    let mut pairs = Vec::new();
    for src in [ev.res.as_str(), ev.detail.as_str()] {
        for tok in src.split(|c: char| c.is_whitespace() || c == ',' || c == ';') {
            let trimmed = tok.trim();
            if let Some((k, v)) = trimmed.split_once('=') {
                let key = k.trim();
                let val = v.trim();
                if !key.is_empty() && !val.is_empty() {
                    pairs.push((key, val));
                }
            }
        }
    }
    pairs
}

fn find_kv<'a>(pairs: &[(&'a str, &'a str)], keys: &[&str]) -> Option<&'a str> {
    pairs
        .iter()
        .rev()
        .find(|(k, _)| keys.iter().any(|want| k.eq_ignore_ascii_case(want)))
        .map(|(_, v)| *v)
}

fn parse_bool_flag(s: &str) -> Option<bool> {
    match s.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" => Some(true),
        "false" | "0" | "no" => Some(false),
        _ => None,
    }
}

fn parse_idle_age_ms(pairs: &[(&str, &str)]) -> Option<u64> {
    if let Some(v) = find_kv(pairs, &["idle_age_ms"]) {
        if let Ok(ms) = v.trim_end_matches("ms").parse::<u64>() {
            return Some(ms);
        }
    }
    if let Some(v) = find_kv(pairs, &["idle_age_ns"]) {
        if let Ok(ns) = v.trim_end_matches("ns").parse::<u64>() {
            return Some(ns / 1_000_000);
        }
    }
    if let Some(v) = find_kv(pairs, &["idle_age"]) {
        let lower = v.trim().to_ascii_lowercase();
        if let Some(ns_str) = lower.strip_suffix("ns") {
            if let Ok(ns) = ns_str.trim().parse::<u64>() {
                return Some(ns / 1_000_000);
            }
        } else if let Some(ms_str) = lower.strip_suffix("ms") {
            if let Ok(ms) = ms_str.trim().parse::<u64>() {
                return Some(ms);
            }
        } else if let Some(s_str) = lower.strip_suffix('s') {
            if let Ok(secs) = s_str.trim().parse::<u64>() {
                return Some(secs.saturating_mul(1_000));
            }
        } else if let Ok(ms) = lower.parse::<u64>() {
            return Some(ms);
        }
    }
    None
}

fn apply_connection_event(
    ev: &CanonicalEvent,
    connections: &mut BTreeMap<String, NetConnectionSnapshot>,
    conn_return_ts: &mut BTreeMap<String, u64>,
) {
    if !matches!(
        ev.op.as_str(),
        "NET_CHECKOUT" | "NET_RETURN" | "NET_EVICT" | "NET_IDLE_TIMEOUT" | "NET_CLEANER"
    ) {
        return;
    }

    let pairs = collect_kv_pairs(ev);
    let conn_id = find_kv(&pairs, &["conn_id", "conn", "connection", "id"])
        .map(str::to_string)
        .or_else(|| {
            let trimmed = ev.res.trim();
            if !trimmed.is_empty() && !trimmed.contains('=') {
                Some(trimmed.to_string())
            } else {
                None
            }
        });
    let Some(conn_id) = conn_id else {
        return;
    };

    let existed = connections.contains_key(&conn_id);
    let entry = connections
        .entry(conn_id.clone())
        .or_insert_with(|| NetConnectionSnapshot {
            conn_id: conn_id.clone(),
            authority: String::new(),
            logical_port: None,
            local_port: None,
            state: String::new(),
            reused: false,
            reuse_count: 0,
            owner_thread: None,
            idle_age_ms: None,
            last_op: String::new(),
            last_loc: String::new(),
            last_step: ev.step,
        });

    if let Some(auth) = find_kv(&pairs, &["authority", "host", "endpoint"]) {
        entry.authority = auth.to_string();
    }
    if let Some(lp) = find_kv(&pairs, &["logical_port", "remote_port", "port"])
        .and_then(|s| s.parse::<u16>().ok())
    {
        entry.logical_port = Some(lp);
    }
    if let Some(lp) = find_kv(&pairs, &["local_port", "src_port"])
        .and_then(|s| s.parse::<u16>().ok())
    {
        entry.local_port = Some(lp);
    }

    let explicit_idle_age = parse_idle_age_ms(&pairs);
    let explicit_owner = find_kv(&pairs, &["owner", "owner_thread", "tid"]).map(str::to_string);
    let explicit_reused = find_kv(&pairs, &["reused"]).and_then(parse_bool_flag);
    let explicit_new = find_kv(&pairs, &["new", "is_new"]).and_then(parse_bool_flag);
    let explicit_reuse_count =
        find_kv(&pairs, &["reuse_count"]).and_then(|s| s.parse::<u64>().ok());

    match ev.op.as_str() {
        "NET_CHECKOUT" => {
            let returned_t = conn_return_ts.remove(&conn_id);
            let is_reused = explicit_reused
                .or_else(|| explicit_new.map(|is_new| !is_new))
                .or_else(|| explicit_reuse_count.map(|c| c > 0))
                .unwrap_or_else(|| returned_t.is_some() || existed);

            entry.reused = is_reused;
            if let Some(cnt) = explicit_reuse_count {
                entry.reuse_count = cnt;
            } else if is_reused {
                entry.reuse_count = entry.reuse_count.saturating_add(1);
            }
            entry.state = "checked_out".to_string();
            entry.owner_thread = explicit_owner.or_else(|| non_empty_str(&ev.tid));
            entry.idle_age_ms =
                explicit_idle_age.or_else(|| returned_t.map(|t0| ev.t.saturating_sub(t0) / 1_000_000));
        }
        "NET_RETURN" => {
            conn_return_ts.insert(conn_id, ev.t);
            entry.state = "idle".to_string();
            entry.owner_thread = None;
            entry.idle_age_ms = explicit_idle_age.or(Some(0));
        }
        "NET_EVICT" | "NET_IDLE_TIMEOUT" | "NET_CLEANER" => {
            let returned_t = conn_return_ts.remove(&conn_id);
            entry.state = match ev.op.as_str() {
                "NET_EVICT" => "evicted".to_string(),
                "NET_IDLE_TIMEOUT" => "idle_timeout".to_string(),
                _ => "cleaned".to_string(),
            };
            entry.owner_thread = None;
            if let Some(ms) =
                explicit_idle_age.or_else(|| returned_t.map(|t0| ev.t.saturating_sub(t0) / 1_000_000))
            {
                entry.idle_age_ms = Some(ms);
            }
        }
        _ => {}
    }

    entry.last_op = ev.op.clone();
    if !ev.loc.is_empty() {
        entry.last_loc = ev.loc.clone();
    }
    entry.last_step = ev.step;
}

fn apply_async_chain_event(
    ev: &CanonicalEvent,
    async_chains: &mut BTreeMap<String, AsyncChainSnapshot>,
) {
    if !matches!(
        ev.op.as_str(),
        "CF_REGISTER" | "CF_COMPLETE" | "CF_CALLBACK_START" | "CF_CALLBACK_END"
    ) {
        return;
    }

    let pairs = collect_kv_pairs(ev);
    let chain_id = find_kv(&pairs, &["chain"])
        .map(str::to_string)
        .or_else(|| {
            let trimmed = ev.res.trim();
            if !trimmed.is_empty() && !trimmed.contains('=') {
                Some(trimmed.to_string())
            } else {
                None
            }
        });
    let Some(chain_id) = chain_id else {
        return;
    };

    let entry = async_chains
        .entry(chain_id.clone())
        .or_insert_with(|| AsyncChainSnapshot {
            chain_id,
            stage_op: String::new(),
            registered_at: None,
            registered_thread: None,
            registered_step: None,
            completed_at: None,
            completed_thread: None,
            completed_step: None,
            executed_at: None,
            executed_thread: None,
            callback_start_step: None,
            callback_end_step: None,
            state: String::new(),
        });

    if let Some(op_val) = find_kv(&pairs, &["op"]) {
        entry.stage_op = op_val.to_string();
    }
    let reg_tid = find_kv(&pairs, &["reg_tid"]).map(str::to_string);
    let complete_tid = find_kv(&pairs, &["complete_tid"]).map(str::to_string);
    let exec_tid = find_kv(&pairs, &["exec_tid"]).map(str::to_string);

    match ev.op.as_str() {
        "CF_REGISTER" => {
            if let Some(loc) = non_empty_str(&ev.loc) {
                entry.registered_at = Some(loc);
            }
            entry.registered_thread = reg_tid.or_else(|| non_empty_str(&ev.tid)).or(entry.registered_thread.take());
            entry.registered_step = Some(ev.step);
            if entry.stage_op.is_empty() {
                entry.stage_op = "CF_REGISTER".to_string();
            }
            if entry.state.is_empty() {
                entry.state = "registered".to_string();
            }
        }
        "CF_COMPLETE" => {
            if let Some(loc) = non_empty_str(&ev.loc) {
                entry.completed_at = Some(loc);
            }
            entry.completed_thread = complete_tid.or_else(|| non_empty_str(&ev.tid)).or(entry.completed_thread.take());
            entry.completed_step = Some(ev.step);
            if entry.state != "running" && entry.state != "finished" {
                entry.state = "completed".to_string();
            }
        }
        "CF_CALLBACK_START" => {
            if entry.registered_thread.is_none() {
                entry.registered_thread = reg_tid;
            }
            if entry.completed_thread.is_none() {
                entry.completed_thread = complete_tid;
            }
            if let Some(loc) = non_empty_str(&ev.loc) {
                entry.executed_at = Some(loc);
            }
            entry.executed_thread = exec_tid.or_else(|| non_empty_str(&ev.tid)).or(entry.executed_thread.take());
            entry.callback_start_step = Some(ev.step);
            entry.state = "running".to_string();
        }
        "CF_CALLBACK_END" => {
            if entry.executed_at.is_none() {
                entry.executed_at = non_empty_str(&ev.loc);
            }
            entry.executed_thread = exec_tid.or_else(|| non_empty_str(&ev.tid)).or(entry.executed_thread.take());
            entry.callback_end_step = Some(ev.step);
            entry.state = "finished".to_string();
        }
        _ => {}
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
        assert!(snap4.connections.is_empty());
        assert!(snap4.async_chains.is_empty());
    }

    #[test]
    fn where_from_store_accepts_non_canonical_lines_and_keeps_line_numbers() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().to_path_buf());
        let events = vec![
            ev(0, 0, "T0", EventKind::RunStart, "start", "", "", ""),
            ev(1, 0, "T0", EventKind::SyncAcquire, "lock.acquire", "x.py:1", "L1", ""),
            ev(2, 0, "T1", EventKind::SyncBlock, "lock.block", "x.py:\u{1}10", "L1", "owner=T0"),
            ev(3, 0, "T0", EventKind::SyncRelease, "lock.release", "x.py:2", "L1", "woke=T1"),
        ];
        let canonical = serialize_events(&events).unwrap();
        let lines: Vec<String> =
            std::str::from_utf8(&canonical).unwrap().lines().map(str::to_string).collect();
        // `where` is lenient: whitespace, CRLF, blank lines and `\u` escapes all still parse.
        let lenient = format!(
            "{}\r\n\n{}\n{}\n\n{}",
            lines[0],
            lines[1].replace(",\"t\":", ", \"t\": "),
            lines[2],
            lines[3].replace("lock.release", "lock\\u002erelease")
        );
        let (run_id, run_dir) = store.allocate_run_dir("lenient").unwrap();
        let mut rec = make_record(&run_id, 3, RunStatus::Pass);
        rec.event_count = events.len() as u64;
        store.write_run_record(&run_dir, &rec).unwrap();
        let mut snaps = Vec::new();
        for bytes in [canonical.clone(), lenient.into_bytes()] {
            fs::write(run_dir.join("events.jsonl"), bytes).unwrap();
            let snap = reconstruct_where_from_store(&store, &run_id, 3, 5).unwrap();
            snaps.push(serde_json::to_value(&snap).unwrap());
        }
        assert_eq!(snaps[0], snaps[1]);
        assert_eq!(snaps[0]["event_at_step"]["op"], "lock.release");

        let (run_id, run_dir) = store.allocate_run_dir("badline").unwrap();
        let rec = make_record(&run_id, 3, RunStatus::Pass);
        store.write_run_record(&run_dir, &rec).unwrap();
        fs::write(run_dir.join("events.jsonl"), format!("{}\n\nnot json\n", lines[0])).unwrap();
        let err = reconstruct_where_from_store(&store, &run_id, 3, 5).unwrap_err();
        assert_eq!(err.to_string(), "failed to parse event at line 3");
    }

    #[test]
    fn where_tracks_connection_reuse_and_idle_age() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().to_path_buf());
        let (run_id, run_dir) = store.allocate_run_dir("netpool").unwrap();

        let events = vec![
            ev(0, 0, "T0", EventKind::RunStart, "start", "", "", ""),
            ev(
                1,
                10_000_000,
                "T0",
                EventKind::ExternalIo,
                "NET_CHECKOUT",
                "Client.java:20",
                "conn_id=c1",
                "authority=api.example.com:443 logical_port=443 local_port=51001 reused=false",
            ),
            ev(
                2,
                25_000_000,
                "T0",
                EventKind::ExternalIo,
                "NET_RETURN",
                "Client.java:28",
                "conn_id=c1",
                "authority=api.example.com:443",
            ),
            ev(
                3,
                175_000_000,
                "T1",
                EventKind::ExternalIo,
                "NET_CHECKOUT",
                "Client.java:40",
                "conn_id=c1",
                "authority=api.example.com:443 logical_port=443 local_port=51001",
            ),
            ev(
                4,
                200_000_000,
                "T1",
                EventKind::ExternalIo,
                "NET_RETURN",
                "Client.java:48",
                "conn_id=c1",
                "",
            ),
            ev(
                5,
                5_200_000_000,
                "T2",
                EventKind::ExternalIo,
                "NET_IDLE_TIMEOUT",
                "PoolCleaner.java:90",
                "conn_id=c1",
                "",
            ),
            ev(
                6,
                5_300_000_000,
                "T2",
                EventKind::ExternalIo,
                "NET_CLEANER",
                "PoolCleaner.java:95",
                "conn_id=c2",
                "authority=db.internal:5432 logical_port=5432 local_port=51002 idle_age_ns=450000000",
            ),
            ev(
                7,
                5_400_000_000,
                "T2",
                EventKind::ExternalIo,
                "NET_EVICT",
                "PoolCleaner.java:99",
                "conn_id=c3",
                "authority=cache.internal:6379 idle_age_ms=900",
            ),
        ];

        let mut rec = make_record(&run_id, 7, RunStatus::Pass);
        rec.event_count = events.len() as u64;
        store.write_run_record(&run_dir, &rec).unwrap();
        fs::write(run_dir.join("events.jsonl"), serialize_events(&events).unwrap()).unwrap();

        // At step 1: newly checked out connection
        let snap1 = reconstruct_where_from_store(&store, &run_id, 1, 2).unwrap();
        let c1_s1 = &snap1.connections["c1"];
        assert_eq!(c1_s1.authority, "api.example.com:443");
        assert_eq!(c1_s1.logical_port, Some(443));
        assert_eq!(c1_s1.local_port, Some(51001));
        assert_eq!(c1_s1.state, "checked_out");
        assert!(!c1_s1.reused);
        assert_eq!(c1_s1.reuse_count, 0);
        assert_eq!(c1_s1.owner_thread.as_deref(), Some("T0"));
        assert_eq!(c1_s1.idle_age_ms, None);

        // At step 3: reused by T1 after 150ms idle (175ms - 25ms)
        let snap3 = reconstruct_where_from_store(&store, &run_id, 3, 2).unwrap();
        let c1_s3 = &snap3.connections["c1"];
        assert_eq!(c1_s3.state, "checked_out");
        assert!(c1_s3.reused);
        assert_eq!(c1_s3.reuse_count, 1);
        assert_eq!(c1_s3.owner_thread.as_deref(), Some("T1"));
        assert_eq!(c1_s3.idle_age_ms, Some(150));
        assert_eq!(c1_s3.last_op, "NET_CHECKOUT");
        assert_eq!(c1_s3.last_loc, "Client.java:40");
        assert_eq!(c1_s3.last_step, 3);

        // At step 7: c1 idle_timeout (5000ms), c2 cleaned (450ms from ns), c3 evicted (900ms)
        let snap7 = reconstruct_where_from_store(&store, &run_id, 7, 2).unwrap();
        assert_eq!(snap7.connections["c1"].state, "idle_timeout");
        assert_eq!(snap7.connections["c1"].idle_age_ms, Some(5_000));
        assert_eq!(snap7.connections["c1"].owner_thread, None);
        assert_eq!(snap7.connections["c2"].state, "cleaned");
        assert_eq!(snap7.connections["c2"].idle_age_ms, Some(450));
        assert_eq!(snap7.connections["c3"].state, "evicted");
        assert_eq!(snap7.connections["c3"].idle_age_ms, Some(900));

        // Verify camelCase JSON serialization
        let json_val = serde_json::to_value(&snap7).unwrap();
        assert_eq!(json_val["connections"]["c1"]["connId"], "c1");
        assert_eq!(json_val["connections"]["c1"]["logicalPort"], 443);
        assert_eq!(json_val["connections"]["c1"]["localPort"], 51001);
        assert_eq!(json_val["connections"]["c1"]["reuseCount"], 1);
        assert_eq!(json_val["connections"]["c1"]["idleAgeMs"], 5_000);
    }

    #[test]
    fn where_updates_idle_age_as_virtual_time_advances() {
        let rec = make_record("run-idle-age", 3, RunStatus::Pass);
        let events = vec![
            ev(0, 0, "T0", EventKind::RunStart, "start", "", "", ""),
            ev(
                1,
                10_000_000,
                "T0",
                EventKind::ExternalIo,
                "NET_CHECKOUT",
                "Client.java:20",
                "conn_id=c1",
                "authority=api.example.com:443",
            ),
            ev(
                2,
                25_000_000,
                "T0",
                EventKind::ExternalIo,
                "NET_RETURN",
                "Client.java:28",
                "conn_id=c1",
                "authority=api.example.com:443",
            ),
            ev(
                3,
                175_000_000,
                "T1",
                EventKind::Step,
                "line",
                "Worker.java:10",
                "",
                "",
            ),
        ];

        let snap2 = reconstruct_where_from_iter(&rec, 2, 0, 2, events.iter().cloned().map(Ok)).unwrap();
        assert_eq!(snap2.connections["c1"].state, "idle");
        assert_eq!(snap2.connections["c1"].idle_age_ms, Some(0));

        let snap3 = reconstruct_where_from_iter(&rec, 3, 0, 3, events.into_iter().map(Ok)).unwrap();
        assert_eq!(snap3.connections["c1"].state, "idle");
        assert_eq!(snap3.connections["c1"].idle_age_ms, Some(150));
    }

    #[test]
    fn where_tracks_completable_future_async_chains() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().to_path_buf());
        let (run_id, run_dir) = store.allocate_run_dir("cfchain").unwrap();

        let events = vec![
            ev(0, 0, "T0", EventKind::RunStart, "start", "", "", ""),
            ev(
                1,
                100,
                "T0",
                EventKind::Step,
                "CF_REGISTER",
                "Service.java:42",
                "chain=C1",
                "reg_tid=T0 op=thenApplyAsync",
            ),
            ev(
                2,
                200,
                "T1",
                EventKind::Step,
                "CF_COMPLETE",
                "FutureProducer.java:18",
                "chain=C1",
                "complete_tid=T1",
            ),
            ev(
                3,
                300,
                "T2",
                EventKind::Step,
                "CF_CALLBACK_START",
                "Service.java:42",
                "chain=C1",
                "reg_tid=T0 complete_tid=T1 exec_tid=T2",
            ),
            ev(
                4,
                400,
                "T2",
                EventKind::Step,
                "CF_CALLBACK_END",
                "Service.java:42",
                "chain=C1",
                "exec_tid=T2",
            ),
        ];

        let mut rec = make_record(&run_id, 4, RunStatus::Pass);
        rec.event_count = events.len() as u64;
        store.write_run_record(&run_dir, &rec).unwrap();
        fs::write(run_dir.join("events.jsonl"), serialize_events(&events).unwrap()).unwrap();

        let snap1 = reconstruct_where_from_store(&store, &run_id, 1, 2).unwrap();
        let c1_s1 = &snap1.async_chains["C1"];
        assert_eq!(c1_s1.chain_id, "C1");
        assert_eq!(c1_s1.stage_op, "thenApplyAsync");
        assert_eq!(c1_s1.registered_at.as_deref(), Some("Service.java:42"));
        assert_eq!(c1_s1.registered_thread.as_deref(), Some("T0"));
        assert_eq!(c1_s1.registered_step, Some(1));
        assert_eq!(c1_s1.state, "registered");

        let snap2 = reconstruct_where_from_store(&store, &run_id, 2, 2).unwrap();
        let c1_s2 = &snap2.async_chains["C1"];
        assert_eq!(c1_s2.completed_at.as_deref(), Some("FutureProducer.java:18"));
        assert_eq!(c1_s2.completed_thread.as_deref(), Some("T1"));
        assert_eq!(c1_s2.completed_step, Some(2));
        assert_eq!(c1_s2.state, "completed");

        let snap3 = reconstruct_where_from_store(&store, &run_id, 3, 2).unwrap();
        let c1_s3 = &snap3.async_chains["C1"];
        assert_eq!(c1_s3.executed_at.as_deref(), Some("Service.java:42"));
        assert_eq!(c1_s3.executed_thread.as_deref(), Some("T2"));
        assert_eq!(c1_s3.callback_start_step, Some(3));
        assert_eq!(c1_s3.state, "running");

        let snap4 = reconstruct_where_from_store(&store, &run_id, 4, 2).unwrap();
        let c1_s4 = &snap4.async_chains["C1"];
        assert_eq!(c1_s4.callback_end_step, Some(4));
        assert_eq!(c1_s4.state, "finished");

        let json_val = serde_json::to_value(&snap4).unwrap();
        assert_eq!(json_val["async_chains"]["C1"]["chainId"], "C1");
        assert_eq!(json_val["async_chains"]["C1"]["stageOp"], "thenApplyAsync");
        assert_eq!(json_val["async_chains"]["C1"]["registeredThread"], "T0");
        assert_eq!(json_val["async_chains"]["C1"]["completedThread"], "T1");
        assert_eq!(json_val["async_chains"]["C1"]["executedThread"], "T2");
        assert_eq!(json_val["async_chains"]["C1"]["callbackStartStep"], 3);
        assert_eq!(json_val["async_chains"]["C1"]["callbackEndStep"], 4);
    }

    #[test]
    fn where_localizes_setup_blocker_with_first_blocker_and_failure_fallback() {
        let mut rec = make_record("blocker-clinit", 0, RunStatus::Error);
        rec.valid_completion = Some(false);
        rec.first_blocker = Some(BlockerInfo {
            phase: "clinit".to_string(),
            class_name: Some("com.example.Broken".to_string()),
            exception_type: Some("java.lang.ExceptionInInitializerError".to_string()),
            message: "clinit blew up".to_string(),
            stack_top: Some("Broken.java:14".to_string()),
        });

        let events = vec![
            ev(0, 0, "T0", EventKind::RunStart, "start", "", "", ""),
            ev(0, 0, "T0", EventKind::RunEnd, "error", "", "", ""),
        ];
        let snap = reconstruct_where_from_iter(&rec, 0, 0, 5, events.into_iter().map(Ok)).unwrap();
        assert_eq!(snap.localization_kind.as_deref(), Some("setup_blocker"));
        let blk = snap.blocker_localization.as_ref().expect("blocker_localization");
        assert_eq!(blk.phase, "clinit");
        assert_eq!(blk.class_name.as_deref(), Some("com.example.Broken"));
        assert_eq!(
            blk.exception_type.as_deref(),
            Some("java.lang.ExceptionInInitializerError")
        );
        assert_eq!(blk.message, "clinit blew up");

        // Also test step=0 failure with only RunStart/TARGET_START/RunEnd and no first_blocker.
        let mut rec_fallback = make_record("blocker-fallback", 0, RunStatus::Fail);
        rec_fallback.failure = Some(FailureInfo {
            kind: "RuntimeException".to_string(),
            message: "missing fixture".to_string(),
            step: Some(0),
            thread: Some("T0".to_string()),
            location: Some(crate::schema::LocationInfo {
                file: "Fixture.java".to_string(),
                line: Some(27),
                function: Some("setup".to_string()),
            }),
            deadlock: None,
            divergence: None,
        });
        let events_fallback = vec![
            ev(0, 0, "T0", EventKind::RunStart, "start", "", "", ""),
            ev(0, 0, "T0", EventKind::Step, "TARGET_START", "Fixture.java:20", "", ""),
            ev(0, 0, "T0", EventKind::RunEnd, "fail", "", "", ""),
        ];
        let snap_fb =
            reconstruct_where_from_iter(&rec_fallback, 0, 0, 5, events_fallback.into_iter().map(Ok))
                .unwrap();
        assert_eq!(snap_fb.localization_kind.as_deref(), Some("setup_blocker"));
        let blk_fb = snap_fb.blocker_localization.as_ref().expect("fallback blocker");
        assert_eq!(blk_fb.phase, "setup");
        assert_eq!(blk_fb.class_name.as_deref(), Some("Fixture.java"));
        assert_eq!(blk_fb.exception_type.as_deref(), Some("RuntimeException"));
        assert_eq!(blk_fb.message, "missing fixture");
        assert_eq!(blk_fb.stack_top.as_deref(), Some("Fixture.java:27"));
    }

    #[test]
    fn where_localizes_normal_multistep_run_as_schedule_step() {
        let rec = make_record("normal-run", 3, RunStatus::Fail);
        let events = vec![
            ev(0, 0, "T0", EventKind::RunStart, "start", "", "", ""),
            ev(1, 100, "T0", EventKind::SyncAcquire, "lock.acquire", "App.java:10", "L1", ""),
            ev(2, 200, "T1", EventKind::Step, "line", "App.java:25", "", ""),
            ev(3, 300, "T1", EventKind::RunEnd, "fail", "", "", ""),
        ];
        let snap = reconstruct_where_from_iter(&rec, 2, 0, 3, events.into_iter().map(Ok)).unwrap();
        assert_eq!(snap.localization_kind.as_deref(), Some("schedule_step"));
        assert_eq!(snap.blocker_localization, None);
    }

    fn lock_order_deadlock_record(status: RunStatus, kind: &str, message: &str) -> RunRecord {
        let mut rec = make_record("deadlock-run", 5, status);
        rec.target_reached = Some(true);
        rec.target_entry = Some(true);
        rec.valid_completion = Some(false);
        rec.failure = Some(FailureInfo {
            kind: kind.to_string(),
            message: message.to_string(),
            step: Some(5),
            thread: Some("T1".to_string()),
            location: None,
            deadlock: None,
            divergence: None,
        });
        // The agent's echo of the scheduler abort (RewindScheduler.recordFirstBlockerLocked).
        rec.first_blocker = Some(BlockerInfo {
            phase: "target".to_string(),
            class_name: Some("com.example.TransferTest#transferBuggy".to_string()),
            exception_type: Some("dev.rewind.rt.RewindAbortError".to_string()),
            message: message.to_string(),
            stack_top: None,
        });
        rec
    }

    fn lock_order_deadlock_events() -> Vec<CanonicalEvent> {
        vec![
            ev(0, 0, "T0", EventKind::RunStart, "start", "", "", ""),
            ev(1, 0, "T1", EventKind::SyncAcquire, "monitor.enter", "Transfer.java:10", "lock:1", ""),
            ev(2, 0, "T2", EventKind::SyncAcquire, "monitor.enter", "Transfer.java:10", "lock:2", ""),
            ev(3, 0, "T1", EventKind::SyncBlock, "monitor.enter", "Transfer.java:11", "lock:2", ""),
            ev(4, 0, "T2", EventKind::SyncBlock, "monitor.enter", "Transfer.java:11", "lock:1", ""),
            ev(5, 0, "T1", EventKind::RunEnd, "deadlock", "", "", ""),
        ]
    }

    #[test]
    fn where_localizes_schedule_verdict_deadlock_and_timeout_as_schedule_step() {
        let msg = "deadlock detected: T1 (holds [lock:1], waits for lock:2) -> T2 (holds [lock:2], waits for lock:1)";
        let rec = lock_order_deadlock_record(RunStatus::Deadlock, "deadlock", msg);
        let snap = reconstruct_where_from_iter(
            &rec,
            2,
            0,
            5,
            lock_order_deadlock_events().into_iter().map(Ok),
        )
        .unwrap();
        assert_eq!(snap.localization_kind.as_deref(), Some("schedule_step"));
        assert_eq!(snap.blocker_localization, None);
        assert_eq!(snap.threads["T1"].held_resources, vec!["lock:1".to_string()]);
        assert_eq!(snap.threads["T2"].held_resources, vec!["lock:2".to_string()]);

        let snap_end = reconstruct_where_from_iter(
            &rec,
            4,
            0,
            5,
            lock_order_deadlock_events().into_iter().map(Ok),
        )
        .unwrap();
        assert_eq!(snap_end.threads["T1"].waiting_on.as_deref(), Some("lock:2"));
        assert_eq!(snap_end.threads["T2"].waiting_on.as_deref(), Some("lock:1"));

        let to = lock_order_deadlock_record(RunStatus::Timeout, "timeout", "max_steps exceeded (100000)");
        let snap_to = reconstruct_where_from_iter(
            &to,
            2,
            0,
            5,
            lock_order_deadlock_events().into_iter().map(Ok),
        )
        .unwrap();
        assert_eq!(snap_to.localization_kind.as_deref(), Some("schedule_step"));
    }

    #[test]
    fn where_localizes_setup_blocker_for_deadlock_with_genuine_earlier_blocker() {
        let msg = "deadlock detected: T1 -> T2";
        let mut rec = lock_order_deadlock_record(RunStatus::Deadlock, "deadlock", msg);
        rec.first_blocker = Some(BlockerInfo {
            phase: "before_each".to_string(),
            class_name: Some("com.example.TransferTest".to_string()),
            exception_type: Some("java.net.BindException".to_string()),
            message: "Address already in use".to_string(),
            stack_top: None,
        });
        let snap = reconstruct_where_from_iter(
            &rec,
            2,
            0,
            5,
            lock_order_deadlock_events().into_iter().map(Ok),
        )
        .unwrap();
        assert_eq!(snap.localization_kind.as_deref(), Some("setup_blocker"));
        assert_eq!(snap.blocker_localization.as_ref().unwrap().phase, "before_each");

        let mut wall = lock_order_deadlock_record(RunStatus::Timeout, "wall_timeout", "exceeded 60000ms");
        wall.first_blocker = None;
        let snap_wall = reconstruct_where_from_iter(
            &wall,
            2,
            0,
            5,
            lock_order_deadlock_events().into_iter().map(Ok),
        )
        .unwrap();
        assert_eq!(snap_wall.localization_kind.as_deref(), Some("setup_blocker"));
    }

    #[test]
    fn where_from_store_succeeds_without_events_jsonl_for_early_blocker() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().to_path_buf());
        let (run_id, run_dir) = store.allocate_run_dir("earlyblk").unwrap();

        let mut rec = make_record(&run_id, 0, RunStatus::Error);
        rec.valid_completion = Some(false);
        rec.first_blocker = Some(BlockerInfo {
            phase: "clinit".to_string(),
            class_name: Some("com.example.EarlyFail".to_string()),
            exception_type: Some("java.lang.ExceptionInInitializerError".to_string()),
            message: "failed before events.jsonl created".to_string(),
            stack_top: Some("EarlyFail.java:9".to_string()),
        });
        store.write_run_record(&run_dir, &rec).unwrap();
        assert!(!run_dir.join("events.jsonl").exists());

        let snap = reconstruct_where_from_store(&store, &run_id, 0, 5).unwrap();
        assert_eq!(snap.localization_kind.as_deref(), Some("setup_blocker"));
        let blk = snap.blocker_localization.as_ref().expect("blocker_localization");
        assert_eq!(blk.phase, "clinit");
        assert_eq!(blk.class_name.as_deref(), Some("com.example.EarlyFail"));
        assert_eq!(blk.message, "failed before events.jsonl created");
        assert!(snap.surrounding_events.is_empty());
    }

    #[test]
    fn nested_lock_and_join() {
        let mut threads = BTreeMap::new();
        let mut depths = BTreeMap::new();
        for (tid, kind, res) in [
            ("T1", EventKind::SyncAcquire, "L"),
            ("T1", EventKind::SyncAcquire, "L"),
            ("T1", EventKind::SyncRelease, "L"),
            ("T1", EventKind::SyncBlock, "join:T2"),
            ("T2", EventKind::ThreadEnd, ""),
        ] {
            apply_event(
                &ev(1, 0, tid, kind, "", "", res, ""),
                &mut depths,
                &mut threads,
                &mut None,
                &mut 0,
            );
        }
        assert_eq!(threads["T1"].held_resources, ["L"]);
        assert_eq!(threads["T1"].state, ThreadStateKind::Runnable);
        assert!(threads["T1"].waiting_on.is_none());
    }
}
