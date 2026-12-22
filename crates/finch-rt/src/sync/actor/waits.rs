//! Only mandatory dependencies participate in the fatal actor deadlock check.
//! Registrations live for one park generation. A timer or cancellation boundary
//! gives a task an alternative wake, as does another fallible child that could
//! still cancel its siblings. A socket or an unknown wait ends the search.

use std::collections::{BTreeMap, HashMap, HashSet, hash_map::Entry};
use std::fmt;
use std::sync::MutexGuard;
use std::sync::atomic::{AtomicBool, Ordering};

use super::registry::{SHARDS, Shard, shard_of};
use super::{ActorId, Mailbox, Request, TaskId, Turns, WaiterHandle, scheduler_hooks, turns};
use crate::sync::bridge::ScopeId;
use crate::sync::diagnostics::{MutexWait, global_lock_diagnostics};
use crate::sync::release_empty_map;

/// Whether any task waits for an actor. Only a cycle through an actor is
/// fatal, so all other waits can skip the search while there is none.
///
/// Written under the turn registry's lock, before the search of that request.
/// A task that starts another kind of wait publishes it under the lock of its
/// record and then reads this. If the search came too early to see the
/// record, the same lock makes the new value visible, and the task searches.
static ACTOR_WAITS: AtomicBool = AtomicBool::new(false);

/// What tasks publish about their own waits and children. Independent tasks
/// use different shards. No other lock is taken while one of these is held.
///
/// A search reads the shards one after another. It accepts a deadlock only
/// if the waits that it relies on are still the same after the last shard.
/// They were then in force together while it read the possible cancellers.
#[derive(Default)]
struct Links {
    joins: HashMap<TaskId, Join>,
    interruptible: HashMap<TaskId, usize>,
    // A propagating child can interrupt its owner and the owner's descendants.
    // Keep ancestry even when there are no current error sources. A parent can
    // start a fallible operation after it has already launched other children.
    parents: HashMap<TaskId, TaskId>,
    // Chosen by the scope, unlike the others.
    sources: HashMap<(ScopeId, u64), PendingError>,
}

static LINKS: [Shard<Links>; SHARDS] = [const { Shard::new() }; SHARDS];

fn links(task: TaskId) -> MutexGuard<'static, Links> {
    LINKS[shard_of(task.0, SHARDS)].lock()
}

fn sources(scope: ScopeId) -> MutexGuard<'static, Links> {
    LINKS[shard_of(scope.0, SHARDS)].lock()
}

/// Requests for actors, under the lock of the turn registry.
#[derive(Default)]
pub(super) struct Dependencies {
    requests: HashMap<TaskId, (ActorId, Request)>,
    /// Requests in a cycle that a fallible task could still break.
    deferred: HashSet<TaskId>,
}

#[derive(Clone, Copy)]
struct PendingError {
    owner: TaskId,
    task: Option<TaskId>,
}

pub(crate) struct FallibleChild((ScopeId, u64));

/// A child might fail before spawn returns. Publish the possibility before
/// enqueue, then identify the task before it starts executing user code.
pub(crate) fn register_fallible(scope: ScopeId, child: u64, owner: TaskId) -> FallibleChild {
    let key = (scope, child);
    sources(scope)
        .sources
        .insert(key, PendingError { owner, task: None });
    FallibleChild(key)
}

impl Drop for FallibleChild {
    fn drop(&mut self) {
        sources(self.0.0).sources.remove(&self.0);
        // A search that still saw this source has deferred its result, and
        // the lock above makes its request visible here.
        if ACTOR_WAITS.load(Ordering::Relaxed) {
            turns().retry_deferred();
        }
    }
}

pub(crate) struct ChildTask(TaskId);

pub(crate) fn child_started(
    owner: TaskId,
    task: TaskId,
    source: Option<&FallibleChild>,
) -> ChildTask {
    links(task).parents.insert(task, owner);
    if let Some(source) = source
        && let Some(error) = sources(source.0.0).sources.get_mut(&source.0)
    {
        error.task = Some(task);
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
        let joins = &mut links(self.0.task_id).joins;
        if joins
            .get(&self.0.task_id)
            .is_some_and(|join| join.waiter == self.0)
        {
            joins.remove(&self.0.task_id);
        }
    }
}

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

/// An explicit cancellation source (timeout, shared cancellation or race)
/// can break a wait without another participant in the cycle doing anything.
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

