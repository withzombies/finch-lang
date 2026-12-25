//! Finds groups of shared objects that nobody can reach any more. They refer to
//! each other through actors and mutexes, with the classes, collections and
//! closures between them. The caller's stack keeps an actor alive while a call
//! is queued, running, suspended or returning a reply, and a mutex while a
//! task has it or waits for it.
//!
//! [`roots`] has the table where a search begins, and why it may read what it
//! finds there.
//!
//! [`search`] describes the steps. No task waits for a whole search: it works
//! in short pieces next to the program. No worker does all of it at once
//! either: it stops after about a millisecond and goes on at a later safe
//! point, on any worker. Teardown comes last, outside of the
//! search, and a large one goes on in a task of its own. It runs the outgoing
//! releases. The claims reserved before prevent a recursive destruction inside
//! the group, in any order. No user hook runs while the search holds anything.

pub(crate) mod desk;
pub(crate) mod gate;
pub(crate) mod graph;
pub(crate) mod pace;
pub(crate) mod roots;
pub(crate) mod search;

use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{OnceLock, TryLockError};
use std::time::Instant;

// Kani cannot follow the locks of the system.
#[cfg(kani)]
use crate::kani_proofs::weak::{StateGuard as MutexGuard, StateLock as Mutex};
#[cfg(not(kani))]
use std::sync::{Mutex, MutexGuard};

use finch_abi::{MAX_STRONG_COUNT, ObjHeader};

use super::retire::{Retired, Teardown, release_group, retire};
use crate::sched::worker::{
    current_task_must_end, request_own_yield, with_current_worker, yield_current_task,
};
use crate::sync::actor::is_waited_for;
use crate::sync::bridge::{Seat, TaskId, scheduler_hooks};
use crate::sync::global_lock_diagnostics;
pub(crate) use desk::report_note;
pub(crate) use gate::{retain_guard, retain_guard_if_enabled};
use search::Search;

type Object = *mut ObjHeader;

/// Whether the claims from inside the graph explain the whole count. A
/// mismatch in either direction leaves the node alive. Never overflow when
/// reserving teardown.
#[cfg_attr(kani, kani::ensures(|yes: &bool| *yes == crate::kani_proofs::actor_edges::balanced(word, incoming)))]
pub(crate) fn exclusively_internal(word: isize, incoming: usize) -> bool {
    word != 0 && incoming < MAX_STRONG_COUNT && word.unsigned_abs() == incoming
}

/// The automatic searches may use one hundredth of the running time.
const SHARE: u64 = 100;

/// Up to ten milliseconds of searching may run ahead of that share. A small
/// program then frees its actors as soon as it loses them, even if the system
/// pauses the thread during a search.
const AHEAD_NS: u64 = 10_000_000 * SHARE;

/// When the searches so far are paid for, in nanoseconds since [`now_ns`]
/// first ran.
static PAID_AT: AtomicU64 = AtomicU64::new(0);

/// Whether an automatic search may start.
pub(crate) fn may_search(paid_at: u64, now: u64) -> bool {
    paid_at <= now.saturating_add(AHEAD_NS)
}

/// When a search that ended at `now` and took `cost` is paid for.
pub(crate) fn paid_after(paid_at: u64, now: u64, cost: u64) -> u64 {
    paid_at.max(now).saturating_add(cost.saturating_mul(SHARE))
}

pub(crate) fn now_ns() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    u64::try_from(START.get_or_init(Instant::now).elapsed().as_nanos()).unwrap_or(u64::MAX)
}

/// What one stop at a safe point may take. The worker runs no task meanwhile.
const SLICE_NS: u64 = 1_000_000;

/// The right to search, and the search that waits for its next slice.
///
/// Nothing is locked between two slices, and the notes stay. A task that takes
/// one away reports without waiting. Any thread can go on with the search.
static SEARCH: Mutex<Option<Box<Search>>> = Mutex::new(None);

/// What a safe point has to know without the lock. An old value only makes it
/// come once too often or go on a little later.
static WAITING: AtomicU8 = AtomicU8::new(NOTHING);
const NOTHING: u8 = 0;
/// A search goes on when the time for it is paid.
const PAUSED: u8 = 1;
/// Tasks report references, or ask before they use a weak one. This should be
/// over soon, so it does not wait for the limit on time.
const URGENT: u8 = 2;

fn try_search() -> Option<MutexGuard<'static, Option<Box<Search>>>> {
    match SEARCH.try_lock() {
        Ok(search) => Some(search),
        Err(TryLockError::Poisoned(error)) => Some(error.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    }
}

/// Keeps other searches away from a test. Only one may announce itself.
#[cfg(any(test, feature = "kani-check"))]
pub(crate) fn scan() -> MutexGuard<'static, Option<Box<Search>>> {
    let mut right = SEARCH.lock().unwrap_or_else(|e| e.into_inner());
    let retired = abandon(&mut right);
    WAITING.store(NOTHING, Ordering::Relaxed);
    // The tests have no cleanup that searches.
    release(retired);
    right
}

