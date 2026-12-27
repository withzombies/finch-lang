//! Task stacks grow at compiler-checked Finch call boundaries.
//!
//! The caller owns a small argument packet and keeps its original mapping
//! until the callee returns. Hidden outcome, sret and aggregate pointers,
//! native frame links and any signed return addresses therefore remain
//! valid. Each new segment belongs to this task even while it sleeps.
//! Only a completely empty segment may go into the worker's spare pool.
//!
//! The same check stops a recursion. A cancellation raises the floor of the
//! task above every address, so the next checked entry finds no room and takes
//! the slow path. That path looks at the segment itself and at the task's
//! cancellation, and either stops, runs the call where it is or grows.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicUsize, Ordering};

use finch_abi::status::{DEFAULT_TASK_STACK_BYTES, STACK_ENTRY_RESERVE};

use super::callers::Frame;
use super::context::{NativeThunkFn, call_on_native_stack};
use super::stack::GuardedStack;

// Leave space for runtime routines called by generated code, including
// unoptimized Rust frames. A bounded entry may run before its own check.
pub(crate) const RESERVE: usize = 32 * 1024 + STACK_ENTRY_RESERVE;
pub(crate) const SEGMENT_BYTES: usize = 128 * 1024;
/// Endless recursion would otherwise take all of the machine's memory within
/// seconds. Go stops a goroutine at the same order of magnitude.
pub(crate) const TASK_LIMIT: usize = 1024 * 1024 * 1024;
const _: () = {
    assert!(DEFAULT_TASK_STACK_BYTES > RESERVE + STACK_ENTRY_RESERVE);
};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct Bounds {
    pub(crate) lo: usize,
    pub(crate) hi: usize,
    /// Bytes in the extensions this task holds, up to and including this one.
    pub(crate) used: usize,
}

impl Bounds {
    /// Convert compiler-rt's suspended stack range to a half-open interval.
    #[cfg(any(finch_sanitize = "address", kani, feature = "kani-check"))]
    pub(crate) fn from_span(lo: usize, size: usize) -> Option<Self> {
        if lo == 0 || size == 0 {
            return None;
        }
        Some(Self {
            lo,
            hi: lo.checked_add(size)?,
            used: 0,
        })
    }

    pub(super) fn of(stack: &GuardedStack) -> Self {
        Self {
            lo: stack.stack_lo().addr(),
            hi: stack.stack_hi().addr(),
            used: 0,
        }
    }

    /// The lowest address that a checked frame may reach.
    pub(crate) fn floor(self) -> usize {
        if self.lo == 0 { 0 } else { self.lo + RESERVE }
    }

    /// An adapter can be running on the separate native stack on a
    /// worker with an active task. A standalone host call has no task.
    pub(crate) fn remaining(self, sp: usize) -> usize {
        if self.lo == 0 || sp < self.lo || sp > self.hi {
            return usize::MAX;
        }
        (sp - self.lo).saturating_sub(RESERVE)
    }
}

/// The floor of the segment a task runs on, or [`Floor::STOP`] while the task
/// may have to stop. Its task alone writes real floors. Any thread may write
/// the mark, so the task never replaces a mark that it has not looked at.
///
/// The writer of the mark publishes the cancellation first. Reading the mark
/// with [`Floor::clear`] therefore also shows the cancellation, and a mark
/// that arrives later stays for the next check. Go can lose such a mark when
/// it moves a stack, because it asks again. A cancellation is sent only once.
#[derive(Debug, Default)]
pub(crate) struct Floor(AtomicUsize);

impl Floor {
    /// Above every stack address, so that nothing fits.
    const STOP: usize = usize::MAX;

    /// Zero lets every frame pass. A task without a stack and a thread
    /// without a task have this floor.
    pub(crate) const fn new() -> Self {
        Self(AtomicUsize::new(0))
    }

    /// Send the next check into the slow path. Call this after the reason
    /// to stop is visible.
    pub(crate) fn mark(&self) {
        self.0.store(Self::STOP, Ordering::Release);
    }

    pub(crate) fn is_marked(&self) -> bool {
        self.0.load(Ordering::Relaxed) == Self::STOP
    }