/// The caller has already recorded its wait.
pub(crate) fn check_wait(task: TaskId) {
    if ACTOR_WAITS.load(Ordering::Relaxed) {
        turns().check_wait_cycle(task);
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
    }
}

pub(crate) fn release_idle_storage() {
    turns().release_idle_storage();
    for shard in &LINKS {
        shard.lock().release_idle_storage();
    }
    global_lock_diagnostics().release_idle_storage();
}

// A graph walk borrows the locked records. Only a confirmed deadlock needs
// site strings or a scan to distinguish admission from a wait for a turn.
enum Edge<'a> {
    Actor(ActorId, Request, &'a Mailbox),
    Child(&'a Join),
    Mutex(&'a MutexWait),
}

impl Edge<'_> {
    fn waiter(&self) -> WaiterHandle {
        match self {
            Self::Actor(_, request, _) => request.waiter,
            Self::Child(join) => join.waiter,
            Self::Mutex(edge) => WaiterHandle {
                task_id: edge.wait.task_id,
                generation: edge.wait.generation,
            },
        }
    }
}

impl fmt::Display for Edge<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Actor(actor, request, mailbox) => {
                let kind = if mailbox.admitted.contains(request) {
                    "turn"
                } else {
                    "mailbox admission"
                };
                write!(
                    f,
                    "actor {actor:#x} {kind} at {} (held at {})",
                    request.site, mailbox.owner.site
                )
            }
            Self::Child(join) => {
                let kind = if join.drain { "drain" } else { "join" };
                write!(f, "scope {} child {kind}", join.scope.0)
            }
            Self::Mutex(edge) => write!(
                f,
                "mutex {} at {} (held at {})",
                edge.mutex_id, edge.wait.site, edge.owner.site
            ),
        }
    }
}

impl Links {
    fn release_idle_storage(&mut self) {
        release_empty_map(&mut self.joins);
        release_empty_map(&mut self.interruptible);
        release_empty_map(&mut self.parents);
        release_empty_map(&mut self.sources);
    }
}

impl Turns {
    fn release_idle_storage(&mut self) {
        release_empty_map(&mut self.queued);
        release_empty_map(&mut self.dependencies.requests);
    }

    /// A new dependency may complete a cycle, or it may block the only
    /// remaining source of cancellation for a cycle we already found.
    pub(super) fn check_wait_cycle(&mut self, start: TaskId) {
        self.retry_deferred();
        self.check_one(start);
    }

    fn retry_deferred(&mut self) {
        if !self.dependencies.deferred.is_empty() {
            for task in std::mem::take(&mut self.dependencies.deferred) {
                self.check_one(task);
            }
        }
    }

    fn check_one(&mut self, start: TaskId) {
        // Most waits end at a running task after one or two steps.
        if self.dependencies.requests.is_empty() || !self.may_close_cycle(start) {
            return;
        }
        loop {
            // A wait that has changed means that a task made progress. Look
            // at the new state then.
            let view = View::read();
            let graph = Graph {
                queued: &self.queued,
                requests: &self.dependencies.requests,
                view: &view,
            };
            if graph.check(start, &mut self.dependencies.deferred) {
                return;
            }
        }
    }

    /// Follow the waits as they are now, one shard at a time. The last task
    /// to close a cycle meets every other wait of that cycle here.
    fn may_close_cycle(&self, start: TaskId) -> bool {
        let mut stack = vec![start];
        let mut seen = HashSet::new();
        while let Some(task) = stack.pop() {
            for next in self.needs(task) {
                if next == start {
                    return true;
                }
                if seen.insert(next) {
                    stack.push(next);
                }
            }
        }
        false
    }

    fn needs(&self, task: TaskId) -> Vec<TaskId> {
        let request = self.dependencies.requests.get(&task);
        {
            let links = links(task);
            if links.interruptible.contains_key(&task) {
                return Vec::new();
            }
            if request.is_none()
                && let Some(join) = links.joins.get(&task)
            {
                return join.children.clone();
            }
        }
        match request {
            Some((actor, _)) => self
                .queued
                .get(actor)
                .map(|mailbox| mailbox.owner.waiter.task_id)
                .into_iter()
                .collect(),
            None => global_lock_diagnostics()
                .mutex_wait(task)
                .map(|wait| wait.owner.task)
                .into_iter()
                .collect(),
        }
    }
}

/// A copy of every shard for the rare search that found a possible cycle.
struct View {
    links: Links,
    mutexes: BTreeMap<TaskId, MutexWait>,
}

