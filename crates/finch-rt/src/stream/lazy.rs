//! Lazy stream stages (zero child tasks): collection/range sources, `map`,
//! `filter`, `chain`, `zip`, untimed `batched`, and listener connections.
//! Each runs inline on whichever task pulls the cursor.

use std::sync::Arc;

use finch_abi::{BufferHeader, ObjHeader, RtAcceptThunk};

use crate::arc::rt_handle::OwnedHandle;
use crate::collections::array::{ElemOps, array_elem_ops_rc, rt_array_get, rt_array_len};
use crate::collections::set::{SetOps, rt_set_to_array};
use crate::stream::elem_box::{BOOL_OPS, ElemBox, I64_OPS, read_ops};
use crate::stream::pipe::{ArrayBuilder, Pull};
use crate::stream::thunk::Closure;
use crate::stream::{Cursor, OpenCtx, Source, SourceRef, new_stream, source_of};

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
#[unsafe(no_mangle)]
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
    // KANI: proof_stream_lazy_sources
    pub(crate) unsafe fn retain(arr: *const BufferHeader, ops: ElemOps) -> Self {
        let obj = arr.cast_mut().cast::<ObjHeader>();
        // SAFETY: Caller guarantees `arr` is null or live and owned by this task.
        // KANI: proof_stream_lazy_sources
        let held = unsafe { OwnedHandle::retain(obj) };
        if let Some(h) = &held {
            // SAFETY: We hold a claim; promoting before cross-task reads.
            // KANI: proof_stream_lazy_sources
            unsafe { crate::arc::header::rt_make_shared(h.as_ptr()) };
        }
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
        // KANI: proof_stream_lazy_sources
        unsafe { rt_array_len(self.buf()) }
    }

    /// Returns a `+1` copy of element `idx` (`idx < len()`).
    pub(crate) fn get(&self, idx: usize) -> ElemBox {
        let mut b = ElemBox::new_uninit(self.ops);
        // SAFETY: `idx < len` (callers check) and `b` fits one element.
        // KANI: proof_stream_lazy_sources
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

struct RangeSource {
    start: i64,
    end: i64,
    inclusive: bool,
}

struct RangeCursor {
    next: Option<i64>,
    end: i64,
    inclusive: bool,
}

impl Cursor for RangeCursor {
    fn next(&mut self) -> Pull {
        match range_step(self.next, self.end, self.inclusive) {
            Some((v, following)) => {
                self.next = following;
                Pull::Item(ElemBox::from_pod(v, I64_OPS))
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
        })
    }
}

/// `(start..<end).stream()` / `(start...end).stream()` over `Int`.
#[unsafe(no_mangle)]
pub extern "C" fn rt_stream_from_range(start: i64, end: i64, inclusive: bool) -> *mut ObjHeader {
    new_stream(Arc::new(RangeSource {
        start,
        end,
        inclusive,
    }))
}

// ---------------------------------------------------------------------------
// map / filter
// ---------------------------------------------------------------------------

struct MapSource {
    up: SourceRef,
    f: Arc<Closure>,
    out_ops: ElemOps,
}

struct MapCursor {
    up: Box<dyn Cursor>,
    f: Arc<Closure>,
    out_ops: ElemOps,
}

impl Cursor for MapCursor {
    fn next(&mut self) -> Pull {
        match self.up.next() {
            Pull::Item(x) => match self.f.call1(x, self.out_ops) {
                Ok(y) => Pull::Item(y),
                Err(_) => Pull::Cancel,
            },
            other => other,
        }
    }

    fn close(&mut self) {
        self.up.close();
    }
}

impl Source for MapSource {
    fn depth(&self) -> u32 {
        self.up.depth()
    }

    fn open(&self, ctx: &OpenCtx) -> Box<dyn Cursor> {
        Box::new(MapCursor {
            up: self.up.open(ctx),
            f: Arc::clone(&self.f),
            out_ops: self.out_ops,
        })
    }
}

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
    fn_ptr: *const (),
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
    // SAFETY: Caller guarantees `fn_ptr`/`env_ptr` validity.
    // KANI: proof_stream_lazy_sources
    let Some(f) = (unsafe { Closure::capture(fn_ptr, env_ptr) }) else {
        return empty_stream();
    };
    new_stream(Arc::new(MapSource {
        up: source_of(upstream),
        f: Arc::new(f),
        out_ops,
    }))
}

