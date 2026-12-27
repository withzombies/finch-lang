//! Heap object and Copy-on-Write buffer headers shared between codegen and `finch-rt`.
//!
//! Layout (`guide/src/stdlib/intro.md#value-vs-reference-semantics`):
//! - `ObjHeader` is 16 bytes on 64-bit targets:
//!   - `count: AtomicIsize` — positive (`+n`) for task-local count `n`, negative
//!     (`-n`) for shared atomic count `n`, zero (`0`) for dead/deallocating.
//!   - `tagged_desc: AtomicPtr<TypeDesc>` — 8-byte aligned `*const TypeDesc`
//!     with 2 cycle-color bits (`bits 0..=1`) and 1 `buffered` bit (`bit 2`)
//!     packed into the low 3 bits while preserving pointer provenance.
//! - `BufferHeader` starts with an embedded `ObjHeader` at offset 0 followed by
//!   `len: usize`, `cap: usize`, and `foreign_borrows: AtomicUsize`. A null
//!   `*mut BufferHeader` represents an empty `String`, `Array`, `Dictionary`, or `Set`.

use core::mem::{align_of, offset_of, size_of};
use core::sync::atomic::{AtomicIsize, AtomicPtr, AtomicUsize, Ordering};

use crate::descriptor::TypeDesc;

/// Bitmask covering the 3 low tag bits packed inside `ObjHeader::tagged_desc`.
pub const DESC_TAG_MASK: usize = 0b111;
/// Bitmask covering the 2 cycle-collector color bits (`bits 0..=1`).
pub const DESC_COLOR_MASK: usize = 0b011;
/// Bit flag indicating the object is currently buffered in a task's suspect list (`bit 2`).
pub const DESC_BUFFERED_BIT: usize = 0b100;

/// Maximum safe strong reference count before overflow traps.
pub const MAX_STRONG_COUNT: usize = (isize::MAX as usize) >> 1;

/// The count of an object that lasts as long as the program, such as a text
/// literal. Nobody counts its owners, so it can be in read-only memory and
/// tasks that use it do not meet. It is negative like the count of a shared
/// object, and too large for one, so an edit makes a copy.
pub const UNCOUNTED: isize = isize::MIN;

/// Size in bytes of `ObjHeader` (16 bytes on 64-bit targets).
pub const OBJ_HEADER_SIZE: usize = size_of::<ObjHeader>();
/// Alignment in bytes of `ObjHeader` (8 bytes on 64-bit targets).
pub const OBJ_HEADER_ALIGN: usize = align_of::<ObjHeader>();

/// Bytes that two processors should not write at the same time.
///
/// Memory moves between processors in cache lines. Two counters in one line
/// slow each other down although nobody shares them. A line is 128 bytes on
/// Apple processors, also where Linux on them reports 64. On x64 a line has
/// 64 bytes and the processor fetches it together with its neighbor. One
/// value for every target keeps the layout of an object the same everywhere.
pub const CACHE_LINE_BYTES: usize = 128;

/// Where the value of a `Mutex` starts in its object. The lock is between the
/// object header and the value. The runtime checks that it fits.
pub const MUTEX_VALUE_OFFSET: usize = OBJ_HEADER_SIZE + 128;

/// Size in bytes of `BufferHeader` (40 bytes on 64-bit targets).
pub const BUFFER_HEADER_SIZE: usize = size_of::<BufferHeader>();

/// Null pointer sentinel representing an empty Copy-on-Write buffer.
pub const EMPTY_BUFFER_HANDLE: *mut BufferHeader = core::ptr::null_mut();

/// Null pointer sentinel representing an absent heap object handle.
pub const EMPTY_OBJ_HANDLE: *mut ObjHeader = core::ptr::null_mut();

/// Counting mode of an `ObjHeader`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RcMode {
    /// Owned exclusively by one task (positive count).
    Local,
    /// Shared across tasks using atomic count updates (negative count).
    Shared,
    /// Final strong count reached zero; object is being destroyed.
    Dead,
}

