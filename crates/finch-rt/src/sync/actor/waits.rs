//! What each task waits for, and whether a cycle of these waits is final.
//!
//! Turns of actors, mutexes and joins are in one graph, and one rule decides
//! about all of them. [`search`] explains it. A final cycle is a deadlock and
//! ends the program. Any other cycle is reported once as a warning, because
//! its tasks continue only if one of them is cancelled.
//!
//! Registrations live for one park generation. The task that starts to wait
//! searches. Only its wait can close a cycle, or leave the last task stuck
//! that could have ended a cycle we already know. The latter also happens
//! when a child ends that could have stopped its siblings.

mod search;
pub(crate) mod verdict;

use std::collections::{HashMap, HashSet};
use std::sync::MutexGuard;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use self::search::{Actors, Search, leads_to_cycle, may_lead_to_cycle};
use self::verdict::{Found, Verdict, decide};
use super::registry::{SHARDS, Shard, shard_of};
use super::{ActorId, Request, TaskId, Turns, WaiterHandle, scheduler_hooks, turns};
use crate::sync::bridge::ScopeId;
use crate::sync::diagnostics::global_lock_diagnostics;
use crate::sync::release_empty_map;

/// Whether any task waits for an actor. While there is none, the other waits
/// can search without the lock of the turn registry.
///
/// Written under that lock, before the search of that request. A task that
/// starts another kind of wait publishes it under the lock of its record and
/// then reads this. If the search came too early to see the record, the same
/// lock makes the new value visible, and the task searches with the registry.
static ACTOR_WAITS: AtomicBool = AtomicBool::new(false);

/// Whether a cycle is known that is not final. Written under the lock of the
/// turn registry, before the search that decides to keep it. A task that this
/// search still saw running therefore finds it set when it starts to wait.
static OPEN_CYCLES: AtomicBool = AtomicBool::new(false);

/// A server may deadlock again and again. The first cycles tell the story.
const WARNINGS: usize = 16;
static WARNED: AtomicUsize = AtomicUsize::new(0);

/// What tasks publish about their own waits and children. Independent tasks
/// use different shards. No other lock is taken while one of these is held.
#[derive(Default)]
struct Links {
    joins: HashMap<TaskId, Join>,
    interruptible: HashMap<TaskId, usize>,
    // An owner can leave the scope that contains a child and its descendants.
    parents: HashMap<TaskId, TaskId>,
    // Children that can stop their siblings, in the shard of their owner.
    // The task is unknown until the child starts.
    sources: HashMap<Source, Option<TaskId>>,
    // The tasks whose wait closed a known cycle. The key is that task, to
    // notice the end of its wait, or an owner of children that may end the
    // cycle, to notice the end of a child.
    watched: HashMap<TaskId, Vec<TaskId>>,
}

static LINKS: [Shard<Links>; SHARDS] = [const { Shard::new() }; SHARDS];

fn links(task: TaskId) -> MutexGuard<'static, Links> {
    LINKS[shard_of(task.0, SHARDS)].lock()
}

impl Links {
    fn watchers(&self, task: TaskId) -> Vec<TaskId> {
        self.watched.get(&task).cloned().unwrap_or_default()
    }

    fn sources_of(&self, owner: TaskId) -> HashMap<Source, Option<TaskId>> {
        let mine = self.sources.iter().filter(|(key, _)| key.owner == owner);
        mine.map(|(key, task)| (*key, *task)).collect()
    }

    fn release_idle_storage(&mut self) {
        release_empty_map(&mut self.joins);
        release_empty_map(&mut self.interruptible);
        release_empty_map(&mut self.parents);
        release_empty_map(&mut self.sources);
        release_empty_map(&mut self.watched);
    }
}

