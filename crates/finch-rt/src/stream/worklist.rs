//! Self-feeding TBB `parallel_do`-style worklist (`streams.worklist` +
//! `Feeder<T>`).
//!
//! Seeds (optionally de-duplicated by key) fill a shared queue. Up to `limit`
//! workers pop items, run `worker(item, feeder)` — which may push new items
//! through the [`Feeder`](rt_feeder_push) — and emit each result downstream in
//! completion order. At most `max_in_flight` items are taken but not yet
//! consumed. The traversal terminates race-free the instant
//! `queued_items == 0 && active_workers == 0`: both counters change under one
//! monitor lock, and a worker decrements `active` only after its own feeder
//! pushes and its result were published.
//!
//! With `dedupBy:` every seed and every pushed item is keyed by `key_fn` and
//! admitted only if its key was never seen, using a 32-shard hash-striped set
//! (`SetOps` hashing/equality on the key type).

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use finch_abi::{BufferHeader, FEEDER_TYPE_ID, ObjHeader, TypeDesc};

use crate::arc::rt_handle::{
    OwnedHandle, destroy_boxed, handle_desc, handle_ref, new_owned_handle,
};
use crate::collections::array::{ElemOps, array_elem_ops_rc, rt_array_get, rt_array_len};
use crate::collections::dict::{DEFAULT_HASH_SEED0, DEFAULT_HASH_SEED1};
use crate::collections::set::SetOps;
use crate::scope::pool::{PoolInner, acquire_slot, current_pool};
use crate::stream::demand::{TURN_INTERVAL, worker_ceiling, worklist_demand};
use crate::stream::elem_box::{ElemBox, read_ops};
use crate::stream::lazy::ArraySource;
use crate::stream::par_stage::{default_limit, stage_sizing};
use crate::stream::pipe::{Pipe, Pull, StageCtl, spawn_stage_worker};
use crate::stream::thunk::Closure;
use crate::stream::{Cursor, OpenCtx, Source, new_stream};
use crate::sync::monitor::Monitor;

/// Number of hash stripes in the de-duplication set.
pub(crate) const DEDUP_SHARDS: usize = 32;

/// Pure shard selection (`hash & 31`): total for every `u64`.
pub(crate) const fn shard_of(hash: u64) -> usize {
    (hash as usize) & (DEDUP_SHARDS - 1)
}

/// Pure termination predicate of the worklist.
pub(crate) const fn worklist_finished(queued: usize, active: usize) -> bool {
    queued == 0 && active == 0
}

/// 32-shard hash-striped set of owned keys.
struct DedupSet {
    key_fn: Arc<Closure>,
    set_ops: SetOps,
    shards: Vec<Mutex<HashMap<u64, Vec<ElemBox>>>>,
}

impl DedupSet {
    /// Computes `item`'s key and inserts it; `Ok(true)` if newly seen.
    fn admit(&self, item: &ElemBox) -> Result<bool, ()> {
        let mut key = self
            .key_fn
            .call1(item.clone_value(), self.set_ops.key)
            .map_err(|_| ())?;
        // SAFETY: `key` holds a live key value described by `set_ops.key`.
        // KANI: proof_worklist_dedup_and_termination
        let h =
            unsafe { (self.set_ops.hash)(key.as_ptr(), DEFAULT_HASH_SEED0, DEFAULT_HASH_SEED1) };
        let mut shard = self.shards[shard_of(h)]
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let bucket = shard.entry(h).or_default();
        for existing in bucket.iter() {
            // SAFETY: Both keys are live values of the same key type.
            // KANI: proof_worklist_dedup_and_termination
            if unsafe { (self.set_ops.eq)(existing.as_ptr(), key.as_ptr()) } {
                return Ok(false);
            }
        }
        key.promote();
        bucket.push(key);
        Ok(true)
    }
}

struct WlState {
    queue: VecDeque<ElemBox>,
    active: usize,
    in_flight: usize,
    max_in_flight: usize,
    push_closed: bool,
    finished: bool,
    stopped: bool,
}

/// Shared state of one worklist traversal.
pub(crate) struct WorklistShared {
    st: Monitor<WlState>,
    out: Pipe<ElemBox>,
    dedup: Option<DedupSet>,
    item_ops: ElemOps,
}

impl WorklistShared {
    /// Admits one borrowed item (dedup + enqueue). `true` if accepted.
    fn push_item(&self, mut item: ElemBox) -> bool {
        if self.st.with(|s| s.push_closed || s.finished || s.stopped) {
            return false;
        }
        if let Some(d) = &self.dedup {
            match d.admit(&item) {
                Ok(true) => {}
                Ok(false) | Err(()) => return false,
            }
        }
        item.promote();
        let rejected = self.st.update(|s| {
            if s.push_closed || s.finished || s.stopped {
                Some(item)
            } else {
                s.queue.push_back(item);
                None
            }
        });
        let ok = rejected.is_none();
        drop(rejected);
        ok
    }

