//! The hash table shared by `Dictionary` and `Set`. A set is a table whose
//! values have no size.
//!
//! One allocation holds the `BufferHeader`, the [`Meta`] and three columns
//! with one slot per bucket: a state byte, the key and the value. `len` counts
//! the entries and `cap` the buckets, which are a power of two.
//!
//! A key belongs in the first empty bucket at or after its hash. Removal moves
//! later entries back, so there are no tombstones and a search can stop at
//! the first empty bucket. The load limit keeps at least one bucket empty.

use std::alloc::Layout;

use finch_abi::{
    BUFFER_HEADER_SIZE, BufferHeader, EMPTY_BUFFER_HANDLE, ObjHeader, TypeDesc, TypeFlags,
    VisitCallbackFn, aligned_payload_offset, buffer_len,
};

pub(crate) mod edit;
#[cfg(test)]
mod tests;

use super::array::{self, ElemOps, ElementOwnership, alloc_array_buffer};
use super::buffer;
use super::elem::{self, Transfer};
use super::seed;
use crate::arc::header::rt_rc_inc;

pub use finch_abi::collections::{KeyEqFn, KeyHashFn};

const EMPTY: u8 = 0;
const OCCUPIED: u8 = 1;
pub(crate) const MIN_CAP: usize = 8;

/// How many neighboring buckets [`Table::for_each`] visits in one go.
const BLOCK: usize = 64;

/// The buckets of a table in the order in which a program sees them.
///
/// From the first bucket to the last, the keys would come in the order of
/// their positions. A loop that adds them to another table of this capacity
/// would fill that table from one end, in one long run that every search has
/// to walk through. The time would grow with the square of the size. Blocks in
/// the order of their reversed bits are spread evenly at every moment.
pub(crate) fn blocks(cap: usize) -> impl Iterator<Item = core::ops::Range<usize>> {
    let bits = (cap / BLOCK).checked_ilog2().unwrap_or(0);
    (0..1_usize << bits).map(move |index| {
        let start = nth_block(index, bits) * BLOCK;
        start..start + BLOCK
    })
}

/// The block that comes at `index` among `1 << bits` blocks. Each has one turn,
/// and a visit that releases the entries relies on that.
pub(crate) const fn nth_block(index: usize, bits: u32) -> usize {
    index.reverse_bits().rotate_left(bits)
}

/// The operations of one kind of table. Generated code passes a pointer to
/// this record, and every buffer keeps a copy.
pub(crate) trait TableOps: Copy + 'static {
    /// Names the collection in a trap message.
    const NAME: &'static str;
    fn key(&self) -> &ElemOps;
    fn val(&self) -> &ElemOps;
    fn hash(&self) -> KeyHashFn;
    fn eq(&self) -> KeyEqFn;
    fn descriptor(ownership: ElementOwnership) -> &'static TypeDesc;
}

/// Where the columns of one allocation start.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct Shape {
    pub(crate) seeds: [u64; 2],
    pub(crate) states: usize,
    pub(crate) keys: usize,
    pub(crate) vals: usize,
    pub(crate) layout: Layout,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct Meta<O> {
    pub(crate) ops: O,
    pub(crate) shape: Shape,
}

/// Header and metadata, which precede the columns.
pub(crate) const fn prefix_size<O>() -> usize {
    BUFFER_HEADER_SIZE + size_of::<Meta<O>>()
}

/// Describes a shareable, acyclic table. The other ownership variants change
/// only the flags.
pub(crate) const fn descriptor<O: TableOps>(type_id: u64) -> TypeDesc {
    TypeDesc {
        type_id,
        size: prefix_size::<O>(),
        align: align_of::<BufferHeader>(),
        payload_offset: 0,
        flags: TypeFlags::SHAREABLE.union(TypeFlags::VARIABLE_SIZE),
        drop_hook: None,
        destroy_fields: Some(destroy::<O>),
        visit_strong: Some(visit_strong::<O>),
        promote_children: None,
    }
}

/// The smallest table that holds `count` entries at three quarters full, or
/// `None` if no power of two is large enough.
pub(crate) fn checked_capacity(count: usize) -> Option<usize> {
    let min_buckets = count.checked_mul(4)?.checked_add(2)? / 3;
    min_buckets.max(MIN_CAP).checked_next_power_of_two()
}

