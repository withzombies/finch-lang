//! Lazy stream stages (zero child tasks): collection/range sources, `map`,
//! `filter`, `chain`, `zip`, untimed `batched`, and listener connections.
//! Each runs inline on whichever task pulls the cursor.

use std::sync::Arc;

use finch_abi::{BufferHeader, ObjHeader, RtAcceptThunk, RtUnaryThunk};

use crate::arc::rt_handle::OwnedHandle;
use crate::collections::array::{ElemOps, rt_array_get, rt_array_len};
use crate::collections::set::{SetOps, rt_set_to_array};
use crate::stream::elem_box::{ElemBox, read_ops};
use crate::stream::inline::{Op, stage};
use crate::stream::pipe::Pull;
use crate::stream::thunk::Closure;
use crate::stream::{Cursor, OpenCtx, Source, new_stream, source_of};

// ---------------------------------------------------------------------------
// Empty
// ---------------------------------------------------------------------------

/// The empty stream.
pub(crate) struct EmptySource;

struct EmptyCursor;

impl Cursor for EmptyCursor {
    fn next(&mut self) -> Pull {
        Pull::Eof
    }
}

impl Source for EmptySource {
    fn open(&self, _ctx: &OpenCtx) -> Box<dyn Cursor> {
        Box::new(EmptyCursor)
    }
}

/// Returns a `+1` handle to the empty stream.
pub extern "C" fn rt_stream_empty() -> *mut ObjHeader {
    new_stream(Arc::new(EmptySource))
}

// ---------------------------------------------------------------------------
// Array / Set
// ---------------------------------------------------------------------------

/// Lazy source over a retained, shared-promoted `Array<T>` snapshot.
pub(crate) struct ArraySource {
    arr: Option<OwnedHandle>,
    ops: ElemOps,
}

impl ArraySource {
    /// Retains (`+1`) and promotes a borrowed array for cross-task reads.
    ///
    /// # Safety
    /// `arr` must be null or a live `Array<T>` buffer of `ops` elements.
    // KANI: proof_stream_array_capture
    pub(crate) unsafe fn retain(arr: *const BufferHeader, ops: ElemOps) -> Self {
        let obj = arr.cast_mut().cast::<ObjHeader>();
        // SAFETY: Caller guarantees `arr` is null or live and owned by this task.
        // KANI: proof_stream_array_capture
        let held = unsafe { OwnedHandle::capture(obj) };
        Self { arr: held, ops }
    }

    fn buf(&self) -> *const BufferHeader {
        self.arr
            .as_ref()
            .map_or(core::ptr::null(), |h| h.as_ptr().cast::<BufferHeader>())
    }

    /// Number of elements in the snapshot.
    pub(crate) fn len(&self) -> usize {
        // SAFETY: `buf()` is null or our retained live array.
        // KANI: proof_stream_array_capture
        unsafe { rt_array_len(self.buf()) }
    }

    /// Returns a `+1` copy of element `idx` (`idx < len()`).
    pub(crate) fn get(&self, idx: usize) -> ElemBox {
        let mut b = ElemBox::new_uninit(self.ops);
        // SAFETY: `idx < len` (callers check) and `b` fits one element.
        // KANI: proof_stream_array_capture
        unsafe {
            rt_array_get(self.buf(), idx, b.as_mut_ptr());
            b.assume_init();
        }
        b
    }
}

struct ArrayCursor {
    src: Arc<ArraySource>,
    idx: usize,
}

impl Cursor for ArrayCursor {
    fn next(&mut self) -> Pull {
        if self.idx >= self.src.len() {
            return Pull::Eof;
        }
        let item = self.src.get(self.idx);
        self.idx += 1;
        Pull::Item(item)
    }
}

struct ArraySourceRef(Arc<ArraySource>);

impl Source for ArraySourceRef {
    fn open(&self, _ctx: &OpenCtx) -> Box<dyn Cursor> {
        Box::new(ArrayCursor {
            src: Arc::clone(&self.0),
            idx: 0,
        })
    }
}

