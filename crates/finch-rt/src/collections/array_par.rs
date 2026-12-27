//! Adaptive parallel `Array` kernels: `parMap` / `parMapOrdered`, `parEach`,
//! and `parReduce` with a TBB `auto_partitioner`-style shared chunk cursor.
//!
//! The calling task always participates; up to `workers - 1` helper tasks
//! steal chunks from one atomic index cursor. Grain size is `1` for small
//! arrays (`len <= 4 * workers`) and `(len / (8 * workers)).max(1)` otherwise.
//! When no chunk is left, an idle worker takes half of the items that another
//! one has not begun ([`shares`]).
//! Helpers share any ambient [`crate::scope::pool::PoolInner`]: a caller that
//! already owns a slot never waits for another (it keeps working inline), and
//! helpers still waiting for a slot when the cursor is exhausted are
//! interrupted so the call returns promptly.

use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use finch_abi::{BufferHeader, CallStatus, RtBinaryThunk, RtNullaryThunk, RtUnaryThunk};

use shares::Shares;

use crate::collections::array::ElemOps;
use crate::scope::Scope;
use crate::scope::pool::{
    PoolInner, PoolSlot, acquire_slot, current_depth, current_pool, task_owns_slot,
};
use crate::stream::elem_box::{ElemBox, read_ops};
use crate::stream::lazy::ArraySource;
use crate::stream::par_stage::{Reducer, default_limit, finish_reduce, stage_sizing};
use crate::stream::pipe::{ArrayBuilder, finish_array};
use crate::stream::thunk::Closure;
use crate::sync::bridge::{Interruption, TaskId, scheduler_hooks};

/// Pure `auto_partitioner` grain rule.
pub(crate) const fn auto_grain(len: usize, workers: usize) -> usize {
    let w = if workers == 0 { 1 } else { workers };
    if len <= w.saturating_mul(4) {
        1
    } else {
        let g = len / w.saturating_mul(8);
        if g == 0 { 1 } else { g }
    }
}

/// The claim has exactly one grain or all remaining elements, whichever
/// is smaller. A caller with work remaining must use a nonzero grain.
#[cfg_attr(kani, kani::ensures(|range| crate::kani_proofs::array_claims::exact_chunk(start, grain, len, *range)))]
pub(crate) const fn chunk_range(start: usize, grain: usize, len: usize) -> Option<(usize, usize)> {
    if start >= len {
        return None;
    }
    let end = start.saturating_add(grain);
    Some((start, if end < len { end } else { len }))
}

/// Number of helper tasks for `chunks` chunks and `workers` workers.
pub(crate) const fn helper_count(len: usize, grain: usize, workers: usize) -> usize {
    let g = if grain == 0 { 1 } else { grain };
    let chunks = len.div_ceil(g);
    let w = if workers == 0 { 1 } else { workers };
    let cap = if chunks < w { chunks } else { w };
    cap.saturating_sub(1)
}

/// Claim one chunk for an active worker. A failed operation stops new
/// claims, but already-running helpers may still finish their ranges.
#[inline]
pub(crate) fn claim_chunk(
    cursor: &AtomicUsize,
    failed: &AtomicBool,
    grain: usize,
    len: usize,
) -> Option<(usize, usize)> {
    if failed.load(Ordering::Acquire) {
        return None;
    }
    // Every worker stops at its first miss. For unit grain there are at
    // most len workers and len hits, hence at most 2 * len increments.
    // Otherwise auto_grain gives workers * grain <= len / 8. The last
    // hit can overshoot by less than one grain, then each worker can
    // miss once. Neither case wraps for lengths through isize::MAX.
    if len > isize::MAX as usize {
        return claim_wide(cursor, grain, len);
    }
    let start = cursor.fetch_add(grain, Ordering::AcqRel);
    chunk_range(start, grain, len)
}

/// Only zero-sized elements can fit more than isize::MAX slots. Stop
/// their cursor at len so an exhausted job never revisits earlier work.
#[cold]
fn claim_wide(cursor: &AtomicUsize, grain: usize, len: usize) -> Option<(usize, usize)> {
    let mut start = cursor.load(Ordering::Relaxed);
    loop {
        let range = chunk_range(start, grain, len)?;
        match cursor.compare_exchange(start, range.1, Ordering::AcqRel, Ordering::Relaxed) {
            Ok(_) => return Some(range),
            Err(next) => start = next,
        }
    }
}

#[cfg(test)]
mod claim_tests;
pub(crate) mod shares;

