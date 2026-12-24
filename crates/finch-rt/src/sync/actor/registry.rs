//! Metadata on the uncontended actor path.
//!
//! An owner slot stays occupied across the entire turn, including suspension
//! and transfer to another caller. Contention moves the request into the wait
//! graph once. It stays there until the actor becomes idle again.
//!
//! Lock order on entry is owner shard, then task shard OR wait graph. Exit
//! drops the task shard before touching the owner. No code holding the wait
//! graph acquires a shard. The search for unreachable actors holds its desk
//! while it takes one shard. A task goes to the desk only without a shard.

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

const _: () = assert!(align_of::<Shard<()>>() == finch_abi::CACHE_LINE_BYTES);

impl<T: Default> Shard<T> {
    pub(crate) const fn new() -> Self {
        Self(LazyLock::new(Mutex::default))
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, T> {
        self.0.lock().unwrap_or_else(|err| err.into_inner())
    }
}

pub(crate) enum Owner {
    /// Nobody has a turn. The search for unreachable actors reads the fields.
    /// The next caller has to report before it uses them.
    Noted,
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

/// Leaves a note on an actor that has no turn. A turn begins only with an
/// entry in this table, so the next caller finds the note and reports before
/// it changes a field. Returns false for an actor that has a turn.
pub(crate) fn note_if_idle(actor: ActorId) -> bool {
    matches!(
        owners(actor).entry(actor).or_insert(Owner::Noted),
        Owner::Noted
    )
}

/// Takes the note away if no caller has.
pub(crate) fn forget_note(actor: ActorId) {
    if let Entry::Occupied(entry) = owners(actor).entry(actor)
        && matches!(entry.get(), Owner::Noted)
    {
        entry.remove();
    }
}

/// Gives an actor a turn that belongs to no task.
#[cfg(all(feature = "kani-check", not(kani)))]
pub(crate) fn hold_turn(actor: ActorId) -> impl Drop {
    struct Turn(ActorId);
    impl Drop for Turn {
        fn drop(&mut self) {
            owners(self.0).remove(&self.0);
        }
    }
    owners(actor).insert(actor, Owner::Queued);
    Turn(actor)
}

#[cfg(test)]
pub(crate) fn is_idle(actor: ActorId) -> bool {
    matches!(owners(actor).get(&actor), None | Some(Owner::Noted))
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
    /// Every actor whose turn the task has, once for each entry.
    pub(super) fn all(&self, task: TaskId) -> Vec<ActorId> {
        self.0.get(&task).map_or_else(Vec::new, |stack| {
            let parents = stack.parents.iter().copied();
            parents.chain([stack.top]).flatten().collect()
        })
    }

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
