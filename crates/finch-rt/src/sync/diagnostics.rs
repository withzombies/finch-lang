//! Observational lock stall & wait-cycle diagnostic dumper
//! (`guide/src/stdlib/sync.md#mutext`, historical design archive: `book/plan.md` line 878).
//!
//! Tracks tasks that wait for a mutex, its owner, both call sites and start
//! times, wait generations, and non-mutex wait reasons (such as slow sockets,
//! service calls, and child joins). Strictly observational: never releases a lock,
//! cancels a task, or turns a long wait into a failure.

#[cfg(not(kani))]
use std::collections::HashMap;
use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

// The standard map asks the system for a random seed. Kani has no model of it.
#[cfg(kani)]
use crate::kani_proofs::bounded::Map as HashMap;
use crate::sync::actor::registry::{SHARDS, shard_of};
use crate::sync::bridge::{ScopeId, TaskId, WaiterHandle};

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
    pub site: &'static str,
    pub acquired_at_ns: u64,
    pub waiter_count: usize,
    pub oldest_wait_ns: Option<u64>,
}

/// Snapshot of an active task wait edge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitRecord {
    pub task_id: TaskId,
    pub reason: WaitReason,
    pub site: &'static str,
    pub started_at_ns: u64,
    pub generation: u64,
}

/// One edge in a confirmed mutex wait cycle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CycleEdge {
    pub waiter_task: TaskId,
    pub wait_site: &'static str,
    pub mutex_id: u64,
    pub owner_task: TaskId,
    pub hold_site: &'static str,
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

/// Who holds a mutex, since when and where it asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Owner {
    pub(crate) task: TaskId,
    pub(crate) site: &'static str,
    pub(crate) since_ns: u64,
}

/// The owner of one contended mutex, for reports. The mutex writes it under
/// its queue lock. Waits refer to this record and never to the mutex, which
/// another task may free as soon as its own wait is over.
pub(crate) struct OwnerRecord {
    mutex_id: u64,
    now: Mutex<Holding>,
}

/// The serial changes with every change of the owner, even back to a task
/// that held the mutex before.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Holding {
    serial: u64,
    owner: Option<Owner>,
}

impl OwnerRecord {
    pub(crate) fn new(mutex_id: u64, owner: Option<Owner>) -> Arc<Self> {
        Arc::new(Self {
            mutex_id,
            now: Mutex::new(Holding { serial: 0, owner }),
        })
    }

    pub(crate) fn set(&self, owner: Option<Owner>) {
        let mut now = self.now.lock().unwrap_or_else(|e| e.into_inner());
        now.serial += 1;
        now.owner = owner;
    }

