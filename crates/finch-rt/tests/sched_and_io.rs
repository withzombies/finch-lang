//! Comprehensive Milestone 2 & I/O acceptance + stress test suite for `finch-rt`.
//!
//! Covers:
//! 1. Single-worker nested-frame park/resume preserving AArch64 `x19–x28`, `d8–d15`, and locals.
//! 2. Multi-worker M:N barrier + hundreds of green threads across 2+ workers (single owner,
//!    single terminal outcome, stack pinning, panic isolation).
//! 3. `FakePoller` race matrix (readiness/cancel/close before registration, during `Parking`,
//!    after `Parked`, duplicate wakes, committed grants + cancel, FD reuse with stale tokens).
//! 4. `sysmon` blocked-foreign-call recovery (stuck fixture + releasable race checking permit
//!    conservation while stolen local backlog, timers, and `kqueue` sockets progress!),
//!    plus cooperative fairness yield via `rt_poll_check`.
//! 5. `--finch-par-map-default=N` validation via `rt_runtime_main` and `--` passthrough.
//! 6. Shared `Socket` & `Listener` dual-direction queues (`ping` -> `42`), competing 1-byte reads,
//!    cancelled waiter handoff, idempotent single close, and C ABI symbols.
//! 7. `File` shared stream offset vs independent `FileReader` (`pread`), buffer-boundary reads,
//!    close invalidating buffered readers, pipe/FIFO `Unsupported` rejection, and C ABI symbols.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable
)]

use core::ffi::c_void;
use std::collections::HashSet;
use std::ffi::CString;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Condvar, Mutex};
use std::time::{Duration, Instant};

use finch_abi::{BufferHeader, CallStatus, TypeDesc, TypeFlags};
use finch_rt::ffi::{
    FfiBorrowGuard, call_blocking_owned, call_direct, rt_ffi_call, rt_ffi_call_blocking,
    rt_ffi_call_joined,
};
use finch_rt::io::{File, IoError, Listener, Socket};
use finch_rt::sched::{
    BlockingError, EnqueueCallback, FakePoller, ParkCommit, ParkState, PollDirection, Runtime,
    RuntimeConfig, Task, TaskTerminal, WakeDecision, WakeReason, WakeReasons, WorkerState,
    current_par_map_default, current_task_id, current_worker_index, live_stack_count,
    rt_cancel_is_requested, rt_poll_check, rt_runtime_main, rt_scoped_mask_set, rt_sleep_ms,
    rt_yield_now, sleep_current_task, spawn_current, yield_current_task,
};

/// Serializes tests that rely on process-wide `DEFAULT_RUNTIME` or `par_map_default`.
fn test_serial_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

// ---------------------------------------------------------------------------
// 1. Single-worker nested-frame park/resume + full AArch64 register check
// ---------------------------------------------------------------------------

#[cfg(all(any(target_os = "macos", target_os = "linux"), target_arch = "aarch64"))]
#[inline(never)]
fn verify_callee_saved_across_closure<F: FnOnce()>(f: F) {
    // Load recognizable patterns into x19..=x28 and d8..=d15 via a dedicated Rust helper
    // that spills/preserves callee-saved registers across an opaque function call `f`.
    #[inline(never)]
    extern "C" fn tramp(ctx: *mut c_void, cb: extern "C" fn(*mut c_void)) {
        cb(ctx);
    }

    extern "C" fn call_boxed<F: FnOnce()>(ctx: *mut c_void) {
        // SAFETY: `ctx` points to a `Option<F>` on the caller's stack for the duration of this call.
        let opt = unsafe { &mut *ctx.cast::<Option<F>>() };
        if let Some(func) = opt.take() {
            func();
        }
    }

    let mut slot = Some(f);
    let ctx = (&mut slot as *mut Option<F>).cast::<c_void>();
    let cb: extern "C" fn(*mut c_void) = call_boxed::<F>;

    let expected_x: [u64; 10] = [
        0x1111_0001_AAAA_0019,
        0x2222_0002_BBBB_0020,
        0x3333_0003_CCCC_0021,
        0x4444_0004_DDDD_0022,
        0x5555_0005_EEEE_0023,
        0x6666_0006_FFFF_0024,
        0x7777_0007_1234_0025,
        0x8888_0008_5678_0026,
        0x9999_0009_9ABC_0027,
        0xAAAA_000A_DEF0_0028,
    ];
    let expected_d: [u64; 8] = [
        0x4009_21FB_5444_2D18, // pi
        0x4005_BF0A_8B14_5769, // e
        0x3FF6_A09E_667F_3BCD, // sqrt(2)
        0x4024_0000_0000_0000, // 10.0
        0xC059_0000_0000_0000, // -100.0
        0x408F_4000_0000_0000, // 1000.0
        0x3FE0_0000_0000_0000, // 0.5
        0x412E_8480_0000_0000, // 1_000_000.0
    ];
    let mut observed_x = [0u64; 10];
    let mut observed_d = [0u64; 8];

    // SAFETY: Saves the caller's original `x19..=x28` and `d8..=d15` on the 16-byte aligned
    // stack, loads known canary values using explicit caller-saved pointer registers
    // (`x9..=x15`, never overlapping `x19..=x28`), calls `tramp(ctx, cb)` which
    // context-switches away and later resumes, stores the observed post-resume register
    // values into `observed_*`, and restores the caller's original registers before returning.
    unsafe {
        core::arch::asm!(
            // Save original callee-saved registers (18 * 8 = 144 bytes, aligned to 16 bytes)
            "sub sp, sp, #144",
            "stp x19, x20, [sp, #0]",
            "stp x21, x22, [sp, #16]",
            "stp x23, x24, [sp, #32]",
            "stp x25, x26, [sp, #48]",
            "stp x27, x28, [sp, #64]",
            "stp d8,  d9,  [sp, #80]",
            "stp d10, d11, [sp, #96]",
            "stp d12, d13, [sp, #112]",
            "stp d14, d15, [sp, #128]",
            // Keep pointers to observed arrays on stack across the call (32 bytes, 16-byte aligned)
            "sub sp, sp, #32",
            "stp x11, x12, [sp, #0]",
            // Load canary values into x19..=x28 and d8..=d15 using x9 (exp_x) and x10 (exp_d)
            "ldp x19, x20, [x9, #0]",
            "ldp x21, x22, [x9, #16]",
            "ldp x23, x24, [x9, #32]",
            "ldp x25, x26, [x9, #48]",
            "ldp x27, x28, [x9, #64]",
            "ldp d8,  d9,  [x10, #0]",
            "ldp d10, d11, [x10, #16]",
            "ldp d12, d13, [x10, #32]",
            "ldp d14, d15, [x10, #48]",
            // Call tramp(ctx=x13, cb=x14) via x15
            "mov x0, x13",
            "mov x1, x14",
            "blr x15",
            // Store observed x19..=x28 and d8..=d15 after resume
            "ldp x9, x10, [sp, #0]",
            "add sp, sp, #32",
            "stp x19, x20, [x9, #0]",
            "stp x21, x22, [x9, #16]",
            "stp x23, x24, [x9, #32]",
            "stp x25, x26, [x9, #48]",
            "stp x27, x28, [x9, #64]",
            "stp d8,  d9,  [x10, #0]",
            "stp d10, d11, [x10, #16]",
            "stp d12, d13, [x10, #32]",
            "stp d14, d15, [x10, #48]",
            // Restore original callee-saved registers
            "ldp x19, x20, [sp, #0]",
            "ldp x21, x22, [sp, #16]",
            "ldp x23, x24, [sp, #32]",
            "ldp x25, x26, [sp, #48]",
            "ldp x27, x28, [sp, #64]",
            "ldp d8,  d9,  [sp, #80]",
            "ldp d10, d11, [sp, #96]",
            "ldp d12, d13, [sp, #112]",
            "ldp d14, d15, [sp, #128]",
            "add sp, sp, #144",
            inout("x9") expected_x.as_ptr() => _,
            inout("x10") expected_d.as_ptr() => _,
            inout("x11") observed_x.as_mut_ptr() => _,
            inout("x12") observed_d.as_mut_ptr() => _,
            inout("x13") ctx => _,
            inout("x14") cb => _,
            inout("x15") (tramp as *const ()) => _,
            // Declare remaining caller-saved clobbers
            out("x0") _, out("x1") _, out("x2") _, out("x3") _,
            out("x4") _, out("x5") _, out("x6") _, out("x7") _,
            out("x8") _, out("x16") _, out("x17") _, out("x30") _,
            lateout("v0") _, lateout("v1") _, lateout("v2") _, lateout("v3") _,
            lateout("v4") _, lateout("v5") _, lateout("v6") _, lateout("v7") _,
            lateout("v16") _, lateout("v17") _, lateout("v18") _, lateout("v19") _,
            lateout("v20") _, lateout("v21") _, lateout("v22") _, lateout("v23") _,
            lateout("v24") _, lateout("v25") _, lateout("v26") _, lateout("v27") _,
            lateout("v28") _, lateout("v29") _, lateout("v30") _, lateout("v31") _,
        );
    }

    assert_eq!(
        observed_x, expected_x,
        "x19..=x28 must be preserved across park/resume"
    );
    assert_eq!(
        observed_d, expected_d,
        "d8..=d15 must be preserved across park/resume"
    );
}

