//! Owned, type-erased Finch element values described by an [`ElemOps`] table.
//!
//! Streams, worklists, and parallel kernels move arbitrary Finch values
//! (scalars, `String`/`Array` buffers, class references, structs, enums)
//! between tasks. An [`ElemBox`] owns exactly one `+1` claim on such a value:
//! creating it from a borrowed slot copies the bytes and runs `retain`;
//! dropping it runs `release` exactly once; moving it out transfers the claim.
//!
//! The byte-copy / retain / release / promotion steps are factored into small
//! `pub(crate) unsafe fn` kernels so Kani and Miri verify the production code.

use std::alloc::{Layout, alloc, dealloc, handle_alloc_error};
use std::mem::MaybeUninit;

use finch_abi::{ObjHeader, VisitCallbackFn};

use crate::collections::array::{ElemOps, array_elem_ops_copy};

/// Inline capacity in 8-byte words (elements up to 32 bytes, align `<= 8`).
const INLINE_WORDS: usize = 4;

/// Returns `true` if an element layout fits the inline small-value buffer.
pub(crate) const fn fits_inline(size: usize, align: usize) -> bool {
    size <= INLINE_WORDS * 8 && align <= 8
}

/// Validates an [`ElemOps`] layout (non-zero power-of-two alignment).
pub(crate) fn ops_layout_ok(ops: &ElemOps) -> bool {
    ops.elem_align != 0
        && ops.elem_align.is_power_of_two()
        && Layout::from_size_align(ops.elem_size, ops.elem_align).is_ok()
}

/// Copies `size` bytes from `src` to `dst` (no-op for zero-sized values).
///
/// # Safety
/// `src` must be readable and `dst` writable for `size` bytes, non-overlapping.
// KANI: proof_stream_elem_box_kernels
#[inline]
pub(crate) unsafe fn elem_copy_bytes(src: *const u8, dst: *mut u8, size: usize) {
    if size > 0 {
        // SAFETY: Caller guarantees both ranges are valid and disjoint.
        // KANI: proof_stream_elem_box_kernels
        unsafe { core::ptr::copy_nonoverlapping(src, dst, size) };
    }
}

/// Acquires one additional claim on the value stored at `ptr`.
///
/// # Safety
/// `ptr` must point to an initialized value described by `ops`.
// KANI: proof_stream_elem_box_kernels
#[inline]
pub(crate) unsafe fn elem_retain(ptr: *const u8, ops: &ElemOps) {
    if let Some(retain) = ops.retain {
        // SAFETY: Caller guarantees `ptr` holds a live value of this type.
        // KANI: proof_stream_elem_box_kernels
        unsafe { retain(ptr) };
    }
}

/// Releases the claim held by the value stored at `ptr` exactly once.
///
/// # Safety
/// `ptr` must point to an initialized value described by `ops` whose claim
/// is owned by the caller and never used again.
// KANI: proof_stream_elem_box_kernels
#[inline]
pub(crate) unsafe fn elem_release(ptr: *mut u8, ops: &ElemOps) {
    if let Some(release) = ops.release {
        // SAFETY: Caller transfers the owned claim at `ptr` for release.
        // KANI: proof_stream_elem_box_kernels
        unsafe { release(ptr) };
    }
}

extern "C" fn promote_child(child: *mut ObjHeader, _ctx: *mut u8) {
    // SAFETY: `visit_strong` only reports live strong children of a value
    // exclusively owned (task-locally) by the promoting task.
    // KANI: proof_stream_elem_box_kernels
    unsafe { crate::arc::header::rt_make_shared(child) };
}

/// Promotes every ARC object reachable from the value at `ptr` to `Shared`
/// mode before the value is published to another task.
///
/// Uses `visit_strong` when available; otherwise a pointer-sized retainable
/// value is treated as a single ARC handle. Trivially copyable values are
/// left untouched.
///
/// # Safety
/// `ptr` must point to an initialized value described by `ops`, and the
/// calling task must have exclusive local access to its `Local` portion.
// KANI: proof_stream_elem_box_kernels
pub(crate) unsafe fn elem_promote(ptr: *mut u8, ops: &ElemOps) {
    if ops.retain.is_none() {
        return;
    }
    if let Some(visit) = ops.visit_strong {
        let cb: VisitCallbackFn = promote_child;
        // SAFETY: Caller guarantees `ptr` holds a live value of this type.
        // KANI: proof_stream_elem_box_kernels
        unsafe { visit(ptr, cb, core::ptr::null_mut()) };
    } else if ops.elem_size == core::mem::size_of::<*mut ObjHeader>() {
        // SAFETY: A pointer-sized retainable value is an ARC handle slot.
        // KANI: proof_stream_elem_box_kernels
        let handle = unsafe { core::ptr::read(ptr.cast::<*mut ObjHeader>()) };
        // SAFETY: `handle` is null or a live ARC object owned by this value.
        // KANI: proof_stream_elem_box_kernels
        unsafe { crate::arc::header::rt_make_shared(handle) };
    }
}

