//! Decide whether tasks that wait for each other can ever continue.
//!
//! A cycle of waits ends only if one of its tasks is cancelled. These can
//! cancel a task:
//!
//! - a timeout, a `Cancellation` or a race around it, or the `close` of the
//!   service whose owner it is. All of them count as [`super::interruptible`].
//! - an ancestor, which may leave the scope that contains the task.
//! - a fallible child of an ancestor, whose error stops its siblings, and a
//!   stream stage started by an ancestor, which may close the stage before it.
//!
//! The cycle is a deadlock if every one of these tasks is itself stuck: it
//! waits, directly or through others, for a cycle. Waits for a permit, a
//! socket, a timer or a stream are not in the graph. A task in such a wait
//! counts as able to run.
//!
//! The `==` or `hash` of a key and an update of a `tasks.Combinable` hold back
//! what began outside of them, see [`crate::sync::hold`]. A task that waits in
//! there is reached only by a limit, a parent or a child whose scope began
//! inside. A signal from outside has no effect on its wait. The children that
//! it started before the hold are still reached from everywhere.
//!
//! No lock covers all the records. The search notes every wait that it relies
//! on and reads all of them again at the end. If none has changed, they were
//! in force together in between, and a waiting task starts no children and
//! enters no timeout.
//!
//! Only the task itself begins or ends a hold, and it has to run for that. Its
//! wait is over then. So the hold is read together with the wait, and it is
//! the right one as long as that wait is in force. If the task has gone on, the
//! last reading finds another wait or none, and the search starts again: a
//! hold that has ended never stops the program. If a hold begins during the
//! search, the task was running, which counts as a way out. Its next wait
//! searches by itself, so no cycle is missed.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::fmt;

use super::{Join, Source, links};
use crate::sync::actor::{ActorId, Mailbox, Request, TaskId, WaiterHandle, scheduler_hooks};
use crate::sync::bridge::ScopeId;
use crate::sync::diagnostics::{MutexWait, global_lock_diagnostics};
use crate::sync::hold::reaches;

/// The parts of the turn registry that a search reads. Its lock is held.
#[derive(Clone, Copy)]
pub(super) struct Actors<'a> {
    pub(super) queued: &'a HashMap<ActorId, Mailbox>,
    pub(super) requests: &'a HashMap<TaskId, (ActorId, Request)>,
}

impl Actors<'_> {
    fn wait(&self, task: TaskId) -> Option<Wait> {
        let &(actor, request) = self.requests.get(&task)?;
        let mailbox = self.queued.get(&actor)?;
        Some(Wait::Actor {
            actor,
            request,
            owner: mailbox.owner,
            admitted: mailbox.admitted.contains(&request),
        })
    }
}

#[derive(Clone)]
enum Wait {
    Actor {
        actor: ActorId,
        request: Request,
        owner: Request,
        admitted: bool,
    },
    Children(Join),
    Mutex(MutexWait),
}

impl Wait {
    fn waiter(&self) -> WaiterHandle {
        match self {
            Self::Actor { request, .. } => request.waiter,
            Self::Children(join) => join.waiter,
            Self::Mutex(lock) => WaiterHandle {
                task_id: lock.wait.task_id,
                generation: lock.wait.generation,
            },
        }
    }

    /// The task cannot continue before all of these have moved on.
    fn needs(&self) -> Vec<TaskId> {
        match self {
            Self::Actor { owner, .. } => vec![owner.waiter.task_id],
            Self::Children(join) => join.children.clone(),
            Self::Mutex(lock) => vec![lock.owner.task],
        }
    }

    fn is_same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Actor { owner: a, .. }, Self::Actor { owner: b, .. }) => {
                self.waiter() == other.waiter() && a.waiter == b.waiter
            }
            (Self::Children(_), Self::Children(_)) => self.waiter() == other.waiter(),
            (Self::Mutex(a), Self::Mutex(b)) => a.is_same(b),
            _ => false,
        }
    }
}