/// Bacon–Rajan 4-color cycle-collection state packed into the low 2 bits of
/// `ObjHeader::tagged_desc`.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CycleColor {
    /// In use or free of cycles (default).
    Black = 0,
    /// Possible member of a garbage cycle (trial-deletion mark).
    Gray = 1,
    /// Proven member of a garbage cycle awaiting sweep.
    White = 2,
    /// Possible root of a cycle recorded in the task's suspect buffer.
    Purple = 3,
}

impl CycleColor {
    /// Converts the low 2 tag bits into a `CycleColor`.
    #[inline]
    pub const fn from_bits(bits: usize) -> Self {
        match bits & DESC_COLOR_MASK {
            0 => Self::Black,
            1 => Self::Gray,
            2 => Self::White,
            _ => Self::Purple,
        }
    }

    /// Returns the 2-bit integer encoding of this color.
    #[inline]
    pub const fn as_bits(self) -> usize {
        self as usize
    }
}

/// Computes the smallest offset `>= header_size` aligned to `payload_align`.
///
/// Panics if `payload_align` is not a non-zero power of two or on arithmetic overflow.
#[inline]
pub const fn aligned_payload_offset(header_size: usize, payload_align: usize) -> usize {
    assert!(
        payload_align != 0 && payload_align.is_power_of_two(),
        "payload alignment must be a non-zero power of two"
    );
    let mask = payload_align - 1;
    assert!(header_size <= usize::MAX - mask, "payload offset overflow");
    (header_size + mask) & !mask
}

/// Packs an 8-byte-aligned `*const TypeDesc` with a `CycleColor` and `buffered`
/// bit in its low 3 bits while preserving strict pointer provenance.
///
/// Panics if `desc` is not 8-byte aligned.
#[inline]
pub fn pack_tagged_desc(desc: *const TypeDesc, color: CycleColor, buffered: bool) -> *mut TypeDesc {
    assert_eq!(
        desc.addr() & DESC_TAG_MASK,
        0,
        "TypeDesc pointer must be at least 8-byte aligned"
    );
    let tag = color.as_bits() | if buffered { DESC_BUFFERED_BIT } else { 0 };
    desc.cast_mut()
        .map_addr(|addr| (addr & !DESC_TAG_MASK) | tag)
}

/// Extracts the unmasked `*const TypeDesc` from a tagged descriptor pointer
/// while preserving pointer provenance.
#[inline]
pub fn unpack_desc_ptr(tagged: *mut TypeDesc) -> *const TypeDesc {
    tagged.map_addr(|addr| addr & !DESC_TAG_MASK).cast_const()
}

/// Extracts the `CycleColor` from a tagged descriptor pointer.
#[inline]
pub fn unpack_cycle_color(tagged: *mut TypeDesc) -> CycleColor {
    CycleColor::from_bits(tagged.addr())
}

/// Extracts the `buffered` bit from a tagged descriptor pointer.
#[inline]
pub fn unpack_buffered(tagged: *mut TypeDesc) -> bool {
    (tagged.addr() & DESC_BUFFERED_BIT) != 0
}

/// Common 16-byte ARC object header placed at offset 0 of every Finch heap
/// object and Copy-on-Write buffer.
#[repr(C)]
#[derive(Debug)]
pub struct ObjHeader {
    /// Signed atomic reference count/mode word:
    /// - `> 0`: `Local` with strong count `count as usize`
    /// - `< 0`: `Shared` with strong count `count.unsigned_abs()`
    /// - `== 0`: `Dead`
    /// - [`UNCOUNTED`]: `Shared`, and nobody writes to the header
    pub count: AtomicIsize,
    /// Tagged pointer to static `TypeDesc` with low 3 bits storing
    /// `(color: 2 bits) | (buffered: 1 bit)`.
    pub tagged_desc: AtomicPtr<TypeDesc>,
}

impl ObjHeader {
    /// Initializes a new task-local object header with strong count `1`,
    /// `CycleColor::Black`, and `buffered = false`.
    #[inline]
    pub fn new_local(desc: *const TypeDesc) -> Self {
        Self {
            count: AtomicIsize::new(1),
            tagged_desc: AtomicPtr::new(pack_tagged_desc(desc, CycleColor::Black, false)),
        }
    }