/// `array.stream()`: lazy stream over a snapshot of `arr` (borrowed `+0`).
///
/// # Safety
/// `arr` must be null or a live `Array<T>`; `elem_ops` must describe `T`.
// KANI: proof_stream_lazy_sources
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_stream_from_array(
    arr: *const BufferHeader,
    elem_ops: *const ElemOps,
) -> *mut ObjHeader {
    // SAFETY: Caller guarantees `elem_ops` is valid.
    // KANI: proof_stream_lazy_sources
    let ops = unsafe { read_ops(elem_ops, "rt_stream_from_array") };
    // SAFETY: Caller guarantees `arr` is null or a live array of `ops`.
    // KANI: proof_stream_lazy_sources
    let src = unsafe { ArraySource::retain(arr, ops) };
    new_stream(Arc::new(ArraySourceRef(Arc::new(src))))
}

/// `set.stream()`: lazy stream over a snapshot of `set`'s elements in
/// unspecified order (borrowed `+0`).
///
/// # Safety
/// `set` must be null or a live `Set<T>`; `set_ops` / `elem_ops` describe `T`.
// KANI: proof_stream_lazy_sources
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_stream_from_set(
    set: *const BufferHeader,
    set_ops: *const SetOps,
    elem_ops: *const ElemOps,
) -> *mut ObjHeader {
    let _ = set_ops;
    // SAFETY: Caller guarantees `elem_ops` is valid.
    // KANI: proof_stream_lazy_sources
    let ops = unsafe { read_ops(elem_ops, "rt_stream_from_set") };
    // SAFETY: Caller guarantees `set` is null or a live set.
    // KANI: proof_stream_lazy_sources
    let arr = unsafe { rt_set_to_array(set) };
    // SAFETY: `arr` is a fresh `+1` array of the set's element type.
    // KANI: proof_stream_lazy_sources
    let src = unsafe { ArraySource::retain(arr, ops) };
    if !arr.is_null() {
        // SAFETY: Drop the temporary `+1` claim (the source retained its own).
        // KANI: proof_stream_lazy_sources
        unsafe { crate::arc::header::rt_rc_dec(arr.cast::<ObjHeader>()) };
    }
    new_stream(Arc::new(ArraySourceRef(Arc::new(src))))
}

// ---------------------------------------------------------------------------
// Range
// ---------------------------------------------------------------------------

/// Pure range-stepping kernel: returns the value to yield and the next cursor
/// state (`None` once exhausted). Never overflows, including at `i64::MAX`.
pub(crate) const fn range_step(
    next: Option<i64>,
    end: i64,
    inclusive: bool,
) -> Option<(i64, Option<i64>)> {
    let Some(cur) = next else {
        return None;
    };
    let in_range = if inclusive { cur <= end } else { cur < end };
    if !in_range {
        return None;
    }
    let following = if cur == end { None } else { cur.checked_add(1) };
    Some((cur, following))
}

/// The integer type of a range. The bounds arrive as `i64` positions in
/// the same order, so 64-bit unsigned values have their top bit inverted.
#[derive(Clone, Copy)]
struct RangeElement {
    bits: u8,
    signed: bool,
}

impl RangeElement {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    fn item(self, position: i64) -> ElemBox {
        // A narrower type keeps the low bits of its position.
        match self.bits {
            8 => ElemBox::scalar(position as u8),
            16 => ElemBox::scalar(position as u16),
            32 => ElemBox::scalar(position as u32),
            _ if self.signed => ElemBox::scalar(position),
            _ => ElemBox::scalar(position ^ i64::MIN),
        }
    }
}

struct RangeSource {
    start: i64,
    end: i64,
    inclusive: bool,
    element: RangeElement,
}

struct RangeCursor {
    next: Option<i64>,
    end: i64,
    inclusive: bool,
    element: RangeElement,
}

impl Cursor for RangeCursor {
    fn next(&mut self) -> Pull {
        match range_step(self.next, self.end, self.inclusive) {
            Some((v, following)) => {
                self.next = following;
                Pull::Item(self.element.item(v))
            }
            None => {
                self.next = None;
                Pull::Eof
            }
        }
    }
}