    /// The task runs on another segment. A mark stays. The exchange can only
    /// fail because a mark arrived, since nobody else writes a real floor.
    pub(crate) fn move_to(&self, floor: usize) {
        let old = self.0.load(Ordering::Relaxed);
        if old != Self::STOP {
            let _ = self
                .0
                .compare_exchange(old, floor, Ordering::Relaxed, Ordering::Relaxed);
        }
    }

    /// Take the mark away before looking for its reason.
    pub(crate) fn clear(&self, floor: usize) {
        self.0.swap(floor, Ordering::AcqRel);
    }

    /// A relaxed read. The slow path does the synchronization.
    pub(crate) fn room(&self, sp: usize) -> usize {
        sp.saturating_sub(self.0.load(Ordering::Relaxed))
    }
}

static HOST: Floor = Floor::new();

/// What a suspended task takes along: its segment, its floor and the calls that
/// wait on its earlier segments.
pub(crate) struct Suspended {
    pub(crate) bounds: Bounds,
    floor: *const Floor,
    waiting: *const Waiting,
}

/// A function that waits for its body on another segment, the latest one first.
/// The body cannot see the frames below it, so a walk to the caller of the
/// function goes on here. [`rt_stack_call`] keeps it while the body runs.
#[derive(Debug)]
pub(crate) struct Waiting {
    /// The frame record of the function.
    pub(crate) frame: *const Frame,
    pub(crate) earlier: *const Waiting,
}

thread_local! {
    static ACTIVE: Cell<Bounds> = const { Cell::new(Bounds { lo: 0, hi: 0, used: 0 }) };
    static WAITING: Cell<*const Waiting> = const { Cell::new(ptr::null()) };
    static FLOOR: Cell<*const Floor> = const { Cell::new(&raw const HOST) };
    static SPARES: RefCell<SparePool<GuardedStack>> = const { RefCell::new(SparePool::new()) };
    #[cfg(test)]
    static MAPPINGS: Cell<usize> = const { Cell::new(0) };
}

/// Each pool holds a single size of empty stack. A worker keeps its
/// own roots and, separately, its own extensions. Neither needs a lock.
/// No borrow of a pool survives a call to the adapter or a context switch.
pub(crate) struct SparePool<T>([Option<T>; 2]);

impl<T> SparePool<T> {
    pub(crate) const fn new() -> Self {
        Self([None, None])
    }

    pub(crate) fn take(&mut self) -> Option<T> {
        self.0.iter_mut().find_map(Option::take)
    }

    /// Return overflow to the caller so it can unmap outside any lock.
    pub(crate) fn put(&mut self, value: T) -> Option<T> {
        let Some(slot) = self.0.iter_mut().find(|slot| slot.is_none()) else {
            return Some(value);
        };
        *slot = Some(value);
        None
    }
}

/// Lend the floor of this thread's task to `read`, or the floor of a thread
/// without a task.
fn with_floor<R>(read: impl FnOnce(&Floor) -> R) -> R {
    // SAFETY: The pointer is `HOST` or the floor of the task that runs here.
    // `start` and `resume` install it, `suspend` removes it before the switch,
    // and the worker holds the task's Arc in between. `read` keeps no borrow.
    // KANI: proof_guarded_segment_handoff
    read(unsafe { &*FLOOR.get() })
}

/// Use only copied integer bounds. No borrow of worker TLS can span a park.
pub(crate) fn install(bounds: Bounds) -> Bounds {
    with_floor(|floor| {
        // All threads without a task share this one.
        if !ptr::eq(floor, &raw const HOST) {
            floor.move_to(bounds.floor());
        }
    });
    ACTIVE.replace(bounds)
}

/// The first entry of a task on its root stack. A cancellation may already
/// have marked the floor.
pub(crate) fn start(floor: &Floor, bounds: Bounds) {
    FLOOR.set(ptr::from_ref(floor));
    WAITING.set(ptr::null());
    install(bounds);
}

/// Leave the task's floor in the task, where a cancellation can reach it.
pub(crate) fn suspend() -> Suspended {
    Suspended {
        bounds: ACTIVE.replace(Bounds::default()),
        floor: FLOOR.replace(&raw const HOST),
        waiting: WAITING.replace(ptr::null()),
    }
}