/// Ends the search that waits, if there is one. A group that is declared dead
/// already has to be detached first.
fn abandon(right: &mut Option<Box<Search>>) -> Vec<Retired> {
    right.take().map_or_else(Vec::new, |mut search| {
        while search.has_decided() && search.step() {}
        search.finish()
    })
}

#[cfg(test)]
thread_local! {
    /// The slices of this thread. Tasks of other tests search at the same time.
    static SLICES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
#[cfg(test)]
static SEARCHES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Goes on with the search, or begins one, for this long. Returns the dead
/// group as soon as the search does not need it any more.
fn slice(right: &mut Option<Box<Search>>, nanos: u64) -> Vec<Retired> {
    slice_until(right, nanos, || false)
}

/// [`slice`], which also ends after the piece in which `stop` becomes true.
fn slice_until(
    right: &mut Option<Box<Search>>,
    nanos: u64,
    stop: impl Fn() -> bool,
) -> Vec<Retired> {
    #[cfg(test)]
    SLICES.set(SLICES.get() + 1);
    let start = now_ns();
    let search = right.get_or_insert_with(|| Box::new(Search::everything()));
    while search.step() {
        pace::count_step();
        if search.is_refused() || now_ns().saturating_sub(start) >= nanos || stop() {
            let waiting = if search.is_announced() {
                URGENT
            } else {
                PAUSED
            };
            WAITING.store(waiting, Ordering::Relaxed);
            return search.take_retired();
        }
    }
    WAITING.store(NOTHING, Ordering::Relaxed);
    #[cfg(test)]
    SEARCHES.fetch_add(1, Ordering::Relaxed);
    right.take().map_or_else(Vec::new, |search| search.finish())
}

/// The search at an ordinary safe point, such as a yield, the end of a task or
/// the transfer of a value to another one. It reads everything that idle
/// actors can reach, a slice at a time. Programs reach such points all the
/// time, so its cost must not depend on how often they do.
pub(crate) fn collect_sometimes() -> usize {
    let waiting = WAITING.load(Ordering::Relaxed);
    if waiting == NOTHING && !roots::any() {
        return 0;
    }
    let start = now_ns();
    if waiting != URGENT && !may_search(PAID_AT.load(Ordering::Relaxed), start) {
        return 0;
    }
    let Some(mut right) = try_search() else {
        return 0;
    };
    // This may run in a task that owns a mutex or has a turn.
    let turn = Turn::begin();
    if turn.is_hurried() && waiting != URGENT {
        return 0;
    }
    let retired = slice_until(&mut right, SLICE_NS, || turn.is_hurried());
    drop(right);
    // Both share one slice.
    let left = SLICE_NS.saturating_sub(now_ns().saturating_sub(start));
    let reclaimed = release_in_slices(retired, left);
    let now = now_ns();
    let _ = PAID_AT.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |paid_at| {
        Some(paid_after(paid_at, now, now.saturating_sub(start)))
    });
    reclaimed
}

/// The task that searches at the moment, or 0. A task that has to wait for a
/// mutex or an actor of this one takes it away, and the slice ends.
///
/// Both sides look after they have written. The one that waits enters its wait
/// in a table, under a lock, and then looks here. The one that searches writes
/// here and then looks through that table. So at least one of them sees the
/// other. An owner needs no list of its mutexes for that.
///
/// There is one search, but a second task can begin a slice while the first one
/// still frees what it found. It takes the word over. The first one then ends
/// its slice as if somebody waited for it, so nobody has to tell it any more.
static SEARCHING: AtomicU64 = AtomicU64::new(0);

/// The caller waits for a mutex or an actor of `owner`, and has entered this
/// in the table of waits.
pub(crate) fn hurry(owner: TaskId) {
    if SEARCHING.load(Ordering::Relaxed) == owner.0 {
        let _ = SEARCHING.compare_exchange(owner.0, 0, Ordering::Relaxed, Ordering::Relaxed);
    }
}

/// Whether a task waits for a mutex or an actor of this one.
fn somebody_waits_for(task: TaskId) -> bool {
    global_lock_diagnostics().is_waited_for(task) || is_waited_for(task)
}

/// The running task searches or frees a group for a while.
struct Turn(TaskId);

impl Turn {
    fn begin() -> Self {
        let me = scheduler_hooks().current_task_id();
        SEARCHING.store(me.0, Ordering::Relaxed);
        if somebody_waits_for(me) {
            hurry(me);
        }
        Self(me)
    }

    /// Whether a task waits for this one.
    fn is_hurried(&self) -> bool {
        SEARCHING.load(Ordering::Relaxed) != self.0.0
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        hurry(self.0);
    }
}