impl View {
    /// Read the waits first. A task publishes what could still wake it, such
    /// as a fallible child, before it waits. A wait seen here therefore never
    /// lacks its possible canceller.
    fn read() -> Self {
        let mutexes = global_lock_diagnostics().mutex_waits();
        let mut all = Links::default();
        for shard in &LINKS {
            let links = shard.lock();
            all.joins
                .extend(links.joins.iter().map(|(task, join)| (*task, join.clone())));
            all.interruptible.extend(&links.interruptible);
        }
        for shard in &LINKS {
            let links = shard.lock();
            all.parents.extend(&links.parents);
            all.sources.extend(&links.sources);
        }
        Self {
            links: all,
            mutexes,
        }
    }

    /// Whether these tasks still wait as they did in this view.
    fn is_current<'a>(&self, mut tasks: impl Iterator<Item = &'a TaskId>) -> bool {
        let registry = global_lock_diagnostics();
        tasks.all(|task| {
            let join = self.links.joins.get(task).is_none_or(|before| {
                let now = links(*task).joins.get(task).map(|join| join.waiter);
                now == Some(before.waiter)
            });
            join && self.mutexes.get(task).is_none_or(|before| {
                let now = registry.mutex_wait(*task);
                now.is_some_and(|now| now.is_same(before))
            })
        })
    }
}

/// Actor requests, child joins and mutex waits. The registry lock covers the
/// first, the view the others. The same edges determine the cycle and whether
/// a fallible task is free to break it. No scope locks or task wakeups are
/// needed for either walk.
struct Graph<'a> {
    queued: &'a HashMap<ActorId, Mailbox>,
    requests: &'a HashMap<TaskId, (ActorId, Request)>,
    view: &'a View,
}

impl<'a> Graph<'a> {
    fn actor_edge(&self, task: TaskId) -> Option<(TaskId, Edge<'a>)> {
        let &(actor, request) = self.requests.get(&task)?;
        let mailbox = self.queued.get(&actor)?;
        Some((
            mailbox.owner.waiter.task_id,
            Edge::Actor(actor, request, mailbox),
        ))
    }

