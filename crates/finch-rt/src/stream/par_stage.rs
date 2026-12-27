//! Parallel stream stages: `parMap` (unordered completion order or ordered
//! resequencing) and the `parEach` / `parReduce` terminal operations.
//!
//! Buffered stages (`buffer`, `latest`, timed `batched`) live in
//! [`super::buffered`] and are re-exported here for callers and tests.
//! Workers run as children of the cursor's scope. Every value crossing a task
//! boundary is promoted to `Shared` first ([`ElemBox::promote`]). Workers
//! share the ambient [`crate::scope::pool::PoolInner`] captured at
//! construction (or at cursor open) and acquire one slot per element at the
//! stage's pipeline depth, so downstream stages win freed slots first.

use std::collections::BTreeMap;
use std::sync::Arc;

use finch_abi::{CallStatus, ObjHeader, RtBinaryThunk, RtNullaryThunk, RtUnaryThunk};

use crate::collections::array::ElemOps;
use crate::scope::pool::{PoolInner, acquire_slot, current_pool};
pub(super) use crate::stream::buffered::TimedBatchSource;
pub(crate) use crate::stream::buffered::{PumpEnd, pump};
pub use crate::stream::buffered::{rt_stream_buffer, rt_stream_latest};
use crate::stream::demand::{Jobs, Moves, worker_ceiling};
use crate::stream::elem_box::{ElemBox, UNIT_OPS, read_ops};
use crate::stream::pipe::{
    Pipe, Pull, StageCtl, WriterGuard, spawn_stage_worker, spawn_stage_worker_at,
};
use crate::stream::thunk::Closure;
use crate::stream::{
    Cursor, OpenCtx, Source, SourceRef, new_stream, source_of, with_internal_scope,
};
use crate::sync::bridge::{Seat, scheduler_hooks};
use crate::sync::monitor::Monitor;

/// Runs one element inside an optional pool slot, measures its duration against
/// `jobs`, marks completion, and returns `(result, should_yield_to_replacement)`.
fn run_pool_item<T: Send, R>(
    jobs: &Jobs<T>,
    pool: &Option<Arc<PoolInner>>,
    depth: u32,
    moves: &mut Moves,
    work: impl FnOnce() -> R,
) -> Option<(R, bool)> {
    let slot = match pool {
        Some(p) => match acquire_slot(p, depth) {
            Ok(s) => s,
            Err(_) => return None,
        },
        None => None,
    };
    let (res, long) = jobs.time(work);
    drop(slot);
    jobs.complete();
    let leave = long && moves.after_call(scheduler_hooks().is_crowded());
    Some((res, leave))
}

/// Spawns a continuation worker on `Seat::Away` when a pool worker yields to
/// avoid crowding its current OS worker.
fn spawn_away(
    scope: &Arc<crate::scope::Scope>,
    control: &Arc<StageCtl>,
    depth: u32,
    f: impl FnOnce() + Send + 'static,
) -> bool {
    spawn_stage_worker_at(Seat::Away, scope, control, depth, f)
}

/// Default worker count when neither a stage limit nor a bounded pool applies.
pub(crate) fn default_limit() -> usize {
    crate::sched::cli_flags::current_par_map_default().max(1)
}

/// Pure sizing rule for a parallel stage: `(worker_limit, max_in_flight)`.
///
/// Worker limit = stage `limit` if positive, else the bounded pool's limit, else
/// `default`. `max_in_flight` = explicit value if positive, else
/// `2 * workers`; both are at least `1`.
pub(crate) fn stage_sizing(
    limit: i64,
    max_in_flight: i64,
    pool_limit: usize,
    default: usize,
) -> (usize, usize) {
    let workers = if limit > 0 {
        usize::try_from(limit).unwrap_or(usize::MAX)
    } else if pool_limit > 0 {
        pool_limit
    } else {
        default
    }
    .max(1);
    let mif = if max_in_flight > 0 {
        usize::try_from(max_in_flight).unwrap_or(usize::MAX)
    } else {
        workers.saturating_mul(2)
    }
    .max(1);
    (workers, mif)
}

