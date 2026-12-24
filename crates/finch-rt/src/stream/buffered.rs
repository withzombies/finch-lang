//! Concurrent buffering stream stages: `buffer(capacity:)`, `latest()`, and
//! timed `batched(size:flushAfter:)`, plus the shared upstream `pump` loop.

use std::sync::Arc;

use finch_abi::ObjHeader;

use crate::collections::array::ElemOps;
use crate::stream::elem_box::{ElemBox, read_ops};
use crate::stream::pipe::{
    ArrayBuilder, Pipe, Pull, StageCtl, TimedPull, WriterGuard, spawn_stage_worker,
};
use crate::stream::{Cursor, OpenCtx, Source, SourceRef, new_stream, source_of};
use crate::sync::bridge::scheduler_hooks;
use crate::sync::monitor::Monitor;

/// How a producer loop ended.
pub(crate) enum PumpEnd {
    Eof,
    Cancel,
    Rejected,
}

/// Opens `up` on the calling (producer) task and feeds every promoted item
/// to `sink` until end-of-stream, cancellation, or `sink` rejects an item.
pub(crate) fn pump(
    up: &SourceRef,
    ctx: &OpenCtx,
    mut sink: impl FnMut(ElemBox) -> bool,
) -> PumpEnd {
    let mut cur = up.open(ctx);
    let end = loop {
        match cur.poll_next() {
            Pull::Item(mut x) => {
                x.promote();
                if !sink(x) {
                    break PumpEnd::Rejected;
                }
            }
            Pull::Eof => break PumpEnd::Eof,
            Pull::Cancel => break PumpEnd::Cancel,
        }
    };
    cur.close();
    end
}

// ---------------------------------------------------------------------------
// buffer(capacity:)
// ---------------------------------------------------------------------------

struct BufferSource {
    up: SourceRef,
    cap: usize,
}

struct PipeCursor {
    pipe: Arc<Pipe<ElemBox>>,
    ctl: Arc<StageCtl>,
}

impl Cursor for PipeCursor {
    fn next(&mut self) -> Pull {
        self.pipe.pop()
    }

    fn close(&mut self) {
        self.ctl.stop();
        self.pipe.close_reader();
    }
}

impl Drop for PipeCursor {
    fn drop(&mut self) {
        self.close();
    }
}

/// Spawns one producer pumping `up` into a fresh pipe of `cap` slots.
fn spawn_pipe_producer(up: &SourceRef, ctx: &OpenCtx, cap: usize, depth: u32) -> PipeCursor {
    let pipe = Arc::new(Pipe::new(cap, 1));
    let ctl = StageCtl::new();
    let w = WriterGuard::new(Arc::clone(&pipe));
    let up = up.clone();
    let ctx2 = ctx.clone();
    let spawned = spawn_stage_worker(&ctx.scope, &ctl, depth, move || {
        let end = pump(&up, &ctx2, |x| w.pipe().push(x).is_ok());
        if matches!(end, PumpEnd::Cancel) {
            w.pipe().cancel();
        }
    });
    if !spawned {
        pipe.cancel();
    }
    PipeCursor { pipe, ctl }
}

impl Source for BufferSource {
    fn depth(&self) -> u32 {
        self.up.depth()
    }

    fn open(&self, ctx: &OpenCtx) -> Box<dyn Cursor> {
        Box::new(spawn_pipe_producer(&self.up, ctx, self.cap, self.depth()))
    }
}

/// `stream.buffer(capacity:)`: a producer task pulls upstream ahead of the
/// consumer into a bounded queue of `capacity.max(1)` slots, parking when full.
///
/// # Safety
/// `upstream` must be null or a live stream of `elem_ops` elements.
// KANI: proof_stream_par_stage_sizing
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_stream_buffer(
    upstream: *mut ObjHeader,
    capacity: i64,
    elem_ops: *const ElemOps,
) -> *mut ObjHeader {
    // SAFETY: The caller lends the ops table and a live stream or null.
    // KANI: proof_stream_par_stage_sizing
    let up = unsafe {
        read_ops(elem_ops, "rt_stream_buffer");
        source_of(upstream)
    };
    new_stream(Arc::new(BufferSource {
        up,
        cap: usize::try_from(capacity.max(1)).unwrap_or(usize::MAX),
    }))
}

// ---------------------------------------------------------------------------
// latest()
// ---------------------------------------------------------------------------

#[derive(Default)]
struct LatestState {
    val: Option<ElemBox>,
    done: bool,
    cancelled: bool,
    closed: bool,
}

struct LatestSource {
    up: SourceRef,
}

struct LatestCursor {
    mon: Arc<Monitor<LatestState>>,
    ctl: Arc<StageCtl>,
}

impl Cursor for LatestCursor {
    fn next(&mut self) -> Pull {
        let r = self.mon.wait_until(None, true, |st| {
            if let Some(v) = st.val.take() {
                return Some(Pull::Item(v));
            }
            if st.cancelled {
                return Some(Pull::Cancel);
            }
            if st.done || st.closed {
                return Some(Pull::Eof);
            }
            None
        });
        r.unwrap_or(Pull::Cancel)
    }