    /// Initializes a new shared object header with atomic strong count `1`
    /// (encoded as `-1`), `CycleColor::Black`, and `buffered = false`.
    #[inline]
    pub fn new_shared(desc: *const TypeDesc) -> Self {
        Self {
            count: AtomicIsize::new(-1),
            tagged_desc: AtomicPtr::new(pack_tagged_desc(desc, CycleColor::Black, false)),
        }
    }

    /// Loads the raw signed count/mode word with the given memory ordering.
    #[inline]
    pub fn raw_count_word(&self, order: Ordering) -> isize {
        self.count.load(order)
    }

    /// Returns the current counting mode (`Local`, `Shared`, or `Dead`).
    #[inline]
    pub fn mode(&self, order: Ordering) -> RcMode {
        let word = self.count.load(order);
        if word > 0 {
            RcMode::Local
        } else if word < 0 {
            RcMode::Shared
        } else {
            RcMode::Dead
        }
    }

    /// Returns the current strong reference count magnitude (`0` when dead).
    #[inline]
    pub fn strong_count(&self, order: Ordering) -> usize {
        self.count.load(order).unsigned_abs()
    }

    /// Returns `true` if the object is currently in `Local` mode.
    #[inline]
    pub fn is_local(&self, order: Ordering) -> bool {
        self.count.load(order) > 0
    }

    /// Returns `true` if the object is currently in `Shared` (atomic) mode.
    #[inline]
    pub fn is_shared(&self, order: Ordering) -> bool {
        self.count.load(order) < 0
    }

    /// Whether this object lasts as long as the program, see [`UNCOUNTED`].
    #[inline]
    pub fn is_uncounted(&self) -> bool {
        self.count.load(Ordering::Relaxed) == UNCOUNTED
    }

    /// Returns `true` if the strong reference count is exactly 1 (either
    /// `Local(1)` or `Shared(1)`), using `Acquire` ordering to synchronize with
    /// prior remote releases (`guide/src/stdlib/intro.md#value-vs-reference-semantics`).
    #[inline]
    pub fn is_unique(&self) -> bool {
        let word = self.count.load(Ordering::Acquire);
        word == 1 || word == -1
    }

    /// Returns the untagged `*const TypeDesc` pointer, preserving provenance.
    #[inline]
    pub fn desc_ptr(&self) -> *const TypeDesc {
        unpack_desc_ptr(self.tagged_desc.load(Ordering::Relaxed))
    }

    /// Returns a reference to the object's `TypeDesc`.
    ///
    /// # Safety
    /// The `ObjHeader` must hold a valid, non-null pointer to a live `TypeDesc`
    /// that remains immutable and valid for shared reads throughout `'a`.
    // SAFETY: The caller provides a live descriptor for the returned borrow.
    // KANI: proof_obj_header_3bit_tag_roundtrip
    // Kani 0.68 cannot validate the optional function pointers in TypeDesc.
    // Check alignment and allocation bounds here. The caller still owes
    // initialized, immutable metadata and the lifetime of every callback.
    #[cfg_attr(kani, kani::requires(self.desc_ptr().is_aligned() && kani::mem::is_inbounds(self.desc_ptr())))]
    #[inline]
    pub unsafe fn desc<'a>(&self) -> &'a TypeDesc {
        let ptr = self.desc_ptr();
        // SAFETY: Caller guarantees `ptr` is non-null, aligned, and points to a
        // valid `TypeDesc` alive for `'a`.
        // KANI: proof_obj_header_3bit_tag_roundtrip
        unsafe { &*ptr }
    }

    /// Reads the low 3 tag bits (`color | buffered`).
    #[inline]
    pub fn tag_bits(&self) -> usize {
        self.tagged_desc.load(Ordering::Relaxed).addr() & DESC_TAG_MASK
    }

    /// Reads the 2-bit cycle collector color.
    #[inline]
    pub fn cycle_color(&self) -> CycleColor {
        unpack_cycle_color(self.tagged_desc.load(Ordering::Relaxed))
    }

