//! Where the tasks of a test began, for the way to a failed check.
//!
//! When a child fails, its parent may have gone on, ended or moved to another
//! worker. Its stack no longer shows the start, and only the parent itself could
//! read it. So a task of a test notes how it got to a line that starts a child.
//! The note stands in the list of scoped values, see [`super::context`], which
//! the child gets anyway. An ordinary program has no notes. It only looks at a
//! flag that never changes. A look at the stack costs more than the start of a
//! small child, so a try whose report nobody reads notes only its case.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::context::Snapshot;
use crate::sched::callers::Walked;
use crate::sched::worker::read_current_task;

static KEEPS_WAYS: AtomicBool = AtomicBool::new(false);

fn keeps_ways() -> bool {
    KEEPS_WAYS.load(Ordering::Relaxed)
}

/// How the parent got to the start of a child, or the case itself.
pub(crate) struct Origin {
    /// The case that the child belongs to. No two cases of a process share it.
    pub(crate) case: u64,
    /// Return addresses, from the start up to where the parent began.
    pub(crate) calls: Walked,
}

/// A note in the list of a task. Its children inherit it.
#[derive(Clone)]
pub(crate) struct Note {
    pub(crate) origin: Arc<Origin>,
    /// The address of the parent's frame, if the child runs above it on the same
    /// stack, or zero. Nobody reads there. A walk ends when it gets to it.
    parent: usize,
    /// Otherwise the same task goes on, after a call through the runtime.
    pub(crate) is_start: bool,
}

impl Note {
    /// The note of a child with a stack of its own.
    pub(super) fn start(origin: Arc<Origin>) -> Self {
        Self {
            origin,
            parent: 0,
            is_start: true,
        }
    }
}

fn change(edit: impl FnOnce(&mut Snapshot)) {
    let change = |task: &crate::sched::Task| {
        let mut list = task.bindings.lock().unwrap_or_else(|e| e.into_inner());
        let before = list.clone();
        edit(&mut list);
        drop(list);
        before
    };
    // The last owner of a scoped value may run a hook, so not under the lock.
    drop(read_current_task(change));
}

fn push(note: Note) {
    change(|list| *list = list.noted(note));
}

fn pop() {
    change(|list| {
        if let Some(earlier) = list.before_note().cloned() {
            *list = earlier;
        }
    });
}

/// The current task runs the case `number` from now on. Other tasks belong to
/// it if they or a task above them began inside. The flag cannot change inside a
/// case, so each note that is pushed is popped.
pub(crate) fn begin_case(number: u64, keeps_ways: bool) {
    KEEPS_WAYS.store(keeps_ways, Ordering::Relaxed);
    push(Note::start(Arc::new(Origin {
        case: number,
        calls: Walked::default(),
    })));
}

pub(crate) fn end_case() {
    pop();
}

/// The notes of the current task and those above it. The last one is the case.
pub(crate) fn of_current_task() -> Vec<Note> {
    Snapshot::capture().notes().cloned().collect()
}

/// The case that the current task belongs to. Zero means none.
pub(crate) fn case_of_current_task() -> u64 {
    let list = Snapshot::capture();
    list.notes().next().map_or(0, |note| note.origin.case)
}

/// The frame that a walk up this stack must not enter, or zero. It belongs to
/// the parent of the task that runs here now.
pub(crate) fn frame_of_parent() -> usize {
    let list = Snapshot::capture();
    list.notes().next().map_or(0, |note| note.parent)
}

/// The way to here, and the innermost frame.
fn look() -> Option<(Arc<Origin>, usize)> {
    let (calls, frame) = Walked::here()?;
    let case = case_of_current_task();
    Some((Arc::new(Origin { case, calls }), frame))
}

/// Note the way to here for a child that starts now. `None` outside of a test,
/// and if no Finch code asked for the child. A task of the runtime that goes on
/// in a new one is such a case, and there the note of the first one stays.
pub(super) fn here() -> Option<Arc<Origin>> {
    keeps_ways().then(look).flatten().map(|(origin, _)| origin)
}

/// The child that began at `origin` runs on this new task.
pub(super) fn enter(origin: Arc<Origin>) {
    push(Note::start(origin));
}

/// Until it is dropped, the runtime runs Finch code on the stack of its caller.
/// A walk up from that code cannot pass the frames of the runtime.
pub(crate) struct Inside(bool);

impl Drop for Inside {
    fn drop(&mut self) {
        if self.0 {
            pop();
        }
    }
}

/// The current task calls Finch code through the runtime.
pub(super) fn inside_call() -> Inside {
    let is_noted = keeps_ways();
    if is_noted {
        push_inline(None, false);
    }
    Inside(is_noted)
}

/// A child runs on the stack of its parent, which called the runtime just now.
/// Without `origin` it also began here.
pub(crate) fn enter_inline(origin: Option<Arc<Origin>>) {
    if keeps_ways() {
        push_inline(origin, true);
    }
}

pub(crate) fn leave_inline() {
    if keeps_ways() {
        pop();
    }
}

fn push_inline(origin: Option<Arc<Origin>>, is_start: bool) {
    let (here, frame) = look().unzip();
    let nowhere = || {
        Arc::new(Origin {
            case: case_of_current_task(),
            calls: Walked::default(),
        })
    };
    push(Note {
        origin: origin.or(here).unwrap_or_else(nowhere),
        parent: frame.unwrap_or(0),
        is_start,
    });
}