enum JobKind {
    Map {
        f: Closure<RtUnaryThunk>,
        out_ops: ElemOps,
    },
    Each {
        f: Closure<RtUnaryThunk>,
    },
    Reduce {
        red: Reducer,
    },
}

/// Items that one worker processes in order.
enum Run<'a> {
    Whole(Range<usize>),
    /// Other workers can take the last ones away.
    Shared(&'a Shares, usize),
}

impl Run<'_> {
    fn remaining(&self) -> usize {
        match self {
            Run::Whole(items) => items.len(),
            Run::Shared(shares, worker) => shares.remaining(*worker),
        }
    }
}

impl Iterator for Run<'_> {
    type Item = usize;

    fn next(&mut self) -> Option<usize> {
        match self {
            Run::Whole(items) => items.next(),
            Run::Shared(shares, worker) => shares.next(*worker),
        }
    }
}

struct HelperReg {
    done: bool,
    waiting: Vec<TaskId>,
}

struct Job {
    src: ArraySource,
    len: usize,
    grain: usize,
    cursor: AtomicUsize,
    /// `None` if chunks stay whole.
    shares: Option<Shares>,
    failed: AtomicBool,
    kind: JobKind,
    pool: Option<Arc<PoolInner>>,
    depth: u32,
    chunks: Mutex<Vec<(usize, Vec<ElemBox>)>>,
    accs: Mutex<Vec<ElemBox>>,
    reg: Mutex<HelperReg>,
}

impl Job {
    fn fail(&self) {
        self.failed.store(true, Ordering::Release);
    }

    /// Items for `worker`: a new chunk, or half of what another one has left.
    fn claim(&self, worker: usize) -> Option<Run<'_>> {
        let chunk = claim_chunk(&self.cursor, &self.failed, self.grain, self.len);
        match (&self.shares, chunk) {
            (None, chunk) => chunk.map(|(lo, hi)| Run::Whole(lo..hi)),
            (Some(shares), Some((lo, hi))) => {
                shares.put(worker, lo, hi);
                Some(Run::Shared(shares, worker))
            }
            (Some(shares), None) => shares
                .refill(worker, &self.failed)
                .then_some(Run::Shared(shares, worker)),
        }
    }

    /// Processes items until none is left to claim or the job failed. Whoever
    /// takes items from a run takes its last ones, so a run has no gaps.
    fn work(&self, worker: usize) {
        let mut acc: Option<ElemBox> = None;
        let is_map = matches!(self.kind, JobKind::Map { .. });
        let mut local_chunks: Vec<(usize, Vec<ElemBox>)> = Vec::new();
        while let Some(run) = self.claim(worker) {
            let mut lo = None;
            let mut out = if is_map {
                Vec::with_capacity(run.remaining())
            } else {
                Vec::new()
            };
            for i in run {
                lo.get_or_insert(i);
                let x = self.src.get(i);
                let ok = match &self.kind {
                    JobKind::Map { f, out_ops } => match f.call1(x, *out_ops) {
                        Ok(mut y) => {
                            y.promote();
                            out.push(y);
                            true
                        }
                        Err(_) => false,
                    },
                    JobKind::Each { f } => f.call1(x, crate::stream::elem_box::UNIT_OPS).is_ok(),
                    JobKind::Reduce { red } => red.fold_into(&mut acc, x).is_ok(),
                };
                if !ok {
                    self.fail();
                    return;
                }
            }
            if is_map && let Some(lo) = lo {
                local_chunks.push((lo, out));
            }
        }
        if !local_chunks.is_empty() {
            self.chunks
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .append(&mut local_chunks);
        }
        if let Some(mut a) = acc {
            a.promote();
            self.accs.lock().unwrap_or_else(|e| e.into_inner()).push(a);
        }
    }

    /// Helper entry: optionally waits for a pool slot, then works.
    fn help(&self, worker: usize, me: TaskId) {
        let slot: Option<PoolSlot> = match &self.pool {
            Some(p) if p.is_bounded() => {
                {
                    let mut reg = self.reg.lock().unwrap_or_else(|e| e.into_inner());
                    if reg.done {
                        return;
                    }
                    reg.waiting.push(me);
                }
                let s = acquire_slot(p, self.depth);
                {
                    let mut reg = self.reg.lock().unwrap_or_else(|e| e.into_inner());
                    reg.waiting.retain(|t| *t != me);
                    if reg.done {
                        return;
                    }
                }
                match s {
                    Ok(s) => s,
                    Err(_) => return,
                }
            }
            _ => None,
        };
        self.work(worker);
        drop(slot);
    }

    /// Marks the cursor exhausted for helpers and interrupts those still
    /// parked waiting for a pool slot.
    fn finish_helpers(&self) {
        let waiting = {
            let mut reg = self.reg.lock().unwrap_or_else(|e| e.into_inner());
            reg.done = true;
            core::mem::take(&mut reg.waiting)
        };
        let hooks = scheduler_hooks();
        for t in waiting {
            hooks.notify_task_interrupted(t, Interruption::Cancelled);
        }
    }
}

