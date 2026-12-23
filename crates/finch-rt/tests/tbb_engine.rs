//! Integration tests for the TBB-inspired runtime engine: `RtPool` quotas,
//! stream pipelines and cursors, the self-feeding worklist, adaptive `Array`
//! kernels, `parRace`, and `Cancellation` C ABI shims.
//!
//! Every test runs serialized (shared concurrency probes and ARC leak
//! counters) inside a fresh task identity, and checks
//! `live_allocations() == baseline` after releasing all handles.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::missing_safety_doc
)]

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use finch_abi::{BufferHeader, CallStatus, OUTCOME_HEADER_SIZE, ObjHeader};
use finch_rt::arc::{live_allocations, rt_rc_dec};
use finch_rt::collections::array::{
    ElemOps, array_elem_ops_copy, array_elem_ops_rc, rt_array_get, rt_array_len, rt_array_push,
};
use finch_rt::collections::array_par::{rt_array_par_each, rt_array_par_map, rt_array_par_reduce};
use finch_rt::collections::set::set_ops_i64;
use finch_rt::collections::string::string_from_str;
use finch_rt::scope::cancellation::{
    rt_cancellation_cancel, rt_cancellation_is_cancelled, rt_cancellation_new,
    rt_tasks_with_cancellation_run,
};
use finch_rt::scope::pool::{
    rt_pool_limit, rt_pool_new, rt_pool_pop_ambient, rt_pool_push_ambient,
};
use finch_rt::scope::race::rt_tasks_par_race;
use finch_rt::scope::{rt_scope_begin, rt_scope_drain, rt_scope_end};
use finch_rt::stream::lazy::{
    rt_stream_batched, rt_stream_chain, rt_stream_empty, rt_stream_filter, rt_stream_from_array,
    rt_stream_from_range, rt_stream_map, rt_stream_zip,
};
use finch_rt::stream::merge_buf::rt_stream_merge_two;
use finch_rt::stream::par_stage::{
    rt_stream_buffer, rt_stream_latest, rt_stream_par_each, rt_stream_par_map, rt_stream_par_reduce,
};
use finch_rt::stream::worklist::{rt_feeder_push, rt_stream_worklist};
use finch_rt::stream::{
    rt_stream_cursor_close, rt_stream_cursor_next, rt_stream_open_cursor, rt_stream_to_array,
};
use finch_rt::sync::{run_in_fresh_task, scheduler_hooks};

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

static SERIAL: Mutex<()> = Mutex::new(());
static CUR: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static CALLS: AtomicUsize = AtomicUsize::new(0);
static PRODUCED: AtomicUsize = AtomicUsize::new(0);
static LOSER_CANCELLED: AtomicBool = AtomicBool::new(false);
static LOSER_STARTED: AtomicBool = AtomicBool::new(false);
static BODY_RAN: AtomicBool = AtomicBool::new(false);
static SLEEP_US: AtomicI64 = AtomicI64::new(0);

fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

fn reset_probes() {
    CUR.store(0, Ordering::SeqCst);
    PEAK.store(0, Ordering::SeqCst);
    CALLS.store(0, Ordering::SeqCst);
    PRODUCED.store(0, Ordering::SeqCst);
    LOSER_CANCELLED.store(false, Ordering::SeqCst);
    LOSER_STARTED.store(false, Ordering::SeqCst);
    BODY_RAN.store(false, Ordering::SeqCst);
    SLEEP_US.store(0, Ordering::SeqCst);
}

/// Runs `f` serialized in a fresh task and asserts no ARC allocation leaked.
fn leak_checked(f: impl FnOnce()) {
    let _g = serial();
    reset_probes();
    run_in_fresh_task(|_| {
        let base = live_allocations();
        f();
        // Worker tasks may still be unwinding their last claims for a moment.
        let deadline = Instant::now() + Duration::from_secs(2);
        while live_allocations() != base && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(live_allocations(), base, "ARC allocations leaked");
    });
}

struct Probe;
impl Probe {
    fn enter() -> Self {
        let now = CUR.fetch_add(1, Ordering::SeqCst) + 1;
        PEAK.fetch_max(now, Ordering::SeqCst);
        CALLS.fetch_add(1, Ordering::SeqCst);
        Self
    }
}
impl Drop for Probe {
    fn drop(&mut self) {
        CUR.fetch_sub(1, Ordering::SeqCst);
    }
}

