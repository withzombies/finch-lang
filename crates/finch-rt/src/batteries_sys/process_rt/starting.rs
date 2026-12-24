//! The starts of children that are under way in this program.
//!
//! A new child has copies of all descriptors of this program until its own program
//! runs. The system closes them only then, also those that are marked close-on-exec.
//! So a child on its way can hold the pipes of every other command open, and on a
//! busy machine that way can take long. An owner that waits for the end of a pipe
//! asks here whether such a child can still have a copy.
//!
//! Every start gets a number before its child exists. An owner that has closed its own
//! copies takes a number too. A start with a higher number began later, so it has no
//! copy, and a program that starts commands all the time holds nobody up.
//! The lock is held only to write down a number, never during a start.

use std::sync::{Mutex, MutexGuard, PoisonError};

struct Starts {
    next: u64,
    under_way: Vec<u64>,
}

static STARTS: Mutex<Starts> = Mutex::new(Starts {
    next: 0,
    under_way: Vec::new(),
});

fn starts() -> MutexGuard<'static, Starts> {
    STARTS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One start. Create it before the child, and drop it when the child has its program
/// or has ended. The child leaves its own copy alone, because it can't take the lock.
pub(super) struct Starting(u64);

impl Starting {
    pub(super) fn new() -> Self {
        let mut starts = starts();
        let number = starts.next;
        starts.next += 1;
        starts.under_way.push(number);
        Self(number)
    }
}

impl Drop for Starting {
    fn drop(&mut self) {
        starts().under_way.retain(|&number| number != self.0);
    }
}

/// Starts with this number or a higher one have not begun yet.
pub(super) fn next() -> u64 {
    starts().next
}

/// True as long as a start with a lower number is under way.
pub(super) fn any_before(number: u64) -> bool {
    starts().under_way.iter().any(|&start| start < number)
}