    fn read(&self) -> Holding {
        *self.now.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[derive(Clone)]
struct Wait {
    record: WaitRecord,
    lock: Option<Arc<OwnerRecord>>,
}

/// A task that waits for a mutex while another task holds it.
#[derive(Clone)]
pub(crate) struct MutexWait {
    pub(crate) wait: WaitRecord,
    pub(crate) mutex_id: u64,
    pub(crate) owner: Owner,
    serial: u64,
}

impl MutexWait {
    /// Is this still the same wait for the same turn of the same owner?
    pub(crate) fn is_same(&self, other: &Self) -> bool {
        self.wait.generation == other.wait.generation
            && self.mutex_id == other.mutex_id
            && self.serial == other.serial
    }
}

impl Wait {
    /// A task that has been given the mutex but has not run yet is its owner
    /// and waits for nobody.
    fn mutex(&self, holding: Holding) -> Option<MutexWait> {
        let owner = holding.owner.filter(|o| o.task != self.record.task_id)?;
        Some(MutexWait {
            wait: self.record.clone(),
            mutex_id: self.lock.as_ref()?.mutex_id,
            owner,
            serial: holding.serial,
        })
    }

    fn granted(&self, holding: Holding) -> bool {
        holding.owner.is_some_and(|o| o.task == self.record.task_id)
    }
}

/// Everything a report needs, read shard by shard while tasks go on.
#[derive(Default)]
struct View {
    waits: BTreeMap<TaskId, WaitRecord>,
    edges: BTreeMap<TaskId, MutexWait>,
    holds: BTreeMap<u64, HoldRecord>,
}

#[repr(align(128))]
#[derive(Default)]
struct Shard(Mutex<HashMap<TaskId, Wait>>);

const _: () = assert!(align_of::<Shard>() == finch_abi::CACHE_LINE_BYTES);

/// The tasks that wait, for reports. A task that finds its mutex free never
/// comes here. Tasks that wait for different things use different shards.
///
/// A report reads the shards and the owners one after another, so what it
/// has read may never have been true at one moment. It therefore reads every
/// edge of a cycle twice. If no wait and no owner has changed in between,
/// all of them were in force together after the first reading.
///
/// Tests can construct an isolated `Arc<LockDiagnostics>` per fixture (or use
/// [`global_lock_diagnostics`]) so parallel tests never observe each other's
/// locks.
pub struct LockDiagnostics {
    shards: Box<[Shard]>,
}

static GLOBAL_DIAGNOSTICS: LazyLock<Arc<LockDiagnostics>> =
    LazyLock::new(|| Arc::new(LockDiagnostics::new()));

/// Returns the process-wide default [`LockDiagnostics`] registry.
pub fn global_lock_diagnostics() -> &'static Arc<LockDiagnostics> {
    &GLOBAL_DIAGNOSTICS
}

impl Default for LockDiagnostics {
    fn default() -> Self {
        Self::new()
    }
}

impl LockDiagnostics {
    /// Creates an isolated diagnostic registry.
    pub fn new() -> Self {
        Self {
            shards: (0..SHARDS).map(|_| Shard::default()).collect(),
        }
    }

    fn shard(&self, task: TaskId) -> MutexGuard<'_, HashMap<TaskId, Wait>> {
        self.shards[shard_of(task.0, SHARDS)]
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Records that `task_id` began waiting for `reason` at `site`.
    pub fn record_wait_start(
        &self,
        task_id: TaskId,
        reason: WaitReason,
        site: &'static str,
        now_ns: u64,
        generation: u64,
    ) {
        self.insert(
            WaitRecord {
                task_id,
                reason,
                site,
                started_at_ns: now_ns,
                generation,
            },
            None,
        );
    }

    /// Records a wait for a mutex. The record names whoever holds it.
    pub(crate) fn wait_for_mutex(
        &self,
        waiter: WaiterHandle,
        lock: &Arc<OwnerRecord>,
        site: &'static str,
        now_ns: u64,
    ) {
        let reason = WaitReason::Mutex {
            mutex_id: lock.mutex_id,
        };
        self.insert(
            WaitRecord {
                task_id: waiter.task_id,
                reason,
                site,
                started_at_ns: now_ns,
                generation: waiter.generation,
            },
            Some(Arc::clone(lock)),
        );
    }

    fn insert(&self, record: WaitRecord, lock: Option<Arc<OwnerRecord>>) {
        let task = record.task_id;
        let old = self.shard(task).insert(task, Wait { record, lock });
        drop(old);
    }

    /// Retires a wait edge if its generation still matches (ignoring stale
    /// retirements from older waits).
    pub fn record_wait_end(&self, task_id: TaskId, generation: u64) {
        let mut waits = self.shard(task_id);
        if waits
            .get(&task_id)
            .is_some_and(|wait| wait.record.generation == generation)
        {
            let old = waits.remove(&task_id);
            drop(waits);
            drop(old);
        }
    }

    /// The owner of the mutex that this task waits for. Every waiter of a busy
    /// mutex asks this, so it leaves the shared reference count alone.
    pub(crate) fn mutex_owner(&self, task: TaskId) -> Option<TaskId> {
        let waits = self.shard(task);
        let owner = waits.get(&task)?.lock.as_ref()?.read().owner?;
        (owner.task != task).then_some(owner.task)
    }