// ---------------------------------------------------------------------------
// parMap / parMapOrdered
// ---------------------------------------------------------------------------

struct ReseqState {
    map: BTreeMap<u64, ElemBox>,
    next: u64,
    finished: bool,
    cancelled: bool,
    closed: bool,
}

enum OutBuf {
    Unordered(Pipe<ElemBox>),
    Ordered(Monitor<ReseqState>),
}

impl OutBuf {
    fn push(&self, seq: u64, item: ElemBox) -> bool {
        match self {
            Self::Unordered(p) => p.push(item).is_ok(),
            Self::Ordered(m) => {
                let rejected = m.update(|st| {
                    if st.closed {
                        Some(item)
                    } else {
                        st.map.insert(seq, item);
                        None
                    }
                });
                let ok = rejected.is_none();
                drop(rejected);
                ok
            }
        }
    }

    fn cancel(&self) {
        match self {
            Self::Unordered(p) => p.cancel(),
            Self::Ordered(m) => m.update(|st| st.cancelled = true),
        }
    }

    fn writer_done(&self) {
        match self {
            Self::Unordered(p) => p.writer_done(),
            Self::Ordered(m) => m.update(|st| st.finished = true),
        }
    }

    fn pop(&self) -> Pull {
        match self {
            Self::Unordered(p) => p.pop(),
            Self::Ordered(m) => m
                .wait_until(None, true, |st| {
                    let next = st.next;
                    if let Some(v) = st.map.remove(&next) {
                        st.next += 1;
                        return Some(Pull::Item(v));
                    }
                    if st.cancelled {
                        return Some(Pull::Cancel);
                    }
                    if st.finished || st.closed {
                        return Some(Pull::Eof);
                    }
                    None
                })
                .unwrap_or(Pull::Cancel),
        }
    }

    fn close(&self) {
        match self {
            Self::Unordered(p) => p.close_reader(),
            Self::Ordered(m) => {
                let dropped = m.update(|st| {
                    st.closed = true;
                    core::mem::take(&mut st.map)
                });
                drop(dropped);
            }
        }
    }
}

struct PermitState {
    in_flight: usize,
    max: usize,
    closed: bool,
}

struct ParMapShared {
    input: Jobs<(u64, ElemBox)>,
    out: OutBuf,
    permits: Monitor<PermitState>,
}

impl ParMapShared {
    fn release_permit(&self) {
        self.permits
            .update(|st| st.in_flight = st.in_flight.saturating_sub(1));
    }
}

struct OutWriter {
    shared: Arc<ParMapShared>,
    ctx: OpenCtx,
}

impl Drop for OutWriter {
    fn drop(&mut self) {
        // Cancellation may drop the last admitted task before its first
        // instruction. No running worker can forward it in that case.
        if self.ctx.scope.is_cancelled() {
            self.shared.out.cancel();
        } else {
            self.shared.out.writer_done();
        }
    }
}

/// `parMap` / `parMapOrdered` / `parEach` stage recipe.
pub(crate) struct ParMapSource {
    pub(crate) up: SourceRef,
    pub(crate) f: Arc<Closure<RtUnaryThunk>>,
    pub(crate) limit: i64,
    pub(crate) max_in_flight: i64,
    pub(crate) ordered: bool,
    pub(crate) out_ops: ElemOps,
    pub(crate) pool: Option<Arc<PoolInner>>,
    pub(crate) depth: u32,
}

struct ParMapCursor {
    shared: Arc<ParMapShared>,
    ctl: Arc<StageCtl>,
}

impl Cursor for ParMapCursor {
    fn next(&mut self) -> Pull {
        let p = self.shared.out.pop();
        if matches!(p, Pull::Item(_)) {
            self.shared.release_permit();
        }
        p
    }

    fn close(&mut self) {
        self.ctl.stop();
        self.shared.permits.update(|st| st.closed = true);
        self.shared.input.pipe.close_reader();
        self.shared.out.close();
    }
}

