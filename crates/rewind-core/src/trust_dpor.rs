//! `TruSt` $O(1)$-memory optimal stateless model checking (POPL '22) and
//! `ObstructionFreedomChecker` livelock detection.
//!
//! This module implements:
//! 1. [`TrustExplorer`]: A faithful Rust state machine over abstract SC
//!    [`ExecutionGraph`]s implementing the `TruSt` maximal-revisit algorithm
//!    so each Sequential Consistency (SC) Mazurkiewicz trace equivalence class
//!    is explored at most once using $O(1)$ cross-run memory (bounded solely by
//!    the current DFS call stack).
//! 2. [`ObstructionFreedomChecker`]: A Lincheck-style detector for solo
//!    obstruction-freedom violations (infinite solo spinning without progress)
//!    and multi-thread livelock cycles across back-edges.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Unique node identifier within an [`ExecutionGraph`].
pub type NodeId = usize;

/// Logical thread identifier within a concurrent program.
pub type ThreadId = usize;

/// Abstract memory / synchronization operation recorded on an [`EventNode`].
#[derive(Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AccessKind {
    /// Read from shared location `loc`.
    Read { loc: String },
    /// Write `value` to shared location `loc`.
    Write { loc: String, value: u64 },
    /// Acquire mutex `lock`.
    LockAcquire { lock: String },
    /// Release mutex `lock`.
    LockRelease { lock: String },
    /// Spawn child thread `child`.
    ThreadSpawn { child: ThreadId },
    /// Join target thread `target`.
    ThreadJoin { target: ThreadId },
    /// Sequential consistency memory fence.
    Fence,
    /// No-op event.
    Nop,
}

impl AccessKind {
    fn lock_release_name(&self) -> Option<&str> {
        match self {
            AccessKind::LockRelease { lock } => Some(lock.as_str()),
            _ => None,
        }
    }

    fn hash_into(&self, hasher: &mut Sha256) {
        match self {
            AccessKind::Read { loc } => {
                hasher.update([0u8]);
                hash_str(hasher, loc);
            }
            AccessKind::Write { loc, value } => {
                hasher.update([1u8]);
                hash_str(hasher, loc);
                hasher.update(value.to_le_bytes());
            }
            AccessKind::LockAcquire { lock } => {
                hasher.update([2u8]);
                hash_str(hasher, lock);
            }
            AccessKind::LockRelease { lock } => {
                hasher.update([3u8]);
                hash_str(hasher, lock);
            }
            AccessKind::ThreadSpawn { child } => {
                hasher.update([4u8]);
                hasher.update((*child as u64).to_le_bytes());
            }
            AccessKind::ThreadJoin { target } => {
                hasher.update([5u8]);
                hasher.update((*target as u64).to_le_bytes());
            }
            AccessKind::Fence => {
                hasher.update([6u8]);
            }
            AccessKind::Nop => {
                hasher.update([7u8]);
            }
        }
    }
}

fn hash_str(hasher: &mut Sha256, s: &str) {
    hasher.update((s.len() as u64).to_le_bytes());
    hasher.update(s.as_bytes());
}

/// A single event in an [`ExecutionGraph`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventNode {
    /// Dense node index in `ExecutionGraph::nodes`.
    pub id: NodeId,
    /// Thread that executed this event.
    pub tid: ThreadId,
    /// Program-order index within `tid`.
    pub po_index: usize,
    /// Operation kind and payload.
    pub kind: AccessKind,
    /// Read-from source write (`None` denotes reading the initial zero value).
    pub rf: Option<NodeId>,
    /// Immediate predecessor in coherence order (`co`) for writes.
    pub co_pred: Option<NodeId>,
    /// Monotonically increasing insertion timestamp within the current graph.
    pub stamp: usize,
    /// Whether this node was inserted at its maximal choice under `TruSt`.
    pub was_maximal: bool,
}

/// Abstract Mazurkiewicz execution graph over `po`, `spawn`, `join`, `rf`, `co`, and `lock_orders`.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutionGraph {
    /// All event nodes indexed by [`NodeId`].
    pub nodes: Vec<EventNode>,
    /// Per-thread program-order event lists.
    pub thread_events: BTreeMap<ThreadId, Vec<NodeId>>,
    /// Per-location total coherence order over writes.
    pub co_orders: BTreeMap<String, Vec<NodeId>>,
    /// Per-lock total order over `LockAcquire` events.
    pub lock_orders: BTreeMap<String, Vec<NodeId>>,
    #[serde(default)]
    next_stamp: usize,
}

impl ExecutionGraph {
    /// Creates an empty [`ExecutionGraph`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns a reference to the node with identifier `id`, if present.
    pub fn node(&self, id: NodeId) -> Option<&EventNode> {
        self.nodes.get(id)
    }

    /// Returns the value observed by `read_id` (`0` if reading the initial state).
    pub fn read_value(&self, read_id: NodeId) -> u64 {
        let Some(read_node) = self.node(read_id) else {
            return 0;
        };
        match read_node.rf {
            None => 0,
            Some(write_id) => match self.node(write_id).map(|n| &n.kind) {
                Some(AccessKind::Write { value, .. }) => *value,
                _ => 0,
            },
        }
    }

    /// Returns `true` if `a <=_{porf} b` (reflexive-transitive reachability along
    /// `po ∪ rf ∪ spawn ∪ join` edges).
    pub fn is_porf_before(&self, a: NodeId, b: NodeId) -> bool {
        if a >= self.nodes.len() || b >= self.nodes.len() {
            return false;
        }
        if a == b {
            return true;
        }
        let adj = self.build_porf_forward_adj();
        let mut visited = vec![false; self.nodes.len()];
        let mut queue = VecDeque::new();
        visited[a] = true;
        queue.push_back(a);
        while let Some(cur) = queue.pop_front() {
            for &next in &adj[cur] {
                if next == b {
                    return true;
                }
                if !visited[next] {
                    visited[next] = true;
                    queue.push_back(next);
                }
            }
        }
        false
    }

    /// Returns all nodes `e` with `e <=_{porf} target` (including `target` itself).
    pub fn porf_prefix(&self, target: NodeId) -> BTreeSet<NodeId> {
        let mut prefix = BTreeSet::new();
        if target >= self.nodes.len() {
            return prefix;
        }
        let rev_adj = self.build_porf_reverse_adj();
        let mut queue = VecDeque::new();
        prefix.insert(target);
        queue.push_back(target);
        while let Some(cur) = queue.pop_front() {
            for &prev in &rev_adj[cur] {
                if prefix.insert(prev) {
                    queue.push_back(prev);
                }
            }
        }
        prefix
    }

    /// Checks Sequential Consistency:
    /// - `(po ∪ spawn ∪ join ∪ rf ∪ co ∪ fr ∪ lock_order)` is acyclic, and
    /// - lock mutual exclusion is respected: for `CS1 < CS2` on lock `L`,
    ///   `CS1`'s release must exist and precede `CS2`'s acquire (no `CS2` may
    ///   follow an open/unreleased `CS1`).
    pub fn is_sc_consistent(&self) -> bool {
        self.is_sc_consistent_internal(false)
    }

    /// Partial-graph SC check used during DFS before an earlier critical section's
    /// thread has finished executing its matching `LockRelease`.
    fn is_sc_consistent_partial(&self) -> bool {
        self.is_sc_consistent_internal(true)
    }

