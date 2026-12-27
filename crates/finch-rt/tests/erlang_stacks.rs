//! Deliver SIGUSR1 on a linked segment while a different task is parked
//! on the same worker. Keep this process-wide registration in its own test
//! executable. See stress/stacks/erlang.md.
#![cfg(not(any(miri, kani)))]

use std::ffi::c_void;
use std::hint::black_box;
use std::ptr::null;
use std::time::{Duration, Instant};

use finch_abi::{CallStatus, tbb::with_cancellation_status};
use finch_rt::arc::rt_rc_dec;
use finch_rt::sched::{
    ParkState, Runtime, RuntimeConfig, TaskTerminal, live_stack_count, rt_stack_call,
    rt_stack_remaining, rt_stack_stops, sleep_current_task,
};
use finch_rt::scope::cancellation::{
    rt_cancellation_is_cancelled, rt_cancellation_new, rt_signal_register,
    rt_tasks_with_cancellation_run,
};
use finch_rt::scope::signals::rt_signal_unregister;
use nix::sys::signal::{SigSet, SigmaskHow, Signal, raise};

const SIGNAL: Signal = Signal::SIGUSR1;

struct Packet {
    stamp: u8,
    run: fn() -> bool,
    intact: bool,
}

// SAFETY: The caller lends a single live Packet until this adapter returns.
// Both operations report errors by value and cannot retain the packet.
unsafe extern "C" fn linked(raw: *mut c_void) -> i32 {
    // SAFETY: This task owns its caller's packet, including across a park.
    let packet = unsafe { &mut *raw.cast::<Packet>() };
    let bytes = black_box([packet.stamp; 1024]);
    let before = rt_stack_remaining();
    let ok = (packet.run)();
    // The interrupted wait can leave a mark behind, whose scope has ended.
    let stops = rt_stack_stops();
    packet.intact = ok
        && stops == 0
        && before != usize::MAX
        && before == rt_stack_remaining()
        && black_box(&bytes).iter().all(|&byte| byte == packet.stamp);
    0
}

fn on_segment(stamp: u8, run: fn() -> bool) {
    let mut packet = Packet {
        stamp,
        run,
        intact: false,
    };
    let room = rt_stack_remaining();
    // SAFETY: The root lends its exclusive packet for one synchronous
    // invocation. Both operations and the local bytes fit the segment.
    unsafe { rt_stack_call(64 * 1024, linked, (&raw mut packet).cast(), null()) };
    assert!(packet.intact);
    assert_eq!(rt_stack_remaining(), room);
}

// SAFETY: The cancellation boundary supplies one exclusive byte for the
// wake result. It stays live on the parked task's segment.
unsafe extern "C" fn timer(ctx: *mut u8) -> u8 {
    if sleep_current_task(Duration::from_secs(15)) {
        return CallStatus::Ok.as_u8();
    }
    // SAFETY: The caller still owns this byte until the boundary returns.
    unsafe { ctx.write(1) };
    CallStatus::Cancel.as_u8()
}

fn receive() -> bool {
    let token = rt_cancellation_new();
    let mut interrupted = 0;
    // SAFETY: The task holds the token's original strong reference. The
    // registration clones the handle and the timer borrows one local byte.
    let (status, cancelled, removed) = unsafe {
        let id = rt_signal_register(1_i64 << SIGNAL as i32, token);
        if id <= 0 {
            // Never announce a parked task without an installed handler.
            rt_rc_dec(token);
            return false;
        }
        let status = rt_tasks_with_cancellation_run(token, timer, &raw mut interrupted);
        let cancelled = rt_cancellation_is_cancelled(token);
        let removed = rt_signal_unregister(id);
        rt_rc_dec(token);
        (status, cancelled, removed)
    };
    status == with_cancellation_status::CANCELLED_BY_HANDLE
        && interrupted == 1
        && cancelled
        && removed == 1
}

fn notify() -> bool {
    // raise targets this thread. Unblock the signal just for this call
    // in case the test runner inherited a blocked mask.
    let mut set = SigSet::empty();
    set.add(SIGNAL);
    let Ok(previous) = set.thread_swap_mask(SigmaskHow::SIG_UNBLOCK) else {
        return false;
    };
    let raised = raise(SIGNAL).is_ok();
    previous.thread_set_mask().is_ok() && raised
}

#[test]
fn signal_on_a_sibling_segment_interrupts_only_the_registered_wait() -> std::io::Result<()> {
    let runtime = Runtime::with_config(RuntimeConfig {
        worker_permits: 1,
        max_spare_workers: 0,
        ..RuntimeConfig::default()
    })?;
    let waiter = runtime.spawn(|| {
        on_segment(0x5a, receive);
        assert!(sleep_current_task(Duration::from_millis(1)));
    })?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while !matches!(waiter.task().park.state(), ParkState::Parked { .. }) {
        assert!(waiter.terminal_count() == 0 && Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(1));
    }
    let peer = waiter.clone();
    let sender = runtime.spawn(move || {
        // The only worker cannot resume the waiter and remove its signal
        // handler until this task gives up the worker.
        assert!(matches!(peer.task().park.state(), ParkState::Parked { .. }));
        on_segment(0xa5, notify);
        assert!(sleep_current_task(Duration::from_millis(1)));
    })?;
    assert_eq!(sender.join_blocking(), TaskTerminal::Completed);
    assert_eq!(waiter.join_blocking(), TaskTerminal::Completed);
    runtime.shutdown();
    assert_eq!(live_stack_count(), 0);
    Ok(())
}
