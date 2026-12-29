//! Fixtures for the dictionary and set proofs, and the checks of behavior
//! that both kinds of table share. The fixtures have the exact layout of an
//! eight-bucket allocation. All keys hash to the last bucket, so the second
//! and later entries wrap around to the start.

#[cfg(not(kani))]
use super::kani;
use crate::collections::array::{ElemOps, array_elem_ops_copy};
use crate::collections::dict::*;
use crate::collections::keys::rt_key_eq_u8;
use crate::collections::set::*;
use crate::collections::table::{
    Meta, Shape, Table, TableOps, checked_capacity, free_storage, next_slot, nth_block,
    prefix_size, shape, should_grow,
};
use core::mem::offset_of;
use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};
#[cfg(kani)]
use finch_abi::ObjHeader;
use finch_abi::collections::ElementOwnership;
use finch_abi::{BufferHeader, EMPTY_BUFFER_HANDLE};
use std::alloc::Layout;

#[cfg(kani)]
pub(super) mod arena;

// SAFETY: A fixed hash does not read the key.
pub(super) unsafe extern "C" fn last_bucket(_: *const u8, _: u64, _: u64) -> u64 {
    7
}

pub(super) const BYTE: ElemOps = array_elem_ops_copy::<u8>();

pub(super) const DICT_OPS: DictOps = DictOps {
    key: BYTE,
    val: BYTE,
    hash: last_bucket,
    eq: rt_key_eq_u8,
};

pub(super) const SET_OPS: SetOps = SetOps {
    key: BYTE,
    hash: last_bucket,
    eq: rt_key_eq_u8,
};

pub(super) const SEEDS: [u64; 2] = [0x0123_4567_89ab_cdef, 0x8010_2030_4050_6070];

/// Borrow a stack fixture only through a pointer to the whole value, so that
/// the pointer may be used for every column.
#[repr(C)]
pub(super) struct Fixture<O, K, V, const CAP: usize = 8> {
    pub(super) header: BufferHeader,
    pub(super) meta: Meta<O>,
    pub(super) states: [u8; CAP],
    pub(super) keys: [K; CAP],
    pub(super) vals: [V; CAP],
}

pub(super) type ByteDict = Fixture<DictOps, u8, u8>;
pub(super) type ByteSet = Fixture<SetOps, u8, ()>;

impl<O: TableOps, K: Copy, V: Copy> Fixture<O, K, V> {
    /// The usual table has eight buckets.
    pub(super) fn new<const N: usize>(ops: O, entries: [(K, V); N]) -> Self {
        Self::sized(ops, entries)
    }
}

impl<O: TableOps, K: Copy, V: Copy, const CAP: usize> Fixture<O, K, V, CAP> {
    fn sized<const N: usize>(ops: O, entries: [(K, V); N]) -> Self {
        Self::from_entries::<N>(ops, |index| entries[index])
    }

    /// Fill buckets from 7 onwards, wrapping at the end. Read each pair
    /// directly so Kani need not build an intermediate array for a set.
    /// The empty buckets repeat the first entry to expose stray reads.
    fn from_entries<const N: usize>(ops: O, entry: impl Fn(usize) -> (K, V)) -> Self {
        let actual = shape(CAP, &ops, SEEDS);
        assert!(
            actual.is_some_and(|s| s.states == offset_of!(Self, states)
                && s.keys == offset_of!(Self, keys)
                && s.vals == offset_of!(Self, vals)
                && s.layout == Layout::new::<Self>()),
            "the fixture must match the heap layout"
        );
        let (key, val) = entry(0);
        let mut table = Self {
            header: BufferHeader::new_local(O::descriptor(ElementOwnership::SHARED_LEAF), N, CAP),
            meta: Meta {
                ops,
                shape: Shape {
                    seeds: SEEDS,
                    states: offset_of!(Self, states),
                    keys: offset_of!(Self, keys),
                    vals: offset_of!(Self, vals),
                    layout: Layout::new::<Self>(),
                },
            },
            states: [0; CAP],
            keys: [key; CAP],
            vals: [val; CAP],
        };
        for at in 0..N {
            let (key, val) = entry(at);
            let slot = (7 + at) % CAP;
            table.states[slot] = 1;
            table.keys[slot] = key;
            table.vals[slot] = val;
        }
        table
    }

