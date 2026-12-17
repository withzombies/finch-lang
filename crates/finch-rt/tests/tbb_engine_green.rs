//! TBB engine on real M:N green threads: pool-bounded multi-stage pipelines,
//! ordered `parMap`, and `parRace` loser cancellation scheduled by the
//! `finch-rt` work-stealing runtime (green-thread scheduler hooks installed).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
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
use finch_rt::stream::lazy::rt_stream_from_range;
use finch_rt::stream::par_stage::rt_stream_par_map;
use finch_rt::stream::rt_stream_to_array;
use finch_rt::stream::worklist::{rt_feeder_push, rt_stream_worklist};
use finch_rt::sync::scheduler_hooks;

static I64_OPS: ElemOps = array_elem_ops_copy::<i64>();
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
            let src = rt_stream_from_range(0, 40, false);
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
