//! TBB engine on real M:N green threads: pool-bounded multi-stage pipelines,
//! ordered `parMap`, and `parRace` loser cancellation scheduled by the
//! `finch-rt` work-stealing runtime (green-thread scheduler hooks installed).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicPtr, AtomicUsize, Ordering};
use std::time::Duration;

use finch_abi::{BufferHeader, CallStatus, OUTCOME_HEADER_SIZE, ObjHeader};
use finch_rt::arc::{live_allocations, rt_rc_dec};
use finch_rt::collections::array::{
    ElemOps, array_elem_ops_copy, rt_array_get, rt_array_len, rt_array_push,
};
use finch_rt::collections::array_par::rt_array_par_map;
use finch_rt::sched::{
    Runtime, RuntimeConfig, TaskTerminal, sleep_current_task, yield_current_task,
};
use finch_rt::scope::pool::{rt_pool_new, rt_pool_pop_ambient, rt_pool_push_ambient};
use finch_rt::scope::race::rt_tasks_par_race;
use finch_rt::scope::{rt_scope_begin, rt_scope_cancel, rt_scope_drain, rt_scope_end};
use finch_rt::stream::lazy::{rt_stream_from_range, rt_stream_map};
use finch_rt::stream::par_stage::rt_stream_par_map;
use finch_rt::stream::worklist::{rt_feeder_push, rt_stream_worklist};
use finch_rt::stream::{
    rt_stream_cursor_close, rt_stream_cursor_next, rt_stream_open_cursor, rt_stream_to_array,
};
use finch_rt::sync::scheduler_hooks;

static I64_OPS: ElemOps = array_elem_ops_copy::<i64>();
static RUNTIME_LOCK: Mutex<()> = Mutex::new(());
static CUR: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static LOSER_CANCELLED: AtomicBool = AtomicBool::new(false);
static LOSER_STARTED: AtomicBool = AtomicBool::new(false);

unsafe fn put(outcome: *mut u8, v: i64) {
    unsafe { outcome.add(OUTCOME_HEADER_SIZE).cast::<i64>().write(v) };
}

fn tracked<R>(f: impl FnOnce() -> R) -> R {
    let now = CUR.fetch_add(1, Ordering::SeqCst) + 1;
    PEAK.fetch_max(now, Ordering::SeqCst);
    let r = f();
    CUR.fetch_sub(1, Ordering::SeqCst);
    r
}

unsafe extern "C" fn green_double(outcome: *mut u8, _env: *mut u8, arg: *mut u8) -> u8 {
    let x = unsafe { arg.cast::<i64>().read() };
    let ok = tracked(|| sleep_current_task(Duration::from_millis(((x * 7) % 5) as u64)));
    if !ok {
        return 2;
    }
    unsafe { put(outcome, x * 2) };
    0
}

unsafe extern "C" fn green_tree(outcome: *mut u8, _env: *mut u8, a: *mut u8, b: *mut u8) -> u8 {
    let item = unsafe { a.cast::<i64>().read() };
    let feeder = unsafe { b.cast::<*mut ObjHeader>().read() };
    tracked(yield_current_task);
    for child in [item * 2, item * 2 + 1] {
        if child <= 127 {
            assert!(unsafe { rt_feeder_push(feeder, (&raw const child).cast()) });
        }
    }
    unsafe { rt_rc_dec(feeder) };
    unsafe { put(outcome, item) };
    0
}

unsafe extern "C" fn green_fast(outcome: *mut u8, _env: *mut u8) -> u8 {
    // Win only once the loser is mid-flight, so its cancellation is observable.
    for _ in 0..2_000 {
        if LOSER_STARTED.load(Ordering::SeqCst) {
            break;
        }
        let _ = sleep_current_task(Duration::from_millis(1));
    }
    unsafe { put(outcome, 7) };
    0
}

unsafe extern "C" fn green_loser(outcome: *mut u8, _env: *mut u8) -> u8 {
    LOSER_STARTED.store(true, Ordering::SeqCst);
    for _ in 0..10_000 {
        if !sleep_current_task(Duration::from_millis(1))
            || scheduler_hooks().check_interruption().is_some()
        {
            LOSER_CANCELLED.store(true, Ordering::SeqCst);
            return 2;
        }
    }
    unsafe { put(outcome, 99) };
    0
}

