//! Drive the actual generated future kernel and adapter library on a single
//! worker. No replacement worker can rescue a blocking poll in these tests.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use finch_abi::future as __finch_future_abi;
use finch_abi::future::{CANCELLED, FutureStep, READY};
use finch_rt::ffi::{rt_ffi_call_async, rt_rust_submit, rt_rust_timer_after, rt_rust_timer_cancel};
use finch_rt::sched::{Runtime, RuntimeConfig, TaskTerminal};
use std::ffi::c_void;
use std::future::poll_fn;
use std::rc::Rc;
use std::sync::{Arc, Mutex, mpsc};
use std::task::{Poll, Waker};
use std::thread;
use std::time::Duration;

#[path = "../../finch-bindgen/src/future_poll.rs"]
mod __finch_future;
#[path = "../../finch-bindgen/src/future_slot.rs"]
mod __finch_future_slot;

const LIMIT: Duration = Duration::from_secs(10);

#[derive(Default)]
struct Gate {
    open: bool,
    waiting: Option<Waker>,
}

struct Call {
    gate: Arc<Mutex<Gate>>,
    arrived: mpsc::Sender<thread::ThreadId>,
    completed: bool,
    dropped: bool,
}

struct Local<'a> {
    owner: Rc<thread::ThreadId>,
    dropped: &'a mut bool,
}

impl Drop for Local<'_> {
    fn drop(&mut self) {
        *self.dropped = *self.owner == thread::current().id();
    }
}

// SAFETY: The only caller passes a unique FutureStep with a live Call for
// all polls, including the terminal visit. The ABI never unwinds.
unsafe extern "C" fn step(ptr: *mut c_void) -> i32 {
    // SAFETY: The runtime lends the frame exclusively for this poll.
    let frame = unsafe { __finch_future::frame(ptr.cast::<FutureStep>()) };
    let args = frame.args.cast::<Call>();
    let create = move || async move {
        // SAFETY: The creator runs once and the green caller cannot touch
        // its record until the pinned future has been destroyed.
        let call = unsafe { &mut *args };
        let local = Local {
            owner: Rc::new(thread::current().id()),
            dropped: &mut call.dropped,
        };
        poll_fn(|cx| {
            let mut gate = call.gate.lock().unwrap();
            if gate.open {
                return Poll::Ready(());
            }
            if gate.waiting.replace(cx.waker().clone()).is_none() {
                call.arrived.send(*local.owner).unwrap();
            }
            Poll::Pending
        })
        .await;
        finch_runtime::sleep(Duration::from_millis(1))
            .await
            .unwrap();
        let other = finch_runtime::blocking(|| Ok(thread::current().id()))
            .await
            .unwrap();
        call.completed = other != *local.owner && thread::current().id() == *local.owner;
    };
    // SAFETY: This export has a single pinned future type and one owner.
    unsafe { __finch_future::poll(frame, create) }
}