    /// Updates the 2-bit cycle collector color in one non-RMW store while
    /// preserving `TypeDesc` pointer provenance and the `buffered` flag.
    ///
    /// Cycle colors are mutated exclusively on task-local (`count > 0`) objects.
    #[inline]
    pub fn set_cycle_color(&self, color: CycleColor) {
        let cur = self.tagged_desc.load(Ordering::Relaxed);
        let updated = cur.map_addr(|addr| (addr & !DESC_COLOR_MASK) | color.as_bits());
        self.tagged_desc.store(updated, Ordering::Relaxed);
    }

    /// Reads the `buffered` suspect-list bit.
    #[inline]
    pub fn is_buffered(&self) -> bool {
        unpack_buffered(self.tagged_desc.load(Ordering::Relaxed))
    }

    /// Updates the `buffered` suspect-list bit in one non-RMW store while
    /// preserving `TypeDesc` pointer provenance and cycle color.
    ///
    /// Suspect buffering is mutated exclusively on task-local (`count > 0`) objects.
    #[inline]
    pub fn set_buffered(&self, buffered: bool) {
        let cur = self.tagged_desc.load(Ordering::Relaxed);
        let updated = cur.map_addr(|addr| {
            if buffered {
                addr | DESC_BUFFERED_BIT
            } else {
                addr & !DESC_BUFFERED_BIT
            }
        });
        self.tagged_desc.store(updated, Ordering::Relaxed);
    }

    /// Updates both the 2-bit cycle collector color and the `buffered`
    /// suspect-list bit in one non-RMW store while preserving `TypeDesc`
    /// pointer provenance.
    ///
    /// Mutated exclusively on task-local (`count > 0`) objects.
    #[inline]
    pub fn set_color_and_buffered(&self, color: CycleColor, buffered: bool) {
        let cur = self.tagged_desc.load(Ordering::Relaxed);
        let tag = color.as_bits() | if buffered { DESC_BUFFERED_BIT } else { 0 };
        let updated = cur.map_addr(|addr| (addr & !DESC_TAG_MASK) | tag);
        self.tagged_desc.store(updated, Ordering::Relaxed);
    }
}

/// Header for variable-length Copy-on-Write buffers (`String`, `Array`,
/// `Dictionary`, `Set`).
///
/// Because `header` is at byte offset 0 of this `#[repr(C)]` struct, any
/// non-null `*mut BufferHeader` can be passed uniformly to ARC entry points
/// expecting `*mut ObjHeader`.
#[repr(C)]
#[derive(Debug)]
pub struct BufferHeader {
    /// Common 16-byte ARC object header at offset 0.
    pub header: ObjHeader,
    /// Number of initialized elements (or UTF-8 bytes for `String`).
    pub len: usize,
    /// Allocated capacity in elements (or UTF-8 bytes for `String`).
    pub cap: usize,
    /// Count of active pinned FFI borrows prohibiting in-place mutation,
    /// relocation, or lazy demotion (`guide/src/json-and-rust-interop.md#importing-rust-crates-via-finchtoml`, `guide/src/stdlib/intro.md#value-vs-reference-semantics`).
    pub foreign_borrows: AtomicUsize,
}

impl BufferHeader {
    /// Initializes a local buffer header with count `1` and zero foreign borrows.
    #[inline]
    pub fn new_local(desc: *const TypeDesc, len: usize, cap: usize) -> Self {
        debug_assert!(len <= cap, "buffer len must not exceed cap");
        Self {
            header: ObjHeader::new_local(desc),
            len,
            cap,
            foreign_borrows: AtomicUsize::new(0),
        }
    }

    /// Initializes a shared buffer header with atomic count `1` and zero foreign borrows.
    #[inline]
    pub fn new_shared(desc: *const TypeDesc, len: usize, cap: usize) -> Self {
        debug_assert!(len <= cap, "buffer len must not exceed cap");
        Self {
            header: ObjHeader::new_shared(desc),
            len,
            cap,
            foreign_borrows: AtomicUsize::new(0),
        }
    }

