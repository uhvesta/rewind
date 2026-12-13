//! Sync-Preserving Deadlock (SPD) predictor (`SPDOffline` & `SpdOnlineDetector`)
//! extended with cross-primitive wait-graph deadlock prediction.
//!
//! Implements linear / near-linear zero-false-positive sync-preserving deadlock
//! prediction (inspired by PLDI '23 SPD) across classic mutex locks as well as
//! cross-primitive synchronization constructs:
//! - `MutexLock` (`SyncAcquire` / `SyncRelease` with reentrant nesting)
//! - `CountDownLatch` (`await` waiting on `countDown`)
//! - `CompletableFuture` (`join` / `get` waiting on `complete`)
//! - `ThreadJoin` (`Thread.join` waiting on `ThreadEnd`)
//! - `BoundedExecutorPool` (bounded worker-pool slot saturation / starvation)

use crate::schema::{CanonicalEvent, EventKind};
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet, VecDeque};

const MAX_CYCLE_LEN: usize = 6;
const MAX_ABSTRACT_CYCLES: usize = 2048;
const MAX_CONCRETE_COMBINATIONS_PER_CYCLE: usize = 64;

/// Synchronization primitive category involved in a wait edge or deadlock participant.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrimitiveKind {
    Lock,
    CountDownLatch,
    CompletableFuture,
    ThreadJoin,
    BoundedExecutorPool,
}

/// One thread participating in a predicted deadlock cycle.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeadlockParticipant {
    pub tid: String,
    pub held_primitives: Vec<String>,
    pub waiting_on: String,
    pub waiting_kind: PrimitiveKind,
    pub event_index: usize,
    pub step: u64,
    pub location: String,
}

/// Proven zero-false-positive deadlock witness with a sync-preserving witness prefix.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeadlockWitness {
    pub signature: String,
    pub is_cross_primitive: bool,
    pub participants: Vec<DeadlockParticipant>,
    pub fork_step: u64,
    pub forced_tid: String,
    pub witness_event_indices: Vec<usize>,
    pub witness_schedule_tids: Vec<String>,
}

/// Summary report emitted by offline and online SPD analysis.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpdReport {
    pub deadlocks: Vec<DeadlockWitness>,
    pub candidate_cycles_checked: usize,
    pub rejected_common_guard_lock: usize,
    pub rejected_sync_preserving: usize,
}

#[derive(Clone, Debug)]
struct CriticalSection {
    lock: String,
    tid: String,
    acq_idx: usize,
    rel_idx: Option<usize>,
}

#[derive(Clone, Debug)]
struct PoolCriticalSection {
    pool: String,
    acq_idx: usize,
    rel_idx: Option<usize>,
}

#[derive(Clone, Debug)]
struct WaitNode {
    tid: String,
    held_locks: BTreeSet<String>,
    held_cs_ids: Vec<usize>,
    waiting_on: String,
    waiting_key: String,
    waiting_kind: PrimitiveKind,
    event_index: usize,
    step: u64,
    location: String,
}

#[derive(Clone, Debug)]
struct PoolTaskWait {
    tid: String,
    pool_key: String,
    task_key: Option<String>,
    held_locks: BTreeSet<String>,
    held_cs_ids: Vec<usize>,
    held_pools: BTreeSet<String>,
    held_pool_cs_ids: Vec<usize>,
    event_index: usize,
    step: u64,
    location: String,
}

#[derive(Clone, Debug)]
enum ClassifiedEvent {
    LatchWait {
        key: String,
        display: String,
    },
    LatchSignal {
        key: String,
    },
    FutureWait {
        key: String,
        display: String,
        pool_key: Option<String>,
    },
    FutureSignal {
        key: String,
    },
    ThreadJoinWait {
        key: String,
        target_tid: String,
    },
    ThreadEndSignal {
        key: String,
    },
    PoolSlotAcquire {
        pool_key: String,
        capacity: usize,
    },
    PoolSlotRelease {
        pool_key: String,
    },
    PoolTaskSubmit {
        task_key: String,
        pool_key: String,
        capacity: Option<usize>,
    },
    PoolTaskWait {
        pool_key: String,
        task_key: Option<String>,
        capacity: Option<usize>,
    },
    MutexAcquire {
        lock: String,
    },
    MutexRelease {
        lock: String,
    },
    MutexBlock {
        lock: String,
    },
    Other,
}

#[derive(Clone, Copy, Debug)]
enum IncrementalTrigger {
    None,
    WaitNodeAdded(usize),
    PoolWaitAdded(usize),
    SignalAdded(PrimitiveKind, usize),
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> &'a str {
    if s.get(..prefix.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(prefix))
    {
        &s[prefix.len()..]
    } else {
        s
    }
}

fn starts_with_ci(s: &str, prefix: &str) -> bool {
    s.get(..prefix.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(prefix))
}

fn normalize_prefixed_key(prefix: &str, raw: &str) -> String {
    let base = strip_prefix_ci(raw.trim(), prefix);
    format!("{prefix}{}", base.to_ascii_lowercase())
}

fn normalize_pool_key(raw: &str) -> String {
    let trimmed = raw.trim();
    let base = if starts_with_ci(trimmed, "pool:") {
        strip_prefix_ci(trimmed, "pool:")
    } else if starts_with_ci(trimmed, "executor:") {
        strip_prefix_ci(trimmed, "executor:")
    } else {
        trimmed
    };
    format!("pool:{}", base.to_ascii_lowercase())
}

fn extract_detail_value<'a>(detail: &'a str, keys: &[&str]) -> Option<&'a str> {
    for token in detail.split(|c: char| c.is_whitespace() || c == ',' || c == ';') {
        let token = token.trim();
        if let Some((k, v)) = token.split_once('=') {
            let k = k.trim();
            let v = v.trim();
            if !v.is_empty() && keys.iter().any(|cand| k.eq_ignore_ascii_case(cand)) {
                return Some(v);
            }
        }
    }
    None
}

fn parse_pool_capacity(detail: &str) -> Option<usize> {
    let raw = extract_detail_value(
        detail,
        &["capacity", "max", "workers", "pool_size", "max_workers"],
    )?;
    raw.parse::<usize>().ok().filter(|&n| n >= 1)
}

fn extract_pool_from_detail(detail: &str) -> Option<String> {
    let raw = extract_detail_value(detail, &["pool", "executor", "target_pool"])?;
    Some(normalize_pool_key(raw))
}

fn classify_event(
    ev: &CanonicalEvent,
    submitted_task_pool: &HashMap<String, String>,
) -> ClassifiedEvent {
    let op = ev.op.to_ascii_lowercase();
    let res = ev.res.to_ascii_lowercase();
    let detail_cap = parse_pool_capacity(&ev.detail);
    let detail_pool = extract_pool_from_detail(&ev.detail);

    // 1. ThreadJoin signal (`ThreadEnd`)
    if ev.kind == EventKind::ThreadEnd && !ev.tid.is_empty() {
        return ClassifiedEvent::ThreadEndSignal {
            key: format!("join:{}", ev.tid.to_ascii_lowercase()),
        };
    }

    // 2. CountDownLatch
    let is_latch_countdown = op.contains("countdown") || op.contains("count_down");
    let is_release_word = op.contains("release");
    if (op.contains("latch")
        && (op.contains("await") || op.contains("wait"))
        && ev.kind != EventKind::SyncRelease)
        || (res.starts_with("latch:")
            && matches!(
                ev.kind,
                EventKind::SyncBlock | EventKind::SyncTry | EventKind::SyncAcquire
            )
            && !is_latch_countdown
            && !is_release_word)
    {
        let raw_id = if ev.res.trim().is_empty() {
            "default"
        } else {
            ev.res.trim()
        };
        return ClassifiedEvent::LatchWait {
            key: normalize_prefixed_key("latch:", raw_id),
            display: raw_id.to_string(),
        };
    }
    if (is_latch_countdown && matches!(ev.kind, EventKind::SyncRelease | EventKind::Step))
        || (res.starts_with("latch:") && ev.kind == EventKind::SyncRelease)
    {
        let raw_id = if ev.res.trim().is_empty() {
            "default"
        } else {
            ev.res.trim()
        };
        return ClassifiedEvent::LatchSignal {
            key: normalize_prefixed_key("latch:", raw_id),
        };
    }

    // 3. ThreadJoin wait
    if matches!(
        ev.kind,
        EventKind::SyncBlock | EventKind::SyncTry | EventKind::SyncAcquire
    ) && !op.contains("future")
        && (op.contains("thread.join")
            || op.contains("thread_join")
            || (op == "join" && (res.starts_with("join:") || !res.is_empty())))
    {
        let target_tid = strip_prefix_ci(ev.res.trim(), "join:").trim();
        if !target_tid.is_empty() {
            return ClassifiedEvent::ThreadJoinWait {
                key: format!("join:{}", target_tid.to_ascii_lowercase()),
                target_tid: target_tid.to_string(),
            };
        }
    }

    // 4. BoundedExecutorPool slot acquire / release
    let is_pool_op = op.contains("pool") || op.contains("executor");
    let is_pool_res = res.starts_with("pool:") || res.starts_with("executor:");
    let has_wait_verb = op.contains("await")
        || op.contains("get")
        || op.contains("join")
        || op.contains("wait")
        || op.contains("block");
    if ev.kind == EventKind::SyncAcquire
        && ((is_pool_op
            && (op.contains("acquire")
                || op.contains("task_start")
                || op.contains("worker_start")
                || op.contains("enter")))
            || (is_pool_res && !has_wait_verb && !op.contains("submit")))
    {
        let pool_key = if !ev.res.trim().is_empty() {
            normalize_pool_key(&ev.res)
        } else if let Some(dp) = detail_pool {
            dp
        } else {
            "pool:default".to_string()
        };
        return ClassifiedEvent::PoolSlotAcquire {
            pool_key,
            capacity: detail_cap.unwrap_or(1),
        };
    }
    if ev.kind == EventKind::SyncRelease
        && (is_pool_res
            || (is_pool_op
                && (op.contains("release")
                    || op.contains("exit")
                    || op.contains("task_end")
                    || op.contains("worker_end")
                    || op.contains("leave"))))
    {
        let pool_key = if !ev.res.trim().is_empty() {
            normalize_pool_key(&ev.res)
        } else if let Some(dp) = detail_pool {
            dp
        } else {
            "pool:default".to_string()
        };
        return ClassifiedEvent::PoolSlotRelease { pool_key };
    }

    // 5. CompletableFuture signal
    if (op.contains("future") && op.contains("complete") && ev.kind != EventKind::SyncBlock)
        || (op == "complete" && res.starts_with("future:") && ev.kind != EventKind::SyncBlock)
        || (res.starts_with("future:") && ev.kind == EventKind::SyncRelease)
    {
        let raw_id = if ev.res.trim().is_empty() {
            "default"
        } else {
            ev.res.trim()
        };
        return ClassifiedEvent::FutureSignal {
            key: normalize_prefixed_key("future:", raw_id),
        };
    }

    // 6. CompletableFuture wait (also record optional pool association)
    let is_future_wait = ((op.contains("future")
        && (op.contains("join") || op.contains("get") || op.contains("await")))
        && ev.kind != EventKind::SyncRelease
        && !op.contains("complete"))
        || (res.starts_with("future:")
            && matches!(
                ev.kind,
                EventKind::SyncBlock | EventKind::SyncTry | EventKind::SyncAcquire
            )
            && !op.contains("complete")
            && !(is_pool_op && op.contains("submit") && ev.kind == EventKind::SyncTry));

    if is_future_wait {
        let raw_id = if ev.res.trim().is_empty() {
            "default"
        } else {
            ev.res.trim()
        };
        let key = normalize_prefixed_key("future:", raw_id);
        let pool_key = detail_pool.or_else(|| submitted_task_pool.get(&key).cloned());
        return ClassifiedEvent::FutureWait {
            key,
            display: raw_id.to_string(),
            pool_key,
        };
    }

    // 7. BoundedExecutorPool task submit vs task wait
    if is_pool_op && (op.contains("submit") || has_wait_verb) && ev.kind != EventKind::SyncRelease {
        let task_key = if res.starts_with("future:") || (!ev.res.trim().is_empty() && !is_pool_res)
        {
            Some(normalize_prefixed_key("future:", ev.res.trim()))
        } else {
            None
        };
        let resolved_pool = detail_pool
            .clone()
            .or_else(|| {
                if is_pool_res {
                    Some(normalize_pool_key(&ev.res))
                } else {
                    None
                }
            })
            .or_else(|| {
                task_key
                    .as_ref()
                    .and_then(|tk| submitted_task_pool.get(tk).cloned())
            });

        if let Some(pool_key) = resolved_pool {
            let is_blocking = matches!(
                ev.kind,
                EventKind::SyncBlock | EventKind::SyncTry | EventKind::SyncAcquire
            ) || has_wait_verb;
            if op.contains("submit") && !is_blocking {
                if let Some(tk) = task_key {
                    return ClassifiedEvent::PoolTaskSubmit {
                        task_key: tk,
                        pool_key,
                        capacity: detail_cap,
                    };
                }
            } else if is_blocking {
                return ClassifiedEvent::PoolTaskWait {
                    pool_key,
                    task_key,
                    capacity: detail_cap,
                };
            }
        }
    }

    // Non-pool submit carrying pool metadata for a future
    if op.contains("submit") && ev.kind != EventKind::SyncBlock && ev.kind != EventKind::SyncRelease
    {
        if let Some(pool_key) = detail_pool {
            if !ev.res.trim().is_empty() {
                return ClassifiedEvent::PoolTaskSubmit {
                    task_key: normalize_prefixed_key("future:", ev.res.trim()),
                    pool_key,
                    capacity: detail_cap,
                };
            }
        }
    }

    // 8. Mutex Lock fallback
    if !ev.res.trim().is_empty() {
        match ev.kind {
            EventKind::SyncAcquire => {
                return ClassifiedEvent::MutexAcquire {
                    lock: ev.res.trim().to_string(),
                };
            }
            EventKind::SyncRelease => {
                return ClassifiedEvent::MutexRelease {
                    lock: ev.res.trim().to_string(),
                };
            }
            EventKind::SyncBlock => {
                return ClassifiedEvent::MutexBlock {
                    lock: ev.res.trim().to_string(),
                };
            }
            _ => {}
        }
    }

    ClassifiedEvent::Other
}