impl Drop for ParMapCursor {
    fn drop(&mut self) {
        self.close();
    }
}

fn par_map_feeder(
    shared: &ParMapShared,
    up: &SourceRef,
    ctx: &OpenCtx,
    limit: usize,
    mut start: impl FnMut() -> bool,
) {
    let mut cur = up.open(ctx);
    let mut seq = 0u64;
    let mut sender = shared.input.sender(limit);
    loop {
        let permit = shared.permits.wait_until(None, true, |st| {
            if st.closed {
                Some(false)
            } else if st.in_flight < st.max {
                st.in_flight += 1;
                Some(true)
            } else {
                None
            }
        });
        match permit {
            Ok(true) => {}
            Ok(false) => break,
            Err(_) => {
                sender.cancel(|| shared.out.cancel());
                break;
            }
        }
        match cur.poll_next() {
            Pull::Item(mut x) => {
                x.promote();
                if !sender.submit((seq, x), &mut start) {
                    shared.out.cancel();
                    break;
                }
                seq += 1;
            }
            Pull::Eof => {
                shared.release_permit();
                break;
            }
            Pull::Cancel => {
                shared.release_permit();
                sender.cancel(|| shared.out.cancel());
                break;
            }
        }
    }
    cur.close();
}

/// What every worker of one `parMap` traversal needs.
#[derive(Clone)]
struct ParMapWorker {
    writer: Arc<OutWriter>,
    f: Arc<Closure<RtUnaryThunk>>,
    out_ops: ElemOps,
    pool: Option<Arc<PoolInner>>,
    control: Arc<StageCtl>,
    depth: u32,
}

impl ParMapWorker {
    fn start(self) -> bool {
        let scope = Arc::clone(&self.writer.ctx.scope);
        let control = Arc::clone(&self.control);
        let depth = self.depth;
        let seat = self.writer.shared.input.seat();
        spawn_stage_worker_at(seat, &scope, &control, depth, move || {
            self.work(Moves::default());
        })
    }

    /// `moves` includes those that brought the worker to this task.
    fn work(self, mut moves: Moves) {
        if !self.run(&mut moves) {
            return;
        }
        let writer = Arc::clone(&self.writer);
        let control = Arc::clone(&self.control);
        if !spawn_away(&writer.ctx.scope, &control, self.depth, move || {
            self.work(moves);
        }) {
            writer.shared.out.cancel();
        }
    }

    /// Returns true if a new task should go on in its place.
    fn run(&self, moves: &mut Moves) -> bool {
        let shared = &self.writer.shared;
        loop {
            match shared.input.pipe.pop() {
                Pull::Item((seq, x)) => {
                    let Some((r, leave)) =
                        run_pool_item(&shared.input, &self.pool, self.depth, moves, || {
                            self.f.call1(x, self.out_ops)
                        })
                    else {
                        shared.out.cancel();
                        return false;
                    };
                    match r {
                        Ok(mut y) => {
                            y.promote();
                            if !shared.out.push(seq, y) {
                                return false;
                            }
                        }
                        Err(_) => {
                            shared.out.cancel();
                            return false;
                        }
                    }
                    if leave {
                        return true;
                    }
                }
                Pull::Eof => return false,
                Pull::Cancel => {
                    shared.out.cancel();
                    return false;
                }
            }
        }
    }
}

impl Source for ParMapSource {
    fn depth(&self) -> u32 {
        self.depth
    }