    /// The same table without its entries.
    pub(super) fn emptied(mut self) -> Self {
        self.header.len = 0;
        self.states = [0; CAP];
        self
    }

    /// Adds a second claim, which keeps the table alive through an edit.
    pub(super) fn shared(self, shared: bool) -> Self {
        self.header
            .header
            .count
            .store(if shared { 2 } else { 1 }, Relaxed);
        self
    }

    /// Runs the destructor for the last claim. It frees a heap allocation,
    /// except under Kani. There the table stays on the stack, where the
    /// solver knows its callbacks, and `release_stack` replaces the free.
    pub(super) fn destroy(self) {
        // SAFETY: The fixture has a static descriptor.
        let destroy = unsafe { self.header.header.desc() }.destroy_fields;
        #[cfg(kani)]
        let mut table = self;
        #[cfg(kani)]
        crate::arc::header::record_allocation();
        #[cfg(kani)]
        let buf = (&raw mut table).cast();
        #[cfg(not(kani))]
        let buf = self.boxed().cast();
        assert!(destroy.is_some(), "a table owns its entries");
        if let Some(destroy) = destroy {
            destroy(buf);
        }
    }

    /// Moves the table to the heap, where the runtime may free it.
    pub(super) fn boxed(self) -> *mut BufferHeader {
        crate::arc::header::record_allocation();
        Box::into_raw(Box::new(self)).cast()
    }
}

impl ByteDict {
    /// Holds 3 in the last bucket and 9 behind it in the first.
    pub(super) fn pair(second: u8) -> Self {
        Self::new(DICT_OPS, [(3, 15), (9, second)])
    }

    pub(super) fn single(key: u8, val: u8) -> Self {
        Self::new(DICT_OPS, [(key, val)])
    }
}

impl ByteSet {
    pub(super) fn of<const N: usize>(keys: [u8; N]) -> Self {
        Self::from_entries::<N>(SET_OPS, |index| (keys[index], ()))
    }
}

#[cfg(all(test, not(kani)))]
#[test]
fn set_and_dictionary_fixtures_wrap_the_same_keys() {
    let set = ByteSet::of([2, 3, 4]);
    let dict = ByteDict::new(DICT_OPS, [(2, 12), (3, 13), (4, 14)]);
    assert_eq!((set.header.len, dict.header.len), (3, 3));
    assert_eq!(set.states, [1, 1, 0, 0, 0, 0, 0, 1]);
    assert_eq!(dict.states, set.states);
    assert_eq!(set.keys, [3, 4, 2, 2, 2, 2, 2, 2]);
    assert_eq!(dict.keys, set.keys);
    assert_eq!(dict.vals, [13, 14, 12, 12, 12, 12, 12, 12]);
}

pub(super) fn bytes<T>(value: &T) -> *const u8 {
    core::ptr::from_ref(value).cast()
}

pub(super) fn claims(buf: *mut BufferHeader) -> isize {
    // SAFETY: The proof still holds a claim on this live buffer.
    unsafe { (*buf).header.count.load(Relaxed) }
}

/// Native runs try both values. The solver takes either branch, and each one
/// passes a constant, so that it need not carry both states through a call.
pub(super) fn both_choices(run: impl Fn(bool)) {
    if cfg!(not(kani)) {
        run(false);
        run(true);
    } else if kani::any() {
        run(true);
    } else {
        run(false);
    }
}

/// Check a unique buffer and one with another owner on the same layout.
/// Kani can vary the count in one call. When the count selects different
/// traversals, use `both_choices` to keep each traversal concrete.
pub(super) fn both_owner_counts(check: impl Fn(bool)) {
    #[cfg(kani)]
    check(kani::any());
    #[cfg(not(kani))]
    both_choices(check);
}

/// Every allocation made by the proof must be gone. Other native tests run
/// at the same time, so only the solver can count.
pub(super) fn no_leak() {
    #[cfg(kani)]
    assert!(
        crate::arc::header::live_allocations() == 0,
        "every table is freed once"
    );
}

