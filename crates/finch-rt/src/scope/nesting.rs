//! Count how deeply tasks are nested and warn once when it looks endless.
//!
//! A chain of tasks can use all memory while each stack stays small, so the
//! stack limit never applies. Finch does not limit tasks. This warning names
//! the line that keeps starting them. A child on its parent's stack counts
//! as a level too, since the same recursion moves between both forms.

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::sched::worker::read_current_task;

/// Far beyond ordinary programs, and usually below 2 GiB of waiting parents.
pub(crate) const DEEP: u32 = 100_000;

static WARNED: AtomicBool = AtomicBool::new(false);

/// The next level, and whether starting a task there deserves the warning.
#[cfg_attr(kani, kani::ensures(|out: &(u32, bool)| {
    let next = u64::from(parent) + 1;
    u64::from(out.0) == next.min(u64::from(u32::MAX))
        && out.1 == (next >= u64::from(DEEP) && !warned)
}))]
pub(crate) fn step(parent: u32, warned: bool) -> (u32, bool) {
    let next = parent.saturating_add(1);
    (next, next >= DEEP && !warned)
}

/// The level of a task started here. A task without a parent is at zero.
pub(crate) fn below_current() -> u32 {
    read_current_task(|task| step(task.nesting.load(Ordering::Relaxed), true).0).unwrap_or(0)
}

/// Only the task itself changes its level, so the order does not matter.
pub(crate) fn enter_inline() {
    read_current_task(|task| {
        let (level, _) = step(task.nesting.load(Ordering::Relaxed), true);
        task.nesting.store(level, Ordering::Relaxed);
    });
}

pub(crate) fn exit_inline() {
    read_current_task(|task| {
        let level = task.nesting.load(Ordering::Relaxed);
        task.nesting
            .store(level.saturating_sub(1), Ordering::Relaxed);
    });
}

/// Call before queueing a child, while its parent is the current task.
pub(super) fn check() {
    let Some(level) = read_current_task(|task| task.nesting.load(Ordering::Relaxed)) else {
        return;
    };
    let warned = WARNED.load(Ordering::Relaxed);
    if step(level, warned).1 && !WARNED.swap(true, Ordering::Relaxed) {
        warn();
    }
}

/// The program continues. A failed write must not stop it either.
#[cold]
#[inline(never)]
fn warn() {
    let mut error = std::io::stderr().lock();
    let _ = write!(
        error,
        "finch runtime warning: tasks are nested {DEEP} deep, probably endless recursion, in a task started"
    );
    if let Some(caller) = crate::sched::callers::caller() {
        let _ = error.write_all(caller.line().text());
    }
    let _ = error.write_all(b"\n");
}