    fn is_sc_consistent_internal(&self, allow_in_flight_open_cs: bool) -> bool {
        let n = self.nodes.len();
        if n == 0 {
            return true;
        }

        let mut adj: Vec<Vec<NodeId>> = vec![Vec::new(); n];
        let mut in_degree: Vec<usize> = vec![0; n];

        let add_edge = |u: NodeId, v: NodeId, adj: &mut Vec<Vec<NodeId>>, deg: &mut Vec<usize>| {
            adj[u].push(v);
            deg[v] += 1;
        };

        // 1. po edges
        for evs in self.thread_events.values() {
            for pair in evs.windows(2) {
                add_edge(pair[0], pair[1], &mut adj, &mut in_degree);
            }
        }

        // 2. spawn, join, rf, and fr edges
        let spawn_map = self.spawn_node_map();
        for node in &self.nodes {
            match &node.kind {
                AccessKind::ThreadSpawn { child } => {
                    if let Some(child_evs) = self.thread_events.get(child) {
                        if let Some(&first) = child_evs.first() {
                            add_edge(node.id, first, &mut adj, &mut in_degree);
                        }
                    }
                }
                AccessKind::ThreadJoin { target } => {
                    if let Some(target_evs) = self.thread_events.get(target) {
                        if let Some(&last) = target_evs.last() {
                            add_edge(last, node.id, &mut adj, &mut in_degree);
                        } else if let Some(&spawn_id) = spawn_map.get(target) {
                            add_edge(spawn_id, node.id, &mut adj, &mut in_degree);
                        }
                    } else if let Some(&spawn_id) = spawn_map.get(target) {
                        add_edge(spawn_id, node.id, &mut adj, &mut in_degree);
                    }
                }
                AccessKind::Read { loc } => {
                    let writes = self.co_orders.get(loc);
                    match node.rf {
                        None => {
                            if let Some(ws) = writes {
                                for &w in ws {
                                    add_edge(node.id, w, &mut adj, &mut in_degree);
                                }
                            }
                        }
                        Some(w_src) => {
                            if w_src >= n {
                                return false;
                            }
                            match &self.nodes[w_src].kind {
                                AccessKind::Write { loc: w_loc, .. } if w_loc == loc => {}
                                _ => return false,
                            }
                            add_edge(w_src, node.id, &mut adj, &mut in_degree);
                            let Some(ws) = writes else {
                                return false;
                            };
                            let Some(pos) = ws.iter().position(|&w| w == w_src) else {
                                return false;
                            };
                            for &w_next in &ws[pos + 1..] {
                                add_edge(node.id, w_next, &mut adj, &mut in_degree);
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        // 3. co edges
        for writes in self.co_orders.values() {
            for pair in writes.windows(2) {
                add_edge(pair[0], pair[1], &mut adj, &mut in_degree);
            }
        }

        // 4. lock_orders edges & mutual exclusion
        for (lock, acqs) in &self.lock_orders {
            let mut open_count = 0usize;
            for (idx, &acq_id) in acqs.iter().enumerate() {
                let rel_opt = self.matching_lock_release(acq_id, lock);
                if rel_opt.is_none() {
                    open_count += 1;
                    if open_count > 1 {
                        return false;
                    }
                }
                if idx + 1 < acqs.len() {
                    let next_acq = acqs[idx + 1];
                    add_edge(acq_id, next_acq, &mut adj, &mut in_degree);
                    match rel_opt {
                        Some(rel_id) => {
                            add_edge(rel_id, next_acq, &mut adj, &mut in_degree);
                        }
                        None => {
                            if !allow_in_flight_open_cs {
                                return false;
                            }
                        }
                    }
                }
            }
        }

        // 5. Kahn's topological sort for O(|V| + |E|) cycle detection
        let mut queue = VecDeque::new();
        for (id, &deg) in in_degree.iter().enumerate() {
            if deg == 0 {
                queue.push_back(id);
            }
        }
        let mut visited = 0usize;
        while let Some(u) = queue.pop_front() {
            visited += 1;
            for &v in &adj[u] {
                in_degree[v] -= 1;
                if in_degree[v] == 0 {
                    queue.push_back(v);
                }
            }
        }
        visited == n
    }

    /// Computes a deterministic SHA-256 hex digest of the Mazurkiewicz equivalence
    /// class `(thread_events kinds, rf pairs, co_orders, lock_orders)` mapped to
    /// `(tid, po_index)` — strictly independent of `NodeId` and insertion `stamp`.
    pub fn canonical_signature(&self) -> String {
        let mut hasher = Sha256::new();

        // 1. thread_events kinds
        hasher.update((self.thread_events.len() as u64).to_le_bytes());
        for (&tid, evs) in &self.thread_events {
            hasher.update((tid as u64).to_le_bytes());
            hasher.update((evs.len() as u64).to_le_bytes());
            for &nid in evs {
                let node = &self.nodes[nid];
                hasher.update((node.po_index as u64).to_le_bytes());
                node.kind.hash_into(&mut hasher);
            }
        }

        // 2. rf pairs in canonical (tid, po_index) order
        for (&tid, evs) in &self.thread_events {
            for &nid in evs {
                let node = &self.nodes[nid];
                if matches!(node.kind, AccessKind::Read { .. }) {
                    hasher.update((tid as u64).to_le_bytes());
                    hasher.update((node.po_index as u64).to_le_bytes());
                    match node.rf {
                        None => hasher.update([0u8]),
                        Some(w_id) => {
                            let w = &self.nodes[w_id];
                            hasher.update([1u8]);
                            hasher.update((w.tid as u64).to_le_bytes());
                            hasher.update((w.po_index as u64).to_le_bytes());
                        }
                    }
                }
            }
        }

        // 3. co_orders mapped to (tid, po_index)
        hasher.update((self.co_orders.len() as u64).to_le_bytes());
        for (loc, writes) in &self.co_orders {
            hash_str(&mut hasher, loc);
            hasher.update((writes.len() as u64).to_le_bytes());
            for &w_id in writes {
                let w = &self.nodes[w_id];
                hasher.update((w.tid as u64).to_le_bytes());
                hasher.update((w.po_index as u64).to_le_bytes());
            }
        }

        // 4. lock_orders mapped to (tid, po_index)
        hasher.update((self.lock_orders.len() as u64).to_le_bytes());
        for (lock, acqs) in &self.lock_orders {
            hash_str(&mut hasher, lock);
            hasher.update((acqs.len() as u64).to_le_bytes());
            for &acq_id in acqs {
                let acq = &self.nodes[acq_id];
                hasher.update((acq.tid as u64).to_le_bytes());
                hasher.update((acq.po_index as u64).to_le_bytes());
            }
        }

        hex::encode(hasher.finalize())
    }

    /// Returns a cleanly re-indexed graph retaining only nodes in `keep`
    /// while preserving relative stamps, `po`, `co_orders`, `lock_orders`, and `rf`.
    pub fn restrict(&self, keep: &BTreeSet<NodeId>) -> ExecutionGraph {
        let mut old_to_new: Vec<Option<NodeId>> = vec![None; self.nodes.len()];
        let mut new_nodes = Vec::with_capacity(keep.len());

        for &old_id in keep {
            if let Some(old_node) = self.nodes.get(old_id) {
                let new_id = new_nodes.len();
                old_to_new[old_id] = Some(new_id);
                let mut cloned = old_node.clone();
                cloned.id = new_id;
                cloned.co_pred = None;
                new_nodes.push(cloned);
            }
        }

        // Remap rf
        for node in &mut new_nodes {
            node.rf = node
                .rf
                .and_then(|old_w| old_to_new.get(old_w).copied().flatten());
        }

        // Remap thread_events and recompute po_index
        let mut new_thread_events = BTreeMap::new();
        for (&tid, evs) in &self.thread_events {
            let filtered: Vec<NodeId> = evs
                .iter()
                .filter_map(|&old_id| old_to_new.get(old_id).copied().flatten())
                .collect();
            if !filtered.is_empty() {
                for (po_idx, &nid) in filtered.iter().enumerate() {
                    new_nodes[nid].po_index = po_idx;
                }
                new_thread_events.insert(tid, filtered);
            }
        }

        // Remap co_orders and recompute co_pred
        let mut new_co_orders = BTreeMap::new();
        for (loc, writes) in &self.co_orders {
            let filtered: Vec<NodeId> = writes
                .iter()
                .filter_map(|&old_id| old_to_new.get(old_id).copied().flatten())
                .collect();
            if !filtered.is_empty() {
                for (idx, &w_id) in filtered.iter().enumerate() {
                    new_nodes[w_id].co_pred = if idx == 0 {
                        None
                    } else {
                        Some(filtered[idx - 1])
                    };
                }
                new_co_orders.insert(loc.clone(), filtered);
            }
        }

        // Remap lock_orders
        let mut new_lock_orders = BTreeMap::new();
        for (lock, acqs) in &self.lock_orders {
            let filtered: Vec<NodeId> = acqs
                .iter()
                .filter_map(|&old_id| old_to_new.get(old_id).copied().flatten())
                .collect();
            if !filtered.is_empty() {
                new_lock_orders.insert(lock.clone(), filtered);
            }
        }

        ExecutionGraph {
            nodes: new_nodes,
            thread_events: new_thread_events,
            co_orders: new_co_orders,
            lock_orders: new_lock_orders,
            next_stamp: self.next_stamp,
        }
    }

    fn alloc_stamp(&mut self) -> usize {
        let s = self.next_stamp;
        self.next_stamp += 1;
        s
    }

    fn append_simple_node(
        &mut self,
        tid: ThreadId,
        kind: AccessKind,
        rf: Option<NodeId>,
        was_maximal: bool,
    ) -> NodeId {
        let id = self.nodes.len();
        let po_index = self.thread_events.get(&tid).map_or(0, Vec::len);
        let stamp = self.alloc_stamp();
        self.nodes.push(EventNode {
            id,
            tid,
            po_index,
            kind,
            rf,
            co_pred: None,
            stamp,
            was_maximal,
        });
        self.thread_events.entry(tid).or_default().push(id);
        id
    }

    fn append_write_at(
        &mut self,
        tid: ThreadId,
        loc: String,
        value: u64,
        pos: usize,
        was_maximal: bool,
    ) -> NodeId {
        let id = self.append_simple_node(tid, AccessKind::Write { loc: loc.clone(), value }, None, was_maximal);
        let list = self.co_orders.entry(loc).or_default();
        let bounded_pos = pos.min(list.len());
        list.insert(bounded_pos, id);
        for i in bounded_pos..list.len() {
            let cur = list[i];
            self.nodes[cur].co_pred = if i == 0 { None } else { Some(list[i - 1]) };
        }
        id
    }

    fn append_lock_acquire_at(
        &mut self,
        tid: ThreadId,
        lock: String,
        pos: usize,
        was_maximal: bool,
    ) -> NodeId {
        let id = self.append_simple_node(
            tid,
            AccessKind::LockAcquire { lock: lock.clone() },
            None,
            was_maximal,
        );
        let list = self.lock_orders.entry(lock).or_default();
        let bounded_pos = pos.min(list.len());
        list.insert(bounded_pos, id);
        id
    }

    fn matching_lock_release(&self, acq_id: NodeId, lock: &str) -> Option<NodeId> {
        let acq_node = self.node(acq_id)?;
        let evs = self.thread_events.get(&acq_node.tid)?;
        for &nid in evs.iter().skip(acq_node.po_index + 1) {
            if let Some(n) = self.node(nid) {
                if n.kind.lock_release_name() == Some(lock) {
                    return Some(nid);
                }
            }
        }
        None
    }

    fn is_lock_held(&self, lock: &str) -> bool {
        let Some(acqs) = self.lock_orders.get(lock) else {
            return false;
        };
        acqs.iter()
            .any(|&acq_id| self.matching_lock_release(acq_id, lock).is_none())
    }

    fn is_spawned(&self, child_tid: ThreadId) -> bool {
        self.nodes
            .iter()
            .any(|n| matches!(n.kind, AccessKind::ThreadSpawn { child } if child == child_tid))
    }

    fn spawn_node_map(&self) -> BTreeMap<ThreadId, NodeId> {
        let mut map = BTreeMap::new();
        for node in &self.nodes {
            if let AccessKind::ThreadSpawn { child } = &node.kind {
                map.insert(*child, node.id);
            }
        }
        map
    }

    fn build_porf_forward_adj(&self) -> Vec<Vec<NodeId>> {
        let n = self.nodes.len();
        let mut adj = vec![Vec::new(); n];
        for evs in self.thread_events.values() {
            for pair in evs.windows(2) {
                adj[pair[0]].push(pair[1]);
            }
        }
        let spawn_map = self.spawn_node_map();
        for node in &self.nodes {
            if let Some(w) = node.rf {
                if w < n {
                    adj[w].push(node.id);
                }
            }
            match &node.kind {
                AccessKind::ThreadSpawn { child } => {
                    if let Some(&first) = self.thread_events.get(child).and_then(|v| v.first()) {
                        adj[node.id].push(first);
                    }
                }
                AccessKind::ThreadJoin { target } => {
                    if let Some(&last) = self.thread_events.get(target).and_then(|v| v.last()) {
                        adj[last].push(node.id);
                    } else if let Some(&spawn_id) = spawn_map.get(target) {
                        adj[spawn_id].push(node.id);
                    }
                }
                _ => {}
            }
        }
        adj
    }

    fn build_porf_reverse_adj(&self) -> Vec<Vec<NodeId>> {
        let forward = self.build_porf_forward_adj();
        let mut rev = vec![Vec::new(); self.nodes.len()];
        for (u, nbrs) in forward.iter().enumerate() {
            for &v in nbrs {
                rev[v].push(u);
            }
        }
        rev
    }
}

/// Description of a planned `TruSt` backward revisit from a write to an earlier read.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RevisitPlan {
    /// Newly added write event triggering the revisit.
    pub write_node: NodeId,
    /// Earlier read event being revisited.
    pub read_node: NodeId,
    /// Nodes removed from the graph when restricting to the revisit prefix.
    pub deleted_nodes: Vec<NodeId>,
    /// Whether the revisit satisfied the `TruSt` maximality condition.
    pub is_maximal: bool,
}

/// Abstract concurrent program interface driven by [`TrustExplorer`].
pub trait ConcurrentProgram {
    /// Total number of thread identifiers (`0..num_threads()`).
    fn num_threads(&self) -> usize;

    /// Next operation to be executed by `tid` given the current `graph`,
    /// or `None` if `tid` has finished all of its operations.
    fn next_event(&self, graph: &ExecutionGraph, tid: ThreadId) -> Option<AccessKind>;

    /// Whether `tid` is currently runnable (not finished, already spawned if a
    /// child thread, not blocked on an unreleased lock or unfinished join target).
    fn is_thread_enabled(&self, graph: &ExecutionGraph, tid: ThreadId) -> bool;
}

/// High-level operation in a [`StaticProgram`] thread body.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProgramOp {
    /// Read from shared location `loc`.
    Read(String),
    /// Write constant `value` to `loc`.
    Write(String, u64),
    /// Acquire mutex `lock`.
    LockAcquire(String),
    /// Release mutex `lock`.
    LockRelease(String),
    /// Spawn child thread `child`.
    Spawn(ThreadId),
    /// Join thread `target`.
    Join(ThreadId),
    /// Memory fence.
    Fence,
    /// No-op.
    Nop,
    /// Conditional branch determined by the value observed by the previous `Read`.
    BranchOnLastRead {
        expected: u64,
        then_ops: Vec<ProgramOp>,
        else_ops: Vec<ProgramOp>,
    },
    /// Write `last_read_value.wrapping_add(delta)` to `loc`.
    WriteFromLastRead { loc: String, delta: u64 },
}

/// Ergonomic concrete implementation of [`ConcurrentProgram`] supporting
/// data-dependent branching, dynamic spawns/joins, and mutexes.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StaticProgram {
    threads: Vec<Vec<ProgramOp>>,
    spawned_threads: BTreeSet<ThreadId>,
}

impl StaticProgram {
    /// Creates an empty [`StaticProgram`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a [`StaticProgram`] from thread operation lists (`0..threads.len()`).
    pub fn with_threads(threads: Vec<Vec<ProgramOp>>) -> Self {
        let mut prog = Self {
            threads,
            spawned_threads: BTreeSet::new(),
        };
        prog.recompute_spawned_threads();
        prog
    }

    /// Appends a new thread and returns its assigned [`ThreadId`].
    pub fn add_thread(&mut self, ops: Vec<ProgramOp>) -> ThreadId {
        let tid = self.threads.len();
        self.threads.push(ops);
        self.recompute_spawned_threads();
        tid
    }

    fn recompute_spawned_threads(&mut self) {
        self.spawned_threads.clear();
        for ops in &self.threads {
            collect_spawned(ops, &mut self.spawned_threads);
        }
    }

    fn is_thread_active(&self, graph: &ExecutionGraph, tid: ThreadId) -> bool {
        !self.spawned_threads.contains(&tid) || graph.is_spawned(tid)
    }

    fn step_ops<'a>(
        ops: &'a [ProgramOp],
        graph: &ExecutionGraph,
        executed: &[NodeId],
        cursor: &mut usize,
        last_read: &mut u64,
    ) -> Option<AccessKind> {
        for op in ops {
            match op {
                ProgramOp::BranchOnLastRead {
                    expected,
                    then_ops,
                    else_ops,
                } => {
                    let chosen = if *last_read == *expected {
                        then_ops
                    } else {
                        else_ops
                    };
                    if let Some(next) =
                        Self::step_ops(chosen, graph, executed, cursor, last_read)
                    {
                        return Some(next);
                    }
                }
                _ => {
                    if *cursor < executed.len() {
                        let nid = executed[*cursor];
                        if let Some(node) = graph.node(nid) {
                            if matches!(node.kind, AccessKind::Read { .. }) {
                                *last_read = graph.read_value(nid);
                            }
                        }
                        *cursor += 1;
                    } else {
                        return Some(match op {
                            ProgramOp::Read(loc) => AccessKind::Read { loc: loc.clone() },
                            ProgramOp::Write(loc, val) => AccessKind::Write {
                                loc: loc.clone(),
                                value: *val,
                            },
                            ProgramOp::LockAcquire(lock) => {
                                AccessKind::LockAcquire { lock: lock.clone() }
                            }
                            ProgramOp::LockRelease(lock) => {
                                AccessKind::LockRelease { lock: lock.clone() }
                            }
                            ProgramOp::Spawn(child) => AccessKind::ThreadSpawn { child: *child },
                            ProgramOp::Join(target) => AccessKind::ThreadJoin { target: *target },
                            ProgramOp::Fence => AccessKind::Fence,
                            ProgramOp::Nop => AccessKind::Nop,
                            ProgramOp::WriteFromLastRead { loc, delta } => AccessKind::Write {
                                loc: loc.clone(),
                                value: last_read.wrapping_add(*delta),
                            },
                            ProgramOp::BranchOnLastRead { .. } => unreachable!(),
                        });
                    }
                }
            }
        }
        None
    }
}

fn collect_spawned(ops: &[ProgramOp], out: &mut BTreeSet<ThreadId>) {
    for op in ops {
        match op {
            ProgramOp::Spawn(child) => {
                out.insert(*child);
            }
            ProgramOp::BranchOnLastRead {
                then_ops,
                else_ops,
                ..
            } => {
                collect_spawned(then_ops, out);
                collect_spawned(else_ops, out);
            }
            _ => {}
        }
    }
}

impl ConcurrentProgram for StaticProgram {
    fn num_threads(&self) -> usize {
        self.threads.len()
    }

    fn next_event(&self, graph: &ExecutionGraph, tid: ThreadId) -> Option<AccessKind> {
        let ops = self.threads.get(tid)?;
        let executed = graph
            .thread_events
            .get(&tid)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let mut cursor = 0usize;
        let mut last_read = 0u64;
        Self::step_ops(ops, graph, executed, &mut cursor, &mut last_read)
    }

    fn is_thread_enabled(&self, graph: &ExecutionGraph, tid: ThreadId) -> bool {
        if !self.is_thread_active(graph, tid) {
            return false;
        }
        let Some(next) = self.next_event(graph, tid) else {
            return false;
        };
        match next {
            AccessKind::LockAcquire { lock } => !graph.is_lock_held(&lock),
            AccessKind::ThreadJoin { target } => {
                self.is_thread_active(graph, target) && self.next_event(graph, target).is_none()
            }
            _ => true,
        }
    }
}

/// Configuration for [`TrustExplorer`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrustConfig {
    /// Maximum number of complete executions to explore before stopping.
    pub max_executions: usize,
    /// Whether to retain complete [`ExecutionGraph`]s in [`TrustReport::graphs`].
    pub record_graphs: bool,
}

impl Default for TrustConfig {
    fn default() -> Self {
        Self {
            max_executions: 100_000,
            record_graphs: false,
        }
    }
}

/// Exploration statistics collected by [`TrustExplorer`].
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrustStats {
    /// Number of complete SC-consistent executions reached.
    pub complete_executions: usize,
    /// Number of partial branches pruned due to SC inconsistency or deadlock.
    pub blocked_inconsistent: usize,
    /// Number of backward revisits evaluated.
    pub revisits_attempted: usize,
    /// Number of backward revisits that passed maximality.
    pub revisits_accepted: usize,
    /// Number of backward revisits rejected by the `TruSt` maximality check.
    pub revisits_rejected_non_maximal: usize,
    /// Maximum DFS recursion depth reached.
    pub max_dfs_depth: usize,
    /// Peak number of live [`ExecutionGraph`]s held simultaneously during DFS.
    pub peak_live_graphs: usize,
}

/// Result returned by [`TrustExplorer::explore`].
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrustReport {
    /// Summary counters and memory-bound telemetry.
    pub stats: TrustStats,
    /// Canonical Mazurkiewicz trace signatures of all complete executions.
    pub execution_signatures: Vec<String>,
    /// Recorded complete execution graphs (populated iff `record_graphs == true`).
    pub graphs: Vec<ExecutionGraph>,
}

/// `TruSt` $O(1)$-cross-run-memory optimal stateless model checker (POPL '22).
#[derive(Clone, Debug, Default)]
pub struct TrustExplorer {
    config: TrustConfig,
}

impl TrustExplorer {
    /// Creates a new [`TrustExplorer`] with the given configuration.
    pub fn new(config: TrustConfig) -> Self {
        Self { config }
    }