pub(crate) fn capacity<O: TableOps>(count: usize) -> usize {
    checked_capacity(count).unwrap_or_else(|| {
        eprintln!("finch runtime trap: {} capacity overflow", O::NAME);
        std::process::abort();
    })
}

/// Whether a table with `len` entries needs more buckets for another one.
#[inline]
pub(crate) const fn should_grow(len: usize, cap: usize) -> bool {
    len >= (cap >> 2) * 3
}

/// The bucket after `slot`. The last one is followed by the first.
#[inline]
pub(crate) const fn next_slot(slot: usize, cap: usize) -> usize {
    (slot + 1) & (cap - 1)
}

pub(crate) fn shape<O: TableOps>(cap: usize, ops: &O, seeds: [u64; 2]) -> Option<Shape> {
    let (key, val) = (ops.key(), ops.val());
    assert!(cap.is_power_of_two() && cap >= MIN_CAP);
    assert!(key.elem_align.is_power_of_two() && val.elem_align.is_power_of_two());

    let states = prefix_size::<O>();
    let keys = aligned_payload_offset(states.checked_add(cap)?, key.elem_align);
    let keys_end = keys.checked_add(cap.checked_mul(key.elem_size)?)?;
    let vals = aligned_payload_offset(keys_end, val.elem_align);
    let size = vals.checked_add(cap.checked_mul(val.elem_size)?)?;
    let align = align_of::<BufferHeader>()
        .max(key.elem_align)
        .max(val.elem_align);
    Some(Shape {
        seeds,
        states,
        keys,
        vals,
        layout: Layout::from_size_align(size, align).ok()?,
    })
}

/// The key and value slots of one bucket, or two such slots elsewhere.
#[derive(Clone, Copy)]
pub(crate) struct Entry {
    pub(crate) key: *mut u8,
    pub(crate) val: *mut u8,
}

impl Entry {
    /// Names a borrowed key and value. An edit only reads them.
    pub(crate) fn borrowed(key: *const u8, val: *const u8) -> Self {
        Self {
            key: key.cast_mut(),
            val: val.cast_mut(),
        }
    }
}

/// A live table with its metadata. This is a borrowed view. It holds no claim
/// and its methods release one only where they say so.
#[derive(Clone, Copy)]
pub(crate) struct Table<O> {
    pub(crate) buf: *mut BufferHeader,
    pub(crate) meta: Meta<O>,
}

impl<O: TableOps> Table<O> {
    /// Allocates a local table without entries, with the seeds of the program.
    pub(crate) fn allocate(cap: usize, ops: O) -> Self {
        Self::allocate_with(cap, ops, seed::for_table(cap))
    }

    /// [`Self::allocate`] with given seeds.
    pub(crate) fn allocate_with(cap: usize, ops: O, seeds: [u64; 2]) -> Self {
        let Some(shape) = shape(cap, &ops, seeds) else {
            eprintln!("finch runtime trap: {} allocation size overflow", O::NAME);
            std::process::abort();
        };
        let ownership = ops.key().ownership.pair(ops.val().ownership);
        let meta = Meta { ops, shape };
        // SAFETY: The layout has room for the header, the metadata and `cap`
        // state bytes. An empty bucket is not read.
        // KANI: proof_table_first_entry
        unsafe {
            let buf = buffer::allocate(shape.layout, O::descriptor(ownership), 0, cap);
            let base = buf.cast::<u8>();
            base.add(BUFFER_HEADER_SIZE).cast::<Meta<O>>().write(meta);
            base.add(shape.states).write_bytes(EMPTY, cap);
            Self { buf, meta }
        }
    }