impl fmt::Display for Wait {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Actor {
                actor,
                request,
                owner,
                admitted,
            } => {
                let kind = if *admitted {
                    "turn"
                } else {
                    "mailbox admission"
                };
                write!(
                    f,
                    "actor {actor:#x} {kind} at {} (held at {})",
                    request.site, owner.site
                )
            }
            Self::Children(join) => {
                let kind = if join.drain { "drain" } else { "join" };
                write!(f, "scope {} child {kind}", join.scope.0)
            }
            Self::Mutex(lock) => write!(
                f,
                "mutex {} at {} (held at {})",
                lock.mutex_id, lock.wait.site, lock.owner.site
            ),
        }
    }
}

/// Most waits end at a running task after one or two steps. Follow them while
/// each task waits for only one other, which needs no memory. Returns false
/// if `start` leads to a running task. True means that a full walk must decide.
pub(super) fn may_lead_to_cycle(start: TaskId, first: TaskId) -> bool {
    const STEPS: usize = 8;
    let mut task = first;
    for _ in 0..STEPS {
        if task == start {
            return true;
        }
        let join = links(task)
            .joins
            .get(&task)
            .map(|join| match join.children[..] {
                [child] => Some(child),
                _ => None,
            });
        task = match join {
            Some(Some(child)) => child,
            Some(None) => return true,
            None => match global_lock_diagnostics().mutex_owner(task) {
                Some(owner) => owner,
                None => return false,
            },
        };
    }
    true
}

/// Whether this new wait leads into a cycle, by the waits as they are now.
/// The last task to close a cycle meets every other wait of that cycle here.
/// Most walks end at a running task after one or two steps.
pub(super) fn leads_to_cycle(actors: Option<Actors<'_>>, start: TaskId) -> bool {
    Stuck::default().check(start, |task| {
        if let Some(wait) = actors.and_then(|actors| actors.wait(task)) {
            return wait.needs();
        }
        let join = links(task).joins.get(&task).map(|j| j.children.clone());
        join.unwrap_or_else(|| {
            let owner = global_lock_diagnostics().mutex_owner(task);
            owner.into_iter().collect()
        })
    })
}

/// A cycle, and what the search needs to decide about it.
pub(super) struct Cycle {
    pub(super) tasks: Vec<TaskId>,
    pub(super) report: Vec<String>,
    /// Something can still cancel one of the tasks.
    pub(super) way_out: bool,
    /// The owners of children that may do so.
    pub(super) owners: Vec<TaskId>,
    /// A wait has changed during the search.
    pub(super) changed: bool,
}

struct Node {
    wait: Option<Wait>,
    /// The newest limit or other boundary around the task.
    boundary: Option<ScopeId>,
    /// The hold that the task waits in.
    hold: Option<ScopeId>,
}

impl Node {
    fn interruptible(&self) -> bool {
        self.boundary.is_some_and(|began| reaches(began, self.hold))
    }
}

/// A task that could end the cycle or that the cycle depends on.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Visit {
    task: TaskId,
    /// Asked for a child that began before the hold of this task. The hold
    /// does not protect that child.
    past_hold: bool,
}

impl Visit {
    fn to(task: TaskId) -> Self {
        Self {
            task,
            past_hold: false,
        }
    }
}

/// One reading of the tasks around a cycle.
pub(super) struct Search<'a> {
    actors: Actors<'a>,
    nodes: HashMap<TaskId, Node>,
    sources: HashMap<TaskId, HashMap<Source, Option<TaskId>>>,
    stuck: Stuck,
}

impl<'a> Search<'a> {
    pub(super) fn new(actors: Actors<'a>) -> Self {
        Self {
            actors,
            nodes: HashMap::new(),
            sources: HashMap::new(),
            stuck: Stuck::default(),
        }
    }

    /// The cycle that contains the wait of `start`, if there is one.
    pub(super) fn run(mut self, start: TaskId) -> Option<Cycle> {
        let tasks = self.cycle(start)?;
        let mut visited = HashSet::new();
        let way_out = !self.is_final(&tasks, &mut visited);
        // One way out is enough. Then only the cycle itself has to be real.
        if way_out {
            visited = tasks.iter().copied().collect();
        }
        let changed = !visited.iter().all(|task| self.is_current(*task));
        let report = self.report(&tasks);
        let owners = self.sources.into_iter();
        let owners = owners.filter(|(_, sources)| !sources.is_empty());
        Some(Cycle {
            tasks,
            report,
            way_out,
            owners: owners.map(|(owner, _)| owner).collect(),
            changed,
        })
    }