#[inline(never)]
fn nested_reader_frame_2(sock: &Socket, salt: u64) -> (u8, u64) {
    let local_before = salt.wrapping_mul(17).wrapping_add(3);
    #[cfg(target_arch = "aarch64")]
    let byte_out = {
        let mut value = 0u8;
        verify_callee_saved_across_closure(|| {
            value = sock.read_byte().expect("nested socket read");
        });
        value
    };
    #[cfg(target_arch = "x86_64")]
    let byte_out = sock.read_byte().expect("nested socket read");
    (byte_out, local_before)
}

#[inline(never)]
fn nested_reader_frame_1(sock: &Socket, seed: u64) -> (u8, u64, usize) {
    let w_before = current_worker_index().expect("on worker");
    let (byte, computed) = nested_reader_frame_2(sock, seed + 5);
    let w_after = current_worker_index().expect("on worker");
    assert_eq!(
        w_before, w_after,
        "task must stay pinned to its single worker"
    );
    (byte, computed + seed, w_after)
}

#[test]
fn single_worker_nested_park_resume_preserves_aarch64_registers_and_locals() {
    let _guard = test_serial_lock();
    let rt = Runtime::with_config(RuntimeConfig {
        worker_permits: 1,
        max_spare_workers: 0,
        ..RuntimeConfig::default()
    })
    .expect("boot 1-worker runtime");

    let (sock_a, sock_b) = Socket::pair().expect("socketpair");
    let result = Arc::new(Mutex::new(None));
    let result_a = Arc::clone(&result);
    let order = Arc::new(Mutex::new(Vec::new()));
    let order_a = Arc::clone(&order);
    let order_b = Arc::clone(&order);

    // Task A parks inside nested calls on worker 0.
    let ha = rt
        .spawn(move || {
            order_a.lock().unwrap().push("A-enter");
            let (byte, val, worker_idx) = nested_reader_frame_1(&sock_a, 10);
            order_a.lock().unwrap().push("A-resumed");
            *result_a.lock().unwrap() = Some((byte, val, worker_idx));
        })
        .expect("spawn A");

    // Task B runs on the exact same single worker 0, writes 42, and finishes.
    let hb = rt
        .spawn(move || {
            // Yield once to encourage A to park on the socket first.
            yield_current_task();
            order_b.lock().unwrap().push("B-write");
            assert_eq!(current_worker_index(), Some(0));
            sock_b.write_all(&[42]).expect("write 42");
            order_b.lock().unwrap().push("B-done");
        })
        .expect("spawn B");

    assert_eq!(ha.join_blocking(), TaskTerminal::Completed);
    assert_eq!(hb.join_blocking(), TaskTerminal::Completed);
    assert_eq!(ha.terminal_count(), 1);
    assert_eq!(hb.terminal_count(), 1);

    let (byte, val, worker_idx) = result.lock().unwrap().expect("result written");
    assert_eq!(byte, 42);
    assert_eq!(val, (15u64 * 17 + 3) + 10);
    assert_eq!(worker_idx, 0);

    rt.wait_idle();
    let stats = rt.shutdown_with_stats();
    assert_eq!(stats.available_permits, 1);
    assert_eq!(stats.in_use_permits, 0);
    assert_eq!(
        live_stack_count(),
        0,
        "all task and worker guarded stacks must be reclaimed on shutdown"
    );
}

// ---------------------------------------------------------------------------
// 2. Multi-worker barrier & hundreds of green threads across 2+ workers
// ---------------------------------------------------------------------------

#[test]
fn multi_worker_barrier_and_hundreds_of_tasks_with_single_terminal_outcome() {
    let _guard = test_serial_lock();
    let rt = Runtime::with_config(RuntimeConfig {
        worker_permits: 2,
        max_spare_workers: 2,
        ..RuntimeConfig::default()
    })
    .expect("boot 2-worker runtime");

    // Part A: Explicit OS-thread barrier requiring BOTH workers to run concurrently!
    let barrier = Arc::new(Barrier::new(2));
    let worker_ids = Arc::new(Mutex::new(HashSet::new()));
    let mut b_handles = Vec::new();
    for _ in 0..2 {
        let b = Arc::clone(&barrier);
        let ids = Arc::clone(&worker_ids);
        b_handles.push(
            rt.spawn(move || {
                let w = current_worker_index().expect("on worker");
                ids.lock().unwrap().insert(w);
                b.wait();
            })
            .expect("spawn barrier task"),
        );
    }
    for h in b_handles {
        assert_eq!(h.join_blocking(), TaskTerminal::Completed);
        assert_eq!(h.terminal_count(), 1);
    }
    assert_eq!(
        worker_ids.lock().unwrap().len(),
        2,
        "both OS workers must run concurrently to pass the barrier"
    );

    // Part B: 256 green threads across 2 workers verifying yields, pinning, and single completion.
    const TASK_COUNT: usize = 256;
    let completed = Arc::new(AtomicUsize::new(0));
    let mut handles = Vec::with_capacity(TASK_COUNT);
    for i in 0..TASK_COUNT {
        let done = Arc::clone(&completed);
        handles.push(
            rt.spawn(move || {
                let start_worker = current_worker_index().expect("worker idx");
                let tid = current_task_id().expect("task id");
                for _ in 0..3 {
                    yield_current_task();
                    assert_eq!(
                        current_worker_index(),
                        Some(start_worker),
                        "suspended stack must remain pinned to its original worker"
                    );
                    assert_eq!(current_task_id(), Some(tid));
                }
                if i % 16 == 0 {
                    assert!(sleep_current_task(Duration::from_millis(1)));
                    assert_eq!(current_worker_index(), Some(start_worker));
                }
                done.fetch_add(1, Ordering::AcqRel);
            })
            .expect("spawn task"),
        );
    }

    for h in handles {
        assert_eq!(h.join_blocking(), TaskTerminal::Completed);
        assert_eq!(h.terminal_count(), 1);
    }
    assert_eq!(completed.load(Ordering::Acquire), TASK_COUNT);

    // Part C: Panic inside a green thread is caught before switching back; worker stays healthy!
    let panicked = rt
        .spawn(|| {
            panic!("intentional green thread panic");
        })
        .expect("spawn panicking task");
    assert!(matches!(
        panicked.join_blocking(),
        TaskTerminal::Panicked(ref m) if m.contains("intentional green thread panic")
    ));
    let survivor = rt.spawn(|| {}).expect("spawn survivor");
    assert_eq!(survivor.join_blocking(), TaskTerminal::Completed);

    rt.wait_idle();
    let stats = rt.permit_stats();
    assert_eq!(
        stats.available_permits + stats.in_use_permits,
        stats.total_permits
    );
    rt.shutdown();
}

// ---------------------------------------------------------------------------
// 3. FakePoller race matrix (`guide/src/green-threads.md`)
// ---------------------------------------------------------------------------

// SAFETY: Placeholder `TaskEntryFn` for `FakePoller` tests that never context-switch into the task.
unsafe extern "C" fn dummy_never_invoked(_arg: *mut c_void) -> ! {
    unreachable!("FakePoller unit tests drive ParkStateMachine directly without switching")
}