    fn open(&self, ctx: &OpenCtx) -> Box<dyn Cursor> {
        let pool = self.pool.clone().or_else(current_pool);
        let pool_limit = pool.as_ref().map_or(0, |p| p.limit());
        let (workers, mif) =
            stage_sizing(self.limit, self.max_in_flight, pool_limit, default_limit());
        let limit = worker_ceiling(workers, mif, pool_limit);
        // One writer claim is shared by the feeder and every worker. EOF
        // arrives after the last claim drops, including on empty input.
        let out = if self.ordered {
            OutBuf::Ordered(Monitor::new(ReseqState {
                map: BTreeMap::new(),
                next: 0,
                finished: false,
                cancelled: false,
                closed: false,
            }))
        } else {
            OutBuf::Unordered(Pipe::new(0, 1))
        };
        let shared = Arc::new(ParMapShared {
            input: Jobs::new(0),
            out,
            permits: Monitor::new(PermitState {
                in_flight: 0,
                max: mif,
                closed: false,
            }),
        });
        let ctl = StageCtl::new();
        let output = Arc::new(OutWriter {
            shared: Arc::clone(&shared),
            ctx: ctx.clone(),
        });
        let up = self.up.clone();
        let worker = ParMapWorker {
            writer: output,
            f: Arc::clone(&self.f),
            out_ops: self.out_ops,
            pool,
            control: Arc::clone(&ctl),
            depth: self.depth,
        };
        if !spawn_stage_worker(&ctx.scope, &ctl, self.depth, move || {
            let output = &worker.writer;
            par_map_feeder(&output.shared, &up, &output.ctx, limit, || {
                worker.clone().start()
            });
        }) {
            shared.out.cancel();
        }
        Box::new(ParMapCursor { shared, ctl })
    }
}

/// `stream.parMap(limit:maxInFlight:)` / `stream.parMapOrdered(...)`.
///
/// Worker limit = `limit` if positive, else the ambient bounded pool's limit, else
/// the process `parMap` default. At most `max_in_flight` elements (default
/// `2 * workers`) are in flight between upstream and the consumer. Unordered
/// stages emit in completion order; ordered stages resequence through a
/// bounded sliding window. The stage records `stage_depth = upstream + 1` and
/// captures the ambient pool now (or at cursor open if none is active).
///
/// # Safety
/// `upstream` must be null or a live stream of `in_ops` values; `fn_ptr` must
/// be a valid [`finch_abi::RtUnaryThunk`] producing `out_ops` values; `env_ptr`
/// must be null or a live closure environment (borrowed `+0`).
// KANI: proof_stream_par_stage_sizing
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_stream_par_map(
    upstream: *mut ObjHeader,
    limit: i64,
    max_in_flight: i64,
    ordered: bool,
    fn_ptr: Option<RtUnaryThunk>,
    env_ptr: *mut u8,
    in_ops: *const ElemOps,
    out_ops: *const ElemOps,
) -> *mut ObjHeader {
    // SAFETY: Caller guarantees both tables are valid.
    // KANI: proof_stream_par_stage_sizing
    let (_, out_ops) = unsafe {
        (
            read_ops(in_ops, "rt_stream_par_map"),
            read_ops(out_ops, "rt_stream_par_map"),
        )
    };
    // SAFETY: The caller lends a valid closure and a live stream or null.
    // KANI: proof_stream_par_stage_sizing
    let (f, up) = unsafe {
        let Some(f) = Closure::capture(fn_ptr, env_ptr) else {
            return crate::stream::lazy::rt_stream_empty();
        };
        (f, source_of(upstream))
    };
    let depth = up.depth().saturating_add(1);
    new_stream(Arc::new(ParMapSource {
        up,
        f: Arc::new(f),
        limit,
        max_in_flight,
        ordered,
        out_ops,
        pool: current_pool(),
        depth,
    }))
}

/// Drains a recipe on the calling task, discarding values.
fn drain_source(src: &SourceRef) -> CallStatus {
    let result = with_internal_scope(|scope| {
        let mut cur = src.open(&OpenCtx {
            scope: Arc::clone(scope),
        });
        let status = loop {
            match cur.poll_next() {
                Pull::Item(x) => drop(x),
                Pull::Eof => break Ok(()),
                Pull::Cancel => break Err(()),
            }
        };
        cur.close();
        status
    });
    match result {
        Ok(()) => CallStatus::Ok,
        Err(()) => CallStatus::Cancel,
    }
}