/// A task that makes dead groups faster than the hundredth can find them would
/// use memory without end. So a task that adds roots above the limit pays for
/// them with a slice of the search, at its next safe point.
pub(crate) fn owe_search() {
    roots::owe();
    request_own_yield();
}

/// Pays for what this task has added. It waits until the steps are done for all
/// payments up to its own, and does them itself if no other task is at it.
///
/// * It counts steps and not time. A thread that the system has paused does no
///   work, and neither do those that wait for it. So the search keeps up with
///   the program on every machine.
/// * It works in slices, and other tasks run in between.
/// * A task that is cancelled or whose time is over stops after the current
///   step.
/// * While another task waits for a mutex or an actor of this one, it pays
///   later. With twice as many roots as the limit allows it cannot put that off
///   any more, because it could do so for ever.
pub(crate) fn pay_for_roots() {
    if !roots::take_debt() || roots::excess() == 0 {
        return;
    }
    let me = scheduler_hooks().current_task_id();
    if roots::excess() < 2 && somebody_waits_for(me) {
        roots::owe();
        return;
    }
    let target = pace::add_payment();
    while !pace::has_reached(target) && !current_task_must_end() {
        match roots::excess() {
            0 => {
                pace::forgive();
                return;
            }
            1 if somebody_waits_for(me) => {
                roots::owe();
                return;
            }
            _ => {}
        }
        // Only one task searches at a time. If the roots that are too many are
        // dead already, a new search would find nothing. The task that frees
        // them does the steps. But a search that has begun may still hold them.
        let is_useful = WAITING.load(Ordering::Relaxed) != NOTHING || roots::is_table_full();
        if is_useful && let Some(mut right) = try_search() {
            let turn = Turn::begin();
            let start = now_ns();
            let retired = slice_until(&mut right, SLICE_NS, || {
                pace::has_reached(target)
                    || current_task_must_end()
                    || turn.is_hurried() && roots::excess() < 2
            });
            drop(right);
            let left = SLICE_NS.saturating_sub(now_ns().saturating_sub(start));
            release_in_slices(retired, if turn.is_hurried() { 0 } else { left });
        }
        if !pace::has_reached(target) {
            yield_current_task();
        }
    }
}

/// Search now, in one go. Concurrent collectors never wait for one another.
pub(crate) fn collect() -> usize {
    if WAITING.load(Ordering::Relaxed) == NOTHING && !roots::any() {
        return 0;
    }
    let Some(mut right) = try_search() else {
        return 0;
    };
    let retired = search_all(&mut right);
    drop(right);
    release(retired)
}

/// A whole search that begins now.
fn search_all(right: &mut Option<Box<Search>>) -> Vec<Retired> {
    // The one that waits may have missed what the caller has just let go.
    let mut retired = abandon(right);
    loop {
        retired.append(&mut slice(right, u64::MAX));
        if right.is_none() {
            return retired;
        }
        // A thread is inside a retain.
        std::thread::yield_now();
    }
}

pub(crate) fn release(retired: Vec<Retired>) -> usize {
    let reclaimed = retired.len();
    // SAFETY: No thread can use a retired object. User code runs only after
    // the search has ended, and without its lock.
    // KANI: proof_release_dead_group
    unsafe { release_group(retired) };
    reclaimed
}

/// Fields or objects to release before the next look at the clock.
const PIECE: usize = if cfg!(kani) { 2 } else { 64 };

/// Frees a dead group for this long. A task does the rest, a slice at a time,
/// and lets others run in between. If there are none, it goes on at once. The
/// program ends only after it, like after every task, so each `Drop` still runs.
fn release_in_slices(retired: Vec<Retired>, nanos: u64) -> usize {
    release_with(retired, nanos, SLICE_NS)
}

/// [`release_in_slices`], where that task has this long for each slice.
fn release_with(retired: Vec<Retired>, nanos: u64, later: u64) -> usize {
    if retired.is_empty() {
        return 0;
    }
    // Only a worker can start a task.
    if with_current_worker(|_, _| ()).is_none() {
        return release(retired);
    }
    let reclaimed = retired.len();
    let mut slice = slices(retired);
    if slice(nanos) {
        let rest = move |_| {
            while slice(later) {
                yield_current_task();
            }
        };
        scheduler_hooks().seat_child_task(Box::new(rest), Seat::Even);
    }
    reclaimed
}

/// Each call frees a part of the group for this long. It returns false once
/// nothing is left. The caller goes on until then.
pub(crate) fn slices(retired: Vec<Retired>) -> impl FnMut(u64) -> bool + Send {
    // SAFETY: As in `release`. The caller goes on to the end.
    // KANI: proof_release_in_slices
    let mut teardown = unsafe { Teardown::new(retired) };
    move |nanos| {
        let start = now_ns();
        while teardown.step(PIECE) {
            pace::count_step();
            if now_ns().saturating_sub(start) >= nanos {
                return true;
            }
        }
        false
    }
}

#[cfg(test)]
mod root_tests;
#[cfg(test)]
mod tests;