fn to_vec(stream: *mut ObjHeader) -> Vec<i64> {
    let mut out: *mut BufferHeader = core::ptr::null_mut();
    let st = unsafe { rt_stream_to_array(stream, &I64_OPS, false, &raw mut out) };
    assert_eq!(st, CallStatus::Ok.as_u8());
    let n = unsafe { rt_array_len(out) };
    let v = (0..n)
        .map(|i| {
            let mut x = 0i64;
            unsafe { rt_array_get(out, i, (&raw mut x).cast()) };
            x
        })
        .collect();
    unsafe { rt_rc_dec(out.cast()) };
    v
}

#[test]
fn green_threads_run_pool_bounded_pipelines_ordered_maps_and_races() {
    let _guard = RUNTIME_LOCK.lock().unwrap();
    // The other tests have a wider peak, and they can run first.
    PEAK.store(0, Ordering::SeqCst);
    let rt = Runtime::with_config(RuntimeConfig {
        worker_permits: 4,
        ..RuntimeConfig::default()
    })
    .expect("boot runtime");
    let handle = rt
        .spawn(|| {
            let base = live_allocations();
            // Pool(2): worklist -> parMap over green threads.
            let pool = rt_pool_new(2);
            let prev = unsafe { rt_pool_push_ambient(pool) };
            let seed = 1i64;
            let seeds =
                unsafe { rt_array_push(core::ptr::null_mut(), (&raw const seed).cast(), &I64_OPS) };
            let wl = unsafe {
                rt_stream_worklist(
                    seeds,
                    0,
                    0,
                    core::ptr::null(),
                    core::ptr::null_mut(),
                    core::ptr::null(),
                    green_tree as *const (),
                    core::ptr::null_mut(),
                    &I64_OPS,
                    &I64_OPS,
                )
            };
            let doubled = unsafe {
                rt_stream_par_map(
                    wl,
                    0,
                    0,
                    false,
                    green_double as *const (),
                    core::ptr::null_mut(),
                    &I64_OPS,
                    &I64_OPS,
                )
            };
            let mut got = to_vec(doubled);
            got.sort_unstable();
            assert_eq!(got, (1..=127).map(|x| x * 2).collect::<Vec<_>>());
            assert!(PEAK.load(Ordering::SeqCst) <= 2, "pool(2) quota exceeded");

            // Array kernel under the same pool.
            let mut out: *mut BufferHeader = core::ptr::null_mut();
            let st = unsafe {
                rt_array_par_map(
                    seeds,
                    0,
                    true,
                    green_double as *const (),
                    core::ptr::null_mut(),
                    &I64_OPS,
                    &I64_OPS,
                    false,
                    &raw mut out,
                )
            };
            assert_eq!(st, 0);
            unsafe { rt_rc_dec(out.cast()) };
            unsafe { rt_pool_pop_ambient(prev) };

            // Ordered parMap without a pool.
            let src = rt_stream_from_range(0, 40, false, 64, true);
            let ordered = unsafe {
                rt_stream_par_map(
                    src,
                    8,
                    4,
                    true,
                    green_double as *const (),
                    core::ptr::null_mut(),
                    &I64_OPS,
                    &I64_OPS,
                )
            };
            assert_eq!(to_vec(ordered), (0..40).map(|x| x * 2).collect::<Vec<_>>());

            // parRace: loser is interrupted on its green thread.
            let mut win = 0i64;
            let st = unsafe {
                rt_tasks_par_race(
                    green_loser as *const (),
                    core::ptr::null_mut(),
                    green_fast as *const (),
                    core::ptr::null_mut(),
                    &I64_OPS,
                    (&raw mut win).cast(),
                )
            };
            assert_eq!((st, win), (0, 7));
            assert!(LOSER_CANCELLED.load(Ordering::SeqCst));

            for h in [wl, doubled, src, ordered, pool] {
                unsafe { rt_rc_dec(h) };
            }
            unsafe { rt_rc_dec(seeds.cast()) };
            assert_eq!(live_allocations(), base, "no ARC leaks on green threads");
        })
        .expect("spawn root task");
    assert_eq!(handle.join_blocking(), TaskTerminal::Completed);
    rt.shutdown();
}

