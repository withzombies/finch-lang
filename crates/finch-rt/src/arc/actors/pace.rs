//! How much of the search a task does for the roots that it adds.
//!
//! The search has to end before the program has added too much. How long it
//! takes is not known before, but the last one took so many steps for so many
//! roots. A task that adds [`BATCH`] roots pays for its part of that, twice, so
//! that a search ends when the roots are half as many again at most. After it,
//! only those that came meanwhile can be left.
//!
//! The payments stand in a row. Each is due when the steps of all payments up to
//! that one are done, whoever does them. So eight tasks that add roots at the
//! same time get eight times the work done, although one searches at a time.

use std::sync::atomic::{AtomicU64, Ordering};

use super::roots::BATCH;

#[repr(align(128))]
struct Pace {
    /// The steps that all searches and teardowns have done.
    done: AtomicU64,
    /// The steps that have to be done for all payments up to now.
    due: AtomicU64,
    /// `done` at the end of the last search.
    last_end: AtomicU64,
    /// The steps for one payment.
    price: AtomicU64,
}

static PACE: Pace = Pace {
    done: AtomicU64::new(0),
    due: AtomicU64::new(0),
    last_end: AtomicU64::new(0),
    price: AtomicU64::new(LOWEST),
};

const LOWEST: u64 = 32;

pub(crate) fn count_step() {
    PACE.done.fetch_add(1, Ordering::Relaxed);
}

/// Adds a payment to the row. Returns the steps after which it is paid. Steps
/// that were done before count for nothing.
pub(crate) fn add_payment() -> u64 {
    let price = PACE.price.load(Ordering::Relaxed);
    let mut target = 0;
    let _ = PACE
        .due
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |due| {
            target = due.max(PACE.done.load(Ordering::Relaxed)) + price;
            Some(target)
        });
    target
}

/// The roots are below the limit again, so nobody waits for the rest of the row.
pub(crate) fn forgive() {
    let done = PACE.done.load(Ordering::Relaxed);
    PACE.due.fetch_min(done, Ordering::Relaxed);
}

pub(crate) fn has_reached(target: u64) -> bool {
    PACE.done.load(Ordering::Relaxed) >= target
}

/// The price after a search that took so many steps for so many roots. `limit`
/// is how many there may be before the next one begins. It is the measure for
/// a few roots that lead to many objects.
pub(crate) fn price_after(steps: u64, roots: usize, limit: usize) -> u64 {
    let roots = roots.max(limit).max(1) as u64;
    (steps.saturating_mul(2 * BATCH as u64) / roots).max(LOWEST)
}

/// A search has ended that began with so many roots.
pub(crate) fn settle(roots: usize, limit: usize) {
    let done = PACE.done.load(Ordering::Relaxed);
    let steps = done.saturating_sub(PACE.last_end.swap(done, Ordering::Relaxed));
    PACE.price
        .store(price_after(steps, roots, limit), Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;

    // Whatever a step costs, the roots go down to the limit and stay there,
    // also if the program adds them as fast as the payments allow.
    #[test]
    fn dead_roots_do_not_outrun_the_search() {
        for steps_for_100_roots in [5, 25, 300, 10_000] {
            for limit in [2048, 100_000] {
                let mut roots = 1_000_000;
                for _ in 0..20 {
                    let steps = roots as u64 * steps_for_100_roots / 100;
                    let payments = steps / price_after(steps, roots, limit);
                    // The search frees all that it began with.
                    roots = payments as usize * BATCH as usize;
                }
                assert!(roots <= limit, "{roots} roots, limit {limit}");
            }
        }
    }

    // A search that reads many objects for each root has a higher limit, and
    // one payment does not have to do all of it.
    #[test]
    fn a_payment_stays_small() {
        let objects = 10_000_000;
        // Four phases, and eight objects in each step.
        let steps = 4 * objects as u64 / 8;
        let limit = super::super::roots::limit_after(1, objects);
        assert!(price_after(steps, 1, limit) < 1000);
        assert_eq!(price_after(0, 0, 0), LOWEST);
    }
}
