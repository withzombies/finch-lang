//! Bridge from a scoped Finch cursor factory to the ordinary stream pipeline.
//! The factory receives the consuming traversal's scope. Its second callback
//! pulls one optional value, with cancellation carried by the thunk status.

use std::sync::Arc;

use finch_abi::{ObjHeader, RtUnaryThunk};

use super::elem_box::{ElemBox, read_ops};
use super::pipe::Pull;
use super::thunk::Closure;
use super::{Cursor, OpenCtx, Source, new_stream};
use crate::collections::array::ElemOps;
use crate::scope::scope::RtScope;

/// The payload description comes from the exact monomorphized `Optional<T>`
/// layout. This includes nested optionals and zero-sized elements.
#[derive(Clone, Copy)]
pub(crate) struct OptionalLayout {
    optional: ElemOps,
    item: ElemOps,
    offset: usize,
}

impl OptionalLayout {
    pub(crate) fn new(optional: ElemOps, item: ElemOps, offset: usize) -> Option<Self> {
        (offset >= size_of::<u32>()
            && offset <= optional.elem_size
            && item.elem_size <= optional.elem_size - offset)
            .then_some(Self {
                optional,
                item,
                offset,
            })
    }

    /// Transfers the payload claim to the consumer exactly once.
    ///
    /// # Safety
    /// `value` must be a live, owned optional of the layout described by
    /// `self`. Only a `.some` variant contains initialized payload bytes.
    // KANI: proof_stream_pull_factory
    pub(crate) unsafe fn unpack(self, mut value: ElemBox) -> Pull {
        // SAFETY: Every variant starts with an initialized u32 tag.
        // KANI: proof_stream_pull_factory
        match unsafe { value.read_prefix::<u32>() } {
            Some(0) => Pull::Eof,
            Some(1) => {
                // SAFETY: The checked range fits the optional, and the tag
                // proves the payload is live. Its claim moves into the box.
                // KANI: proof_stream_pull_factory
                let item =
                    unsafe { ElemBox::from_owned(value.as_ptr().add(self.offset), self.item) };
                value.forget_value();
                Pull::Item(item)
            }
            _ => Pull::Cancel,
        }
    }
}

struct Recipe {
    open: Closure<RtUnaryThunk>,
    step: Arc<Closure<RtUnaryThunk>>,
    cursor: ElemOps,
    layout: OptionalLayout,
}

struct Traversal {
    // Drop the cursor and the upstream handles it owns before the scope
    // wrapper. A deferred second source may borrow this stable scope address.
    cursor: Option<ElemBox>,
    scope: Arc<RtScope>,
    step: Arc<Closure<RtUnaryThunk>>,
    layout: OptionalLayout,
    cancelled: bool,
}

impl Source for Recipe {
    fn open(&self, ctx: &OpenCtx) -> Box<dyn Cursor> {
        let scope = Arc::new(RtScope::from_arc(Arc::clone(&ctx.scope)));
        let handle = ElemBox::scalar(Arc::as_ptr(&scope));
        let cursor = self.open.call1(handle, self.cursor).ok();
        Box::new(Traversal {
            cancelled: cursor.is_none(),
            cursor,
            scope,
            step: Arc::clone(&self.step),
            layout: self.layout,
        })
    }
}

impl Cursor for Traversal {
    fn next(&mut self) -> Pull {
        if self.cancelled || self.scope.scope.is_cancelled() {
            self.cancelled = true;
            self.close();
            return Pull::Cancel;
        }
        let Some(cursor) = &self.cursor else {
            return Pull::Eof;
        };
        let result = match self.step.call1(cursor.clone_value(), self.layout.optional) {
            Ok(value) => {
                // SAFETY: The step thunk returns one owned optional. The
                // compiler supplies the payload and element layout together.
                // KANI: proof_stream_pull_factory
                unsafe { self.layout.unpack(value) }
            }
            Err(_) => Pull::Cancel,
        };
        if !matches!(result, Pull::Item(_)) {
            self.cancelled = matches!(result, Pull::Cancel);
            self.close();
        }
        result
    }

    fn close(&mut self) {
        self.cursor = None;
    }
}