    /// Returns `None` for the empty handle.
    ///
    /// # Safety
    /// `buf` must be null or a live table of kind `O` that stays live while
    /// the view is used. Nobody else may write to it in that time.
    #[inline]
    // KANI: proof_dict_lookup_wrappers
    pub(crate) unsafe fn open(buf: *const BufferHeader) -> Option<Self> {
        if buf.is_null() {
            return None;
        }
        let buf = buf.cast_mut();
        // SAFETY: Every table stores its metadata right after the header.
        // KANI: proof_dict_lookup_wrappers
        let meta = unsafe { *buf.cast::<u8>().add(BUFFER_HEADER_SIZE).cast::<Meta<O>>() };
        Some(Self { buf, meta })
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        // SAFETY: A view names a live table.
        // KANI: proof_dict_live_entries
        unsafe { (*self.buf).len }
    }

    #[inline]
    pub(crate) fn cap(&self) -> usize {
        // SAFETY: A view names a live table.
        // KANI: proof_dict_lookup_wrappers
        unsafe { (*self.buf).cap }
    }

    /// # Safety
    /// `slot` must be less than the capacity.
    #[inline]
    // KANI: proof_dict_lookup_wrappers
    unsafe fn state(&self, slot: usize) -> *mut u8 {
        // SAFETY: The column holds one state byte per bucket.
        // KANI: proof_dict_lookup_wrappers
        unsafe { self.buf.cast::<u8>().add(self.meta.shape.states + slot) }
    }

    /// # Safety
    /// `slot` must be less than the capacity.
    #[inline]
    // KANI: proof_dict_lookup_wrappers
    pub(crate) unsafe fn entry(&self, slot: usize) -> Entry {
        let Meta { ops, shape } = &self.meta;
        let base = self.buf.cast::<u8>();
        // SAFETY: Both columns hold one element per bucket.
        // KANI: proof_dict_lookup_wrappers
        unsafe {
            Entry {
                key: base.add(shape.keys + slot * ops.key().elem_size),
                val: base.add(shape.vals + slot * ops.val().elem_size),
            }
        }
    }

    /// The bucket where the search for `key` starts.
    ///
    /// # Safety
    /// `key` must point to an initialized key of this table's type.
    #[inline]
    // KANI: proof_dict_lookup_wrappers
    unsafe fn home(&self, key: *const u8) -> usize {
        let [seed0, seed1] = self.meta.shape.seeds;
        // SAFETY: The callback was made for this key type.
        // KANI: proof_dict_lookup_wrappers
        let hash = unsafe { (self.meta.ops.hash())(key, seed0, seed1) };
        (hash as usize) & (self.cap() - 1)
    }

    /// Searches for the bucket with `key`. If there is none, the error names
    /// the empty bucket where the key belongs.
    ///
    /// # Safety
    /// `key` must point to an initialized key of this table's type.
    // KANI: proof_dict_lookup_wrappers
    pub(crate) unsafe fn find(&self, key: *const u8) -> Result<usize, usize> {
        let cap = self.cap();
        // SAFETY: The caller supplies a key. Each slot is below `cap`, and
        // only the key of an occupied one is compared.
        // KANI: proof_dict_lookup_wrappers
        unsafe {
            let mut slot = self.home(key);
            while *self.state(slot) == OCCUPIED {
                if (self.meta.ops.eq())(self.entry(slot).key, key) {
                    return Ok(slot);
                }
                slot = next_slot(slot, cap);
            }
            Err(slot)
        }
    }

    /// Calls `visit` for each occupied bucket until it returns false. Returns
    /// whether it reached the end.
    ///
    /// `visit` must not edit this table. The caller's claim prevents that,
    /// since an edit through another claim makes a copy.
    pub(crate) fn all(&self, visit: impl FnMut(usize, Entry) -> bool) -> bool {
        self.all_in(0..usize::MAX, visit)
    }

    /// [`Self::all`] for the buckets in `range`.
    fn all_in(
        &self,
        range: core::ops::Range<usize>,
        mut visit: impl FnMut(usize, Entry) -> bool,
    ) -> bool {
        for slot in range.start..range.end.min(self.cap()) {
            // SAFETY: `slot` is below the capacity of a live table.
            // KANI: proof_dict_live_entries
            let entry = unsafe { (*self.state(slot) == OCCUPIED).then(|| self.entry(slot)) };
            if entry.is_some_and(|entry| !visit(slot, entry)) {
                return false;
            }
        }
        true
    }