#[test]
fn fake_poller_race_matrix_before_during_after_park_duplicates_and_fd_reuse() {
    let poller = FakePoller::new();
    let enqueued = Arc::new(AtomicUsize::new(0));
    let enq_cb: EnqueueCallback = {
        let c = Arc::clone(&enqueued);
        Arc::new(move |_t: Arc<Task>| {
            c.fetch_add(1, Ordering::AcqRel);
        })
    };

    let make_running_task = || {
        let t = Task::new(Box::new(|| {}), dummy_never_invoked).expect("task");
        t.park.claim_runnable().expect("Runnable -> Running");
        t
    };

    // Case 1: Readiness injected BEFORE registration -> latched & delivered on arm_waiter.
    let tok1 = poller.register_fd(10);
    assert_eq!(
        poller.inject_event(tok1, PollDirection::Read, WakeReason::Ready),
        WakeDecision::RecordedPending
    );
    let t1 = make_running_task();
    let g1 = t1.park.prepare_wait();
    let imm = poller
        .arm_waiter(
            tok1,
            PollDirection::Read,
            Arc::clone(&t1),
            g1,
            Arc::clone(&enq_cb),
        )
        .expect("arm");
    assert_eq!(imm, Some(WakeDecision::RecordedPending));
    assert_eq!(enqueued.load(Ordering::Acquire), 0);
    // Scheduler commits park after switch -> sees pending_wake and enqueues immediately once!
    assert_eq!(t1.park.commit_park_after_switch(g1), ParkCommit::EnqueueNow);
    t1.park.claim_runnable().unwrap();
    let o1 = t1.park.retire_after_resume(g1);
    assert!(o1.reasons.contains(WakeReasons::READY));

    // Case 2: Readiness DURING Parking(gen), plus duplicate wake -> stays off queue until commit!
    let t2 = make_running_task();
    let g2 = t2.park.prepare_wait();
    assert_eq!(
        poller
            .arm_waiter(
                tok1,
                PollDirection::Read,
                Arc::clone(&t2),
                g2,
                Arc::clone(&enq_cb)
            )
            .unwrap(),
        None
    );
    assert_eq!(
        poller.inject_event(tok1, PollDirection::Read, WakeReason::Ready),
        WakeDecision::RecordedPending
    );
    // Duplicate wake directly on ParkStateMachine while Parking: still RecordedPending.
    assert_eq!(
        t2.park.wake(g2, WakeReason::Ready),
        WakeDecision::RecordedPending
    );
    assert_eq!(enqueued.load(Ordering::Acquire), 0);
    assert_eq!(t2.park.commit_park_after_switch(g2), ParkCommit::EnqueueNow);
    t2.park.claim_runnable().unwrap();
    let o2 = t2.park.retire_after_resume(g2);
    assert!(o2.reasons.contains(WakeReasons::READY));

    // Case 3: Readiness AFTER Parked(gen) -> EnqueueOnce, duplicate ignored!
    let t3 = make_running_task();
    let g3 = t3.park.prepare_wait();
    poller
        .arm_waiter(
            tok1,
            PollDirection::Write,
            Arc::clone(&t3),
            g3,
            Arc::clone(&enq_cb),
        )
        .unwrap();
    assert_eq!(t3.park.commit_park_after_switch(g3), ParkCommit::Parked);
    let before_enq = enqueued.load(Ordering::Acquire);
    assert_eq!(
        poller.inject_event(tok1, PollDirection::Write, WakeReason::Ready),
        WakeDecision::EnqueueOnce
    );
    assert_eq!(enqueued.load(Ordering::Acquire), before_enq + 1);
    // Duplicate wake while Runnable does NOT enqueue again.
    assert_eq!(
        t3.park.wake(g3, WakeReason::Ready),
        WakeDecision::RecordedPending
    );
    assert_eq!(enqueued.load(Ordering::Acquire), before_enq + 1);
    t3.park.claim_runnable().unwrap();
    let _ = t3.park.retire_after_resume(g3);

    // Case 4: Close wakes BOTH read and write waiters with Closed, bumps open_gen,
    // and FD reuse on the SAME slot index + SAME fd number discards stale old token!
    let tr = make_running_task();
    let gr = tr.park.prepare_wait();
    let tw = make_running_task();
    let gw = tw.park.prepare_wait();
    poller
        .arm_waiter(
            tok1,
            PollDirection::Read,
            Arc::clone(&tr),
            gr,
            Arc::clone(&enq_cb),
        )
        .unwrap();
    poller
        .arm_waiter(
            tok1,
            PollDirection::Write,
            Arc::clone(&tw),
            gw,
            Arc::clone(&enq_cb),
        )
        .unwrap();
    assert_eq!(tr.park.commit_park_after_switch(gr), ParkCommit::Parked);
    assert_eq!(tw.park.commit_park_after_switch(gw), ParkCommit::Parked);
    assert!(poller.inject_close(tok1));
    assert_eq!(tr.park.state(), ParkState::Runnable);
    assert_eq!(tw.park.state(), ParkState::Runnable);
    tr.park.claim_runnable().unwrap();
    tw.park.claim_runnable().unwrap();
    assert!(
        tr.park
            .retire_after_resume(gr)
            .reasons
            .contains(WakeReasons::CLOSED)
    );
    assert!(
        tw.park
            .retire_after_resume(gw)
            .reasons
            .contains(WakeReasons::CLOSED)
    );

    // Reuse exact same FD number (10) -> reuses slot_index with a NEW open_gen!
    let tok2 = poller.register_fd(10);
    assert_eq!(tok2.slot_index, tok1.slot_index);
    assert_ne!(tok2.open_gen, tok1.open_gen);

    let t_new = make_running_task();
    let g_new = t_new.park.prepare_wait();
    poller
        .arm_waiter(
            tok2,
            PollDirection::Read,
            Arc::clone(&t_new),
            g_new,
            Arc::clone(&enq_cb),
        )
        .unwrap();
    assert_eq!(
        t_new.park.commit_park_after_switch(g_new),
        ParkCommit::Parked
    );

    // Stale event targeting `tok1` MUST be ignored and leave `t_new` parked!
    let stale_before = poller.ignored_stale_events();
    assert_eq!(
        poller.inject_event(tok1, PollDirection::Read, WakeReason::Ready),
        WakeDecision::IgnoredStale
    );
    assert_eq!(poller.ignored_stale_events(), stale_before + 1);
    assert_eq!(t_new.park.state(), ParkState::Parked { generation: g_new });

    // Valid event targeting `tok2` wakes `t_new`.
    assert_eq!(
        poller.inject_event(tok2, PollDirection::Read, WakeReason::Ready),
        WakeDecision::EnqueueOnce
    );
    assert_eq!(poller.active_waiter_count(), 0);

    // Case 5: Committed grant + simultaneous cancellation in BOTH orders preserve BOTH facts
    // while enqueuing the task at most once!
    let t_grant_first = make_running_task();
    let gg1 = t_grant_first.park.prepare_wait();
    assert_eq!(
        t_grant_first.park.commit_park_after_switch(gg1),
        ParkCommit::Parked
    );
    let base_enq = t_grant_first.park.total_enqueues();
    assert_eq!(
        t_grant_first
            .park
            .wake(gg1, WakeReason::Grant { payload: 0xCAFE }),
        WakeDecision::EnqueueOnce
    );
    assert_eq!(
        t_grant_first.park.request_cancel(123),
        WakeDecision::RecordedPending
    );
    assert_eq!(t_grant_first.park.total_enqueues(), base_enq + 1);
    t_grant_first.park.claim_runnable().unwrap();
    let og1 = t_grant_first.park.retire_after_resume(gg1);
    assert_eq!(og1.committed_grant, Some(0xCAFE));
    assert!(og1.cancel_requested);
    assert_eq!(og1.targeted_cancel_scope, 123);

    let t_cancel_first = make_running_task();
    let gg2 = t_cancel_first.park.prepare_wait();
    assert_eq!(
        t_cancel_first.park.commit_park_after_switch(gg2),
        ParkCommit::Parked
    );
    let base_enq2 = t_cancel_first.park.total_enqueues();
    assert_eq!(
        t_cancel_first.park.request_cancel(456),
        WakeDecision::EnqueueOnce
    );
    assert_eq!(
        t_cancel_first
            .park
            .wake(gg2, WakeReason::Grant { payload: 0xBEEF }),
        WakeDecision::RecordedPending
    );
    assert_eq!(t_cancel_first.park.total_enqueues(), base_enq2 + 1);
    t_cancel_first.park.claim_runnable().unwrap();
    let og2 = t_cancel_first.park.retire_after_resume(gg2);
    assert_eq!(og2.committed_grant, Some(0xBEEF));
    assert!(og2.cancel_requested);
    assert_eq!(og2.targeted_cancel_scope, 456);
}

// ---------------------------------------------------------------------------
// 4. `sysmon` blocked-foreign-call recovery, permit conservation & fairness
// ---------------------------------------------------------------------------

struct ForeignGate {
    entered: Mutex<bool>,
    entered_cv: Condvar,
    release: Mutex<bool>,
    release_cv: Condvar,
}

impl ForeignGate {
    fn new() -> Self {
        Self {
            entered: Mutex::new(false),
            entered_cv: Condvar::new(),
            release: Mutex::new(false),
            release_cv: Condvar::new(),
        }
    }

    fn wait_until_entered(&self) {
        let mut g = self.entered.lock().unwrap();
        while !*g {
            g = self.entered_cv.wait(g).unwrap();
        }
    }

    fn release_foreign(&self) {
        let mut r = self.release.lock().unwrap();
        *r = true;
        self.release_cv.notify_all();
    }
}

// SAFETY: Test foreign fixture; `arg` must point to a live `ForeignGate` until return.
unsafe extern "C" fn blocking_foreign_fixture(arg: *mut c_void) -> i32 {
    // SAFETY: Caller passes a valid `*const ForeignGate` kept alive until after return.
    let gate = unsafe { &*arg.cast::<ForeignGate>() };
    {
        let mut e = gate.entered.lock().unwrap();
        *e = true;
        gate.entered_cv.notify_all();
    }
    let mut r = gate.release.lock().unwrap();
    while !*r {
        r = gate.release_cv.wait(r).unwrap();
    }
    42
}