// Keep the copy-only constructor closed to arbitrary Copy implementations.
// An opaque scope pointer is borrowed by a thunk. It carries no ARC claim.
mod scalar {
    pub trait Value: Copy {}
    impl Value for () {}
    impl Value for u8 {}
    impl Value for i64 {}
    impl Value for u128 {}
    impl Value for *const crate::scope::scope::RtScope {}
}

enum Store {
    Inline([MaybeUninit<u64>; INLINE_WORDS]),
    Heap(*mut u8, Layout),
}

/// Owned `+1` claim on one type-erased Finch value.
pub(crate) struct ElemBox {
    ops: ElemOps,
    store: Store,
    live: bool,
}

// SAFETY: An `ElemBox` is only published across tasks after `promote()` (or
// when its value contains no ARC claims), so its claim uses atomic counts;
// the storage itself is uniquely owned.
// KANI: proof_stream_elem_box_kernels
unsafe impl Send for ElemBox {}

impl ElemBox {
    /// Allocates uninitialized storage for one value of `ops`' layout.
    pub(crate) fn new_uninit(ops: ElemOps) -> Self {
        let store = if fits_inline(ops.elem_size, ops.elem_align) {
            Store::Inline([MaybeUninit::uninit(); INLINE_WORDS])
        } else {
            let Ok(layout) = Layout::from_size_align(ops.elem_size, ops.elem_align) else {
                eprintln!("finch runtime trap: invalid stream element layout");
                std::process::abort();
            };
            // SAFETY: `layout.size() > INLINE_WORDS * 8 > 0` or align > 8 with
            // non-zero size handled below.
            let ptr = if layout.size() == 0 {
                core::ptr::without_provenance_mut(layout.align())
            } else {
                // KANI: proof_stream_elem_box_kernels
                let p = unsafe { alloc(layout) };
                if p.is_null() {
                    handle_alloc_error(layout);
                }
                p
            };
            Store::Heap(ptr, layout)
        };
        Self {
            ops,
            store,
            live: false,
        }
    }

    /// Creates a box holding a fresh `+1` copy of the borrowed value at `src`.
    ///
    /// # Safety
    /// `src` must point to an initialized value described by `ops`.
    // KANI: proof_stream_elem_box_kernels
    pub(crate) unsafe fn from_borrowed(src: *const u8, ops: ElemOps) -> Self {
        let mut b = Self::new_uninit(ops);
        // SAFETY: `b` has storage for one value; `src` is initialized.
        // KANI: proof_stream_elem_box_kernels
        unsafe {
            elem_copy_bytes(src, b.as_mut_ptr(), ops.elem_size);
            elem_retain(b.as_ptr(), &ops);
        }
        b.live = true;
        b
    }

    /// Creates a box adopting the owned `+1` value at `src` (bytes are moved).
    ///
    /// # Safety
    /// `src` must hold an initialized, owned value described by `ops` that the
    /// caller never releases or reads again.
    // KANI: proof_stream_elem_box_kernels
    pub(crate) unsafe fn from_owned(src: *const u8, ops: ElemOps) -> Self {
        let mut b = Self::new_uninit(ops);
        // SAFETY: Moves the owned bytes into fresh storage.
        // KANI: proof_stream_elem_box_kernels
        unsafe { elem_copy_bytes(src, b.as_mut_ptr(), ops.elem_size) };
        b.live = true;
        b
    }

    /// A fresh scalar always uses its own layout and has no ownership hooks.
    pub(crate) fn scalar<T: scalar::Value>(value: T) -> Self {
        // SAFETY: The scalar and layout have exactly the same type. Copying
        // the slot as bytes preserves pointer provenance and transfers no claim.
        // KANI: proof_stream_elem_box_kernels
        unsafe { Self::from_owned((&raw const value).cast(), array_elem_ops_copy::<T>()) }
    }

    /// Marks freshly written storage as holding an owned value.
    ///
    /// # Safety
    /// The caller must have fully initialized the storage with an owned value.
    // KANI: proof_stream_elem_box_kernels
    pub(crate) unsafe fn assume_init(&mut self) {
        self.live = true;
    }

    /// Returns `true` if the box currently owns an initialized value.
    pub(crate) fn is_live(&self) -> bool {
        self.live
    }