    /// Read the wait first. The task cannot have entered a timeout since.
    fn read(&self, task: TaskId) -> Node {
        let wait = self
            .actors
            .wait(task)
            .or_else(|| global_lock_diagnostics().mutex_wait(task).map(Wait::Mutex));
        let links = links(task);
        let wait = wait.or_else(|| links.joins.get(&task).cloned().map(Wait::Children));
        let boundary = links.interruptible.get(&task).copied();
        drop(links);
        // A task that was woken or cancelled no longer waits. The answer has
        // the hold of this very wait.
        let pending = wait
            .as_ref()
            .and_then(|wait| scheduler_hooks().pending_wait(wait.waiter()));
        Node {
            wait: wait.filter(|_| pending.is_some()),
            boundary,
            hold: pending.and_then(|pending| pending.hold),
        }
    }

    fn node(&mut self, task: TaskId) -> &Node {
        if !self.nodes.contains_key(&task) {
            let node = self.read(task);
            self.nodes.insert(task, node);
        }
        &self.nodes[&task]
    }

    fn needs(&mut self, task: TaskId) -> Vec<TaskId> {
        let wait = &self.node(task).wait;
        wait.as_ref().map(Wait::needs).unwrap_or_default()
    }

    /// Who the task depends on, unless something else can end its wait.
    fn must_wait_for(&mut self, task: TaskId) -> Vec<TaskId> {
        if self.node(task).interruptible() {
            return Vec::new();
        }
        self.needs(task)
    }

    fn is_stuck(&mut self, task: TaskId) -> bool {
        let mut stuck = std::mem::take(&mut self.stuck);
        let answer = stuck.check(task, |task| self.must_wait_for(task));
        self.stuck = stuck;
        answer
    }

    fn sources(&mut self, owner: TaskId) -> Vec<(ScopeId, Option<TaskId>)> {
        let found = self
            .sources
            .entry(owner)
            .or_insert_with(|| links(owner).sources_of(owner));
        let found = found.iter();
        found
            .map(|(source, child)| (source.scope, *child))
            .collect()
    }

    fn is_current(&self, task: TaskId) -> bool {
        let now = self.read(task);
        let node = self.nodes.get(&task).is_none_or(|before| {
            before.boundary == now.boundary
                && before.hold == now.hold
                && match (&before.wait, &now.wait) {
                    (Some(before), Some(now)) => before.is_same(now),
                    (None, None) => true,
                    _ => false,
                }
        });
        node && self
            .sources
            .get(&task)
            .is_none_or(|before| *before == links(task).sources_of(task))
    }

    /// The tasks from `start` back to `start`, each waiting for the next.
    fn cycle(&mut self, start: TaskId) -> Option<Vec<TaskId>> {
        let mut stack = vec![start];
        let mut from = HashMap::new();
        while let Some(task) = stack.pop() {
            for next in self.needs(task) {
                if next == start {
                    let mut cycle = vec![task];
                    let mut at = task;
                    while at != start {
                        at = *from.get(&at)?;
                        cycle.push(at);
                    }
                    cycle.reverse();
                    return Some(cycle);
                }
                if let Entry::Vacant(entry) = from.entry(next) {
                    entry.insert(task);
                    stack.push(next);
                }
            }
        }
        None
    }

    /// Whether no task is left that could cancel one of these. A stuck task
    /// may depend on another cycle, which must be final as well.
    fn is_final(&mut self, cycle: &[TaskId], visited: &mut HashSet<TaskId>) -> bool {
        let mut stack: Vec<Visit> = cycle.iter().copied().map(Visit::to).collect();
        let mut seen = HashSet::new();
        while let Some(visit) = stack.pop() {
            let task = visit.task;
            if !seen.insert(visit) {
                continue;
            }
            visited.insert(task);
            if !self.is_stuck(task) {
                return false;
            }
            let mut hold = self.node(task).hold;
            if visit.past_hold {
                hold = None;
                // A limit around the hold does not free this task, but its child.
                if self.node(task).boundary.is_some() {
                    return false;
                }
            }
            let parent = links(task).parents.get(&task).copied();
            if let Some(parent) = parent.filter(|_| hold.is_none()) {
                stack.push(Visit {
                    task: parent.task,
                    past_hold: !reaches(parent.scope, self.node(parent.task).hold),
                });
            }
            for next in self.needs(task) {
                if self.is_stuck(next) {
                    stack.push(Visit::to(next));
                }
            }
            for (scope, source) in self.sources(task) {
                if !reaches(scope, hold) {
                    continue;
                }
                // A child without a task has not started. It still can.
                let Some(child) = source else {
                    return false;
                };
                stack.push(Visit::to(child));
            }
        }
        true
    }

