//! Two eight-bucket byte sets in place of the heap. The solver forgets the
//! contents of a raw allocation and would follow every possible callback in
//! it. `proof_table_first_entry`, `proof_table_growth` and
//! `proof_set_subtract_larger` run the real allocation.

use super::{SEEDS, SET_OPS};
use crate::arc::header::{record_allocation, record_deallocation};
use crate::collections::set::SetOps;
use crate::collections::table::{Meta, Shape, Table, TableOps, shape};
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicIsize, AtomicPtr, AtomicUsize, Ordering::Relaxed};
use finch_abi::{BufferHeader, ObjHeader};
use std::alloc::Layout;

// Unlike `ByteSet`, this has no field of size zero, which CBMC rejects in
// a static. A `MaybeUninit` would hide the fields from it again.
#[repr(C)]
struct Storage {
    header: BufferHeader,
    meta: Meta<SetOps>,
    states: [u8; 8],
    keys: [u8; 8],
}

struct Slot {
    set: UnsafeCell<Storage>,
    live: AtomicBool,
}

// SAFETY: A proof has one thread.
unsafe impl Sync for Slot {}

static SLOTS: [Slot; 2] = [const {
    Slot {
        set: UnsafeCell::new(Storage {
            header: BufferHeader {
                header: ObjHeader {
                    count: AtomicIsize::new(0),
                    tagged_desc: AtomicPtr::new(core::ptr::null_mut()),
                },
                len: 0,
                cap: 0,
                foreign_borrows: AtomicUsize::new(0),
            },
            meta: Meta {
                ops: SET_OPS,
                shape: Shape {
                    seeds: SEEDS,
                    states: 0,
                    keys: 0,
                    vals: 0,
                    layout: Layout::new::<Storage>(),
                },
            },
            states: [0; 8],
            keys: [0; 8],
        }),
        live: AtomicBool::new(false),
    }
}; 2];

pub(in crate::kani_proofs) fn allocate<O: TableOps>(
    cap: usize,
    ops: O,
    seeds: [u64; 2],
) -> Table<O> {
    let shape = shape(cap, &ops, seeds);
    assert!(cap == 8 && ops.val().elem_size == 0);
    let Some(shape) = shape.filter(|s| s.layout == Layout::new::<Storage>()) else {
        panic!("only byte sets fit here")
    };
    let slot = usize::from(SLOTS[0].live.load(Relaxed));
    assert!(!SLOTS[slot].live.load(Relaxed), "two tables at most");
    SLOTS[slot].live.store(true, Relaxed);
    record_allocation();
    let ownership = ops.key().ownership.pair(ops.val().ownership);
    let meta = Meta { ops, shape };
    let set = SLOTS[slot].set.get();
    // SAFETY: The free slot has the layout of the table, and `O` is
    // `SetOps`, so both names of the metadata type are the same.
    unsafe {
        (&raw mut (*set).header).write(BufferHeader::new_local(O::descriptor(ownership), 0, cap));
        (&raw mut (*set).meta).cast::<Meta<O>>().write(meta);
        (&raw mut (*set).states).write([0; 8]);
    }
    Table {
        buf: set.cast(),
        meta,
    }
}

// SAFETY: The caller gives up a table made by `allocate`.
pub(in crate::kani_proofs) unsafe fn free<O: TableOps>(obj: *mut ObjHeader) {
    for slot in &SLOTS {
        if core::ptr::addr_eq(slot.set.get(), obj) {
            assert!(slot.live.swap(false, Relaxed), "free a table once");
            record_deallocation();
            return;
        }
    }
    panic!("free only tables from the arena");
}