#[test]
fn sysmon_blocked_foreign_call_hands_off_permit_and_progresses_backlog_timer_and_socket() {
    let _guard = test_serial_lock();

    // Only 1 execution permit, up to 2 spare workers, fast 10ms handoff threshold!
    let rt = Runtime::with_config(RuntimeConfig {
        worker_permits: 1,
        max_spare_workers: 2,
        fairness_quantum: Duration::from_millis(10),
        foreign_handoff_threshold: Duration::from_millis(10),
        sysmon_tick: Duration::from_millis(2),
        ..RuntimeConfig::default()
    })
    .expect("boot runtime");

    let gate = Arc::new(ForeignGate::new());
    let gate_for_task = Arc::clone(&gate);

    let backlog_done = Arc::new(AtomicUsize::new(0));
    let timer_done = Arc::new(AtomicBool::new(false));
    let socket_reply = Arc::new(AtomicI32::new(0));

    let listener = Listener::bind_ipv4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
        .expect("bind loopback listener");
    let port = listener.local_port();

    let backlog_done_clone = Arc::clone(&backlog_done);
    let timer_done_clone = Arc::clone(&timer_done);
    let socket_reply_clone = Arc::clone(&socket_reply);

    // Root task on Worker 0 enqueues a local stealable backlog, timer task, and kqueue
    // socket task into Worker 0's local stealable lane, then enters the blocked C fixture!
    let foreign_handle = rt
        .spawn(move || {
            for _ in 0..8 {
                let c = Arc::clone(&backlog_done_clone);
                let _ = spawn_current(move || {
                    c.fetch_add(1, Ordering::AcqRel);
                });
            }

            let td = Arc::clone(&timer_done_clone);
            let _ = spawn_current(move || {
                assert!(sleep_current_task(Duration::from_millis(5)));
                td.store(true, Ordering::Release);
            });

            let sr = Arc::clone(&socket_reply_clone);
            let _ = spawn_current(move || {
                let server = listener;
                let _ = spawn_current(move || {
                    let conn = server.accept().expect("accept");
                    let b = conn.read_byte().expect("read ping");
                    conn.write_all(&[b + 1]).expect("write pong");
                });
                let client = Socket::connect_ipv4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port))
                    .expect("connect");
                client.write_all(&[41]).expect("send 41");
                let resp = client.read_byte().expect("recv 42");
                sr.store(resp as i32, Ordering::Release);
            });

            // Now block Worker 0 inside direct native code!
            let gate_ptr = Arc::as_ptr(&gate_for_task) as *mut c_void;
            // SAFETY: `gate_for_task` is heap-owned via `Arc` and stays alive across the call.
            let outcome = unsafe { call_direct(blocking_foreign_fixture, gate_ptr) };
            assert_eq!(outcome.status, 42);
        })
        .expect("spawn foreign task");

    // Wait until Worker 0 is actually stuck inside C.
    gate.wait_until_entered();

    // BEFORE releasing C: verify stolen local backlog, kqueue timer, and kqueue socket ALL finish!
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if backlog_done.load(Ordering::Acquire) == 8
            && timer_done.load(Ordering::Acquire)
            && socket_reply.load(Ordering::Acquire) == 42
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }

    assert_eq!(
        backlog_done.load(Ordering::Acquire),
        8,
        "local stealable backlog must complete BEFORE foreign call returns"
    );
    assert!(
        timer_done.load(Ordering::Acquire),
        "kqueue timer must fire BEFORE foreign call returns"
    );
    assert_eq!(
        socket_reply.load(Ordering::Acquire),
        42,
        "kqueue TCP socket exchange must complete BEFORE foreign call returns"
    );

    // Check sysmon diagnostics & permit conservation while Worker 0 is still HandedOff!
    let dump = rt.dump();
    assert!(
        dump.permits.handoff_count >= 1,
        "expected at least one sysmon handoff"
    );
    assert_eq!(
        dump.permits.available_permits + dump.permits.in_use_permits,
        dump.permits.total_permits
    );
    assert!(
        dump.workers
            .iter()
            .any(|w| matches!(w.state, WorkerState::HandedOff { .. })),
        "blocked worker must be recorded in HandedOff state"
    );

    // Release the foreign call -> Worker 0 transitions HandedOff -> WaitingForPermit -> Running!
    gate.release_foreign();
    assert_eq!(foreign_handle.join_blocking(), TaskTerminal::Completed);
    rt.wait_idle();

    let final_stats = rt.permit_stats();
    assert_eq!(final_stats.total_permits, 1);
    assert_eq!(
        final_stats.available_permits + final_stats.in_use_permits,
        final_stats.total_permits
    );
    rt.shutdown();
}

// SAFETY: Test foreign fixture; `arg.addr()` encodes a millisecond sleep duration without dereferencing.
unsafe extern "C" fn timed_foreign_call(arg: *mut c_void) -> i32 {
    let sleep_ms = arg.addr() as u64;
    if sleep_ms > 0 {
        std::thread::sleep(Duration::from_millis(sleep_ms));
    }
    7
}

#[test]
fn sysmon_releasable_race_conserves_permits_and_respects_spare_worker_limit() {
    let _guard = test_serial_lock();

    // Test 1: Race quick return vs sysmon handoff across repeated direct foreign calls.
    let rt = Runtime::with_config(RuntimeConfig {
        worker_permits: 2,
        max_spare_workers: 2,
        foreign_handoff_threshold: Duration::from_millis(4),
        sysmon_tick: Duration::from_millis(1),
        ..RuntimeConfig::default()
    })
    .expect("boot runtime");

    let mut handles = Vec::new();
    for i in 0..12 {
        handles.push(
            rt.spawn(move || {
                for step in 0..4 {
                    let ms = if (i + step) % 2 == 0 { 1usize } else { 8usize };
                    // SAFETY: `timed_foreign_call` treats `arg.addr()` as a millisecond count.
                    let rc = unsafe {
                        rt_ffi_call(
                            Some(timed_foreign_call),
                            std::ptr::without_provenance_mut(ms),
                        )
                    };
                    assert_eq!(rc, 7);
                }
            })
            .expect("spawn race task"),
        );
    }
    for h in handles {
        assert_eq!(h.join_blocking(), TaskTerminal::Completed);
        assert_eq!(h.terminal_count(), 1);
    }
    rt.wait_idle();
    let mid_stats = rt.permit_stats();
    assert_eq!(mid_stats.total_permits, 2);
    assert_eq!(
        mid_stats.available_permits + mid_stats.in_use_permits,
        mid_stats.total_permits
    );
    let stats = rt.shutdown_with_stats();
    assert_eq!(stats.total_permits, 2);
    assert_eq!(stats.available_permits, 2);
    assert_eq!(stats.in_use_permits, 0);

    // Test 2: Spare-worker limit reached (`max_spare_workers = 0`) still conserves permits
    // and never exceeds `worker_permits + max_spare_workers` OS workers!
    let rt_capped = Runtime::with_config(RuntimeConfig {
        worker_permits: 1,
        max_spare_workers: 0,
        foreign_handoff_threshold: Duration::from_millis(4),
        sysmon_tick: Duration::from_millis(1),
        ..RuntimeConfig::default()
    })
    .expect("boot capped runtime");

    let h = rt_capped
        .spawn(|| {
            // SAFETY: Passes duration 15ms via pointer integer value.
            let out =
                unsafe { call_direct(timed_foreign_call, std::ptr::without_provenance_mut(15)) };
            assert_eq!(out.status, 7);
        })
        .expect("spawn capped foreign task");
    assert_eq!(h.join_blocking(), TaskTerminal::Completed);
    assert_eq!(rt_capped.worker_count(), 1);
    let cstats = rt_capped.shutdown_with_stats();
    assert_eq!(cstats.available_permits, 1);
    assert_eq!(cstats.in_use_permits, 0);

    // Test 3: Cancellation requested while caller is pinned in a handed-off foreign call
    // (`guide/src/green-threads.md` line 146) is observed cleanly after invariants & permit are restored!
    let rt_cancel = Runtime::with_config(RuntimeConfig {
        worker_permits: 1,
        max_spare_workers: 1,
        foreign_handoff_threshold: Duration::from_millis(5),
        sysmon_tick: Duration::from_millis(1),
        ..RuntimeConfig::default()
    })
    .expect("boot cancel-foreign runtime");
    let gate = Arc::new(ForeignGate::new());
    let gate_task = Arc::clone(&gate);
    let observed_cancelled = Arc::new(AtomicBool::new(false));
    let obs_clone = Arc::clone(&observed_cancelled);
    let h_pin = rt_cancel
        .spawn(move || {
            let ptr = Arc::as_ptr(&gate_task) as *mut c_void;
            // SAFETY: `gate_task` is heap-owned via `Arc` and stays live across the call.
            let out = unsafe { call_direct(blocking_foreign_fixture, ptr) };
            assert_eq!(out.status, 42);
            obs_clone.store(out.cancelled, Ordering::Release);
        })
        .expect("spawn pinned foreign task");
    gate.wait_until_entered();
    std::thread::sleep(Duration::from_millis(15)); // allow sysmon handoff
    rt_cancel.cancel(&h_pin, 88);
    gate.release_foreign();
    assert_eq!(h_pin.join_blocking(), TaskTerminal::Completed);
    assert!(
        observed_cancelled.load(Ordering::Acquire),
        "cancellation requested while pinned in foreign call must be observed upon return"
    );
    let rc_stats = rt_cancel.shutdown_with_stats();
    assert_eq!(rc_stats.available_permits, 1);
    assert_eq!(rc_stats.in_use_permits, 0);
}

#[test]
fn shutdown_during_handed_off_foreign_call_does_not_underflow_permits() {
    let _guard = test_serial_lock();

    // Regression test for permit pool underflow when `Runtime::shutdown()` begins while a
    // worker is `HandedOff` in foreign code and returns after shutdown sets `shutdown = true`.
    let rt = Runtime::with_config(RuntimeConfig {
        worker_permits: 1,
        max_spare_workers: 1,
        foreign_handoff_threshold: Duration::from_millis(4),
        sysmon_tick: Duration::from_millis(1),
        ..RuntimeConfig::default()
    })
    .expect("boot shutdown-handoff runtime");

    let gate = Arc::new(ForeignGate::new());
    let gate_task = Arc::clone(&gate);
    let _h = rt
        .spawn(move || {
            let ptr = Arc::as_ptr(&gate_task) as *mut c_void;
            // SAFETY: `gate_task` is heap-owned via `Arc` and stays live until after return.
            let out = unsafe { call_direct(blocking_foreign_fixture, ptr) };
            assert_eq!(out.status, 42);
        })
        .expect("spawn foreign task");

    gate.wait_until_entered();

    // Wait until `sysmon` has transitioned Worker 0 to `HandedOff`.
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        let dump = rt.dump();
        if dump.permits.handoff_count >= 1
            && dump
                .workers
                .iter()
                .any(|w| matches!(w.state, WorkerState::HandedOff { .. }))
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(rt.permit_stats().handoff_count >= 1);

    // Start shutdown on another OS thread BEFORE releasing the foreign call so `exit_worker_foreign`
    // observes `shutdown == true` and `acquire_fair` returns `false` (0 permits held).
    let shutdown_thread = std::thread::spawn(move || rt.shutdown_with_stats());
    std::thread::sleep(Duration::from_millis(15));
    gate.release_foreign();

    let final_stats = shutdown_thread
        .join()
        .expect("shutdown must not panic on permit underflow");
    assert_eq!(final_stats.total_permits, 1);
    assert_eq!(final_stats.available_permits, 1);
    assert_eq!(final_stats.in_use_permits, 0);
}