/// Make a stream from the standard library's `(Scope) -> C` factory and
/// `(C) -> T?` step function. Neither callback is invoked during construction.
///
/// # Safety
/// Both function pointers must denote unary slot thunks, with null or live
/// borrowed ARC environments. Each factory result owns its traversal cursor
/// and keeps the scope borrow within that cursor. The three layout tables
/// describe `C`, `Optional<T>`, and `T` with its offset inside the optional.
// KANI: proof_stream_pull_factory
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_stream_from_pull(
    open_fn: Option<RtUnaryThunk>,
    open_env: *mut u8,
    step_fn: Option<RtUnaryThunk>,
    step_env: *mut u8,
    cursor_ops: *const ElemOps,
    optional_ops: *const ElemOps,
    item_ops: *const ElemOps,
    offset: usize,
) -> *mut ObjHeader {
    // SAFETY: The caller guarantees readable descriptor tables, valid thunks
    // and live borrowed environments. Capture acquires a claim on each.
    // KANI: proof_stream_pull_factory
    let (cursor, optional, item, open, step) = unsafe {
        (
            read_ops(cursor_ops, "rt_stream_from_pull"),
            read_ops(optional_ops, "rt_stream_from_pull"),
            read_ops(item_ops, "rt_stream_from_pull"),
            Closure::capture(open_fn, open_env),
            Closure::capture(step_fn, step_env),
        )
    };
    let (Some(open), Some(step), Some(layout)) =
        (open, step, OptionalLayout::new(optional, item, offset))
    else {
        eprintln!("finch runtime trap: invalid pull stream factory or optional layout");
        std::process::abort();
    };
    new_stream(Arc::new(Recipe {
        open,
        step: Arc::new(step),
        cursor,
        layout,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream::elem_box::I64_OPS;
    use crate::stream::{source_of, with_internal_scope};
    use core::sync::atomic::{AtomicUsize, Ordering};
    use finch_abi::{CallStatus, OUTCOME_HEADER_SIZE};

    static OPENED: AtomicUsize = AtomicUsize::new(0);
    static STEPS: AtomicUsize = AtomicUsize::new(0);
    static RELEASED: AtomicUsize = AtomicUsize::new(0);

    // SAFETY: The test cursor is a POD scope address. Count final release.
    unsafe extern "C" fn release(_: *mut u8) {
        RELEASED.fetch_add(1, Ordering::SeqCst);
    }

    // SAFETY: The runtime supplies storage for one cursor address.
    unsafe extern "C" fn open(out: *mut u8, _: *mut u8, arg: *mut u8) -> u8 {
        OPENED.fetch_add(1, Ordering::SeqCst);
        // SAFETY: The input is one scope address with traversal lifetime.
        // Copy this borrow to verify the scope remains live on the next call.
        unsafe {
            let ptr = arg.cast::<*const RtScope>().read_unaligned();
            out.add(OUTCOME_HEADER_SIZE)
                .cast::<*const RtScope>()
                .write_unaligned(ptr);
        }
        CallStatus::Ok.as_u8()
    }

    // SAFETY: The runtime supplies a valid scope borrowed by the cursor
    // and 16 output bytes for the tagged optional result.
    unsafe extern "C" fn step(out: *mut u8, _: *mut u8, arg: *mut u8) -> u8 {
        let n = STEPS.fetch_add(1, Ordering::SeqCst);
        // SAFETY: The cursor borrow is held until the traversal ends.
        let valid = unsafe {
            let ptr = arg.cast::<*const RtScope>().read_unaligned();
            !ptr.is_null() && !(*ptr).scope.is_cancelled()
        };
        if !valid || n == 2 {
            return CallStatus::Cancel.as_u8();
        }
        // SAFETY: Tagged Int? is 16 bytes with the payload at offset 8.
        unsafe {
            let dst = out.add(OUTCOME_HEADER_SIZE);
            dst.cast::<u32>().write_unaligned(u32::from(n == 0));
            dst.add(8).cast::<i64>().write_unaligned(73);
        }
        CallStatus::Ok.as_u8()
    }

    #[test]
    fn scoped_factory_is_lazy_sticky_and_closes_once() {
        let cursor_ops = ElemOps {
            release: Some(release),
            ..I64_OPS
        };
        let optional_ops = ElemOps {
            elem_size: 16,
            ..I64_OPS
        };
        // SAFETY: These unary thunks use null environments and the descriptors
        // above for one borrowed cursor address and one optional Int.
        let handle = unsafe {
            rt_stream_from_pull(
                Some(open),
                std::ptr::null_mut(),
                Some(step),
                std::ptr::null_mut(),
                &cursor_ops,
                &optional_ops,
                &I64_OPS,
                8,
            )
        };
        // SAFETY: `handle` carries the fresh claim returned above.
        let source = unsafe { source_of(handle) };
        // SAFETY: The new stream returned one claim and source_of cloned it.
        unsafe { crate::arc::header::rt_rc_dec(handle) };
        assert_eq!(OPENED.load(Ordering::SeqCst), 0);
        with_internal_scope(|scope| {
            let ctx = OpenCtx {
                scope: Arc::clone(scope),
            };
            let mut first = source.open(&ctx);
            assert_eq!(STEPS.load(Ordering::SeqCst), 0);
            let first_item = match first.next() {
                // SAFETY: step writes a complete i64 on a successful pull.
                Pull::Item(value) => unsafe { value.read_prefix::<i64>() },
                _ => None,
            };
            assert_eq!(first_item, Some(73));
            assert!(matches!(first.next(), Pull::Eof));
            assert!(matches!(first.next(), Pull::Eof));
            first.close();
            first.close();
            assert_eq!(RELEASED.load(Ordering::SeqCst), 1);
            let mut cancelled = source.open(&ctx);
            assert!(matches!(cancelled.next(), Pull::Cancel));
            assert!(matches!(cancelled.next(), Pull::Cancel));
            let mut early = source.open(&ctx);
            early.close();
            assert!(matches!(early.next(), Pull::Eof));
            assert_eq!(RELEASED.load(Ordering::SeqCst), 3);
            assert_eq!(STEPS.load(Ordering::SeqCst), 3);
            Ok(())
        })
        .unwrap();
    }
}
