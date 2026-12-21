//! Only mandatory dependencies participate in the fatal actor deadlock check.
//! Registrations live for one park generation. A timer or cancellation boundary
//! gives a task an alternative wake, as does another fallible child that could
//! still cancel its siblings. A socket or an unknown wait ends the search.

use std::collections::{BTreeMap, HashMap, HashSet, hash_map::Entry};
use std::fmt;

use super::{ActorId, Mailbox, Request, TaskId, Turns, WaiterHandle, scheduler_hooks, turns};
use crate::sync::bridge::ScopeId;
use crate::sync::diagnostics::{HoldRecord, WaitReason, WaitRecord, global_lock_diagnostics};

#[derive(Default)]
pub(super) struct Dependencies {
    pub(super) requests: HashMap<TaskId, (ActorId, Request)>,
    joins: HashMap<TaskId, Join>,
    interruptible: HashMap<TaskId, usize>,
}

// A propagating child can interrupt its owner and the owner's descendants.
// Keep ancestry even when there are no current error sources. A parent can
// start a fallible operation after it has already launched other children.
// The graph never calls back into a scope.
#[derive(Default)]
pub(super) struct FallibleScopes {
    parents: HashMap<TaskId, TaskId>,
    sources: HashMap<(ScopeId, u64), PendingError>,
    deferred: HashSet<TaskId>,
}

struct PendingError {
    owner: TaskId,
    task: Option<TaskId>,
}

pub(crate) struct FallibleChild((ScopeId, u64));

/// A child might fail before spawn returns. Publish the possibility before
/// enqueue, then identify the task before it starts executing user code.
pub(crate) fn register_fallible(scope: ScopeId, child: u64, owner: TaskId) -> FallibleChild {
    let key = (scope, child);
    turns()
        .fallible
        .sources
        .insert(key, PendingError { owner, task: None });
    FallibleChild(key)
}

impl Drop for FallibleChild {
    fn drop(&mut self) {
        let mut state = turns();
        state.fallible.sources.remove(&self.0);
        state.retry_deferred();
    }
}

pub(crate) struct ChildTask(TaskId);

pub(crate) fn child_started(
    owner: TaskId,
    task: TaskId,
    source: Option<&FallibleChild>,
) -> ChildTask {
    let mut state = turns();
    state.fallible.parents.insert(task, owner);
    if let Some(source) = source
        && let Some(error) = state.fallible.sources.get_mut(&source.0)
    {
        error.task = Some(task);
    }
    ChildTask(task)
}

impl Drop for ChildTask {
    fn drop(&mut self) {
        turns().fallible.parents.remove(&self.0);
    }
}

struct Join {
    waiter: WaiterHandle,
    scope: ScopeId,
    children: Vec<TaskId>,
    drain: bool,
}

pub(crate) struct ChildWait(WaiterHandle);

impl Drop for ChildWait {
    fn drop(&mut self) {
        let mut state = turns();
        let joins = &mut state.dependencies.joins;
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
    let mut state = turns();
    state.dependencies.joins.insert(
        waiter.task_id,
        Join {
            waiter,
            scope,
            children,
            drain,
        },
    );
    state.check_wait_cycle(waiter.task_id);
    ChildWait(waiter)
}

/// An explicit cancellation source (timeout, shared cancellation or race)
/// can break a wait without another participant in the cycle doing anything.
pub(crate) struct Interruptible(TaskId);

pub(crate) fn interruptible() -> Interruptible {
    let task = scheduler_hooks().current_task_id();
    *turns().dependencies.interruptible.entry(task).or_default() += 1;
    Interruptible(task)
}

pub(crate) fn can_be_interrupted() -> bool {
    let task = scheduler_hooks().current_task_id();
    turns().dependencies.interruptible.contains_key(&task)
}

impl Drop for Interruptible {
    fn drop(&mut self) {
        let mut state = turns();
        let counts = &mut state.dependencies.interruptible;
        if let Some(n) = counts.get_mut(&self.0) {
            *n -= 1;
            if *n == 0 {
                counts.remove(&self.0);
            }
        }
    }
}

pub(crate) fn check_mutex_wait(task: TaskId) {
    turns().check_wait_cycle(task);
}

pub(crate) fn release_idle_storage() {
    turns().release_idle_storage();
}

// A graph walk borrows the locked records. Only a confirmed deadlock needs
// site strings or a scan to distinguish admission from a wait for a turn.
enum Edge<'a> {
    Actor(ActorId, Request, &'a Mailbox),
    Child(&'a Join),
    Mutex(&'a WaitRecord, &'a HoldRecord),
}

impl Edge<'_> {
    fn waiter(&self) -> WaiterHandle {
        match self {
            Self::Actor(_, request, _) => request.waiter,
            Self::Child(join) => join.waiter,
            Self::Mutex(wait, _) => WaiterHandle {
                task_id: wait.task_id,
                generation: wait.generation,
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
            Self::Mutex(wait, hold) => write!(
                f,
                "mutex {} at {} (held at {})",
                hold.mutex_id, wait.site, hold.site
            ),
        }
    }
}

impl Turns {
    fn release_idle_storage(&mut self) {
        use crate::sync::release_empty_map;
        release_empty_map(&mut self.queued);
        release_empty_map(&mut self.dependencies.requests);
        release_empty_map(&mut self.dependencies.joins);
        release_empty_map(&mut self.dependencies.interruptible);
        release_empty_map(&mut self.fallible.parents);
        release_empty_map(&mut self.fallible.sources);
    }

    /// A new dependency may complete a cycle, or it may block the only
    /// remaining source of cancellation for a cycle we already found.
    pub(super) fn check_wait_cycle(&mut self, start: TaskId) {
        self.retry_deferred();
        self.check_one(start);
    }

    fn retry_deferred(&mut self) {
        if !self.fallible.deferred.is_empty() {
            for task in std::mem::take(&mut self.fallible.deferred) {
                self.check_one(task);
            }
        }
    }

    fn check_one(&mut self, start: TaskId) {
        if self.dependencies.requests.is_empty()
            || self.dependencies.interruptible.contains_key(&start)
        {
            return;
        }
        global_lock_diagnostics().with_mutex_edges(|waits, holds| {
            let graph = Graph {
                queued: &self.queued,
                deps: &self.dependencies,
                waits,
                holds,
            };
            graph.check(start, &mut self.fallible);
        });
    }
}

/// A single locked view of actor requests, child joins and mutex waits.
/// The same edges determine the cycle and whether a fallible task is free
/// to break it. No scope locks or task wakeups are needed for either walk.
struct Graph<'a> {
    queued: &'a HashMap<ActorId, Mailbox>,
    deps: &'a Dependencies,
    waits: &'a BTreeMap<TaskId, WaitRecord>,
    holds: &'a BTreeMap<u64, HoldRecord>,
}

impl<'a> Graph<'a> {
    fn actor_edge(&self, task: TaskId) -> Option<(TaskId, Edge<'a>)> {
        let &(actor, request) = self.deps.requests.get(&task)?;
        let mailbox = self.queued.get(&actor)?;
        Some((
            mailbox.owner.waiter.task_id,
            Edge::Actor(actor, request, mailbox),
        ))
    }