    /// Necessary checks only. Two records of the same size can still
    /// store references at different offsets. The producer establishes
    /// the exact element type independently of these checks.
    pub(crate) fn compatible_storage(&self, ops: &ElemOps) -> bool {
        self.ops.elem_size == ops.elem_size
            && self.ops.elem_align == ops.elem_align
            && self.ops.retain.is_some() == ops.retain.is_some()
            && self.ops.release.is_some() == ops.release.is_some()
    }

    /// Read pointer to the value storage.
    pub(crate) fn as_ptr(&self) -> *const u8 {
        match &self.store {
            Store::Inline(words) => words.as_ptr().cast::<u8>(),
            Store::Heap(p, _) => *p,
        }
    }

    /// Write pointer to the value storage.
    pub(crate) fn as_mut_ptr(&mut self) -> *mut u8 {
        match &mut self.store {
            Store::Inline(words) => words.as_mut_ptr().cast::<u8>(),
            Store::Heap(p, _) => *p,
        }
    }

    /// Copy an initialized prefix without transferring any ownership.
    ///
    /// # Safety
    /// When the value is live and the prefix fits, the caller must know that
    /// it holds a valid `T`. Do not read padding or an inactive enum payload.
    /// Read pointers as pointers. A returned handle borrows the box's claim.
    // KANI: proof_stream_elem_box_kernels
    pub(crate) unsafe fn read_prefix<T: Copy>(&self) -> Option<T> {
        if !self.live || self.ops.elem_size < core::mem::size_of::<T>() {
            return None;
        }
        // SAFETY: The caller identifies an initialized field of type T and
        // we checked its extent. The slot may have weaker alignment than T.
        // KANI: proof_stream_elem_box_kernels
        Some(unsafe { core::ptr::read_unaligned(self.as_ptr().cast::<T>()) })
    }

    /// Promotes reachable ARC children to `Shared` before cross-task publication.
    pub(crate) fn promote(&mut self) {
        if self.live {
            let ops = self.ops;
            // SAFETY: Live owned value; the current task holds it exclusively.
            // KANI: proof_stream_elem_box_kernels
            unsafe { elem_promote(self.as_mut_ptr(), &ops) };
        }
    }

    /// Moves the owned value into `dst`, transferring the `+1` claim.
    ///
    /// # Safety
    /// `dst` must be writable for `elem_size` bytes aligned to `elem_align`.
    // KANI: proof_stream_elem_box_kernels
    pub(crate) unsafe fn move_into(mut self, dst: *mut u8) {
        if self.live {
            // SAFETY: Caller guarantees `dst` is writable; claim moves to `dst`.
            // KANI: proof_stream_elem_box_kernels
            unsafe { elem_copy_bytes(self.as_ptr(), dst, self.ops.elem_size) };
            self.live = false;
        }
    }

    /// Writes a fresh `+1` copy into `dst`, keeping this box's own claim.
    ///
    /// # Safety
    /// `dst` must be writable for `elem_size` bytes aligned to `elem_align`.
    // KANI: proof_stream_elem_box_kernels
    pub(crate) unsafe fn copy_into(&self, dst: *mut u8) {
        if self.live {
            // SAFETY: Caller guarantees `dst` is writable; retain for the copy.
            // KANI: proof_stream_elem_box_kernels
            unsafe {
                elem_copy_bytes(self.as_ptr(), dst, self.ops.elem_size);
                elem_retain(dst, &self.ops);
            }
        }
    }

    /// Returns a new box holding a fresh `+1` copy of this value.
    pub(crate) fn clone_value(&self) -> Self {
        let mut b = Self::new_uninit(self.ops);
        if self.live {
            // SAFETY: `b` has storage for one value of the same layout.
            // KANI: proof_stream_elem_box_kernels
            unsafe { self.copy_into(b.as_mut_ptr()) };
            b.live = true;
        }
        b
    }

    /// Relinquishes the claim without releasing it (ownership already moved
    /// elsewhere by an external callee such as a consuming thunk).
    pub(crate) fn forget_value(&mut self) {
        self.live = false;
    }
}

impl Drop for ElemBox {
    fn drop(&mut self) {
        if self.live {
            self.live = false;
            let ops = self.ops;
            // SAFETY: The box owns exactly one claim on the live value.
            // KANI: proof_stream_elem_box_kernels
            unsafe { elem_release(self.as_mut_ptr(), &ops) };
        }
        if let Store::Heap(p, layout) = self.store
            && layout.size() > 0
        {
            // SAFETY: `p` was allocated with `layout` in `new_uninit`.
            // KANI: proof_stream_elem_box_kernels
            unsafe { dealloc(p, layout) };
        }
    }
}

