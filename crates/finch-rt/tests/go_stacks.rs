//! Force a task segment larger than the ordinary 128 KiB. Borrow its
//! scratch space from the worker's native stack, park on the task segment,
//! then deliver the answer to the original caller. See stress/stacks/go.md.
#![cfg(not(any(miri, kani)))]

use finch_rt::ffi::rt_ffi_call;
use finch_rt::sched::{
    Runtime, RuntimeConfig, TaskTerminal, live_stack_count, rt_stack_call, rt_stack_remaining,
    sleep_current_task, yield_current_task,
};
use std::ffi::c_void;
use std::ptr::null;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const TASKS: usize = 8;
const ROUNDS: u8 = 4;
const ORDINARY: usize = 128 * 1024;
const LARGE: usize = 512 * 1024;
type Scratch = [u8; 192 * 1024];

struct Packet {
    arrived: Arc<AtomicUsize>,
    seed: u8,
    calls: u8,
    failure: Option<&'static str>,
}

impl Packet {
    // Report failures after the task returns to the root. An assertion
    // must never unwind through the assembly stack switch.
    fn check(&mut self, valid: bool, message: &'static str) {
        if !valid {
            self.failure.get_or_insert(message);
        }
    }
}

// SAFETY: The caller lends one initialized, exclusive Scratch on its
// inactive segment. This synchronous native function cannot suspend.
unsafe extern "C" fn edit(raw: *mut c_void) -> i32 {
    // SAFETY: The borrow ends before the caller resumes on its segment.
    let bytes = unsafe { &mut *raw.cast::<Scratch>() };
    for byte in bytes {
        *byte ^= 0x55;
    }
    // A worker's native stack has no floor, unlike any segment of the task.
    if rt_stack_remaining() > 1024 * LARGE {
        23
    } else {
        -1
    }
}

// SAFETY: The adapter receives the exclusive root packet until return.
// Only its caller can resume after this scope ends. No borrow escapes.
#[inline(never)]
unsafe extern "C" fn large(raw: *mut c_void) -> i32 {
    // SAFETY: The root packet remains live and exclusively borrowed.
    let packet = unsafe { &mut *raw.cast::<Packet>() };
    let seed = packet.seed + packet.calls;
    let mut bytes: Scratch = [seed; size_of::<Scratch>()];
    let room = rt_stack_remaining();
    packet.check((1..LARGE).contains(&room), "invalid large segment bounds");
    // SAFETY: edit cannot retain the pointer, park, or unwind. The
    // scratch array is on this task's large segment for the entire call.
    let status = unsafe { rt_ffi_call(Some(edit), (&raw mut bytes).cast()) };
    packet.check(status == 23, "native stack or status");
    packet.check(rt_stack_remaining() == room, "return from native call");
    if packet.calls == 0 {
        packet.arrived.fetch_add(1, Ordering::AcqRel);
        // Make every task hold its own edited scratch array concurrently.
        let start = Instant::now();
        while packet.arrived.load(Ordering::Acquire) < TASKS {
            if start.elapsed() > Duration::from_secs(15)
                || !sleep_current_task(Duration::from_millis(1))
            {
                packet.check(false, "peers failed to reach the large segment");
                return 0;
            }
        }
    }
    yield_current_task();
    packet.check(rt_stack_remaining() == room, "resume after suspension");
    packet.check(
        bytes.iter().all(|&byte| byte == (seed ^ 0x55)),
        "lost native edit",
    );
    packet.calls += 1;
    0
}

// SAFETY: The caller owns the live, exclusive Packet for this entire call.
unsafe extern "C" fn ordinary(raw: *mut c_void) -> i32 {
    let room = rt_stack_remaining();
    // SAFETY: large returns synchronously into the same live packet. Its
    // 192 KiB array plus adapter and runtime frames fit the 512 KiB request.
    unsafe { rt_stack_call(LARGE, large, raw, null()) };
    // SAFETY: large returned the exclusive borrow to this adapter.
    let packet = unsafe { &mut *raw.cast::<Packet>() };
    packet.check(
        room < ORDINARY && rt_stack_remaining() == room,
        "return to ordinary segment",
    );
    0
}

#[test]
fn oversized_segments_survive_native_calls_and_parking() -> std::io::Result<()> {
    let runtime = Runtime::with_config(RuntimeConfig {
        worker_permits: 1,
        max_spare_workers: 0,
        ..RuntimeConfig::default()
    })?;
    let arrived = Arc::new(AtomicUsize::new(0));
    let mut tasks = Vec::new();
    for i in 0..TASKS {
        let arrived = arrived.clone();
        tasks.push(runtime.spawn(move || {
            let mut packet = Packet {
                arrived,
                seed: i as u8 * 16,
                calls: 0,
                failure: None,
            };
            let room = rt_stack_remaining();
            for round in 1..=ROUNDS {
                // SAFETY: ordinary is a small synchronous adapter. The
                // root lends its packet exclusively until ordinary returns.
                unsafe { rt_stack_call(32 * 1024, ordinary, (&raw mut packet).cast(), null()) };
                assert_eq!(packet.failure, None, "task {i}, round {round}");
                assert_eq!(packet.calls, round);
                assert_eq!(rt_stack_remaining(), room);
            }
        })?);
    }
    for task in tasks {
        assert_eq!(task.join_blocking(), TaskTerminal::Completed);
    }
    runtime.shutdown();
    assert_eq!(live_stack_count(), 0);
    Ok(())
}