/// Indexed trace state supporting both offline batch prediction and streaming online updates.
#[derive(Clone, Debug, Default)]
struct TraceIndex {
    events: Vec<CanonicalEvent>,
    po_prev: Vec<Option<usize>>,
    last_event_by_tid: HashMap<String, usize>,
    causal_preds: Vec<Vec<usize>>,
    rf_pred: Vec<Option<usize>>,
    last_write_by_res: HashMap<String, usize>,
    thread_create_sites: HashMap<String, usize>,

    // Lock critical sections & held-lock stacks
    critical_sections: Vec<CriticalSection>,
    acq_to_cs: HashMap<usize, usize>,
    lock_stacks: HashMap<(String, String), Vec<usize>>,
    active_lock_order: HashMap<String, BTreeMap<String, usize>>,
    active_lock_cs: HashMap<String, BTreeMap<String, usize>>,

    // Pool critical sections & held-pool stacks
    pool_capacities: HashMap<String, usize>,
    pool_cs: Vec<PoolCriticalSection>,
    acq_to_pool_cs: HashMap<usize, usize>,
    pool_stacks: HashMap<(String, String), Vec<usize>>,
    active_pool_cs: HashMap<String, BTreeMap<String, usize>>,
    submitted_task_pool: HashMap<String, String>,

    // Signals & Wait nodes
    signals_by_key: HashMap<String, Vec<usize>>,
    wait_nodes: Vec<WaitNode>,
    wait_indices_by_key: HashMap<String, Vec<usize>>,
    pool_waits: Vec<PoolTaskWait>,
}

impl TraceIndex {
    fn current_held_locks(&self, tid: &str) -> (BTreeSet<String>, Vec<usize>) {
        let mut locks = BTreeSet::new();
        let mut cs_ids = Vec::new();
        if let Some(map) = self.active_lock_order.get(tid) {
            for (l, &depth) in map {
                if depth > 0 {
                    locks.insert(l.clone());
                }
            }
        }
        if let Some(cs_map) = self.active_lock_cs.get(tid) {
            for &cs_id in cs_map.values() {
                cs_ids.push(cs_id);
            }
        }
        (locks, cs_ids)
    }

    fn current_held_pools(&self, tid: &str) -> (BTreeSet<String>, Vec<usize>) {
        let mut pools = BTreeSet::new();
        let mut pcs_ids = Vec::new();
        if let Some(cs_map) = self.active_pool_cs.get(tid) {
            for (p, &pcs_id) in cs_map {
                pools.insert(p.clone());
                pcs_ids.push(pcs_id);
            }
        }
        (pools, pcs_ids)
    }

