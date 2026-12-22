//! Observational lock stall & wait-cycle diagnostic dumper
//! (`guide/src/stdlib/sync.md#mutext`, historical design archive: `book/plan.md` line 878).
//!
//! Tracks held mutexes, acquisition sites, hold/wait start timestamps, wait
//! generations, and non-mutex wait reasons (such as slow sockets, service
//! calls, and child joins). Strictly observational: never releases a lock,
//! cancels a task, or turns a long wait into a failure.

#[cfg(not(kani))]
use std::collections::HashMap;
use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::sync::{Arc, LazyLock, Mutex};

// The standard map asks the system for a random seed. Kani has no model of it.
#[cfg(kani)]
use crate::kani_proofs::bounded::Map as HashMap;
use crate::sync::bridge::{ScopeId, TaskId};

/// Reason a task is currently parked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaitReason {
    /// Waiting to acquire a task-owned mutex.
    Mutex { mutex_id: u64 },
    /// Parked on a non-blocking socket read/write (produces NO false cycle!).
    Socket { description: String },
    /// Waiting for a `Service<State>` mailbox reply.
    ServiceCall { service_id: u64 },
    /// Waiting for a child task in a structured scope.
    ChildJoin { scope_id: ScopeId, child_id: u64 },
    /// Waiting for a semaphore permit.
    Semaphore { semaphore_id: u64 },
    /// Any other named wait site.
    Other(String),
}

/// Snapshot of an active mutex hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoldRecord {
    pub mutex_id: u64,
    pub owner: TaskId,
    pub site: String,
    pub acquired_at_ns: u64,
    pub waiter_count: usize,
    pub oldest_wait_ns: Option<u64>,
}

/// Snapshot of an active task wait edge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitRecord {
    pub task_id: TaskId,
    pub reason: WaitReason,
    pub site: String,
    pub started_at_ns: u64,
    pub generation: u64,
}

/// One edge in a confirmed mutex wait cycle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CycleEdge {
    pub waiter_task: TaskId,
    pub wait_site: String,
    pub mutex_id: u64,
    pub owner_task: TaskId,
    pub hold_site: String,
}

/// Confirmed mutex wait cycle ordered around the loop including the closing edge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmedCycle {
    pub edges: Vec<CycleEdge>,
}

/// Configurable reporting thresholds for [`format_task_lock_dump`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DumpThresholds {
    /// Minimum hold duration (ms) to highlight as a long hold (`0` = include all).
    pub long_hold_ms: u64,
    /// Minimum wait duration (ms) to highlight as a long wait (`0` = include all).
    pub long_wait_ms: u64,
}

#[derive(Default)]
struct RegistryState {
    holds: BTreeMap<u64, HoldRecord>,
    waits: BTreeMap<TaskId, WaitRecord>,
    /// Per-mutex active waiter timestamps keyed by `(mutex_id, task_id)` so
    /// waiter count and oldest wait stay exact across cancellations & handoffs.
    mutex_waiters: HashMap<u64, HashMap<TaskId, (u64, u64)>>,
}

/// Observational registry of live mutex holds and task waits.
///
/// Tests can construct an isolated `Arc<LockDiagnostics>` per fixture (or use
/// [`global_lock_diagnostics`]) so parallel tests never observe each other's
/// locks.
#[derive(Default)]
pub struct LockDiagnostics {
    state: Mutex<RegistryState>,
}

static GLOBAL_DIAGNOSTICS: LazyLock<Arc<LockDiagnostics>> =
    LazyLock::new(|| Arc::new(LockDiagnostics::new()));

/// Returns the process-wide default [`LockDiagnostics`] registry.
pub fn global_lock_diagnostics() -> Arc<LockDiagnostics> {
    Arc::clone(&GLOBAL_DIAGNOSTICS)
}