/// Counts the one free that `Fixture::destroy` expects.
// SAFETY: This does not use the table.
#[cfg(kani)]
pub(super) unsafe fn release_stack<O: TableOps>(_: *mut ObjHeader) {
    crate::arc::header::record_deallocation();
}

// The real helper reserves 128 bytes on the stack or uses the heap. Each
// nested call here needs one small slot, or none for a set's value.
#[cfg(kani)]
fn small_temp<T, R>(size: usize, align: usize, f: impl FnOnce(*mut u8) -> R) -> R {
    assert!(size <= size_of::<T>() && align <= align_of::<T>());
    let mut slot = core::mem::MaybeUninit::<T>::uninit();
    f(slot.as_mut_ptr().cast())
}

// SAFETY: The callback may use the slot only until it returns.
#[cfg(kani)]
pub(super) unsafe fn byte_temp<R>(size: usize, align: usize, f: impl FnOnce(*mut u8) -> R) -> R {
    small_temp::<u8, R>(size, align, f)
}

// SAFETY: As for `byte_temp`.
#[cfg(kani)]
pub(super) unsafe fn word_temp<R>(size: usize, align: usize, f: impl FnOnce(*mut u8) -> R) -> R {
    small_temp::<u64, R>(size, align, f)
}

// SAFETY: This sentinel reads nothing and never returns.
#[cfg(kani)]
pub(super) unsafe fn unexpected_final_release(_: *mut ObjHeader) {
    panic!("unexpected final release of a table that is still in use")
}

#[cfg(kani)]
pub(super) fn unexpected_copy<O: TableOps>(_: &Table<O>, _: Option<usize>) -> Table<O> {
    panic!("copied a table without another owner")
}

/// Counts the free of a table of plain bytes on the stack. The real worklist
/// needs a thread-local destructor that Kani 0.68 cannot compile.
// SAFETY: The decrement gave the caller the last claim.
#[cfg(kani)]
pub(super) unsafe fn dispose_byte_set(obj: *mut ObjHeader) {
    // SAFETY: The table is not reachable any more and starts at its header.
    unsafe {
        assert!(
            (*obj).count.load(Relaxed) == 0,
            "release the last claim once"
        );
        assert!(core::ptr::eq((*obj).desc(), &SET_TYPE_DESC));
    }
    crate::arc::header::record_deallocation();
}

/// The capacity bounds hold for every `usize`. The columns of a table do not
/// overlap, are aligned and end within the allocation.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(10))]
pub(super) fn proof_table_capacity_and_layout() {
    let count: usize = kani::any();
    match checked_capacity(count) {
        Some(cap) => assert!(
            cap >= 8 && cap.is_power_of_two() && count <= (cap >> 2) * 3,
            "the reserved buckets hold every entry"
        ),
        None => assert!(count > usize::MAX >> 2),
    }
    let shift = 3 + kani::any::<u32>() % (usize::BITS - 3);
    let (len, cap): (usize, usize) = (kani::any(), 1 << shift);
    let grow = should_grow(len, cap);
    assert!(grow || len + 1 < cap, "an empty bucket ends every search");

    let start = kani::any::<usize>() % 8;
    let mut slot = start;
    let mut seen = 0u8;
    for _ in 0..8 {
        seen |= 1 << slot;
        slot = next_slot(slot, 8);
    }
    assert!(
        seen == 0xff && slot == start,
        "a search visits every bucket"
    );

    let element = || ElemOps {
        elem_size: usize::from(kani::any::<u8>()),
        elem_align: 1 << (kani::any::<u32>() % 5),
        ..BYTE
    };
    let ops = DictOps {
        key: element(),
        val: element(),
        ..DICT_OPS
    };
    if let Some(s) = shape(16, &ops, SEEDS) {
        assert!(s.states >= prefix_size::<DictOps>());
        assert!(s.states + 16 <= s.keys && s.keys % ops.key.elem_align == 0);
        assert!(
            s.keys + 16 * ops.key.elem_size <= s.vals && s.vals % ops.val.elem_align == 0,
            "values start after the last key"
        );
        assert!(s.vals + 16 * ops.val.elem_size <= s.layout.size());
        assert!(s.layout.align() >= ops.key.elem_align.max(ops.val.elem_align));
    }
    #[cfg(kani)]
    {
        kani::cover!(
            count == 6 && checked_capacity(count) == Some(8),
            "exactly full"
        );
        kani::cover!(
            count == 7 && checked_capacity(count) == Some(16),
            "one more"
        );
        kani::cover!(checked_capacity(count).is_none(), "no such table");
        kani::cover!(
            !grow && len + 1 == (cap >> 2) * 3,
            "last entry before growth"
        );
        kani::cover!(
            ops.key.elem_size == 3 && ops.val.elem_align == 16,
            "padding"
        );
    }
}

