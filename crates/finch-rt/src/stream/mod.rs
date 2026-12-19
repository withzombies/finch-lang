//! TBB-inspired `Stream<T>` pipelines, task-local cursors, and the
//! self-feeding `streams.worklist` engine.
//!
//! A stream handle is an immutable, shareable *recipe* (`Arc<dyn Source>`).
//! Opening a cursor (`rt_stream_open_cursor`) instantiates the pipeline for
//! one traversal on the calling task: lazy stages (`map`, `filter`, `chain`,
//! `zip`, untimed `batched`, collection/range sources) run inline on whichever
//! task pulls, while concurrent stages (`buffer`, `latest`, `merge`,
//! `parMap`, `worklist`, timed `batched`) spawn their producers as children of
//! the scope passed at open time so the enclosing scope's drain waits for them.
//! `rt_stream_cursor_close` (and dropping the cursor) stops producers
//! promptly without parking.
//!
//! All entry points follow the `finch_abi::tbb` conventions: handle, element,
//! and closure-env arguments are borrowed (`+0`); returned handles and
//! out-parameter elements are `+1` owned.

pub(crate) mod elem_box;
pub mod lazy;
pub mod merge_buf;
pub mod par_stage;
pub(crate) mod pipe;
pub mod pull_source;
pub(crate) mod thunk;
pub mod worklist;

use std::sync::{Arc, Mutex};

use finch_abi::{
    BufferHeader, CallStatus, ObjHeader, STREAM_CURSOR_TYPE_ID, STREAM_TYPE_ID, TypeDesc,
};

use crate::arc::rt_handle::{destroy_boxed, handle_desc, handle_ref, new_handle};
use crate::collections::array::ElemOps;
use crate::scope::scope::{RtScope, Scope};
use crate::stream::elem_box::read_ops;
use crate::stream::pipe::{ArrayBuilder, Pull};

/// Context for instantiating a pipeline traversal.
#[derive(Clone)]
pub(crate) struct OpenCtx {
    /// Scope whose drain waits for every producer task of the traversal.
    pub(crate) scope: Arc<Scope>,
}

/// Immutable, shareable stream recipe.
pub(crate) trait Source: Send + Sync {
    /// Pipeline stage depth (sources `0`, each concurrent stage `+1`).
    fn depth(&self) -> u32 {
        0
    }

    /// Instantiates one traversal on the calling task.
    fn open(&self, ctx: &OpenCtx) -> Box<dyn Cursor>;
}

/// Task-local traversal state of one opened pipeline.
pub(crate) trait Cursor: Send {
    /// Pulls the next value (may park on concurrent stages).
    fn next(&mut self) -> Pull;

    /// Idempotently stops producers and releases buffered values (never parks).
    fn close(&mut self) {}
}

/// Shared handle to a stream recipe.
pub(crate) type SourceRef = Arc<dyn Source>;

/// Boxed payload of a `Stream<T>` handle.
pub(crate) struct StreamData {
    pub(crate) src: SourceRef,
}

/// Static descriptor of `Stream<T>` handles.
pub(crate) static STREAM_DESC: TypeDesc = handle_desc(STREAM_TYPE_ID, destroy_boxed::<StreamData>);

/// Wraps a recipe in a new `+1` stream handle.
pub(crate) fn new_stream(src: SourceRef) -> *mut ObjHeader {
    new_handle(&STREAM_DESC, StreamData { src })
}

/// Resolves a borrowed stream handle (null = empty stream).
pub(crate) fn source_of(stream: *const ObjHeader) -> SourceRef {
    // SAFETY: Callers pass null or a live stream handle they hold a claim on.
    // KANI: proof_stream_cursor_lifecycle
    match unsafe { handle_ref::<StreamData>(stream, &STREAM_DESC) } {
        Some(d) => Arc::clone(&d.src),
        None => Arc::new(lazy::EmptySource),
    }
}

/// Boxed payload of a task-local cursor handle.
pub(crate) struct CursorData {
    cur: Mutex<Option<Box<dyn Cursor>>>,
}

impl CursorData {
    fn close(&self) {
        let taken = self.cur.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(mut c) = taken {
            c.close();
        }
    }
}

impl Drop for CursorData {
    fn drop(&mut self) {
        self.close();
    }
}

/// Static descriptor of stream cursor handles.
pub(crate) static CURSOR_DESC: TypeDesc =
    handle_desc(STREAM_CURSOR_TYPE_ID, destroy_boxed::<CursorData>);

/// Opens a traversal of `src` in `scope` and wraps it in a `+1` cursor handle.
pub(crate) fn open_cursor_handle(src: &SourceRef, scope: &Arc<Scope>) -> *mut ObjHeader {
    let cur = src.open(&OpenCtx {
        scope: Arc::clone(scope),
    });
    new_handle(
        &CURSOR_DESC,
        CursorData {
            cur: Mutex::new(Some(cur)),
        },
    )
}

/// Runs `f` with a fresh internal scope whose children are always drained.
pub(crate) fn with_internal_scope<R>(f: impl FnOnce(&Arc<Scope>) -> R) -> R {
    let scope = Scope::begin(None);
    let r = f(&scope);
    let _ = scope.drain();
    scope.end();
    r
}

/// Opens a task-local cursor over `stream` (borrowed `+0`; null = empty
/// stream) whose producer tasks are children of `scope`. Returns a `+1`
/// cursor handle.
///
/// When `scope` is null the producers run in a detached internal scope that
/// nobody drains; `rt_stream_cursor_close` still stops them promptly.
///
/// # Safety
/// `stream` must be null or a live stream handle; `scope` must be null or a
/// live `RtScope` pointer from `rt_scope_begin` (its drain waits for the
/// cursor's producers).
// KANI: proof_stream_cursor_lifecycle
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_stream_open_cursor(
    stream: *mut ObjHeader,
    scope: *mut RtScope,
) -> *mut ObjHeader {
    let src = source_of(stream);
    let scope_arc = if scope.is_null() {
        Scope::begin(None)
    } else {
        // SAFETY: Caller guarantees non-null `scope` is a live `RtScope`.
        // KANI: proof_stream_cursor_lifecycle
        Arc::clone(unsafe { &(*scope).scope })
    };
    open_cursor_handle(&src, &scope_arc)
}

