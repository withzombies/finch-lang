//! `tasks.Pool`: a shared TBB `task_arena`-style concurrency quota with
//! downstream-first slot hand-off, task-local ambient pool tracking, and the
//! nested `par let` sibling helper.
//!
//! # Quota
//!
//! A pool with `limit > 0` admits at most `limit` concurrently active worker
//! slots (`0 <= active <= limit`). Freed slots are handed directly to the
//! waiting task with the highest `stage_depth` (FIFO among equal depths), so
//! downstream pipeline stages drain in-flight work before upstream stages
//! admit more. `limit == 0` is unbounded: acquisitions always succeed without
//! accounting.
//!
//! # Waiting for a slot
//!
//! Every task tracks which pools it currently holds a slot in
//! (`OWNS_POOL_SLOT`). A task that already owns a slot **never** waits for
//! another slot of the same pool: nested parallel helpers either take a free
//! slot without waiting or run inline on the caller. A caller with no slot
//! may park. The application must let a current worker finish independently
//! of that caller. For example, a parent cannot wait to launch a third
//! reader in a two-slot pool if both readers need the parent to write.
//!
//! # Ambient pools
//!
//! `tasks.withPool` installs a pool as the calling task's ambient pool
//! (`rt_pool_push_ambient` / `rt_pool_pop_ambient`). Child tasks spawned
//! through [`crate::scope::Scope`] inherit the parent's ambient pool and stage
//! depth for their whole lifetime, so pipeline stages and nested `parMap`s share
//! one quota.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use finch_abi::{ObjHeader, POOL_TYPE_ID, TypeDesc};

use crate::arc::rt_handle::{OwnedHandle, destroy_boxed, handle_desc, handle_ref, new_handle};
use crate::sync::bridge::{Interruption, WaitResult, WaiterHandle, scheduler_hooks};

static NEXT_POOL_ID: AtomicU64 = AtomicU64::new(1);

// ---------------------------------------------------------------------------
// Slot quota with downstream-first hand-off
// ---------------------------------------------------------------------------

struct WaitCell {
    waiter: WaiterHandle,
    granted: bool,
}

#[derive(Default)]
struct WaitQueue {
    /// Max-heap of `(stage_depth, Reverse(seq))`: deepest stage first, FIFO ties.
    heap: BinaryHeap<(u32, Reverse<u64>)>,
    cells: HashMap<u64, WaitCell>,
    next_seq: u64,
}

/// Shared quota state of one `tasks.Pool`.
pub struct PoolInner {
    id: u64,
    limit: usize,
    active: AtomicUsize,
    waiting: AtomicUsize,
    queue: Mutex<WaitQueue>,
}

/// Pure CAS step: claims a free slot when `current < limit`.
///
/// Returns the new active count on success.
pub(crate) const fn slot_claim_step(current: usize, limit: usize) -> Option<usize> {
    if current < limit {
        Some(current + 1)
    } else {
        None
    }
}

/// Pure decision for the nested `par let` sibling helper.
///
/// Returns `Some(true)` to spawn with a freshly claimed slot, `Some(false)` to
/// run the sibling inline, and `None` when the caller holds no slot and
/// must wait for one.
pub(crate) const fn sibling_decision(
    bounded: bool,
    claimed_free_slot: bool,
    caller_owns_slot: bool,
) -> Option<bool> {
    if !bounded || claimed_free_slot {
        Some(true)
    } else if caller_owns_slot {
        Some(false)
    } else {
        None
    }
}