    fn edges(&self, task: TaskId, mut visit: impl FnMut(TaskId, Edge<'a>)) {
        if self.deps.interruptible.contains_key(&task) {
            return;
        }
        if let Some((owner, edge)) = self.actor_edge(task) {
            visit(owner, edge);
        } else if let Some(join) = self.deps.joins.get(&task) {
            for &child in &join.children {
                visit(child, Edge::Child(join));
            }
        } else if let Some(wait) = self.waits.get(&task)
            && let WaitReason::Mutex { mutex_id } = wait.reason
            && let Some(hold) = self.holds.get(&mutex_id)
        {
            visit(hold.owner, Edge::Mutex(wait, hold));
        }
    }

    fn check(&self, start: TaskId, fallible: &mut FallibleScopes) {
        // The usual request waits on a running owner with no outgoing edges.
        // A self-wait always has an outgoing request and takes the full path.
        if let Some((owner, _)) = self.actor_edge(start)
            && !self.deps.requests.contains_key(&owner)
            && !self.deps.joins.contains_key(&owner)
            && !self.waits.contains_key(&owner)
        {
            return;
        }
        let mut stack = vec![start];
        let mut via = HashMap::new();
        while let Some(task) = stack.pop() {
            self.edges(task, |next, edge| {
                if next == start {
                    self.confirm(start, edge, &via, fallible);
                } else if let Entry::Vacant(path) = via.entry(next) {
                    path.insert(edge);
                    stack.push(next);
                }
            });
        }
    }

    fn blocked_tasks(&self) -> HashSet<TaskId> {
        let hooks = scheduler_hooks();
        let mut waits = MandatoryWaits::default();
        let tasks = self
            .deps
            .requests
            .keys()
            .chain(self.deps.joins.keys())
            .chain(self.waits.keys());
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
    fn can_cancel(&self, mut stack: Vec<TaskId>, fallible: &FallibleScopes) -> bool {
        let blocked = self.blocked_tasks();
        let mut sources = HashMap::<TaskId, Vec<Option<TaskId>>>::new();
        for error in fallible.sources.values() {
            sources.entry(error.owner).or_default().push(error.task);
        }
        let mut visited = HashSet::new();
        while let Some(task) = stack.pop() {
            if !visited.insert(task) {
                continue;
            }
            if let Some(&owner) = fallible.parents.get(&task) {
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
                    _ => return true,
                }
            }
        }
        false
    }

    /// Before reporting, recheck each scheduler generation for a committed
    /// wake or cancellation. Pure mutex cycles remain observational.
    fn confirm(
        &self,
        start: TaskId,
        last: Edge<'a>,
        via: &HashMap<TaskId, Edge<'a>>,
        fallible: &mut FallibleScopes,
    ) {
        let hooks = scheduler_hooks();
        let mut path = vec![(&last, start)];
        let mut task = last.waiter().task_id;
        while task != start {
            let Some(edge) = via.get(&task) else { return };
            path.push((edge, task));
            task = edge.waiter().task_id;
        }
        if !path.iter().any(|(edge, _)| matches!(edge, Edge::Actor(..)))
            || !path
                .iter()
                .all(|(edge, _)| hooks.wait_is_pending(edge.waiter()))
        {
            return;
        }
        if !fallible.sources.is_empty()
            && self.can_cancel(path.iter().map(|(_, id)| *id).collect(), fallible)
        {
            fallible.deferred.insert(start);
            return;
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
        let mut state = Turns::default();
        state.dependencies.joins.reserve(256);
        state.dependencies.interruptible.reserve(256);
        state.fallible.parents.insert(TaskId(2), TaskId(1));
        state.release_idle_storage();
        assert_eq!(state.dependencies.joins.capacity(), 0);
        assert_eq!(state.dependencies.interruptible.capacity(), 0);
        assert_eq!(state.fallible.parents.remove(&TaskId(2)), Some(TaskId(1)));
        state.release_idle_storage();
        assert_eq!(state.fallible.parents.capacity(), 0);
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