    fn stop(&self) {
        let dropped = self.st.update(|s| {
            s.stopped = true;
            core::mem::take(&mut s.queue)
        });
        drop(dropped);
    }
}

/// Boxed payload of a `streams.Feeder<T>` handle.
pub(crate) struct FeederData {
    shared: Arc<WorklistShared>,
}

/// Static descriptor of `streams.Feeder<T>` handles.
pub(crate) static FEEDER_DESC: TypeDesc = handle_desc(FEEDER_TYPE_ID, destroy_boxed::<FeederData>);

fn feeder_shared(feeder: *const ObjHeader) -> Option<Arc<WorklistShared>> {
    // SAFETY: Callers pass null or a live feeder handle they hold a claim on.
    // KANI: proof_worklist_dedup_and_termination
    unsafe { handle_ref::<FeederData>(feeder, &FEEDER_DESC) }.map(|d| Arc::clone(&d.shared))
}

struct WorklistSource {
    seeds: Arc<ArraySource>,
    limit: i64,
    max_in_flight: i64,
    key: Option<(Arc<Closure>, SetOps)>,
    worker: Arc<Closure>,
    item_ops: ElemOps,
    out_ops: ElemOps,
    pool: Option<Arc<PoolInner>>,
}

struct WorklistCursor {
    shared: Arc<WorklistShared>,
    ctl: Arc<StageCtl>,
}

impl Cursor for WorklistCursor {
    fn next(&mut self) -> Pull {
        let p = self.shared.out.pop();
        if matches!(p, Pull::Item(_)) {
            self.shared
                .st
                .update(|s| s.in_flight = s.in_flight.saturating_sub(1));
        }
        p
    }

    fn close(&mut self) {
        self.ctl.stop();
        self.shared.stop();
        self.shared.out.close_reader();
    }
}

impl Drop for WorklistCursor {
    fn drop(&mut self) {
        self.close();
    }
}

/// Only the coordinator and workers retain this group. An escaped feeder
/// holds the queue, never the traversal scope or its output writer claim.
struct WorklistWorkers {
    shared: Arc<WorklistShared>,
    ctx: OpenCtx,
    feeder: OwnedHandle,
    worker: Arc<Closure>,
    out_ops: ElemOps,
    pool: Option<Arc<PoolInner>>,
}

impl Drop for WorklistWorkers {
    fn drop(&mut self) {
        if self.ctx.scope.is_cancelled() {
            self.shared.out.cancel();
        } else {
            self.shared.out.writer_done();
        }
    }
}

impl WorklistWorkers {
    /// Start from the traversal's own task context, even for work pushed
    /// from another task. At the ceiling the coordinator becomes a worker.
    fn coordinate(self: &Arc<Self>, ctl: &Arc<StageCtl>, limit: usize) {
        let mut started = 0;
        loop {
            let more = self.shared.st.wait_until(None, true, |s| {
                if s.finished || s.stopped {
                    return Some(false);
                }
                let slots = s.max_in_flight.saturating_sub(s.in_flight);
                (worklist_demand(s.queue.len(), s.active, slots) > started).then_some(true)
            });
            match more {
                Ok(false) => return,
                Err(_) => break,
                Ok(true) => {}
            }
            started += 1;
            if started == limit {
                self.run();
                return;
            }
            let team = Arc::clone(self);
            if !spawn_stage_worker(&self.ctx.scope, ctl, 1, move || team.run()) {
                break;
            }
            crate::sched::yield_current_task();
        }
        self.shared.out.cancel();
        self.shared.stop();
    }

    fn run(&self) {
        worklist_worker(
            &self.shared,
            &self.feeder,
            &self.worker,
            self.out_ops,
            self.pool.as_ref(),
        );
    }
}