fn with_cursor<R>(
    cursor: *const ObjHeader,
    f: impl FnOnce(&mut Option<Box<dyn Cursor>>) -> R,
) -> Option<R> {
    // SAFETY: Callers pass null or a live cursor handle they hold a claim on.
    // KANI: proof_stream_cursor_lifecycle
    let data = unsafe { handle_ref::<CursorData>(cursor, &CURSOR_DESC) }?;
    let mut g = data.cur.lock().unwrap_or_else(|e| e.into_inner());
    Some(f(&mut g))
}

/// Pulls the next element: returns `CallStatus::Ok` with `*out_has_item = 1`
/// and a `+1` owned element written to `out_elem`, `Ok` with
/// `*out_has_item = 0` at end-of-stream, or `CallStatus::Cancel` when the
/// calling task is interrupted or an upstream stage was cancelled.
///
/// # Safety
/// `cursor` must be a live cursor handle (borrowed `+0`) used only by the
/// task that opened it; `out_has_item` must be writable; `out_elem` must be
/// writable for one element of the stream's element type.
// KANI: proof_stream_cursor_lifecycle
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_stream_cursor_next(
    cursor: *mut ObjHeader,
    out_has_item: *mut u8,
    out_elem: *mut u8,
) -> u8 {
    let pulled = with_cursor(cursor, |slot| match slot.as_mut() {
        Some(c) => c.next(),
        None => Pull::Eof,
    })
    .unwrap_or(Pull::Eof);
    let set_has = |v: u8| {
        if !out_has_item.is_null() {
            // SAFETY: Caller guarantees `out_has_item` is writable.
            // KANI: proof_stream_cursor_lifecycle
            unsafe { *out_has_item = v };
        }
    };
    match pulled {
        Pull::Item(item) => {
            if out_elem.is_null() {
                drop(item);
            } else {
                // SAFETY: Caller guarantees `out_elem` fits one element.
                // KANI: proof_stream_cursor_lifecycle
                unsafe { item.move_into(out_elem) };
            }
            set_has(1);
            CallStatus::Ok.as_u8()
        }
        Pull::Eof => {
            set_has(0);
            CallStatus::Ok.as_u8()
        }
        Pull::Cancel => {
            set_has(0);
            CallStatus::Cancel.as_u8()
        }
    }
}

/// Idempotently signals early stop: closes upstream pipes/worklists and
/// interrupts producer tasks so the enclosing scope's drain finishes
/// promptly (e.g. after `break` or `?` inside a `for` loop). Never parks.
///
/// # Safety
/// `cursor` must be null or a live cursor handle (borrowed `+0`).
// KANI: proof_stream_cursor_lifecycle
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_stream_cursor_close(cursor: *mut ObjHeader) {
    // SAFETY: Caller passes null or a live cursor handle.
    // KANI: proof_stream_cursor_lifecycle
    if let Some(data) = unsafe { handle_ref::<CursorData>(cursor, &CURSOR_DESC) } {
        data.close();
    }
}

/// Collects a source into an owned array on the calling task.
pub(crate) fn collect_source(
    src: &SourceRef,
    ops: ElemOps,
    cyclic: bool,
) -> Result<*mut BufferHeader, ()> {
    with_internal_scope(|scope| {
        let mut cur = src.open(&OpenCtx {
            scope: Arc::clone(scope),
        });
        let mut b = ArrayBuilder::new(ops, cyclic, 0);
        let r = loop {
            match cur.next() {
                Pull::Item(x) => b.push(x),
                Pull::Eof => break Ok(()),
                Pull::Cancel => break Err(()),
            }
        };
        cur.close();
        drop(cur);
        r.map(|()| b.finish())
    })
}

/// Drains `stream` (borrowed `+0`) into a `+1` owned `Array<T>` written to
/// `*out_arr`. Returns `CallStatus::Ok`, or `CallStatus::Cancel` (writing
/// null) if interrupted.
///
/// # Safety
/// `stream` must be null or a live stream handle; `elem_ops` must describe its
/// element type; `out_arr` must be writable.
// KANI: proof_stream_cursor_lifecycle
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_stream_to_array(
    stream: *mut ObjHeader,
    elem_ops: *const ElemOps,
    is_cyclic: bool,
    out_arr: *mut *mut BufferHeader,
) -> u8 {
    // SAFETY: Caller guarantees `elem_ops` is a valid table.
    // KANI: proof_stream_cursor_lifecycle
    let ops = unsafe { read_ops(elem_ops, "rt_stream_to_array") };
    let src = source_of(stream);
    let (arr, status) = match collect_source(&src, ops, is_cyclic) {
        Ok(arr) => (arr, CallStatus::Ok),
        Err(()) => (core::ptr::null_mut(), CallStatus::Cancel),
    };
    if out_arr.is_null() {
        if !arr.is_null() {
            // SAFETY: Nobody receives the array; drop its claim.
            // KANI: proof_stream_cursor_lifecycle
            unsafe { crate::arc::header::rt_rc_dec(arr.cast::<ObjHeader>()) };
        }
    } else {
        // SAFETY: Caller guarantees `out_arr` is writable.
        // KANI: proof_stream_cursor_lifecycle
        unsafe { *out_arr = arr };
    }
    status.as_u8()
}
