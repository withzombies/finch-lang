//! What a task meets when it takes a reference to a shared object, and what
//! the search needs before it calls a group of actors dead.
//!
//! A reference that a task takes while the search compares counts would be
//! missed. The search does not stop the tasks for that. It *announces* the
//! comparison, and from then on they report the references that they take:
//!
//! 1. The search publishes the members of the groups that look dead. Then it
//!    sets `CHECKING` in one part of the gate after the other. Each part is
//!    closed for as long as a retain is still going on inside.
//! 2. It reads the count of each member once.
//! 3. A task that takes a reference finds the bit in the word that it changes
//!    anyway. It reports a member at the [`desk`], before it leaves the part.
//! 4. At the desk the search decides. What was reported, or has a count that
//!    the group does not explain, is alive with all that it leads to.
//!
//! Suppose a task has a reference to a member at the moment of the decision.
//! Either it took it before the announcement. Then it still had it when the
//! count was read, and the count was too high. Or it took it afterwards and
//! reported it. The report comes before it can release the reference that
//! led there, and reading a count synchronizes with every earlier release.
//! `stress/actor_search_model` tries every execution of this.
//!
//! Tasks read the list of members without a lock and without a count. All
//! tasks would meet there. Only a retain that found `CHECKING` reads the list.
//! Once the bit is gone, the search looks at each part until it was empty
//! once. Every reader has left then, and the list is freed. If a reader stays
//! inside, the next search looks again before it publishes another list.
//!
//! A task stays on its thread while it is inside a part. A retain never waits
//! for anything that could suspend the task.

use std::cell::Cell;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicUsize, Ordering};

/// The addresses that tasks report. A tree never moves all its entries, and an
/// empty one can be a constant.
#[cfg(not(kani))]
pub(crate) use std::collections::BTreeSet as Set;

#[cfg(kani)]
pub(crate) use crate::kani_proofs::graph::{Addresses as Set, Addresses as List};

/// Addresses in order, for tasks to look up.
#[cfg(not(kani))]
pub(crate) struct List(super::graph::Chunks<usize>);

#[cfg(not(kani))]
impl Default for List {
    fn default() -> Self {
        Self(super::graph::Chunks::new())
    }
}

#[cfg(not(kani))]
impl List {
    /// Each address must be greater than the last one.
    pub(crate) fn push(&mut self, addr: usize) {
        self.0.push(addr);
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.len() == 0
    }

    pub(crate) fn contains(&self, addr: &usize) -> bool {
        let (mut from, mut until) = (0, self.0.len());
        while from < until {
            let middle = from + (until - from) / 2;
            match self.0.get(middle).map(|found| found.cmp(addr)) {
                Some(std::cmp::Ordering::Less) => from = middle + 1,
                Some(std::cmp::Ordering::Greater) => until = middle,
                Some(std::cmp::Ordering::Equal) => return true,
                None => return false,
            }
        }
        false
    }
}

#[cfg(any(test, all(feature = "kani-check", not(kani))))]
impl From<Set<usize>> for List {
    fn from(addresses: Set<usize>) -> Self {
        let mut list = Self::default();
        for addr in addresses {
            list.push(addr);
        }
        list
    }
}

use super::desk;

/// One part of the gate that a retain passes. It holds the number of retains
/// inside and the two bits below.
///
/// Tasks on different cores use different parts. One number for all of them
/// made every retain of a shared object wait for the other cores.
#[repr(align(128))]
pub(crate) struct Part(AtomicUsize);

const _: () = assert!(align_of::<Part>() == finch_abi::CACHE_LINE_BYTES);

/// Nobody may enter. The search waits until the retains inside have left.
const CLOSED: usize = 1 << (usize::BITS - 1);
/// A task that takes a reference has to report it.
const CHECKING: usize = 1 << (usize::BITS - 2);
const RETAINS: usize = CHECKING - 1;

/// Room for the largest machine we expect. Unused parts take no memory.
const MAX_PARTS: usize = if cfg!(kani) { 2 } else { 512 };

/// How often the search looks whether a part is empty before it gives up. A
/// retain takes a few nanoseconds. Only a thread that the system interrupted
/// inside takes longer, and then no other task may wait for it.
const TRIES: usize = if cfg!(kani) { 1 } else { 200 };

/// The objects that a retain has to report. Only the search writes here, and
/// only while nobody can read. The alignment keeps the words that others
/// change away from it.
#[repr(align(128))]
struct Members(AtomicPtr<List>);

