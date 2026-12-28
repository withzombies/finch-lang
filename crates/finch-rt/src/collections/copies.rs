//! How many items each task copied because a buffer had a second owner.
//!
//! An edit changes a buffer in place if the caller has the only claim, and
//! copies the items otherwise. The result is the same, so a program cannot
//! see the difference except in its speed. Every task counts for itself, and
//! only when it copies, so an edit in place costs nothing and tasks do not
//! wait for each other. A child on the stack of its parent counts for the
//! parent. `testing.expectInPlace` reads the count.

use core::sync::atomic::Ordering::Relaxed;

use crate::batteries::input::Flag;
use crate::sched::worker::read_current_task;

/// An edit copied this many items, since the buffer that they are in has
/// another owner. Growing a buffer and building a new one do not count.
#[cold]
pub(super) fn record(items: usize) {
    read_current_task(|task| {
        // Only the running task writes its own count.
        let before = task.copied_items.load(Relaxed);
        let items = i64::try_from(items).unwrap_or(i64::MAX);
        task.copied_items
            .store(before.saturating_add(items), Relaxed);
    });
}

/// The items that the current task has copied since it began.
#[builtin("testing", Pure)]
#[unsafe(no_mangle)]
pub extern "C" fn rt_copied_items() -> i64 {
    read_current_task(|task| task.copied_items.load(Relaxed)).unwrap_or(0)
}

/// Whether the count tells something about the source. A place with changes can
/// hold its collection for longer than the source says.
#[builtin("testing", Pure)]
#[unsafe(no_mangle)]
pub extern "C" fn rt_copies_are_of_source() -> Flag {
    u8::from(!crate::test_changes::is_changed_program())
}