static RETAINED: AtomicUsize = AtomicUsize::new(0);
static RELEASED: AtomicUsize = AtomicUsize::new(0);

// SAFETY: Counting does not read the slot.
unsafe extern "C" fn count_retain(_: *const u8) {
    RETAINED.store(RETAINED.load(Relaxed) + 1, Relaxed);
}

// SAFETY: Counting does not read the slot.
unsafe extern "C" fn count_release(_: *mut u8) {
    RELEASED.store(RELEASED.load(Relaxed) + 1, Relaxed);
}

/// Bytes that stand for claims, so that each retain and release counts.
const COUNTED: ElemOps = ElemOps {
    retain: Some(count_retain),
    release: Some(count_release),
    ..BYTE
};

const COUNTED_OPS: DictOps = DictOps {
    key: COUNTED,
    val: COUNTED,
    ..DICT_OPS
};

/// Insertion into the empty handle copies one entry into a new table.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(9))]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
        unexpected_final_release
    )
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        super::leaf::reject_suspect
    )
)]
pub(super) fn proof_table_first_entry() {
    let (key, val): (u8, u8) = (kani::any(), kani::any());
    RETAINED.store(0, Relaxed);
    // SAFETY: The borrowed bytes live through both calls. Each result is a
    // table with one owner and is freed once.
    unsafe {
        let dict = rt_dict_insert(EMPTY_BUFFER_HANDLE, &key, &val, &COUNTED_OPS);
        assert!(rt_dict_len(dict) == 1 && claims(dict) == 1);
        assert!(
            RETAINED.load(Relaxed) == 2,
            "the table owns its first entry"
        );
        let mut out = !val;
        assert!(rt_dict_get(dict, &key, &raw mut out) && out == val);
        free_storage::<DictOps>(dict.cast());

        let set = rt_set_insert(EMPTY_BUFFER_HANDLE, &key, &SET_OPS);
        assert!(rt_set_len(set) == 1 && rt_set_contains(set, &key));
        assert!(rt_set_remove(EMPTY_BUFFER_HANDLE, &key).is_null());
        free_storage::<SetOps>(set.cast());
    }
    no_leak();
    #[cfg(kani)]
    {
        kani::cover!(key == 0 && val == 255, "a zero key is present");
        kani::cover!(key == 255 && val == 0, "a zero value is present");
    }
}

/// Growing for the seventh entry moves the first six. The new value
/// points into the old table, so it must be copied before the move ends.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(
    kani,
    kani::unwind(9),
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
        unexpected_final_release
    ),
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        super::leaf::reject_suspect
    )
)]
pub(super) fn proof_table_growth() {
    check_growth(false);
}

/// With a second owner the original table keeps all six entries. The new
/// table takes claims on all seven, including the borrowed value.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(
    kani,
    kani::unwind(9),
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
        unexpected_final_release
    ),
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        super::leaf::reject_suspect
    )
)]
pub(super) fn proof_table_growth_shared() {
    check_growth(true);
}

