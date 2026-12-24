//! Finds groups of actors that nobody can reach any more, with the classes,
//! collections and closures between them. The caller's stack keeps an actor
//! alive while a call is queued, running, suspended or returning a reply.
//!
//! [`search`] describes the steps. No task waits for a whole search: it works
//! in short pieces next to the program. Teardown comes last, outside of the
//! search. It runs the outgoing releases. The claims reserved before prevent
//! a recursive destruction inside the group, in any order. No user hook runs
//! while the search holds anything.

pub(crate) mod desk;
pub(crate) mod gate;
pub(crate) mod graph;
pub(crate) mod search;

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use finch_abi::{MAX_STRONG_COUNT, ObjHeader};

use super::retire::{release_group, retire};
use super::weak::{has_actor_observations, note_actors};
pub(crate) use desk::report_note;
pub(crate) use gate::retain_guard;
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

fn now_ns() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    u64::try_from(START.get_or_init(Instant::now).elapsed().as_nanos()).unwrap_or(u64::MAX)
}

/// The search at an ordinary safe point, such as a yield, the end of a task or
/// the transfer of a value to another one. It reads everything that idle
/// actors can reach. Programs reach such points all the time, so its cost
/// must not depend on how often they do.
pub(crate) fn collect_sometimes() -> usize {
    if !has_actor_observations() {
        return 0;
    }
    let start = now_ns();
    if !may_search(PAID_AT.load(Ordering::Relaxed), start) {
        return 0;
    }
    let reclaimed = collect();
    let now = now_ns();
    let _ = PAID_AT.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |paid_at| {
        Some(paid_after(paid_at, now, now.saturating_sub(start)))
    });
    reclaimed
}

/// Search now. Concurrent collectors never wait for one another.
pub(crate) fn collect() -> usize {
    if !has_actor_observations() {
        return 0;
    }
    let Some(right) = gate::try_scan() else {
        return 0;
    };
    let mut search = Search::begin(note_actors);
    while search.step() {}
    let retired = search.finish();
    drop(right);
    let reclaimed = retired.len();
    // SAFETY: No thread can use a retired object. User code runs only after
    // the search has ended.
    // KANI: proof_actor_search_group
    unsafe { release_group(retired) };
    reclaimed
}

#[cfg(test)]
mod tests;