    fn edges(&self, task: TaskId, mut visit: impl FnMut(TaskId, Edge<'a>)) {
        if self.view.links.interruptible.contains_key(&task) {
            return;
        }
        if let Some((owner, edge)) = self.actor_edge(task) {
            visit(owner, edge);
        } else if let Some(join) = self.view.links.joins.get(&task) {
            for &child in &join.children {
                visit(child, Edge::Child(join));
            }
        } else if let Some(wait) = self.view.mutexes.get(&task) {
            visit(wait.owner.task, Edge::Mutex(wait));
        }
    }

    /// Returns false if the view has changed where it mattered.
    fn check(&self, start: TaskId, deferred: &mut HashSet<TaskId>) -> bool {
        let mut stack = vec![start];
        let mut via = HashMap::new();
        let mut settled = true;
        while let Some(task) = stack.pop() {
            self.edges(task, |next, edge| {
                if next == start {
                    settled &= self.confirm(start, edge, &via, deferred);
                } else if let Entry::Vacant(path) = via.entry(next) {
                    path.insert(edge);
                    stack.push(next);
                }
            });
        }
        settled
    }

    fn blocked_tasks(&self) -> HashSet<TaskId> {
        let hooks = scheduler_hooks();
        let mut waits = MandatoryWaits::default();
        let tasks = self
            .requests
            .keys()
            .chain(self.view.links.joins.keys())
            .chain(self.view.mutexes.keys());
        for &task in tasks {
            self.edges(task, |next, edge| {
                if hooks.wait_is_pending(edge.waiter()) {
                    waits.add(task, next);
                }
            });
        }
        waits.blocked()
    }

    /// A child can interrupt its owner and descendants. If that child
    /// itself waits on this cycle, its own children could still break the
    /// wait. Follow only sources and dependencies relevant to this cycle.
    /// Without a possible source, return the tasks that were found stuck.
    fn stuck(&self, mut stack: Vec<TaskId>) -> Option<HashSet<TaskId>> {
        let blocked = self.blocked_tasks();
        let mut sources = HashMap::<TaskId, Vec<Option<TaskId>>>::new();
        for error in self.view.links.sources.values() {
            sources.entry(error.owner).or_default().push(error.task);
        }
        let mut visited = HashSet::new();
        while let Some(task) = stack.pop() {
            if !visited.insert(task) {
                continue;
            }
            if let Some(&owner) = self.view.links.parents.get(&task) {
                stack.push(owner);
            }
            if blocked.contains(&task) {
                self.edges(task, |next, _| {
                    if blocked.contains(&next) {
                        stack.push(next);
                    }
                });
            }
            for source in sources.remove(&task).into_iter().flatten() {
                match source {
                    Some(child) if blocked.contains(&child) => stack.push(child),
                    _ => return None,
                }
            }
        }
        Some(visited)
    }

    /// Before reporting, recheck each scheduler generation for a committed
    /// wake or cancellation, then each join and mutex wait. Pure mutex cycles remain
    /// observational. Returns false if a wait has changed.
    fn confirm(
        &self,
        start: TaskId,
        last: Edge<'a>,
        via: &HashMap<TaskId, Edge<'a>>,
        deferred: &mut HashSet<TaskId>,
    ) -> bool {
        let hooks = scheduler_hooks();
        let mut path = vec![(&last, start)];
        let mut task = last.waiter().task_id;
        while task != start {
            let Some(edge) = via.get(&task) else {
                return true;
            };
            path.push((edge, task));
            task = edge.waiter().task_id;
        }
        if !path.iter().any(|(edge, _)| matches!(edge, Edge::Actor(..)))
            || !path
                .iter()
                .all(|(edge, _)| hooks.wait_is_pending(edge.waiter()))
        {
            return true;
        }
        let tasks: Vec<TaskId> = path.iter().map(|(_, id)| *id).collect();
        let stuck = if self.view.links.sources.is_empty() {
            tasks.into_iter().collect()
        } else {
            match self.stuck(tasks) {
                Some(stuck) => stuck,
                None => {
                    deferred.insert(start);
                    return true;
                }
            }
        };
        if !self.view.is_current(stuck.iter()) {
            return false;
        }
        crate::trap::actor_deadlock(path.iter().rev().map(|(edge, next)| {
            format!(
                "task {} waiting for {edge} -> task {}",
                edge.waiter().task_id.0,
                next.0
            )
        }));
    }
}

/// The possible canceller might be stuck in an entirely separate cycle.
/// Repeatedly remove tasks with no mandatory dependencies and release their
/// dependents. What remains is exactly the cycles and all paths into them.
#[derive(Default)]
struct MandatoryWaits {
    remaining: HashMap<TaskId, usize>,
    dependents: HashMap<TaskId, Vec<TaskId>>,
}

impl MandatoryWaits {
    fn add(&mut self, task: TaskId, needs: TaskId) {
        *self.remaining.entry(task).or_default() += 1;
        self.dependents.entry(needs).or_default().push(task);
    }

    fn blocked(mut self) -> HashSet<TaskId> {
        let mut ready = self
            .dependents
            .keys()
            .filter(|id| !self.remaining.contains_key(id))
            .copied()
            .collect::<Vec<_>>();
        while let Some(next) = ready.pop() {
            let Some(dependents) = self.dependents.remove(&next) else {
                continue;
            };
            for task in dependents {
                if let Entry::Occupied(mut count) = self.remaining.entry(task) {
                    *count.get_mut() -= 1;
                    if *count.get() == 0 {
                        count.remove();
                        ready.push(task);
                    }
                }
            }
        }
        self.remaining.into_keys().collect()
    }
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

    #[test]
    fn mandatory_waits_match_reachability_on_all_three_task_graphs() {
        // Independent transitive-closure oracle. Include self-waits, two
        // disjoint cycles, parents with both a free and a stuck child, and
        // duplicated edges from multiple diagnostic sources.
        for mask in 0..512 {
            let mut waits = MandatoryWaits::default();
            let mut reaches = [[false; 3]; 3];
            for (from, row) in reaches.iter_mut().enumerate() {
                for (to, edge) in row.iter_mut().enumerate() {
                    if mask & (1 << (3 * from + to)) != 0 {
                        *edge = true;
                        waits.add(TaskId(from as u64), TaskId(to as u64));
                        if from == 0 {
                            waits.add(TaskId(from as u64), TaskId(to as u64));
                        }
                    }
                }
            }
            for via in 0..3 {
                for from in 0..3 {
                    for to in 0..3 {
                        reaches[from][to] |= reaches[from][via] && reaches[via][to];
                    }
                }
            }
            let blocked = waits.blocked();
            for (from, row) in reaches.iter().enumerate() {
                let expected = (0..3).any(|to| row[to] && reaches[to][to]);
                assert_eq!(
                    blocked.contains(&TaskId(from as u64)),
                    expected,
                    "{mask:#b} from {from}"
                );
            }
        }
    }
}