pub(crate) fn resume(task: Suspended) {
    ACTIVE.set(task.bounds);
    FLOOR.set(task.floor);
    WAITING.set(task.waiting);
}

/// The calls of this task that wait on earlier segments.
#[cfg_attr(any(miri, kani), allow(dead_code))]
pub(crate) fn waiting() -> *const Waiting {
    WAITING.get()
}

/// Is every frame allowed here, as on a thread without a task?
#[cfg(any(test, kani, feature = "kani-check"))]
pub(crate) fn has_no_floor() -> bool {
    ptr::eq(FLOOR.get(), &raw const HOST) && HOST.room(usize::MAX - 1) == usize::MAX - 1
}

/// Finch code that native code calls back on the worker's native stack cannot
/// grow or stop at its start. Its address says nothing about the segment of
/// the task, so take the floor away. A mark stays in the task until then.
pub(crate) fn without_floor<R>(call: impl FnOnce() -> R) -> R {
    let task = FLOOR.replace(&raw const HOST);
    let result = call();
    FLOOR.set(task);
    result
}

/// Called by a small entry before entering the larger native frame.
/// A local in this routine lies at or below the caller's stack pointer
/// on all supported downward-growing ABIs, giving a conservative count.
///
/// Zero sends the caller to [`rt_stack_call`], which decides on the real
/// bounds. A worker's native stack has no floor.
#[unsafe(no_mangle)]
// A sanitizer fake stack would put the marker outside the physical segment.
#[cfg_attr(finch_sanitize = "address", sanitize(address = "off"))]
pub extern "C" fn rt_stack_remaining() -> usize {
    let marker = 0_u8;
    let sp = (&raw const marker).addr();
    with_floor(|floor| floor.room(sp))
}

/// Settle a mark. While the cancellation is active the mark stays, so that
/// the next recursive entry stops too. A mark from a finished scope, or one
/// that arrives during cleanup, goes away. The end of the cleanup puts it back.
pub(crate) fn settle(floor: &Floor, real: usize, cancelled: impl FnOnce() -> bool) -> bool {
    if !floor.is_marked() {
        return false;
    }
    floor.clear(real);
    let stop = cancelled();
    if stop {
        floor.mark();
    }
    stop
}

fn must_stop() -> bool {
    let cancelled = super::worker::current_task_cancelled;
    with_floor(|floor| settle(floor, ACTIVE.get().floor(), cancelled))
}

/// Asked by a function that can call itself, after its stack check failed.
/// Returns 1 if the call must report a cancellation instead of starting.
#[unsafe(no_mangle)]
pub extern "C" fn rt_stack_stops() -> u8 {
    u8::from(must_stop())
}

#[cfg_attr(kani, kani::ensures(|out: &Option<usize>| match *out {
    Some(size) => size >= SEGMENT_BYTES
        && size - RESERVE >= needed
        && (size == SEGMENT_BYTES || size - RESERVE == needed)
        && size <= isize::MAX as usize,
    None => needed > isize::MAX as usize - RESERVE,
}))]
pub(crate) fn segment_size(needed: usize) -> Option<usize> {
    let required = needed.checked_add(RESERVE)?;
    (required <= isize::MAX as usize).then(|| required.max(SEGMENT_BYTES))
}

/// Count one more extension, or refuse a task that would pass the limit.
#[cfg_attr(kani, kani::ensures(|out: &Option<usize>| match *out {
    Some(total) => total <= TASK_LIMIT && total >= size && total - size == used,
    None => used > TASK_LIMIT || size > TASK_LIMIT - used,
}))]
pub(crate) fn extend(used: usize, size: usize) -> Option<usize> {
    used.checked_add(size).filter(|total| *total <= TASK_LIMIT)
}

/// Only ordinary extensions share the worker's spare pool. On an oversized
/// return the unused closure drops its captured stack without touching TLS.
pub(crate) fn with_spares<T>(size: usize, access: impl FnOnce() -> Option<T>) -> Option<T> {
    if size == SEGMENT_BYTES {
        access()
    } else {
        None
    }
}