    fn push_event(&mut self, ev: &CanonicalEvent) -> IncrementalTrigger {
        let idx = self.events.len();
        self.events.push(ev.clone());

        // PO tracking
        let po_p = if ev.tid.is_empty() {
            None
        } else {
            self.last_event_by_tid.insert(ev.tid.clone(), idx)
        };
        self.po_prev.push(po_p);
        self.causal_preds.push(Vec::new());
        self.rf_pred.push(None);

        // ThreadCreate / ThreadStart / MemRead / MemWrite causal indexing
        match ev.kind {
            EventKind::ThreadCreate => {
                let child = if !ev.res.trim().is_empty() {
                    ev.res.trim().to_string()
                } else if let Some(c) =
                    extract_detail_value(&ev.detail, &["child", "tid", "thread"])
                {
                    c.to_string()
                } else {
                    String::new()
                };
                if !child.is_empty() {
                    self.thread_create_sites.insert(child, idx);
                }
            }
            EventKind::ThreadStart => {
                if !ev.tid.is_empty() {
                    if let Some(&create_idx) = self.thread_create_sites.get(&ev.tid) {
                        self.causal_preds[idx].push(create_idx);
                    }
                }
            }
            EventKind::MemWrite => {
                if !ev.res.is_empty() {
                    self.last_write_by_res.insert(ev.res.clone(), idx);
                }
            }
            EventKind::MemRead => {
                if !ev.res.is_empty() {
                    if let Some(&w_idx) = self.last_write_by_res.get(&ev.res) {
                        self.rf_pred[idx] = Some(w_idx);
                    }
                }
            }
            _ => {}
        }

        if ev.tid.is_empty() {
            return IncrementalTrigger::None;
        }

        let classified = classify_event(ev, &self.submitted_task_pool);
        let tid = &ev.tid;

        match classified {
            ClassifiedEvent::LatchWait { key, display } => {
                if let Some(sigs) = self.signals_by_key.get(&key) {
                    if let Some(&last_sig) = sigs.last() {
                        self.causal_preds[idx].push(last_sig);
                    }
                }
                let (held_locks, held_cs_ids) = self.current_held_locks(tid);
                let wn_idx = self.wait_nodes.len();
                self.wait_nodes.push(WaitNode {
                    tid: tid.clone(),
                    held_locks,
                    held_cs_ids,
                    waiting_on: display,
                    waiting_key: key.clone(),
                    waiting_kind: PrimitiveKind::CountDownLatch,
                    event_index: idx,
                    step: ev.step,
                    location: ev.loc.clone(),
                });
                self.wait_indices_by_key.entry(key).or_default().push(wn_idx);
                IncrementalTrigger::WaitNodeAdded(wn_idx)
            }
            ClassifiedEvent::LatchSignal { key } => {
                self.signals_by_key.entry(key).or_default().push(idx);
                IncrementalTrigger::SignalAdded(PrimitiveKind::CountDownLatch, idx)
            }
            ClassifiedEvent::FutureWait {
                key,
                display,
                pool_key,
            } => {
                if let Some(sigs) = self.signals_by_key.get(&key) {
                    if let Some(&first_sig) = sigs.first() {
                        self.causal_preds[idx].push(first_sig);
                    }
                }
                let (held_locks, held_cs_ids) = self.current_held_locks(tid);
                let (held_pools, held_pool_cs_ids) = self.current_held_pools(tid);

                let mut pool_wait_triggered = None;
                if let Some(pk) = pool_key {
                    if held_pools.contains(&pk) {
                        let pw_idx = self.pool_waits.len();
                        self.pool_waits.push(PoolTaskWait {
                            tid: tid.clone(),
                            pool_key: pk,
                            task_key: Some(key.clone()),
                            held_locks: held_locks.clone(),
                            held_cs_ids: held_cs_ids.clone(),
                            held_pools,
                            held_pool_cs_ids,
                            event_index: idx,
                            step: ev.step,
                            location: ev.loc.clone(),
                        });
                        pool_wait_triggered = Some(pw_idx);
                    }
                }

                let wn_idx = self.wait_nodes.len();
                self.wait_nodes.push(WaitNode {
                    tid: tid.clone(),
                    held_locks,
                    held_cs_ids,
                    waiting_on: display,
                    waiting_key: key.clone(),
                    waiting_kind: PrimitiveKind::CompletableFuture,
                    event_index: idx,
                    step: ev.step,
                    location: ev.loc.clone(),
                });
                self.wait_indices_by_key.entry(key).or_default().push(wn_idx);
                if let Some(pw_idx) = pool_wait_triggered {
                    return IncrementalTrigger::PoolWaitAdded(pw_idx);
                }
                IncrementalTrigger::WaitNodeAdded(wn_idx)
            }
            ClassifiedEvent::FutureSignal { key } => {
                self.signals_by_key.entry(key).or_default().push(idx);
                IncrementalTrigger::SignalAdded(PrimitiveKind::CompletableFuture, idx)
            }
            ClassifiedEvent::ThreadJoinWait { key, target_tid } => {
                if let Some(sigs) = self.signals_by_key.get(&key) {
                    if let Some(&end_idx) = sigs.first() {
                        self.causal_preds[idx].push(end_idx);
                    }
                }
                let (held_locks, held_cs_ids) = self.current_held_locks(tid);
                let wn_idx = self.wait_nodes.len();
                self.wait_nodes.push(WaitNode {
                    tid: tid.clone(),
                    held_locks,
                    held_cs_ids,
                    waiting_on: target_tid,
                    waiting_key: key.clone(),
                    waiting_kind: PrimitiveKind::ThreadJoin,
                    event_index: idx,
                    step: ev.step,
                    location: ev.loc.clone(),
                });
                self.wait_indices_by_key.entry(key).or_default().push(wn_idx);
                IncrementalTrigger::WaitNodeAdded(wn_idx)
            }
            ClassifiedEvent::ThreadEndSignal { key } => {
                self.signals_by_key.entry(key).or_default().push(idx);
                IncrementalTrigger::SignalAdded(PrimitiveKind::ThreadJoin, idx)
            }
            ClassifiedEvent::PoolSlotAcquire { pool_key, capacity } => {
                self.pool_capacities
                    .entry(pool_key.clone())
                    .and_modify(|c| *c = (*c).min(capacity))
                    .or_insert(capacity);
                let stack = self
                    .pool_stacks
                    .entry((tid.clone(), pool_key.clone()))
                    .or_default();
                if stack.is_empty() {
                    let pcs_id = self.pool_cs.len();
                    self.pool_cs.push(PoolCriticalSection {
                        pool: pool_key.clone(),
                        acq_idx: idx,
                        rel_idx: None,
                    });
                    self.acq_to_pool_cs.insert(idx, pcs_id);
                    self.active_pool_cs
                        .entry(tid.clone())
                        .or_default()
                        .insert(pool_key, pcs_id);
                    stack.push(pcs_id);
                } else {
                    let existing = *stack.last().unwrap_or(&0);
                    stack.push(existing);
                }
                IncrementalTrigger::None
            }
            ClassifiedEvent::PoolSlotRelease { pool_key } => {
                if let Some(stack) = self.pool_stacks.get_mut(&(tid.clone(), pool_key.clone())) {
                    if let Some(pcs_id) = stack.pop() {
                        if stack.is_empty() {
                            self.pool_cs[pcs_id].rel_idx = Some(idx);
                            if let Some(map) = self.active_pool_cs.get_mut(tid) {
                                map.remove(&pool_key);
                            }
                        }
                    }
                }
                IncrementalTrigger::None
            }
            ClassifiedEvent::PoolTaskSubmit {
                task_key,
                pool_key,
                capacity,
            } => {
                if let Some(cap) = capacity {
                    self.pool_capacities
                        .entry(pool_key.clone())
                        .and_modify(|c| *c = (*c).min(cap))
                        .or_insert(cap);
                }
                self.submitted_task_pool.insert(task_key, pool_key);
                IncrementalTrigger::None
            }
            ClassifiedEvent::PoolTaskWait {
                pool_key,
                task_key,
                capacity,
            } => {
                if let Some(cap) = capacity {
                    self.pool_capacities
                        .entry(pool_key.clone())
                        .and_modify(|c| *c = (*c).min(cap))
                        .or_insert(cap);
                }
                let (held_locks, held_cs_ids) = self.current_held_locks(tid);
                let (held_pools, held_pool_cs_ids) = self.current_held_pools(tid);
                let pw_idx = self.pool_waits.len();
                self.pool_waits.push(PoolTaskWait {
                    tid: tid.clone(),
                    pool_key,
                    task_key,
                    held_locks,
                    held_cs_ids,
                    held_pools,
                    held_pool_cs_ids,
                    event_index: idx,
                    step: ev.step,
                    location: ev.loc.clone(),
                });
                IncrementalTrigger::PoolWaitAdded(pw_idx)
            }
            ClassifiedEvent::MutexAcquire { lock } => {
                let (held_locks, held_cs_ids) = self.current_held_locks(tid);
                let stack = self
                    .lock_stacks
                    .entry((tid.clone(), lock.clone()))
                    .or_default();
                let is_outermost = stack.is_empty();
                let mut trigger = IncrementalTrigger::None;
                if is_outermost && !held_locks.contains(&lock) {
                    let wn_idx = self.wait_nodes.len();
                    self.wait_nodes.push(WaitNode {
                        tid: tid.clone(),
                        held_locks,
                        held_cs_ids,
                        waiting_on: lock.clone(),
                        waiting_key: lock.clone(),
                        waiting_kind: PrimitiveKind::Lock,
                        event_index: idx,
                        step: ev.step,
                        location: ev.loc.clone(),
                    });
                    trigger = IncrementalTrigger::WaitNodeAdded(wn_idx);

                    let cs_id = self.critical_sections.len();
                    self.critical_sections.push(CriticalSection {
                        lock: lock.clone(),
                        tid: tid.clone(),
                        acq_idx: idx,
                        rel_idx: None,
                    });
                    self.acq_to_cs.insert(idx, cs_id);
                    self.active_lock_cs
                        .entry(tid.clone())
                        .or_default()
                        .insert(lock.clone(), cs_id);
                    stack.push(cs_id);
                } else {
                    let existing = *stack.last().unwrap_or(&0);
                    stack.push(existing);
                }
                *self
                    .active_lock_order
                    .entry(tid.clone())
                    .or_default()
                    .entry(lock)
                    .or_insert(0) += 1;
                trigger
            }
            ClassifiedEvent::MutexRelease { lock } => {
                if let Some(order_map) = self.active_lock_order.get_mut(tid) {
                    if let Some(depth) = order_map.get_mut(&lock) {
                        if *depth > 0 {
                            *depth -= 1;
                        }
                    }
                }
                if let Some(stack) = self.lock_stacks.get_mut(&(tid.clone(), lock.clone())) {
                    if let Some(cs_id) = stack.pop() {
                        if stack.is_empty() {
                            self.critical_sections[cs_id].rel_idx = Some(idx);
                            if let Some(cs_map) = self.active_lock_cs.get_mut(tid) {
                                cs_map.remove(&lock);
                            }
                        }
                    }
                }
                IncrementalTrigger::None
            }
            ClassifiedEvent::MutexBlock { lock } => {
                let (held_locks, held_cs_ids) = self.current_held_locks(tid);
                if held_locks.contains(&lock) {
                    return IncrementalTrigger::None;
                }
                let wn_idx = self.wait_nodes.len();
                self.wait_nodes.push(WaitNode {
                    tid: tid.clone(),
                    held_locks,
                    held_cs_ids,
                    waiting_on: lock.clone(),
                    waiting_key: lock,
                    waiting_kind: PrimitiveKind::Lock,
                    event_index: idx,
                    step: ev.step,
                    location: ev.loc.clone(),
                });
                IncrementalTrigger::WaitNodeAdded(wn_idx)
            }
            ClassifiedEvent::Other => IncrementalTrigger::None,
        }
    }

    /// Resolve the effective unblocking signal event index for a cross-primitive wait.
    fn effective_signal_for_wait(&self, node: &WaitNode) -> Option<usize> {
        let sigs = self.signals_by_key.get(&node.waiting_key)?;
        if sigs.is_empty() {
            return None;
        }
        match node.waiting_kind {
            PrimitiveKind::ThreadJoin | PrimitiveKind::CompletableFuture => sigs.first().copied(),
            PrimitiveKind::CountDownLatch => {
                let before_end = sigs.partition_point(|&s| s < node.event_index);
                if before_end == 0 {
                    sigs.first().copied()
                } else if before_end == 1 {
                    Some(sigs[0])
                } else {
                    let first_tid = &self.events[sigs[0]].tid;
                    if sigs[..before_end]
                        .iter()
                        .all(|&s| &self.events[s].tid == first_tid)
                    {
                        Some(sigs[0])
                    } else {
                        None
                    }
                }
            }
            PrimitiveKind::Lock | PrimitiveKind::BoundedExecutorPool => None,
        }
    }
}

#[derive(Clone, Debug)]
struct AbstractWaitNode {
    tid: String,
    held_locks: BTreeSet<String>,
    waiting_key: String,
    waiting_kind: PrimitiveKind,
    concrete_indices: Vec<usize>,
}

fn build_abstract_graph(index: &TraceIndex) -> (Vec<AbstractWaitNode>, Vec<Vec<usize>>) {
    let mut key_to_abs: HashMap<(String, BTreeSet<String>, String, PrimitiveKind), usize> =
        HashMap::new();
    let mut abs_nodes: Vec<AbstractWaitNode> = Vec::new();

    for (wn_idx, wn) in index.wait_nodes.iter().enumerate() {
        let abs_key = (
            wn.tid.clone(),
            wn.held_locks.clone(),
            wn.waiting_key.clone(),
            wn.waiting_kind,
        );
        if let Some(&abs_id) = key_to_abs.get(&abs_key) {
            abs_nodes[abs_id].concrete_indices.push(wn_idx);
        } else {
            let abs_id = abs_nodes.len();
            key_to_abs.insert(abs_key, abs_id);
            abs_nodes.push(AbstractWaitNode {
                tid: wn.tid.clone(),
                held_locks: wn.held_locks.clone(),
                waiting_key: wn.waiting_key.clone(),
                waiting_kind: wn.waiting_kind,
                concrete_indices: vec![wn_idx],
            });
        }
    }

    let n_abs = abs_nodes.len();
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n_abs];
    let mut holders_by_lock: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut nodes_by_tid: HashMap<&str, Vec<usize>> = HashMap::new();

    for (id, node) in abs_nodes.iter().enumerate() {
        for l in &node.held_locks {
            holders_by_lock.entry(l.as_str()).or_default().push(id);
        }
        nodes_by_tid.entry(node.tid.as_str()).or_default().push(id);
    }

    for (u_id, u_node) in abs_nodes.iter().enumerate() {
        match u_node.waiting_kind {
            PrimitiveKind::Lock => {
                if let Some(holders) = holders_by_lock.get(u_node.waiting_key.as_str()) {
                    for &v_id in holders {
                        if abs_nodes[v_id].tid != u_node.tid {
                            adj[u_id].push(v_id);
                        }
                    }
                }
            }
            PrimitiveKind::CountDownLatch
            | PrimitiveKind::CompletableFuture
            | PrimitiveKind::ThreadJoin => {
                let mut max_sig_by_tid: HashMap<&str, usize> = HashMap::new();
                for &cu_idx in &u_node.concrete_indices {
                    let cu = &index.wait_nodes[cu_idx];
                    if let Some(sig_idx) = index.effective_signal_for_wait(cu) {
                        let sig_tid = index.events[sig_idx].tid.as_str();
                        if sig_tid != u_node.tid {
                            max_sig_by_tid
                                .entry(sig_tid)
                                .and_modify(|m| *m = (*m).max(sig_idx))
                                .or_insert(sig_idx);
                        }
                    }
                }
                for (sig_tid, max_sig_idx) in max_sig_by_tid {
                    if let Some(v_cands) = nodes_by_tid.get(sig_tid) {
                        for &v_id in v_cands {
                            let has_before = abs_nodes[v_id]
                                .concrete_indices
                                .iter()
                                .any(|&cv_idx| index.wait_nodes[cv_idx].event_index < max_sig_idx);
                            if has_before {
                                adj[u_id].push(v_id);
                            }
                        }
                    }
                }
            }
            PrimitiveKind::BoundedExecutorPool => {}
        }
        adj[u_id].sort_unstable();
        adj[u_id].dedup();
    }

    (abs_nodes, adj)
}