struct FilterSource {
    up: SourceRef,
    f: Arc<Closure>,
}

struct FilterCursor {
    up: Box<dyn Cursor>,
    f: Arc<Closure>,
}

impl Cursor for FilterCursor {
    fn next(&mut self) -> Pull {
        loop {
            match self.up.poll_next() {
                Pull::Item(x) => match self.f.call1(x.clone_value(), BOOL_OPS) {
                    Ok(keep) => {
                        if keep.read_pod::<u8>().unwrap_or(0) != 0 {
                            return Pull::Item(x);
                        }
                    }
                    Err(_) => return Pull::Cancel,
                },
                other => return other,
            }
        }
    }

    fn close(&mut self) {
        self.up.close();
    }
}

impl Source for FilterSource {
    fn depth(&self) -> u32 {
        self.up.depth()
    }

    fn open(&self, ctx: &OpenCtx) -> Box<dyn Cursor> {
        Box::new(FilterCursor {
            up: self.up.open(ctx),
            f: Arc::clone(&self.f),
        })
    }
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
    fn_ptr: *const (),
    env_ptr: *mut u8,
    elem_ops: *const ElemOps,
) -> *mut ObjHeader {
    // SAFETY: Caller guarantees `elem_ops` is valid.
    // KANI: proof_stream_lazy_sources
    let _ = unsafe { read_ops(elem_ops, "rt_stream_filter") };
    // SAFETY: Caller guarantees `fn_ptr`/`env_ptr` validity.
    // KANI: proof_stream_lazy_sources
    let Some(f) = (unsafe { Closure::capture(fn_ptr, env_ptr) }) else {
        return empty_stream();
    };
    new_stream(Arc::new(FilterSource {
        up: source_of(upstream),
        f: Arc::new(f),
    }))
}

// ---------------------------------------------------------------------------
// chain / zip
// ---------------------------------------------------------------------------

struct ChainSource {
    first: SourceRef,
    second: SourceRef,
}

struct ChainCursor {
    ctx: OpenCtx,
    cur: Option<Box<dyn Cursor>>,
    second: Option<SourceRef>,
}

impl Cursor for ChainCursor {
    fn next(&mut self) -> Pull {
        loop {
            let Some(cur) = self.cur.as_mut() else {
                return Pull::Eof;
            };
            match cur.next() {
                Pull::Eof => {
                    if let Some(mut done) = self.cur.take() {
                        done.close();
                    }
                    match self.second.take() {
                        Some(s) => self.cur = Some(s.open(&self.ctx)),
                        None => return Pull::Eof,
                    }
                }
                other => return other,
            }
        }
    }

    fn close(&mut self) {
        self.second = None;
        if let Some(mut c) = self.cur.take() {
            c.close();
        }
    }
}

impl Source for ChainSource {
    fn depth(&self) -> u32 {
        self.first.depth().max(self.second.depth())
    }

    fn open(&self, ctx: &OpenCtx) -> Box<dyn Cursor> {
        Box::new(ChainCursor {
            ctx: ctx.clone(),
            cur: Some(self.first.open(ctx)),
            second: Some(Arc::clone(&self.second)),
        })
    }
}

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
    // SAFETY: Caller guarantees `elem_ops` is valid.
    // KANI: proof_stream_lazy_sources
    let _ = unsafe { read_ops(elem_ops, "rt_stream_chain") };
    new_stream(Arc::new(ChainSource {
        first: source_of(first),
        second: source_of(second),
    }))
}

struct ZipSource {
    a: SourceRef,
    b: SourceRef,
    pair_ops: ElemOps,
    b_offset: usize,
}

struct ZipCursor {
    a: Box<dyn Cursor>,
    b: Box<dyn Cursor>,
    pair_ops: ElemOps,
    b_offset: usize,
    done: bool,
}

impl Cursor for ZipCursor {
    fn next(&mut self) -> Pull {
        if self.done {
            return Pull::Eof;
        }
        let a = match self.a.next() {
            Pull::Item(x) => x,
            other => {
                self.done = true;
                return other;
            }
        };
        let b = match self.b.next() {
            Pull::Item(y) => y,
            other => {
                self.done = true;
                drop(a);
                return other;
            }
        };
        let mut pair = ElemBox::new_uninit(self.pair_ops);
        let base = pair.as_mut_ptr();
        // SAFETY: `pair_ops` describes a struct holding `A` at offset 0 and `B`
        // at `b_offset`; both owned claims move into the pair.
        // KANI: proof_stream_lazy_sources
        unsafe {
            a.move_into(base);
            b.move_into(base.add(self.b_offset));
            pair.assume_init();
        }
        Pull::Item(pair)
    }