static I64_OPS: ElemOps = array_elem_ops_copy::<i64>();
static RC_OPS: ElemOps = array_elem_ops_rc();
static PAIR_OPS: ElemOps = ElemOps {
    elem_size: 16,
    elem_align: 8,
    retain: None,
    release: None,
    visit_strong: None,
    ownership: finch_abi::collections::ElementOwnership::SHARED_LEAF,
};

unsafe fn put<T>(outcome: *mut u8, v: T) {
    unsafe { outcome.add(OUTCOME_HEADER_SIZE).cast::<T>().write(v) };
}

unsafe fn arg_i64(arg: *mut u8) -> i64 {
    unsafe { arg.cast::<i64>().read() }
}

fn interrupted() -> bool {
    scheduler_hooks().check_interruption().is_some()
}

/// Cancellable sleep (returns `false` if interrupted).
fn nap_us(us: u64) -> bool {
    let end = Instant::now() + Duration::from_micros(us);
    while Instant::now() < end {
        if interrupted() {
            return false;
        }
        std::thread::sleep(Duration::from_micros(us.min(500)));
    }
    !interrupted()
}

fn i64_array(values: impl IntoIterator<Item = i64>) -> *mut BufferHeader {
    let mut buf: *mut BufferHeader = core::ptr::null_mut();
    for v in values {
        buf = unsafe { rt_array_push(buf, (&raw const v).cast(), &I64_OPS) };
    }
    buf
}

fn read_i64_array(arr: *const BufferHeader) -> Vec<i64> {
    let n = unsafe { rt_array_len(arr) };
    (0..n)
        .map(|i| {
            let mut v = 0i64;
            unsafe { rt_array_get(arr, i, (&raw mut v).cast()) };
            v
        })
        .collect()
}

fn release(obj: *mut ObjHeader) {
    if !obj.is_null() {
        unsafe { rt_rc_dec(obj) };
    }
}

fn release_buf(buf: *mut BufferHeader) {
    release(buf.cast());
}

fn collect_i64(stream: *mut ObjHeader) -> (u8, Vec<i64>) {
    let mut out: *mut BufferHeader = core::ptr::null_mut();
    let st = unsafe { rt_stream_to_array(stream, &I64_OPS, false, &raw mut out) };
    let v = read_i64_array(out);
    release_buf(out);
    (st, v)
}

/// Opens a cursor in a fresh scope and returns `(scope, cursor)`.
fn open(stream: *mut ObjHeader) -> (*mut finch_rt::scope::RtScope, *mut ObjHeader) {
    let scope = unsafe { rt_scope_begin(core::ptr::null_mut()) };
    let cur = unsafe { rt_stream_open_cursor(stream, scope) };
    (scope, cur)
}

fn next_i64(cur: *mut ObjHeader) -> Option<i64> {
    let mut has = 0u8;
    let mut v = 0i64;
    let st = unsafe { rt_stream_cursor_next(cur, &raw mut has, (&raw mut v).cast()) };
    assert_eq!(st, CallStatus::Ok.as_u8());
    (has == 1).then_some(v)
}

fn finish(scope: *mut finch_rt::scope::RtScope, cur: *mut ObjHeader) {
    unsafe {
        rt_stream_cursor_close(cur);
        release(cur);
        let _ = rt_scope_drain(scope, core::ptr::null_mut());
        rt_scope_end(scope);
    }
}

// ---------------------------------------------------------------------------
// Thunks
// ---------------------------------------------------------------------------

unsafe extern "C" fn times_ten(outcome: *mut u8, _env: *mut u8, arg: *mut u8) -> u8 {
    let _p = Probe::enter();
    let x = unsafe { arg_i64(arg) };
    if !nap_us(SLEEP_US.load(Ordering::SeqCst) as u64) {
        return 2;
    }
    unsafe { put(outcome, x * 10) };
    0
}

unsafe extern "C" fn plus_one(outcome: *mut u8, _env: *mut u8, arg: *mut u8) -> u8 {
    let _p = Probe::enter();
    let x = unsafe { arg_i64(arg) };
    if !nap_us(SLEEP_US.load(Ordering::SeqCst) as u64) {
        return 2;
    }
    unsafe { put(outcome, x + 1) };
    0
}