impl Source for RangeSource {
    fn open(&self, _ctx: &OpenCtx) -> Box<dyn Cursor> {
        Box::new(RangeCursor {
            next: Some(self.start),
            end: self.end,
            inclusive: self.inclusive,
            element: self.element,
        })
    }
}

/// `(start..<end).stream()` / `(start...end).stream()` over an integer type.
#[unsafe(no_mangle)]
pub extern "C" fn rt_stream_from_range(
    start: i64,
    end: i64,
    inclusive: bool,
    bits: u8,
    signed: bool,
) -> *mut ObjHeader {
    new_stream(Arc::new(RangeSource {
        start,
        end,
        inclusive,
        element: RangeElement { bits, signed },
    }))
}

// ---------------------------------------------------------------------------
// map / filter
// ---------------------------------------------------------------------------

fn empty_stream() -> *mut ObjHeader {
    rt_stream_empty()
}

/// `stream.map { ... }` (lazy). `env_ptr` is borrowed `+0` and retained by
/// the stream until it is destroyed.
///
/// # Safety
/// `upstream` must be null or a live stream; `fn_ptr` must be a valid
/// [`finch_abi::RtUnaryThunk`] mapping `in_ops` values to `out_ops` values;
/// `env_ptr` must be null or a live closure environment.
// KANI: proof_stream_lazy_sources
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_stream_map(
    upstream: *mut ObjHeader,
    fn_ptr: Option<RtUnaryThunk>,
    env_ptr: *mut u8,
    in_ops: *const ElemOps,
    out_ops: *const ElemOps,
) -> *mut ObjHeader {
    // SAFETY: Caller guarantees both tables are valid.
    // KANI: proof_stream_lazy_sources
    let (_, out_ops) = unsafe {
        (
            read_ops(in_ops, "rt_stream_map"),
            read_ops(out_ops, "rt_stream_map"),
        )
    };
    // SAFETY: The caller lends a valid closure and a live stream or null.
    // KANI: proof_stream_lazy_sources
    let (f, up) = unsafe {
        let Some(f) = Closure::capture(fn_ptr, env_ptr) else {
            return empty_stream();
        };
        (f, source_of(upstream))
    };
    stage(up, Op::Map(Arc::new(f), out_ops))
}

/// `stream.filter { ... }` (lazy). The predicate thunk receives a `+1` copy
/// of each element and returns `Bool`.
///
/// # Safety
/// As for [`rt_stream_map`], with `fn_ptr` returning a 1-byte `Bool`.
// KANI: proof_stream_lazy_sources
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_stream_filter(
    upstream: *mut ObjHeader,
    fn_ptr: Option<RtUnaryThunk>,
    env_ptr: *mut u8,
    elem_ops: *const ElemOps,
) -> *mut ObjHeader {
    // SAFETY: Caller guarantees `elem_ops` is valid.
    // KANI: proof_stream_lazy_sources
    let _ = unsafe { read_ops(elem_ops, "rt_stream_filter") };
    // SAFETY: The caller lends a valid closure and a live stream or null.
    // KANI: proof_stream_lazy_sources
    let (f, up) = unsafe {
        let Some(f) = Closure::capture(fn_ptr, env_ptr) else {
            return empty_stream();
        };
        (f, source_of(upstream))
    };
    stage(up, Op::Filter(Arc::new(f)))
}

// ---------------------------------------------------------------------------
// chain / zip
// ---------------------------------------------------------------------------

/// `first.chain(second)`: all of `first`, then all of `second` (lazy).
///
/// # Safety
/// `first`/`second` must be null or live streams of `elem_ops` elements.
// KANI: proof_stream_lazy_sources
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_stream_chain(
    first: *mut ObjHeader,
    second: *mut ObjHeader,
    elem_ops: *const ElemOps,
) -> *mut ObjHeader {
    // SAFETY: The caller lends a valid ops table and two streams or null.
    // KANI: proof_stream_lazy_sources
    let (first, second) = unsafe {
        read_ops(elem_ops, "rt_stream_chain");
        (source_of(first), source_of(second))
    };
    stage(first, Op::Chain(second))
}