fn acquire(needed: usize) -> GuardedStack {
    let Some(size) = segment_size(needed) else {
        eprintln!("Finch runtime error: task stack size overflow");
        std::process::abort();
    };
    if let Some(spare) = with_spares(size, || SPARES.with_borrow_mut(SparePool::take)) {
        return spare;
    }
    #[cfg(test)]
    MAPPINGS.set(MAPPINGS.get() + 1);
    GuardedStack::allocate(size).unwrap_or_else(|error| {
        eprintln!("Finch runtime error: cannot grow task stack by {size} bytes ({error})");
        std::process::abort();
    })
}

/// Restore the previous segment before the new one can be recycled.
/// All three Finch exit statuses use this path, including cancellation.
pub(crate) fn with_bounds(next: Bounds, call: impl FnOnce() -> i32) -> i32 {
    let previous = install(next);
    let status = call();
    install(previous);
    status
}

/// The slow path of a check that only met a mark still has room.
#[cfg_attr(finch_sanitize = "address", sanitize(address = "off"))]
fn has_room(needed: usize) -> bool {
    let marker = 0_u8;
    ACTIVE.get().remaining((&raw const marker).addr()) >= needed
}

/// Run a call whose entry check failed. Usually the segment is full and the
/// call needs a new one. After a mark it can run where it is.
///
/// # Safety
/// The contract of [`grow`] applies. `frame` is the frame record of the calling
/// function, or null for a caller that is no Finch code.
// KANI: proof_guarded_segment_handoff
#[runtime(parks)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_stack_call(
    needed: usize,
    thunk: NativeThunkFn,
    packet: *mut c_void,
    frame: *const c_void,
) {
    must_stop();
    let waiting = Waiting {
        frame: frame.cast(),
        earlier: WAITING.get(),
    };
    WAITING.set(&raw const waiting);
    if has_room(needed) {
        // SAFETY: The caller keeps the contract, which does not depend on
        // the segment, and the adapter and its body fit below this frame.
        // KANI: proof_guarded_segment_handoff
        finish(unsafe { thunk(packet) });
    } else {
        // SAFETY: This passes on the caller's contract.
        // KANI: proof_guarded_segment_handoff
        unsafe { grow(needed, thunk, packet) };
    }
    WAITING.set(waiting.earlier);
}

/// Enter a fresh guarded segment and deliver the reply in the original
/// packet before resuming the caller. Cancellation is a normal Finch
/// status in the packet and follows the same return path.
///
/// # Safety
/// `thunk` must be the compiler-generated synchronous adapter for the
/// live, aligned `packet`. It may suspend but must neither unwind nor
/// retain the packet after returning. `needed` covers both adapter and
/// body, including all their stack arguments and native linkage.
// KANI: proof_guarded_segment_handoff
unsafe fn grow(needed: usize, thunk: NativeThunkFn, packet: *mut c_void) {
    let size = segment_size(needed).unwrap_or(usize::MAX);
    let Some(used) = extend(ACTIVE.get().used, size) else {
        crate::trap::stack_overflow();
    };
    let stack = acquire(needed);
    let bounds = Bounds {
        used,
        ..Bounds::of(&stack)
    };
    let status = with_bounds(bounds, || {
        // SAFETY: The new mapping is exclusively owned by this suspended
        // caller until the adapter returns. The original ABI pointers stay
        // live even if the task parks. The adapter contract is stated above.
        // KANI: proof_guarded_segment_handoff
        unsafe { call_on_native_stack(&stack, thunk, packet) }
    });
    finish(status);
    drop(with_spares(stack.usable_size(), || {
        SPARES.with_borrow_mut(|pool| pool.put(stack))
    }));
}