    fn close(&mut self) {
        self.a.close();
        self.b.close();
    }
}

impl Source for ZipSource {
    fn depth(&self) -> u32 {
        self.a.depth().max(self.b.depth())
    }

    fn open(&self, ctx: &OpenCtx) -> Box<dyn Cursor> {
        Box::new(ZipCursor {
            a: self.a.open(ctx),
            b: self.b.open(ctx),
            pair_ops: self.pair_ops,
            b_offset: self.b_offset,
            done: false,
        })
    }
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
    if a.elem_size > pair_b_offset || pair_b_offset.saturating_add(b.elem_size) > pair.elem_size {
        eprintln!("finch runtime trap: rt_stream_zip pair layout does not fit both elements");
        std::process::abort();
    }
    new_stream(Arc::new(ZipSource {
        a: source_of(first),
        b: source_of(second),
        pair_ops: pair,
        b_offset: pair_b_offset,
    }))
}

// ---------------------------------------------------------------------------
// batched (untimed) & listener connections
// ---------------------------------------------------------------------------

/// Pure chunk-boundary rule shared by untimed and timed batching.
pub(crate) const fn batch_full(len: usize, max_size: usize) -> bool {
    len >= max_size
}

pub(crate) struct BatchedSource {
    pub(crate) up: SourceRef,
    pub(crate) max: usize,
    pub(crate) ops: ElemOps,
    pub(crate) cyclic: bool,
}

struct BatchedCursor {
    up: Box<dyn Cursor>,
    max: usize,
    ops: ElemOps,
    cyclic: bool,
    done: bool,
}

impl Cursor for BatchedCursor {
    fn next(&mut self) -> Pull {
        if self.done {
            return Pull::Eof;
        }
        let mut b = ArrayBuilder::new(self.ops, self.cyclic, self.max);
        let mut n = 0usize;
        while !batch_full(n, self.max) {
            match self.up.poll_next() {
                Pull::Item(x) => {
                    b.push(x);
                    n += 1;
                }
                Pull::Eof => {
                    self.done = true;
                    break;
                }
                Pull::Cancel => {
                    self.done = true;
                    return Pull::Cancel;
                }
            }
        }
        if n == 0 {
            return Pull::Eof;
        }
        let arr = b.finish();
        Pull::Item(ElemBox::from_pod(arr as usize, array_elem_ops_rc()))
    }

    fn close(&mut self) {
        self.up.close();
    }
}

impl Source for BatchedSource {
    fn depth(&self) -> u32 {
        self.up.depth()
    }

    fn open(&self, ctx: &OpenCtx) -> Box<dyn Cursor> {
        Box::new(BatchedCursor {
            up: self.up.open(ctx),
            max: self.max,
            ops: self.ops,
            cyclic: self.cyclic,
            done: false,
        })
    }
}

/// `stream.batched(size:flushAfterMs:)`: yields `+1` owned `Array<T>` chunks
/// of `1..=max_size` elements. With `flush_after_ms > 0` a producer task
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
    // SAFETY: Caller guarantees `elem_ops` is valid.
    // KANI: proof_stream_lazy_sources
    let ops = unsafe { read_ops(elem_ops, "rt_stream_batched") };
    let max = usize::try_from(max_size.max(1)).unwrap_or(usize::MAX);
    let up = source_of(upstream);
    if flush_after_ms > 0 {
        let flush_ns = u64::try_from(flush_after_ms)
            .unwrap_or(u64::MAX)
            .saturating_mul(1_000_000);
        new_stream(Arc::new(crate::stream::par_stage::TimedBatchSource {
            up,
            max,
            flush_ns,
            ops,
            cyclic: arr_desc_is_cyclic,
        }))
    } else {
        new_stream(Arc::new(BatchedSource {
            up,
            max,
            ops,
            cyclic: arr_desc_is_cyclic,
        }))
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
    let held = unsafe { OwnedHandle::retain(listener) };
    if let Some(h) = &held {
        // SAFETY: Promote before the listener may be pulled from another task.
        // KANI: proof_stream_lazy_sources
        unsafe { crate::arc::header::rt_make_shared(h.as_ptr()) };
    }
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
}