/// `first.zip(second)`: pairs `(A, B)` laid out per `pair_ops` with `B` at
/// `pair_b_offset`; ends with the shorter stream (lazy).
///
/// # Safety
/// Streams must be null or live; the ops tables must be valid and
/// `pair_b_offset + b.elem_size <= pair.elem_size`.
// KANI: proof_stream_lazy_sources
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_stream_zip(
    first: *mut ObjHeader,
    second: *mut ObjHeader,
    a_ops: *const ElemOps,
    b_ops: *const ElemOps,
    pair_ops: *const ElemOps,
    pair_b_offset: usize,
) -> *mut ObjHeader {
    // SAFETY: Caller guarantees all tables are valid.
    // KANI: proof_stream_lazy_sources
    let (a, b, pair) = unsafe {
        (
            read_ops(a_ops, "rt_stream_zip"),
            read_ops(b_ops, "rt_stream_zip"),
            read_ops(pair_ops, "rt_stream_zip"),
        )
    };
    if a.elem_size > pair_b_offset
        || pair_b_offset
            .checked_add(b.elem_size)
            .is_none_or(|end| end > pair.elem_size)
    {
        eprintln!("finch runtime trap: rt_stream_zip pair layout does not fit both elements");
        std::process::abort();
    }
    // SAFETY: Both input streams are borrowed live or null.
    // KANI: proof_stream_lazy_sources
    let (first, second) = unsafe { (source_of(first), source_of(second)) };
    stage(first, Op::Zip(second, pair, pair_b_offset))
}

// ---------------------------------------------------------------------------
// batched (untimed) & listener connections
// ---------------------------------------------------------------------------

/// Pure chunk-boundary rule shared by untimed and timed batching.
pub(crate) const fn batch_full(len: usize, max_size: usize) -> bool {
    len >= max_size
}

/// Created only when `rt_stream_batched` binds a trusted element table
/// to the corresponding source. Neither stage exposes the token again.
#[derive(Clone, Copy)]
pub(super) struct BatchLayout(ElemOps);

impl BatchLayout {
    pub(super) fn ops(self) -> ElemOps {
        self.0
    }
}

/// `stream.batched(size:flushAfter:)`: yields `+1` owned `Array<T>` chunks
/// of `1..=max_size` elements. With `flush_after_ms >= 0` a producer task
/// pulls upstream concurrently and a partial chunk is flushed once
/// `flush_after_ms` elapses after its first element.
///
/// # Safety
/// `upstream` must be null or a live stream of `elem_ops` elements.
// KANI: proof_stream_lazy_sources
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_stream_batched(
    upstream: *mut ObjHeader,
    max_size: i64,
    flush_after_ms: i64,
    elem_ops: *const ElemOps,
    arr_desc_is_cyclic: bool,
) -> *mut ObjHeader {
    // SAFETY: The caller lends the ops table and a live stream or null.
    // KANI: proof_stream_lazy_sources
    let (ops, up) = unsafe { (read_ops(elem_ops, "rt_stream_batched"), source_of(upstream)) };
    let max = usize::try_from(max_size.max(1)).unwrap_or(usize::MAX);
    let layout = BatchLayout(ops);
    // A negative time means that only the size ends a batch.
    if let Ok(flush_after_ms) = u64::try_from(flush_after_ms) {
        let flush_ns = flush_after_ms.saturating_mul(1_000_000);
        new_stream(Arc::new(crate::stream::par_stage::TimedBatchSource {
            up,
            max,
            flush_ns,
            layout,
            cyclic: arr_desc_is_cyclic,
        }))
    } else {
        stage(up, Op::Batch(max, layout, arr_desc_is_cyclic))
    }
}

struct ListenerSource {
    listener: Option<OwnedHandle>,
    accept: RtAcceptThunk,
    out_ops: ElemOps,
}