// The resize visits eight old buckets. At most seven occupied buckets
// precede an empty one in the new table. Nine unwind steps include the
// loop exit in both cases, even though the new capacity is sixteen.
fn check_growth(shared: bool) {
    let entries = [(1, 10), (2, 20), (3, 30), (4, 40), (5, 50), (6, 60)];
    let old = ByteDict::new(COUNTED_OPS, entries).shared(shared).boxed();
    RETAINED.store(0, Relaxed);
    RELEASED.store(0, Relaxed);
    // SAFETY: The fixture owns one claim or two. A second claim keeps the
    // old table for the checks and the final disposal of its storage.
    unsafe {
        let val = (&raw const (*old.cast::<ByteDict>()).vals[7]).cast();
        let next = rt_dict_insert(old, &7, val, &COUNTED_OPS);
        assert!((*next).cap == 16 && rt_dict_len(next) == 7);
        assert!(claims(next) == 1, "a grown table has one owner");
        assert!(
            RETAINED.load(Relaxed) == if shared { 14 } else { 2 },
            "growth copies claims only for another owner"
        );
        assert!(RELEASED.load(Relaxed) == 0, "growth releases no entry");
        let lookup = |probe: u8| {
            let mut out = 0;
            let found = rt_dict_get(next, &probe, &raw mut out);
            assert!(found == (1..=7).contains(&probe));
            assert!(
                !found || out == if probe == 7 { 10 } else { probe * 10 },
                "growth keeps every entry"
            );
            if shared {
                let mut kept = 0;
                let present = rt_dict_get(old, &probe, &raw mut kept);
                assert!(
                    present == (1..=6).contains(&probe) && (!present || kept == probe * 10),
                    "growth keeps the original table unchanged"
                );
            }
            #[cfg(kani)]
            {
                kani::cover!(probe == 6 && found, "last original key");
                kani::cover!(probe == 7 && found, "copied from the old table");
                kani::cover!(!found, "missing key after the collision chain");
            }
        };
        #[cfg(kani)]
        lookup(kani::any());
        #[cfg(not(kani))]
        for probe in 0..=8 {
            lookup(probe);
        }
        free_storage::<DictOps>(next.cast());
        if shared {
            assert!(claims(old) == 1 && rt_dict_len(old) == 6);
            free_storage::<DictOps>(old.cast());
        }
    }
    no_leak();
}

/// A visit goes through as many blocks as there are. If each is one of them
/// and no two are the same, it reaches every entry exactly once.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_table_blocks() {
    let bits = u32::from(kani::any::<u8>() % 58);
    let blocks = 1_usize << bits;
    let (first, second): (usize, usize) = (kani::any(), kani::any());
    kani::assume(first < blocks && second < blocks);
    let (left, right) = (nth_block(first, bits), nth_block(second, bits));
    assert!(left < blocks, "a visit stays inside the table");
    assert!(
        (left == right) == (first == second),
        "a visit reaches each block once"
    );
    #[cfg(kani)]
    {
        kani::cover!(bits == 0 && left == 0, "a small table is one block");
        kani::cover!(bits == 57 && left != first, "a large one changes the order");
    }
}

/// Each entry has a key and a value, and each of them holds one claim. A
/// table without another owner gives up the claims of what it loses. A copy
/// takes new claims for what it has, and the other owner keeps its own.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(9))]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
        unexpected_final_release
    )
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        super::leaf::reject_suspect
    )
)]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::array::with_aligned_temp, byte_temp)
)]
#[cfg_attr(kani, kani::solver(minisat))]
pub(super) fn proof_table_edit_claims() {
    // Both edits start with the same two buckets. Let the solver choose
    // the operation and the owner count on that single fixture.
    #[cfg(kani)]
    check_edit_claims(kani::any(), kani::any());
    #[cfg(not(kani))]
    both_choices(|shared| both_choices(|removes| check_edit_claims(shared, removes)));
}