    /// Returns `true` when this buffer has strong count `1` and zero active
    /// foreign borrows, making it eligible for CoW in-place mutation or demotion.
    #[inline]
    pub fn is_uniquely_owned(&self) -> bool {
        self.header.is_unique() && self.foreign_borrows.load(Ordering::Acquire) == 0
    }

    /// Return the previous count, leaving it untouched if the adjustment
    /// would wrap. A transient zero could permit mutation with live borrows.
    /// `fetch_update` reports the previous value on both success and refusal.
    #[inline]
    pub(crate) fn fetch_adjust_borrows(&self, delta: isize) -> usize {
        self.foreign_borrows
            .fetch_update(Ordering::AcqRel, Ordering::Relaxed, |pins| {
                pins.checked_add_signed(delta)
            })
            .unwrap_or_else(core::convert::identity)
    }

    /// Records a new pinned FFI borrow, returning the new borrow count. An
    /// object that nobody counts needs no pin, since nobody edits or frees it.
    ///
    /// Panics on counter overflow without changing the count.
    #[inline]
    pub fn acquire_foreign_borrow(&self) -> usize {
        if self.header.is_uncounted() {
            return 1;
        }
        let prev = self.fetch_adjust_borrows(1);
        assert!(prev < usize::MAX, "foreign_borrows counter overflow");
        prev + 1
    }

    /// Releases a previously pinned FFI borrow, returning the remaining borrow count.
    ///
    /// Panics on underflow without changing the count.
    #[inline]
    pub fn release_foreign_borrow(&self) -> usize {
        if self.header.is_uncounted() {
            return 0;
        }
        let prev = self.fetch_adjust_borrows(-1);
        assert!(prev > 0, "foreign_borrows counter underflow");
        prev - 1
    }

    /// Byte offset from the start of `BufferHeader` to the first element of
    /// alignment `elem_align`.
    #[inline]
    pub const fn data_offset(elem_align: usize) -> usize {
        aligned_payload_offset(BUFFER_HEADER_SIZE, elem_align)
    }
}

/// Returns `true` if `ptr` represents an empty CoW buffer (the null-handle convention).
#[inline]
pub fn is_empty_buffer_handle(ptr: *const BufferHeader) -> bool {
    ptr.is_null()
}

/// Read both dimensions at the one raw metadata boundary. Inlining lets a
/// caller that only needs a length or capacity discard the other load.
///
/// # Safety
/// A non-null pointer must denote an initialized, readable buffer header.
/// The caller must exclude concurrent changes to its dimensions.
// SAFETY: The caller supplies the borrow for this metadata snapshot.
// KANI: proof_buffer_dimensions
#[inline]
#[cfg_attr(kani, kani::requires(ptr.is_null() || kani::mem::can_dereference(ptr)))]
#[cfg_attr(kani, kani::ensures(|out| crate::kani_proofs::headers::same_dimensions(ptr, *out)))]
pub(crate) unsafe fn buffer_dimensions(ptr: *const BufferHeader) -> (usize, usize) {
    if ptr.is_null() {
        return (0, 0);
    }
    // SAFETY: The header is live for both reads. No borrow escapes.
    // KANI: proof_buffer_dimensions
    unsafe { ((*ptr).len, (*ptr).cap) }
}

/// Reads the logical length of a CoW buffer handle, returning `0` for the null
/// empty-buffer handle.
///
/// # Safety
/// If `ptr` is non-null, it must point to a valid, initialized `BufferHeader`
/// readable for the duration of the call.
// SAFETY: The caller permits a metadata read unless this is the null sentinel.
// KANI: proof_buffer_header_uniqueness_and_borrow_pinning
#[inline]
pub unsafe fn buffer_len(ptr: *const BufferHeader) -> usize {
    // SAFETY: The caller supplies the same read permission for the header.
    // KANI: proof_buffer_header_uniqueness_and_borrow_pinning
    unsafe { buffer_dimensions(ptr).0 }
}