    fn close(&mut self) {
        self.ctl.stop();
        let dropped = self.mon.update(|st| {
            st.closed = true;
            st.val.take()
        });
        drop(dropped);
    }
}

impl Drop for LatestCursor {
    fn drop(&mut self) {
        self.close();
    }
}

impl Source for LatestSource {
    fn depth(&self) -> u32 {
        self.up.depth()
    }

    fn open(&self, ctx: &OpenCtx) -> Box<dyn Cursor> {
        let mon = Arc::new(Monitor::new(LatestState::default()));
        let ctl = StageCtl::new();
        let m2 = Arc::clone(&mon);
        let up = self.up.clone();
        let ctx2 = ctx.clone();
        struct DoneGuard(Arc<Monitor<LatestState>>);
        impl Drop for DoneGuard {
            fn drop(&mut self) {
                self.0.update(|st| st.done = true);
            }
        }
        let guard = DoneGuard(Arc::clone(&mon));
        let spawned = spawn_stage_worker(&ctx.scope, &ctl, self.depth(), move || {
            let _guard = guard;
            let end = pump(&up, &ctx2, |x| {
                let (accepted, displaced) = m2.update(|st| {
                    if st.closed {
                        (false, Some(x))
                    } else {
                        (true, st.val.replace(x))
                    }
                });
                // Displaced (unread) snapshots are released here, once.
                drop(displaced);
                accepted
            });
            if matches!(end, PumpEnd::Cancel) {
                m2.update(|st| st.cancelled = true);
            }
        });
        if !spawned {
            mon.update(|st| st.cancelled = true);
        }
        Box::new(LatestCursor { mon, ctl })
    }
}

/// `stream.latest()`: a producer overwrites a single slot with each new value;
/// the consumer always receives the most recent unread snapshot. Displaced
/// unread values are released exactly once.
///
/// # Safety
/// `upstream` must be null or a live stream of `elem_ops` elements.
// KANI: proof_stream_par_stage_sizing
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_stream_latest(
    upstream: *mut ObjHeader,
    elem_ops: *const ElemOps,
) -> *mut ObjHeader {
    // SAFETY: The caller lends the ops table and a live stream or null.
    // KANI: proof_stream_par_stage_sizing
    let up = unsafe {
        read_ops(elem_ops, "rt_stream_latest");
        source_of(upstream)
    };
    new_stream(Arc::new(LatestSource { up }))
}

// ---------------------------------------------------------------------------
// timed batched(size:flushAfter:)
// ---------------------------------------------------------------------------

pub(super) struct TimedBatchSource {
    pub(super) up: SourceRef,
    pub(super) max: usize,
    pub(super) flush_ns: u64,
    pub(super) layout: super::lazy::BatchLayout,
    pub(super) cyclic: bool,
}

struct TimedBatchCursor {
    inner: PipeCursor,
    max: usize,
    flush_ns: u64,
    ops: ElemOps,
    cyclic: bool,
    done: bool,
}

impl Cursor for TimedBatchCursor {
    fn next(&mut self) -> Pull {
        if self.done {
            return Pull::Eof;
        }
        let first = match self.inner.pipe.pop() {
            Pull::Item(x) => x,
            other => {
                self.done = true;
                return other;
            }
        };
        let deadline = scheduler_hooks().now_ns().saturating_add(self.flush_ns);
        let mut b = ArrayBuilder::new(self.ops, self.cyclic, self.max);
        // SAFETY: rt_stream_batched binds the operations to the source.
        // The producer sends each item unchanged through this pipe.
        // KANI: proof_array_builder_publication
        unsafe { b.push(first) };
        let mut n = 1usize;
        while !crate::stream::lazy::batch_full(n, self.max) {
            match self.inner.pipe.pop_until(Some(deadline)) {
                TimedPull::Ready(Pull::Item(x)) => {
                    // SAFETY: The same pipe supplies all subsequent items.
                    // KANI: proof_array_builder_publication
                    unsafe { b.push(x) };
                    n += 1;
                }
                TimedPull::Ready(Pull::Eof) => {
                    self.done = true;
                    break;
                }
                TimedPull::Ready(Pull::Cancel) => {
                    self.done = true;
                    return Pull::Cancel;
                }
                TimedPull::TimedOut => break,
            }
        }
        Pull::Item(b.finish_item())
    }

    fn close(&mut self) {
        self.inner.close();
    }
}

impl Source for TimedBatchSource {
    fn depth(&self) -> u32 {
        self.up.depth()
    }

    fn open(&self, ctx: &OpenCtx) -> Box<dyn Cursor> {
        Box::new(TimedBatchCursor {
            inner: spawn_pipe_producer(&self.up, ctx, self.max, self.depth()),
            max: self.max,
            flush_ns: self.flush_ns,
            ops: self.layout.ops(),
            cyclic: self.cyclic,
            done: false,
        })
    }
}