#[test]
fn concurrent_socket_close_vs_read_and_fd_reuse_stress() {
    let _guard = test_serial_lock();
    let rt = Runtime::with_config(RuntimeConfig {
        worker_permits: 2,
        ..RuntimeConfig::default()
    })
    .expect("boot socket race stress runtime");

    // Repeatedly race green-thread `read_byte` (arming kqueue) against concurrent `close()`
    // while immediately allocating fresh sockets that recycle the same OS FD numbers.
    for _ in 0..32 {
        let (sock, peer) = Socket::pair().expect("socketpair");
        let reader_sock = sock.clone();
        let closer_sock = sock.clone();

        let h_read = rt
            .spawn(move || {
                let res = reader_sock.read_byte();
                assert!(matches!(res, Ok(_) | Err(IoError::Closed)));
            })
            .expect("spawn reader");

        let h_close = rt
            .spawn(move || {
                yield_current_task();
                closer_sock.close();
            })
            .expect("spawn closer");

        // Immediately create and exercise another socket pair to provoke OS FD reuse.
        let (fresh_a, fresh_b) = Socket::pair().expect("fresh socketpair");
        fresh_b.write_all(&[7]).expect("write fresh");
        assert_eq!(fresh_a.read_byte(), Ok(7));

        assert_eq!(h_read.join_blocking(), TaskTerminal::Completed);
        assert_eq!(h_close.join_blocking(), TaskTerminal::Completed);
        assert_eq!(sock.native_close_count(), 1);

        fresh_a.close();
        fresh_b.close();
        peer.close();
    }

    rt.wait_idle();
    let stats = rt.shutdown_with_stats();
    assert_eq!(stats.available_permits, 2);
    assert_eq!(stats.in_use_permits, 0);
}

#[test]
fn yielding_parent_and_fresh_children_both_progress_on_one_worker() {
    let _guard = test_serial_lock();
    let rt = Runtime::with_config(RuntimeConfig {
        worker_permits: 1,
        max_spare_workers: 0,
        ..RuntimeConfig::default()
    })
    .expect("boot single worker");
    let observed = Arc::new(AtomicUsize::new(0));
    let snapshot = Arc::clone(&observed);
    let parent = rt
        .spawn(move || {
            let started = Arc::new(AtomicUsize::new(0));
            for _ in 0..24 {
                let n = Arc::clone(&started);
                spawn_current(move || {
                    n.fetch_add(1, Ordering::Release);
                })
                .expect("spawn local child");
            }
            // Count dispatches instead of using a deadline. An unfair scheduler
            // either never starts a child or drains every child before resuming us.
            for _ in 0..4 {
                yield_current_task();
            }
            snapshot.store(started.load(Ordering::Acquire), Ordering::Release);
        })
        .expect("spawn yielding parent");
    assert_eq!(parent.join_blocking(), TaskTerminal::Completed);
    rt.wait_idle();
    rt.shutdown();
    let count = observed.load(Ordering::Acquire);
    assert!((1..24).contains(&count), "started {count} of 24 children");
}

#[test]
fn poll_rechecks_cancellation_after_switching_to_a_sibling() {
    let _guard = test_serial_lock();
    let rt = Runtime::with_config(RuntimeConfig {
        worker_permits: 1,
        max_spare_workers: 0,
        ..RuntimeConfig::default()
    })
    .expect("boot single worker");
    let parent = rt
        .spawn(|| {
            let task = finch_rt::sched::current_task().expect("running parent");
            let target = Arc::clone(&task);
            spawn_current(move || {
                target.park.request_cancel(17);
            })
            .expect("spawn sibling");

            // Only a yielding poll can give this sibling a turn. Check
            // that very poll's return value, before doing another one.
            let poll = || {
                // SAFETY: null selects the task on this worker.
                unsafe { rt_poll_check(std::ptr::null_mut()) }
            };
            for _ in 0..4 {
                task.request_yield_for_epoch(task.dispatch_epoch());
                let status = poll();
                if task.park.is_cancel_sticky() {
                    assert_eq!(status, CallStatus::Cancel.as_u8());
                    assert!(task.park.consume_targeted_cancel(17));
                    assert_eq!(poll(), CallStatus::Ok.as_u8());
                    return;
                }
                assert_eq!(status, CallStatus::Ok.as_u8());
            }
            panic!("sibling never ran");
        })
        .expect("spawn parent");
    assert_eq!(parent.join_blocking(), TaskTerminal::Completed);
    rt.wait_idle();
    rt.shutdown();
}

#[test]
fn sysmon_fairness_flags_cpu_loop_to_yield_at_rt_poll_check() {
    let _guard = test_serial_lock();
    let rt = Runtime::with_config(RuntimeConfig {
        worker_permits: 1,
        max_spare_workers: 0,
        fairness_quantum: Duration::from_millis(5),
        sysmon_tick: Duration::from_millis(2),
        ..RuntimeConfig::default()
    })
    .expect("boot 1-worker fairness runtime");

    let peer_ran = Arc::new(AtomicBool::new(false));
    let peer_ran_for_hog = Arc::clone(&peer_ran);
    let peer_ran_for_peer = Arc::clone(&peer_ran);

    let hog = rt
        .spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(2);
            while !peer_ran_for_hog.load(Ordering::Acquire) && Instant::now() < deadline {
                // SAFETY: `rt_poll_check` accepts null task pointer (resolves current task via TLS).
                let status = unsafe { rt_poll_check(std::ptr::null_mut()) };
                assert_eq!(status, CallStatus::Ok.as_u8());
                std::hint::spin_loop();
            }
        })
        .expect("spawn hog");

    let peer = rt
        .spawn(move || {
            peer_ran_for_peer.store(true, Ordering::Release);
        })
        .expect("spawn peer");

    assert_eq!(hog.join_blocking(), TaskTerminal::Completed);
    assert_eq!(peer.join_blocking(), TaskTerminal::Completed);
    assert!(
        peer_ran.load(Ordering::Acquire),
        "sysmon fairness yield must allow peer to run on single worker"
    );
    rt.shutdown();
}