/// `stream.parEach(limit:) { ... }`: runs the closure on every element with
/// up to `limit` concurrent workers (sharing any ambient pool) and returns
/// `CallStatus::Ok` once all elements finished, or `CallStatus::Cancel`.
///
/// # Safety
/// As for [`rt_stream_par_map`], with a thunk returning `Void`.
// KANI: proof_stream_par_stage_sizing
#[runtime(parks)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_stream_par_each(
    stream: *mut ObjHeader,
    limit: i64,
    fn_ptr: Option<RtUnaryThunk>,
    env_ptr: *mut u8,
    in_ops: *const ElemOps,
) -> u8 {
    // SAFETY: Caller guarantees `in_ops` is valid.
    // KANI: proof_stream_par_stage_sizing
    let _ = unsafe { read_ops(in_ops, "rt_stream_par_each") };
    // SAFETY: The caller lends a valid closure and a live stream or null.
    // KANI: proof_stream_par_stage_sizing
    let (f, up) = unsafe {
        let Some(f) = Closure::capture(fn_ptr, env_ptr) else {
            return CallStatus::Ok.as_u8();
        };
        (f, source_of(stream))
    };
    let depth = up.depth().saturating_add(1);
    let src = SourceRef::new(Arc::new(ParMapSource {
        up,
        f: Arc::new(f),
        limit,
        max_in_flight: 0,
        ordered: false,
        out_ops: UNIT_OPS,
        pool: current_pool(),
        depth,
    }));
    drain_source(&src).as_u8()
}

// ---------------------------------------------------------------------------
// parReduce
// ---------------------------------------------------------------------------

/// Captured `identity` / `fold` / `merge` closures of a parallel reduction.
pub(crate) struct Reducer {
    pub(crate) id: Closure<RtNullaryThunk>,
    pub(crate) fold: Closure<RtBinaryThunk>,
    pub(crate) merge: Closure<RtBinaryThunk>,
    pub(crate) acc_ops: ElemOps,
}

impl Reducer {
    /// Captures three borrowed closures; `None` if any thunk is null.
    ///
    /// # Safety
    /// Each `(fn, env)` pair must satisfy [`Closure::capture`].
    // KANI: proof_stream_par_stage_sizing
    pub(crate) unsafe fn capture(
        id: (Option<RtNullaryThunk>, *mut u8),
        fold: (Option<RtBinaryThunk>, *mut u8),
        merge: (Option<RtBinaryThunk>, *mut u8),
        acc_ops: ElemOps,
    ) -> Option<Self> {
        // SAFETY: Forwarded caller contract.
        // KANI: proof_stream_par_stage_sizing
        unsafe {
            Some(Self {
                id: Closure::capture(id.0, id.1)?,
                fold: Closure::capture(fold.0, fold.1)?,
                merge: Closure::capture(merge.0, merge.1)?,
                acc_ops,
            })
        }
    }

    /// Folds one element into a worker-local accumulator (created lazily).
    pub(crate) fn fold_into(&self, acc: &mut Option<ElemBox>, x: ElemBox) -> Result<(), ()> {
        let cur = match acc.take() {
            Some(a) => a,
            None => self.id.call0(self.acc_ops).map_err(|_| ())?,
        };
        let next = self.fold.call2(cur, x, self.acc_ops).map_err(|_| ())?;
        *acc = Some(next);
        Ok(())
    }

    /// Merges partial accumulators pairwise (tree order) on the calling task;
    /// returns `identity()` when there are none.
    pub(crate) fn merge_all(&self, mut parts: Vec<ElemBox>) -> Result<ElemBox, ()> {
        if parts.is_empty() {
            return self.id.call0(self.acc_ops).map_err(|_| ());
        }
        while parts.len() > 1 {
            let mut next = Vec::with_capacity(parts.len().div_ceil(2));
            let mut it = parts.into_iter();
            while let Some(a) = it.next() {
                if crate::sched::worker::interrupted_at_poll() {
                    return Err(());
                }
                match it.next() {
                    Some(b) => next.push(self.merge.call2(a, b, self.acc_ops).map_err(|_| ())?),
                    None => next.push(a),
                }
            }
            parts = next;
        }
        parts.pop().ok_or(())
    }
}