/// Requests for actors, under the lock of the turn registry.
#[derive(Default)]
pub(super) struct Dependencies {
    requests: HashMap<TaskId, (ActorId, Request)>,
    /// Cycles that are not final, by the task whose wait closed them, with
    /// its keys in `watched`.
    open: HashMap<TaskId, HashSet<TaskId>>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Source {
    owner: TaskId,
    scope: ScopeId,
    child: u64,
}

/// A child that can stop its siblings: one whose error does, or the stage of
/// a stream that may close the stage before it.
pub(crate) struct Canceller(Source);

/// The child might act before spawn returns. Publish the possibility before
/// enqueue, then identify the task before it starts executing user code.
pub(crate) fn register_canceller(scope: ScopeId, child: u64, owner: TaskId) -> Canceller {
    let key = Source {
        owner,
        scope,
        child,
    };
    links(owner).sources.insert(key, None);
    Canceller(key)
}

impl Drop for Canceller {
    fn drop(&mut self) {
        let owner = self.0.owner;
        let watchers = {
            let mut links = links(owner);
            links.sources.remove(&self.0);
            links.watchers(owner)
        };
        if !watchers.is_empty() {
            let warnings = turns().search_all(&watchers);
            warnings.print();
        }
    }
}

pub(crate) struct ChildTask(TaskId);

pub(crate) fn child_started(owner: TaskId, task: TaskId, source: Option<&Canceller>) -> ChildTask {
    links(task).parents.insert(task, owner);
    if let Some(Canceller(key)) = source
        && let Some(known) = links(key.owner).sources.get_mut(key)
    {
        *known = Some(task);
    }
    ChildTask(task)
}

impl Drop for ChildTask {
    fn drop(&mut self) {
        links(self.0).parents.remove(&self.0);
    }
}

#[derive(Clone)]
struct Join {
    waiter: WaiterHandle,
    scope: ScopeId,
    children: Vec<TaskId>,
    drain: bool,
}

pub(crate) struct ChildWait(WaiterHandle);

impl Drop for ChildWait {
    fn drop(&mut self) {
        let task = self.0.task_id;
        {
            let joins = &mut links(task).joins;
            if joins.get(&task).is_some_and(|join| join.waiter == self.0) {
                joins.remove(&task);
            }
        }
        wait_is_over(task);
    }
}

// The search reads thread-locals, and the caller parks next.
#[inline(never)]
pub(crate) fn waiting_for_children(
    waiter: WaiterHandle,
    scope: ScopeId,
    children: Vec<TaskId>,
    drain: bool,
) -> ChildWait {
    let join = Join {
        waiter,
        scope,
        children,
        drain,
    };
    links(waiter.task_id).joins.insert(waiter.task_id, join);
    check_wait(waiter.task_id);
    ChildWait(waiter)
}

/// An explicit cancellation source (timeout, shared cancellation, race or the
/// close of a service) can end a wait although no task in the graph can run.
pub(crate) struct Interruptible(TaskId);

pub(crate) fn interruptible() -> Interruptible {
    let task = scheduler_hooks().current_task_id();
    *links(task).interruptible.entry(task).or_default() += 1;
    Interruptible(task)
}

pub(crate) fn can_be_interrupted() -> bool {
    let task = scheduler_hooks().current_task_id();
    links(task).interruptible.contains_key(&task)
}

impl Drop for Interruptible {
    fn drop(&mut self) {
        let counts = &mut links(self.0).interruptible;
        if let Some(n) = counts.get_mut(&self.0) {
            *n -= 1;
            if *n == 0 {
                counts.remove(&self.0);
            }
        }
    }
}

/// The caller has already recorded its wait and holds no lock.
fn check_wait(task: TaskId) {
    if ACTOR_WAITS.load(Ordering::Relaxed) || leads_to_cycle(None, task) {
        let warnings = turns().check_wait_cycle(task);
        warnings.print();
    }
}

/// Check a recorded wait for a mutex. `owner` held it at that moment. Any
/// later owner was running then and finds this record when it has to wait.
// The maps read thread-locals, and the caller parks next. Keep them apart.
#[inline(never)]
pub(crate) fn check_mutex_wait(task: TaskId, owner: Option<TaskId>) {
    let Some(owner) = owner else {
        return;
    };
    crate::arc::actors::hurry(owner);
    if ACTOR_WAITS.load(Ordering::Relaxed) || may_lead_to_cycle(task, owner) {
        check_wait(task);
    }
}

/// The wait that this task had recorded has ended. The caller holds no lock.
pub(crate) fn wait_is_over(task: TaskId) {
    if OPEN_CYCLES.load(Ordering::Relaxed) && links(task).watchers(task).contains(&task) {
        turns().dependencies.forget(task);
    }
}

impl Dependencies {
    pub(super) fn add_request(&mut self, task: TaskId, actor: ActorId, request: Request) {
        self.requests.insert(task, (actor, request));
        ACTOR_WAITS.store(true, Ordering::Relaxed);
    }

    pub(super) fn remove_request(&mut self, task: TaskId) {
        self.requests.remove(&task);
        ACTOR_WAITS.store(!self.requests.is_empty(), Ordering::Relaxed);
        self.forget(task);
    }