const _: () = assert!(align_of::<Members>() == finch_abi::CACHE_LINE_BYTES);

#[repr(align(128))]
struct Enabled(AtomicBool);

const _: () = assert!(align_of::<Enabled>() == finch_abi::CACHE_LINE_BYTES);

// Keep all of this in one object. In Kani 0.68 on macOS an isolated atomic
// with the value zero was reused as RawVec's immutable zero-capacity constant
// in the CBMC model.
struct Gate {
    // The number of threads that have a part.
    entrants: AtomicUsize,
    enabled: Enabled,
    parts: [Part; MAX_PARTS],
    members: Members,
}

static GATE: Gate = Gate {
    entrants: AtomicUsize::new(0),
    enabled: Enabled(AtomicBool::new(false)),
    parts: [const { Part(AtomicUsize::new(0)) }; MAX_PARTS],
    members: Members(AtomicPtr::new(core::ptr::null_mut())),
};

impl Members {
    /// Returns false while a task may still read the list of the last search.
    fn publish(&self, members: List) -> bool {
        if !self.release() {
            return false;
        }
        // Announcing the search publishes what this points to.
        self.0
            .store(Box::into_raw(Box::new(members)), Ordering::Relaxed);
        true
    }

    /// Frees the list if every task that can read it has left. The search has
    /// taken `CHECKING` out of all parts before this.
    fn release(&self) -> bool {
        let members = self.0.load(Ordering::Relaxed);
        if members.is_null() {
            return true;
        }
        if !parts().iter().all(Part::is_seen_empty) {
            return false;
        }
        self.0.store(core::ptr::null_mut(), Ordering::Relaxed);
        // SAFETY: `publish` made this box. A task reads it only inside a part
        // that it entered while the bit was set. The bit is gone and each part
        // has been empty since, so all of them have left.
        // KANI: proof_actor_edges_member_list
        drop(unsafe { Box::from_raw(members) });
        true
    }
}

/// Whether tasks have to report references at this moment.
#[cfg(kani)]
pub(crate) fn announced() -> bool {
    parts()
        .iter()
        .all(|part| part.0.load(Ordering::Relaxed) & CHECKING != 0)
}

/// Whether tasks can take references without a report in every part.
#[cfg(any(kani, feature = "kani-check"))]
pub(crate) fn at_rest() -> bool {
    parts()
        .iter()
        .all(|part| part.0.load(Ordering::Relaxed) & !RETAINS == 0)
}

/// Whether a list of members exists.
#[cfg(any(kani, feature = "kani-check"))]
pub(crate) fn has_members() -> bool {
    !GATE.members.0.load(Ordering::Relaxed).is_null()
}

/// Whether the search has declared this object dead and is not done yet.
#[cfg(test)]
pub(super) fn declared_dead(obj: usize) -> bool {
    retain_guard().concerns(obj) && desk::is_declared_dead(obj)
}

/// Two parts for each core, rounded up to a power of two. The second leaves
/// room for threads besides the workers.
pub(crate) fn parts_for(cores: usize) -> usize {
    cores
        .saturating_mul(2)
        .checked_next_power_of_two()
        .map_or(MAX_PARTS, |parts| parts.clamp(1, MAX_PARTS))
}

/// The parts in use. Their number is decided once, so a search announces
/// itself in every part that a retain can enter.
pub(crate) fn parts() -> &'static [Part] {
    static COUNT: OnceLock<usize> = OnceLock::new();
    let count = if cfg!(kani) {
        MAX_PARTS
    } else {
        *COUNT.get_or_init(|| {
            parts_for(std::thread::available_parallelism().map_or(1, std::num::NonZero::get))
        })
    };
    GATE.parts.get(..count).unwrap_or(&GATE.parts)
}

/// The part of this thread. Two threads may have the same one, which costs
/// time and not safety.
fn own_part() -> &'static Part {
    // The number of the part, or one that does not exist before the first
    // retain. Kani would take a zero here for RawVec's constant as well.
    thread_local! {
        static OWN: Cell<usize> = const { Cell::new(usize::MAX) };
    }
    OWN.with(|own| {
        GATE.parts.get(own.get()).unwrap_or_else(|| {
            let entrant = GATE.entrants.fetch_add(1, Ordering::Relaxed);
            own.set(entrant % parts().len());
            &GATE.parts[own.get()]
        })
    })
}