#[test]
fn joined_foreign_calls_keep_borrows_through_cancellation_and_queue_pressure() {
    let _guard = test_serial_lock();
    let rt = Runtime::with_config(RuntimeConfig {
        worker_permits: 1,
        blocking_pool_threads: 1,
        blocking_pool_queue: 1,
        ..RuntimeConfig::default()
    })
    .expect("boot runtime");

    struct Request {
        release: Arc<AtomicBool>,
        runs: AtomicUsize,
        output: AtomicI32,
    }

    // SAFETY: The test holds the request alive through runtime shutdown.
    unsafe extern "C" fn slow_reply(arg: *mut c_void) -> i32 {
        // SAFETY: One request per call. Only the atomic fields are shared.
        let request = unsafe { &*arg.cast::<Request>() };
        request.runs.fetch_add(1, Ordering::AcqRel);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !request.release.load(Ordering::Acquire) {
            if Instant::now() > deadline {
                return -1;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        request.output.store(42, Ordering::Release);
        0
    }

    // Cancel one running call, one queued call and one waiting for space.
    // Keep an extra reference to every record even if an assertion fails.
    let release = Arc::new(AtomicBool::new(false));
    let (tx, rx) = std::sync::mpsc::channel();
    let mut pending = Vec::new();
    for i in 0..3 {
        let request = Arc::new(Request {
            release: Arc::clone(&release),
            runs: AtomicUsize::new(0),
            output: AtomicI32::new(0),
        });
        let lent = Arc::clone(&request);
        let done = tx.clone();
        let h = rt
            .spawn(move || {
                let record = Arc::as_ptr(&lent).cast_mut().cast();
                // SAFETY: The Arc keeps the borrowed input and output fixed,
                // and the thunk accesses them through atomics only.
                let status = unsafe { rt_ffi_call_joined(Some(slow_reply), record) };
                let output = lent.output.load(Ordering::Acquire);
                // SAFETY: The runtime reads the current task. The pointer is unused.
                let cancelled = unsafe { rt_cancel_is_requested(core::ptr::null_mut()) };
                let _ = done.send((status, output, cancelled));
            })
            .expect("spawn caller");
        let until = Instant::now() + Duration::from_secs(5);
        while !matches!(h.task().park.state(), ParkState::Parked { .. })
            || (i == 0 && request.runs.load(Ordering::Acquire) == 0)
        {
            assert!(Instant::now() <= until, "caller {i} failed to park");
            std::thread::yield_now();
        }
        pending.push((h, request));
    }
    for (h, _) in &pending {
        rt.cancel(h, 55);
    }
    // A fresh task can still run on the only worker. None of the three
    // suspended tasks may hand its out-parameter to Finch before the join.
    let sentinel = rt.spawn(|| {}).expect("spawn sentinel");
    assert_eq!(sentinel.join_blocking(), TaskTerminal::Completed);
    let early = rx.try_recv();
    release.store(true, Ordering::Release);
    assert!(
        early.is_err(),
        "borrow returned before worker finished: {early:?}"
    );
    for _ in &pending {
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            (0, 42, true)
        );
    }
    for (h, request) in &pending {
        assert_eq!(h.join_blocking(), TaskTerminal::Completed);
        assert_eq!(request.runs.load(Ordering::Acquire), 1);
    }
    rt.shutdown();
}

#[test]
fn ffi_blocking_cancellation_retains_owned_args_until_native_completion_and_borrow_pins() {
    let _guard = test_serial_lock();

    // Verify FfiBorrowGuard pins/unpins `BufferHeader::foreign_borrows`.
    static BUF_DESC: TypeDesc = TypeDesc {
        type_id: 99,
        size: 64,
        align: 8,
        payload_offset: 40,
        flags: TypeFlags::SHAREABLE,
        drop_hook: None,
        destroy_fields: None,
        visit_strong: None,
        promote_children: None,
    };
    let buf = BufferHeader::new_local(&BUF_DESC, 4, 8);
    assert!(buf.is_uniquely_owned());
    {
        let _pin = FfiBorrowGuard::borrow(&buf);
        assert!(!buf.is_uniquely_owned());
    }
    assert!(buf.is_uniquely_owned());

    // Verify `call_blocking_owned` retains owned inputs until native completion when cancelled.
    let rt = Runtime::with_config(RuntimeConfig {
        worker_permits: 2,
        blocking_pool_threads: 2,
        ..RuntimeConfig::default()
    })
    .expect("boot runtime");

    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let dropped_count = Arc::new(AtomicUsize::new(0));
    let observed_err = Arc::new(Mutex::new(None));

    struct OwnedArg(Arc<AtomicUsize>);
    impl Drop for OwnedArg {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::AcqRel);
        }
    }

    let e_clone = Arc::clone(&entered);
    let r_clone = Arc::clone(&release);
    let d_clone = Arc::clone(&dropped_count);
    let obs_clone = Arc::clone(&observed_err);

    let h = rt
        .spawn(move || {
            let owned = OwnedArg(d_clone);
            let res = call_blocking_owned(move || {
                let _keep_alive = owned;
                e_clone.wait();
                r_clone.wait();
                123i32
            });
            *obs_clone.lock().unwrap() = Some(res);
        })
        .expect("spawn blocking caller");

    // Wait until the blocking pool worker is actively running with `owned`.
    entered.wait();
    // Cancel the green thread while the native blocking job is still running!
    rt.cancel(&h, 55);
    assert_eq!(h.join_blocking(), TaskTerminal::Completed);
    assert_eq!(
        *observed_err.lock().unwrap(),
        Some(Err(BlockingError::Cancelled))
    );
    // Crucial `guide/src/json-and-rust-interop.md#importing-rust-crates-via-finchtoml` invariant: owned argument MUST still be live until native finishes!
    assert_eq!(dropped_count.load(Ordering::Acquire), 0);

    // Let native job finish -> owned argument is dropped exactly once!
    release.wait();
    rt.shutdown();
    assert_eq!(dropped_count.load(Ordering::Acquire), 1);

    // Also smoke-test C ABI `rt_ffi_call_blocking`.
    // SAFETY: Test blocking thunk; `arg` must point to a live boxed `i32`.
    unsafe extern "C" fn add_ten(arg: *mut c_void) -> i32 {
        // SAFETY: `arg` points to a valid boxed `i32`.
        let val = unsafe { *arg.cast::<i32>() };
        val + 10
    }
    let rt2 = Runtime::with_config(RuntimeConfig {
        worker_permits: 1,
        ..RuntimeConfig::default()
    })
    .expect("boot runtime 2");
    let boxed_arg = Box::into_raw(Box::new(32i32)).cast::<c_void>();
    // SAFETY: `boxed_arg` is heap-allocated and freed after `rt_ffi_call_blocking` returns.
    let rc = unsafe { rt_ffi_call_blocking(Some(add_ten), boxed_arg) };
    // SAFETY: Reclaim `boxed_arg` after blocking call completion.
    unsafe {
        let _ = Box::from_raw(boxed_arg.cast::<i32>());
    }
    assert_eq!(rc, 42);
    rt2.shutdown();
}

// ---------------------------------------------------------------------------
// 5. `--finch-par-map-default=N` validation & C ABI scheduler entry points
// ---------------------------------------------------------------------------

static ENTRY_CALLS: AtomicUsize = AtomicUsize::new(0);

// SAFETY: Test `rt_runtime_main` entry point upholding C ABI without unwinding.
unsafe extern "C" fn sample_finch_main() -> i32 {
    ENTRY_CALLS.fetch_add(1, Ordering::AcqRel);
    // Exercise C ABI scheduler helpers from inside the root green thread.
    // SAFETY: C ABI helpers accept null task pointers and resolve current task from TLS.
    unsafe {
        assert!(!rt_cancel_is_requested(std::ptr::null_mut()));
        assert_eq!(rt_yield_now(std::ptr::null_mut()), CallStatus::Ok.as_u8());
        assert_eq!(rt_sleep_ms(std::ptr::null_mut(), 2), CallStatus::Ok.as_u8());
        assert_eq!(rt_scoped_mask_set(std::ptr::null_mut(), 1), 0);
        assert_eq!(rt_scoped_mask_set(std::ptr::null_mut(), 0), 1);
    }
    current_par_map_default() as i32
}

#[test]
fn rt_runtime_main_validates_par_map_flag_and_ignores_args_after_double_dash() {
    let _guard = test_serial_lock();

    // Helper building C argv from `&[&str]`.
    let run_main = |args: &[&str]| -> i32 {
        let cstrings: Vec<CString> = args.iter().map(|s| CString::new(*s).unwrap()).collect();
        let ptrs: Vec<*const libc::c_char> = cstrings.iter().map(|c| c.as_ptr()).collect();
        // SAFETY: `ptrs` holds `ptrs.len()` valid NUL-terminated C string pointers.
        unsafe {
            rt_runtime_main(
                ptrs.len() as i32,
                ptrs.as_ptr(),
                Some(sample_finch_main),
                1,
                17,
            )
        }
    };

    // Valid custom flag + untouched invalid-looking flag after `--`.
    let before = ENTRY_CALLS.load(Ordering::Acquire);
    let rc = run_main(&[
        "app",
        "--finch-par-map-default=4",
        "--",
        "--finch-par-map-default=0",
    ]);
    assert_eq!(rc, 4);
    assert_eq!(ENTRY_CALLS.load(Ordering::Acquire), before + 1);

    // Invalid flag (`<= 0`) MUST reject BEFORE calling `sample_finch_main`!
    let before_bad = ENTRY_CALLS.load(Ordering::Acquire);
    assert_ne!(run_main(&["app", "--finch-par-map-default=0"]), 0);
    assert_ne!(run_main(&["app", "--finch-par-map-default=-5"]), 0);
    assert_ne!(run_main(&["app", "--finch-par-map-default=notanumber"]), 0);
    assert_eq!(ENTRY_CALLS.load(Ordering::Acquire), before_bad);
}

// ---------------------------------------------------------------------------
// 6. Shared `Socket` & `Listener` dual-direction queues (`guide/src/structs-and-classes.md#classes-identity-and-mutable-state`)
// ---------------------------------------------------------------------------

#[test]
fn shared_socket_ping_pong_42_without_cross_direction_deadlock() {
    let _guard = test_serial_lock();
    let rt = Runtime::with_config(RuntimeConfig {
        worker_permits: 2,
        ..RuntimeConfig::default()
    })
    .expect("boot runtime");

    let listener =
        Listener::bind_ipv4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).expect("bind TCP listener");
    let port = listener.local_port();
    assert_ne!(port, 0);

    // Peer waits for "ping" BEFORE replying with byte 42 (`guide/src/files-and-networking.md#connecting-a-client-and-full-duplex-socket-sharing`).
    let peer = rt
        .spawn(move || {
            let conn = listener.accept().expect("accept");
            let mut req = [0u8; 4];
            let mut got = 0;
            while got < 4 {
                let n = conn.read(&mut req[got..]).expect("read ping");
                assert!(n > 0);
                got += n;
            }
            assert_eq!(&req, b"ping");
            conn.write_all(&[42]).expect("write 42");
            conn.close();
            listener.close();
        })
        .expect("spawn peer");

    let client_sock =
        Socket::connect_ipv4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)).expect("connect");
    let reader_alias = client_sock.clone();
    let writer_alias = client_sock.clone();

    let reader_parked_flag = Arc::new(AtomicBool::new(false));
    let rpf = Arc::clone(&reader_parked_flag);
    let reply = Arc::new(AtomicI32::new(-1));
    let reply_clone = Arc::clone(&reply);

    // Reader parks FIRST on `read_byte(reader_alias)` while writer sends `ping` concurrently!
    let read_task = rt
        .spawn(move || {
            rpf.store(true, Ordering::Release);
            let b = reader_alias.read_byte().expect("read reply 42");
            reply_clone.store(b as i32, Ordering::Release);
        })
        .expect("spawn reader");

    let write_task = rt
        .spawn(move || {
            while !reader_parked_flag.load(Ordering::Acquire) {
                yield_current_task();
            }
            // Give reader time to park on kqueue EVFILT_READ before writing.
            sleep_current_task(Duration::from_millis(10));
            writer_alias.write_all(b"ping").expect("write ping");
        })
        .expect("spawn writer");

    assert_eq!(read_task.join_blocking(), TaskTerminal::Completed);
    assert_eq!(write_task.join_blocking(), TaskTerminal::Completed);
    assert_eq!(peer.join_blocking(), TaskTerminal::Completed);
    assert_eq!(reply.load(Ordering::Acquire), 42);

    // Idempotent close closes native FD exactly once!
    client_sock.close();
    client_sock.close();
    assert_eq!(client_sock.native_close_count(), 1);
    assert_eq!(client_sock.read_byte(), Err(IoError::Closed));
    assert_eq!(client_sock.write(b"x"), Err(IoError::Closed));

    rt.shutdown();
}