fn enumerate_abstract_cycles(
    abs_nodes: &[AbstractWaitNode],
    adj: &[Vec<usize>],
    required_abs_filter: Option<&HashSet<usize>>,
) -> Vec<Vec<usize>> {
    let n = abs_nodes.len();
    let mut cycles: Vec<Vec<usize>> = Vec::new();

    if let Some(filter) = required_abs_filter {
        if filter.is_empty() {
            return cycles;
        }
    }

    for start in 0..n {
        let mut path = vec![start];
        let mut used_tids: HashSet<&str> = HashSet::new();
        used_tids.insert(abs_nodes[start].tid.as_str());

        dfs_cycles(
            start,
            start,
            abs_nodes,
            adj,
            &mut path,
            &mut used_tids,
            required_abs_filter,
            &mut cycles,
        );
        if cycles.len() >= MAX_ABSTRACT_CYCLES {
            break;
        }
    }

    cycles
}

#[allow(clippy::too_many_arguments)]
fn dfs_cycles<'a>(
    start: usize,
    curr: usize,
    abs_nodes: &'a [AbstractWaitNode],
    adj: &[Vec<usize>],
    path: &mut Vec<usize>,
    used_tids: &mut HashSet<&'a str>,
    required_abs_filter: Option<&HashSet<usize>>,
    cycles: &mut Vec<Vec<usize>>,
) {
    if cycles.len() >= MAX_ABSTRACT_CYCLES {
        return;
    }
    for &next in &adj[curr] {
        if next == start && path.len() >= 2 {
            let matches_filter = match required_abs_filter {
                Some(filter) => path.iter().any(|id| filter.contains(id)),
                None => true,
            };
            if matches_filter {
                cycles.push(path.clone());
                if cycles.len() >= MAX_ABSTRACT_CYCLES {
                    return;
                }
            }
            continue;
        }
        if next <= start || path.len() >= MAX_CYCLE_LEN {
            continue;
        }
        let next_tid = abs_nodes[next].tid.as_str();
        if used_tids.contains(next_tid) {
            continue;
        }
        path.push(next);
        used_tids.insert(next_tid);
        dfs_cycles(
            start,
            next,
            abs_nodes,
            adj,
            path,
            used_tids,
            required_abs_filter,
            cycles,
        );
        used_tids.remove(next_tid);
        path.pop();
    }
}

fn has_common_guard_lock<'a, I>(held_sets: I) -> bool
where
    I: IntoIterator<Item = &'a BTreeSet<String>>,
{
    let mut seen: HashSet<&str> = HashSet::new();
    for set in held_sets {
        for lock in set {
            if !seen.insert(lock.as_str()) {
                return true;
            }
        }
    }
    false
}

enum VerifyOutcome {
    Proven(DeadlockWitness),
    RejectedSyncPreserving,
}

fn compute_canonical_signature(participants: &[DeadlockParticipant]) -> String {
    if participants.is_empty() {
        return "spd:empty".to_string();
    }
    let parts: Vec<String> = participants
        .iter()
        .map(|p| {
            format!(
                "{}[{}]->{:?}:{}",
                p.tid,
                p.held_primitives.join(","),
                p.waiting_kind,
                p.waiting_on
            )
        })
        .collect();
    let min_pos = parts
        .iter()
        .enumerate()
        .min_by(|(_, a), (_, b)| a.cmp(b))
        .map(|(i, _)| i)
        .unwrap_or(0);
    let mut rotated = Vec::with_capacity(parts.len());
    rotated.extend_from_slice(&parts[min_pos..]);
    rotated.extend_from_slice(&parts[..min_pos]);
    format!("spd:{}", rotated.join(" -> "))
}

fn compute_fork_and_forced(
    events: &[CanonicalEvent],
    witness_indices: &[usize],
    participants: &[DeadlockParticipant],
) -> (u64, String) {
    if events.is_empty() {
        return (0, String::new());
    }
    for (pos, &w_idx) in witness_indices.iter().enumerate() {
        if w_idx != pos {
            return (events[pos].step, events[w_idx].tid.clone());
        }
    }
    let next_pos = witness_indices.len();
    if next_pos < events.len() {
        (events[next_pos].step, events[next_pos].tid.clone())
    } else {
        let fallback_step = events.last().map(|e| e.step).unwrap_or(0);
        let fallback_tid = participants
            .first()
            .map(|p| p.tid.clone())
            .unwrap_or_default();
        (fallback_step, fallback_tid)
    }
}

struct IdealClosure<'a> {
    ideal: HashSet<usize>,
    active_cs_in_ideal: HashMap<&'a str, Vec<usize>>,
    active_pool_cs_in_ideal: HashMap<&'a str, Vec<usize>>,
}

/// Computes the minimal sync-preserving ideal closure strictly before `target_events`
/// without hitting any event in `forbidden_signals`.
fn compute_sync_preserving_ideal<'a>(
    index: &'a TraceIndex,
    target_events: &[usize],
    forbidden_signals: &[usize],
) -> Option<IdealClosure<'a>> {
    let targets: HashSet<usize> = target_events.iter().copied().collect();
    let forbidden: HashSet<usize> = forbidden_signals.iter().copied().collect();

    let mut ideal: HashSet<usize> = HashSet::new();
    let mut worklist: VecDeque<usize> = VecDeque::new();
    let mut active_cs_in_ideal: HashMap<&'a str, Vec<usize>> = HashMap::new();
    let mut active_pool_cs_in_ideal: HashMap<&'a str, Vec<usize>> = HashMap::new();

    let enqueue = |ev_idx: usize,
                   ideal: &mut HashSet<usize>,
                   worklist: &mut VecDeque<usize>|
     -> Result<(), ()> {
        if targets.contains(&ev_idx) || forbidden.contains(&ev_idx) {
            return Err(());
        }
        if ideal.insert(ev_idx) {
            worklist.push_back(ev_idx);
        }
        Ok(())
    };

    for &t_idx in target_events {
        if let Some(prev) = index.po_prev[t_idx] {
            enqueue(prev, &mut ideal, &mut worklist).ok()?;
        }
    }

    while let Some(ev_idx) = worklist.pop_front() {
        if let Some(prev) = index.po_prev[ev_idx] {
            enqueue(prev, &mut ideal, &mut worklist).ok()?;
        }
        for &c_pred in &index.causal_preds[ev_idx] {
            enqueue(c_pred, &mut ideal, &mut worklist).ok()?;
        }
        if let Some(w_idx) = index.rf_pred[ev_idx] {
            enqueue(w_idx, &mut ideal, &mut worklist).ok()?;
        }
        if let Some(&cs_id) = index.acq_to_cs.get(&ev_idx) {
            let cs = &index.critical_sections[cs_id];
            let entry = active_cs_in_ideal.entry(cs.lock.as_str()).or_default();
            for &other_id in entry.iter() {
                let earlier_id = other_id.min(cs_id);
                let rel = index.critical_sections[earlier_id].rel_idx?;
                enqueue(rel, &mut ideal, &mut worklist).ok()?;
            }
            entry.push(cs_id);
        }
        if let Some(&pcs_id) = index.acq_to_pool_cs.get(&ev_idx) {
            let pcs = &index.pool_cs[pcs_id];
            let cap = index.pool_capacities.get(&pcs.pool).copied().unwrap_or(1);
            let entry = active_pool_cs_in_ideal
                .entry(pcs.pool.as_str())
                .or_default();
            if cap == 1 {
                for &other_id in entry.iter() {
                    let earlier_id = other_id.min(pcs_id);
                    let rel = index.pool_cs[earlier_id].rel_idx?;
                    enqueue(rel, &mut ideal, &mut worklist).ok()?;
                }
            }
            entry.push(pcs_id);
        }
    }

    for &t_idx in target_events {
        if ideal.contains(&t_idx) {
            return None;
        }
    }
    for &sig in forbidden_signals {
        if ideal.contains(&sig) {
            return None;
        }
    }

    Some(IdealClosure {
        ideal,
        active_cs_in_ideal,
        active_pool_cs_in_ideal,
    })
}

fn check_held_locks_at_boundary<'a>(
    index: &'a TraceIndex,
    closure: &IdealClosure<'a>,
    held_cs_lists: impl Iterator<Item = &'a [usize]>,
    waited_locks: &HashSet<&str>,
) -> bool {
    let mut expected_holders: HashMap<&str, (&str, usize)> = HashMap::new();
    for cs_list in held_cs_lists {
        for &cs_id in cs_list {
            let cs = &index.critical_sections[cs_id];
            if !closure.ideal.contains(&cs.acq_idx) {
                return false;
            }
            if cs.rel_idx.is_some_and(|r| closure.ideal.contains(&r)) {
                return false;
            }
            expected_holders.insert(cs.lock.as_str(), (cs.tid.as_str(), cs_id));
        }
    }

    for (lock, cs_ids) in &closure.active_cs_in_ideal {
        if expected_holders.contains_key(lock) || waited_locks.contains(lock) {
            for &cs_id in cs_ids {
                let cs = &index.critical_sections[cs_id];
                let is_open = cs.rel_idx.is_none_or(|r| !closure.ideal.contains(&r));
                if is_open && expected_holders.get(lock) != Some(&(cs.tid.as_str(), cs_id)) {
                    return false;
                }
            }
        }
    }
    true
}