/// Reads the allocated capacity of a CoW buffer handle, returning `0` for the
/// null empty-buffer handle.
///
/// # Safety
/// If `ptr` is non-null, it must point to a valid, initialized `BufferHeader`
/// readable for the duration of the call.
// SAFETY: The caller permits a metadata read unless this is the null sentinel.
// KANI: proof_buffer_header_uniqueness_and_borrow_pinning
#[inline]
pub unsafe fn buffer_cap(ptr: *const BufferHeader) -> usize {
    // SAFETY: The caller supplies the same read permission for the header.
    // KANI: proof_buffer_header_uniqueness_and_borrow_pinning
    unsafe { buffer_dimensions(ptr).1 }
}

/// Computes the element data pointer for a CoW buffer handle.
///
/// For the null empty-buffer handle, returns a non-null dangling pointer aligned
/// to `elem_align` (safe for zero-length slices).
///
/// # Safety
/// If `ptr` is non-null, it must point to the base of an allocation large enough
/// to contain `BufferHeader` plus padding to `elem_align`.
// SAFETY: The caller supplies provenance for the complete padded header.
// KANI: proof_buffer_header_uniqueness_and_borrow_pinning
#[inline]
pub unsafe fn buffer_data_ptr(ptr: *mut BufferHeader, elem_align: usize) -> *mut u8 {
    assert!(
        elem_align != 0 && elem_align.is_power_of_two(),
        "element alignment must be a non-zero power of two"
    );
    if ptr.is_null() {
        return core::ptr::without_provenance_mut(elem_align);
    }
    let offset = BufferHeader::data_offset(elem_align);
    // SAFETY: Caller guarantees `ptr` points to an allocation at least `offset`
    // bytes large.
    // KANI: proof_buffer_header_uniqueness_and_borrow_pinning
    unsafe { ptr.cast::<u8>().add(offset) }
}

