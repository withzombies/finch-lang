//! Where the search begins: every mutex and actor that tasks share and whose
//! type can be part of a cycle.
//!
//! Only these can close a cycle of shared objects. Nothing else that tasks
//! share can change after it was built. A mutex comes into the table when it
//! is published, an actor with its first call.
//!
//! An entry is no claim. It relies on this instead:
//!
//! 1. **What is in the table is in memory.** The last release takes the entry
//!    out, under the lock of its part, before it changes or frees anything.
//! 2. **An object that the search has listed carries a note**, set under the
//!    same lock. Whoever takes such an entry out reports the object first.
//!    So the search hears of its death before a field changes.
//! 3. **Everything below an entry counts its owners atomically.** An object
//!    enters after its whole graph was published, so the search can compare
//!    counts, and a task that takes a reference passes the gate.
//! 4. **A dead group leaves the table before its teardown.** No later search
//!    finds a part of it.
//!
//! A task may use an object without a claim of its own, because a caller lends
//! it. Then the caller, or one above it, has a claim, and a path leads from
//! there to the object over fields that do not change before the call returns.
//! The count of the first object on the path is larger than the edges of its
//! group explain. So the search keeps it, and all that it leads to.
//!
//! No word is written by all tasks. A mutex belongs to the part that its
//! number gives. A thread takes 1,024 numbers at a time, so it usually has the
//! part, its lock and its entries for itself. A part tells the others about its
//! size only after a net change of [`BATCH`].

use std::cell::Cell;
use std::sync::PoisonError;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};

use finch_abi::{ObjHeader, TypeDesc};

#[cfg(kani)]
use crate::kani_proofs::{
    bounded::Map as Entries,
    weak::{StateGuard as MutexGuard, StateLock as Mutex},
};
#[cfg(not(kani))]
use std::{
    hash::BuildHasherDefault,
    sync::{Mutex, MutexGuard},
};

use super::Object;
use crate::sharded::shard_of;
use crate::sync::ids::block_of;
use crate::sync::mutex;

const PARTS: usize = if cfg!(kani) { 1 } else { 64 };

/// The net change of one part that the other tasks hear of.
pub(crate) const BATCH: isize = 64;

/// So many roots may always come before a search is due.
const FEW: usize = 2048;

/// Whether each has a note, by address.
#[cfg(not(kani))]
type Entries<K, V> = std::collections::HashMap<K, V, BuildHasherDefault<AddressHash>>;

#[cfg(not(kani))]
const fn no_entries() -> Entries<Object, bool> {
    Entries::with_hasher(BuildHasherDefault::new())
}
#[cfg(kani)]
const fn no_entries() -> Entries<Object, bool> {
    Entries::new()
}

/// Nobody chooses addresses, so they need no protection. Only the high bits of
/// the product say much, and the map takes its place from the low ones.
#[cfg(not(kani))]
#[derive(Default)]
struct AddressHash(u64);

#[cfg(not(kani))]
impl std::hash::Hasher for AddressHash {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.write_usize(usize::from(byte));
        }
    }
    fn write_usize(&mut self, address: usize) {
        let mixed = (address as u64 ^ self.0).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        self.0 = mixed ^ (mixed >> 32);
    }
}

struct Part {
    entries: Entries<Object, bool>,
    /// The change of their number that [`Size::roots`] does not have yet.
    untold: isize,
}

// SAFETY: An entry is an address with provenance. The table never reads the
// object behind it. The search does, under the rules above.
// KANI: proof_search_roots
unsafe impl Send for Part {}

#[repr(align(128))]
struct Slot(Mutex<Part>);

static TABLE: [Slot; PARTS] = [const {
    Slot(Mutex::new(Part {
        entries: no_entries(),
        untold: 0,
    }))
}; PARTS];

/// Tasks read this often and write it rarely.
#[repr(align(128))]
struct Size {
    /// Whether the table may have an entry.
    used: AtomicBool,
    /// The number of entries. Each part may differ by less than [`BATCH`].
    roots: AtomicIsize,
    /// With more of them a search is due, whatever time it takes.
    limit: AtomicIsize,
}

const _: () = {
    assert!(align_of::<Slot>() == finch_abi::CACHE_LINE_BYTES);
    assert!(align_of::<Size>() == finch_abi::CACHE_LINE_BYTES);
};

static SIZE: Size = Size {
    used: AtomicBool::new(false),
    roots: AtomicIsize::new(0),
    limit: AtomicIsize::new(FEW as isize),
};

/// Dead roots that a search has taken out and no task has freed yet. They count
/// for the limit. The program would otherwise run at full speed while a large
/// group is freed, and make an even larger one meanwhile. Only the search and
/// the teardown write here.
#[repr(align(128))]
struct Dying(AtomicIsize);