/// Runs `kind` over the borrowed array on the calling task plus helpers.
/// Returns the finished job (results inside) or `Err` on cancellation.
fn run_job(
    arr: *const BufferHeader,
    in_ops: ElemOps,
    limit: i64,
    kind: JobKind,
) -> Result<Arc<Job>, ()> {
    // SAFETY: Callers pass null or a live array of `in_ops` elements.
    // KANI: proof_array_par_grain_and_cursor
    let src = unsafe { ArraySource::retain(arr, in_ops) };
    let len = src.len();
    let pool = current_pool();
    let pool_limit = pool.as_ref().map_or(0, |p| p.limit());
    let (workers, _) = stage_sizing(limit, 0, pool_limit, default_limit());
    let grain = auto_grain(len, workers);
    let depth = current_depth();
    let helpers = helper_count(len, grain, workers);
    let job = Arc::new(Job {
        src,
        len,
        grain,
        cursor: AtomicUsize::new(0),
        shares: Shares::new(len, grain, helpers + 1),
        failed: AtomicBool::new(false),
        kind,
        pool: pool.clone(),
        depth,
        chunks: Mutex::new(Vec::new()),
        accs: Mutex::new(Vec::new()),
        reg: Mutex::new(HelperReg {
            done: false,
            waiting: Vec::new(),
        }),
    });
    if len == 0 {
        return Ok(job);
    }

    // The caller works under its existing slot, or acquires one first.
    let caller_slot = match &pool {
        Some(p) if p.is_bounded() && !task_owns_slot(p.id()) => match acquire_slot(p, depth) {
            Ok(s) => s,
            Err(_) => return Err(()),
        },
        _ => None,
    };

    let scope = Scope::begin(None);
    for worker in 1..=helpers {
        let j = Arc::clone(&job);
        let _ = scope.spawn(move |cx| j.help(worker, cx.task_id()));
    }
    job.work(0);
    job.finish_helpers();
    if scheduler_hooks().check_interruption().is_some() {
        job.fail();
    }
    if job.failed.load(Ordering::Acquire) {
        scope.cancel();
    }
    let _ = scope.drain();
    scope.end();
    drop(caller_slot);
    if job.failed.load(Ordering::Acquire) {
        Err(())
    } else {
        Ok(job)
    }
}

fn take_job(job: Arc<Job>) -> Option<Job> {
    Arc::try_unwrap(job).ok()
}

/// `array.parMap(limit:)` / `array.parMapOrdered(limit:)`.
///
/// Writes a `+1` owned result array to `*out_arr`: input order when
/// `ordered`, chunk completion order otherwise. `limit <= 0` uses the
/// ambient bounded pool's limit or the process default. Returns
/// `CallStatus::Ok` or `CallStatus::Cancel` (writing null).
///
/// # Safety
/// `arr` is null or a live `Array<T>` of `in_ops`. A non-null `fn_ptr` is a
/// valid [`finch_abi::RtUnaryThunk`] `T -> U` with `out_ops` and a null or
/// borrowed live environment. A non-null `out_arr` must accept one pointer.
// KANI: proof_array_par_grain_and_cursor
#[runtime(parks)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_array_par_map(
    arr: *const BufferHeader,
    limit: i64,
    ordered: bool,
    fn_ptr: Option<RtUnaryThunk>,
    env_ptr: *mut u8,
    in_ops: *const ElemOps,
    out_ops: *const ElemOps,
    is_cyclic: bool,
    out_arr: *mut *mut BufferHeader,
) -> u8 {
    // SAFETY: Caller guarantees both tables are valid.
    // KANI: proof_array_par_grain_and_cursor
    let (in_ops, out_ops) = unsafe {
        (
            read_ops(in_ops, "rt_array_par_map"),
            read_ops(out_ops, "rt_array_par_map"),
        )
    };
    // SAFETY: Caller guarantees closure validity.
    // KANI: proof_array_par_grain_and_cursor
    let job = unsafe { Closure::capture(fn_ptr, env_ptr) }
        .and_then(|f| run_job(arr, in_ops, limit, JobKind::Map { f, out_ops }).ok())
        .and_then(take_job);
    let result = job.ok_or(()).map(|job| {
        let mut chunks = job.chunks.into_inner().unwrap_or_else(|e| e.into_inner());
        if ordered {
            chunks.sort_by_key(|(lo, _)| *lo);
        }
        let mut batch = ArrayBuilder::new(out_ops, is_cyclic, job.len);
        for (_, items) in chunks {
            for item in items {
                // SAFETY: Each completed map thunk wrote a U using this
                // job's out_ops. Sorting chunks does not change the type.
                // KANI: proof_array_builder_publication
                unsafe { batch.push(item) };
            }
        }
        batch
    });
    // SAFETY: The caller supplies a writable output slot or declines it.
    // KANI: proof_array_par_grain_and_cursor
    unsafe { finish_array(result, out_arr) }
}