    /// Explores all SC Mazurkiewicz equivalence classes of `program` up to
    /// `config.max_executions`.
    pub fn explore<P: ConcurrentProgram>(&self, program: &P) -> TrustReport {
        let mut report = TrustReport::default();
        if self.config.max_executions == 0 {
            return report;
        }
        let root = ExecutionGraph::new();
        let mut live_graphs = 1usize;
        report.stats.peak_live_graphs = 1;
        self.dfs(program, &root, 0, &mut live_graphs, &mut report);
        report
    }

    fn push_and_recurse<P: ConcurrentProgram>(
        &self,
        program: &P,
        next_graph: ExecutionGraph,
        next_depth: usize,
        live_graphs: &mut usize,
        report: &mut TrustReport,
    ) {
        *live_graphs += 1;
        if *live_graphs > report.stats.peak_live_graphs {
            report.stats.peak_live_graphs = *live_graphs;
        }
        self.dfs(program, &next_graph, next_depth, live_graphs, report);
        drop(next_graph);
        *live_graphs -= 1;
    }

    fn dfs<P: ConcurrentProgram>(
        &self,
        program: &P,
        graph: &ExecutionGraph,
        depth: usize,
        live_graphs: &mut usize,
        report: &mut TrustReport,
    ) {
        if report.stats.complete_executions >= self.config.max_executions {
            return;
        }
        if depth > report.stats.max_dfs_depth {
            report.stats.max_dfs_depth = depth;
        }

        // Deterministic thread selection: smallest enabled tid.
        let mut chosen: Option<(ThreadId, AccessKind)> = None;
        for tid in 0..program.num_threads() {
            if program.is_thread_enabled(graph, tid) {
                if let Some(kind) = program.next_event(graph, tid) {
                    chosen = Some((tid, kind));
                    break;
                }
            }
        }

        let Some((tid, kind)) = chosen else {
            // Either all threads finished, or remaining active threads are deadlocked.
            let any_pending = (0..program.num_threads()).any(|tid| {
                let has_started_or_top = graph.thread_events.contains_key(&tid)
                    || is_top_level_or_spawned(program, graph, tid);
                has_started_or_top && program.next_event(graph, tid).is_some()
            });
            if any_pending || !graph.is_sc_consistent() {
                report.stats.blocked_inconsistent += 1;
            } else {
                report.stats.complete_executions += 1;
                report.execution_signatures.push(graph.canonical_signature());
                if self.config.record_graphs {
                    report.graphs.push(graph.clone());
                }
            }
            return;
        };

        match kind {
            AccessKind::Read { loc } => {
                let writes: Vec<NodeId> = graph
                    .co_orders
                    .get(&loc)
                    .cloned()
                    .unwrap_or_default();
                let maximal_src = writes.last().copied();

                let mut sources: Vec<Option<NodeId>> = Vec::with_capacity(writes.len() + 1);
                sources.push(None);
                for w in writes {
                    sources.push(Some(w));
                }

                for src in sources {
                    if report.stats.complete_executions >= self.config.max_executions {
                        return;
                    }
                    let mut g_next = graph.clone();
                    let was_maximal = src == maximal_src;
                    g_next.append_simple_node(
                        tid,
                        AccessKind::Read { loc: loc.clone() },
                        src,
                        was_maximal,
                    );
                    if g_next.is_sc_consistent_partial() {
                        self.push_and_recurse(program, g_next, depth + 1, live_graphs, report);
                    } else {
                        report.stats.blocked_inconsistent += 1;
                    }
                }
            }

            AccessKind::Write { loc, value } => {
                // Compute porf_prefix of the new write (captures po AND incoming spawn!).
                let w_porf_without_self = {
                    let mut probe = graph.clone();
                    let w_id = probe.append_write_at(tid, loc.clone(), value, 0, true);
                    let mut p = probe.porf_prefix(w_id);
                    p.remove(&w_id);
                    p
                };

                // 1. Forward placements in co_orders[loc]
                let k = graph.co_orders.get(&loc).map_or(0, Vec::len);
                for pos in 0..=k {
                    if report.stats.complete_executions >= self.config.max_executions {
                        return;
                    }
                    let mut g_next = graph.clone();
                    g_next.append_write_at(tid, loc.clone(), value, pos, pos == k);
                    if g_next.is_sc_consistent_partial() {
                        self.push_and_recurse(program, g_next, depth + 1, live_graphs, report);
                    } else {
                        report.stats.blocked_inconsistent += 1;
                    }
                }

                // 2. Backward revisits of earlier reads on `loc`
                let candidate_reads: Vec<NodeId> = graph
                    .nodes
                    .iter()
                    .filter_map(|n| match &n.kind {
                        AccessKind::Read { loc: r_loc }
                            if r_loc == &loc && !w_porf_without_self.contains(&n.id) =>
                        {
                            Some(n.id)
                        }
                        _ => None,
                    })
                    .collect();

                for r_id in candidate_reads {
                    if report.stats.complete_executions >= self.config.max_executions {
                        return;
                    }
                    report.stats.revisits_attempted += 1;
                    let r_stamp = graph.nodes[r_id].stamp;

                    let mut prefix_set: BTreeSet<NodeId> = w_porf_without_self.clone();
                    prefix_set.insert(r_id);
                    for node in &graph.nodes {
                        if node.stamp < r_stamp {
                            prefix_set.insert(node.id);
                        }
                    }

                    let deleted: BTreeSet<NodeId> = (0..graph.nodes.len())
                        .filter(|id| !prefix_set.contains(id))
                        .collect();

                    if !check_revisit_maximality(graph, r_id, &prefix_set, &deleted) {
                        report.stats.revisits_rejected_non_maximal += 1;
                        continue;
                    }
                    report.stats.revisits_accepted += 1;

                    let k_prefix = graph
                        .co_orders
                        .get(&loc)
                        .map_or(0, |ws| ws.iter().filter(|w| prefix_set.contains(w)).count());

                    for pos in 0..=k_prefix {
                        if report.stats.complete_executions >= self.config.max_executions {
                            return;
                        }
                        let mut g_rev = graph.restrict(&prefix_set);
                        // Map r_id to its dense index in g_rev
                        let r_new_id = prefix_set
                            .iter()
                            .position(|&id| id == r_id)
                            .expect("r_id must be in prefix_set");
                        let w_new_id = g_rev.append_write_at(
                            tid,
                            loc.clone(),
                            value,
                            pos,
                            pos == k_prefix,
                        );
                        g_rev.nodes[r_new_id].rf = Some(w_new_id);
                        g_rev.nodes[r_new_id].was_maximal = false;

                        if g_rev.is_sc_consistent_partial() {
                            self.push_and_recurse(
                                program,
                                g_rev,
                                depth + 1,
                                live_graphs,
                                report,
                            );
                        } else {
                            report.stats.blocked_inconsistent += 1;
                        }
                    }
                }
            }

            AccessKind::LockAcquire { lock } => {
                let k = graph.lock_orders.get(&lock).map_or(0, Vec::len);
                for pos in 0..=k {
                    if report.stats.complete_executions >= self.config.max_executions {
                        return;
                    }
                    let mut g_next = graph.clone();
                    g_next.append_lock_acquire_at(tid, lock.clone(), pos, pos == k);
                    if g_next.is_sc_consistent_partial() {
                        self.push_and_recurse(program, g_next, depth + 1, live_graphs, report);
                    } else {
                        report.stats.blocked_inconsistent += 1;
                    }
                }
            }

            AccessKind::LockRelease { .. }
            | AccessKind::ThreadSpawn { .. }
            | AccessKind::ThreadJoin { .. }
            | AccessKind::Fence
            | AccessKind::Nop => {
                let mut g_next = graph.clone();
                g_next.append_simple_node(tid, kind, None, true);
                if g_next.is_sc_consistent_partial() {
                    self.push_and_recurse(program, g_next, depth + 1, live_graphs, report);
                } else {
                    report.stats.blocked_inconsistent += 1;
                }
            }
        }
    }
}

fn is_top_level_or_spawned<P: ConcurrentProgram>(
    program: &P,
    graph: &ExecutionGraph,
    tid: ThreadId,
) -> bool {
    // If a thread hasn't run any events yet and isn't spawned, check if it's
    // enabled or blocked on a lock/join (meaning it's a top-level/spawned thread
    // rather than an unspawned child).
    if graph.is_spawned(tid) {
        return true;
    }
    if program.is_thread_enabled(graph, tid) {
        return true;
    }
    match program.next_event(graph, tid) {
        Some(AccessKind::LockAcquire { lock }) => graph.is_lock_held(&lock),
        Some(AccessKind::ThreadJoin { target }) => {
            graph.is_spawned(target) || program.next_event(graph, target).is_some()
        }
        _ => false,
    }
}

/// Exact `TruSt` maximality predicate for backward revisiting `r_id`.
fn check_revisit_maximality(
    graph: &ExecutionGraph,
    r_id: NodeId,
    prefix_set: &BTreeSet<NodeId>,
    deleted: &BTreeSet<NodeId>,
) -> bool {
    let r_node = &graph.nodes[r_id];
    // 1. The revisited read itself must be maximal prior to the revisit.
    if !r_node.was_maximal {
        return false;
    }

    // 2. Every deleted node must have been maximal.
    for &d in deleted {
        if !graph.nodes[d].was_maximal {
            return false;
        }
    }

    // 3. The read's old rf must not be deleted (prevents revisiting twice across branches).
    if let Some(old_w) = r_node.rf {
        if deleted.contains(&old_w) {
            return false;
        }
    }

    // 4. No other kept node may read from a deleted write.
    for &p in prefix_set {
        if p != r_id {
            if let Some(p_rf) = graph.nodes[p].rf {
                if deleted.contains(&p_rf) {
                    return false;
                }
            }
        }
    }

    // 5. No kept node with stamp > r.stamp may precede an earlier-stamped deleted node
    //    in co_orders or lock_orders (otherwise deleting that node erases the non-maximal
    //    placement and duplicates the maximal branch).
    let r_stamp = r_node.stamp;
    for order in graph
        .co_orders
        .values()
        .chain(graph.lock_orders.values())
    {
        let mut min_deleted_stamp_to_right: Option<usize> = None;
        for &nid in order.iter().rev() {
            if deleted.contains(&nid) {
                let d_stamp = graph.nodes[nid].stamp;
                min_deleted_stamp_to_right = Some(
                    min_deleted_stamp_to_right.map_or(d_stamp, |m| m.min(d_stamp)),
                );
            } else if prefix_set.contains(&nid) {
                let p_stamp = graph.nodes[nid].stamp;
                if p_stamp > r_stamp {
                    if let Some(d_min) = min_deleted_stamp_to_right {
                        if d_min < p_stamp {
                            return false;
                        }
                    }
                }
            }
        }
    }

    true
}

/// Witness emitted when [`ObstructionFreedomChecker`] detects a solo
/// obstruction-freedom violation or a multi-thread livelock cycle.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LivelockWitness {
    /// Sorted list of thread identifiers involved in the unproductive spin/cycle.
    pub involved_threads: Vec<String>,
    /// Program counter at which the repeated spin/cycle was detected.
    pub repeated_pc: String,
    /// SHA-256 hex digest of `(tid, pc, local_state_bytes)`.
    pub state_hash: String,
    /// Number of unproductive back-edge steps spanning the detected cycle.
    pub cycle_length: usize,
    /// `true` if a single thread failed solo obstruction-freedom; `false` for a
    /// multi-thread livelock cycle.
    pub solo_obstruction_violation: bool,
}