static DYING: Dying = Dying(AtomicIsize::new(0));

pub(crate) fn still_in_memory(change: isize) {
    DYING.0.fetch_add(change, Ordering::Relaxed);
}

thread_local! {
    /// A task on this thread has added roots above the limit. If it moves
    /// before it pays for them, another one does.
    static DEBT: Cell<bool> = const { Cell::new(false) };
}

/// Whether tasks can close a cycle with this object. One that only leads to a
/// cycle is no root. A search would find nothing through it that dies with it.
pub(crate) fn can_close_cycle(desc: &TypeDesc) -> bool {
    (desc.flags.is_mutex() || desc.flags.is_actor())
        && desc.flags.can_cycle()
        && desc.visit_strong.is_some()
}

fn lock(part: &'static Slot) -> MutexGuard<'static, Part> {
    part.0.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The part of a root. It stays the same as long as the object lives.
///
/// # Safety
/// `obj` is a live object with this descriptor, and [`can_close_cycle`].
// KANI: proof_search_roots
unsafe fn part_of(obj: Object, desc: &TypeDesc) -> &'static Slot {
    // SAFETY: The caller keeps the same contract.
    // KANI: proof_search_roots
    &TABLE[unsafe { place_of(obj, desc, PARTS) }]
}

/// The place of a root among this many parts.
///
/// # Safety
/// As for [`part_of`].
// KANI: proof_search_roots, proof_mutex_in_its_object
pub(crate) unsafe fn place_of(obj: Object, desc: &TypeDesc, parts: usize) -> usize {
    if parts == 1 {
        0
    } else if desc.flags.is_mutex() {
        // SAFETY: An object with this flag has its lock behind the header, as
        // long as it lives.
        // KANI: proof_mutex_in_its_object
        block_of(unsafe { mutex::id_of(obj.cast()) }) as usize % parts
    } else {
        shard_of(obj.addr() as u64, parts)
    }
}

/// Counts one entry more or less. Returns the change to tell the others.
fn count(part: &mut Part, change: isize) -> isize {
    part.untold += change;
    if part.untold.abs() < BATCH {
        return 0;
    }
    core::mem::take(&mut part.untold)
}

/// Adds a mutex or an actor that tasks share. Returns false if a search is due.
///
/// # Safety
/// The caller holds a claim on this object, and [`can_close_cycle`]. The object
/// and all that it leads to count their owners atomically, except for what only
/// the owner of an actor's turn can reach.
// KANI: proof_search_roots
pub(crate) unsafe fn enter(obj: Object) -> bool {
    // SAFETY: The claim of the caller keeps the object. Every call of an actor
    // comes here, and most of them end here.
    // KANI: proof_search_roots
    unsafe { (*obj).is_buffered() || add(obj) }
}

/// The rest of [`enter`]. Two tasks can make the first call of an actor at
/// once, and both get here.
///
/// # Safety
/// As for [`enter`].
// KANI: proof_search_roots
pub(crate) unsafe fn add(obj: Object) -> bool {
    // SAFETY: The claim of the caller keeps the object and its descriptor.
    // KANI: proof_search_roots
    let (header, desc): (&ObjHeader, &TypeDesc) = unsafe { (&*obj, (*obj).desc()) };
    let told = {
        // SAFETY: As above.
        // KANI: proof_search_roots
        let mut part = lock(unsafe { part_of(obj, desc) });
        // Only this lock protects the bit of a shared object. The other task
        // was first, and a search may have left a note since then. Keep it.
        if header.is_buffered() {
            return true;
        }
        part.entries.insert(obj, false);
        header.set_buffered(true);
        super::gate::enable();
        if !SIZE.used.load(Ordering::Relaxed) {
            SIZE.used.store(true, Ordering::Relaxed);
        }
        count(&mut part, 1)
    };
    told == 0 || {
        let before = SIZE.roots.fetch_add(told, Ordering::Relaxed);
        before + told + DYING.0.load(Ordering::Relaxed) <= SIZE.limit.load(Ordering::Relaxed)
    }
}

/// Takes out a root that dies. Returns whether it had a note, or nothing if it
/// was not in the table.
///
/// # Safety
/// `obj` is in memory with all its fields, and [`can_close_cycle`]. Nobody has
/// a claim on it, or its whole group is dead.
// KANI: proof_search_roots
pub(crate) unsafe fn leave(obj: Object) -> Option<bool> {
    // SAFETY: The caller has not freed anything yet.
    // KANI: proof_search_roots
    let (header, mut part) = unsafe { (&*obj, lock(part_of(obj, (*obj).desc()))) };
    let noted = part.entries.remove(&obj)?;
    #[cfg(test)]
    LEFT.set(LEFT.get() + 1);
    // The bit now has its other meaning again, and nobody lists this object.
    header.set_buffered(false);
    let told = count(&mut part, -1);
    drop(part);
    if told != 0 {
        SIZE.roots.fetch_add(told, Ordering::Relaxed);
    }
    Some(noted)
}

/// Whether there may be a root.
pub(crate) fn any() -> bool {
    SIZE.used.load(Ordering::Relaxed)
}

/// A search is about to go through the table. If it finds nothing, the next
/// one waits for a new entry. A task that adds one after the search has passed
/// that part sees this under the same lock.
pub(crate) fn begin() {
    SIZE.used.store(false, Ordering::Relaxed);
}

/// Leaves a note on each root in one part and returns them, or nothing after
/// the last part. The caller holds none of them, so it must look for reports
/// before it reads one.
pub(crate) fn note_some(part: usize) -> Option<Vec<Object>> {
    let mut part = lock(TABLE.get(part)?);
    let mut found = Vec::new();
    for (&obj, noted) in part.entries.iter_mut() {
        *noted = true;
        found.push(obj);
    }
    if !found.is_empty() {
        SIZE.used.store(true, Ordering::Relaxed);
    }
    Some(found)
}

/// Takes the notes in one part back after a search. Returns how many roots have
/// survived it, or nothing after the last part.
pub(crate) fn forget_notes(part: usize) -> Option<usize> {
    let mut part = lock(TABLE.get(part)?);
    let mut survivors = 0;
    for noted in part.entries.values_mut() {
        survivors += usize::from(core::mem::take(noted));
    }
    // Give most of the memory back after most of the roots have died.
    #[cfg(not(kani))]
    if part.entries.capacity() / 8 > part.entries.len() {
        part.entries.shrink_to_fit();
    }
    Some(survivors)
}

/// How many roots there may be before the next search is due. The last one left
/// so many roots and objects alive, and the next one has to read them again.
/// New roots have to pay for that. So there must be as many new ones, and one
/// for every eight objects. A program whose live roots grow then needs one
/// search each time that their number doubles.
pub(crate) fn limit_after(survivors: usize, objects: usize) -> usize {
    survivors.saturating_add(survivors.max(objects / 8).max(FEW))
}

/// The search has ended.
pub(crate) fn settle(survivors: usize, objects: usize) {
    let limit = isize::try_from(limit_after(survivors, objects)).unwrap_or(isize::MAX);
    SIZE.limit.store(limit, Ordering::Relaxed);
}

/// The limit that the last search has left.
pub(crate) fn limit() -> usize {
    usize::try_from(SIZE.limit.load(Ordering::Relaxed)).unwrap_or(0)
}

/// Whether more roots than the limit allows are left for a search to find.
pub(crate) fn is_table_full() -> bool {
    SIZE.roots.load(Ordering::Relaxed) > SIZE.limit.load(Ordering::Relaxed)
}

/// How many times the limit the roots are, or 0 up to the limit.
pub(crate) fn excess() -> u64 {
    let roots = SIZE.roots.load(Ordering::Relaxed) + DYING.0.load(Ordering::Relaxed);
    let limit = SIZE.limit.load(Ordering::Relaxed).max(1);
    if roots <= limit {
        return 0;
    }
    u64::try_from(roots / limit).unwrap_or(0)
}

pub(crate) fn owe() {
    DEBT.set(true);
}

pub(crate) fn take_debt() -> bool {
    DEBT.replace(false)
}

#[cfg(test)]
thread_local! {
    /// How many roots this thread has taken out. A test cannot look for the
    /// address of a dead one, because another test may have it by then.
    pub(crate) static LEFT: Cell<usize> = const { Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn set_limit(limit: isize) -> isize {
    SIZE.limit.swap(limit, Ordering::Relaxed)
}

#[cfg(test)]
pub(crate) fn count_told() -> isize {
    SIZE.roots.load(Ordering::Relaxed)
}

#[cfg(test)]
pub(crate) fn part_number(obj: Object) -> usize {
    TABLE
        .iter()
        .position(|part| lock(part).entries.contains_key(&obj))
        .unwrap()
}

#[cfg(test)]
pub(crate) fn contains(obj: Object) -> bool {
    TABLE
        .iter()
        .any(|part| lock(part).entries.contains_key(&obj))
}

#[cfg(test)]
pub(crate) fn note_all() {
    (0..).map_while(note_some).for_each(drop);
}