    /// Calls `visit` for each entry in the order of [`blocks`]. See [`Self::all`].
    pub(crate) fn for_each(&self, mut visit: impl FnMut(Entry)) {
        for block in blocks(self.cap()) {
            self.all_in(block, |_, entry| {
                visit(entry);
                true
            });
        }
    }

    /// # Safety
    /// `entry` must own a key and a value of this table's types.
    // KANI: proof_dict_release_children
    unsafe fn release(&self, entry: Entry) {
        // SAFETY: The caller gives up both claims.
        // KANI: proof_dict_release_children
        unsafe {
            elem::release(self.meta.ops.key(), entry.key);
            elem::release(self.meta.ops.val(), entry.val);
        }
    }
}

/// Whether `key` is in a table. Null is the empty table.
///
/// # Safety
/// `buf` must be null or a live table of kind `O`. `key` must point to an
/// initialized key of its type.
// KANI: proof_dict_lookup_wrappers
pub(crate) unsafe fn contains<O: TableOps>(buf: *const BufferHeader, key: *const u8) -> bool {
    // SAFETY: The caller keeps the table live for the call.
    // KANI: proof_dict_lookup_wrappers
    unsafe { buffer_len(buf) > 0 && Table::<O>::open(buf).is_some_and(|t| t.find(key).is_ok()) }
}

/// Adds a copy of `entry` to `buf`, consuming one claim on it. An equal key
/// stays, and its value is replaced. A value without bytes is already equal,
/// so a set that holds the key is returned as it is. See [`Table::insert`]
/// for `more`.
///
/// # Safety
/// `buf` must be null or a live table of kind `O` with a claim that belongs to
/// the caller. `ops` and `entry` must match it, and `entry` stays initialized
/// until it has been copied.
// KANI: proof_dict_unique_edit
pub(crate) unsafe fn insert<O: TableOps>(
    buf: *mut BufferHeader,
    ops: &O,
    entry: Entry,
    more: usize,
) -> *mut BufferHeader {
    // SAFETY: The caller transfers its claim and supplies a matching entry.
    // KANI: proof_dict_unique_edit
    unsafe {
        let Some(table) = Table::<O>::open(buf) else {
            return Table::singleton(*ops, entry);
        };
        match table.find(entry.key) {
            Ok(_) if ops.val().elem_size == 0 => buf,
            Ok(slot) => table.replace(slot, entry.val),
            Err(vacant) => table.insert(vacant, entry, more),
        }
    }
}

/// Inserts `entry` if absent or removes it if present using a single hash probe.
/// Consumes one claim on `buf` and returns the resulting owned handle.
///
/// # Safety
/// The caller transfers its claim on `buf` and supplies an initialized `entry`
/// matching `ops`.
// KANI: proof_set_symmetric_difference
pub(crate) unsafe fn toggle<O: TableOps>(
    buf: *mut BufferHeader,
    ops: &O,
    entry: Entry,
) -> *mut BufferHeader {
    // SAFETY: The caller transfers its claim and supplies a matching entry.
    // KANI: proof_set_symmetric_difference
    unsafe {
        let Some(table) = Table::<O>::open(buf) else {
            return Table::singleton(*ops, entry);
        };
        match table.find(entry.key) {
            Ok(found) => table.remove_at(found),
            Err(vacant) => table.insert(vacant, entry, 0),
        }
    }
}

/// Adds the entries of `rhs` to `lhs`, consuming one claim on `lhs` and
/// borrowing `rhs`. The result keeps the storage of a unique `lhs`. An empty
/// `lhs` takes a claim on `rhs` instead.
///
/// # Safety
/// `lhs` and `rhs` must be null or live tables of kind `O` with the same
/// types. If both name one buffer, `rhs` must have its own claim.
// KANI: proof_dict_merge_right_wins
pub(crate) unsafe fn merge<O: TableOps>(
    lhs: *mut BufferHeader,
    rhs: *const BufferHeader,
) -> *mut BufferHeader {
    // SAFETY: `rhs` has its own claim, so an edit of `out` never writes to
    // it. Each insertion consumes the previous result.
    // KANI: proof_dict_merge_right_wins
    unsafe {
        let Some(table) = Table::<O>::open(rhs) else {
            return lhs;
        };
        if lhs.is_null() {
            rt_rc_inc(table.buf.cast());
            return table.buf;
        }
        let (mut out, mut more) = (lhs, table.len());
        table.for_each(|entry| {
            more -= 1;
            out = insert(out, &table.meta.ops, entry, more);
        });
        out
    }
}