static PULLED: AtomicUsize = AtomicUsize::new(0);
static FINISHED: AtomicUsize = AtomicUsize::new(0);
static ESCAPED: AtomicPtr<ObjHeader> = AtomicPtr::new(core::ptr::null_mut());

fn cancel_before_entry(stream: *mut ObjHeader) {
    // SAFETY: The stream is a live Stream<Int>. Keep the fresh scope and
    // cursor alive through the pull and release each handle once.
    unsafe {
        let scope = rt_scope_begin(core::ptr::null_mut());
        let cursor = rt_stream_open_cursor(stream, scope);
        // The only scheduler worker is still running this caller.
        rt_scope_cancel(scope);
        let mut has = 1_u8;
        let status = rt_stream_cursor_next(cursor, &raw mut has, core::ptr::null_mut());
        rt_stream_cursor_close(cursor);
        rt_rc_dec(cursor);
        rt_scope_drain(scope, core::ptr::null_mut());
        rt_scope_end(scope);
        assert_eq!((status, has), (CallStatus::Cancel.as_u8(), 0));
    }
}

unsafe extern "C" fn counted(out: *mut u8, _: *mut u8, arg: *mut u8) -> u8 {
    PULLED.fetch_add(1, Ordering::Relaxed);
    // SAFETY: A unary Int thunk has one initialized input and an Int result slot.
    unsafe { put(out, arg.cast::<i64>().read()) };
    0
}

unsafe extern "C" fn burst(out: *mut u8, _: *mut u8, a: *mut u8, b: *mut u8) -> u8 {
    // SAFETY: The worklist transfers one Int and one owned Feeder<Int> claim.
    let (item, feeder) = unsafe { (a.cast::<i64>().read(), b.cast::<*mut ObjHeader>().read()) };
    if item == 0 {
        // Retain the transferred claim beyond the traversal. It must neither
        // keep the output open nor accept further work after completion.
        ESCAPED.store(feeder, Ordering::Release);
        for child in 1..=4_i64 {
            // SAFETY: The test still owns the feeder and child is a live Int.
            if !unsafe { rt_feeder_push(feeder, (&raw const child).cast()) } {
                return CallStatus::Cancel.as_u8();
            }
        }
        // The initial worker cannot process its own burst. Bound the wait
        // so a failure to expand does not hang the suite.
        for _ in 0..1024 {
            if FINISHED.load(Ordering::Acquire) == 4 {
                break;
            }
            yield_current_task();
        }
        if FINISHED.load(Ordering::Acquire) != 4 {
            return CallStatus::Cancel.as_u8();
        }
    } else {
        FINISHED.fetch_add(1, Ordering::Release);
        // SAFETY: Transfer back the child's sole claim.
        unsafe { rt_rc_dec(feeder) };
    }
    // SAFETY: The caller supplied space for an Int result.
    unsafe { put(out, item) };
    CallStatus::Ok.as_u8()
}