#[test]
fn shared_socket_competing_one_byte_reads_and_cancelled_waiter_handoff() {
    let _guard = test_serial_lock();
    let rt = Runtime::with_config(RuntimeConfig {
        worker_permits: 2,
        ..RuntimeConfig::default()
    })
    .expect("boot runtime");

    // Part A: Two competing 1-byte reads receive one distinct byte each (`guide/src/structs-and-classes.md#classes-identity-and-mutable-state`).
    let (sock, peer) = Socket::pair().expect("socketpair");
    let s1 = sock.clone();
    let s2 = sock.clone();
    let r1 = Arc::new(Mutex::new(None));
    let r2 = Arc::new(Mutex::new(None));
    let r1c = Arc::clone(&r1);
    let r2c = Arc::clone(&r2);

    let h1 = rt
        .spawn(move || {
            *r1c.lock().unwrap() = Some(s1.read_byte());
        })
        .unwrap();
    let h2 = rt
        .spawn(move || {
            *r2c.lock().unwrap() = Some(s2.read_byte());
        })
        .unwrap();

    std::thread::sleep(Duration::from_millis(10));
    peer.write_all(&[11, 22]).expect("send two bytes");

    assert_eq!(h1.join_blocking(), TaskTerminal::Completed);
    assert_eq!(h2.join_blocking(), TaskTerminal::Completed);
    let mut got = vec![
        r1.lock().unwrap().unwrap().unwrap(),
        r2.lock().unwrap().unwrap().unwrap(),
    ];
    got.sort_unstable();
    assert_eq!(got, vec![11, 22]);

    // Part B: Cancel active reader -> queued reader receives turn and reads the byte!
    let s_active = sock.clone();
    let s_queued = sock.clone();
    let res_active = Arc::new(Mutex::new(None));
    let res_queued = Arc::new(Mutex::new(None));
    let rac = Arc::clone(&res_active);
    let rqc = Arc::clone(&res_queued);

    let h_active = rt
        .spawn(move || {
            *rac.lock().unwrap() = Some(s_active.read_byte());
        })
        .unwrap();
    std::thread::sleep(Duration::from_millis(10));

    let h_queued = rt
        .spawn(move || {
            *rqc.lock().unwrap() = Some(s_queued.read_byte());
        })
        .unwrap();
    std::thread::sleep(Duration::from_millis(10));

    // Cancel the first reader while it holds the read turn on kqueue!
    rt.cancel(&h_active, 0);
    assert_eq!(h_active.join_blocking(), TaskTerminal::Completed);
    assert_eq!(*res_active.lock().unwrap(), Some(Err(IoError::Cancelled)));

    // Now peer sends byte 99 -> second reader MUST receive it (turn handed off cleanly)!
    peer.write_all(&[99]).expect("send 99");
    assert_eq!(h_queued.join_blocking(), TaskTerminal::Completed);
    assert_eq!(*res_queued.lock().unwrap(), Some(Ok(99)));

    // Part B2: Cancel a middle queued waiter (3 readers: R1 active, R2 queued, R3 queued) ->
    // cancelling R2 removes ONLY R2; R1 and R3 both succeed!
    let (sa, sb, sc) = (sock.clone(), sock.clone(), sock.clone());
    let (o1, o2, o3) = (
        Arc::new(Mutex::new(None)),
        Arc::new(Mutex::new(None)),
        Arc::new(Mutex::new(None)),
    );
    let (o1c, o2c, o3c) = (Arc::clone(&o1), Arc::clone(&o2), Arc::clone(&o3));
    let hr1 = rt
        .spawn(move || *o1c.lock().unwrap() = Some(sa.read_byte()))
        .unwrap();
    std::thread::sleep(Duration::from_millis(8));
    let hr2 = rt
        .spawn(move || *o2c.lock().unwrap() = Some(sb.read_byte()))
        .unwrap();
    std::thread::sleep(Duration::from_millis(8));
    let hr3 = rt
        .spawn(move || *o3c.lock().unwrap() = Some(sc.read_byte()))
        .unwrap();
    std::thread::sleep(Duration::from_millis(8));

    rt.cancel(&hr2, 0);
    assert_eq!(hr2.join_blocking(), TaskTerminal::Completed);
    assert_eq!(*o2.lock().unwrap(), Some(Err(IoError::Cancelled)));

    peer.write_all(&[71, 72]).expect("send 71, 72");
    assert_eq!(hr1.join_blocking(), TaskTerminal::Completed);
    assert_eq!(hr3.join_blocking(), TaskTerminal::Completed);
    assert_eq!(*o1.lock().unwrap(), Some(Ok(71)));
    assert_eq!(*o3.lock().unwrap(), Some(Ok(72)));

    // Part C: Explicit close wakes parked reader with IoError::Closed!
    let s_wait = sock.clone();
    let res_closed = Arc::new(Mutex::new(None));
    let rcc = Arc::clone(&res_closed);
    let h_close = rt
        .spawn(move || {
            *rcc.lock().unwrap() = Some(s_wait.read_byte());
        })
        .unwrap();
    std::thread::sleep(Duration::from_millis(10));
    sock.close();
    assert_eq!(h_close.join_blocking(), TaskTerminal::Completed);
    assert_eq!(*res_closed.lock().unwrap(), Some(Err(IoError::Closed)));
    assert_eq!(sock.native_close_count(), 1);

    rt.shutdown();
}

// ---------------------------------------------------------------------------
// 7. `File` shared stream offset vs independent `FileReader` (`pread`) & pipe
// ---------------------------------------------------------------------------