#[test]
fn one_worker_uses_the_native_stack_only_while_polling() {
    const N: usize = 48;
    let rt = Runtime::with_config(RuntimeConfig {
        worker_permits: 1,
        max_spare_workers: 0,
        blocking_pool_threads: 1,
        ..Default::default()
    })
    .unwrap();
    let (ready, arrivals) = mpsc::channel();
    let (done, results) = mpsc::channel();
    let mut calls = Vec::new();
    for index in 0..N {
        let gate = Arc::new(Mutex::new(Gate::default()));
        let mut call = Call {
            gate: gate.clone(),
            arrived: ready.clone(),
            completed: false,
            dropped: false,
        };
        let done = done.clone();
        let handle = rt
            .spawn(move || {
                // SAFETY: The exclusive call stays live on this fixed task stack
                // through return. No pointer escapes in the waker.
                let status = unsafe { rt_ffi_call_async(Some(step), (&raw mut call).cast()) };
                done.send((index, status, call.completed, call.dropped))
                    .unwrap();
            })
            .unwrap();
        calls.push((handle, gate));
    }
    let owner = arrivals.recv_timeout(LIMIT).unwrap();
    for _ in 1..N {
        assert_eq!(arrivals.recv_timeout(LIMIT).unwrap(), owner);
    }
    // All green tasks are now waiting on the same worker. Cancellation
    // must finish before a single gate opens.
    for (task, _) in calls.iter().step_by(2) {
        rt.cancel(task, 0);
    }
    for _ in 0..N / 2 {
        let (index, result, complete, dropped) = results.recv_timeout(LIMIT).unwrap();
        assert_eq!(
            (index % 2, result, complete, dropped),
            (0, CANCELLED, false, true)
        );
    }
    for (_, gate) in &calls {
        let waker = {
            let mut gate = gate.lock().unwrap();
            gate.open = true;
            gate.waiting.take().unwrap()
        };
        // Includes stale wakers for the tasks already cancelled above.
        waker.wake_by_ref();
        waker.wake();
    }
    for _ in 0..N / 2 {
        let (index, result, complete, dropped) = results.recv_timeout(LIMIT).unwrap();
        assert_eq!(
            (index % 2, result, complete, dropped),
            (1, READY, true, true)
        );
    }
    for (handle, _) in calls {
        assert_eq!(handle.join_blocking(), TaskTerminal::Completed);
    }
    assert_eq!(rt.dump().workers.len(), 1);
}

#[test]
fn registration_without_a_current_finch_task_fails_without_calling_rust() {
    extern "C" fn unused(_: u64) {
        std::process::abort()
    }
    assert_eq!(rt_rust_timer_after(1, 0, Some(unused)), 0);
    assert_eq!(rt_rust_submit(0, Some(unused)), -1);
    rt_rust_timer_cancel(0);
}
#[test]
fn a_self_waking_future_makes_room_for_an_already_ready_peer() {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct Progress {
        ran: Arc<AtomicBool>,
        observed: bool,
    }

    // SAFETY: The caller holds one Progress record alive until Ready.
    unsafe extern "C" fn spin(ptr: *mut c_void) -> i32 {
        // SAFETY: Step has exclusive use of this runtime frame.
        let frame = unsafe { __finch_future::frame(ptr.cast::<FutureStep>()) };
        let args = frame.args.cast::<Progress>();
        let create = move || async move {
            // SAFETY: The caller cannot inspect the record until return.
            let progress = unsafe { &mut *args };
            for _ in 0..256 {
                finch_runtime::yield_now().await;
                if progress.ran.load(Ordering::Acquire) {
                    progress.observed = true;
                    break;
                }
            }
        };
        // SAFETY: This thunk owns all visits and the unique future type.
        unsafe { __finch_future::poll(frame, create) }
    }

    let rt = Runtime::with_config(RuntimeConfig {
        worker_permits: 1,
        max_spare_workers: 0,
        // Self-waking should make progress without a sysmon timer tick.
        fairness_quantum: Duration::from_secs(60),
        ..Default::default()
    })
    .unwrap();
    let (done, result) = mpsc::channel();
    let owner = rt
        .spawn(move || {
            let ran = Arc::new(AtomicBool::new(false));
            let mut progress = Progress {
                ran: ran.clone(),
                observed: false,
            };
            let _peer =
                finch_rt::sched::spawn_current(move || ran.store(true, Ordering::Release)).unwrap();
            // SAFETY: The Progress object outlives all visits on this worker.
            let result = unsafe { rt_ffi_call_async(Some(spin), (&raw mut progress).cast()) };
            done.send((result, progress.observed)).unwrap();
        })
        .unwrap();
    let status = result.recv_timeout(LIMIT).unwrap();
    assert_eq!(owner.join_blocking(), TaskTerminal::Completed);
    rt.wait_idle();
    assert_eq!(status, (READY, true));
}