fn worklist_worker(
    shared: &Arc<WorklistShared>,
    feeder: &OwnedHandle,
    worker: &Closure,
    out_ops: ElemOps,
    pool: Option<&Arc<PoolInner>>,
) {
    let rc_ops = array_elem_ops_rc();
    let mut completed = 0;
    loop {
        if crate::sched::worker::interrupted_at_poll() {
            shared.out.cancel();
            shared.stop();
            break;
        }
        let taken = shared.st.wait_until(None, true, |s| {
            if s.stopped || s.finished {
                return Some(None);
            }
            if s.in_flight < s.max_in_flight
                && let Some(x) = s.queue.pop_front()
            {
                s.active += 1;
                s.in_flight += 1;
                return Some(Some(x));
            }
            None
        });
        let item = match taken {
            Ok(Some(x)) => x,
            Ok(None) => break,
            Err(_) => {
                shared.out.cancel();
                shared.stop();
                break;
            }
        };
        let slot = match pool {
            Some(p) => match acquire_slot(p, 1) {
                Ok(s) => s,
                Err(_) => {
                    drop(item);
                    shared.out.cancel();
                    shared.stop();
                    break;
                }
            },
            None => None,
        };
        let feeder_ptr = feeder.as_ptr();
        // SAFETY: `feeder_ptr` slot holds a live handle; the box retains a
        // `+1` claim that moves into the worker thunk.
        // KANI: proof_worklist_dedup_and_termination
        let feeder_arg =
            unsafe { ElemBox::from_borrowed((&raw const feeder_ptr).cast::<u8>(), rc_ops) };
        let r = worker.call2(item, feeder_arg, out_ops);
        drop(slot);
        match r {
            Ok(mut y) => {
                y.promote();
                if shared.out.push(y).is_err() {
                    shared.stop();
                    break;
                }
            }
            Err(_) => {
                shared.out.cancel();
                shared.stop();
                break;
            }
        }
        shared.st.update(|s| {
            s.active = s.active.saturating_sub(1);
            if worklist_finished(s.queue.len(), s.active) {
                s.finished = true;
            }
        });
        completed += 1;
        if completed == TURN_INTERVAL {
            completed = 0;
            crate::sched::yield_current_task();
        }
    }
}

impl Source for WorklistSource {
    fn depth(&self) -> u32 {
        1
    }

    fn open(&self, ctx: &OpenCtx) -> Box<dyn Cursor> {
        let pool = self.pool.clone().or_else(current_pool);
        let pool_limit = pool.as_ref().map_or(0, |p| p.limit());
        let (workers, mif) =
            stage_sizing(self.limit, self.max_in_flight, pool_limit, default_limit());
        let dedup = self.key.as_ref().map(|(k, set_ops)| DedupSet {
            key_fn: Arc::clone(k),
            set_ops: *set_ops,
            shards: (0..DEDUP_SHARDS)
                .map(|_| Mutex::new(HashMap::new()))
                .collect(),
        });
        let shared = Arc::new(WorklistShared {
            st: Monitor::new(WlState {
                queue: VecDeque::new(),
                active: 0,
                in_flight: 0,
                max_in_flight: mif,
                push_closed: false,
                finished: false,
                stopped: false,
            }),
            out: Pipe::new(0, 1),
            dedup,
            item_ops: self.item_ops,
        });
        let mut seed_cancelled = false;
        for i in 0..self.seeds.len() {
            let item = self.seeds.get(i);
            if let Some(d) = &shared.dedup {
                match d.admit(&item) {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(()) => {
                        seed_cancelled = true;
                        break;
                    }
                }
            }
            shared.st.with(|s| s.queue.push_back(item));
        }
        let empty = shared.st.with(|s| {
            s.finished = worklist_finished(s.queue.len(), s.active);
            s.finished
        });
        let ctl = StageCtl::new();
        if seed_cancelled || !ctx.scope.is_admission_open() {
            shared.out.cancel();
            shared.stop();
        } else if empty {
            shared.out.writer_done();
        } else {
            let limit = worker_ceiling(workers, mif, pool_limit);
            let team = Arc::new(WorklistWorkers {
                shared: Arc::clone(&shared),
                ctx: ctx.clone(),
                feeder: new_owned_handle(
                    &FEEDER_DESC,
                    FeederData {
                        shared: Arc::clone(&shared),
                    },
                ),
                worker: Arc::clone(&self.worker),
                out_ops: self.out_ops,
                pool,
            });
            let control = Arc::clone(&ctl);
            if !spawn_stage_worker(&ctx.scope, &ctl, 1, move || {
                team.coordinate(&control, limit);
            }) {
                shared.out.cancel();
                shared.stop();
            }
        }
        Box::new(WorklistCursor { shared, ctl })
    }
}