    fn report(&self, cycle: &[TaskId]) -> Vec<String> {
        let next = cycle.iter().cycle().skip(1);
        let lines = cycle.iter().zip(next).filter_map(|(task, next)| {
            let wait = self.nodes.get(task)?.wait.as_ref()?;
            Some(format!(
                "task {} waiting for {wait} -> task {}",
                task.0, next.0
            ))
        });
        lines.collect()
    }
}

/// A task is stuck if it is in a cycle or waits for a stuck task. The answers
/// are kept, because the ancestors of a cycle share most of their waits.
#[derive(Default)]
struct Stuck(HashMap<TaskId, State>);

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    /// On the current path. Meeting it again closes a cycle.
    Open,
    Stuck,
    Free,
}

struct Step {
    task: TaskId,
    left: Vec<TaskId>,
    state: State,
}

impl Stuck {
    /// Chains of waits can be long, so this does not recurse.
    fn check(&mut self, start: TaskId, mut needs: impl FnMut(TaskId) -> Vec<TaskId>) -> bool {
        let mut path = Vec::new();
        let mut enter = Some(start);
        loop {
            if let Some(task) = enter.take()
                && !self.0.contains_key(&task)
            {
                self.0.insert(task, State::Open);
                path.push(Step {
                    task,
                    left: needs(task),
                    state: State::Free,
                });
            }
            let Some(step) = path.last_mut() else {
                return self.0.get(&start) == Some(&State::Stuck);
            };
            // Look at the last one again after a visit, for its answer.
            match step.left.last().map(|next| (*next, self.0.get(next))) {
                Some((next, None)) => enter = Some(next),
                Some((_, Some(state))) => {
                    if *state != State::Free {
                        step.state = State::Stuck;
                    }
                    step.left.pop();
                }
                None => {
                    self.0.insert(step.task, step.state);
                    path.pop();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stuck_tasks_match_reachability_on_all_three_task_graphs() {
        // Independent transitive-closure oracle. Include self-waits, two
        // disjoint cycles and parents with both a free and a stuck child.
        for mask in 0..512 {
            let mut reaches = [[false; 3]; 3];
            for (from, row) in reaches.iter_mut().enumerate() {
                for (to, edge) in row.iter_mut().enumerate() {
                    *edge = mask & (1 << (3 * from + to)) != 0;
                }
            }
            let edges = reaches;
            for via in 0..3 {
                for from in 0..3 {
                    for to in 0..3 {
                        reaches[from][to] |= reaches[from][via] && reaches[via][to];
                    }
                }
            }
            // The kept answers must not depend on which task was asked first.
            for first in 0..3 {
                let mut stuck = Stuck::default();
                for from in (0..3).map(|n| (first + n) % 3) {
                    let expected = (0..3).any(|to| reaches[from][to] && reaches[to][to]);
                    let found = stuck.check(TaskId(from as u64), |task| {
                        let row = edges[task.0 as usize];
                        (0..3).filter(|to| row[*to as usize]).map(TaskId).collect()
                    });
                    assert_eq!(found, expected, "{mask:#b} from {from}, first {first}");
                }
            }
        }
    }

    #[test]
    fn a_long_chain_of_waits_needs_no_stack() {
        let mut stuck = Stuck::default();
        // Miri would take more than an hour for the long chain.
        let last = TaskId(if cfg!(miri) { 500 } else { 200_000 });
        assert!(!stuck.check(TaskId(0), |task| {
            (task != last)
                .then(|| TaskId(task.0 + 1))
                .into_iter()
                .collect()
        }));
    }
}