fn finish(status: i32) {
    if status != 0 {
        eprintln!("Finch runtime error: invalid stack adapter return");
        std::process::abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// With use-after-return detection a Rust local can live on a fake
    /// stack. Ask ASan for the corresponding physical frame for bounds tests.
    #[cfg(finch_sanitize = "address")]
    fn physical_frame(slot: *const u64) -> usize {
        use std::ptr::null_mut;
        // SAFETY: Compiler-rt's query functions inspect the current stack only.
        unsafe extern "C" {
            fn __asan_get_current_fake_stack() -> *mut c_void;
            fn __asan_addr_is_in_fake_stack(
                stack: *mut c_void,
                addr: *const c_void,
                begin: *mut *mut c_void,
                end: *mut *mut c_void,
            ) -> *mut c_void;
        }
        // SAFETY: The local is still live and both optional outputs may be null.
        let frame = unsafe {
            __asan_addr_is_in_fake_stack(
                __asan_get_current_fake_stack(),
                slot.cast(),
                null_mut(),
                null_mut(),
            )
        };
        if frame.is_null() {
            slot.addr()
        } else {
            frame.addr()
        }
    }

    #[test]
    fn checked_growth_covers_the_exact_boundary_and_rejects_overflow() {
        let start = 64;
        let bounds = Bounds {
            lo: start,
            hi: start + SEGMENT_BYTES,
            used: 0,
        };
        assert_eq!(bounds.remaining(start + RESERVE - 1), 0);
        assert_eq!(bounds.remaining(start + RESERVE), 0);
        assert_eq!(bounds.remaining(start + RESERVE + 1), 1);
        assert_eq!(segment_size(SEGMENT_BYTES - RESERVE), Some(SEGMENT_BYTES));
        assert_eq!(
            segment_size(SEGMENT_BYTES - RESERVE + 1),
            Some(SEGMENT_BYTES + 1)
        );
        assert_eq!(segment_size(usize::MAX), None);
        assert!(has_no_floor(), "a host thread has no floor");
    }

    #[test]
    fn a_mark_survives_growth_and_a_race_with_its_own_removal() {
        use std::sync::atomic::AtomicBool;
        let real = 4096;
        let floor = Floor::new();
        assert_eq!(floor.room(usize::MAX - 1), usize::MAX - 1);
        floor.mark();
        floor.move_to(real);
        assert_eq!(floor.room(usize::MAX - 1), 0);
        // Masked or left over from a scope that has ended.
        assert!(!settle(&floor, real, || false));
        assert_eq!(floor.room(real + 7), 7);
        assert!(!settle(&floor, real, || panic!("no mark, no question")));
        floor.mark();
        assert!(settle(&floor, real, || true));
        assert!(floor.is_marked(), "the next entry stops as well");

        for _ in 0..if cfg!(miri) { 8 } else { 2_000 } {
            let floor = Floor::new();
            let cancelled = AtomicBool::new(false);
            // An old mark makes the task clear it while the new one arrives.
            floor.mark();
            std::thread::scope(|threads| {
                threads.spawn(|| {
                    cancelled.store(true, Ordering::Release);
                    floor.mark();
                });
                let mut other = real;
                while !settle(&floor, other, || cancelled.load(Ordering::Acquire)) {
                    other ^= 64;
                    floor.move_to(other);
                    std::thread::yield_now();
                }
            });
            assert!(floor.is_marked());
        }
    }

    #[test]
    fn a_suspended_task_takes_its_floor_along() {
        let bounds = |lo| Bounds {
            lo,
            hi: lo + SEGMENT_BYTES,
            used: 0,
        };
        let (first, second) = (Floor::new(), Floor::new());
        let host = suspend();
        start(&first, bounds(64));
        let task = suspend();
        assert!(has_no_floor());
        start(&second, bounds(1 << 20));
        first.mark();
        assert!(with_floor(|floor| !floor.is_marked()));
        suspend();
        resume(task);
        assert!(with_floor(Floor::is_marked));
        assert_eq!(rt_stack_remaining(), 0);
        assert!(without_floor(has_no_floor));
        assert_eq!(rt_stack_remaining(), 0, "the native call keeps the mark");
        assert_eq!(rt_stack_stops(), 0, "no task has a cancellation here");
        assert_eq!(first.0.load(Ordering::Relaxed), 64 + RESERVE);
        resume(host);
    }

    #[test]
    fn active_bounds_follow_the_continuation_even_when_another_task_runs() {
        let root = Bounds {
            lo: 64,
            hi: 1024,
            used: 0,
        };
        let child = Bounds {
            lo: 2048,
            hi: 4096,
            used: 7,
        };
        let other = Bounds {
            lo: 8192,
            hi: 16384,
            used: 9,
        };
        let old = install(root);
        let status = with_bounds(child, || {
            let saved = suspend();
            assert_eq!(saved.bounds, child);
            assert_eq!(
                with_bounds(other, || {
                    assert_eq!(ACTIVE.get(), other);
                    1
                }),
                1
            );
            resume(saved);
            assert_eq!(ACTIVE.get(), child);
            2
        });
        assert_eq!(status, 2);
        assert_eq!(install(old), root);
    }

    #[test]
    fn a_task_may_use_exactly_its_limit() {
        assert_eq!(extend(0, SEGMENT_BYTES), Some(SEGMENT_BYTES));
        assert_eq!(extend(TASK_LIMIT - 1, 1), Some(TASK_LIMIT));
        assert_eq!(extend(TASK_LIMIT, 1), None);
        assert_eq!(extend(1, usize::MAX), None);
    }

    #[cfg(not(any(miri, kani)))]
    fn segment<R>(bytes: usize, call: impl FnOnce() -> R) -> Option<R> {
        crate::sched::native::dispatch(call, |thunk, packet| {
            // SAFETY: The dispatcher supplies the matched live record
            // and non-unwinding thunk for this synchronous invocation.
            unsafe { grow(bytes, thunk, packet) };
            0
        })
    }

    #[cfg(not(any(miri, kani)))]
    #[test]
    fn hot_splits_reuse_two_empty_segments_and_release_oversized_ones() {
        let before = MAPPINGS.get();
        for value in 0..10_000 {
            let result = segment(64, || {
                let caller = ACTIVE.get();
                segment(64, || (caller != ACTIVE.get(), value + 1))
            });
            assert_eq!(result, Some(Some((true, value + 1))));
        }
        assert_eq!(MAPPINGS.get() - before, 2);
        for _ in 0..3 {
            let large = segment(SEGMENT_BYTES * 2, || ACTIVE.get());
            assert!(large.is_some_and(|b| b.hi - b.lo >= SEGMENT_BYTES * 2 + RESERVE));
        }
        assert_eq!(MAPPINGS.get() - before, 5);
        assert_eq!(segment(64, || 42), Some(42));
        assert_eq!(MAPPINGS.get() - before, 5);
    }

    #[cfg(not(any(miri, kani)))]
    #[test]
    fn sleeping_tasks_keep_caller_slots_across_nested_segments_on_one_worker() -> std::io::Result<()>
    {
        use crate::sched::{Runtime, RuntimeConfig, sleep_current_task, yield_current_task};
        let rt = Runtime::with_config(RuntimeConfig {
            worker_permits: 1,
            max_spare_workers: 0,
            ..RuntimeConfig::default()
        })?;
        let (tx, rx) = std::sync::mpsc::channel();
        for id in 0..32_u64 {
            let tx = tx.clone();
            rt.spawn(move || {
                let root = ACTIVE.get();
                let mut slot = id;
                let address = (&raw const slot).addr();
                let first = segment(32, || {
                    let parent = ACTIVE.get();
                    let saved = slot;
                    yield_current_task();
                    let next = segment(32, || {
                        let child = ACTIVE.get();
                        sleep_current_task(std::time::Duration::from_millis(1));
                        slot += 7;
                        child != parent
                            && ACTIVE.get() == child
                            && rt_stack_remaining() < SEGMENT_BYTES
                    });
                    (next, ACTIVE.get() == parent && root != parent, saved)
                });
                #[cfg(finch_sanitize = "address")]
                let frame = physical_frame(&raw const slot);
                #[cfg(not(finch_sanitize = "address"))]
                let frame = address;
                let intact = (root.lo..root.hi).contains(&frame)
                    && address == (&raw const slot).addr()
                    && root == ACTIVE.get();
                let _ = tx.send((id, first, slot, intact));
            })?;
        }
        drop(tx);
        rt.wait_idle();
        rt.shutdown();
        let replies: Vec<_> = rx.into_iter().collect();
        assert_eq!(replies.len(), 32);
        for (id, first, slot, intact) in replies {
            assert_eq!(first, Some((Some(true), true, id)));
            assert_eq!(slot, id + 7);
            assert!(intact);
        }
        Ok(())
    }
}