struct ListenerCursor {
    listener: Option<OwnedHandle>,
    accept: RtAcceptThunk,
    out_ops: ElemOps,
}

impl Cursor for ListenerCursor {
    fn next(&mut self) -> Pull {
        let Some(l) = self.listener.as_ref() else {
            return Pull::Eof;
        };
        let mut conn = ElemBox::new_uninit(self.out_ops);
        // SAFETY: `l` is a live listener handle we hold a claim on and `conn`
        // fits one connection element.
        // KANI: proof_stream_lazy_sources
        let status = unsafe { (self.accept)(l.as_ptr(), conn.as_mut_ptr()) };
        match status {
            0 => {
                // SAFETY: On `Ok` the thunk wrote one owned connection.
                // KANI: proof_stream_lazy_sources
                unsafe { conn.assume_init() };
                Pull::Item(conn)
            }
            1 => {
                self.listener = None;
                Pull::Eof
            }
            _ => Pull::Cancel,
        }
    }

    fn close(&mut self) {
        self.listener = None;
    }
}

impl Source for ListenerSource {
    fn open(&self, _ctx: &OpenCtx) -> Box<dyn Cursor> {
        Box::new(ListenerCursor {
            listener: self.listener.clone(),
            accept: self.accept,
            out_ops: self.out_ops,
        })
    }
}

/// `listener.connections()`: lazy stream of accepted connections. Each pull
/// calls `accept_thunk(listener, out)`; `Err` ends the stream.
///
/// # Safety
/// `listener` must be null or a live listener handle (borrowed `+0`);
/// `accept_thunk` must follow [`RtAcceptThunk`]; `out_ops` must be valid.
// KANI: proof_stream_lazy_sources
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_listener_connections_stream(
    listener: *mut ObjHeader,
    accept_thunk: RtAcceptThunk,
    out_ops: *const ElemOps,
) -> *mut ObjHeader {
    // SAFETY: Caller guarantees `out_ops` is valid.
    // KANI: proof_stream_lazy_sources
    let out_ops = unsafe { read_ops(out_ops, "rt_listener_connections_stream") };
    // SAFETY: Caller guarantees `listener` is null or live.
    // KANI: proof_stream_lazy_sources
    let held = unsafe { OwnedHandle::capture(listener) };
    new_stream(Arc::new(ListenerSource {
        listener: held,
        accept: accept_thunk,
        out_ops,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_step_handles_bounds_without_overflow() {
        let mut next = Some(i64::MAX - 1);
        let mut seen = Vec::new();
        while let Some((v, n)) = range_step(next, i64::MAX, true) {
            seen.push(v);
            next = n;
        }
        assert_eq!(seen, vec![i64::MAX - 1, i64::MAX]);
        assert!(range_step(Some(3), 3, false).is_none());
        assert_eq!(range_step(Some(3), 3, true), Some((3, None)));
        assert!(range_step(Some(5), 3, true).is_none());
    }

    #[test]
    fn a_range_item_has_the_layout_of_its_integer_type() {
        let item = |bits, signed, position| RangeElement { bits, signed }.item(position);
        // SAFETY: Each box holds one initialized integer of the type it is read as.
        unsafe {
            assert_eq!(item(8, false, 255).read_prefix::<u8>(), Some(u8::MAX));
            assert_eq!(item(8, true, -128).read_prefix::<i8>(), Some(i8::MIN));
            assert_eq!(item(16, true, -2).read_prefix::<i16>(), Some(-2));
            assert_eq!(item(32, false, 1 << 31).read_prefix::<u32>(), Some(1 << 31));
            assert_eq!(item(64, true, -1).read_prefix::<i64>(), Some(-1));
            assert_eq!(item(64, false, i64::MIN).read_prefix::<u64>(), Some(0));
            assert_eq!(
                item(64, false, i64::MAX).read_prefix::<u64>(),
                Some(u64::MAX)
            );
            assert_eq!(item(8, false, 7).read_prefix::<u16>(), None);
        }
    }
}