/// Copies one column into a newly owned `Array`, in the order of [`blocks`]. `pick`
/// names the column by its operations and the slot in an entry.
///
/// # Safety
/// `buf` must be null or a live table of kind `O`. `pick` must return a slot
/// of the given entry together with the matching operations.
// KANI: proof_dict_projection_arrays
pub(crate) unsafe fn column<O: TableOps>(
    buf: *const BufferHeader,
    pick: impl Fn(&O, Entry) -> (ElemOps, *mut u8),
) -> *mut BufferHeader {
    let mut out = EMPTY_BUFFER_HANDLE;
    // SAFETY: The caller keeps the table live. The new array has no other
    // owner and takes a copy of one initialized element at a time.
    // KANI: proof_dict_projection_arrays
    unsafe {
        if let Some(table) = Table::<O>::open(buf) {
            table.for_each(|entry| {
                let (ops, slot) = pick(&table.meta.ops, entry);
                if out.is_null() {
                    out = alloc_array_buffer(table.len(), ops);
                }
                out = array::extend(out, &ops, slot, 1, Transfer::Copy);
            });
        }
    }
    out
}

/// Frees the allocation without releasing any entry.
///
/// # Safety
/// `obj` must be null or a table of kind `O` that is not used again. Its
/// entries have been moved, released or handled by the cycle collector.
// KANI: proof_table_first_entry
pub(crate) unsafe fn free_storage<O: TableOps>(obj: *mut ObjHeader) {
    // SAFETY: The metadata records the layout of this allocation.
    // KANI: proof_table_first_entry
    unsafe {
        if let Some(table) = Table::<O>::open(obj.cast()) {
            buffer::free(obj, table.meta.shape.layout);
        }
    }
}

extern "C" fn destroy<O: TableOps>(payload: *mut u8) {
    // SAFETY: The last claim is gone, and a table starts at its header. Each
    // entry is released once, and then nothing refers to the storage.
    // KANI: proof_dict_release_children
    unsafe {
        let Some(table) = Table::<O>::open(payload.cast()) else {
            return;
        };
        let ops = &table.meta.ops;
        if ops.key().release.is_some() || ops.val().release.is_some() {
            table.for_each(|entry| table.release(entry));
        }
        free_storage::<O>(payload.cast());
    }
}

extern "C" fn visit_strong<O: TableOps>(payload: *mut u8, cb: VisitCallbackFn, ctx: *mut u8) {
    // SAFETY: The collector passes the start of a live table.
    // KANI: proof_dict_visit_children
    unsafe { visit_range::<O>(payload.cast(), 0..usize::MAX, cb, ctx) };
}

/// Visits the entries of the buckets in `range` and returns the capacity.
///
/// # Safety
/// `buf` is null or a live table of kind `O` that nobody changes during the
/// call.
// KANI: proof_dict_visit_children
pub(crate) unsafe fn visit_range<O: TableOps>(
    buf: *const BufferHeader,
    range: core::ops::Range<usize>,
    cb: VisitCallbackFn,
    ctx: *mut u8,
) -> usize {
    // SAFETY: The caller lends a live table.
    // KANI: proof_dict_visit_children
    let Some(table) = (unsafe { Table::<O>::open(buf) }) else {
        return 0;
    };
    let ops = &table.meta.ops;
    let (key, val) = (ops.key().visit_strong, ops.val().visit_strong);
    if key.is_none() && val.is_none() {
        return 0;
    }
    table.all_in(range, |_, entry| {
        // SAFETY: An occupied bucket holds an initialized key and value.
        // KANI: proof_dict_visit_children
        unsafe {
            if let Some(visit) = key {
                visit(entry.key, cb, ctx);
            }
            if let Some(visit) = val {
                visit(entry.val, cb, ctx);
            }
        }
        true
    });
    table.cap()
}