#[test]
fn one_worker_can_consume_a_wide_window_and_expand_a_single_seed() {
    let _guard = RUNTIME_LOCK.lock().unwrap();
    let rt = Runtime::with_config(RuntimeConfig {
        worker_permits: 1,
        max_spare_workers: 0,
        ..RuntimeConfig::default()
    })
    .unwrap();
    let task = rt
        .spawn(|| {
            let base = live_allocations();
            let source = rt_stream_from_range(0, 4096, false, 64, true);
            let seed = 0_i64;
            // SAFETY: Each stage receives valid element operations, null environments,
            // and thunks of the declared types. Each owned handle is released once.
            unsafe {
                let raw = rt_stream_map(
                    source,
                    counted as *const (),
                    core::ptr::null_mut(),
                    &I64_OPS,
                    &I64_OPS,
                );
                let mapped = rt_stream_par_map(
                    raw,
                    1,
                    i64::MAX,
                    true,
                    green_double as *const (),
                    core::ptr::null_mut(),
                    &I64_OPS,
                    &I64_OPS,
                );
                cancel_before_entry(mapped);
                assert_eq!(PULLED.load(Ordering::Relaxed), 0);
                let scope = rt_scope_begin(core::ptr::null_mut());
                let cursor = rt_stream_open_cursor(mapped, scope);
                let (mut has, mut value) = (0_u8, -1_i64);
                let status = rt_stream_cursor_next(cursor, &raw mut has, (&raw mut value).cast());
                rt_stream_cursor_close(cursor);
                rt_rc_dec(cursor);
                rt_scope_drain(scope, core::ptr::null_mut());
                rt_scope_end(scope);
                assert_eq!((status, has, value), (0, 1, 0));
                assert!(PULLED.load(Ordering::Relaxed) < 4096);

                let seeds =
                    rt_array_push(core::ptr::null_mut(), (&raw const seed).cast(), &I64_OPS);
                let list = rt_stream_worklist(
                    seeds,
                    8,
                    2,
                    core::ptr::null(),
                    core::ptr::null_mut(),
                    core::ptr::null(),
                    burst as *const (),
                    core::ptr::null_mut(),
                    &I64_OPS,
                    &I64_OPS,
                );
                cancel_before_entry(list);
                let mut values = to_vec(list);
                values.sort_unstable();
                assert_eq!(values, [0, 1, 2, 3, 4]);
                let feeder = ESCAPED.swap(core::ptr::null_mut(), Ordering::AcqRel);
                assert!(!rt_feeder_push(feeder, (&raw const seed).cast()));
                for handle in [feeder, list, seeds.cast(), mapped, raw, source] {
                    rt_rc_dec(handle);
                }
            }
            assert_eq!(live_allocations(), base);
        })
        .unwrap();
    assert_eq!(task.join_blocking(), TaskTerminal::Completed);
    rt.shutdown();
}

static TOGETHER: AtomicUsize = AtomicUsize::new(0);
/// This many calls return at once before the long ones begin.
static LIGHT: AtomicI64 = AtomicI64::new(0);
const CORES: usize = 4;

/// Computes until every core is in a call, or for 3 ms. It never gives up its
/// thread, so two workers on one thread cannot be in a call together.
unsafe extern "C" fn green_compute(outcome: *mut u8, _env: *mut u8, arg: *mut u8) -> u8 {
    let x = unsafe { arg.cast::<i64>().read() };
    if x < LIGHT.load(Ordering::SeqCst) {
        unsafe { put(outcome, x) };
        return 0;
    }
    tracked(|| {
        let start = std::time::Instant::now();
        while start.elapsed() < Duration::from_millis(3) {
            if CUR.load(Ordering::SeqCst) == CORES {
                TOGETHER.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_micros(300));
                break;
            }
            std::hint::spin_loop();
        }
    });
    unsafe { put(outcome, x) };
    0
}

/// A task cannot leave the thread that it started on. The feeder used to give
/// its thread to each new worker, so they gathered there and left cores idle.
/// While the calls are light the workers do start together, and then have to
/// part when the calls become long.
#[test]
#[cfg_attr(miri, ignore)] // Real threads must compute at the same time.
fn long_calls_of_a_stage_spread_over_every_core() {
    let _lock = RUNTIME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    for (ordered, light) in [(true, 0), (false, 0), (true, 20), (false, 20)] {
        LIGHT.store(light, Ordering::SeqCst);
        CUR.store(0, Ordering::SeqCst);
        TOGETHER.store(0, Ordering::SeqCst);
        let rt = Runtime::with_config(RuntimeConfig {
            worker_permits: CORES,
            ..RuntimeConfig::default()
        })
        .unwrap();
        let main = rt
            // SAFETY: The stage receives valid element operations, a null
            // environment and a thunk of the declared type.
            .spawn(move || unsafe {
                let source = rt_stream_from_range(0, 400, false, 64, true);
                let calls = rt_stream_par_map(
                    source,
                    CORES as i64,
                    0,
                    ordered,
                    green_compute as *const (),
                    std::ptr::null_mut(),
                    &I64_OPS,
                    &I64_OPS,
                );
                rt_rc_dec(source);
                let mut seen = to_vec(calls);
                rt_rc_dec(calls);
                if !ordered {
                    seen.sort_unstable();
                }
                assert_eq!(seen, (0..400).collect::<Vec<i64>>());
            })
            .unwrap();
        assert_eq!(main.join_blocking(), TaskTerminal::Completed);
        let together = TOGETHER.load(Ordering::SeqCst);
        println!("{together} of 400 calls met all others");
        assert!(
            together >= 40,
            "only {together} calls ran on every core at once"
        );
        rt.shutdown();
    }
}