#[derive(Clone, Debug, Default)]
struct ThreadSoloEpoch {
    seen_states: HashMap<(String, String), usize>,
    step_count: usize,
}

/// Lincheck-style detector for solo obstruction-freedom violations and
/// multi-thread livelock cycles across loop back-edges.
#[derive(Clone, Debug)]
pub struct ObstructionFreedomChecker {
    max_unproductive_back_edges: usize,
    solo_epochs: HashMap<String, ThreadSoloEpoch>,
    global_thread_states: BTreeMap<String, (String, String)>,
    global_history: HashMap<(BTreeMap<String, (String, String)>, String), usize>,
    global_step: usize,
}

impl ObstructionFreedomChecker {
    /// Creates a new [`ObstructionFreedomChecker`] allowing at most
    /// `max_unproductive_back_edges` back-edges without progress when local
    /// state keeps changing.
    pub fn new(max_unproductive_back_edges: usize) -> Self {
        Self {
            max_unproductive_back_edges,
            solo_epochs: HashMap::new(),
            global_thread_states: BTreeMap::new(),
            global_history: HashMap::new(),
            global_step: 0,
        }
    }

    /// Marks real forward progress for `tid`, clearing `tid`'s solo spin history
    /// and resetting the global unproductive epoch.
    pub fn record_progress(&mut self, tid: &str) {
        self.solo_epochs.remove(tid);
        self.global_thread_states.clear();
        self.global_history.clear();
        self.global_step = 0;
    }