#[test]
fn file_shared_offset_independent_pread_readers_close_invalidation_and_pipe_rejection() {
    let _guard = test_serial_lock();
    let rt = Runtime::with_config(RuntimeConfig {
        worker_permits: 2,
        ..RuntimeConfig::default()
    })
    .expect("boot runtime");

    let unique_path = std::env::temp_dir().join(format!(
        "finch_rt_file_test_{}_{}.txt",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    struct CleanupFile(std::path::PathBuf);
    impl Drop for CleanupFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let _cleanup = CleanupFile(unique_path.clone());
    let path = &unique_path;

    // Write 4 lines via `File` API.
    let wf =
        File::open(path, libc::O_RDWR | libc::O_CREAT | libc::O_TRUNC, 0o644).expect("create file");
    wf.write_all(b"line-one\nline-two\nline-three\nline-four\n")
        .expect("write lines");
    wf.close();
    assert_eq!(wf.native_close_count(), 1);

    // Open and verify shared stream offset across aliases (`guide/src/files-and-networking.md#reading-files-and-independent-readers`).
    let file = File::open(path, libc::O_RDONLY, 0).expect("open ro");
    let alias = file.clone();
    assert_eq!(alias.read_line().unwrap().as_deref(), Some("line-one"));

    // Create two independent readers AFTER advancing the file, with tiny 4-byte buffers
    // to cross read-ahead buffer boundaries (`guide/src/structs-and-classes.md#deterministic-final-cleanup-with-drop`).
    let mut reader_a = file.reader_with_capacity(4).expect("reader a");
    let mut reader_b = file.reader_with_capacity(4).expect("reader b");

    assert_eq!(reader_a.read_line().unwrap().as_deref(), Some("line-one"));
    assert_eq!(reader_b.read_line().unwrap().as_deref(), Some("line-one"));
    assert_eq!(reader_a.read_line().unwrap().as_deref(), Some("line-two"));
    // Advancing both readers MUST leave `file`'s original stream offset untouched (next is line-two)!
    assert_eq!(file.read_line().unwrap().as_deref(), Some("line-two"));
    assert_eq!(reader_b.read_line().unwrap().as_deref(), Some("line-two"));

    // Retain `reader_a` past dropping `alias`, then test explicit `file.close()` while
    // `reader_a` still has unread buffered bytes -> MUST report `IoError::Closed`!
    drop(alias);
    // Read 1 byte into `reader_a`'s 4-byte buffer so unread buffered bytes remain.
    let mut one = [0u8; 1];
    assert_eq!(reader_a.read(&mut one).unwrap(), 1);
    assert_eq!(one[0], b'l');

    file.close();
    file.close(); // Idempotent!
    assert_eq!(file.native_close_count(), 1);
    assert_eq!(file.read_line(), Err(IoError::Closed));
    assert_eq!(reader_a.read(&mut one), Err(IoError::Closed));
    assert_eq!(reader_a.read_line(), Err(IoError::Closed));
    assert_eq!(reader_b.read_line(), Err(IoError::Closed));

    // Pipe/FIFO MUST reject `reader()` and `pread()` with `IoError::Unsupported` BEFORE consuming input!
    let mut pipe_fds = [-1i32; 2];
    // SAFETY: `pipe_fds` is a valid 2-element `c_int` array.
    assert_eq!(unsafe { libc::pipe(pipe_fds.as_mut_ptr()) }, 0);
    // SAFETY: Both pipe ends are freshly created valid descriptors owned exclusively here.
    let pipe_read = unsafe { File::from_raw_fd(pipe_fds[0]) };
    // SAFETY: Write end of pipe owned exclusively here.
    let pipe_write = unsafe { File::from_raw_fd(pipe_fds[1]) };
    pipe_write.write_all(b"line\nabc").expect("write to pipe");
    pipe_write.close();

    assert!(matches!(pipe_read.reader(), Err(IoError::Unsupported)));
    let mut pbuf = [0u8; 3];
    assert_eq!(pipe_read.pread(0, &mut pbuf), Err(IoError::Unsupported));
    // Neither the failed positional reads nor read_line may consume the suffix.
    assert_eq!(pipe_read.read_line().unwrap().as_deref(), Some("line"));
    assert_eq!(pipe_read.read(&mut pbuf), Ok(3));
    assert_eq!(&pbuf, b"abc");
    assert_eq!(pipe_read.read_line(), Ok(None));
    pipe_read.close();

    rt.shutdown();
}

#[test]
fn native_file_operations_outlive_an_unrelated_blocking_pool() {
    let _guard = test_serial_lock();
    let rt = Runtime::with_config(RuntimeConfig {
        worker_permits: 1,
        blocking_pool_threads: 1,
        ..RuntimeConfig::default()
    })
    .unwrap();
    let path = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(path.path(), b"first\nsecond\n").unwrap();
    let file = File::open(path.path(), libc::O_RDONLY, 0).unwrap();
    assert_eq!(file.read_line().unwrap().as_deref(), Some("first"));

    let host = std::thread::current().id();
    assert_eq!(
        call_blocking_owned(|| std::thread::current().id()),
        Ok(host)
    );
    let (reply, check) = std::sync::mpsc::channel();
    let task = rt
        .spawn(move || {
            let worker = std::thread::current().id();
            let result = call_blocking_owned(move || {
                let outer = std::thread::current().id();
                let inner = call_blocking_owned(|| std::thread::current().id());
                (outer, inner)
            });
            reply.send((worker, result)).unwrap();
        })
        .unwrap();
    let (worker, result) = check.recv_timeout(Duration::from_secs(5)).unwrap();
    let (outer, inner) = result.unwrap();
    assert_ne!(worker, outer);
    assert_eq!(inner, Ok(outer));
    assert_eq!(task.join_blocking(), TaskTerminal::Completed);

    // Hold the installed runtime alive across the final phase of shutdown.
    // The host file is still open and never belonged to this pool.
    let pool = rt.blocking_pool();
    pool.shutdown();
    assert!(matches!(pool.submit(|| ()), Err(BlockingError::ShutDown)));
    assert_eq!(file.read_line().unwrap().as_deref(), Some("second"));
    assert_eq!(file.read_line().unwrap(), None);
    let another = File::open(path.path(), libc::O_RDONLY, 0).unwrap();
    assert_eq!(another.read_line().unwrap().as_deref(), Some("first"));
    rt.shutdown();
}

#[test]
fn file_queued_line_reads_respect_cancellation_and_explicit_close() {
    let _guard = test_serial_lock();
    let rt = Runtime::with_config(RuntimeConfig {
        worker_permits: 1,
        blocking_pool_threads: 1,
        ..RuntimeConfig::default()
    })
    .unwrap();
    let path = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(path.path(), b"first\nsecond\n").unwrap();
    let file = File::open(path.path(), libc::O_RDONLY, 0).unwrap();
    let alias = file.clone();
    let closing = File::open(path.path(), libc::O_RDONLY, 0).unwrap();

    // Hold the sole pool worker so cancellation always wins before dispatch.
    let (entered, ready) = std::sync::mpsc::channel();
    let (release, wait) = std::sync::mpsc::channel();
    let blocker = rt
        .spawn(move || {
            call_blocking_owned(move || {
                entered.send(()).unwrap();
                wait.recv_timeout(Duration::from_secs(10)).unwrap();
            })
            .unwrap();
        })
        .unwrap();
    ready.recv_timeout(Duration::from_secs(5)).unwrap();
    let queue = |file: File, expected| {
        let read = rt
            .spawn(move || assert_eq!(file.read_line(), Err(expected)))
            .unwrap();
        let until = Instant::now() + Duration::from_secs(5);
        while !matches!(read.task().park.state(), ParkState::Parked { .. }) {
            assert!(Instant::now() < until, "line reader failed to park");
            std::thread::yield_now();
        }
        read
    };
    let read = queue(file, IoError::Cancelled);
    let closed_read = queue(closing.clone(), IoError::Closed);
    closing.close();
    rt.cancel(&read, 55);
    assert_eq!(read.join_blocking(), TaskTerminal::Completed);
    release.send(()).unwrap();
    assert_eq!(blocker.join_blocking(), TaskTerminal::Completed);
    assert_eq!(closed_read.join_blocking(), TaskTerminal::Completed);
    assert_eq!(closing.native_close_count(), 1);
    assert_eq!(alias.read_line().unwrap().as_deref(), Some("first"));
    rt.shutdown();
}

#[test]
fn file_aliases_race_from_the_inherited_descriptor_position() {
    use std::io::{Read, Seek, Write};
    use std::os::fd::IntoRawFd;

    let _guard = test_serial_lock();
    let mut source = tempfile::tempfile().unwrap();
    source.write_all(b"skip:header\n").unwrap();
    for n in 0..128 {
        writeln!(source, "{n}").unwrap();
    }
    source.rewind().unwrap();
    source.read_exact(&mut [0; 5]).unwrap();
    let mut observer = source.try_clone().unwrap();
    // SAFETY: Ownership of this fd transfers to File. The observer owns a
    // separate descriptor and only queries the offset outside the race.
    let file = unsafe { File::from_raw_fd(source.into_raw_fd()) };
    assert_eq!(file.read_line().unwrap().as_deref(), Some("header"));
    assert_eq!(observer.stream_position().unwrap(), 12);

    let start = Barrier::new(2);
    let read_half = |alias: File| {
        start.wait();
        (0..64)
            .map(|_| {
                alias
                    .read_line()
                    .unwrap()
                    .unwrap()
                    .parse::<usize>()
                    .unwrap()
            })
            .collect::<Vec<_>>()
    };
    let mut lines = std::thread::scope(|scope| {
        let other = scope.spawn(|| read_half(file.clone()));
        let mut lines = read_half(file.clone());
        lines.extend(other.join().unwrap());
        lines
    });
    lines.sort_unstable();
    assert_eq!(lines, (0..128).collect::<Vec<_>>());
    assert_eq!(
        observer.stream_position().unwrap(),
        observer.metadata().unwrap().len()
    );
}

#[test]
fn joined_ffi_waits_for_admission_and_completion_despite_pending_cancellation() {
    use finch_rt::ffi::rt_ffi_call_joined;
    use finch_rt::sched::sleep_current_task;

    let _guard = test_serial_lock();
    let rt = Runtime::with_config(RuntimeConfig {
        worker_permits: 2,
        max_spare_workers: 0,
        blocking_pool_threads: 1,
        blocking_pool_queue: 1,
        ..RuntimeConfig::default()
    })
    .unwrap();

    // Occupy the sole blocking worker and the sole queue slot so the third
    // caller (`rt_ffi_call_joined`) must wait on `Admission` before submitting.
    let (started1, ready1) = std::sync::mpsc::channel();
    let (release1, wait1) = std::sync::mpsc::channel();
    let h1 = rt
        .spawn(move || {
            call_blocking_owned(move || {
                started1.send(()).unwrap();
                wait1.recv_timeout(Duration::from_secs(5)).unwrap();
            })
            .unwrap();
        })
        .unwrap();
    ready1.recv_timeout(Duration::from_secs(5)).unwrap();

    let h2 = rt
        .spawn(move || {
            let _ = call_blocking_owned(|| 7i32);
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while rt.blocking_pool().active_jobs() < 1 {
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    std::thread::sleep(Duration::from_millis(10));

    unsafe extern "C" fn mutate_borrowed_stack_word(arg: *mut c_void) -> i32 {
        // SAFETY: `rt_ffi_call_joined` holds the caller's stack frame alive
        // until this thunk returns, even when cancellation is pending.
        unsafe {
            let slot = arg.cast::<u64>();
            *slot = (*slot).wrapping_add(100);
        }
        42
    }

    let (result_tx, result_rx) = std::sync::mpsc::channel();
    let joined_task = rt
        .spawn(move || {
            let mut stack_slot: u64 = 23;
            let _ = sleep_current_task(Duration::from_millis(1));
            // SAFETY: `stack_slot` lives on this task's suspended stack frame
            // until `rt_ffi_call_joined` returns.
            let rc = unsafe {
                rt_ffi_call_joined(
                    Some(mutate_borrowed_stack_word),
                    core::ptr::addr_of_mut!(stack_slot).cast::<c_void>(),
                )
            };
            let interrupted_after = !sleep_current_task(Duration::from_millis(50));
            result_tx.send((rc, stack_slot, interrupted_after)).unwrap();
        })
        .unwrap();

    // Cancel `joined_task` while it waits for pool admission/completion.
    std::thread::sleep(Duration::from_millis(10));
    rt.cancel(&joined_task, 0);
    release1.send(()).unwrap();

    assert_eq!(h1.join_blocking(), TaskTerminal::Completed);
    assert_eq!(h2.join_blocking(), TaskTerminal::Completed);
    assert_eq!(joined_task.join_blocking(), TaskTerminal::Completed);
    assert_eq!(
        result_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        (42, 123, true)
    );
    rt.shutdown();
}