    /// Whether a task waits for a mutex that `owner` holds. A mutex without
    /// waiters is known to its owner alone, so this says nothing about it.
    pub(crate) fn is_waited_for(&self, owner: TaskId) -> bool {
        self.shards.iter().any(|shard| {
            let waits = shard.0.lock().unwrap_or_else(|e| e.into_inner());
            waits.values().any(|wait| {
                let holding = wait.lock.as_ref().and_then(|lock| lock.read().owner);
                holding.is_some_and(|o| o.task == owner && wait.record.task_id != owner)
            })
        })
    }

    /// The mutex that this task waits for, unless it is free.
    pub(crate) fn mutex_wait(&self, task: TaskId) -> Option<MutexWait> {
        let wait = self.shard(task).get(&task)?.clone();
        let holding = wait.lock.as_ref()?.read();
        wait.mutex(holding)
    }

    /// Release buckets that no task uses, once a runtime has ended.
    pub(crate) fn release_idle_storage(&self) {
        #[cfg(not(kani))]
        for shard in &self.shards {
            crate::sync::release_empty_map(&mut shard.0.lock().unwrap_or_else(|e| e.into_inner()));
        }
    }

    fn view(&self) -> View {
        let mut view = View::default();
        let mut owners = BTreeMap::<u64, Holding>::new();
        for shard in &self.shards {
            let waits: Vec<Wait> = shard
                .0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .values()
                .cloned()
                .collect();
            for wait in waits {
                let task = wait.record.task_id;
                let Some(lock) = &wait.lock else {
                    view.waits.insert(task, wait.record);
                    continue;
                };
                // One reading per mutex, so that all its waiters agree.
                let holding = *owners.entry(lock.mutex_id).or_insert_with(|| lock.read());
                if wait.granted(holding) {
                    continue;
                }
                if let Some(owner) = holding.owner {
                    let since = wait.record.started_at_ns;
                    let hold = view.holds.entry(lock.mutex_id).or_insert(HoldRecord {
                        mutex_id: lock.mutex_id,
                        owner: owner.task,
                        site: owner.site,
                        acquired_at_ns: owner.since_ns,
                        waiter_count: 0,
                        oldest_wait_ns: None,
                    });
                    hold.waiter_count += 1;
                    hold.oldest_wait_ns =
                        Some(hold.oldest_wait_ns.map_or(since, |old| old.min(since)));
                }
                view.edges
                    .extend(wait.mutex(holding).map(|edge| (task, edge)));
                view.waits.insert(task, wait.record);
            }
        }
        view
    }

    /// Returns the live waits and the mutexes that somebody waits for.
    pub fn snapshot(&self) -> (Vec<HoldRecord>, Vec<WaitRecord>) {
        let view = self.view();
        (
            view.holds.into_values().collect(),
            view.waits.into_values().collect(),
        )
    }

    /// Detects confirmed mutex wait cycles by walking `task -> waited mutex ->
    /// owner task -> ...` and reading every edge of the result again.
    ///
    /// Non-mutex waits (sockets, service calls, child joins) terminate the walk
    /// and never produce false cycles (`guide/src/stdlib/sync.md`, historical design archive: `book/plan.md` line 880).
    pub fn detect_cycles(&self) -> Vec<ConfirmedCycle> {
        self.confirmed_cycles(&self.view())
    }

    fn confirmed_cycles(&self, view: &View) -> Vec<ConfirmedCycle> {
        let mut cycles = find_cycles(&view.edges);
        cycles.retain(|cycle| {
            cycle.edges.iter().all(|edge| {
                let before = view.edges.get(&edge.waiter_task);
                let now = self.mutex_wait(edge.waiter_task);
                before.zip(now).is_some_and(|(a, b)| a.is_same(&b))
            })
        });
        cycles
    }

