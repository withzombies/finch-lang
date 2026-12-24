//! Where tasks tell the search for unreachable actors what they do.
//!
//! The search reads and compares only while it holds the desk, and only for a
//! short time. It leaves notes on what it relies on: on an idle actor and a
//! free mutex that it reads, and on each actor in the table of actors. Who
//! calls the actor, locks the mutex or frees the actor takes the note away
//! and reports here, before it changes anything. The search looks at the
//! reports each time that it takes the desk. It then stops using the object
//! and all that it has found through it. So nothing that it reads can change
//! or go away under its hands, and a task waits for one short piece at most.
//!
//! Lock order: the desk, then a shard of the table of turns or the queue lock
//! of a mutex. A task reports only after it has left those.

use std::sync::PoisonError;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[cfg(kani)]
use crate::kani_proofs::weak::{StateGuard as MutexGuard, StateLock as Mutex};
#[cfg(not(kani))]
use std::sync::{Mutex, MutexGuard};

use super::gate::Set;

/// The answer to a report.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Answer {
    /// Nobody searches.
    Idle,
    /// The search will set the object aside.
    Noted,
    /// All members of the group are dead, except for some.
    Decided,
}

struct State {
    answer: Answer,
    /// What was reported since the search last looked. After the decision, the
    /// members that are alive.
    addresses: Set<usize>,
}

/// Kept in one object. See the comment above the gate about Kani.
#[repr(align(128))]
struct Desk {
    /// Whether a search is going on. Old notes cost one look at this.
    open: AtomicBool,
    /// The number of tasks that wait to report. The lock is not fair, and the
    /// search takes it again and again.
    waiting: AtomicUsize,
    state: Mutex<State>,
}

const _: () = assert!(align_of::<Desk>() == finch_abi::CACHE_LINE_BYTES);

static DESK: Desk = Desk {
    open: AtomicBool::new(false),
    waiting: AtomicUsize::new(0),
    state: Mutex::new(State {
        answer: Answer::Idle,
        addresses: Set::new(),
    }),
};

fn lock() -> MutexGuard<'static, State> {
    DESK.state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Reports that a task uses `obj`. Returns false if this is a member of the
/// group that was declared dead.
pub(crate) fn report(obj: usize) -> bool {
    let mut state = if let Ok(state) = DESK.state.try_lock() {
        state
    } else {
        DESK.waiting.fetch_add(1, Ordering::Relaxed);
        let state = lock();
        DESK.waiting.fetch_sub(1, Ordering::Relaxed);
        state
    };
    match state.answer {
        // The search is over. If this object was dead, its weak references
        // are gone.
        Answer::Idle => true,
        Answer::Noted => {
            state.addresses.insert(obj);
            true
        }
        Answer::Decided => state.addresses.contains(&obj),
    }
}

/// Changes the answer and starts with these addresses.
fn change(state: &mut State, answer: Answer, addresses: Set<usize>) {
    state.answer = answer;
    state.addresses = addresses;
}

/// A task has taken a note away, because it uses `obj` or frees it.
#[cold]
pub(crate) fn report_note(obj: usize) {
    // The lock around the note shows this task that the desk was opened. A
    // note can also be left over from an earlier search. If that has ended,
    // this task must still come after all that it read, because it may free
    // the object next. The answer is of no use here: this object may not
    // belong to the group, or the search itself frees it.
    if DESK.open.load(Ordering::Acquire) {
        report(obj);
    }
}

/// The desk is open from before the first note until the search has ended.
pub(crate) struct Session(());

impl Session {
    pub(crate) fn open() -> Self {
        change(&mut lock(), Answer::Noted, Set::default());
        // The lock around each note passes this on, so `Relaxed` would do. But
        // Miri of 2025-06 loses the order of the last closing for a task that
        // still reads that, if a relaxed store follows it.
        DESK.open.store(true, Ordering::Release);
        Self(())
    }

    /// Takes the desk. Before that, `keep` sets aside all that was reported.
    /// Until the result is dropped, nothing that the search still relies on
    /// changes. Returns nothing if `keep` could not do it all in one piece.
    pub(crate) fn listen(&self, mut keep: impl FnMut(Set<usize>) -> bool) -> Option<Quiet> {
        loop {
            // Kani has a single thread.
            while !cfg!(kani) && DESK.waiting.load(Ordering::Relaxed) > 0 {
                std::thread::yield_now();
            }
            let mut state = lock();
            if state.addresses.is_empty() {
                return Some(Quiet(state));
            }
            let reports = core::mem::take(&mut state.addresses);
            drop(state);
            if !keep(reports) {
                return None;
            }
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        DESK.open.store(false, Ordering::Release);
        change(&mut lock(), Answer::Idle, Set::default());
    }
}

/// The search holds the desk, and there is no report that it does not know.
pub(crate) struct Quiet(MutexGuard<'static, State>);

impl Quiet {
    /// Declares every member of the group dead that is not in `alive`.
    pub(crate) fn decide(mut self, alive: Set<usize>) {
        change(&mut self.0, Answer::Decided, alive);
    }
}

/// Whether the search has declared a member of the group dead.
#[cfg(test)]
pub(super) fn is_declared_dead(member: usize) -> bool {
    let state = lock();
    state.answer == Answer::Decided && !state.addresses.contains(&member)
}