const _: () = {
    assert!(OBJ_HEADER_SIZE == 2 * size_of::<usize>());
    assert!(OBJ_HEADER_ALIGN == align_of::<usize>());
    assert!(offset_of!(ObjHeader, count) == 0);
    assert!(offset_of!(ObjHeader, tagged_desc) == size_of::<usize>());
    assert!(offset_of!(BufferHeader, header) == 0);
    assert!(offset_of!(BufferHeader, len) == OBJ_HEADER_SIZE);
    assert!(offset_of!(BufferHeader, cap) == OBJ_HEADER_SIZE + size_of::<usize>());
    assert!(offset_of!(BufferHeader, foreign_borrows) == OBJ_HEADER_SIZE + 2 * size_of::<usize>());
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::descriptor::TypeFlags;

    static SAMPLE_DESC: TypeDesc = TypeDesc {
        type_id: 7,
        size: OBJ_HEADER_SIZE + 8,
        align: 8,
        payload_offset: OBJ_HEADER_SIZE,
        flags: TypeFlags::SHAREABLE,
        drop_hook: None,
        destroy_fields: None,
        visit_strong: None,
        promote_children: None,
    };

    #[test]
    fn obj_header_layout_and_modes() {
        assert_eq!(size_of::<ObjHeader>(), 16);
        assert_eq!(align_of::<ObjHeader>(), 8);

        let local = ObjHeader::new_local(&SAMPLE_DESC);
        assert_eq!(local.mode(Ordering::Relaxed), RcMode::Local);
        assert!(local.is_local(Ordering::Relaxed));
        assert!(!local.is_shared(Ordering::Relaxed));
        assert_eq!(local.strong_count(Ordering::Relaxed), 1);
        assert!(local.is_unique());
        assert_eq!(local.desc_ptr(), &SAMPLE_DESC as *const TypeDesc);

        let shared = ObjHeader::new_shared(&SAMPLE_DESC);
        assert_eq!(shared.mode(Ordering::Relaxed), RcMode::Shared);
        assert!(shared.is_shared(Ordering::Relaxed));
        assert!(!shared.is_local(Ordering::Relaxed));
        assert_eq!(shared.raw_count_word(Ordering::Relaxed), -1);
        assert_eq!(shared.strong_count(Ordering::Relaxed), 1);
        assert!(shared.is_unique());

        shared.count.store(-2, Ordering::Relaxed);
        assert_eq!(shared.strong_count(Ordering::Relaxed), 2);
        assert!(!shared.is_unique());

        shared.count.store(0, Ordering::Relaxed);
        assert_eq!(shared.mode(Ordering::Relaxed), RcMode::Dead);
        assert_eq!(shared.strong_count(Ordering::Relaxed), 0);
        assert!(!shared.is_unique());
    }

    #[test]
    fn tagged_desc_preserves_pointer_provenance_and_tags() {
        let header = ObjHeader::new_local(&SAMPLE_DESC);
        assert_eq!(header.cycle_color(), CycleColor::Black);
        assert!(!header.is_buffered());
        assert_eq!(header.tag_bits(), 0);

        let combined = ObjHeader::new_local(&SAMPLE_DESC);
        for color in [
            CycleColor::Black,
            CycleColor::Gray,
            CycleColor::White,
            CycleColor::Purple,
        ] {
            for buffered in [false, true] {
                header.set_cycle_color(color);
                header.set_buffered(buffered);
                combined.set_color_and_buffered(color, buffered);

                assert_eq!(header.cycle_color(), color);
                assert_eq!(header.is_buffered(), buffered);
                assert_eq!(header.desc_ptr(), &SAMPLE_DESC as *const TypeDesc);
                assert_eq!(combined.cycle_color(), color);
                assert_eq!(combined.is_buffered(), buffered);
                assert_eq!(combined.desc_ptr(), &SAMPLE_DESC as *const TypeDesc);

                // SAFETY: `header` was initialized with `&SAMPLE_DESC`, which is `'static`.
                let desc = unsafe { header.desc() };
                assert_eq!(desc.type_id, 7);
            }
        }
    }

    #[test]
    fn buffer_header_uniqueness_and_foreign_borrows() {
        let buf = BufferHeader::new_local(&SAMPLE_DESC, 3, 8);
        assert!(buf.is_uniquely_owned());
        assert_eq!(buf.len, 3);
        assert_eq!(buf.cap, 8);

        assert_eq!(buf.acquire_foreign_borrow(), 1);
        assert!(!buf.is_uniquely_owned());

        assert_eq!(buf.acquire_foreign_borrow(), 2);
        assert!(!buf.is_uniquely_owned());

        assert_eq!(buf.release_foreign_borrow(), 1);
        assert!(!buf.is_uniquely_owned());

        assert_eq!(buf.release_foreign_borrow(), 0);
        assert!(buf.is_uniquely_owned());
    }

    #[test]
    fn failed_borrow_updates_leave_the_counter_unchanged() {
        let buf = BufferHeader::new_shared(&SAMPLE_DESC, 1, 1);
        let underflow = std::panic::catch_unwind(|| buf.release_foreign_borrow());
        let after_release = buf.foreign_borrows.load(Ordering::Acquire);
        buf.foreign_borrows.store(usize::MAX, Ordering::Release);
        let overflow = std::panic::catch_unwind(|| buf.acquire_foreign_borrow());
        let after_acquire = buf.foreign_borrows.load(Ordering::Acquire);
        assert!(underflow.is_err() && overflow.is_err());
        assert_eq!((after_release, after_acquire), (0, usize::MAX));
        assert!(!buf.is_uniquely_owned());
    }

    #[test]
    fn null_buffer_handle_helpers() {
        assert!(is_empty_buffer_handle(EMPTY_BUFFER_HANDLE));

        // SAFETY: Null handle is explicitly supported by `buffer_len`, `buffer_cap`,
        // and `buffer_data_ptr`.
        unsafe {
            assert_eq!(buffer_len(EMPTY_BUFFER_HANDLE), 0);
            assert_eq!(buffer_cap(EMPTY_BUFFER_HANDLE), 0);
            let data = buffer_data_ptr(EMPTY_BUFFER_HANDLE, 16);
            assert!(!data.is_null());
            assert_eq!(data.addr() % 16, 0);
        }

        let mut buf = BufferHeader::new_local(&SAMPLE_DESC, 5, 16);
        let ptr: *mut BufferHeader = &mut buf;
        assert!(!is_empty_buffer_handle(ptr));

        // SAFETY: `ptr` points to valid initialized `buf`.
        unsafe {
            assert_eq!(buffer_len(ptr), 5);
            assert_eq!(buffer_cap(ptr), 16);
        }

        // Verify computed data pointer reaches the payload slot after `BufferHeader`.
        #[repr(C)]
        struct InlineIntBuffer {
            header: BufferHeader,
            elems: [i64; 2],
        }
        let mut inline = InlineIntBuffer {
            header: BufferHeader::new_local(&SAMPLE_DESC, 2, 2),
            elems: [19, 23],
        };
        // Obtain a pointer with provenance over the entire `InlineIntBuffer`
        // allocation (not narrowed to `inline.header`), matching how heap
        // allocations expose `BufferHeader` followed by trailing payload bytes.
        let hdr_ptr = core::ptr::addr_of_mut!(inline).cast::<BufferHeader>();
        // SAFETY: `inline` is `#[repr(C)]` with `elems: [i64; 2]` immediately
        // after `BufferHeader` at 8-byte alignment (`BufferHeader::data_offset(8) == 40`).
        unsafe {
            let data = buffer_data_ptr(hdr_ptr, align_of::<i64>()).cast::<i64>();
            assert_eq!(*data, 19);
            assert_eq!(*data.add(1), 23);
        }
    }

    #[test]
    fn payload_offset_alignment() {
        assert_eq!(aligned_payload_offset(16, 1), 16);
        assert_eq!(aligned_payload_offset(16, 8), 16);
        assert_eq!(aligned_payload_offset(16, 16), 16);
        assert_eq!(aligned_payload_offset(16, 32), 32);
        assert_eq!(BufferHeader::data_offset(1), 40);
        assert_eq!(BufferHeader::data_offset(8), 40);
        assert_eq!(BufferHeader::data_offset(16), 48);
    }

    #[test]
    #[should_panic(expected = "8-byte aligned")]
    fn pack_rejects_unaligned_desc_pointer() {
        let unaligned: *const TypeDesc = core::ptr::without_provenance(0x1003);
        let _ = pack_tagged_desc(unaligned, CycleColor::Black, false);
    }

    #[test]
    fn miri_buffer_header_trailing_slices_across_alignments() {
        use std::alloc::{Layout, alloc_zeroed, dealloc};

        // Test trailing byte slice (align 1) and u128 slice (align 16) via `buffer_data_ptr`.
        for (elem_size, elem_align, count) in [(1usize, 1usize, 5usize), (16, 16, 3)] {
            let data_off = BufferHeader::data_offset(elem_align);
            let total = data_off + elem_size * count;
            let alloc_align = align_of::<BufferHeader>().max(elem_align);
            let Ok(layout) = Layout::from_size_align(total, alloc_align) else {
                continue;
            };
            // SAFETY: Allocates `BufferHeader` + aligned trailing slice, writes/reads through
            // `buffer_data_ptr`, verifies slice contents, and deallocates cleanly.
            unsafe {
                let raw = alloc_zeroed(layout);
                assert!(!raw.is_null());
                let hdr = raw.cast::<BufferHeader>();
                hdr.write(BufferHeader::new_local(&SAMPLE_DESC, count, count));
                let data = buffer_data_ptr(hdr, elem_align);
                assert_eq!(data.addr() % elem_align, 0);
                assert_eq!(data.addr() - raw.addr(), data_off);

                if elem_align == 1 {
                    let slice = core::slice::from_raw_parts_mut(data, count);
                    slice.copy_from_slice(b"finch");
                    assert_eq!(core::slice::from_raw_parts(data, count), b"finch");
                } else {
                    let slice = core::slice::from_raw_parts_mut(data.cast::<u128>(), count);
                    slice[0] = 11;
                    slice[1] = 22;
                    slice[2] = 33;
                    assert_eq!(
                        core::slice::from_raw_parts(data.cast::<u128>(), count),
                        &[11, 22, 33]
                    );
                }

                dealloc(raw, layout);
            }
        }
    }
}