/// Core PLDI '23 Sync-Preserving Ideal Closure + Dependency DAG Feasibility Check.
fn verify_sync_preserving_cycle(
    index: &TraceIndex,
    nodes: &[&WaitNode],
    required_unreached_signals: &[usize],
) -> VerifyOutcome {
    let target_events: Vec<usize> = nodes.iter().map(|n| n.event_index).collect();
    let Some(closure) =
        compute_sync_preserving_ideal(index, &target_events, required_unreached_signals)
    else {
        return VerifyOutcome::RejectedSyncPreserving;
    };

    let waited_locks: HashSet<&str> = nodes
        .iter()
        .filter(|n| n.waiting_kind == PrimitiveKind::Lock)
        .map(|n| n.waiting_key.as_str())
        .collect();

    if !check_held_locks_at_boundary(
        index,
        &closure,
        nodes.iter().map(|n| n.held_cs_ids.as_slice()),
        &waited_locks,
    ) {
        return VerifyOutcome::RejectedSyncPreserving;
    }

    let Some(witness_event_indices) = build_dag_and_toposort(
        index,
        &closure.ideal,
        &closure.active_cs_in_ideal,
        &closure.active_pool_cs_in_ideal,
    ) else {
        return VerifyOutcome::RejectedSyncPreserving;
    };

    let mut participants: Vec<DeadlockParticipant> = nodes
        .iter()
        .map(|n| DeadlockParticipant {
            tid: n.tid.clone(),
            held_primitives: n.held_locks.iter().cloned().collect(),
            waiting_on: n.waiting_on.clone(),
            waiting_kind: n.waiting_kind,
            event_index: n.event_index,
            step: n.step,
            location: n.location.clone(),
        })
        .collect();

    if let Some(min_pos) = participants
        .iter()
        .enumerate()
        .min_by_key(|(_, p)| p.event_index)
        .map(|(i, _)| i)
    {
        participants.rotate_left(min_pos);
    }

    let kinds: BTreeSet<PrimitiveKind> = participants.iter().map(|p| p.waiting_kind).collect();
    let is_cross_primitive = kinds.len() > 1;
    let signature = compute_canonical_signature(&participants);
    let (fork_step, forced_tid) =
        compute_fork_and_forced(&index.events, &witness_event_indices, &participants);
    let witness_schedule_tids = witness_event_indices
        .iter()
        .map(|&idx| index.events[idx].tid.clone())
        .collect();

    VerifyOutcome::Proven(DeadlockWitness {
        signature,
        is_cross_primitive,
        participants,
        fork_step,
        forced_tid,
        witness_event_indices,
        witness_schedule_tids,
    })
}

fn verify_sync_preserving_pool_starvation(
    index: &TraceIndex,
    pool_waits: &[&PoolTaskWait],
    pool_key: &str,
    capacity: usize,
) -> VerifyOutcome {
    let target_events: Vec<usize> = pool_waits.iter().map(|p| p.event_index).collect();
    let Some(closure) = compute_sync_preserving_ideal(index, &target_events, &[]) else {
        return VerifyOutcome::RejectedSyncPreserving;
    };

    for pw in pool_waits {
        if let Some(tk) = &pw.task_key {
            if let Some(sigs) = index.signals_by_key.get(tk) {
                if sigs.iter().any(|s| closure.ideal.contains(s)) {
                    return VerifyOutcome::RejectedSyncPreserving;
                }
            }
        }
    }

    let empty_waited: HashSet<&str> = HashSet::new();
    if !check_held_locks_at_boundary(
        index,
        &closure,
        pool_waits.iter().map(|p| p.held_cs_ids.as_slice()),
        &empty_waited,
    ) {
        return VerifyOutcome::RejectedSyncPreserving;
    }

    let mut open_slots_on_pool = 0usize;
    for pw in pool_waits {
        let mut holds_target_pool = false;
        for &pcs_id in &pw.held_pool_cs_ids {
            let pcs = &index.pool_cs[pcs_id];
            if pcs.pool == pool_key {
                if !closure.ideal.contains(&pcs.acq_idx)
                    || pcs.rel_idx.is_some_and(|r| closure.ideal.contains(&r))
                {
                    return VerifyOutcome::RejectedSyncPreserving;
                }
                holds_target_pool = true;
                open_slots_on_pool += 1;
            }
        }
        if !holds_target_pool {
            return VerifyOutcome::RejectedSyncPreserving;
        }
    }
    if open_slots_on_pool < capacity {
        return VerifyOutcome::RejectedSyncPreserving;
    }

    let Some(witness_event_indices) = build_dag_and_toposort(
        index,
        &closure.ideal,
        &closure.active_cs_in_ideal,
        &closure.active_pool_cs_in_ideal,
    ) else {
        return VerifyOutcome::RejectedSyncPreserving;
    };

    let mut participants: Vec<DeadlockParticipant> = pool_waits
        .iter()
        .map(|pw| {
            let mut held: BTreeSet<String> = pw.held_locks.clone();
            for p in &pw.held_pools {
                held.insert(p.clone());
            }
            DeadlockParticipant {
                tid: pw.tid.clone(),
                held_primitives: held.into_iter().collect(),
                waiting_on: pool_key.to_string(),
                waiting_kind: PrimitiveKind::BoundedExecutorPool,
                event_index: pw.event_index,
                step: pw.step,
                location: pw.location.clone(),
            }
        })
        .collect();
    participants.sort_by_key(|p| p.event_index);

    let signature = compute_canonical_signature(&participants);
    let (fork_step, forced_tid) =
        compute_fork_and_forced(&index.events, &witness_event_indices, &participants);
    let witness_schedule_tids = witness_event_indices
        .iter()
        .map(|&idx| index.events[idx].tid.clone())
        .collect();

    VerifyOutcome::Proven(DeadlockWitness {
        signature,
        is_cross_primitive: false,
        participants,
        fork_step,
        forced_tid,
        witness_event_indices,
        witness_schedule_tids,
    })
}

fn build_dag_and_toposort(
    index: &TraceIndex,
    ideal: &HashSet<usize>,
    active_cs_in_ideal: &HashMap<&str, Vec<usize>>,
    active_pool_cs_in_ideal: &HashMap<&str, Vec<usize>>,
) -> Option<Vec<usize>> {
    if ideal.is_empty() {
        return Some(Vec::new());
    }

    let mut adj: HashMap<usize, Vec<usize>> = HashMap::with_capacity(ideal.len());
    let mut in_deg: HashMap<usize, usize> = HashMap::with_capacity(ideal.len());
    for &u in ideal {
        adj.insert(u, Vec::new());
        in_deg.insert(u, 0);
    }

    let add_edge = |u: usize,
                    v: usize,
                    adj: &mut HashMap<usize, Vec<usize>>,
                    in_deg: &mut HashMap<usize, usize>| {
        if u != v {
            adj.entry(u).or_default().push(v);
            *in_deg.entry(v).or_insert(0) += 1;
        }
    };

    let mut writes_in_ideal_by_res: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut reads_in_ideal: Vec<(usize, &str, usize)> = Vec::new();

    for &v in ideal {
        if let Some(u) = index.po_prev[v] {
            if ideal.contains(&u) {
                add_edge(u, v, &mut adj, &mut in_deg);
            }
        }
        for &u in &index.causal_preds[v] {
            if ideal.contains(&u) {
                add_edge(u, v, &mut adj, &mut in_deg);
            }
        }
        if let Some(w) = index.rf_pred[v] {
            if ideal.contains(&w) {
                add_edge(w, v, &mut adj, &mut in_deg);
                if !index.events[v].res.is_empty() {
                    reads_in_ideal.push((v, index.events[v].res.as_str(), w));
                }
            }
        }
        let ev = &index.events[v];
        if ev.kind == EventKind::MemWrite && !ev.res.is_empty() {
            writes_in_ideal_by_res
                .entry(ev.res.as_str())
                .or_default()
                .push(v);
        }
    }

    for writes in writes_in_ideal_by_res.values_mut() {
        writes.sort_unstable();
        for pair in writes.windows(2) {
            add_edge(pair[0], pair[1], &mut adj, &mut in_deg);
        }
    }
    for (r, res, w) in reads_in_ideal {
        if let Some(writes) = writes_in_ideal_by_res.get(res) {
            let next_pos = writes.partition_point(|&x| x <= w);
            if next_pos < writes.len() {
                add_edge(r, writes[next_pos], &mut adj, &mut in_deg);
            }
        }
    }

    for cs_ids in active_cs_in_ideal.values() {
        if cs_ids.len() < 2 {
            continue;
        }
        let mut sorted = cs_ids.clone();
        sorted.sort_by_key(|&id| index.critical_sections[id].acq_idx);
        for pair in sorted.windows(2) {
            let rel = index.critical_sections[pair[0]].rel_idx?;
            let next_acq = index.critical_sections[pair[1]].acq_idx;
            if ideal.contains(&rel) && ideal.contains(&next_acq) {
                add_edge(rel, next_acq, &mut adj, &mut in_deg);
            } else {
                return None;
            }
        }
    }

    for (&pool, pcs_ids) in active_pool_cs_in_ideal {
        let cap = index.pool_capacities.get(pool).copied().unwrap_or(1);
        if cap != 1 || pcs_ids.len() < 2 {
            continue;
        }
        let mut sorted = pcs_ids.clone();
        sorted.sort_by_key(|&id| index.pool_cs[id].acq_idx);
        for pair in sorted.windows(2) {
            let rel = index.pool_cs[pair[0]].rel_idx?;
            let next_acq = index.pool_cs[pair[1]].acq_idx;
            if ideal.contains(&rel) && ideal.contains(&next_acq) {
                add_edge(rel, next_acq, &mut adj, &mut in_deg);
            } else {
                return None;
            }
        }
    }

    let mut heap: BinaryHeap<Reverse<usize>> = BinaryHeap::new();
    for (&u, &deg) in &in_deg {
        if deg == 0 {
            heap.push(Reverse(u));
        }
    }

    let mut order = Vec::with_capacity(ideal.len());
    while let Some(Reverse(u)) = heap.pop() {
        order.push(u);
        if let Some(neighbors) = adj.get(&u) {
            for &v in neighbors {
                if let Some(d) = in_deg.get_mut(&v) {
                    *d -= 1;
                    if *d == 0 {
                        heap.push(Reverse(v));
                    }
                }
            }
        }
    }

    if order.len() == ideal.len() {
        Some(order)
    } else {
        None
    }
}

fn evaluate_abstract_cycle(
    index: &TraceIndex,
    abs_nodes: &[AbstractWaitNode],
    abs_cycle: &[usize],
    checked_cycles: &mut HashSet<Vec<usize>>,
    seen_signatures: &mut HashSet<String>,
    report: &mut SpdReport,
    mut newly_emitted: Option<&mut Vec<DeadlockWitness>>,
) {
    if has_common_guard_lock(abs_cycle.iter().map(|&id| &abs_nodes[id].held_locks)) {
        let key: Vec<usize> = abs_cycle
            .iter()
            .filter_map(|&id| abs_nodes[id].concrete_indices.first().copied())
            .map(|wn_idx| index.wait_nodes[wn_idx].event_index)
            .collect();
        if checked_cycles.insert(key) {
            report.candidate_cycles_checked += 1;
            report.rejected_common_guard_lock += 1;
        }
        return;
    }

    let mut chosen: Vec<usize> = Vec::with_capacity(abs_cycle.len());
    let mut combos_tried = 0usize;
    let mut found_for_abs = false;

    instantiate_concrete_cycle(
        index,
        abs_nodes,
        abs_cycle,
        0,
        &mut chosen,
        &mut combos_tried,
        &mut found_for_abs,
        checked_cycles,
        seen_signatures,
        report,
        newly_emitted.as_deref_mut(),
    );
}

