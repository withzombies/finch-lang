//! Metadata on the uncontended actor path.
//!
//! An owner slot stays occupied across the entire turn, including suspension
//! and transfer to another caller. Contention moves the request into the wait
//! graph once. It stays there until the actor becomes idle again.
//!
//! Lock order on entry is owner shard, then task shard OR wait graph. Exit
//! drops the task shard before touching the owner. No code holding the wait
//! graph acquires a shard. The collector can hold all owner shards in index
//! order while it checks and detaches idle graphs.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::{LazyLock, Mutex, MutexGuard};

use super::{ActorId, Request, TaskId};

pub(crate) const SHARDS: usize = 64;

// Mix the high bits as well. Heap addresses are aligned and many actors have
// the same allocation size. Consecutive task IDs must spread out too.
pub(crate) fn shard_of(key: u64, shards: usize) -> usize {
    (key.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> (64 - shards.ilog2())) as usize
}

fn shard(key: u64) -> usize {
    shard_of(key, SHARDS)
}

#[repr(align(128))]
pub(crate) struct Shard<T>(LazyLock<Mutex<T>>);

impl<T: Default> Shard<T> {
    pub(crate) const fn new() -> Self {
        Self(LazyLock::new(Mutex::default))
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, T> {
        self.0.lock().unwrap_or_else(|err| err.into_inner())
    }
}

pub(crate) enum Owner {
    Immediate(Request),
    Queued,
}

impl Owner {
    /// The first contender transfers the existing turn to a mailbox. Later
    /// callers must keep that mailbox, including any outstanding requests.
    pub(crate) fn begin_queue(&mut self) -> Option<Request> {
        let Self::Immediate(owner) = *self else {
            return None;
        };
        *self = Self::Queued;
        Some(owner)
    }
}

type Owners = HashMap<ActorId, Owner>;

// Initialize each bucket in place on first use. Building either full
// array by value can exhaust a small green stack in an unoptimized build.
static OWNERS: [Shard<Owners>; SHARDS] = [const { Shard::new() }; SHARDS];
static TASKS: [Shard<Frames>; SHARDS] = [const { Shard::new() }; SHARDS];

pub(super) fn owners(actor: ActorId) -> MutexGuard<'static, Owners> {
    OWNERS[shard(actor as u64)].lock()
}

pub(super) fn frames(task: TaskId) -> MutexGuard<'static, Frames> {
    TASKS[shard(task.0)].lock()
}

/// Tells `inspect` which actors have no turn. A turn begins only with an entry
/// in one of these shards. All of them stay locked until `inspect` returns, so
/// an idle actor stays idle and nobody changes its fields. The collector
/// relies on this in `visit_edges`.
pub(crate) fn with_idle_actors<R>(inspect: impl FnOnce(&dyn Fn(ActorId) -> bool) -> R) -> R {
    let guards = OWNERS.each_ref().map(Shard::lock);
    inspect(&|id| !guards[shard(id as u64)].contains_key(&id))
}

// A task can move to another worker. Only the top frame gives permission to
// re-enter an actor. An inline child temporarily hides it with a None frame.
#[derive(Default)]
pub(super) struct Frames(HashMap<TaskId, Stack>);

pub(crate) struct Stack {
    pub(crate) top: Option<ActorId>,
    parents: Vec<Option<ActorId>>,
}

impl Stack {
    pub(crate) fn new(top: Option<ActorId>) -> Self {
        // One turn needs no allocation for parents.
        Self {
            top,
            parents: Vec::new(),
        }
    }

    pub(crate) fn push(&mut self, frame: Option<ActorId>) {
        self.parents.push(self.top);
        self.top = frame;
    }

    /// Only the outermost exit removes this task from the table. Restoring
    /// the inline child mask (None) still leaves a live frame.
    pub(crate) fn restore(&mut self) -> bool {
        let Some(parent) = self.parents.pop() else {
            return false;
        };
        self.top = parent;
        true
    }
}

impl Frames {
    pub(super) fn current(&self, task: TaskId) -> Option<ActorId> {
        self.0.get(&task)?.top
    }

    pub(super) fn push(&mut self, task: TaskId, frame: Option<ActorId>) {
        self.0
            .entry(task)
            .and_modify(|stack| stack.push(frame))
            .or_insert_with(|| Stack::new(frame));
    }

    pub(super) fn pop(&mut self, task: TaskId, frame: Option<ActorId>) -> Option<ActorId> {
        if let Entry::Occupied(mut e) = self.0.entry(task)
            && e.get().top == frame
        {
            if e.get_mut().restore() {
                return e.get().top;
            }
            e.remove();
            return None;
        }
        crate::trap::actor_invariant("unbalanced turn or inline-child frame")
    }
}