/// `streams.worklist(seeds:dedupBy:limit:maxInFlight:) { item, feeder in ... }`.
///
/// `key_fn` null = no de-duplication; otherwise `key_fn` (an
/// [`finch_abi::RtUnaryThunk`] `T -> K`) and `key_set_ops` (hash/eq over `K`)
/// de-duplicate seeds and every `rt_feeder_push`. `worker_fn` is an
/// [`finch_abi::RtBinaryThunk`] `(T, Feeder<T>) -> U`. All handle/env
/// arguments are borrowed (`+0`).
///
/// # Safety
/// `seeds_arr` must be null or a live `Array<T>` of `item_ops` elements;
/// thunks, envs, and ops tables must be valid for the documented types.
// KANI: proof_worklist_dedup_and_termination
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_stream_worklist(
    seeds_arr: *const BufferHeader,
    limit: i64,
    max_in_flight: i64,
    key_fn: *const (),
    key_env: *mut u8,
    key_set_ops: *const SetOps,
    worker_fn: *const (),
    worker_env: *mut u8,
    item_ops: *const ElemOps,
    out_ops: *const ElemOps,
) -> *mut ObjHeader {
    // SAFETY: Caller guarantees both tables are valid.
    // KANI: proof_worklist_dedup_and_termination
    let (item_ops, out_ops) = unsafe {
        (
            read_ops(item_ops, "rt_stream_worklist"),
            read_ops(out_ops, "rt_stream_worklist"),
        )
    };
    // SAFETY: Caller guarantees `worker_fn`/`worker_env` validity.
    // KANI: proof_worklist_dedup_and_termination
    let Some(worker) = (unsafe { Closure::capture(worker_fn, worker_env) }) else {
        return crate::stream::lazy::rt_stream_empty();
    };
    let key = if key_fn.is_null() || key_set_ops.is_null() {
        None
    } else {
        // SAFETY: Caller guarantees `key_set_ops` is readable and the key
        // closure is valid.
        // KANI: proof_worklist_dedup_and_termination
        unsafe {
            let set_ops = *key_set_ops;
            Closure::capture(key_fn, key_env).map(|k| (Arc::new(k), set_ops))
        }
    };
    // SAFETY: Caller guarantees `seeds_arr` is null or a live array.
    // KANI: proof_worklist_dedup_and_termination
    let seeds = unsafe { ArraySource::retain(seeds_arr, item_ops) };
    new_stream(Arc::new(WorklistSource {
        seeds: Arc::new(seeds),
        limit,
        max_in_flight,
        key,
        worker: Arc::new(worker),
        item_ops,
        out_ops,
        pool: current_pool(),
    }))
}

/// `feeder.push(item)`: enqueues a borrowed (`+0`) item. Returns `true` if
/// newly accepted, `false` if the worklist is closed/finished or the item's
/// key was already seen.
///
/// # Safety
/// `feeder` must be null or a live feeder handle; `item_ptr` must point to a
/// live value of the worklist's item type.
// KANI: proof_worklist_dedup_and_termination
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_feeder_push(feeder: *mut ObjHeader, item_ptr: *const u8) -> bool {
    let Some(shared) = feeder_shared(feeder) else {
        return false;
    };
    if item_ptr.is_null() {
        return false;
    }
    // SAFETY: Caller guarantees `item_ptr` holds a live item (borrowed).
    // KANI: proof_worklist_dedup_and_termination
    let item = unsafe { ElemBox::from_borrowed(item_ptr, shared.item_ops) };
    shared.push_item(item)
}

/// `feeder.pushAll(items)`: pushes every element of a borrowed array.
///
/// # Safety
/// `feeder` must be null or a live feeder handle; `items_arr` must be null or
/// a live `Array<T>` of the worklist's item type.
// KANI: proof_worklist_dedup_and_termination
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_feeder_push_all(
    feeder: *mut ObjHeader,
    items_arr: *const BufferHeader,
) {
    let Some(shared) = feeder_shared(feeder) else {
        return;
    };
    // SAFETY: Caller guarantees `items_arr` is null or live.
    // KANI: proof_worklist_dedup_and_termination
    let len = unsafe { rt_array_len(items_arr) };
    for i in 0..len {
        let mut item = ElemBox::new_uninit(shared.item_ops);
        // SAFETY: `i < len`; `item` fits one element (retained copy).
        // KANI: proof_worklist_dedup_and_termination
        unsafe {
            rt_array_get(items_arr, i, item.as_mut_ptr());
            item.assume_init();
        }
        let _ = shared.push_item(item);
    }
}

/// `feeder.close()`: rejects further pushes; queued items still run and the
/// worklist terminates once they drain. Never parks.
///
/// # Safety
/// `feeder` must be null or a live feeder handle.
// KANI: proof_worklist_dedup_and_termination
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_feeder_close(feeder: *mut ObjHeader) {
    if let Some(shared) = feeder_shared(feeder) {
        shared.st.update(|s| s.push_closed = true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shard_and_termination_kernels() {
        assert_eq!(shard_of(0), 0);
        assert_eq!(shard_of(33), 1);
        assert_eq!(shard_of(u64::MAX), 31);
        assert!(worklist_finished(0, 0));
        assert!(!worklist_finished(1, 0));
        assert!(!worklist_finished(0, 1));
    }
}