fn check_edit_claims(shared: bool, removes: bool) {
    let mut table = ByteDict::new(COUNTED_OPS, [(3, 15), (9, 81)]).shared(shared);
    let old = (&raw mut table).cast();
    RETAINED.store(0, Relaxed);
    RELEASED.store(0, Relaxed);
    // SAFETY: The edit consumes one claim. The fixture survives either
    // as the edited table or as the snapshot. Only the copy is freed.
    unsafe {
        let next = if removes {
            rt_dict_remove(old, &9)
        } else {
            rt_dict_insert(old, &9, &7, &COUNTED_OPS)
        };
        assert!((next != old) == shared, "only a shared table is copied");
        assert!(rt_dict_len(next) == if removes { 1 } else { 2 });
        let changed = (RETAINED.load(Relaxed), RELEASED.load(Relaxed));
        let expected = match (shared, removes) {
            (true, true) => (2, 0),
            (true, false) => (4, 0),
            (false, true) => (0, 2),
            (false, false) => (1, 1),
        };
        assert!(changed == expected, "an edit changed the wrong claims");
        assert!(claims(next) == 1, "an edit returns one claim");
        if shared {
            assert!(claims(old) == 1 && rt_dict_len(old) == 2);
        }
        // A hit retains the value, so count the edit before reading.
        // With one owner the same lookup checks the in-place result.
        let mut value = 0;
        let found = rt_dict_get(old, &9, &raw mut value);
        if shared {
            assert!(found && value == 81, "an edit preserves the snapshot value");
            free_storage::<DictOps>(next.cast());
        } else if removes {
            assert!(!found, "removal leaves the key absent");
        } else {
            assert!(found && value == 7, "replacement stores the new value");
        }
    }
    no_leak();
    #[cfg(kani)]
    {
        kani::cover!(!shared && removes, "remove in place");
        kani::cover!(!shared && !removes, "replace in place");
        kani::cover!(shared && removes, "copy without the removed entry");
        kani::cover!(shared && !removes, "copy with the new value");
    }
}

/// A copy takes claims in each column that holds references, also when the
/// other column has plain values.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(9))]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
        unexpected_final_release
    )
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        super::leaf::reject_suspect
    )
)]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::array::with_aligned_temp, byte_temp)
)]
pub(super) fn proof_table_copy_one_counted_column() {
    both_choices(|counts_values| {
        let ops = if counts_values {
            DictOps {
                val: COUNTED,
                ..DICT_OPS
            }
        } else {
            DictOps {
                key: COUNTED,
                ..DICT_OPS
            }
        };
        let mut table = ByteDict::new(ops, [(3, 15), (9, 81)]).shared(true);
        let old = (&raw mut table).cast();
        RETAINED.store(0, Relaxed);
        RELEASED.store(0, Relaxed);
        // SAFETY: The edit consumes one of the fixture's two claims. The copy
        // is freed once, and the stack storage is never released.
        unsafe {
            let next = rt_dict_remove(old, &9);
            assert!(next != old && rt_dict_len(next) == 1);
            assert!(
                RETAINED.load(Relaxed) == 1 && RELEASED.load(Relaxed) == 0,
                "a copy owns what its only counted column holds"
            );
            free_storage::<DictOps>(next.cast());
        }
        #[cfg(kani)]
        {
            kani::cover!(counts_values, "plain keys and counted values");
            kani::cover!(!counts_values, "counted keys and plain values");
        }
    });
    no_leak();
}

/// A sparse table moves its entries to a small one. A table that is not
/// sparse, or that somebody else still reads, stays as it is.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(33))]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
        unexpected_final_release
    )
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        super::leaf::reject_suspect
    )
)]
pub(super) fn proof_table_compact() {
    both_choices(|shared| {
        both_choices(|sparse| {
            if sparse {
                check_compact::<32>(shared);
            } else {
                check_compact::<16>(shared);
            }
            #[cfg(kani)]
            {
                kani::cover!(!shared && sparse, "move the entries");
                kani::cover!(shared && sparse, "another owner still reads it");
                kani::cover!(!shared && !sparse, "not sparse");
                kani::cover!(shared && !sparse, "shared and not sparse");
            }
        });
    });
}