impl LockDiagnostics {
    /// Creates an isolated diagnostic registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Records that `owner` acquired `mutex_id` at `site` at timestamp `now_ns`.
    pub fn record_acquire(&self, mutex_id: u64, owner: TaskId, site: &str, now_ns: u64) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        // Retire any active wait edge for `(owner, mutex_id)` atomically.
        if let Some(waiters) = st.mutex_waiters.get_mut(&mutex_id) {
            waiters.remove(&owner);
        }
        if st.waits.get(&owner).is_some_and(
            |w| matches!(w.reason, WaitReason::Mutex { mutex_id: mid } if mid == mutex_id),
        ) {
            st.waits.remove(&owner);
        }

        let (waiter_count, oldest_wait_ns) = compute_waiter_summary(&st.mutex_waiters, mutex_id);
        st.holds.insert(
            mutex_id,
            HoldRecord {
                mutex_id,
                owner,
                site: site.to_string(),
                acquired_at_ns: now_ns,
                waiter_count,
                oldest_wait_ns,
            },
        );
    }

    /// Atomically transfers ownership of `mutex_id` from the previous owner to
    /// `next_owner` during direct handoff, retiring `next_owner`'s wait edge
    /// without leaving any stale edge visible to concurrent dumps.
    pub fn record_handoff(
        &self,
        mutex_id: u64,
        next_owner: TaskId,
        site: &str,
        now_ns: u64,
        generation: u64,
    ) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(waiters) = st.mutex_waiters.get_mut(&mutex_id) {
            waiters.remove(&next_owner);
        }
        if st.waits.get(&next_owner).is_some_and(|w| {
            w.generation == generation
                && matches!(w.reason, WaitReason::Mutex { mutex_id: mid } if mid == mutex_id)
        }) {
            st.waits.remove(&next_owner);
        }

        let (waiter_count, oldest_wait_ns) = compute_waiter_summary(&st.mutex_waiters, mutex_id);
        st.holds.insert(
            mutex_id,
            HoldRecord {
                mutex_id,
                owner: next_owner,
                site: site.to_string(),
                acquired_at_ns: now_ns,
                waiter_count,
                oldest_wait_ns,
            },
        );
    }

    /// Records that `mutex_id` is now free.
    pub fn record_unlock(&self, mutex_id: u64) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.holds.remove(&mutex_id);
    }

    /// Records that `task_id` began waiting for `reason` at `site`.
    pub fn record_wait_start(
        &self,
        task_id: TaskId,
        reason: WaitReason,
        site: &str,
        now_ns: u64,
        generation: u64,
    ) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let WaitReason::Mutex { mutex_id } = reason {
            st.mutex_waiters
                .entry(mutex_id)
                .or_default()
                .insert(task_id, (now_ns, generation));
            let (waiter_count, oldest_wait_ns) =
                compute_waiter_summary(&st.mutex_waiters, mutex_id);
            if let Some(hold) = st.holds.get_mut(&mutex_id) {
                hold.waiter_count = waiter_count;
                hold.oldest_wait_ns = oldest_wait_ns;
            }
        }
        st.waits.insert(
            task_id,
            WaitRecord {
                task_id,
                reason,
                site: site.to_string(),
                started_at_ns: now_ns,
                generation,
            },
        );
    }

    /// Retires a wait edge if its generation still matches (ignoring stale
    /// retirements from older waits).
    pub fn record_wait_end(&self, task_id: TaskId, generation: u64) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let removed_mutex = match st.waits.get(&task_id) {
            Some(w) if w.generation == generation => {
                let mid = match w.reason {
                    WaitReason::Mutex { mutex_id } => Some(mutex_id),
                    _ => None,
                };
                st.waits.remove(&task_id);
                mid
            }
            _ => None,
        };
        if let Some(mutex_id) = removed_mutex {
            if let Some(waiters) = st.mutex_waiters.get_mut(&mutex_id)
                && waiters.get(&task_id).is_some_and(|&(_, g)| g == generation)
            {
                waiters.remove(&task_id);
            }
            let (waiter_count, oldest_wait_ns) =
                compute_waiter_summary(&st.mutex_waiters, mutex_id);
            if let Some(hold) = st.holds.get_mut(&mutex_id) {
                hold.waiter_count = waiter_count;
                hold.oldest_wait_ns = oldest_wait_ns;
            }
        }
    }

    /// Inspect turn/child/mutex dependencies in one consistent snapshot.
    /// The caller holds the turn registry first. No mutex metadata can change
    /// between finding a cycle and rechecking its wait generations.
    pub(super) fn with_mutex_edges<R>(
        &self,
        f: impl FnOnce(&BTreeMap<TaskId, WaitRecord>, &BTreeMap<u64, HoldRecord>) -> R,
    ) -> R {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        f(&st.waits, &st.holds)
    }

    /// Returns a consistent snapshot of all live holds and waits.
    pub fn snapshot(&self) -> (Vec<HoldRecord>, Vec<WaitRecord>) {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        (
            st.holds.values().cloned().collect(),
            st.waits.values().cloned().collect(),
        )
    }

    /// Detects confirmed mutex wait cycles by walking `task -> waited mutex ->
    /// owner task -> ...` under a single consistent snapshot.
    ///
    /// Non-mutex waits (sockets, service calls, child joins) terminate the walk
    /// and never produce false cycles (`guide/src/stdlib/sync.md`, historical design archive: `book/plan.md` line 880).
    pub fn detect_cycles(&self) -> Vec<ConfirmedCycle> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        detect_cycles_in_state(&st)
    }

    /// Formats a human-readable diagnostic dump matching the style in
    /// `guide/src/stdlib/sync.md#mutext`, evaluated at `now_ns`.
    pub fn format_task_lock_dump(&self, now_ns: u64, thresholds: DumpThresholds) -> String {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let cycles = detect_cycles_in_state(&st);
        let mut out = String::new();

        for wait in st.waits.values() {
            let wait_ms = now_ns.saturating_sub(wait.started_at_ns) / 1_000_000;
            if wait_ms < thresholds.long_wait_ms {
                continue;
            }
            match &wait.reason {
                WaitReason::Mutex { mutex_id } => {
                    let _ = writeln!(
                        out,
                        "task {}  waiting {} ms for mutex {} at {}",
                        wait.task_id.0, wait_ms, mutex_id, wait.site
                    );
                }
                WaitReason::Socket { description } => {
                    let _ = writeln!(
                        out,
                        "task {}  parked {} ms on socket {} at {}",
                        wait.task_id.0, wait_ms, description, wait.site
                    );
                }
                WaitReason::ServiceCall { service_id } => {
                    let _ = writeln!(
                        out,
                        "task {}  parked {} ms on service {} call at {}",
                        wait.task_id.0, wait_ms, service_id, wait.site
                    );
                }
                WaitReason::ChildJoin { scope_id, child_id } => {
                    let _ = writeln!(
                        out,
                        "task {}  parked {} ms on child join (scope {}, child {}) at {}",
                        wait.task_id.0, wait_ms, scope_id.0, child_id, wait.site
                    );
                }
                WaitReason::Semaphore { semaphore_id } => {
                    let _ = writeln!(
                        out,
                        "task {}  waiting {} ms for semaphore {} at {}",
                        wait.task_id.0, wait_ms, semaphore_id, wait.site
                    );
                }
                WaitReason::Other(desc) => {
                    let _ = writeln!(
                        out,
                        "task {}  parked {} ms on {} at {}",
                        wait.task_id.0, wait_ms, desc, wait.site
                    );
                }
            }
        }

        for hold in st.holds.values() {
            let hold_ms = now_ns.saturating_sub(hold.acquired_at_ns) / 1_000_000;
            if hold_ms < thresholds.long_hold_ms {
                continue;
            }
            let oldest_suffix = match hold.oldest_wait_ns {
                Some(oldest_ns) => {
                    let oldest_ms = now_ns.saturating_sub(oldest_ns) / 1_000_000;
                    format!(", oldest wait {oldest_ms} ms")
                }
                None => String::new(),
            };
            let waiter_word = if hold.waiter_count == 1 {
                "waiter"
            } else {
                "waiters"
            };
            let _ = writeln!(
                out,
                "mutex {}  held {} ms by task {} at {}, {} {}{}",
                hold.mutex_id,
                hold_ms,
                hold.owner.0,
                hold.site,
                hold.waiter_count,
                waiter_word,
                oldest_suffix
            );
        }

        for cycle in &cycles {
            let _ = writeln!(out, "confirmed wait cycle ({} edges):", cycle.edges.len());
            for edge in &cycle.edges {
                let _ = writeln!(
                    out,
                    "  task {} waiting for mutex {} at {} -> held by task {} at {}",
                    edge.waiter_task.0,
                    edge.mutex_id,
                    edge.wait_site,
                    edge.owner_task.0,
                    edge.hold_site
                );
            }
        }

        out
    }
}