unsafe extern "C" fn identity_key(outcome: *mut u8, _env: *mut u8, arg: *mut u8) -> u8 {
    unsafe { put(outcome, arg_i64(arg)) };
    0
}

const TREE_MAX: i64 = 300;

/// Worklist worker: emits `item`, pushes children `2i`, `2i+1` (<= TREE_MAX)
/// plus a duplicate of `item` itself (rejected by dedup).
unsafe extern "C" fn tree_worker(outcome: *mut u8, _env: *mut u8, a: *mut u8, b: *mut u8) -> u8 {
    let _p = Probe::enter();
    let item = unsafe { arg_i64(a) };
    let feeder = unsafe { b.cast::<*mut ObjHeader>().read() };
    for child in [item * 2, item * 2 + 1] {
        if child <= TREE_MAX {
            assert!(unsafe { rt_feeder_push(feeder, (&raw const child).cast()) });
        }
    }
    assert!(!unsafe { rt_feeder_push(feeder, (&raw const item).cast()) });
    release(feeder);
    if !nap_us(SLEEP_US.load(Ordering::SeqCst) as u64) {
        return 2;
    }
    unsafe { put(outcome, item) };
    0
}

/// Worklist worker that pushes `item + 1` forever (cursor early-close test).
unsafe extern "C" fn endless_worker(outcome: *mut u8, _env: *mut u8, a: *mut u8, b: *mut u8) -> u8 {
    let item = unsafe { arg_i64(a) };
    let feeder = unsafe { b.cast::<*mut ObjHeader>().read() };
    let next = item + 1;
    let _ = unsafe { rt_feeder_push(feeder, (&raw const next).cast()) };
    release(feeder);
    unsafe { put(outcome, item) };
    0
}

/// Ordered-resequencing probe: later items finish first.
unsafe extern "C" fn sleepy_square(outcome: *mut u8, _env: *mut u8, arg: *mut u8) -> u8 {
    let x = unsafe { arg_i64(arg) };
    if !nap_us(((50 - x).rem_euclid(7) as u64) * 1_000) {
        return 2;
    }
    unsafe { put(outcome, x * x) };
    0
}

unsafe extern "C" fn is_even(outcome: *mut u8, _env: *mut u8, arg: *mut u8) -> u8 {
    unsafe { put(outcome, u8::from(arg_i64(arg) % 2 == 0)) };
    0
}

unsafe extern "C" fn count_produced(outcome: *mut u8, _env: *mut u8, arg: *mut u8) -> u8 {
    PRODUCED.fetch_add(1, Ordering::SeqCst);
    unsafe { put(outcome, arg_i64(arg)) };
    0
}

unsafe extern "C" fn slow_ident(outcome: *mut u8, _env: *mut u8, arg: *mut u8) -> u8 {
    if !nap_us(SLEEP_US.load(Ordering::SeqCst) as u64) {
        return 2;
    }
    unsafe { put(outcome, arg_i64(arg)) };
    0
}

unsafe extern "C" fn int_to_string(outcome: *mut u8, _env: *mut u8, arg: *mut u8) -> u8 {
    PRODUCED.fetch_add(1, Ordering::SeqCst);
    let s = string_from_str(&format!("value-{}", unsafe { arg_i64(arg) }));
    unsafe { put(outcome, s) };
    0
}

unsafe extern "C" fn string_len(outcome: *mut u8, _env: *mut u8, arg: *mut u8) -> u8 {
    let s = unsafe { arg.cast::<*mut BufferHeader>().read() };
    let len = unsafe { finch_abi::buffer_len(s) } as i64;
    release_buf(s);
    unsafe { put(outcome, len) };
    0
}

unsafe extern "C" fn record_each(_outcome: *mut u8, _env: *mut u8, arg: *mut u8) -> u8 {
    let _p = Probe::enter();
    let _ = unsafe { arg_i64(arg) };
    0
}

unsafe extern "C" fn zero(outcome: *mut u8, _env: *mut u8) -> u8 {
    unsafe { put(outcome, 0i64) };
    0
}