    /// Formats a human-readable diagnostic dump matching the style in
    /// `guide/src/stdlib/sync.md#mutext`, evaluated at `now_ns`.
    ///
    /// A held mutex appears only while a task waits for it. The others are
    /// known to their owner alone, so that locking them stays independent.
    pub fn format_task_lock_dump(&self, now_ns: u64, thresholds: DumpThresholds) -> String {
        let st = self.view();
        let cycles = self.confirmed_cycles(&st);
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

fn find_cycles(edges: &BTreeMap<TaskId, MutexWait>) -> Vec<ConfirmedCycle> {
    let mut cycles = Vec::new();
    let mut seen: HashSet<Vec<u64>> = HashSet::new();

    for &start in edges.keys() {
        let mut path: Vec<TaskId> = Vec::new();
        let mut current = start;
        // A task that waits for something else, or a mutex that has become
        // free, ends the walk.
        while let Some(edge) = edges.get(&current) {
            if let Some(at) = path.iter().position(|&task| task == current) {
                let cycle = &mut path[at..];
                // Name each cycle once, from its smallest task ID.
                let first = (0..cycle.len()).min_by_key(|&i| cycle[i]).unwrap_or(0);
                cycle.rotate_left(first);
                if seen.insert(cycle.iter().map(|task| task.0).collect()) {
                    let edges = cycle.iter().filter_map(|task| edges.get(task));
                    cycles.push(ConfirmedCycle {
                        edges: edges.map(cycle_edge).collect(),
                    });
                }
                break;
            }
            path.push(current);
            current = edge.owner.task;
        }
    }

    cycles
}

fn cycle_edge(edge: &MutexWait) -> CycleEdge {
    CycleEdge {
        waiter_task: edge.wait.task_id,
        wait_site: edge.wait.site,
        mutex_id: edge.mutex_id,
        owner_task: edge.owner.task,
        hold_site: edge.owner.site,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn waits(diag: &LockDiagnostics, task: u64, lock: &Arc<OwnerRecord>) {
        let waiter = WaiterHandle {
            task_id: TaskId(task),
            generation: 1,
        };
        diag.wait_for_mutex(waiter, lock, "wait", 0);
    }

    fn held_by(task: u64) -> Option<Owner> {
        Some(Owner {
            task: TaskId(task),
            site: "hold",
            since_ns: 0,
        })
    }

    #[test]
    fn a_cycle_counts_only_if_every_edge_reads_the_same_again() {
        let diag = LockDiagnostics::new();
        let locks = [1, 2, 3].map(|id| OwnerRecord::new(id, held_by(id)));
        for task in 1..=3 {
            waits(&diag, task, &locks[task as usize % 3]);
        }
        let before = diag.view();
        assert_eq!(diag.confirmed_cycles(&before).len(), 1);
        assert_eq!(diag.confirmed_cycles(&before)[0].edges.len(), 3);

        // The owner is the same task again, but not in the same turn.
        locks[1].set(None);
        locks[1].set(held_by(2));
        assert!(diag.confirmed_cycles(&before).is_empty());
        assert_eq!(diag.detect_cycles().len(), 1);

        // The same mutex and task, but another wait.
        let before = diag.view();
        diag.record_wait_end(TaskId(2), 1);
        assert!(diag.confirmed_cycles(&before).is_empty());
        assert!(diag.detect_cycles().is_empty());
    }

    #[test]
    fn a_granted_waiter_is_an_owner_and_not_a_cycle() {
        let diag = LockDiagnostics::new();
        let lock = OwnerRecord::new(1, held_by(1));
        waits(&diag, 2, &lock);
        waits(&diag, 3, &lock);
        assert_eq!(diag.snapshot().0[0].waiter_count, 2);
        lock.set(held_by(2));
        assert!(diag.mutex_wait(TaskId(2)).is_none());
        assert!(diag.detect_cycles().is_empty());
        let (holds, waits) = diag.snapshot();
        assert_eq!((holds[0].owner, holds[0].waiter_count), (TaskId(2), 1));
        assert_eq!(waits.len(), 1);
        assert_eq!(waits[0].task_id, TaskId(3));
    }

    #[test]
    fn a_report_keeps_only_the_record_of_a_freed_mutex() {
        let diag = LockDiagnostics::new();
        let lock = OwnerRecord::new(1, held_by(1));
        waits(&diag, 2, &lock);
        let view = diag.view();
        diag.record_wait_end(TaskId(2), 1);
        lock.set(None);
        assert_eq!(Arc::strong_count(&lock), 1);
        drop(lock);
        assert_eq!(view.edges[&TaskId(2)].owner.site, "hold");
        assert!(diag.snapshot().0.is_empty());
    }
}