#[allow(clippy::too_many_arguments)]
fn instantiate_concrete_cycle(
    index: &TraceIndex,
    abs_nodes: &[AbstractWaitNode],
    abs_cycle: &[usize],
    pos: usize,
    chosen: &mut Vec<usize>,
    combos_tried: &mut usize,
    found_for_abs: &mut bool,
    checked_cycles: &mut HashSet<Vec<usize>>,
    seen_signatures: &mut HashSet<String>,
    report: &mut SpdReport,
    mut newly_emitted: Option<&mut Vec<DeadlockWitness>>,
) {
    if *found_for_abs || *combos_tried >= MAX_CONCRETE_COMBINATIONS_PER_CYCLE {
        return;
    }

    if pos == abs_cycle.len() {
        let mut required_signals = Vec::new();
        let k = chosen.len();
        for i in 0..k {
            let u = &index.wait_nodes[chosen[i]];
            let v = &index.wait_nodes[chosen[(i + 1) % k]];
            match u.waiting_kind {
                PrimitiveKind::Lock => {
                    if !v.held_locks.contains(&u.waiting_key) {
                        return;
                    }
                }
                PrimitiveKind::CountDownLatch
                | PrimitiveKind::CompletableFuture
                | PrimitiveKind::ThreadJoin => {
                    let Some(sig_idx) = index.effective_signal_for_wait(u) else {
                        return;
                    };
                    if index.events[sig_idx].tid != v.tid || v.event_index >= sig_idx {
                        return;
                    }
                    required_signals.push(sig_idx);
                }
                PrimitiveKind::BoundedExecutorPool => return,
            }
        }

        let mut cycle_key: Vec<usize> = chosen
            .iter()
            .map(|&wn_idx| index.wait_nodes[wn_idx].event_index)
            .collect();
        cycle_key.sort_unstable();
        if !checked_cycles.insert(cycle_key) {
            return;
        }

        *combos_tried += 1;
        report.candidate_cycles_checked += 1;
        let refs: Vec<&WaitNode> = chosen.iter().map(|&idx| &index.wait_nodes[idx]).collect();

        match verify_sync_preserving_cycle(index, &refs, &required_signals) {
            VerifyOutcome::Proven(witness) => {
                *found_for_abs = true;
                if seen_signatures.insert(witness.signature.clone()) {
                    report.deadlocks.push(witness.clone());
                    if let Some(out) = newly_emitted.as_deref_mut() {
                        out.push(witness);
                    }
                }
            }
            VerifyOutcome::RejectedSyncPreserving => {
                report.rejected_sync_preserving += 1;
            }
        }
        return;
    }

    let abs_id = abs_cycle[pos];
    for &wn_idx in &abs_nodes[abs_id].concrete_indices {
        if pos > 0 {
            let prev = &index.wait_nodes[chosen[pos - 1]];
            let curr = &index.wait_nodes[wn_idx];
            if matches!(
                prev.waiting_kind,
                PrimitiveKind::CountDownLatch
                    | PrimitiveKind::CompletableFuture
                    | PrimitiveKind::ThreadJoin
            ) {
                let Some(sig_idx) = index.effective_signal_for_wait(prev) else {
                    continue;
                };
                if index.events[sig_idx].tid != curr.tid || curr.event_index >= sig_idx {
                    continue;
                }
            }
        }
        chosen.push(wn_idx);
        instantiate_concrete_cycle(
            index,
            abs_nodes,
            abs_cycle,
            pos + 1,
            chosen,
            combos_tried,
            found_for_abs,
            checked_cycles,
            seen_signatures,
            report,
            newly_emitted.as_deref_mut(),
        );
        chosen.pop();
        if *found_for_abs || *combos_tried >= MAX_CONCRETE_COMBINATIONS_PER_CYCLE {
            return;
        }
    }
}

fn evaluate_pool_starvation_for_pool(
    index: &TraceIndex,
    pool_key: &str,
    checked_cycles: &mut HashSet<Vec<usize>>,
    seen_signatures: &mut HashSet<String>,
    report: &mut SpdReport,
    mut newly_emitted: Option<&mut Vec<DeadlockWitness>>,
) {
    let capacity = index.pool_capacities.get(pool_key).copied().unwrap_or(1);
    let candidates: Vec<&PoolTaskWait> = index
        .pool_waits
        .iter()
        .filter(|pw| pw.pool_key == pool_key && pw.held_pools.contains(pool_key))
        .collect();

    if candidates.is_empty() {
        return;
    }

    if capacity == 1 {
        for pw in candidates {
            let cycle_key = vec![pw.event_index];
            if !checked_cycles.insert(cycle_key) {
                continue;
            }
            report.candidate_cycles_checked += 1;
            match verify_sync_preserving_pool_starvation(index, &[pw], pool_key, 1) {
                VerifyOutcome::Proven(witness) => {
                    if seen_signatures.insert(witness.signature.clone()) {
                        report.deadlocks.push(witness.clone());
                        if let Some(out) = newly_emitted.as_deref_mut() {
                            out.push(witness);
                        }
                    }
                }
                VerifyOutcome::RejectedSyncPreserving => {
                    report.rejected_sync_preserving += 1;
                }
            }
        }
        return;
    }

    let mut by_tid: BTreeMap<&str, Vec<&PoolTaskWait>> = BTreeMap::new();
    for pw in candidates {
        by_tid.entry(pw.tid.as_str()).or_default().push(pw);
    }
    if by_tid.len() < capacity {
        return;
    }

    let tid_groups: Vec<Vec<&PoolTaskWait>> = by_tid.into_values().collect();
    let mut chosen: Vec<&PoolTaskWait> = Vec::with_capacity(capacity);
    let mut combos = 0usize;
    let mut found = false;

    instantiate_pool_starvation_subset(
        index,
        pool_key,
        capacity,
        &tid_groups,
        0,
        &mut chosen,
        &mut combos,
        &mut found,
        checked_cycles,
        seen_signatures,
        report,
        newly_emitted.as_deref_mut(),
    );
}

#[allow(clippy::too_many_arguments)]
fn instantiate_pool_starvation_subset<'a>(
    index: &TraceIndex,
    pool_key: &str,
    capacity: usize,
    tid_groups: &[Vec<&'a PoolTaskWait>],
    group_idx: usize,
    chosen: &mut Vec<&'a PoolTaskWait>,
    combos: &mut usize,
    found: &mut bool,
    checked_cycles: &mut HashSet<Vec<usize>>,
    seen_signatures: &mut HashSet<String>,
    report: &mut SpdReport,
    mut newly_emitted: Option<&mut Vec<DeadlockWitness>>,
) {
    if *found || *combos >= MAX_CONCRETE_COMBINATIONS_PER_CYCLE {
        return;
    }
    if chosen.len() == capacity {
        let mut cycle_key: Vec<usize> = chosen.iter().map(|pw| pw.event_index).collect();
        cycle_key.sort_unstable();
        if !checked_cycles.insert(cycle_key) {
            return;
        }
        *combos += 1;
        report.candidate_cycles_checked += 1;
        if has_common_guard_lock(chosen.iter().map(|pw| &pw.held_locks)) {
            report.rejected_common_guard_lock += 1;
            return;
        }
        match verify_sync_preserving_pool_starvation(index, chosen, pool_key, capacity) {
            VerifyOutcome::Proven(witness) => {
                *found = true;
                if seen_signatures.insert(witness.signature.clone()) {
                    report.deadlocks.push(witness.clone());
                    if let Some(out) = newly_emitted.as_deref_mut() {
                        out.push(witness);
                    }
                }
            }
            VerifyOutcome::RejectedSyncPreserving => {
                report.rejected_sync_preserving += 1;
            }
        }
        return;
    }
    let remaining_needed = capacity - chosen.len();
    if tid_groups.len() - group_idx < remaining_needed {
        return;
    }
    for i in group_idx..=tid_groups.len() - remaining_needed {
        for &pw in &tid_groups[i] {
            chosen.push(pw);
            instantiate_pool_starvation_subset(
                index,
                pool_key,
                capacity,
                tid_groups,
                i + 1,
                chosen,
                combos,
                found,
                checked_cycles,
                seen_signatures,
                report,
                newly_emitted.as_deref_mut(),
            );
            chosen.pop();
            if *found || *combos >= MAX_CONCRETE_COMBINATIONS_PER_CYCLE {
                return;
            }
        }
    }
}

/// Offline Sync-Preserving Deadlock predictor (`SPDOffline`).
///
/// Indexes a canonical event trace in a single pass, enumerates deduplicated
/// wait-graph cycles across locks and cross-primitive edges (up to length 6),
/// applies guard-lock disjointness filtering, and proves zero-false-positive
/// feasibility via sync-preserving ideal closure + dependency DAG acyclicity.
pub fn predict_deadlocks_offline(events: &[CanonicalEvent]) -> SpdReport {
    let mut index = TraceIndex::default();
    for ev in events {
        index.push_event(ev);
    }

    let mut report = SpdReport::default();
    let mut checked_cycles: HashSet<Vec<usize>> = HashSet::new();
    let mut seen_signatures: HashSet<String> = HashSet::new();

    let (abs_nodes, adj) = build_abstract_graph(&index);
    let abs_cycles = enumerate_abstract_cycles(&abs_nodes, &adj, None);
    for abs_cycle in abs_cycles {
        evaluate_abstract_cycle(
            &index,
            &abs_nodes,
            &abs_cycle,
            &mut checked_cycles,
            &mut seen_signatures,
            &mut report,
            None,
        );
    }

    let pools: BTreeSet<String> = index
        .pool_waits
        .iter()
        .map(|pw| pw.pool_key.clone())
        .collect();
    for pool_key in pools {
        evaluate_pool_starvation_for_pool(
            &index,
            &pool_key,
            &mut checked_cycles,
            &mut seen_signatures,
            &mut report,
            None,
        );
    }

    report
}

/// Streaming online Sync-Preserving Deadlock detector (`SPDOnline`).
#[derive(Clone, Debug, Default)]
pub struct SpdOnlineDetector {
    index: TraceIndex,
    checked_cycles: HashSet<Vec<usize>>,
    seen_signatures: HashSet<String>,
    report: SpdReport,
}

impl SpdOnlineDetector {
    /// Creates an empty streaming SPD detector.
    pub fn new() -> Self {
        Self::default()
    }