unsafe extern "C" fn add_fold(outcome: *mut u8, _env: *mut u8, a: *mut u8, b: *mut u8) -> u8 {
    unsafe { put(outcome, arg_i64(a) + arg_i64(b)) };
    0
}

unsafe extern "C" fn fast_one(outcome: *mut u8, _env: *mut u8) -> u8 {
    // Win only once the loser is mid-flight, so its cancellation is observable.
    for _ in 0..2_000 {
        if LOSER_STARTED.load(Ordering::SeqCst) {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    unsafe { put(outcome, 1i64) };
    0
}

unsafe extern "C" fn slow_loser(outcome: *mut u8, _env: *mut u8) -> u8 {
    LOSER_STARTED.store(true, Ordering::SeqCst);
    for _ in 0..5_000 {
        if interrupted() {
            LOSER_CANCELLED.store(true, Ordering::SeqCst);
            return 2;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    unsafe { put(outcome, 99i64) };
    0
}

unsafe extern "C" fn cancellable_body(_ctx: *mut u8) -> u8 {
    BODY_RAN.store(true, Ordering::SeqCst);
    for _ in 0..5_000 {
        if interrupted() {
            return 2;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    0
}

unsafe extern "C" fn quick_body(_ctx: *mut u8) -> u8 {
    BODY_RAN.store(true, Ordering::SeqCst);
    0
}

// ---------------------------------------------------------------------------
// Pool + 3-stage worklist -> parMap -> parMap pipelines
// ---------------------------------------------------------------------------

fn three_stage_pipeline(pool_limit: i64) {
    let pool = rt_pool_new(pool_limit);
    assert_eq!(unsafe { rt_pool_limit(pool) }, pool_limit);
    let prev = unsafe { rt_pool_push_ambient(pool) };
    SLEEP_US.store(300, Ordering::SeqCst);

    let seeds = i64_array([1, 1]);
    let set_ops = set_ops_i64();
    let wl = unsafe {
        rt_stream_worklist(
            seeds,
            0,
            0,
            identity_key as *const (),
            core::ptr::null_mut(),
            &raw const set_ops,
            tree_worker as *const (),
            core::ptr::null_mut(),
            &I64_OPS,
            &I64_OPS,
        )
    };
    let s2 = unsafe {
        rt_stream_par_map(
            wl,
            0,
            0,
            false,
            times_ten as *const (),
            core::ptr::null_mut(),
            &I64_OPS,
            &I64_OPS,
        )
    };
    let s3 = unsafe {
        rt_stream_par_map(
            s2,
            0,
            0,
            false,
            plus_one as *const (),
            core::ptr::null_mut(),
            &I64_OPS,
            &I64_OPS,
        )
    };
    let (st, got) = collect_i64(s3);
    assert_eq!(st, CallStatus::Ok.as_u8());
    let got: Vec<i64> = {
        let mut g = got;
        g.sort_unstable();
        g
    };
    let expected: Vec<i64> = (1..=TREE_MAX).map(|x| x * 10 + 1).collect();
    assert_eq!(got, expected, "every node visited exactly once");
    assert_eq!(CALLS.load(Ordering::SeqCst), 3 * TREE_MAX as usize);
    let peak = PEAK.load(Ordering::SeqCst);
    assert!(
        peak >= 1 && peak <= pool_limit as usize,
        "peak {peak} exceeds pool limit {pool_limit}"
    );

    for s in [wl, s2, s3, pool] {
        release(s);
    }
    release_buf(seeds);
    unsafe { rt_pool_pop_ambient(prev) };
    release(prev);
}

#[test]
fn pool_one_three_stage_pipeline_never_exceeds_one_active_slot() {
    leak_checked(|| three_stage_pipeline(1));
}

#[test]
fn pool_eight_three_stage_pipeline_stays_within_quota() {
    leak_checked(|| three_stage_pipeline(8));
}

// ---------------------------------------------------------------------------
// Ordered parMap, lazy stages, batching
// ---------------------------------------------------------------------------

#[test]
fn par_map_ordered_preserves_exact_input_order_under_out_of_order_completion() {
    leak_checked(|| {
        let src = rt_stream_from_range(0, 50, false, 64, true);
        let s = unsafe {
            rt_stream_par_map(
                src,
                8,
                0,
                true,
                sleepy_square as *const (),
                core::ptr::null_mut(),
                &I64_OPS,
                &I64_OPS,
            )
        };
        let (st, got) = collect_i64(s);
        assert_eq!(st, 0);
        assert_eq!(got, (0..50).map(|x| x * x).collect::<Vec<_>>());
        release(src);
        release(s);
    });
}

#[test]
fn par_map_unordered_emits_every_element_once() {
    leak_checked(|| {
        let src = rt_stream_from_range(0, 200, false, 64, true);
        let s = unsafe {
            rt_stream_par_map(
                src,
                6,
                3,
                false,
                times_ten as *const (),
                core::ptr::null_mut(),
                &I64_OPS,
                &I64_OPS,
            )
        };
        let (st, got) = collect_i64(s);
        assert_eq!(st, 0);
        let set: BTreeSet<i64> = got.iter().copied().collect();
        assert_eq!(got.len(), 200);
        assert_eq!(set, (0..200).map(|x| x * 10).collect());
        assert!(PEAK.load(Ordering::SeqCst) <= 6);
        release(src);
        release(s);
    });
}

#[test]
fn lazy_map_filter_chain_zip_compose() {
    leak_checked(|| {
        let a = rt_stream_from_range(0, 5, false, 64, true);
        let b = rt_stream_from_range(10, 12, true, 64, true);
        let chained = unsafe { rt_stream_chain(a, b, &I64_OPS) };
        let evens = unsafe {
            rt_stream_filter(
                chained,
                is_even as *const (),
                core::ptr::null_mut(),
                &I64_OPS,
            )
        };
        let mapped = unsafe {
            rt_stream_map(
                evens,
                plus_one as *const (),
                core::ptr::null_mut(),
                &I64_OPS,
                &I64_OPS,
            )
        };
        assert_eq!(collect_i64(mapped).1, vec![1, 3, 5, 11, 13]);

        let arr = i64_array([7, 8, 9]);
        let left = unsafe { rt_stream_from_array(arr, &I64_OPS) };
        let right = rt_stream_from_range(100, i64::MAX, true, 64, true);
        let zipped = unsafe { rt_stream_zip(left, right, &I64_OPS, &I64_OPS, &PAIR_OPS, 8) };
        let mut out: *mut BufferHeader = core::ptr::null_mut();
        assert_eq!(
            unsafe { rt_stream_to_array(zipped, &PAIR_OPS, false, &raw mut out) },
            0
        );
        let n = unsafe { rt_array_len(out) };
        let pairs: Vec<(i64, i64)> = (0..n)
            .map(|i| {
                let mut p = [0i64; 2];
                unsafe { rt_array_get(out, i, p.as_mut_ptr().cast()) };
                (p[0], p[1])
            })
            .collect();
        assert_eq!(pairs, vec![(7, 100), (8, 101), (9, 102)]);
        release_buf(out);

        let empty = rt_stream_empty();
        assert_eq!(collect_i64(empty).1, Vec::<i64>::new());
        assert_eq!(collect_i64(core::ptr::null_mut()).1, Vec::<i64>::new());

        for s in [a, b, chained, evens, mapped, left, right, zipped, empty] {
            release(s);
        }
        release_buf(arr);
    });
}

fn collect_batches(stream: *mut ObjHeader) -> Vec<Vec<i64>> {
    let mut out: *mut BufferHeader = core::ptr::null_mut();
    assert_eq!(
        unsafe { rt_stream_to_array(stream, &RC_OPS, false, &raw mut out) },
        0
    );
    let n = unsafe { rt_array_len(out) };
    let batches = (0..n)
        .map(|i| {
            let mut chunk: *mut BufferHeader = core::ptr::null_mut();
            unsafe { rt_array_get(out, i, (&raw mut chunk).cast()) };
            let v = read_i64_array(chunk);
            release_buf(chunk);
            v
        })
        .collect();
    release_buf(out);
    batches
}

#[test]
fn batched_by_size_and_by_timeout_flush() {
    leak_checked(|| {
        let src = rt_stream_from_range(0, 10, false, 64, true);
        let sized = unsafe { rt_stream_batched(src, 3, -1, &I64_OPS, false) };
        assert_eq!(
            collect_batches(sized),
            vec![vec![0, 1, 2], vec![3, 4, 5], vec![6, 7, 8], vec![9]]
        );

        // Slow upstream (40 ms per element) with a 60 ms flush: partial chunks.
        SLEEP_US.store(40_000, Ordering::SeqCst);
        let slow_src = rt_stream_from_range(0, 6, false, 64, true);
        let slow = unsafe {
            rt_stream_map(
                slow_src,
                slow_ident as *const (),
                core::ptr::null_mut(),
                &I64_OPS,
                &I64_OPS,
            )
        };
        let timed = unsafe { rt_stream_batched(slow, 100, 60, &I64_OPS, false) };
        let chunks = collect_batches(timed);
        assert!(
            chunks.len() >= 2,
            "timeout must flush partial chunks: {chunks:?}"
        );
        assert!(chunks.iter().all(|c| !c.is_empty() && c.len() < 6));
        assert_eq!(chunks.concat(), (0..6).collect::<Vec<_>>());
        for s in [src, sized, slow_src, slow, timed] {
            release(s);
        }
    });
}

// ---------------------------------------------------------------------------
// buffer / latest / merge
// ---------------------------------------------------------------------------

#[test]
fn buffer_applies_backpressure_and_close_stops_producer() {
    leak_checked(|| {
        let src = rt_stream_from_range(0, 1_000, false, 64, true);
        let counted = unsafe {
            rt_stream_map(
                src,
                count_produced as *const (),
                core::ptr::null_mut(),
                &I64_OPS,
                &I64_OPS,
            )
        };
        let buffered = unsafe { rt_stream_buffer(counted, 4, &I64_OPS) };
        let (scope, cur) = open(buffered);
        assert_eq!(next_i64(cur), Some(0));
        std::thread::sleep(Duration::from_millis(100));
        let produced = PRODUCED.load(Ordering::SeqCst);
        assert!(
            produced <= 1 + 4 + 1,
            "producer ran ahead of capacity: {produced}"
        );
        assert_eq!(next_i64(cur), Some(1));
        let t0 = Instant::now();
        finish(scope, cur);
        assert!(
            t0.elapsed() < Duration::from_secs(1),
            "close must stop producer promptly"
        );
        assert!(PRODUCED.load(Ordering::SeqCst) < 20);
        for s in [src, counted, buffered] {
            release(s);
        }
    });
}

#[test]
fn latest_coalesces_unread_snapshots_without_leaking() {
    leak_checked(|| {
        let src = rt_stream_from_range(0, 2_000, false, 64, true);
        let strings = unsafe {
            rt_stream_map(
                src,
                int_to_string as *const (),
                core::ptr::null_mut(),
                &I64_OPS,
                &RC_OPS,
            )
        };
        let latest = unsafe { rt_stream_latest(strings, &RC_OPS) };
        let lens = unsafe {
            rt_stream_map(
                latest,
                string_len as *const (),
                core::ptr::null_mut(),
                &RC_OPS,
                &I64_OPS,
            )
        };
        let (scope, cur) = open(lens);
        let mut received = 0usize;
        while let Some(len) = next_i64(cur) {
            assert!(len >= "value-0".len() as i64);
            received += 1;
            std::thread::sleep(Duration::from_millis(2));
        }
        finish(scope, cur);
        let produced = PRODUCED.load(Ordering::SeqCst);
        assert_eq!(produced, 2_000);
        assert!(
            received >= 1 && received < produced,
            "latest must coalesce ({received}/{produced})"
        );
        for s in [src, strings, latest, lens] {
            release(s);
        }
    });
}

#[test]
fn merge_is_fair_without_head_of_line_blocking() {
    leak_checked(|| {
        SLEEP_US.store(300_000, Ordering::SeqCst);
        let slow_src = rt_stream_from_range(1_000, 1_003, false, 64, true);
        let slow = unsafe {
            rt_stream_map(
                slow_src,
                slow_ident as *const (),
                core::ptr::null_mut(),
                &I64_OPS,
                &I64_OPS,
            )
        };
        let fast = rt_stream_from_range(0, 20, false, 64, true);
        let merged = unsafe { rt_stream_merge_two(slow, fast, &I64_OPS) };
        let (scope, cur) = open(merged);
        let t0 = Instant::now();
        let mut fast_seen = 0;
        while fast_seen < 20 {
            let v = next_i64(cur).expect("merge ended early");
            if v < 1_000 {
                fast_seen += 1;
            }
        }
        assert!(
            t0.elapsed() < Duration::from_millis(250),
            "fast source blocked behind slow source"
        );
        let mut slow_seen = 0;
        while let Some(v) = next_i64(cur) {
            assert!(v >= 1_000);
            slow_seen += 1;
        }
        assert_eq!(slow_seen, 3);
        finish(scope, cur);
        for s in [slow_src, slow, fast, merged] {
            release(s);
        }
    });
}

#[test]
fn worklist_cursor_early_close_drains_promptly() {
    leak_checked(|| {
        let seeds = i64_array([0]);
        let wl = unsafe {
            rt_stream_worklist(
                seeds,
                4,
                8,
                core::ptr::null(),
                core::ptr::null_mut(),
                core::ptr::null(),
                endless_worker as *const (),
                core::ptr::null_mut(),
                &I64_OPS,
                &I64_OPS,
            )
        };
        let (scope, cur) = open(wl);
        for _ in 0..10 {
            assert!(next_i64(cur).is_some());
        }
        let t0 = Instant::now();
        finish(scope, cur);
        assert!(t0.elapsed() < Duration::from_secs(1));
        release(wl);
        release_buf(seeds);
    });
}

// ---------------------------------------------------------------------------
// parEach / parReduce
// ---------------------------------------------------------------------------

#[test]
fn par_reduce_sums_one_hundred_thousand_elements() {
    leak_checked(|| {
        let n = 100_000i64;
        let arr = i64_array(0..n);
        let expected = n * (n - 1) / 2;
        let mut acc = 0i64;
        let st = unsafe {
            rt_array_par_reduce(
                arr,
                8,
                zero as *const (),
                core::ptr::null_mut(),
                add_fold as *const (),
                core::ptr::null_mut(),
                add_fold as *const (),
                core::ptr::null_mut(),
                &I64_OPS,
                &I64_OPS,
                (&raw mut acc).cast(),
            )
        };
        assert_eq!(st, 0);
        assert_eq!(acc, expected);

        let s = unsafe { rt_stream_from_array(arr, &I64_OPS) };
        let mut acc2 = 0i64;
        let st2 = unsafe {
            rt_stream_par_reduce(
                s,
                4,
                zero as *const (),
                core::ptr::null_mut(),
                add_fold as *const (),
                core::ptr::null_mut(),
                add_fold as *const (),
                core::ptr::null_mut(),
                &I64_OPS,
                &I64_OPS,
                (&raw mut acc2).cast(),
            )
        };
        assert_eq!(st2, 0);
        assert_eq!(acc2, expected);

        let empty = i64_array([]);
        let mut acc3 = -1i64;
        let st3 = unsafe {
            rt_array_par_reduce(
                empty,
                0,
                zero as *const (),
                core::ptr::null_mut(),
                add_fold as *const (),
                core::ptr::null_mut(),
                add_fold as *const (),
                core::ptr::null_mut(),
                &I64_OPS,
                &I64_OPS,
                (&raw mut acc3).cast(),
            )
        };
        assert_eq!((st3, acc3), (0, 0), "empty reduce yields identity()");
        release(s);
        release_buf(arr);
    });
}

#[test]
fn par_each_visits_every_element_within_limit() {
    leak_checked(|| {
        let arr = i64_array(0..500);
        let st = unsafe {
            rt_array_par_each(
                arr,
                4,
                record_each as *const (),
                core::ptr::null_mut(),
                &I64_OPS,
            )
        };
        assert_eq!(st, 0);
        assert_eq!(CALLS.load(Ordering::SeqCst), 500);
        assert!(PEAK.load(Ordering::SeqCst) <= 4);

        CALLS.store(0, Ordering::SeqCst);
        let s = rt_stream_from_range(0, 300, false, 64, true);
        let st2 = unsafe {
            rt_stream_par_each(
                s,
                3,
                record_each as *const (),
                core::ptr::null_mut(),
                &I64_OPS,
            )
        };
        assert_eq!(st2, 0);
        assert_eq!(CALLS.load(Ordering::SeqCst), 300);
        release(s);
        release_buf(arr);
    });
}

#[test]
fn array_par_map_ordered_and_unordered_with_arc_elements() {
    leak_checked(|| {
        let arr = i64_array(0..1_000);
        let mut out: *mut BufferHeader = core::ptr::null_mut();
        let st = unsafe {
            rt_array_par_map(
                arr,
                8,
                true,
                times_ten as *const (),
                core::ptr::null_mut(),
                &I64_OPS,
                &I64_OPS,
                false,
                &raw mut out,
            )
        };
        assert_eq!(st, 0);
        assert_eq!(
            read_i64_array(out),
            (0..1_000).map(|x| x * 10).collect::<Vec<_>>()
        );
        release_buf(out);

        let mut out2: *mut BufferHeader = core::ptr::null_mut();
        let st2 = unsafe {
            rt_array_par_map(
                arr,
                8,
                false,
                int_to_string as *const (),
                core::ptr::null_mut(),
                &I64_OPS,
                &RC_OPS,
                false,
                &raw mut out2,
            )
        };
        assert_eq!(st2, 0);
        assert_eq!(unsafe { rt_array_len(out2) }, 1_000);
        release_buf(out2);

        // Bounded ambient pool shared by the kernel.
        let pool = rt_pool_new(2);
        let prev = unsafe { rt_pool_push_ambient(pool) };
        PEAK.store(0, Ordering::SeqCst);
        let mut out3: *mut BufferHeader = core::ptr::null_mut();
        let st3 = unsafe {
            rt_array_par_map(
                arr,
                0,
                true,
                plus_one as *const (),
                core::ptr::null_mut(),
                &I64_OPS,
                &I64_OPS,
                false,
                &raw mut out3,
            )
        };
        assert_eq!(st3, 0);
        assert_eq!(read_i64_array(out3), (1..=1_000).collect::<Vec<_>>());
        assert!(PEAK.load(Ordering::SeqCst) <= 2);
        release_buf(out3);
        unsafe { rt_pool_pop_ambient(prev) };
        release(prev);
        release(pool);
        release_buf(arr);
    });
}

// ---------------------------------------------------------------------------
// parRace / Cancellation
// ---------------------------------------------------------------------------

#[test]
fn par_race_returns_first_finisher_and_cancels_loser() {
    leak_checked(|| {
        let mut out = 0i64;
        let t0 = Instant::now();
        let st = unsafe {
            rt_tasks_par_race(
                slow_loser as *const (),
                core::ptr::null_mut(),
                fast_one as *const (),
                core::ptr::null_mut(),
                &I64_OPS,
                (&raw mut out).cast(),
            )
        };
        assert_eq!(st, 0);
        assert_eq!(out, 1);
        assert!(
            LOSER_CANCELLED.load(Ordering::SeqCst),
            "loser must observe cancellation before return"
        );
        assert!(t0.elapsed() < Duration::from_secs(2));
    });
}

#[test]
fn cancellation_handle_interrupts_mid_flight_and_skips_when_precancelled() {
    leak_checked(|| {
        let token = rt_cancellation_new();
        assert!(!unsafe { rt_cancellation_is_cancelled(token) });

        // Normal completion.
        assert_eq!(
            unsafe { rt_tasks_with_cancellation_run(token, quick_body, core::ptr::null_mut()) },
            0
        );
        assert!(BODY_RAN.swap(false, Ordering::SeqCst));

        // Mid-flight cancellation from another thread.
        let addr = token as usize;
        let canceller = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            unsafe { rt_cancellation_cancel(addr as *const ObjHeader) };
        });
        let t0 = Instant::now();
        let code = unsafe {
            rt_tasks_with_cancellation_run(token, cancellable_body, core::ptr::null_mut())
        };
        canceller.join().unwrap();
        assert_eq!(code, 1, "cancelled by this handle");
        assert!(t0.elapsed() < Duration::from_secs(2));
        assert!(unsafe { rt_cancellation_is_cancelled(token) });

        // Already cancelled: body skipped.
        BODY_RAN.store(false, Ordering::SeqCst);
        assert_eq!(
            unsafe { rt_tasks_with_cancellation_run(token, quick_body, core::ptr::null_mut()) },
            1
        );
        assert!(!BODY_RAN.load(Ordering::SeqCst));
        assert!(!interrupted(), "no stray interruption leaks to the caller");
        release(token);
    });
}