fn check_compact<const CAP: usize>(shared: bool) {
    let entries = [(3u8, 15u8), (9, 81)];
    let old = Fixture::<_, _, _, CAP>::sized(COUNTED_OPS, entries);
    let old = old.shared(shared).boxed();
    RETAINED.store(0, Relaxed);
    RELEASED.store(0, Relaxed);
    let moves = CAP == 32 && !shared;
    // SAFETY: The compact table has the claim that it got. With another one
    // it is the old table, whose storage is freed once.
    unsafe {
        let next = Table::<DictOps>::open(old).map_or(EMPTY_BUFFER_HANDLE, |table| table.compact());
        assert!(
            !next.is_null() && rt_dict_len(next) == 2,
            "keep both entries"
        );
        assert!(
            (next != old) == moves && (*next).cap == if moves { 8 } else { CAP },
            "move only out of a sparse table without another owner"
        );
        assert!(
            claims(next) == if shared { 2 } else { 1 },
            "compaction preserves every owner"
        );
        assert!(
            RETAINED.load(Relaxed) == 0 && RELEASED.load(Relaxed) == 0,
            "moving changed a claim"
        );
        let lookup = |key: u8| {
            let mut out = 0;
            let found = rt_dict_get(next, &key, &raw mut out);
            let expected = match key {
                3 => Some(15),
                9 => Some(81),
                _ => None,
            };
            assert!(found.then_some(out) == expected, "moving keeps every entry");
            #[cfg(kani)]
            {
                kani::cover!(key == 3 && found, "first key");
                kani::cover!(key == 9 && found, "second colliding key");
                kani::cover!(!found, "absent key");
            }
        };
        #[cfg(kani)]
        lookup(kani::any());
        #[cfg(not(kani))]
        for key in [0, 3, 9, 255] {
            lookup(key);
        }
        free_storage::<DictOps>(next.cast());
    }
    no_leak();
}

// SAFETY: The table supplies two initialized bytes.
unsafe extern "C" fn same_low_bits(lhs: *const u8, rhs: *const u8) -> bool {
    // SAFETY: See above.
    unsafe { (*lhs ^ *rhs) & 0x7f == 0 }
}

/// Equal keys can differ. The stored one stays in a dictionary and in a set.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(9))]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
        unexpected_final_release
    )
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        super::leaf::reject_suspect
    )
)]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::array::with_aligned_temp, byte_temp)
)]
pub(super) fn proof_table_equal_key() {
    both_choices(|shared| {
        let val: u8 = kani::any();
        let dict_ops = DictOps {
            eq: same_low_bits,
            ..DICT_OPS
        };
        let set_ops = SetOps {
            eq: same_low_bits,
            ..SET_OPS
        };
        let mut dict = ByteDict::new(dict_ops, [(1, 15)]).shared(shared);
        let mut set = ByteSet::new(set_ops, [(1, ())]).shared(shared);
        let (d, s) = ((&raw mut dict).cast(), (&raw mut set).cast());
        // SAFETY: Each call consumes one of the fixture's claims. A copy is
        // freed once, and the stack storage is never released.
        unsafe {
            let out = rt_dict_insert(d, &0x81, &val, &dict_ops);
            assert!((out == d) != shared && rt_dict_len(out) == 1);
            let Some(view) = Table::<DictOps>::open(out) else {
                return;
            };
            let entry = view.entry(7);
            assert!(*entry.key == 1, "the stored key stays");
            assert!(*entry.val == val, "the new value replaces the old one");
            if shared {
                assert!(claims(d) == 1, "a copy releases the claim once");
                free_storage::<DictOps>(out.cast());
                assert!(dict.vals[7] == 15, "the other owner keeps its value");
            }
            let held = claims(s);
            assert!(rt_set_insert(s, &0x81, &set_ops) == s && claims(s) == held);
            assert!(set.keys[7] == 1 && set.header.len == 1);
        }
        no_leak();
        #[cfg(kani)]
        {
            kani::cover!(!shared && val == 0, "replace in place");
            kani::cover!(shared && val == 255, "replace in a copy");
        }
    });
}

#[cfg(all(feature = "kani-check", not(kani)))]
pub(super) fn smoke() {
    proof_table_capacity_and_layout();
    proof_table_first_entry();
    proof_table_growth();
    proof_table_growth_shared();
    proof_table_blocks();
    proof_table_edit_claims();
    proof_table_copy_one_counted_column();
    proof_table_compact();
    proof_table_equal_key();
}