    /// Notifies the checker that `tid` mutated shared state, breaking solo-spin
    /// epochs for all other threads while keeping the global unproductive epoch alive.
    pub fn record_shared_write(&mut self, tid: &str) {
        self.solo_epochs.retain(|other_tid, _| other_tid == tid);
    }

    /// Records a loop back-edge hit by `tid` at program counter `pc` with local
    /// state snapshot `local_state_bytes`.
    pub fn on_back_edge(
        &mut self,
        tid: &str,
        pc: &str,
        local_state_bytes: &[u8],
    ) -> Option<LivelockWitness> {
        let state_hash = hash_back_edge_state(tid, pc, local_state_bytes);

        // 1. Solo obstruction-freedom check
        let solo = self.solo_epochs.entry(tid.to_string()).or_default();
        solo.step_count += 1;
        let key = (pc.to_string(), state_hash.clone());
        if let Some(&prev_step) = solo.seen_states.get(&key) {
            return Some(LivelockWitness {
                involved_threads: vec![tid.to_string()],
                repeated_pc: pc.to_string(),
                state_hash,
                cycle_length: solo.step_count - prev_step,
                solo_obstruction_violation: true,
            });
        }
        solo.seen_states.insert(key, solo.step_count);

        if self.max_unproductive_back_edges > 0
            && solo.step_count > self.max_unproductive_back_edges
        {
            return Some(LivelockWitness {
                involved_threads: vec![tid.to_string()],
                repeated_pc: pc.to_string(),
                state_hash,
                cycle_length: solo.step_count,
                solo_obstruction_violation: true,
            });
        }

        // 2. Multi-thread livelock cycle check
        self.global_step += 1;
        self.global_thread_states
            .insert(tid.to_string(), (pc.to_string(), state_hash.clone()));

        if self.global_thread_states.len() >= 2 {
            let global_key = (self.global_thread_states.clone(), tid.to_string());
            if let Some(&prev_global_step) = self.global_history.get(&global_key) {
                let involved_threads: Vec<String> =
                    self.global_thread_states.keys().cloned().collect();
                return Some(LivelockWitness {
                    involved_threads,
                    repeated_pc: pc.to_string(),
                    state_hash,
                    cycle_length: self.global_step - prev_global_step,
                    solo_obstruction_violation: false,
                });
            }
            self.global_history.insert(global_key, self.global_step);

            if self.max_unproductive_back_edges > 0
                && self.global_step > self.max_unproductive_back_edges
            {
                let involved_threads: Vec<String> =
                    self.global_thread_states.keys().cloned().collect();
                return Some(LivelockWitness {
                    involved_threads,
                    repeated_pc: pc.to_string(),
                    state_hash,
                    cycle_length: self.global_step,
                    solo_obstruction_violation: false,
                });
            }
        }

        None
    }
}