/// What every worker of one `parReduce` needs.
#[derive(Clone)]
struct ReduceWorker {
    input: Arc<Jobs<ElemBox>>,
    writer: Arc<WriterGuard<ElemBox>>,
    red: Arc<Reducer>,
    pool: Option<Arc<PoolInner>>,
    scope: Arc<crate::scope::Scope>,
    control: Arc<StageCtl>,
    depth: u32,
}

impl ReduceWorker {
    fn start(self) -> bool {
        let scope = Arc::clone(&self.scope);
        let control = Arc::clone(&self.control);
        let depth = self.depth;
        let seat = self.input.seat();
        spawn_stage_worker_at(seat, &scope, &control, depth, move || {
            self.work(Moves::default(), None);
        })
    }

    /// `moves` and `acc` come from the task that this one replaces.
    fn work(self, mut moves: Moves, mut acc: Option<ElemBox>) {
        let leaves = self.run(&mut moves, &mut acc);
        if let Some(a) = &mut acc {
            // The next task or the merge can run on another thread.
            a.promote();
        }
        let writer = Arc::clone(&self.writer);
        if !leaves {
            if let Some(a) = acc {
                let _ = writer.pipe().push(a);
            }
            return;
        }
        let scope = Arc::clone(&self.scope);
        let control = Arc::clone(&self.control);
        if !spawn_away(&scope, &control, self.depth, move || {
            self.work(moves, acc);
        }) {
            writer.pipe().cancel();
        }
    }

    /// Returns true if a new task should go on in its place.
    fn run(&self, moves: &mut Moves, acc: &mut Option<ElemBox>) -> bool {
        let results = self.writer.pipe();
        loop {
            match self.input.pipe.pop() {
                Pull::Item(x) => {
                    let Some((r, leave)) =
                        run_pool_item(&self.input, &self.pool, self.depth, moves, || {
                            self.red.fold_into(acc, x)
                        })
                    else {
                        *acc = None;
                        results.cancel();
                        return false;
                    };
                    if r.is_err() {
                        *acc = None;
                        results.cancel();
                        return false;
                    }
                    if leave {
                        return true;
                    }
                }
                Pull::Eof => return false,
                Pull::Cancel => {
                    *acc = None;
                    results.cancel();
                    return false;
                }
            }
        }
    }
}

/// Runs a stream parallel reduction on the calling task.
fn stream_reduce(up: SourceRef, limit: i64, red: Arc<Reducer>) -> Result<ElemBox, ()> {
    let pool = current_pool();
    let pool_limit = pool.as_ref().map_or(0, |p| p.limit());
    let (workers, mif) = stage_sizing(limit, 0, pool_limit, default_limit());
    let limit = worker_ceiling(workers, mif, pool_limit);
    let depth = up.depth().saturating_add(1);
    with_internal_scope(|scope| {
        let ctx = OpenCtx {
            scope: Arc::clone(scope),
        };
        let input = Arc::new(Jobs::new(mif));
        let results = Arc::new(Pipe::new(0, 1));
        let ctl = StageCtl::new();
        let jobs = Arc::clone(&input);
        let worker = ReduceWorker {
            input: Arc::clone(&input),
            writer: Arc::new(WriterGuard::new(Arc::clone(&results))),
            red: Arc::clone(&red),
            pool,
            scope: Arc::clone(scope),
            control: Arc::clone(&ctl),
            depth,
        };
        let ok = spawn_stage_worker(scope, &ctl, depth, move || {
            let output = &worker.writer;
            let mut sender = jobs.sender(limit);
            let end = pump(&up, &ctx, |x| sender.submit(x, || worker.clone().start()));
            match end {
                PumpEnd::Eof => {}
                PumpEnd::Cancel => sender.cancel(|| output.pipe().cancel()),
                PumpEnd::Rejected => output.pipe().cancel(),
            }
        });
        let mut parts = Vec::new();
        let status = if ok {
            loop {
                match results.pop() {
                    Pull::Item(a) => parts.push(a),
                    Pull::Eof => break Ok(()),
                    Pull::Cancel => break Err(()),
                }
            }
        } else {
            Err(())
        };
        if status.is_err() {
            ctl.stop();
            input.pipe.close_reader();
            results.close_reader();
            drop(parts);
            return Err(());
        }
        red.merge_all(parts)
    })
}