impl PoolInner {
    /// Creates a pool with `limit` slots (`0` = unbounded).
    pub fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            id: NEXT_POOL_ID.fetch_add(1, Ordering::Relaxed),
            limit,
            active: AtomicUsize::new(0),
            waiting: AtomicUsize::new(0),
            queue: Mutex::new(WaitQueue::default()),
        })
    }

    /// Stable unique identifier of this pool.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Configured slot limit (`0` = unbounded).
    pub fn limit(&self) -> usize {
        self.limit
    }

    /// Returns `true` when the pool caps concurrency.
    pub fn is_bounded(&self) -> bool {
        self.limit > 0
    }

    /// Currently held slots (always `<= limit` for bounded pools).
    pub fn active(&self) -> usize {
        self.active.load(Ordering::Acquire)
    }

    /// Number of tasks parked waiting for a slot.
    pub fn waiting(&self) -> usize {
        self.waiting.load(Ordering::Acquire)
    }

    fn try_claim(&self) -> bool {
        let mut cur = self.active.load(Ordering::Acquire);
        loop {
            let Some(next) = slot_claim_step(cur, self.limit) else {
                return false;
            };
            match self
                .active
                .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return true,
                Err(actual) => cur = actual,
            }
        }
    }

    /// Claims a free slot without waiting (barging is refused while others wait).
    fn try_acquire_raw(&self) -> bool {
        if !self.is_bounded() {
            return true;
        }
        self.waiting.load(Ordering::Acquire) == 0 && self.try_claim()
    }

    /// Acquires one slot, parking (prioritized by `depth`) while the pool is full.
    fn acquire_raw(&self, depth: u32, respect_cancel: bool) -> Result<(), Interruption> {
        if self.try_acquire_raw() {
            return Ok(());
        }
        let hooks = scheduler_hooks();
        let seq = {
            let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            if self.try_claim() {
                return Ok(());
            }
            let seq = q.next_seq;
            q.next_seq += 1;
            let waiter = hooks.create_waiter();
            q.cells.insert(
                seq,
                WaitCell {
                    waiter,
                    granted: false,
                },
            );
            q.heap.push((depth, Reverse(seq)));
            self.waiting.fetch_add(1, Ordering::AcqRel);
            seq
        };
        loop {
            let waiter = {
                let q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
                match q.cells.get(&seq) {
                    Some(c) => c.waiter,
                    None => return Ok(()),
                }
            };
            let res = hooks.park_waiter(&waiter, respect_cancel);
            hooks.retire_waiter(&waiter);
            let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            let granted = q.cells.get(&seq).is_some_and(|c| c.granted);
            if granted {
                q.cells.remove(&seq);
                return Ok(());
            }
            if respect_cancel && let WaitResult::Interrupted(intr) = res {
                q.cells.remove(&seq);
                self.waiting.fetch_sub(1, Ordering::AcqRel);
                return Err(intr);
            }
            // Spurious wake: re-arm a fresh waiter generation.
            let fresh = hooks.create_waiter();
            if let Some(c) = q.cells.get_mut(&seq) {
                c.waiter = fresh;
            }
        }
    }

    /// Releases one slot, handing it to the deepest waiting stage if any.
    fn release_raw(&self) {
        if !self.is_bounded() {
            return;
        }
        let wake = {
            let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            let mut wake = None;
            while let Some((_, Reverse(seq))) = q.heap.pop() {
                if let Some(cell) = q.cells.get_mut(&seq)
                    && !cell.granted
                {
                    cell.granted = true;
                    self.waiting.fetch_sub(1, Ordering::AcqRel);
                    wake = Some(cell.waiter);
                    break;
                }
            }
            if wake.is_none() {
                self.active.fetch_sub(1, Ordering::AcqRel);
            }
            wake
        };
        if let Some(w) = wake {
            let _ = scheduler_hooks().wake_waiter(&w);
        }
    }
}

/// RAII slot held by the current task (released and unmarked on drop).
pub struct PoolSlot {
    pool: Arc<PoolInner>,
}

impl PoolSlot {
    fn marked(pool: Arc<PoolInner>) -> Self {
        mark_owned(pool.id, true);
        Self { pool }
    }

    /// Pool this slot belongs to.
    pub fn pool(&self) -> &Arc<PoolInner> {
        &self.pool
    }
}