/// A retain that is going on. It leaves the part that it entered, also if the
/// thread has another one by then.
pub(crate) struct RetainGuard {
    part: &'static Part,
    checking: bool,
}

/// Enables the shared retain gate once a cyclic actor or cyclic mutex can
/// exist or an explicit validation check begins.
#[inline]
pub(crate) fn enable() {
    if !GATE.enabled.0.load(Ordering::Relaxed) {
        GATE.enabled.0.store(true, Ordering::Release);
    }
}

pub(crate) fn retain_guard() -> RetainGuard {
    own_part().enter()
}

/// Enters a retain gate part only after cyclic actor collection becomes
/// possible, avoiding TLS lookups and atomic RMWs on `GATE.parts` otherwise.
#[inline]
pub(crate) fn retain_guard_if_enabled() -> Option<RetainGuard> {
    if !GATE.enabled.0.load(Ordering::Acquire) {
        return None;
    }
    Some(retain_guard())
}

impl Part {
    pub(crate) fn enter(&'static self) -> RetainGuard {
        loop {
            let word = self.0.load(Ordering::Relaxed);
            if word & CLOSED == 0
                && self
                    .0
                    .compare_exchange_weak(word, word + 1, Ordering::Acquire, Ordering::Relaxed)
                    .is_ok()
            {
                return RetainGuard {
                    part: self,
                    checking: word & CHECKING != 0,
                };
            }
            core::hint::spin_loop();
        }
    }

    /// Whether no retain was inside at some moment of this call. Afterwards
    /// this thread sees all that the earlier ones did.
    fn is_seen_empty(&self) -> bool {
        for _ in 0..TRIES {
            if self.0.load(Ordering::Acquire) & RETAINS == 0 {
                return true;
            }
            // Kani has no model of the pause, and tries only once.
            if !cfg!(kani) {
                core::hint::spin_loop();
            }
        }
        false
    }

    /// Sets `CHECKING` while no retain is inside. Afterwards each one that is
    /// inside has seen the bit, and the counts show all that came before.
    fn announce(&self) -> bool {
        self.0.fetch_or(CLOSED, Ordering::Relaxed);
        let empty = self.is_seen_empty();
        if empty {
            self.0.store(CHECKING, Ordering::Release);
        } else {
            self.0.fetch_and(!CLOSED, Ordering::Relaxed);
        }
        empty
    }
}

impl RetainGuard {
    /// Whether the search has to hear about a reference to this object.
    fn concerns(&self, obj: usize) -> bool {
        // The bit was set after the list had been published, and entering the
        // part acquired it.
        self.checking && {
            let members = GATE.members.0.load(Ordering::Relaxed);
            // SAFETY: The list exists before the bit is set. The search frees
            // it only after it has seen this part empty, and this guard is
            // still inside.
            // KANI: proof_actor_edges_member_list
            unsafe { &*members }.contains(&obj)
        }
    }

    /// The task has taken a reference to `obj` through another reference.
    pub(crate) fn report(&self, obj: usize) {
        if self.concerns(obj) && !desk::report(obj) {
            crate::trap::retained_dead_object();
        }
    }

    /// The task is about to turn a weak reference to `obj` into a strong one.
    /// Returns false if the object is dead already, although the search may
    /// not have removed the weak reference yet.
    pub(crate) fn may_upgrade(&self, obj: usize) -> bool {
        !self.concerns(obj) || desk::report(obj)
    }
}

impl Drop for RetainGuard {
    fn drop(&mut self) {
        self.part.0.fetch_sub(1, Ordering::Release);
    }
}

/// While this exists, tasks report the references to members that they take.
pub(crate) struct Check {
    announced: usize,
}

impl Check {
    /// Returns nothing if a thread stays inside one of the parts.
    pub(crate) fn begin(members: impl Into<List>) -> Option<Self> {
        enable();
        if !GATE.members.publish(members.into()) {
            return None;
        }
        // Dropping this takes the bits away again, also after giving up.
        let mut check = Self { announced: 0 };
        for part in parts() {
            if !part.announce() {
                return None;
            }
            check.announced += 1;
        }
        Some(check)
    }
}

impl Drop for Check {
    fn drop(&mut self) {
        // A retain that is still inside may report once more. That does no
        // harm. The next comparison begins only after it has left.
        for part in parts().iter().take(self.announced) {
            part.0.fetch_and(!CHECKING, Ordering::Release);
        }
        // If a task is still reading, the next search frees the list.
        GATE.members.release();
    }
}