    fn evaluate_cycles_touching_wns(
        &mut self,
        target_wns: &HashSet<usize>,
        newly_emitted: &mut Vec<DeadlockWitness>,
    ) {
        if target_wns.is_empty() {
            return;
        }
        let (abs_nodes, adj) = build_abstract_graph(&self.index);
        let target_abs: HashSet<usize> = abs_nodes
            .iter()
            .enumerate()
            .filter(|(_, node)| {
                node.concrete_indices
                    .iter()
                    .any(|idx| target_wns.contains(idx))
            })
            .map(|(id, _)| id)
            .collect();
        let abs_cycles = enumerate_abstract_cycles(&abs_nodes, &adj, Some(&target_abs));
        for abs_cycle in abs_cycles {
            evaluate_abstract_cycle(
                &self.index,
                &abs_nodes,
                &abs_cycle,
                &mut self.checked_cycles,
                &mut self.seen_signatures,
                &mut self.report,
                Some(newly_emitted),
            );
        }
    }

    /// Processes the next trace event and returns any newly proven deadlock witnesses.
    pub fn process_event(&mut self, event: &CanonicalEvent) -> Vec<DeadlockWitness> {
        let trigger = self.index.push_event(event);
        let mut newly_emitted = Vec::new();

        match trigger {
            IncrementalTrigger::None => {}
            IncrementalTrigger::WaitNodeAdded(wn_idx) => {
                let target_wns = HashSet::from([wn_idx]);
                self.evaluate_cycles_touching_wns(&target_wns, &mut newly_emitted);
            }
            IncrementalTrigger::SignalAdded(kind, sig_ev_idx) => {
                let target_wns: HashSet<usize> = match kind {
                    PrimitiveKind::ThreadJoin => {
                        let key = format!(
                            "join:{}",
                            self.index.events[sig_ev_idx].tid.to_ascii_lowercase()
                        );
                        self.index
                            .wait_indices_by_key
                            .get(&key)
                            .into_iter()
                            .flatten()
                            .copied()
                            .collect()
                    }
                    PrimitiveKind::CountDownLatch => {
                        let raw = self.index.events[sig_ev_idx].res.trim();
                        let key = normalize_prefixed_key(
                            "latch:",
                            if raw.is_empty() { "default" } else { raw },
                        );
                        self.index
                            .wait_indices_by_key
                            .get(&key)
                            .into_iter()
                            .flatten()
                            .copied()
                            .collect()
                    }
                    PrimitiveKind::CompletableFuture => {
                        let raw = self.index.events[sig_ev_idx].res.trim();
                        let key = normalize_prefixed_key(
                            "future:",
                            if raw.is_empty() { "default" } else { raw },
                        );
                        self.index
                            .wait_indices_by_key
                            .get(&key)
                            .into_iter()
                            .flatten()
                            .copied()
                            .collect()
                    }
                    PrimitiveKind::Lock | PrimitiveKind::BoundedExecutorPool => HashSet::new(),
                };
                self.evaluate_cycles_touching_wns(&target_wns, &mut newly_emitted);
            }
            IncrementalTrigger::PoolWaitAdded(pw_idx) => {
                let pool_key = self.index.pool_waits[pw_idx].pool_key.clone();
                evaluate_pool_starvation_for_pool(
                    &self.index,
                    &pool_key,
                    &mut self.checked_cycles,
                    &mut self.seen_signatures,
                    &mut self.report,
                    Some(&mut newly_emitted),
                );
                if let Some(last_wn_idx) = self.index.wait_nodes.len().checked_sub(1) {
                    if self.index.wait_nodes[last_wn_idx].event_index
                        == self.index.pool_waits[pw_idx].event_index
                    {
                        let target_wns = HashSet::from([last_wn_idx]);
                        self.evaluate_cycles_touching_wns(&target_wns, &mut newly_emitted);
                    }
                }
            }
        }

        newly_emitted
    }

    /// Returns the cumulative `SpdReport` observed so far.
    pub fn report(&self) -> SpdReport {
        self.report.clone()
    }