/// `array.parEach(limit:) { ... }`.
///
/// # Safety
/// As for [`rt_array_par_map`] with a thunk returning `Void`.
// KANI: proof_array_par_grain_and_cursor
#[runtime(parks)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_array_par_each(
    arr: *const BufferHeader,
    limit: i64,
    fn_ptr: Option<RtUnaryThunk>,
    env_ptr: *mut u8,
    in_ops: *const ElemOps,
) -> u8 {
    // SAFETY: Caller guarantees `in_ops` is valid.
    // KANI: proof_array_par_grain_and_cursor
    let in_ops = unsafe { read_ops(in_ops, "rt_array_par_each") };
    // SAFETY: Caller guarantees closure validity.
    // KANI: proof_array_par_grain_and_cursor
    let Some(f) = (unsafe { Closure::capture(fn_ptr, env_ptr) }) else {
        return CallStatus::Ok.as_u8();
    };
    match run_job(arr, in_ops, limit, JobKind::Each { f }) {
        Ok(_) => CallStatus::Ok.as_u8(),
        Err(()) => CallStatus::Cancel.as_u8(),
    }
}

/// `array.parReduce(limit:identity:fold:merge:)`: each worker initializes one
/// local accumulator via `identity`, folds the chunks it steals, and partial
/// accumulators are merged pairwise at the end on the calling task.
///
/// # Safety
/// As for [`crate::stream::par_stage::rt_stream_par_reduce`] with `arr` null
/// or a live `Array<T>` of `in_ops`.
// KANI: proof_array_par_grain_and_cursor
#[runtime(parks)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_array_par_reduce(
    arr: *const BufferHeader,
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
    // KANI: proof_array_par_grain_and_cursor
    let (in_ops, acc_ops) = unsafe {
        (
            read_ops(in_ops, "rt_array_par_reduce"),
            read_ops(acc_ops, "rt_array_par_reduce"),
        )
    };
    // SAFETY: Caller guarantees closure validity.
    // KANI: proof_array_par_grain_and_cursor
    let Some(red) = (unsafe {
        Reducer::capture(
            (id_fn, id_env),
            (fold_fn, fold_env),
            (merge_fn, merge_env),
            acc_ops,
        )
    }) else {
        return CallStatus::Cancel.as_u8();
    };
    let r = run_job(arr, in_ops, limit, JobKind::Reduce { red })
        .ok()
        .and_then(take_job)
        .ok_or(())
        .and_then(|job| {
            let accs = job.accs.into_inner().unwrap_or_else(|e| e.into_inner());
            match job.kind {
                JobKind::Reduce { red } => red.merge_all(accs),
                _ => Err(()),
            }
        });
    // SAFETY: Caller guarantees `out_acc` validity.
    // KANI: proof_array_par_grain_and_cursor
    unsafe { finish_reduce(r, out_acc) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grain_and_chunk_kernels() {
        assert_eq!(auto_grain(10, 4), 1);
        assert_eq!(auto_grain(16, 4), 1);
        assert_eq!(auto_grain(17, 4), 1);
        assert_eq!(auto_grain(100_000, 8), 1562);
        assert_eq!(auto_grain(5, 0), 1);
        assert_eq!(chunk_range(0, 4, 10), Some((0, 4)));
        assert_eq!(chunk_range(8, 4, 10), Some((8, 10)));
        assert_eq!(chunk_range(12, 4, 10), None);
        assert_eq!(
            chunk_range(usize::MAX - 1, 4, usize::MAX),
            Some((usize::MAX - 1, usize::MAX))
        );
        assert_eq!(helper_count(10, 1, 4), 3);
        assert_eq!(helper_count(2, 1, 8), 1);
        assert_eq!(helper_count(0, 1, 8), 0);
    }
}