/// Writes a reduction result to `out_acc` (or releases it) and maps status.
///
/// # Safety
/// `out_acc` must be null or writable for one accumulator value.
// KANI: proof_stream_par_stage_sizing
pub(crate) unsafe fn finish_reduce(r: Result<ElemBox, ()>, out_acc: *mut u8) -> u8 {
    match r {
        Ok(v) => {
            if out_acc.is_null() {
                drop(v);
            } else {
                // SAFETY: Caller guarantees `out_acc` fits one accumulator.
                // KANI: proof_stream_par_stage_sizing
                unsafe { v.move_into(out_acc) };
            }
            CallStatus::Ok.as_u8()
        }
        Err(()) => CallStatus::Cancel.as_u8(),
    }
}

/// `stream.parReduce(limit:identity:fold:merge:)`: each worker folds elements
/// into one lazily created local accumulator; partial accumulators are merged
/// pairwise on the calling task (`identity()` for an empty stream). Writes the
/// `+1` result to `out_acc` and returns `CallStatus::Ok`, or `Cancel`.
///
/// # Safety
/// `stream` must be null or a live stream of `in_ops` values; the three thunks
/// must be valid `RtNullaryThunk` / `RtBinaryThunk` / `RtBinaryThunk` over
/// `acc_ops`; envs must be null or live (borrowed `+0`); `out_acc` must be
/// writable for one accumulator.
// KANI: proof_stream_par_stage_sizing
#[runtime(parks)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_stream_par_reduce(
    stream: *mut ObjHeader,
    limit: i64,
    id_fn: Option<RtNullaryThunk>,
    id_env: *mut u8,
    fold_fn: Option<RtBinaryThunk>,
    fold_env: *mut u8,
    merge_fn: Option<RtBinaryThunk>,
    merge_env: *mut u8,
    in_ops: *const ElemOps,
    acc_ops: *const ElemOps,
    out_acc: *mut u8,
) -> u8 {
    // SAFETY: Caller guarantees both tables are valid.
    // KANI: proof_stream_par_stage_sizing
    let (_, acc_ops) = unsafe {
        (
            read_ops(in_ops, "rt_stream_par_reduce"),
            read_ops(acc_ops, "rt_stream_par_reduce"),
        )
    };
    // SAFETY: The caller lends valid closures and a live stream or null.
    // KANI: proof_stream_par_stage_sizing
    let (red, up) = unsafe {
        let Some(red) = Reducer::capture(
            (id_fn, id_env),
            (fold_fn, fold_env),
            (merge_fn, merge_env),
            acc_ops,
        ) else {
            return CallStatus::Cancel.as_u8();
        };
        (red, source_of(stream))
    };
    let r = stream_reduce(up, limit, Arc::new(red));
    // SAFETY: Caller guarantees `out_acc` validity.
    // KANI: proof_stream_par_stage_sizing
    unsafe { finish_reduce(r, out_acc) }
}

#[cfg(all(test, not(any(miri, kani))))]
mod promotion_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage_sizing_rules() {
        assert_eq!(stage_sizing(4, 0, 0, 8), (4, 8));
        assert_eq!(stage_sizing(0, 0, 3, 8), (3, 6));
        assert_eq!(stage_sizing(0, 0, 0, 8), (8, 16));
        assert_eq!(stage_sizing(2, 5, 9, 8), (2, 5));
        assert_eq!(stage_sizing(-1, -1, 0, 0), (1, 2));
    }
}