fn hash_back_edge_state(tid: &str, pc: &str, local_state_bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hash_str(&mut hasher, tid);
    hash_str(&mut hasher, pc);
    hasher.update((local_state_bytes.len() as u64).to_le_bytes());
    hasher.update(local_state_bytes);
    hex::encode(hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn assert_all_unique(sigs: &[String]) {
        let unique: HashSet<&String> = sigs.iter().collect();
        assert_eq!(
            unique.len(),
            sigs.len(),
            "expected all {} signatures to be unique, got {} unique",
            sigs.len(),
            unique.len()
        );
    }

    #[test]
    fn trust_independent_threads_explores_exactly_one_class() {
        let prog = StaticProgram::with_threads(vec![
            vec![
                ProgramOp::Write("x".into(), 1),
                ProgramOp::Write("x".into(), 2),
            ],
            vec![
                ProgramOp::Write("y".into(), 1),
                ProgramOp::Write("y".into(), 2),
            ],
        ]);
        let explorer = TrustExplorer::new(TrustConfig {
            max_executions: 1000,
            record_graphs: true,
        });
        let report = explorer.explore(&prog);
        assert_eq!(report.stats.complete_executions, 1);
        assert_all_unique(&report.execution_signatures);
    }

    #[test]
    fn trust_read_write_both_thread_orders_explores_exact_two_classes() {
        // Order 1: T0 writes, T1 reads
        let prog1 = StaticProgram::with_threads(vec![
            vec![ProgramOp::Write("x".into(), 1)],
            vec![ProgramOp::Read("x".into())],
        ]);
        let explorer = TrustExplorer::new(TrustConfig {
            max_executions: 1000,
            record_graphs: true,
        });
        let report1 = explorer.explore(&prog1);
        assert_eq!(report1.stats.complete_executions, 2);
        assert_all_unique(&report1.execution_signatures);

        // Order 2: T0 reads, T1 writes (exercises backward revisit)
        let prog2 = StaticProgram::with_threads(vec![
            vec![ProgramOp::Read("x".into())],
            vec![ProgramOp::Write("x".into(), 1)],
        ]);
        let report2 = explorer.explore(&prog2);
        assert_eq!(report2.stats.complete_executions, 2);
        assert_eq!(report2.stats.revisits_accepted, 1);
        assert_all_unique(&report2.execution_signatures);
    }

    #[test]
    fn trust_store_buffering_sc_explores_exact_three_classes() {
        // T0: W(x,1); R(y) || T1: W(y,1); R(x)
        let prog = StaticProgram::with_threads(vec![
            vec![ProgramOp::Write("x".into(), 1), ProgramOp::Read("y".into())],
            vec![ProgramOp::Write("y".into(), 1), ProgramOp::Read("x".into())],
        ]);
        let explorer = TrustExplorer::new(TrustConfig {
            max_executions: 1000,
            record_graphs: true,
        });
        let report = explorer.explore(&prog);
        assert_eq!(report.stats.complete_executions, 3);
        assert_all_unique(&report.execution_signatures);
        assert!(report.stats.blocked_inconsistent >= 1);

        let mut outcomes = BTreeSet::new();
        for g in &report.graphs {
            let t0_r = g.thread_events[&0][1];
            let t1_r = g.thread_events[&1][1];
            let ry = g.read_value(t0_r);
            let rx = g.read_value(t1_r);
            outcomes.insert((rx, ry));
        }
        let expected: BTreeSet<(u64, u64)> = [(0, 1), (1, 0), (1, 1)].into_iter().collect();
        assert_eq!(outcomes, expected);
    }

    #[test]
    fn trust_three_thread_wwr_all_orders_exact_six_classes_zero_duplicates() {
        let explorer = TrustExplorer::new(TrustConfig {
            max_executions: 1000,
            record_graphs: true,
        });

        // T0: R(x) || T1: W(x,1) || T2: W(x,2)
        let prog_rww = StaticProgram::with_threads(vec![
            vec![ProgramOp::Read("x".into())],
            vec![ProgramOp::Write("x".into(), 1)],
            vec![ProgramOp::Write("x".into(), 2)],
        ]);
        let r1 = explorer.explore(&prog_rww);
        assert_eq!(r1.stats.complete_executions, 6);
        assert_all_unique(&r1.execution_signatures);
        assert!(r1.stats.revisits_rejected_non_maximal >= 1);

        // T0: W(x,1) || T1: R(x) || T2: W(x,2)
        let prog_wrw = StaticProgram::with_threads(vec![
            vec![ProgramOp::Write("x".into(), 1)],
            vec![ProgramOp::Read("x".into())],
            vec![ProgramOp::Write("x".into(), 2)],
        ]);
        let r2 = explorer.explore(&prog_wrw);
        assert_eq!(r2.stats.complete_executions, 6);
        assert_all_unique(&r2.execution_signatures);
        assert!(r2.stats.revisits_rejected_non_maximal >= 1);
    }

    #[test]
    fn trust_multi_write_thread_with_revisit_zero_duplicates() {
        // T0: R(x) || T1: W(x,1) || T2: W(x,2); W(x,3)
        // 3 co orders (W1<W2<W2b, W2<W1<W2b, W2<W2b<W1) * 4 read choices = 12 SC classes.
        let prog = StaticProgram::with_threads(vec![
            vec![ProgramOp::Read("x".into())],
            vec![ProgramOp::Write("x".into(), 1)],
            vec![
                ProgramOp::Write("x".into(), 2),
                ProgramOp::Write("x".into(), 3),
            ],
        ]);
        let explorer = TrustExplorer::new(TrustConfig {
            max_executions: 1000,
            record_graphs: false,
        });
        let report = explorer.explore(&prog);
        assert_eq!(report.stats.complete_executions, 12);
        assert_all_unique(&report.execution_signatures);
    }

    #[test]
    fn trust_mutex_critical_sections_explores_exact_two_orders() {
        let prog = StaticProgram::with_threads(vec![
            vec![
                ProgramOp::LockAcquire("L".into()),
                ProgramOp::Write("x".into(), 1),
                ProgramOp::LockRelease("L".into()),
            ],
            vec![
                ProgramOp::LockAcquire("L".into()),
                ProgramOp::Read("x".into()),
                ProgramOp::LockRelease("L".into()),
            ],
        ]);
        let explorer = TrustExplorer::new(TrustConfig {
            max_executions: 1000,
            record_graphs: true,
        });
        let report = explorer.explore(&prog);
        assert_eq!(report.stats.complete_executions, 2);
        assert_all_unique(&report.execution_signatures);

        let rx_values: BTreeSet<u64> = report
            .graphs
            .iter()
            .map(|g| g.read_value(g.thread_events[&1][1]))
            .collect();
        assert_eq!(rx_values, [0, 1].into_iter().collect());
    }

    #[test]
    fn trust_o1_cross_run_memory_bound() {
        let prog = StaticProgram::with_threads(vec![
            vec![
                ProgramOp::Read("x".into()),
                ProgramOp::Write("y".into(), 1),
            ],
            vec![
                ProgramOp::Read("y".into()),
                ProgramOp::Write("x".into(), 1),
            ],
            vec![ProgramOp::Write("x".into(), 2)],
        ]);
        let explorer = TrustExplorer::new(TrustConfig {
            max_executions: 1000,
            record_graphs: false,
        });
        let report = explorer.explore(&prog);
        assert!(report.stats.complete_executions >= 4);
        assert_all_unique(&report.execution_signatures);
        assert!(
            report.stats.peak_live_graphs <= report.stats.max_dfs_depth + 1,
            "peak_live_graphs ({}) exceeded max_dfs_depth + 1 ({})",
            report.stats.peak_live_graphs,
            report.stats.max_dfs_depth + 1
        );
    }

    #[test]
    fn trust_branch_on_last_read_and_spawn_join() {
        // T0 spawns T1 and reads x; if x == 1, writes y = 42, else joins T1.
        // Note: T1 always writes x = 1.
        let prog = StaticProgram::with_threads(vec![
            vec![
                ProgramOp::Spawn(1),
                ProgramOp::Read("x".into()),
                ProgramOp::BranchOnLastRead {
                    expected: 1,
                    then_ops: vec![ProgramOp::Write("y".into(), 42)],
                    else_ops: vec![ProgramOp::Join(1)],
                },
            ],
            vec![ProgramOp::Write("x".into(), 1)],
        ]);
        let explorer = TrustExplorer::new(TrustConfig {
            max_executions: 100,
            record_graphs: true,
        });
        let report = explorer.explore(&prog);
        assert_eq!(report.stats.complete_executions, 2);
        assert_all_unique(&report.execution_signatures);
        let saw_y_42 = report.graphs.iter().any(|g| {
            g.nodes
                .iter()
                .any(|n| matches!(&n.kind, AccessKind::Write { loc, value } if loc == "y" && *value == 42))
        });
        assert!(saw_y_42);
    }

    #[test]
    fn execution_graph_sc_consistency_and_restrict_unit_checks() {
        // Check unreleased CS1 followed by CS2 is rejected by is_sc_consistent()
        let mut g = ExecutionGraph::new();
        let acq1 = g.append_lock_acquire_at(0, "L".into(), 0, true);
        let acq2 = g.append_lock_acquire_at(1, "L".into(), 1, true);
        assert_ne!(acq1, acq2);
        assert!(!g.is_sc_consistent());

        // Add rel1 -> now valid
        g.append_simple_node(0, AccessKind::LockRelease { lock: "L".into() }, None, true);
        assert!(g.is_sc_consistent());

        // Restrict to just thread 0
        let keep: BTreeSet<NodeId> = g.thread_events[&0].iter().copied().collect();
        let restricted = g.restrict(&keep);
        assert_eq!(restricted.nodes.len(), 2);
        assert!(restricted.is_sc_consistent());
        assert!(restricted.is_porf_before(0, 1));
        assert!(!restricted.is_porf_before(1, 0));
        assert_eq!(restricted.porf_prefix(1), [0, 1].into_iter().collect());

        // StaticProgram builder & RevisitPlan serde round-trip
        let mut prog = StaticProgram::new();
        let t0 = prog.add_thread(vec![ProgramOp::Read("x".into())]);
        let t1 = prog.add_thread(vec![ProgramOp::Write("x".into(), 7)]);
        assert_eq!((t0, t1), (0, 1));
        let report = TrustExplorer::default().explore(&prog);
        assert_eq!(report.stats.complete_executions, 2);

        let plan = RevisitPlan {
            write_node: 1,
            read_node: 0,
            deleted_nodes: vec![],
            is_maximal: true,
        };
        let json = serde_json::to_string(&plan).expect("serialize plan");
        let back: RevisitPlan = serde_json::from_str(&json).expect("deserialize plan");
        assert_eq!(plan, back);
    }

    #[test]
    fn obstruction_freedom_detects_solo_spin_and_multithread_livelock_with_zero_fp() {
        // 1. Solo infinite spin: same pc and state with no shared write or progress
        let mut solo_checker = ObstructionFreedomChecker::new(10);
        assert!(solo_checker.on_back_edge("T0", "spin_pc", b"state=0").is_none());
        let w = solo_checker
            .on_back_edge("T0", "spin_pc", b"state=0")
            .expect("must detect solo spin");
        assert!(w.solo_obstruction_violation);
        assert_eq!(w.involved_threads, vec!["T0".to_string()]);
        assert_eq!(w.repeated_pc, "spin_pc");
        assert_eq!(w.cycle_length, 1);

        // 2. Multi-thread livelock: T1 and T2 ping-pong shared writes without progress
        let mut mt_checker = ObstructionFreedomChecker::new(20);
        mt_checker.record_shared_write("T1");
        assert!(mt_checker.on_back_edge("T1", "retry", b"turn=2").is_none());
        mt_checker.record_shared_write("T2");
        assert!(mt_checker.on_back_edge("T2", "retry", b"turn=1").is_none());
        mt_checker.record_shared_write("T1");
        assert!(mt_checker.on_back_edge("T1", "retry", b"turn=2").is_none());
        mt_checker.record_shared_write("T2");
        let livelock = mt_checker
            .on_back_edge("T2", "retry", b"turn=1")
            .expect("must detect multi-thread livelock");
        assert!(!livelock.solo_obstruction_violation);
        assert_eq!(
            livelock.involved_threads,
            vec!["T1".to_string(), "T2".to_string()]
        );
        assert_eq!(livelock.cycle_length, 2);

        // 3. Clean loop making real progress -> zero false positives
        let mut clean = ObstructionFreedomChecker::new(5);
        for i in 0u64..20 {
            assert!(clean
                .on_back_edge("T0", "work_loop", &i.to_le_bytes())
                .is_none());
            clean.record_progress("T0");
        }
        // Also changing local state without exceeding threshold returns None
        let mut clean_changing = ObstructionFreedomChecker::new(5);
        for i in 0u64..5 {
            assert!(clean_changing
                .on_back_edge("T0", "work_loop", &i.to_le_bytes())
                .is_none());
        }
    }
}