    /// Returns all deadlock witnesses detected so far.
    pub fn detected_deadlocks(&self) -> &[DeadlockWitness] {
        &self.report.deadlocks
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(
        step: u64,
        tid: &str,
        kind: EventKind,
        op: &str,
        res: &str,
        detail: &str,
    ) -> CanonicalEvent {
        CanonicalEvent {
            step,
            t: step * 10,
            tid: tid.to_string(),
            kind,
            op: op.to_string(),
            loc: format!("Test.java:{step}"),
            res: res.to_string(),
            detail: detail.to_string(),
        }
    }

    #[test]
    fn spd_detects_classic_ab_ba_deadlock_from_passing_trace() {
        let events = vec![
            ev(1, "T1", EventKind::SyncAcquire, "lock.acquire", "A", ""),
            ev(2, "T1", EventKind::SyncAcquire, "lock.acquire", "B", ""),
            ev(3, "T1", EventKind::SyncRelease, "lock.release", "B", ""),
            ev(4, "T1", EventKind::SyncRelease, "lock.release", "A", ""),
            ev(5, "T2", EventKind::SyncAcquire, "lock.acquire", "B", ""),
            ev(6, "T2", EventKind::SyncAcquire, "lock.acquire", "A", ""),
            ev(7, "T2", EventKind::SyncRelease, "lock.release", "A", ""),
            ev(8, "T2", EventKind::SyncRelease, "lock.release", "B", ""),
        ];

        let report = predict_deadlocks_offline(&events);
        assert_eq!(report.deadlocks.len(), 1);
        let dl = &report.deadlocks[0];
        assert!(!dl.is_cross_primitive);
        assert_eq!(dl.participants.len(), 2);
        assert_eq!(dl.fork_step, 2);
        assert_eq!(dl.forced_tid, "T2");
        assert_eq!(dl.witness_event_indices, vec![0, 4]);
        assert_eq!(dl.witness_schedule_tids, vec!["T1", "T2"]);

        let mut online = SpdOnlineDetector::new();
        for e in &events {
            online.process_event(e);
        }
        assert_eq!(online.detected_deadlocks(), report.deadlocks.as_slice());
    }

    #[test]
    fn spd_zero_fp_when_protected_by_guard_lock() {
        let events = vec![
            ev(1, "T1", EventKind::SyncAcquire, "lock.acquire", "G", ""),
            ev(2, "T1", EventKind::SyncAcquire, "lock.acquire", "A", ""),
            ev(3, "T1", EventKind::SyncAcquire, "lock.acquire", "B", ""),
            ev(4, "T1", EventKind::SyncRelease, "lock.release", "B", ""),
            ev(5, "T1", EventKind::SyncRelease, "lock.release", "A", ""),
            ev(6, "T1", EventKind::SyncRelease, "lock.release", "G", ""),
            ev(7, "T2", EventKind::SyncAcquire, "lock.acquire", "G", ""),
            ev(8, "T2", EventKind::SyncAcquire, "lock.acquire", "B", ""),
            ev(9, "T2", EventKind::SyncAcquire, "lock.acquire", "A", ""),
            ev(10, "T2", EventKind::SyncRelease, "lock.release", "A", ""),
            ev(11, "T2", EventKind::SyncRelease, "lock.release", "B", ""),
            ev(12, "T2", EventKind::SyncRelease, "lock.release", "G", ""),
        ];

        let report = predict_deadlocks_offline(&events);
        assert!(report.deadlocks.is_empty());
        assert!(report.rejected_common_guard_lock >= 1);
    }

    #[test]
    fn spd_zero_fp_when_ordered_by_thread_join_or_flag() {
        // Subtest A: ordered by ThreadEnd -> Thread.join
        let join_events = vec![
            ev(1, "T1", EventKind::SyncAcquire, "lock.acquire", "A", ""),
            ev(2, "T1", EventKind::SyncAcquire, "lock.acquire", "B", ""),
            ev(3, "T1", EventKind::SyncRelease, "lock.release", "B", ""),
            ev(4, "T1", EventKind::SyncRelease, "lock.release", "A", ""),
            ev(5, "T1", EventKind::ThreadEnd, "thread.end", "", ""),
            ev(6, "T2", EventKind::SyncAcquire, "thread.join", "T1", ""),
            ev(7, "T2", EventKind::SyncAcquire, "lock.acquire", "B", ""),
            ev(8, "T2", EventKind::SyncAcquire, "lock.acquire", "A", ""),
            ev(9, "T2", EventKind::SyncRelease, "lock.release", "A", ""),
            ev(10, "T2", EventKind::SyncRelease, "lock.release", "B", ""),
        ];

        let join_report = predict_deadlocks_offline(&join_events);
        assert!(join_report.deadlocks.is_empty());
        assert!(join_report.rejected_sync_preserving >= 1);

        // Subtest B: ordered by MemWrite(flag) -> MemRead(flag)
        let flag_events = vec![
            ev(1, "T1", EventKind::SyncAcquire, "lock.acquire", "A", ""),
            ev(2, "T1", EventKind::SyncAcquire, "lock.acquire", "B", ""),
            ev(3, "T1", EventKind::SyncRelease, "lock.release", "B", ""),
            ev(4, "T1", EventKind::SyncRelease, "lock.release", "A", ""),
            ev(5, "T1", EventKind::MemWrite, "mem.write", "flag", "1"),
            ev(6, "T2", EventKind::MemRead, "mem.read", "flag", "1"),
            ev(7, "T2", EventKind::SyncAcquire, "lock.acquire", "B", ""),
            ev(8, "T2", EventKind::SyncAcquire, "lock.acquire", "A", ""),
            ev(9, "T2", EventKind::SyncRelease, "lock.release", "A", ""),
            ev(10, "T2", EventKind::SyncRelease, "lock.release", "B", ""),
        ];

        let flag_report = predict_deadlocks_offline(&flag_events);
        assert!(flag_report.deadlocks.is_empty());
        assert!(flag_report.rejected_sync_preserving >= 1);
    }

    #[test]
    fn spd_detects_cross_primitive_lock_and_countdown_latch_deadlock() {
        let events = vec![
            ev(1, "T2", EventKind::SyncAcquire, "lock.acquire", "L", ""),
            ev(2, "T2", EventKind::SyncRelease, "lock.release", "L", ""),
            ev(
                3,
                "T2",
                EventKind::Step,
                "CountDownLatch.countDown",
                "latch:C",
                "",
            ),
            ev(4, "T1", EventKind::SyncAcquire, "lock.acquire", "L", ""),
            ev(
                5,
                "T1",
                EventKind::SyncBlock,
                "CountDownLatch.await",
                "latch:C",
                "",
            ),
            ev(6, "T1", EventKind::SyncRelease, "lock.release", "L", ""),
        ];

        let report = predict_deadlocks_offline(&events);
        assert_eq!(report.deadlocks.len(), 1);
        let dl = &report.deadlocks[0];
        assert!(dl.is_cross_primitive);
        assert_eq!(dl.participants.len(), 2);
        let kinds: BTreeSet<PrimitiveKind> =
            dl.participants.iter().map(|p| p.waiting_kind).collect();
        assert!(kinds.contains(&PrimitiveKind::Lock));
        assert!(kinds.contains(&PrimitiveKind::CountDownLatch));
        assert_eq!(dl.witness_event_indices, vec![3]);
        assert_eq!(dl.witness_schedule_tids, vec!["T1"]);
        assert_eq!(dl.fork_step, 1);
        assert_eq!(dl.forced_tid, "T1");
    }

    #[test]
    fn spd_detects_cross_primitive_lock_and_completable_future_deadlock() {
        let events = vec![
            ev(1, "T2", EventKind::SyncAcquire, "lock.acquire", "L", ""),
            ev(2, "T2", EventKind::SyncRelease, "lock.release", "L", ""),
            ev(
                3,
                "T2",
                EventKind::SyncRelease,
                "CompletableFuture.complete",
                "future:F",
                "",
            ),
            ev(4, "T1", EventKind::SyncAcquire, "lock.acquire", "L", ""),
            ev(
                5,
                "T1",
                EventKind::SyncBlock,
                "CompletableFuture.join",
                "future:F",
                "",
            ),
            ev(6, "T1", EventKind::SyncRelease, "lock.release", "L", ""),
        ];

        let report = predict_deadlocks_offline(&events);
        assert_eq!(report.deadlocks.len(), 1);
        let dl = &report.deadlocks[0];
        assert!(dl.is_cross_primitive);
        let kinds: BTreeSet<PrimitiveKind> =
            dl.participants.iter().map(|p| p.waiting_kind).collect();
        assert!(kinds.contains(&PrimitiveKind::Lock));
        assert!(kinds.contains(&PrimitiveKind::CompletableFuture));
        assert_eq!(dl.witness_event_indices, vec![3]);
    }

    #[test]
    fn spd_detects_cross_primitive_lock_and_thread_join_deadlock() {
        let events = vec![
            ev(1, "T2", EventKind::SyncAcquire, "lock.acquire", "L", ""),
            ev(2, "T2", EventKind::SyncRelease, "lock.release", "L", ""),
            ev(3, "T2", EventKind::ThreadEnd, "thread.end", "", ""),
            ev(4, "T1", EventKind::SyncAcquire, "lock.acquire", "L", ""),
            ev(5, "T1", EventKind::SyncBlock, "thread.join", "T2", ""),
            ev(6, "T1", EventKind::SyncRelease, "lock.release", "L", ""),
        ];

        let report = predict_deadlocks_offline(&events);
        assert_eq!(report.deadlocks.len(), 1);
        let dl = &report.deadlocks[0];
        assert!(dl.is_cross_primitive);
        let kinds: BTreeSet<PrimitiveKind> =
            dl.participants.iter().map(|p| p.waiting_kind).collect();
        assert!(kinds.contains(&PrimitiveKind::Lock));
        assert!(kinds.contains(&PrimitiveKind::ThreadJoin));
        assert_eq!(dl.witness_event_indices, vec![3]);
    }

    #[test]
    fn spd_detects_bounded_executor_pool_starvation() {
        let events = vec![
            ev(
                1,
                "T1",
                EventKind::SyncAcquire,
                "pool.acquire",
                "pool:io",
                "capacity=1",
            ),
            ev(
                2,
                "T1",
                EventKind::Step,
                "pool.submit",
                "future:subtask",
                "pool=pool:io",
            ),
            ev(
                3,
                "T1",
                EventKind::SyncBlock,
                "future.join",
                "future:subtask",
                "pool=pool:io",
            ),
        ];

        let report = predict_deadlocks_offline(&events);
        assert_eq!(report.deadlocks.len(), 1);
        let dl = &report.deadlocks[0];
        assert_eq!(dl.participants.len(), 1);
        assert_eq!(
            dl.participants[0].waiting_kind,
            PrimitiveKind::BoundedExecutorPool
        );
        assert_eq!(dl.participants[0].waiting_on, "pool:io");
        assert!(dl.participants[0]
            .held_primitives
            .contains(&"pool:io".to_string()));
        assert_eq!(dl.witness_event_indices, vec![0, 1]);
    }

    #[test]
    fn spd_online_matches_offline_incrementally() {
        let events = vec![
            ev(1, "T1", EventKind::SyncAcquire, "lock.acquire", "A", ""),
            ev(2, "T1", EventKind::SyncAcquire, "lock.acquire", "B", ""),
            ev(3, "T1", EventKind::SyncRelease, "lock.release", "B", ""),
            ev(4, "T1", EventKind::SyncRelease, "lock.release", "A", ""),
            ev(5, "T2", EventKind::SyncAcquire, "lock.acquire", "B", ""),
            ev(6, "T2", EventKind::SyncAcquire, "lock.acquire", "A", ""),
            ev(7, "T2", EventKind::SyncRelease, "lock.release", "A", ""),
            ev(8, "T2", EventKind::SyncRelease, "lock.release", "B", ""),
        ];

        let offline = predict_deadlocks_offline(&events);
        let mut online = SpdOnlineDetector::new();
        let mut emitted_at_steps = Vec::new();

        for e in &events {
            let found = online.process_event(e);
            if !found.is_empty() {
                emitted_at_steps.push((e.step, found));
            }
        }

        // Emitted immediately on step 6 (closing `T2: SyncAcquire(A)`)
        assert_eq!(emitted_at_steps.len(), 1);
        assert_eq!(emitted_at_steps[0].0, 6);
        assert_eq!(emitted_at_steps[0].1, offline.deadlocks);
        assert_eq!(online.report().deadlocks, offline.deadlocks);
    }

    #[test]
    fn spd_reentrant_lock_no_false_positive_and_preserves_real_deadlock() {
        let safe_reentrant = vec![
            ev(1, "T1", EventKind::SyncAcquire, "lock.acquire", "A", ""),
            ev(2, "T1", EventKind::SyncAcquire, "lock.acquire", "A", ""),
            ev(3, "T1", EventKind::SyncRelease, "lock.release", "A", ""),
            ev(4, "T1", EventKind::SyncRelease, "lock.release", "A", ""),
        ];
        assert!(predict_deadlocks_offline(&safe_reentrant)
            .deadlocks
            .is_empty());

        let real_deadlock = vec![
            ev(1, "T1", EventKind::SyncAcquire, "lock.acquire", "A", ""),
            ev(2, "T1", EventKind::SyncAcquire, "lock.acquire", "A", ""),
            ev(3, "T1", EventKind::SyncAcquire, "lock.acquire", "B", ""),
            ev(4, "T1", EventKind::SyncRelease, "lock.release", "B", ""),
            ev(5, "T1", EventKind::SyncRelease, "lock.release", "A", ""),
            ev(6, "T1", EventKind::SyncRelease, "lock.release", "A", ""),
            ev(7, "T2", EventKind::SyncAcquire, "lock.acquire", "B", ""),
            ev(8, "T2", EventKind::SyncAcquire, "lock.acquire", "A", ""),
            ev(9, "T2", EventKind::SyncRelease, "lock.release", "A", ""),
            ev(10, "T2", EventKind::SyncRelease, "lock.release", "B", ""),
        ];
        let report = predict_deadlocks_offline(&real_deadlock);
        assert_eq!(report.deadlocks.len(), 1);
    }

    #[test]
    fn spd_zero_fp_when_countdown_precedes_conflicting_acquire() {
        let events = vec![
            ev(
                1,
                "T2",
                EventKind::Step,
                "CountDownLatch.countDown",
                "latch:C",
                "",
            ),
            ev(2, "T2", EventKind::SyncAcquire, "lock.acquire", "L", ""),
            ev(3, "T2", EventKind::SyncRelease, "lock.release", "L", ""),
            ev(4, "T1", EventKind::SyncAcquire, "lock.acquire", "L", ""),
            ev(
                5,
                "T1",
                EventKind::SyncBlock,
                "CountDownLatch.await",
                "latch:C",
                "",
            ),
            ev(6, "T1", EventKind::SyncRelease, "lock.release", "L", ""),
        ];
        let report = predict_deadlocks_offline(&events);
        assert!(report.deadlocks.is_empty());
    }

    #[test]
    fn spd_detects_three_thread_cycle_and_multi_worker_pool_starvation() {
        let three_way = vec![
            ev(1, "T1", EventKind::SyncAcquire, "lock.acquire", "A", ""),
            ev(2, "T1", EventKind::SyncAcquire, "lock.acquire", "B", ""),
            ev(3, "T1", EventKind::SyncRelease, "lock.release", "B", ""),
            ev(4, "T1", EventKind::SyncRelease, "lock.release", "A", ""),
            ev(5, "T2", EventKind::SyncAcquire, "lock.acquire", "B", ""),
            ev(6, "T2", EventKind::SyncAcquire, "lock.acquire", "C", ""),
            ev(7, "T2", EventKind::SyncRelease, "lock.release", "C", ""),
            ev(8, "T2", EventKind::SyncRelease, "lock.release", "B", ""),
            ev(9, "T3", EventKind::SyncAcquire, "lock.acquire", "C", ""),
            ev(10, "T3", EventKind::SyncAcquire, "lock.acquire", "A", ""),
            ev(11, "T3", EventKind::SyncRelease, "lock.release", "A", ""),
            ev(12, "T3", EventKind::SyncRelease, "lock.release", "C", ""),
        ];
        let report_3 = predict_deadlocks_offline(&three_way);
        assert_eq!(report_3.deadlocks.len(), 1);
        assert_eq!(report_3.deadlocks[0].participants.len(), 3);

        let multi_pool = vec![
            ev(
                1,
                "T1",
                EventKind::SyncAcquire,
                "pool.acquire",
                "pool:cpu",
                "capacity=2",
            ),
            ev(
                2,
                "T2",
                EventKind::SyncAcquire,
                "pool.acquire",
                "pool:cpu",
                "capacity=2",
            ),
            ev(
                3,
                "T1",
                EventKind::Step,
                "pool.submit",
                "future:f1",
                "pool=pool:cpu",
            ),
            ev(
                4,
                "T2",
                EventKind::Step,
                "pool.submit",
                "future:f2",
                "pool=pool:cpu",
            ),
            ev(
                5,
                "T1",
                EventKind::SyncBlock,
                "future.join",
                "future:f1",
                "",
            ),
            ev(
                6,
                "T2",
                EventKind::SyncBlock,
                "future.join",
                "future:f2",
                "",
            ),
        ];
        let pool_report = predict_deadlocks_offline(&multi_pool);
        assert_eq!(pool_report.deadlocks.len(), 1);
        assert_eq!(pool_report.deadlocks[0].participants.len(), 2);
        assert_eq!(
            pool_report.deadlocks[0].participants[0].waiting_kind,
            PrimitiveKind::BoundedExecutorPool
        );
    }
}