impl Drop for PoolSlot {
    fn drop(&mut self) {
        mark_owned(self.pool.id, false);
        self.pool.release_raw();
    }
}

/// Acquires a slot for the current task.
///
/// If the task already owns a slot of `pool`, a free slot is taken without
/// waiting or `Ok(None)` is returned so the caller runs the work inline on
/// its existing slot. Otherwise parks with `depth` priority.
pub fn acquire_slot(pool: &Arc<PoolInner>, depth: u32) -> Result<Option<PoolSlot>, Interruption> {
    if !pool.is_bounded() {
        return Ok(Some(PoolSlot::marked(Arc::clone(pool))));
    }
    if task_owns_slot(pool.id) {
        return Ok(try_acquire_slot(pool));
    }
    pool.acquire_raw(depth, true)?;
    Ok(Some(PoolSlot::marked(Arc::clone(pool))))
}

/// Claims a free slot without waiting.
pub fn try_acquire_slot(pool: &Arc<PoolInner>) -> Option<PoolSlot> {
    if pool.try_acquire_raw() {
        Some(PoolSlot::marked(Arc::clone(pool)))
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Task-local ambient pool, stage depth, and slot ownership
// ---------------------------------------------------------------------------

#[derive(Default)]
struct TaskLocal {
    ambient: Vec<Option<OwnedHandle>>,
    owned: Vec<(u64, u32)>,
    depth: u32,
}

impl TaskLocal {
    fn is_empty(&self) -> bool {
        self.ambient.is_empty() && self.owned.is_empty() && self.depth == 0
    }
}

const TLS_SHARDS: usize = 64;

#[allow(clippy::declare_interior_mutable_const)]
const EMPTY_SHARD: Mutex<Option<HashMap<u64, TaskLocal>>> = Mutex::new(None);
static TASK_LOCALS: [Mutex<Option<HashMap<u64, TaskLocal>>>; TLS_SHARDS] =
    [EMPTY_SHARD; TLS_SHARDS];

fn with_task_local_of<R>(task: u64, f: impl FnOnce(&mut TaskLocal) -> R) -> (R, Vec<OwnedHandle>) {
    let shard = &TASK_LOCALS[(task as usize) % TLS_SHARDS];
    let mut guard = shard.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(HashMap::new);
    let entry = map.entry(task).or_default();
    let r = f(entry);
    // Release dropped handles outside the shard lock.
    let mut dropped = Vec::new();
    if entry.is_empty()
        && let Some(old) = map.remove(&task)
    {
        dropped.extend(old.ambient.into_iter().flatten());
    }
    (r, dropped)
}

fn with_task_local<R>(f: impl FnOnce(&mut TaskLocal) -> R) -> R {
    let task = scheduler_hooks().current_task_id().0;
    let (r, dropped) = with_task_local_of(task, f);
    drop(dropped);
    r
}

fn peek_task_local<R>(f: impl FnOnce(Option<&TaskLocal>) -> R) -> R {
    let task = scheduler_hooks().current_task_id().0;
    let shard = &TASK_LOCALS[(task as usize) % TLS_SHARDS];
    let guard = shard.lock().unwrap_or_else(|e| e.into_inner());
    f(guard.as_ref().and_then(|m| m.get(&task)))
}

fn mark_owned(pool_id: u64, acquire: bool) {
    with_task_local(|tl| {
        if let Some(pos) = tl.owned.iter().position(|(id, _)| *id == pool_id) {
            if acquire {
                tl.owned[pos].1 += 1;
            } else {
                tl.owned[pos].1 -= 1;
                if tl.owned[pos].1 == 0 {
                    tl.owned.swap_remove(pos);
                }
            }
        } else if acquire {
            tl.owned.push((pool_id, 1));
        }
    });
}

/// Returns `true` if the current task holds at least one slot of `pool_id`.
pub fn task_owns_slot(pool_id: u64) -> bool {
    peek_task_local(|tl| tl.is_some_and(|tl| tl.owned.iter().any(|(id, _)| *id == pool_id)))
}

/// Current task's pipeline stage depth (`0` outside pipeline stages).
pub fn current_depth() -> u32 {
    peek_task_local(|tl| tl.map_or(0, |tl| tl.depth))
}

/// Current ambient pool handle (`+1` claim), if any.
pub(crate) fn current_pool_handle() -> Option<OwnedHandle> {
    peek_task_local(|tl| tl.and_then(|tl| tl.ambient.last().cloned().flatten()))
}

/// Current ambient pool quota, if any.
pub fn current_pool() -> Option<Arc<PoolInner>> {
    let handle = current_pool_handle()?;
    pool_inner_of(handle.as_ptr())
}

/// Returns the quota state of a pool handle.
pub(crate) fn pool_inner_of(obj: *const ObjHeader) -> Option<Arc<PoolInner>> {
    // SAFETY: Callers pass null or a live handle they hold a claim on.
    // KANI: proof_pool_slot_quota_and_sibling_decision
    unsafe { handle_ref::<PoolData>(obj, &POOL_DESC) }.map(|d| Arc::clone(&d.inner))
}

fn push_ambient(pool: Option<OwnedHandle>) {
    with_task_local(|tl| tl.ambient.push(pool));
}

fn pop_ambient() -> Option<Option<OwnedHandle>> {
    let task = scheduler_hooks().current_task_id().0;
    let (popped, dropped) = with_task_local_of(task, |tl| tl.ambient.pop());
    drop(dropped);
    popped
}

/// Snapshot of a parent task's ambient pool and stage depth inherited by
/// child tasks spawned through a [`crate::scope::Scope`].
pub struct AmbientSnapshot {
    pool: Option<OwnedHandle>,
    depth: u32,
}

/// Captures the current task's ambient context for a child spawn, or `None`
/// when there is nothing to inherit (the common fast path).
pub fn inherit_snapshot() -> Option<AmbientSnapshot> {
    peek_task_local(|tl| {
        let tl = tl?;
        let pool = tl.ambient.last().cloned().flatten();
        if pool.is_none() && tl.depth == 0 {
            return None;
        }
        Some(AmbientSnapshot {
            pool,
            depth: tl.depth,
        })
    })
}

/// Guard restoring a child task's task-local context on drop.
pub struct AmbientGuard {
    task: u64,
    prev_depth: u32,
}

impl AmbientSnapshot {
    /// Installs the snapshot on the current (child) task.
    pub fn install(self) -> AmbientGuard {
        let task = scheduler_hooks().current_task_id().0;
        let depth = self.depth;
        let pool = self.pool;
        let (prev_depth, dropped) = with_task_local_of(task, move |tl| {
            tl.ambient.push(pool);
            core::mem::replace(&mut tl.depth, depth)
        });
        drop(dropped);
        AmbientGuard { task, prev_depth }
    }
}

impl Drop for AmbientGuard {
    fn drop(&mut self) {
        let prev = self.prev_depth;
        let (popped, dropped) = with_task_local_of(self.task, move |tl| {
            tl.depth = prev;
            tl.ambient.pop()
        });
        drop(popped);
        drop(dropped);
    }
}

/// Guard setting the current task's pipeline stage depth.
pub struct DepthGuard {
    prev: u32,
}

/// Sets the current task's stage depth until the guard drops.
pub fn enter_stage_depth(depth: u32) -> DepthGuard {
    let prev = with_task_local(|tl| core::mem::replace(&mut tl.depth, depth));
    DepthGuard { prev }
}

impl Drop for DepthGuard {
    fn drop(&mut self) {
        let prev = self.prev;
        with_task_local(|tl| tl.depth = prev);
    }
}

/// Installs `pool` as ambient for the current task until the guard drops.
pub struct AmbientPoolGuard {
    _private: (),
}

/// Rust-side `tasks.withPool` helper.
///
/// # Safety
/// `pool` must be null or a live pool handle.
// KANI: proof_pool_slot_quota_and_sibling_decision
pub unsafe fn enter_ambient_pool(pool: *mut ObjHeader) -> AmbientPoolGuard {
    // SAFETY: Caller passes null or a live pool handle.
    // KANI: proof_pool_slot_quota_and_sibling_decision
    push_ambient(unsafe { OwnedHandle::retain(pool) });
    AmbientPoolGuard { _private: () }
}

impl Drop for AmbientPoolGuard {
    fn drop(&mut self) {
        drop(pop_ambient());
    }
}

// ---------------------------------------------------------------------------
// Pool handle & C ABI
// ---------------------------------------------------------------------------

/// Boxed payload of a `tasks.Pool` handle.
pub(crate) struct PoolData {
    pub(crate) inner: Arc<PoolInner>,
}

/// Static descriptor of `tasks.Pool` handles.
pub(crate) static POOL_DESC: TypeDesc = handle_desc(POOL_TYPE_ID, destroy_boxed::<PoolData>);

/// Rust-side constructor returning a `+1` pool handle.
pub fn new_pool_handle(limit: i64) -> *mut ObjHeader {
    let limit = if limit <= 0 { 0 } else { limit as usize };
    new_handle(
        &POOL_DESC,
        PoolData {
            inner: PoolInner::new(limit),
        },
    )
}

/// `tasks.Pool(limit:)`: creates a pool (`limit <= 0` = unbounded). Returns `+1`.
#[unsafe(no_mangle)]
pub extern "C" fn rt_pool_new(limit: i64) -> *mut ObjHeader {
    new_pool_handle(limit)
}

/// `pool.limit()`: configured limit (`0` = unbounded, `-1` for invalid handles).
///
/// # Safety
/// `pool` must be null or a live pool handle (borrowed `+0`).
// KANI: proof_pool_slot_quota_and_sibling_decision
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_pool_limit(pool: *const ObjHeader) -> i64 {
    pool_inner_of(pool).map_or(-1, |p| i64::try_from(p.limit).unwrap_or(i64::MAX))
}

/// Returns the current task's ambient pool (`+1`) or null.
#[unsafe(no_mangle)]
pub extern "C" fn rt_pool_current() -> *mut ObjHeader {
    current_pool_handle().map_or(core::ptr::null_mut(), OwnedHandle::into_raw)
}

/// Installs `pool` (borrowed `+0`; null shadows any outer pool) as the current
/// task's ambient pool and returns the previous ambient pool (`+1`) or null.
///
/// # Safety
/// `pool` must be null or a live pool handle.
// KANI: proof_pool_slot_quota_and_sibling_decision
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_pool_push_ambient(pool: *mut ObjHeader) -> *mut ObjHeader {
    let prev = rt_pool_current();
    // SAFETY: Caller passes null or a live pool handle.
    // KANI: proof_pool_slot_quota_and_sibling_decision
    push_ambient(unsafe { OwnedHandle::retain(pool) });
    prev
}

/// Restores the ambient pool installed before the matching
/// `rt_pool_push_ambient` (`prev` is borrowed `+0` and only checked).
///
/// Runs on normal return, `?` propagation, and cancellation paths; never parks.
///
/// # Safety
/// `prev` must be null or a live pool handle.
// KANI: proof_pool_slot_quota_and_sibling_decision
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_pool_pop_ambient(prev: *mut ObjHeader) {
    let _ = prev;
    drop(pop_ambient());
}

/// Nested `par let` sibling decision.
///
/// - No bounded ambient pool: writes null and returns `true` (spawn).
/// - A free slot is claimed: writes a `+1` pool token and returns `true`; the
///   child calls `rt_pool_sibling_enter(token)` on entry and
///   `rt_pool_release_sibling(token)` on exit.
/// - Pool full and the caller already owns a slot: writes null and returns
///   `false` — run the sibling inline on the existing slot.
/// - Pool full and the caller owns no slot: parks (downstream-first) for a
///   slot, then returns `true` with a token; returns `false` if interrupted.
///
/// # Safety
/// `out_pool_token` must be null or writable.
// KANI: proof_pool_slot_quota_and_sibling_decision
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_pool_should_spawn_sibling(out_pool_token: *mut *mut ObjHeader) -> bool {
    let write = |v: *mut ObjHeader| {
        if !out_pool_token.is_null() {
            // SAFETY: Caller guarantees non-null `out_pool_token` is writable.
            // KANI: proof_pool_slot_quota_and_sibling_decision
            unsafe { *out_pool_token = v };
        } else if !v.is_null() {
            // SAFETY: Nobody receives the token; drop its claim.
            // KANI: proof_pool_slot_quota_and_sibling_decision
            unsafe { crate::arc::header::rt_rc_dec(v) };
        }
    };
    let Some(handle) = current_pool_handle() else {
        write(core::ptr::null_mut());
        return true;
    };
    let Some(pool) = pool_inner_of(handle.as_ptr()) else {
        write(core::ptr::null_mut());
        return true;
    };
    let claimed = pool.is_bounded() && pool.try_acquire_raw();
    match sibling_decision(pool.is_bounded(), claimed, task_owns_slot(pool.id)) {
        Some(true) if pool.is_bounded() => {
            write(handle.into_raw());
            true
        }
        Some(true) => {
            write(core::ptr::null_mut());
            true
        }
        Some(false) => {
            write(core::ptr::null_mut());
            false
        }
        None => match pool.acquire_raw(current_depth(), true) {
            Ok(()) => {
                write(handle.into_raw());
                true
            }
            Err(_) => {
                write(core::ptr::null_mut());
                false
            }
        },
    }
}

/// Acquires a sibling slot token (`+1`) using the same rules as
/// [`rt_pool_should_spawn_sibling`]; returns null when no bounded ambient pool
/// is active **or** the sibling must run inline.
#[unsafe(no_mangle)]
pub extern "C" fn rt_pool_try_acquire_sibling() -> *mut ObjHeader {
    let mut token: *mut ObjHeader = core::ptr::null_mut();
    // SAFETY: `token` is a valid writable local.
    // KANI: proof_pool_slot_quota_and_sibling_decision
    let _ = unsafe { rt_pool_should_spawn_sibling(&raw mut token) };
    token
}

/// Marks the current (child) task as owning the sibling slot behind `token`
/// (borrowed `+0`). Null is a no-op.
///
/// # Safety
/// `token` must be null or a live pool handle obtained from a sibling grant.
// KANI: proof_pool_slot_quota_and_sibling_decision
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_pool_sibling_enter(token: *mut ObjHeader) {
    if let Some(pool) = pool_inner_of(token)
        && pool.is_bounded()
    {
        mark_owned(pool.id, true);
    }
}

/// Releases the sibling slot behind `token` (borrowed `+0`; the caller still
/// drops its own claim), unmarking it on the current task if it was entered.
/// Never parks. Null is a no-op.
///
/// # Safety
/// `token` must be null or a live pool handle obtained from a sibling grant,
/// released exactly once.
// KANI: proof_pool_slot_quota_and_sibling_decision
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_pool_release_sibling(token: *mut ObjHeader) {
    if let Some(pool) = pool_inner_of(token)
        && pool.is_bounded()
    {
        if task_owns_slot(pool.id) {
            mark_owned(pool.id, false);
        }
        pool.release_raw();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;

    use super::*;
    use crate::sync::bridge::run_in_fresh_task;

    #[test]
    fn quota_never_exceeds_limit_under_contention() {
        let pool = PoolInner::new(3);
        let peak = Arc::new(AtomicUsize::new(0));
        let threads: Vec<_> = (0..12)
            .map(|_| {
                let pool = Arc::clone(&pool);
                let peak = Arc::clone(&peak);
                std::thread::spawn(move || {
                    for _ in 0..20 {
                        let slot = acquire_slot(&pool, 0).unwrap().unwrap();
                        let a = slot.pool().active();
                        assert!(a <= 3);
                        peak.fetch_max(a, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_micros(200));
                        drop(slot);
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(pool.active(), 0);
        assert_eq!(pool.waiting(), 0);
        assert!(peak.load(Ordering::SeqCst) <= 3);
    }

    #[test]
    fn freed_slot_goes_to_deepest_waiter_first() {
        let pool = PoolInner::new(1);
        let order = Arc::new(Mutex::new(Vec::new()));
        let held = acquire_slot(&pool, 0).unwrap().unwrap();
        let mut ts = Vec::new();
        for depth in [1u32, 3, 2] {
            let p = Arc::clone(&pool);
            let order = Arc::clone(&order);
            ts.push(std::thread::spawn(move || {
                let s = acquire_slot(&p, depth).unwrap().unwrap();
                order.lock().unwrap().push(depth);
                drop(s);
            }));
            while pool.waiting() < ts.len() {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        drop(held);
        for t in ts {
            t.join().unwrap();
        }
        assert_eq!(*order.lock().unwrap(), vec![3, 2, 1]);
    }

    #[test]
    fn slot_owner_runs_nested_work_inline_at_limit_one() {
        run_in_fresh_task(|_| {
            let pool = PoolInner::new(1);
            let outer = acquire_slot(&pool, 0).unwrap().unwrap();
            assert!(task_owns_slot(pool.id()));
            // Nested acquisition on the same task never waits: inline.
            assert!(acquire_slot(&pool, 0).unwrap().is_none());
            drop(outer);
            assert!(!task_owns_slot(pool.id()));
        });
    }

    #[test]
    fn sibling_decision_table() {
        assert_eq!(sibling_decision(false, false, false), Some(true));
        assert_eq!(sibling_decision(true, true, true), Some(true));
        assert_eq!(sibling_decision(true, false, true), Some(false));
        assert_eq!(sibling_decision(true, false, false), None);
        assert_eq!(slot_claim_step(0, 1), Some(1));
        assert_eq!(slot_claim_step(1, 1), None);
    }

    #[test]
    fn ambient_push_pop_and_sibling_tokens() {
        run_in_fresh_task(|_| {
            let pool = rt_pool_new(1);
            // SAFETY: `pool` is a live handle owned by this test.
            unsafe {
                assert_eq!(rt_pool_limit(pool), 1);
                assert!(rt_pool_current().is_null());
                let prev = rt_pool_push_ambient(pool);
                assert!(prev.is_null());
                let cur = rt_pool_current();
                assert_eq!(cur, pool);
                crate::arc::header::rt_rc_dec(cur);

                let mut tok = core::ptr::null_mut();
                assert!(rt_pool_should_spawn_sibling(&raw mut tok));
                assert_eq!(tok, pool);
                rt_pool_sibling_enter(tok);
                // Caller (now marked as owning) must inline the next sibling.
                let mut tok2 = core::ptr::null_mut();
                assert!(!rt_pool_should_spawn_sibling(&raw mut tok2));
                assert!(tok2.is_null());
                rt_pool_release_sibling(tok);
                crate::arc::header::rt_rc_dec(tok);

                rt_pool_pop_ambient(prev);
                assert!(rt_pool_current().is_null());
                let mut tok3 = core::ptr::null_mut();
                assert!(rt_pool_should_spawn_sibling(&raw mut tok3));
                assert!(tok3.is_null());
                crate::arc::header::rt_rc_dec(pool);
            }
        });
    }
}