/// [`ElemOps`] for zero-sized `Void` results.
pub(crate) const UNIT_OPS: ElemOps = array_elem_ops_copy::<()>();

/// [`ElemOps`] for `Bool` predicate results.
pub(crate) const BOOL_OPS: ElemOps = array_elem_ops_copy::<bool>();

/// [`ElemOps`] for `Int` (`i64`) values.
#[cfg(any(test, kani, feature = "kani-check"))]
pub(crate) const I64_OPS: ElemOps = array_elem_ops_copy::<i64>();

/// Reads an [`ElemOps`] table from a C ABI pointer, trapping on null or an
/// invalid layout.
///
/// # Safety
/// `ops` must be null or point to a readable `ElemOps` table.
// KANI: proof_stream_elem_box_kernels
pub(crate) unsafe fn read_ops(ops: *const ElemOps, what: &str) -> ElemOps {
    if ops.is_null() {
        eprintln!("finch runtime trap: {what} called with null ElemOps");
        std::process::abort();
    }
    // SAFETY: Caller guarantees non-null `ops` is readable.
    // KANI: proof_stream_elem_box_kernels
    let v = unsafe { *ops };
    if !ops_layout_ok(&v) || v.elem_align > 16 {
        eprintln!("finch runtime trap: {what} called with invalid element layout");
        std::process::abort();
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collections::array::array_elem_ops_rc;
    use crate::collections::string::string_from_str;

    #[test]
    fn scalar_roundtrip_inline_and_heap() {
        let b = ElemBox::scalar(42_i64);
        // SAFETY: The scalar is an initialized i64.
        assert_eq!(unsafe { b.read_prefix::<i64>() }, Some(42));
        let big = ElemOps {
            elem_size: 48,
            elem_align: 8,
            retain: None,
            release: None,
            visit_strong: None,
            ownership: finch_abi::collections::ElementOwnership::SHARED_LEAF,
        };
        let src = [7u8; 48];
        // SAFETY: `src` holds 48 initialized bytes.
        let hb = unsafe { ElemBox::from_borrowed(src.as_ptr(), big) };
        let mut out = [0u8; 48];
        // SAFETY: `out` is writable for 48 bytes.
        unsafe { hb.move_into(out.as_mut_ptr()) };
        assert_eq!(out, src);
    }

    #[test]
    fn prefix_checks_bounds_and_liveness_before_reading() {
        let vacant = ElemBox::new_uninit(I64_OPS);
        let mut byte = ElemBox::scalar(u8::MAX);
        // SAFETY: The only readable field is a single initialized byte.
        // All other requests must return before touching storage.
        unsafe {
            assert_eq!(vacant.read_prefix::<i64>(), None);
            assert_eq!(byte.read_prefix::<u8>(), Some(u8::MAX));
            assert_eq!(byte.read_prefix::<u32>(), None);
            byte.forget_value();
            assert_eq!(byte.read_prefix::<u8>(), None);
        }
    }

    #[test]
    fn an_empty_variant_only_initializes_its_tag() {
        #[repr(C)]
        #[derive(Clone, Copy)]
        struct Empty {
            tag: u32,
            inactive: MaybeUninit<i64>,
        }
        let value = Empty {
            tag: 0,
            inactive: MaybeUninit::uninit(),
        };
        // SAFETY: A valid empty variant has a tag and no live payload.
        // Neither the inactive bytes nor the padding are interpreted.
        unsafe {
            let boxed =
                ElemBox::from_owned((&raw const value).cast(), array_elem_ops_copy::<Empty>());
            let copy = boxed.clone_value();
            drop(boxed);
            assert_eq!(copy.read_prefix::<u32>(), Some(0));
        }
    }

    #[test]
    fn arc_elements_retain_and_release_exactly_once() {
        let ops = array_elem_ops_rc();
        let s = string_from_str("hello");
        let slot = s;
        // SAFETY: `slot` holds a live String handle.
        let b1 = unsafe { ElemBox::from_borrowed((&raw const slot).cast(), ops) };
        let mut b2 = ElemBox::new_uninit(ops);
        // SAFETY: b2 has 8 bytes storage.
        unsafe {
            b1.copy_into(b2.as_mut_ptr());
            b2.assume_init();
        }
        b2.promote();
        drop(b1);
        drop(b2);
        // SAFETY: `s` is still live with exactly the original claim.
        unsafe {
            assert_eq!(
                (*s).header
                    .strong_count(std::sync::atomic::Ordering::SeqCst),
                1
            );
            crate::arc::header::rt_rc_dec(s.cast());
        }
    }
}
