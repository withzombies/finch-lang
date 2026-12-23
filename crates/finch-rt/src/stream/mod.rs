//! TBB-inspired `Stream<T>` pipelines, task-local cursors, and the
//! self-feeding `streams.worklist` engine.
//!
//! A stream handle is an immutable, shareable recipe.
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

pub(crate) mod demand;
pub(crate) mod elem_box;
pub(crate) mod inline;
pub mod lazy;
pub mod merge_buf;
pub mod par_stage;
pub(crate) mod pipe;
pub mod pull_source;
pub(crate) mod thunk;
pub mod worklist;

use std::sync::{Arc, Mutex};

use finch_abi::{BufferHeader, CallStatus, ObjHeader, STREAM_CURSOR_TYPE_ID, STREAM_TYPE_ID};

use crate::arc::rt_handle::{HandleDesc, OwnedHandle, handle_ref, new_handle, new_owned_handle};
use crate::collections::array::ElemOps;
use crate::scope::scope::{RtScope, Scope, ScopeExitOutcome};
use crate::stream::elem_box::read_ops;
use crate::stream::pipe::{ArrayBuilder, Pull, finish_array};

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

    /// Inline stages share one traversal stack. Sources and task boundaries
    /// are the leaves of that stack.
    fn layer(&self) -> Option<&inline::Layer> {
        None
    }

    /// Instantiates one traversal on the calling task.
    fn open(&self, ctx: &OpenCtx) -> Box<dyn Cursor>;
}

/// Task-local traversal state of one opened pipeline.
pub(crate) trait Cursor: Send {
    /// Pulls the next value (may park on concurrent stages).
    fn next(&mut self) -> Pull;

    /// Check once per iteration, including when a filter or a batch
    /// consumes many inputs before the caller sees its first output.
    fn poll_next(&mut self) -> Pull {
        if crate::sched::worker::interrupted_at_poll() {
            Pull::Cancel
        } else {
            self.next()
        }
    }

    /// Idempotently stops producers and releases buffered values (never parks).
    fn close(&mut self) {}
}

/// Each edge keeps a Finch handle alive. Final release then goes through
/// the ARC worklist, even if the whole pipeline is dropped unopened.
/// Direct Arc-to-Arc edges would recurse in Rust's destructor instead.
#[derive(Clone)]
pub(crate) struct SourceRef(Option<OwnedHandle>);

/// Boxed payload of a `Stream<T>` handle.
pub(crate) struct StreamData {
    src: Arc<dyn Source>,
    // Cache this when we add a stage. Looking up scheduling priority must
    // not traverse an arbitrarily long chain of upstream transforms.
    depth: u32,
}

impl StreamData {
    fn new(src: Arc<dyn Source>) -> Self {
        Self {
            depth: src.depth(),
            src,
        }
    }
}

impl SourceRef {
    pub(crate) fn new(src: Arc<dyn Source>) -> Self {
        Self(Some(new_owned_handle(&STREAM_DESC, StreamData::new(src))))
    }

    fn data(&self) -> Option<&StreamData> {
        self.0.as_ref()?.payload(&STREAM_DESC)
    }

    fn depth(&self) -> u32 {
        self.data().map_or(0, |data| data.depth)
    }

    fn source(&self) -> &dyn Source {
        match self.data() {
            Some(data) => data.src.as_ref(),
            None => &lazy::EmptySource,
        }
    }

    fn open(&self, ctx: &OpenCtx) -> Box<dyn Cursor> {
        self.source().open(ctx)
    }
}

/// Static descriptor of `Stream<T>` handles.
pub(crate) static STREAM_DESC: HandleDesc<StreamData> = HandleDesc::new(STREAM_TYPE_ID);

/// Wraps a recipe in a new `+1` stream handle.
pub(crate) fn new_stream(src: Arc<dyn Source>) -> *mut ObjHeader {
    new_handle(&STREAM_DESC, StreamData::new(src))
}

/// Borrow what a handle holds. Null stands for an empty stream or cursor. Stop
/// on an object of another kind: taking it for empty would lose its items.
///
/// # Safety
/// `obj` is null or a live object that outlives the returned borrow.
// KANI: proof_stream_wrong_handle_traps
unsafe fn borrow_handle<'a, T>(
    obj: *const ObjHeader,
    desc: &'static HandleDesc<T>,
    expected: &str,
) -> Option<&'a T> {
    // SAFETY: The caller lends a live object or null.
    // KANI: proof_stream_wrong_handle_traps
    let found = unsafe { handle_ref(obj, desc) };
    if found.is_none() && !obj.is_null() {
        crate::trap::wrong_handle(expected);
    }
    found
}

/// Retain an edge. Null resolves to an empty source.
///
/// # Safety
/// `stream` is null or a live object borrowed through this call. A stream
/// handle is always shared.
// KANI: proof_stream_cursor_lifecycle
pub(crate) unsafe fn source_of(stream: *const ObjHeader) -> SourceRef {
    // SAFETY: The caller's claim keeps the handle live while we retain it.
    // Check the kind first. Another object may belong to one task, whose
    // reference count a producer task must not change.
    // KANI: proof_stream_cursor_lifecycle
    unsafe {
        borrow_handle(stream, &STREAM_DESC, "stream");
        SourceRef(OwnedHandle::retain(stream.cast_mut()))
    }
}