/// Top-level convenience formatter operating on a [`LockDiagnostics`] registry.
pub fn format_task_lock_dump(
    diagnostics: &LockDiagnostics,
    now_ns: u64,
    thresholds: DumpThresholds,
) -> String {
    diagnostics.format_task_lock_dump(now_ns, thresholds)
}

fn compute_waiter_summary(
    mutex_waiters: &HashMap<u64, HashMap<TaskId, (u64, u64)>>,
    mutex_id: u64,
) -> (usize, Option<u64>) {
    match mutex_waiters.get(&mutex_id) {
        Some(map) if !map.is_empty() => {
            let oldest = map.values().map(|&(ts, _)| ts).min();
            (map.len(), oldest)
        }
        _ => (0, None),
    }
}

fn detect_cycles_in_state(st: &RegistryState) -> Vec<ConfirmedCycle> {
    let mut cycles = Vec::new();
    let mut seen_canonical: HashSet<Vec<u64>> = HashSet::new();

    for &start_task in st.waits.keys() {
        let mut path_tasks: Vec<TaskId> = Vec::new();
        let mut path_edges: Vec<CycleEdge> = Vec::new();
        let mut current = start_task;

        loop {
            if let Some(pos) = path_tasks.iter().position(|&t| t == current) {
                let cycle_edges = path_edges[pos..].to_vec();
                if !cycle_edges.is_empty() {
                    // Canonicalize cycle by rotating so smallest task ID is first.
                    let min_idx = cycle_edges
                        .iter()
                        .enumerate()
                        .min_by_key(|(_, e)| e.waiter_task)
                        .map(|(i, _)| i)
                        .unwrap_or(0);
                    let mut rotated = Vec::with_capacity(cycle_edges.len());
                    rotated.extend_from_slice(&cycle_edges[min_idx..]);
                    rotated.extend_from_slice(&cycle_edges[..min_idx]);
                    let sig: Vec<u64> = rotated.iter().map(|e| e.waiter_task.0).collect();
                    if seen_canonical.insert(sig) {
                        cycles.push(ConfirmedCycle { edges: rotated });
                    }
                }
                break;
            }

            let Some(wait) = st.waits.get(&current) else {
                break;
            };
            let WaitReason::Mutex { mutex_id } = wait.reason else {
                // Socket, service, join, etc. -> no confirmed mutex cycle.
                break;
            };
            let Some(hold) = st.holds.get(&mutex_id) else {
                // Lock already released / handoff retired -> stale edge ignored.
                break;
            };

            path_tasks.push(current);
            path_edges.push(CycleEdge {
                waiter_task: current,
                wait_site: wait.site.clone(),
                mutex_id,
                owner_task: hold.owner,
                hold_site: hold.site.clone(),
            });
            current = hold.owner;
        }
    }

    cycles
}