    /// Returns false if all of these were watched before.
    fn watch(&mut self, start: TaskId, owners: &[TaskId]) -> bool {
        OPEN_CYCLES.store(true, Ordering::Relaxed);
        let known = self.open.entry(start).or_default();
        let mut added = false;
        for &task in owners.iter().chain([&start]) {
            if known.insert(task) {
                links(task).watched.entry(task).or_default().push(start);
                added = true;
            }
        }
        added
    }

    fn forget(&mut self, start: TaskId) {
        for task in self.open.remove(&start).into_iter().flatten() {
            let mut links = links(task);
            if let Some(watchers) = links.watched.get_mut(&task) {
                watchers.retain(|watcher| *watcher != start);
                if watchers.is_empty() {
                    links.watched.remove(&task);
                }
            }
        }
        if self.open.is_empty() {
            OPEN_CYCLES.store(false, Ordering::Relaxed);
        }
    }
}

/// Reports to print once the turn registry is free again.
#[must_use]
pub(super) struct Warnings(Vec<Vec<String>>);

impl Warnings {
    pub(super) fn print(self) {
        for report in self.0 {
            let number = WARNED.fetch_add(1, Ordering::Relaxed) + 1;
            if number <= WARNINGS {
                crate::trap::warn_wait_cycle(&report, number == WARNINGS);
            }
        }
    }
}

impl Turns {
    fn release_idle_storage(&mut self) {
        release_empty_map(&mut self.queued);
        release_empty_map(&mut self.dependencies.requests);
        release_empty_map(&mut self.dependencies.open);
    }

    /// Search for the new wait, and again for every open cycle if the task is
    /// now stuck itself.
    // Its maps read thread-locals, and callers park next. Keep them apart.
    #[inline(never)]
    pub(super) fn check_wait_cycle(&mut self, start: TaskId) -> Warnings {
        if !leads_to_cycle(Some(self.actors()), start) {
            return Warnings(Vec::new());
        }
        let known = self.dependencies.open.keys().copied();
        let mut starts: Vec<TaskId> = known.filter(|task| *task != start).collect();
        starts.push(start);
        self.search_all(&starts)
    }

    fn actors(&self) -> Actors<'_> {
        Actors {
            queued: &self.queued,
            requests: &self.dependencies.requests,
        }
    }

    fn search_all(&mut self, starts: &[TaskId]) -> Warnings {
        Warnings(
            starts
                .iter()
                .filter_map(|&task| self.search(task))
                .collect(),
        )
    }

    /// Returns the report of a cycle that is new and not final.
    fn search(&mut self, start: TaskId) -> Option<Vec<String>> {
        let mut new = None;
        // The wait may continue without a cycle. Only its end forgets one.
        while let Some(cycle) = Search::new(self.actors()).run(start) {
            let open = &self.dependencies.open;
            let mine = open.contains_key(&start);
            // Two tasks can start to wait at once and both find the cycle.
            let reported = mine || cycle.tasks.iter().any(|task| open.contains_key(task));
            match decide(Found {
                changed: cycle.changed,
                way_out: cycle.way_out,
                reported,
            }) {
                Verdict::SearchAgain => continue,
                Verdict::Trap => crate::trap::deadlock(&cycle.report),
                Verdict::Warn => new = Some(cycle.report),
                Verdict::Defer if !mine => return None,
                Verdict::Defer => {}
            }
            // From here on every change leads to another search. Look again
            // for one that came before.
            if !self.dependencies.watch(start, &cycle.owners) {
                break;
            }
        }
        new
    }
}

pub(crate) fn release_idle_storage() {
    turns().release_idle_storage();
    for shard in &LINKS {
        shard.lock().release_idle_storage();
    }
    global_lock_diagnostics().release_idle_storage();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_only_empty_registries_after_a_burst() {
        let mut state = Links::default();
        state.joins.reserve(256);
        state.interruptible.reserve(256);
        state.parents.insert(TaskId(2), TaskId(1));
        state.release_idle_storage();
        assert_eq!(state.joins.capacity(), 0);
        assert_eq!(state.interruptible.capacity(), 0);
        assert_eq!(state.parents.remove(&TaskId(2)), Some(TaskId(1)));
        state.release_idle_storage();
        assert_eq!(state.parents.capacity(), 0);
    }
}