/// A traversal has one owner. During a pull, the caller holds that owner
/// outside the lock. A close in the meantime must win on return.
pub(crate) enum CursorSlot<T> {
    Ready(T),
    Pulling,
    Closed,
}

impl<T> CursorSlot<T> {
    pub(crate) fn take(&mut self) -> Option<T> {
        if !matches!(self, Self::Ready(_)) {
            return None;
        }
        match std::mem::replace(self, Self::Pulling) {
            Self::Ready(cursor) => Some(cursor),
            _ => None,
        }
    }

    pub(crate) fn restore(&mut self, cursor: T) -> Result<(), T> {
        if !matches!(self, Self::Pulling) {
            return Err(cursor);
        }
        *self = Self::Ready(cursor);
        Ok(())
    }

    pub(crate) fn close(&mut self) -> Option<T> {
        match std::mem::replace(self, Self::Closed) {
            Self::Ready(cursor) => Some(cursor),
            _ => None,
        }
    }
}

/// Boxed payload of a task-local cursor handle.
pub(crate) struct CursorData {
    state: Mutex<CursorSlot<Box<dyn Cursor>>>,
}

impl CursorData {
    fn new(cursor: Box<dyn Cursor>) -> Self {
        Self {
            state: Mutex::new(CursorSlot::Ready(cursor)),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, CursorSlot<Box<dyn Cursor>>> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn pull(&self) -> Pull {
        // Calling next can park, run user code and resume on another OS
        // worker. A native mutex guard must stay on its original thread.
        let Some(mut cursor) = self.lock().take() else {
            return Pull::Eof;
        };
        let result = cursor.poll_next();
        let restored = self.lock().restore(cursor);
        if let Err(mut closed) = restored {
            closed.close();
            return Pull::Eof;
        }
        result
    }

    pub(crate) fn close(&self) {
        let taken = self.lock().close();
        if let Some(mut cursor) = taken {
            cursor.close();
        }
    }
}

impl Drop for CursorData {
    fn drop(&mut self) {
        self.close();
    }
}

/// Static descriptor of stream cursor handles.
pub(crate) static CURSOR_DESC: HandleDesc<CursorData> = HandleDesc::new(STREAM_CURSOR_TYPE_ID);

/// Opens a traversal of `src` in `scope` and wraps it in a `+1` cursor handle.
pub(crate) fn open_cursor_handle(src: &SourceRef, scope: &Arc<Scope>) -> *mut ObjHeader {
    let cur = src.open(&OpenCtx {
        scope: Arc::clone(scope),
    });
    new_handle(&CURSOR_DESC, CursorData::new(cur))
}

/// Keep the result owned until every child has drained. Cancellation
/// during a join discards the pending result, including partial arrays.
pub(crate) fn with_internal_scope<R>(
    f: impl FnOnce(&Arc<Scope>) -> Result<R, ()>,
) -> Result<R, ()> {
    let scope = Scope::begin_boundary(None).map_err(|_| ())?;
    let result = f(&scope);
    let exit = scope.drain();
    scope.end();
    match exit {
        ScopeExitOutcome::Normal => result,
        ScopeExitOutcome::Interrupted(_) | ScopeExitOutcome::Error(_) => Err(()),
    }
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
    // SAFETY: The caller lends the live stream or null.
    // KANI: proof_stream_cursor_lifecycle
    let src = unsafe { source_of(stream) };
    let scope_arc = if scope.is_null() {
        Scope::begin(None)
    } else {
        // SAFETY: Caller guarantees non-null `scope` is a live `RtScope`.
        // KANI: proof_stream_cursor_lifecycle
        Arc::clone(unsafe { &(*scope).scope })
    };
    open_cursor_handle(&src, &scope_arc)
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
    // SAFETY: The caller holds a claim on a live handle or passes null.
    // KANI: proof_stream_cursor_lifecycle
    let pulled = unsafe { borrow_handle(cursor, &CURSOR_DESC, "stream cursor") }
        .map_or(Pull::Eof, CursorData::pull);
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
    if let Some(data) = unsafe { borrow_handle(cursor, &CURSOR_DESC, "stream cursor") } {
        data.close();
    }
}

/// Drains `stream` (borrowed `+0`) into a `+1` owned `Array<T>` written to
/// `*out_arr`. Returns `CallStatus::Ok`, or `CallStatus::Cancel` (writing
/// null) if interrupted.
///
/// # Safety
/// `stream` must be null or a live stream handle; `elem_ops` must describe its
/// element type. A non-null `out_arr` must accept one pointer.
// KANI: proof_stream_cursor_lifecycle
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_stream_to_array(
    stream: *mut ObjHeader,
    elem_ops: *const ElemOps,
    is_cyclic: bool,
    out_arr: *mut *mut BufferHeader,
) -> u8 {
    // SAFETY: The caller lends the ops table and a live stream or null.
    // KANI: proof_stream_cursor_lifecycle
    let (ops, src) = unsafe { (read_ops(elem_ops, "rt_stream_to_array"), source_of(stream)) };
    let result = with_internal_scope(|scope| {
        let mut cur = src.open(&OpenCtx {
            scope: Arc::clone(scope),
        });
        let mut batch = ArrayBuilder::new(ops, is_cyclic, 0);
        let result = loop {
            match cur.poll_next() {
                Pull::Item(item) => {
                    // SAFETY: The ABI pairs this exact source with its element
                    // operations. This loop collects without transforming.
                    // KANI: proof_stream_cursor_lifecycle
                    unsafe { batch.push(item) };
                }
                Pull::Eof => break Ok(batch),
                Pull::Cancel => break Err(()),
            }
        };
        cur.close();
        drop(cur);
        result
    });
    // SAFETY: The ABI provides a writable optional result slot. Keep the
    // batch owned until all producers drain, including on cancellation.
    // KANI: proof_stream_cursor_lifecycle
    unsafe { finish_array(result, out_arr) }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::scope::{
        BodyOutcome, Cancellation, CancellationError, WithCancellationOutcome, with_cancellation,
    };
    use std::sync::Weak;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct ClosingCursor {
        owner: Weak<CursorData>,
        closes: Arc<AtomicUsize>,
    }

    impl Cursor for ClosingCursor {
        fn next(&mut self) -> Pull {
            let owner = self.owner.upgrade().unwrap();
            // Check before re-entry so the previous lock-across-pull bug
            // fails immediately rather than deadlocking the test runner.
            assert!(owner.state.try_lock().is_ok());
            assert!(matches!(owner.pull(), Pull::Eof));
            owner.close();
            owner.close();
            Pull::Item(elem_box::ElemBox::scalar(42_i64))
        }

        fn close(&mut self) {
            let owner = self.owner.upgrade().unwrap();
            assert!(owner.state.try_lock().is_ok());
            self.closes.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// A string or a cursor once passed for an empty stream. Its items were
    /// lost, and a producer task could change a count that is not atomic.
    #[test]
    #[cfg_attr(miri, ignore = "starts a process")]
    fn an_object_of_another_kind_stops_the_program() {
        const CASE: &str = "FINCH_WRONG_STREAM_TEST";
        static OTHER: HandleDesc<u64> = HandleDesc::new(0x7E57_0003);
        if let Ok(case) = std::env::var(CASE) {
            let other = new_handle(&OTHER, 7);
            // SAFETY: `other` is a live object. Null stands for an empty stream.
            unsafe {
                match case.as_str() {
                    "open" => {
                        rt_stream_open_cursor(other, std::ptr::null_mut());
                    }
                    "merge" => {
                        merge_buf::rt_stream_merge_two(
                            std::ptr::null_mut(),
                            other,
                            &elem_box::I64_OPS,
                        );
                    }
                    "next" => {
                        rt_stream_cursor_next(other, std::ptr::null_mut(), std::ptr::null_mut());
                    }
                    _ => rt_stream_cursor_close(other),
                }
            }
            return;
        }
        for (case, kind) in [
            ("open", "stream"),
            ("merge", "stream"),
            ("next", "stream cursor"),
            ("close", "stream cursor"),
        ] {
            let name = "stream::tests::an_object_of_another_kind_stops_the_program";
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .env(CASE, case)
                .args(["--exact", name, "--nocapture"])
                .output()
                .unwrap();
            let error = String::from_utf8_lossy(&output.stderr);
            assert!(!output.status.success(), "{case}: {error}");
            let expected = format!("finch runtime trap: expected a {kind} but received another");
            assert!(error.contains(&expected), "{case}: {error}");
        }
    }

    #[test]
    fn closing_during_a_pull_discards_the_item_and_never_reopens() {
        let closes = Arc::new(AtomicUsize::new(0));
        let owner = Arc::new_cyclic(|owner| {
            CursorData::new(Box::new(ClosingCursor {
                owner: owner.clone(),
                closes: closes.clone(),
            }))
        });
        assert!(matches!(owner.pull(), Pull::Eof));
        assert!(matches!(owner.pull(), Pull::Eof));
        owner.close();
        drop(owner);
        assert_eq!(closes.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn cancellation_during_a_stream_drain_discards_the_result_and_skips_the_next_open() {
        let stop = Cancellation::new();
        let held = Arc::new(());
        let outcome = with_cancellation(&stop, None, |_| {
            let cancel = stop.clone();
            let result = with_internal_scope(|scope| {
                scope.register_on_cancel(Arc::new(move || cancel.cancel()));
                Ok(held.clone())
            });
            assert!(result.is_err());
            assert_eq!(Arc::strong_count(&held), 1);
            let skipped: Result<(), ()> = with_internal_scope(|_| panic!("unexpected open"));
            assert!(skipped.is_err());
            BodyOutcome::<(), ()>::Result(Ok(()))
        });
        assert_eq!(
            outcome,
            WithCancellationOutcome::Result(Err(CancellationError::Cancelled))
        );
        assert_eq!(with_internal_scope(|_| Ok(42)), Ok(42));
    }
}
