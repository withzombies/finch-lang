//! Leaks on purpose. `scripts/test-sanitizers.py` runs each of these alone
//! and fails unless the tool reports it. Without this, a tool that cannot
//! follow our stacks looks exactly like a runtime without leaks.
#![cfg(not(any(miri, kani)))]
#![allow(clippy::expect_used)]

use std::hint::black_box;

use finch_rt::sched::{Runtime, RuntimeConfig, TaskTerminal};

/// The report has to name this function and this size.
#[inline(never)]
fn planted_leak() {
    black_box(Box::leak(Box::new([7_u8; 7_777])));
}

/// Overwrites what the call left on the stack and in registers.
#[inline(never)]
fn forget_address() {
    black_box([0_u8; 16 * 1024]);
}

fn leak() {
    planted_leak();
    forget_address();
}

fn runtime() -> Runtime {
    Runtime::with_config(RuntimeConfig {
        worker_permits: 1,
        ..RuntimeConfig::default()
    })
    .expect("start the runtime")
}

#[test]
#[ignore = "leaks on purpose, see scripts/test-sanitizers.py"]
fn on_a_green_thread() {
    let runtime = runtime();
    let task = runtime.spawn(leak).expect("start a task");
    assert_eq!(task.join_blocking(), TaskTerminal::Completed);
    runtime.shutdown();
}

#[test]
#[ignore = "leaks on purpose, see scripts/test-sanitizers.py"]
fn on_a_runtime_thread() {
    let runtime = runtime();
    let job = runtime.blocking_pool().submit(leak).expect("start a job");
    assert_eq!(job.wait_blocking(), Some(()));
    runtime.shutdown();
}
