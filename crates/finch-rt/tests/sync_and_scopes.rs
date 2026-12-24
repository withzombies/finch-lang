//! Comprehensive deterministic & concurrency acceptance test suite for
//! `finch_rt::scope` and `finch_rt::sync`, covering the Wave 1 runtime
//! invariants from `guide/src/stdlib/tasks.md`, `guide/src/green-threads.md#structured-parallelism-with-par-let`, `guide/src/actors-locks-and-cleanup.md#scoped-cleanup-with-scoped--onexit`,
//! `guide/src/actors-locks-and-cleanup.md#module-level-state-rules`, `guide/src/stdlib/sync.md`, `guide/src/stdlib/prelude.md#scoped`, and historical design archive: `book/plan.md`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable
)]

use std::cell::RefCell;
use std::collections::HashMap;
use std::mem::MaybeUninit;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Condvar, Mutex as StdMutex};
use std::thread;
use std::time::Duration;

use finch_abi::CallStatus;
use finch_rt::scope::{
    BodyOutcome, Cancellation, CancellationError, JoinOutcome, Payload, Scope, ScopeExitOutcome,
    SecondaryErrorInfo, TimeoutError, WithCancellationOutcome, WithTimeoutOutcome, rt_scope_begin,
    rt_scope_cancel, rt_scope_drain, rt_scope_end, rt_scope_signal_err, rt_scope_spawn,
    rt_task_join, with_cancellation, with_scope, with_timeout_on_clock,
};
#[cfg(not(miri))]
use finch_rt::scope::{rt_scope_with_timeout, with_timeout};
use finch_rt::sync::{
    AtomicInt, AtomicOverflowError, CancelMaskGuard, Channel, ChannelRecvError, ChannelSendError,
    Clock, DumpThresholds, FakeClock, Interruption, LockDiagnostics, Mutex, MutexError, NoPermit,
    PermitAttempt, RtMutex, Semaphore, Service, ServiceCallError, ServiceError, StartupError,
    TaskId, WaitReason, acquire_multi_cores, acquire_multi_cores_with_hook, format_task_lock_dump,
    rt_atomic_add, rt_atomic_fetch_add, rt_atomic_free, rt_atomic_new, rt_atomic_read,
    rt_atomic_store, rt_channel_close, rt_channel_free, rt_channel_new, rt_channel_recv,
    rt_channel_send, rt_mutex_destroy, rt_mutex_init, rt_mutex_lock, rt_mutex_lock_multi,
    rt_mutex_unlock, rt_mutex_unlock_multi, rt_semaphore_acquire, rt_semaphore_acquire_within,
    rt_semaphore_free, rt_semaphore_new, rt_semaphore_release, rt_semaphore_try_acquire,
    rt_service_call, rt_service_close, rt_service_free, rt_service_new, rt_service_serve,
    run_in_fresh_task, scheduler_hooks, with_locks_2, with_locks_3, with_locks_4, with_locks_5,
    with_locks_6, with_locks_7, with_locks_8, with_locks_9, with_locks_10, with_locks_slice,
};

/// Lightweight deterministic one-shot signal for orchestrating interleavings
/// without sleeps.
struct Signal {
    state: StdMutex<bool>,
    cv: Condvar,
}

impl Signal {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: StdMutex::new(false),
            cv: Condvar::new(),
        })
    }

    fn set(&self) {
        let mut fired = self.state.lock().unwrap();
        *fired = true;
        self.cv.notify_all();
    }

    fn wait(&self) {
        let mut fired = self.state.lock().unwrap();
        while !*fired {
            fired = self.cv.wait(fired).unwrap();
        }
    }

    fn is_set(&self) -> bool {
        *self.state.lock().unwrap()
    }
}

/// Helper that parks the current Finch task cancellably on an idle channel.
fn park_until_interrupted() -> Interruption {
    let ch: Channel<()> = Channel::new(0);
    match ch.recv() {
        Err(ChannelRecvError::Interrupted(intr)) => intr,
        other => panic!("expected interruption while parked, got {other:?}"),
    }
}

/// Counts drops of a value to verify single-drop ownership invariants.
#[derive(Debug)]
struct DropTracker {
    drops: Arc<AtomicUsize>,
    value: usize,
}

impl DropTracker {
    fn new(drops: Arc<AtomicUsize>, value: usize) -> Self {
        Self { drops, value }
    }
}

impl Drop for DropTracker {
    fn drop(&mut self) {
        self.drops.fetch_add(1, Ordering::SeqCst);
    }
}

// ===========================================================================
// 1. Atomic<Int> Tests (`guide/src/actors-locks-and-cleanup.md#module-level-state-rules`, `guide/src/green-threads.md#structured-parallelism-with-par-let`, historical design archive: `book/plan.md`)
// ===========================================================================

#[test]
fn atomic_counter_table_and_aliases() {
    // Table from `guide/src/stdlib/sync.md#atomicint`:
    let a = AtomicInt::new(10);
    assert_eq!(a.add(4), 14);
    assert_eq!(a.read(), 14);
    assert_eq!(a.add(-4), 10);
    assert_eq!(a.read(), 10);

    let b = AtomicInt::new(10);
    assert_eq!(b.fetch_add(4), 10);
    assert_eq!(b.read(), 14);
    assert_eq!(b.fetch_add(-4), 14);
    assert_eq!(b.read(), 10);

    // Aliases share increments; separate counters stay independent.
    let first = AtomicInt::new(0);
    let alias = first.clone();
    let second = AtomicInt::new(0);
    assert_eq!(first.add(1), 1);
    assert_eq!(alias.add(1), 2);
    assert_eq!(second.add(1), 1);

    // Two racing `claimFour()` calls yield offsets 0 and 4 in either order.
    let next_slot = AtomicInt::new(0);
    let barrier = Arc::new(Barrier::new(2));
    let n1 = next_slot.clone();
    let b1 = Arc::clone(&barrier);
    let t1 = thread::spawn(move || {
        b1.wait();
        n1.fetch_add(4)
    });
    let n2 = next_slot.clone();
    let b2 = Arc::clone(&barrier);
    let t2 = thread::spawn(move || {
        b2.wait();
        n2.fetch_add(4)
    });
    let mut offsets = [t1.join().unwrap(), t2.join().unwrap()];
    offsets.sort();
    assert_eq!(offsets, [0, 4]);
    assert_eq!(next_slot.read(), 8);
}

#[test]
fn atomic_cas_retry_and_post_cas_pause() {
    // Exact acceptance test from historical design archive: `book/plan.md` lines 508–512:
    // Start at 10; change 10 -> 11 before first CAS attempt to add 4;
    // pause after successful retry (15) while counter advances to 16;
    // verify `add` returns 15 and `fetch_add` returns 11.
    let c_add = AtomicInt::new(10);
    let c_add_clone = c_add.clone();
    let c_add_after = c_add.clone();
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_ref = Arc::clone(&attempts);
    let res_add = c_add.add_with_hooks(
        4,
        move |attempt, observed| {
            attempts_ref.fetch_add(1, Ordering::SeqCst);
            if attempt == 0 {
                assert_eq!(observed, 10);
                // Force CAS failure by bumping 10 -> 11.
                assert_eq!(c_add_clone.add(1), 11);
            } else {
                assert_eq!(observed, 11);
            }
        },
        move |prev, next| {
            assert_eq!((prev, next), (11, 15));
            // Pause caller after winning CAS and increment counter to 16.
            assert_eq!(c_add_after.add(1), 16);
        },
    );
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert_eq!(res_add, 15);
    assert_eq!(c_add.read(), 16);

    let c_fa = AtomicInt::new(10);
    let c_fa_clone = c_fa.clone();
    let c_fa_after = c_fa.clone();
    let res_fa = c_fa.fetch_add_with_hooks(
        4,
        move |attempt, observed| {
            if attempt == 0 {
                assert_eq!(observed, 10);
                assert_eq!(c_fa_clone.add(1), 11);
            }
        },
        move |prev, next| {
            assert_eq!((prev, next), (11, 15));
            assert_eq!(c_fa_after.add(1), 16);
        },
    );
    assert_eq!(res_fa, 11);
    assert_eq!(c_fa.read(), 16);
}

#[test]
fn atomic_checked_overflow_never_stores_wrapped_value() {
    let max_c = AtomicInt::new(i64::MAX);
    assert_eq!(
        max_c.try_add(1),
        Err(AtomicOverflowError {
            current: i64::MAX,
            delta: 1,
        })
    );
    assert_eq!(max_c.read(), i64::MAX);

    let panic_add = std::panic::catch_unwind(|| max_c.add(1));
    assert!(panic_add.is_err());
    assert_eq!(max_c.read(), i64::MAX);

    let min_c = AtomicInt::new(i64::MIN);
    assert_eq!(
        min_c.try_fetch_add(-1),
        Err(AtomicOverflowError {
            current: i64::MIN,
            delta: -1,
        })
    );
    assert_eq!(min_c.read(), i64::MIN);

    let panic_fa = std::panic::catch_unwind(|| min_c.fetch_add(-1));
    assert!(panic_fa.is_err());
    assert_eq!(min_c.read(), i64::MIN);
}

#[test]
fn atomic_sequential_consistency_forbids_zero_zero() {
    // `guide/src/green-threads.md#structured-parallelism-with-par-let` & historical design archive: `book/plan.md` line 481.
    run_in_fresh_task(|_| {
        let iters = if cfg!(miri) { 8 } else { 400 };
        for _ in 0..iters {
            let x = AtomicInt::new(0);
            let y = AtomicInt::new(0);
            let gate = Arc::new(Barrier::new(2));

            let scope = Scope::begin(None);
            let x1 = x.clone();
            let y1 = y.clone();
            let g1 = Arc::clone(&gate);
            let a = scope
                .spawn_par_let(move |_| {
                    g1.wait();
                    let _ = x1.add(1);
                    y1.read()
                })
                .unwrap();

            let x2 = x.clone();
            let y2 = y.clone();
            let g2 = Arc::clone(&gate);
            let b = scope
                .spawn_par_let(move |_| {
                    g2.wait();
                    let _ = y2.add(1);
                    x2.read()
                })
                .unwrap();

            let ra = scope.join_typed::<i64>(a).unwrap();
            let rb = scope.join_typed::<i64>(b).unwrap();
            assert!(matches!(scope.drain(), ScopeExitOutcome::Normal));
            scope.end();

            assert_ne!(
                (ra, rb),
                (0, 0),
                "sequential consistency violated: observed (0, 0)"
            );
            assert!(matches!((ra, rb), (0, 1) | (1, 0) | (1, 1)));
        }
    });
}

#[test]
fn c_abi_atomic_operations() {
    let raw = rt_atomic_new(10);
    assert!(!raw.is_null());
    // SAFETY: `raw` was just allocated by `rt_atomic_new`.
    unsafe {
        assert_eq!(rt_atomic_read(raw), 10);
        assert_eq!(rt_atomic_add(raw, 4), 14);
        assert_eq!(rt_atomic_fetch_add(raw, -4), 14);
        assert_eq!(rt_atomic_read(raw), 10);
        rt_atomic_store(raw, 42);
        assert_eq!(rt_atomic_read(raw), 42);
        rt_atomic_free(raw);
    }
}

// ===========================================================================
// 2. Structured Scopes & `par let ...?` (`guide/src/stdlib/tasks.md`, `guide/src/green-threads.md#structured-parallelism-with-par-let`)
// ===========================================================================

#[test]
fn par_let_question_mark_cancels_sibling_while_parent_joins_left() {
    // `guide/src/green-threads.md#failure-propagation-and-immediate-sibling-cancellation`:
    // Left child is parked on a wait; parent is joining left; right child fails
    // with `?` -> left is cancelled immediately, parent wakes & drains, returns
    // right child's error.
    run_in_fresh_task(|_| {
        let scope = Scope::begin(None);
        let left_parked = Signal::new();
        let left_cleaned_up = Arc::new(AtomicBool::new(false));

        let lp = Arc::clone(&left_parked);
        let lc = Arc::clone(&left_cleaned_up);
        let left = scope
            .spawn_par_let_fallible::<i32, &'static str, _>(move |_| {
                lp.set();
                let intr = park_until_interrupted();
                assert_eq!(intr, Interruption::Cancelled);
                lc.store(true, Ordering::SeqCst);
                Ok(1)
            })
            .unwrap();

        left_parked.wait();

        let right = scope
            .spawn_par_let_fallible::<i32, &'static str, _>(move |_| Err("right_failed"))
            .unwrap();

        // Parent joins `left` first — must wake via targeted scope interruption!
        let join_left = scope.join(left);
        assert!(
            matches!(join_left, JoinOutcome::Interrupted(Interruption::Targeted(sid)) if sid == scope.id()),
            "expected targeted scope interruption while joining left, got {join_left:?}"
        );
        let _ = right;

        let exit = scope.drain();
        scope.end();

        assert!(left_cleaned_up.load(Ordering::SeqCst));
        match exit {
            ScopeExitOutcome::Error(p) => {
                assert_eq!(p.into_typed::<&'static str>().unwrap(), "right_failed");
            }
            other => panic!("expected Error(right_failed), got {other:?}"),
        }
    });
}

#[test]
fn par_let_without_question_mark_keeps_err_as_data() {
    run_in_fresh_task(|_| {
        let scope = Scope::begin(None);
        let right_done = Arc::new(AtomicBool::new(false));
        let rd = Arc::clone(&right_done);

        let left = scope
            .spawn_par_let::<Result<i32, &'static str>, _>(|_| Err("plain_data_err"))
            .unwrap();
        let right = scope
            .spawn_par_let(move |ctx| {
                // Must NOT be cancelled just because `left` returned `Err`.
                assert!(!ctx.is_cancelled());
                rd.store(true, Ordering::SeqCst);
                99_i32
            })
            .unwrap();

        let l_val = scope.join_typed::<Result<i32, &'static str>>(left).unwrap();
        let r_val = scope.join_typed::<i32>(right).unwrap();
        assert_eq!(l_val, Err("plain_data_err"));
        assert_eq!(r_val, 99);
        assert!(right_done.load(Ordering::SeqCst));
        assert!(matches!(scope.drain(), ScopeExitOutcome::Normal));
        scope.end();
    });
}

#[test]
fn par_let_failure_interrupts_parent_parked_two_helpers_deep() {
    // `guide/src/green-threads.md#failure-propagation-and-immediate-sibling-cancellation`:
    // Parent spawns `par let value = lookup()?`, then parks inside two nested
    // helper calls on an unrelated wait; failing child wakes parent immediately
    // with targeted scope interruption, runs helper cleanups inside out, and
    // propagates lookup error without leaving parent task cancelled!
    run_in_fresh_task(|_| {
        let cleanup_log = Arc::new(StdMutex::new(Vec::<&'static str>::new()));

        fn helper_inner(log: &Arc<StdMutex<Vec<&'static str>>>) -> Result<(), Interruption> {
            let intr = park_until_interrupted();
            log.lock().unwrap().push("inner_cleanup");
            Err(intr)
        }

        fn helper_outer(log: &Arc<StdMutex<Vec<&'static str>>>) -> Result<(), Interruption> {
            let res = helper_inner(log);
            log.lock().unwrap().push("outer_cleanup");
            res
        }

        let scope = Scope::begin(None);
        let parent_about_to_park = Signal::new();
        let p_sig = Arc::clone(&parent_about_to_park);

        let _child = scope
            .spawn_par_let_fallible::<i32, &'static str, _>(move |_| {
                p_sig.wait();
                Err("lookup_failed")
            })
            .unwrap();

        parent_about_to_park.set();
        let wait_res = helper_outer(&cleanup_log);
        assert_eq!(wait_res, Err(Interruption::Targeted(scope.id())));

        let exit = scope.drain();
        scope.end();

        assert_eq!(
            *cleanup_log.lock().unwrap(),
            vec!["inner_cleanup", "outer_cleanup"]
        );
        match exit {
            ScopeExitOutcome::Error(p) => {
                assert_eq!(p.into_typed::<&'static str>().unwrap(), "lookup_failed");
            }
            other => panic!("expected lookup_failed, got {other:?}"),
        }
        // Targeted interruption was consumed by `scope`; caller can keep working!
        assert_eq!(scheduler_hooks().check_interruption(), None);
    });
}

#[test]
fn an_already_pending_outer_signal_reaches_an_unlinked_nested_scope() {
    run_in_fresh_task(|_| {
        let outer = Scope::begin(None);
        // An ordinary helper starts its own scope without an explicit parent.
        let nested = Scope::begin(None);
        let started = Arc::new(Barrier::new(2));
        let cleaned = Arc::new(AtomicUsize::new(0));
        let ready = Arc::clone(&started);
        let completed = Arc::clone(&cleaned);
        nested
            .spawn(move |_| {
                ready.wait();
                if park_until_interrupted() == Interruption::Cancelled {
                    completed.fetch_add(1, Ordering::SeqCst);
                }
            })
            .expect("start nested child");
        started.wait();
        outer.notify_owner_targeted();
        let expected = Interruption::Targeted(outer.id());
        {
            let _mask = CancelMaskGuard::enter();
            assert!(matches!(
                nested.drain(),
                ScopeExitOutcome::Interrupted(cause) if cause == expected
            ));
            nested.end();
            assert_eq!(cleaned.load(Ordering::SeqCst), 1);
            assert!(scheduler_hooks().is_cancel_masked());
        }
        // Only the owning scope can consume the signal.
        assert_eq!(scheduler_hooks().check_interruption(), Some(expected));
        assert!(matches!(outer.drain(), ScopeExitOutcome::Normal));
        outer.end();
        assert_eq!(scheduler_hooks().check_interruption(), None);
    });
}

#[test]
fn parent_waits_for_child_cleanup_before_reading_error_payload() {
    // historical design archive: `book/plan.md` line 494: Pause child between failure notification and
    // cleanup; require parent to wait for terminal publication before reading
    // the error, observing cleanup counter == 1.
    run_in_fresh_task(|_| {
        let scope = Scope::begin(None);
        let child_signalled = Signal::new();
        let allow_cleanup_finish = Signal::new();
        let cleanup_counter = AtomicInt::new(0);

        let cs = Arc::clone(&child_signalled);
        let acf = Arc::clone(&allow_cleanup_finish);
        let cc = cleanup_counter.clone();

        let _child = scope
            .spawn_par_let_fallible::<i32, &'static str, _>(move |ctx| {
                // Signal failure immediately BEFORE cleanup!
                ctx.signal_err();
                cs.set();
                // Pause before finishing cleanup.
                acf.wait();
                let _ = cc.add(1);
                Err("terminal_err")
            })
            .unwrap();

        // Parent wakes immediately on signal_err while child is STILL paused!
        let intr = park_until_interrupted();
        assert_eq!(intr, Interruption::Targeted(scope.id()));
        child_signalled.wait();
        assert_eq!(cleanup_counter.read(), 0);
        assert_eq!(scope.live_count(), 1);

        // Release child cleanup from another thread while parent runs masked drain.
        let acf_release = Arc::clone(&allow_cleanup_finish);
        let releaser = thread::spawn(move || {
            thread::sleep(Duration::from_millis(15));
            acf_release.set();
        });

        let exit = scope.drain();
        scope.end();
        releaser.join().unwrap();

        // Cleanup MUST be visible before parent observes the error!
        assert_eq!(cleanup_counter.read(), 1);
        match exit {
            ScopeExitOutcome::Error(p) => {
                assert_eq!(p.into_typed::<&'static str>().unwrap(), "terminal_err");
            }
            other => panic!("expected terminal_err, got {other:?}"),
        }
    });
}

#[test]
fn competing_failures_and_ancestor_cancellation_precedence() {
    // Case A: Child signals first (even though child finishes cleanup AFTER parent signals).
    run_in_fresh_task(|_| {
        let scope = Scope::begin(None);
        let child_signalled = Signal::new();
        let allow_child_finish = Signal::new();
        let cs = Arc::clone(&child_signalled);
        let acf = Arc::clone(&allow_child_finish);

        let _child = scope
            .spawn_par_let_fallible::<(), &'static str, _>(move |ctx| {
                ctx.signal_err();
                cs.set();
                acf.wait();
                Err("out_of_stock")
            })
            .unwrap();

        child_signalled.wait();
        // Parent signals second -> loses the race and is saved as secondary diagnostic!
        let parent_won = scope.signal_parent_err(Payload::typed("invalid_card"));
        assert!(!parent_won);
        assert_eq!(scope.secondary_errors(), vec![SecondaryErrorInfo::Parent]);

        allow_child_finish.set();
        let exit = scope.drain();
        scope.end();
        match exit {
            ScopeExitOutcome::Error(p) => {
                assert_eq!(p.into_typed::<&'static str>().unwrap(), "out_of_stock");
            }
            other => panic!("expected out_of_stock, got {other:?}"),
        }
    });

    // Case B: Parent signals first -> parent error wins, child error is secondary.
    run_in_fresh_task(|_| {
        let scope = Scope::begin(None);
        let parent_signalled = Signal::new();
        let ps = Arc::clone(&parent_signalled);

        let _child = scope
            .spawn_par_let_fallible::<(), &'static str, _>(move |ctx| {
                ps.wait();
                ctx.signal_err();
                Err("out_of_stock")
            })
            .unwrap();

        let parent_won = scope.signal_parent_err(Payload::typed("invalid_card"));
        assert!(parent_won);
        parent_signalled.set();

        let exit = scope.drain();
        scope.end();
        match exit {
            ScopeExitOutcome::Error(p) => {
                assert_eq!(p.into_typed::<&'static str>().unwrap(), "invalid_card");
            }
            other => panic!("expected invalid_card, got {other:?}"),
        }
    });

    // Case C: Ancestor cancellation overrides BOTH parent and child failures,
    // even when delivered during masked drain!
    run_in_fresh_task(|parent_tid| {
        let scope = Scope::begin(None);
        let child_signalled = Signal::new();
        let allow_child_finish = Signal::new();
        let cs = Arc::clone(&child_signalled);
        let acf = Arc::clone(&allow_child_finish);

        let _child = scope
            .spawn_par_let_fallible::<(), &'static str, _>(move |ctx| {
                ctx.signal_err();
                cs.set();
                acf.wait();
                Err("child_err")
            })
            .unwrap();

        child_signalled.wait();

        // Deliver ancestor cancellation while parent is in masked drain, then let child finish.
        let acf_rel = Arc::clone(&allow_child_finish);
        let canceller = thread::spawn(move || {
            thread::sleep(Duration::from_millis(10));
            scheduler_hooks().notify_task_interrupted(parent_tid, Interruption::Cancelled);
            acf_rel.set();
        });

        let exit = scope.drain();
        scope.end();
        canceller.join().unwrap();

        assert!(
            matches!(exit, ScopeExitOutcome::Interrupted(Interruption::Cancelled)),
            "ancestor cancel must override local error, got {exit:?}"
        );
    });
}

#[test]
fn cancelled_scope_rejects_admission_and_skips_body() {
    run_in_fresh_task(|_| {
        let scope = Scope::begin(None);
        scope.cancel();
        assert!(!scope.is_admission_open());

        let invoked = Arc::new(AtomicBool::new(false));
        let inv = Arc::clone(&invoked);
        let drops = Arc::new(AtomicUsize::new(0));
        let tracker = DropTracker::new(Arc::clone(&drops), 7);

        let res = scope.spawn(move |_| {
            let _keep = tracker;
            inv.store(true, Ordering::SeqCst);
        });
        assert!(res.is_none());
        assert!(!invoked.load(Ordering::SeqCst));
        assert_eq!(drops.load(Ordering::SeqCst), 1);

        assert!(matches!(scope.drain(), ScopeExitOutcome::Normal));
        scope.end();
    });
}

#[test]
fn c_abi_scope_lifecycle_and_error_propagation() {
    unsafe extern "C" fn ok_child(
        ctx: *mut u8,
        _scope: *mut finch_rt::scope::RtScope,
        _child_id: u64,
        out_payload: *mut usize,
    ) -> u8 {
        // SAFETY: `ctx` is an integer encoded as provenance-free pointer; `out_payload` is valid.
        unsafe { *out_payload = ctx.addr() + 1 };
        CallStatus::Ok.as_u8()
    }

    unsafe extern "C" fn err_child(
        ctx: *mut u8,
        scope: *mut finch_rt::scope::RtScope,
        child_id: u64,
        out_payload: *mut usize,
    ) -> u8 {
        // SAFETY: `scope` and `out_payload` are valid pointers supplied by runtime.
        unsafe {
            rt_scope_signal_err(scope, child_id, ctx.addr());
            *out_payload = ctx.addr();
        }
        CallStatus::Err.as_u8()
    }

    run_in_fresh_task(|_| {
        // SAFETY: Valid FFI calls matching `rt_scope_*` contracts.
        unsafe {
            let scope = rt_scope_begin(std::ptr::null_mut());
            let c1 = rt_scope_spawn(
                scope,
                ok_child,
                std::ptr::without_provenance_mut(41),
                None,
                0,
            );
            assert!(!c1.is_null());
            let mut val: usize = 0;
            assert_eq!(rt_task_join(scope, c1, &mut val), CallStatus::Ok.as_u8());
            assert_eq!(val, 42);
            let mut err_out: usize = 0;
            assert_eq!(rt_scope_drain(scope, &mut err_out), CallStatus::Ok.as_u8());
            rt_scope_end(scope);

            let scope2 = rt_scope_begin(std::ptr::null_mut());
            let c2 = rt_scope_spawn(
                scope2,
                err_child,
                std::ptr::without_provenance_mut(99),
                None,
                1,
            );
            assert!(!c2.is_null());
            let mut err_word: usize = 0;
            // Drain waits for `c2` and reports its propagated error.
            let _ = rt_task_join(scope2, c2, std::ptr::null_mut());
            assert_eq!(
                rt_scope_drain(scope2, &mut err_word),
                CallStatus::Err.as_u8()
            );
            assert_eq!(err_word, 99);
            rt_scope_cancel(scope2);
            rt_scope_end(scope2);
        }
    });
}

// ===========================================================================
// 3. Grouped `Cancellation` & `with_cancellation` (`guide/src/stdlib/tasks.md`)
// ===========================================================================

#[test]
fn grouped_cancellation_handle_races_and_skips_later_calls() {
    // historical design archive: `book/plan.md` line 964: two parked reads with one handle + alias;
    // concurrent cancels; hold one drain open while the other finishes;
    // later call skips body; zero leaked registrations!
    run_in_fresh_task(|_| {
        let stop = Cancellation::new();
        let alias = stop.clone();

        let both_parked = Arc::new(Barrier::new(3));
        let hold_drain_1 = Signal::new();
        let op1_done = Signal::new();
        let op2_done = Signal::new();
        let op1_res = Arc::new(StdMutex::new(None));
        let op2_res = Arc::new(StdMutex::new(None));

        let scope = Scope::begin(None);

        let s1 = stop.clone();
        let bp1 = Arc::clone(&both_parked);
        let hd1 = Arc::clone(&hold_drain_1);
        let d1 = Arc::clone(&op1_done);
        let r1 = Arc::clone(&op1_res);
        let _c1 = scope.spawn(move |ctx| {
            let tid_before = scheduler_hooks().current_task_id();
            let out = with_cancellation(&s1, Some(Arc::clone(ctx.scope())), |boundary| {
                assert_eq!(scheduler_hooks().current_task_id(), tid_before);
                // Spawn a child whose drain we hold open.
                let hd = Arc::clone(&hd1);
                boundary.spawn(move |_| {
                    let _ = park_until_interrupted();
                    hd.wait();
                });
                bp1.wait();
                let intr = park_until_interrupted();
                BodyOutcome::<i32, &'static str>::Interrupted(intr)
            });
            *r1.lock().unwrap() = Some(out);
            d1.set();
        });

        let s2 = alias.clone();
        let bp2 = Arc::clone(&both_parked);
        let d2 = Arc::clone(&op2_done);
        let r2 = Arc::clone(&op2_res);
        let _c2 = scope.spawn(move |ctx| {
            let out = with_cancellation(&s2, Some(Arc::clone(ctx.scope())), |_| {
                bp2.wait();
                let intr = park_until_interrupted();
                BodyOutcome::<i32, &'static str>::Interrupted(intr)
            });
            *r2.lock().unwrap() = Some(out);
            d2.set();
        });

        both_parked.wait();

        // Race cancellation concurrently through both copies.
        let ca = stop.clone();
        let cb = alias.clone();
        let t1 = thread::spawn(move || ca.cancel());
        let t2 = thread::spawn(move || cb.cancel());
        t1.join().unwrap();
        t2.join().unwrap();

        // Op 2 MUST finish even while Op 1's drain is held open!
        op2_done.wait();
        assert_eq!(
            *op2_res.lock().unwrap(),
            Some(WithCancellationOutcome::Result(Err(
                CancellationError::Cancelled
            )))
        );

        // Now release Op 1's drain and wait for Op 1 to report before exiting scope
        // (`guide/src/stdlib/tasks.md` line 243: `waitForBothReports()`).
        hold_drain_1.set();
        op1_done.wait();
        assert!(matches!(scope.drain(), ScopeExitOutcome::Normal));
        scope.end();

        assert_eq!(
            *op1_res.lock().unwrap(),
            Some(WithCancellationOutcome::Result(Err(
                CancellationError::Cancelled
            )))
        );

        // Later call through a fresh copy skips its body completely.
        let late_copy = stop.clone();
        let invoked = Arc::new(AtomicBool::new(false));
        let inv = Arc::clone(&invoked);
        let later = with_cancellation(&late_copy, None, |_| {
            inv.store(true, Ordering::SeqCst);
            BodyOutcome::<i32, &'static str>::Result(Ok(44))
        });
        assert!(!invoked.load(Ordering::SeqCst));
        assert_eq!(
            later,
            WithCancellationOutcome::Result(Err(CancellationError::Cancelled))
        );
        assert_eq!(stop.active_registration_count(), 0);
    });
}

#[test]
fn cancellation_preserves_published_result_while_cancelling_peer() {
    run_in_fresh_task(|_| {
        let stop = Cancellation::new();
        let peer_parked = Signal::new();
        let peer_res = Arc::new(StdMutex::new(None));
        let peer_done = Signal::new();

        let scope = Scope::begin(None);

        // Peer operation parked on the same `Cancellation` handle.
        let s_peer = stop.clone();
        let pp = Arc::clone(&peer_parked);
        let pr = Arc::clone(&peer_res);
        let pd = Arc::clone(&peer_done);
        let _peer = scope.spawn(move |ctx| {
            let out = with_cancellation(&s_peer, Some(Arc::clone(ctx.scope())), |_| {
                pp.set();
                let intr = park_until_interrupted();
                BodyOutcome::<i32, &'static str>::Interrupted(intr)
            });
            *pr.lock().unwrap() = Some(out);
            pd.set();
        });

        peer_parked.wait();

        // First operation publishes `Err("domain_cancelled")` before `stop.cancel()` fires
        // during drain -> preserved as `Operation("domain_cancelled")`, while peer gets `Cancelled`!
        let s1 = stop.clone();
        let child_started = Signal::new();
        let cs = Arc::clone(&child_started);
        let published = with_cancellation(&s1, None, |boundary| {
            let s_cancel = s1.clone();
            boundary.spawn(move |_| {
                cs.set();
                let _ = park_until_interrupted();
                s_cancel.cancel();
            });
            child_started.wait();
            BodyOutcome::<i32, &'static str>::Result(Err("domain_cancelled"))
        });

        assert_eq!(
            published,
            WithCancellationOutcome::Result(Err(CancellationError::Operation("domain_cancelled")))
        );
        assert!(stop.is_cancelled());

        peer_done.wait();
        assert_eq!(
            *peer_res.lock().unwrap(),
            Some(WithCancellationOutcome::Result(Err(
                CancellationError::Cancelled
            )))
        );
        assert!(matches!(scope.drain(), ScopeExitOutcome::Normal));
        scope.end();
        assert_eq!(stop.active_registration_count(), 0);
    });
}

// ===========================================================================
// 4. Same-Task `with_timeout` & FakeClock Races (historical design archive: `book/plan.md` lines 975–998)
// ===========================================================================

#[test]
fn timeout_preserves_task_identity_and_250_253_258_race() {
    // 1. Publish Ok at 253ms beats delayed timer callback at 258ms!
    run_in_fresh_task(|tid_before| {
        let clock = FakeClock::new(0);
        let mut tid_inside = None;
        let out = with_timeout_on_clock(250, &clock, None, |_| {
            tid_inside = Some(scheduler_hooks().current_task_id());
            // Advance past nominal deadline to 253ms WITHOUT delivering timer callback.
            clock.advance_ms(253);
            BodyOutcome::<i32, &'static str>::Result(Ok(42))
        });
        assert_eq!(tid_inside, Some(tid_before));
        assert_eq!(scheduler_hooks().current_task_id(), tid_before);
        assert_eq!(out, WithTimeoutOutcome::Result(Ok(42)));

        // Delayed callback at 258ms has no effect and zero live timers remain.
        clock.set_ms(258);
        assert_eq!(clock.fire_due_timers(), 0);
        assert_eq!(clock.pending_timer_count(), 0);
    });

    // 2. Publish Err("upstream_timeout") at 253ms beats delayed callback at 258ms!
    run_in_fresh_task(|_| {
        let clock = FakeClock::new(0);
        let out = with_timeout_on_clock(250, &clock, None, |_| {
            clock.advance_ms(253);
            BodyOutcome::<i32, &'static str>::Result(Err("upstream_timeout"))
        });
        assert_eq!(
            out,
            WithTimeoutOutcome::Result(Err(TimeoutError::Operation("upstream_timeout")))
        );
        clock.set_ms(258);
        assert_eq!(clock.fire_due_timers(), 0);
        assert_eq!(clock.pending_timer_count(), 0);
    });

    // 3. Timer callback wins first -> immediate subtree cancellation and Expired
    // even if body later returns Ok(99)! Unrelated sibling continues!
    run_in_fresh_task(|_| {
        let clock = Arc::new(FakeClock::new(0));
        let outer = Scope::begin(None);

        let sibling_running = Signal::new();
        let allow_sibling_exit = Signal::new();
        let sibling_was_cancelled = Arc::new(AtomicBool::new(false));
        let sr = Arc::clone(&sibling_running);
        let ase = Arc::clone(&allow_sibling_exit);
        let swc = Arc::clone(&sibling_was_cancelled);
        let sibling = outer
            .spawn_par_let(move |ctx| {
                sr.set();
                ase.wait();
                swc.store(ctx.is_cancelled(), Ordering::SeqCst);
                77_i32
            })
            .unwrap();
        sibling_running.wait();

        let child_cleaned = Arc::new(AtomicBool::new(false));
        let cc = Arc::clone(&child_cleaned);
        let child_parked = Signal::new();
        let cp = Arc::clone(&child_parked);

        let out = with_timeout_on_clock(250, &*clock, Some(Arc::clone(&outer)), |timed_scope| {
            timed_scope.spawn(move |_| {
                cp.set();
                let _ = park_until_interrupted();
                cc.store(true, Ordering::SeqCst);
            });
            child_parked.wait();

            // Fire timer callback FIRST!
            clock.advance_and_fire_ms(250);

            // Body ignores interruption and computes Ok(99) anyway -> Expired MUST still win!
            BodyOutcome::<i32, &'static str>::Result(Ok(99))
        });

        assert_eq!(out, WithTimeoutOutcome::Result(Err(TimeoutError::Expired)));
        assert!(child_cleaned.load(Ordering::SeqCst));
        assert_eq!(clock.pending_timer_count(), 0);

        // Unrelated sibling in outer scope was NOT cancelled and finishes normally!
        allow_sibling_exit.set();
        assert_eq!(outer.join_typed::<i32>(sibling).unwrap(), 77);
        assert!(!sibling_was_cancelled.load(Ordering::SeqCst));
        assert!(matches!(outer.drain(), ScopeExitOutcome::Normal));
        outer.end();
    });

    // 4. Publish at 249ms and drain until 260ms -> keeps original published result!
    run_in_fresh_task(|_| {
        let clock = Arc::new(FakeClock::new(0));
        let child_started = Signal::new();
        let cs = Arc::clone(&child_started);
        let clock_bg = Arc::clone(&clock);

        let out = with_timeout_on_clock(250, &*clock, None, |timed_scope| {
            timed_scope.spawn(move |_| {
                cs.set();
                let _ = park_until_interrupted();
                // Drain takes until 260ms!
                clock_bg.set_ms(260);
                clock_bg.fire_due_timers();
            });
            child_started.wait();
            clock.set_ms(249);
            BodyOutcome::<i32, &'static str>::Result(Ok(249))
        });

        assert_eq!(out, WithTimeoutOutcome::Result(Ok(249)));
        assert_eq!(clock.pending_timer_count(), 0);
    });
}

#[test]
fn unlinked_boundaries_observe_pending_outer_signal_before_entry() {
    run_in_fresh_task(|_| {
        let outer = Scope::begin(None);
        let clock = FakeClock::new(0);
        let stop = Cancellation::new();
        let cause = Interruption::Targeted(outer.id());
        outer.notify_owner_targeted();

        // Compiled closures enter a fresh scope with no parent pointer.
        let timed = with_timeout_on_clock::<(), (), _, _>(100, &clock, None, |_| {
            panic!("timeout body started after outer cancellation")
        });
        assert_eq!(timed, WithTimeoutOutcome::AncestorInterrupted(cause));
        let linked = with_cancellation::<(), (), _>(&stop, None, |_| {
            panic!("linked body started after outer cancellation")
        });
        assert_eq!(linked, WithCancellationOutcome::AncestorInterrupted(cause));
        assert_eq!(stop.active_registration_count(), 0);
        assert_eq!(clock.pending_timer_count(), 0);
        assert_eq!(scheduler_hooks().check_interruption(), Some(cause));
        assert!(matches!(outer.drain(), ScopeExitOutcome::Normal));
        outer.end();
        assert_eq!(scheduler_hooks().check_interruption(), None);
    });
}

#[test]
fn unlinked_boundary_discards_completed_body_after_outer_cancellation() {
    run_in_fresh_task(|_| {
        let clock = FakeClock::new(0);
        let stop = Cancellation::new();
        let dropped = Arc::new(AtomicUsize::new(0));
        let out = with_cancellation(&stop, None, |outer| {
            let timed = with_timeout_on_clock(100, &clock, None, |_| {
                stop.cancel();
                BodyOutcome::<_, ()>::Result(Ok(DropTracker::new(Arc::clone(&dropped), 1)))
            });
            assert!(matches!(
                timed,
                WithTimeoutOutcome::AncestorInterrupted(Interruption::Targeted(id)) if id == outer.id()
            ));
            assert_eq!(dropped.load(Ordering::SeqCst), 1);
            BodyOutcome::<(), ()>::Interrupted(Interruption::Targeted(outer.id()))
        });
        assert_eq!(
            out,
            WithCancellationOutcome::Result(Err(CancellationError::Cancelled))
        );
        assert_eq!(stop.active_registration_count(), 0);
        assert_eq!(clock.pending_timer_count(), 0);
        assert_eq!(scheduler_hooks().check_interruption(), None);
    });
}

#[test]
fn unlinked_empty_drain_sees_outer_signal_behind_local_signal_while_masked() {
    run_in_fresh_task(|_| {
        let outer = Scope::begin(None);
        let inner = Scope::begin(None);
        let cause = Interruption::Targeted(outer.id());
        inner.notify_owner_targeted();
        assert_eq!(inner.has_outer_interruption(), None);
        outer.notify_owner_targeted();
        {
            let _mask = CancelMaskGuard::enter();
            assert_eq!(scheduler_hooks().check_interruption(), None);
            assert_eq!(inner.has_outer_interruption(), Some(cause));
            assert!(matches!(inner.drain(), ScopeExitOutcome::Interrupted(i) if i == cause));
            inner.end();
            assert!(scheduler_hooks().is_cancel_masked());
            assert_eq!(scheduler_hooks().check_interruption(), None);
        }
        assert_eq!(scheduler_hooks().check_interruption(), Some(cause));
        assert!(matches!(outer.drain(), ScopeExitOutcome::Normal));
        outer.end();
        assert_eq!(scheduler_hooks().check_interruption(), None);
    });
}

#[test]
fn outer_timeout_overrides_inner_timeout_no_inner_recovery() {
    run_in_fresh_task(|_| {
        let clock = FakeClock::new(0);
        let log = Arc::new(StdMutex::new(Vec::<&'static str>::new()));

        let outer_out = with_timeout_on_clock(100, &clock, None, |outer_scope| {
            let inner_out =
                with_timeout_on_clock(500, &clock, Some(Arc::clone(outer_scope)), |_| {
                    // Fire outer 100ms timer first!
                    clock.advance_and_fire_ms(100);
                    let intr = scheduler_hooks().check_interruption().unwrap();
                    log.lock().unwrap().push("inner_cleanup");
                    BodyOutcome::<i32, &'static str>::Interrupted(intr)
                });
            // Inner MUST NOT recover with local Expired; it propagates AncestorInterrupted!
            assert_eq!(
                inner_out,
                WithTimeoutOutcome::AncestorInterrupted(Interruption::Targeted(outer_scope.id()))
            );
            log.lock().unwrap().push("outer_cleanup");
            BodyOutcome::<i32, &'static str>::Interrupted(Interruption::Targeted(outer_scope.id()))
        });

        assert_eq!(
            outer_out,
            WithTimeoutOutcome::Result(Err(TimeoutError::Expired))
        );
        assert_eq!(*log.lock().unwrap(), vec!["inner_cleanup", "outer_cleanup"]);
        assert_eq!(clock.pending_timer_count(), 0);
    });
}

// Real wall-clock `Condvar::wait_timeout` requires `CLOCK_REALTIME`, which Miri
// isolation forbids; deterministic `FakeClock` timeout & C ABI coverage runs under Miri
// in `timeout_preserves_task_identity_and_250_253_258_race` and
// `rt_timeout_call_three_exit_releases_env_on_pre_cancelled_task`.
#[cfg(not(miri))]
#[test]
fn real_wall_clock_timeout_and_c_abi_timeout() {
    unsafe extern "C" fn fast_body(
        ctx: *mut u8,
        _scope: *mut finch_rt::scope::RtScope,
        out_payload: *mut usize,
    ) -> u8 {
        // SAFETY: `out_payload` is valid writable storage.
        unsafe { *out_payload = ctx.addr() };
        CallStatus::Ok.as_u8()
    }

    run_in_fresh_task(|_| {
        // Real wall-clock timeout expiry
        let out = with_timeout(15, None, |_| {
            let intr = park_until_interrupted();
            BodyOutcome::<i32, ()>::Interrupted(intr)
        });
        assert_eq!(out, WithTimeoutOutcome::Result(Err(TimeoutError::Expired)));

        // C ABI fast completion
        let mut payload: usize = 0;
        let mut expired: u8 = 99;
        // SAFETY: Valid FFI arguments.
        let status = unsafe {
            rt_scope_with_timeout(
                std::ptr::null_mut(),
                500,
                fast_body,
                std::ptr::without_provenance_mut(123),
                &mut payload,
                &mut expired,
            )
        };
        assert_eq!(status, CallStatus::Ok.as_u8());
        assert_eq!(payload, 123);
        assert_eq!(expired, 0);
    });
}

// ===========================================================================
// 5. Task-Owned `Mutex`, `with_locks` (2..=10), & Diagnostics
// ===========================================================================

#[test]
fn mutex_read_update_with_lock_and_suspension_while_held() {
    run_in_fresh_task(|_| {
        let count = Mutex::new(10_i64);
        let alias = count.clone();
        let saved_snapshot = count.read().unwrap();
        assert_eq!(saved_snapshot, 10);

        // Two racing updates return 10 and 11 in either order, leaving 12.
        let barrier = Arc::new(Barrier::new(2));
        let scope = Scope::begin(None);
        let c1 = count.clone();
        let b1 = Arc::clone(&barrier);
        let h1 = scope
            .spawn_par_let(move |_| {
                b1.wait();
                c1.update(|v| Ok(v + 1)).unwrap()
            })
            .unwrap();
        let c2 = alias.clone();
        let b2 = Arc::clone(&barrier);
        let h2 = scope
            .spawn_par_let(move |_| {
                b2.wait();
                c2.update(|v| Ok(v + 1)).unwrap()
            })
            .unwrap();

        let mut prevs = [
            scope.join_typed::<i64>(h1).unwrap(),
            scope.join_typed::<i64>(h2).unwrap(),
        ];
        prevs.sort();
        assert_eq!(prevs, [10, 11]);
        assert_eq!(count.read().unwrap(), 12);
        assert_eq!(saved_snapshot, 10);
        assert!(matches!(scope.drain(), ScopeExitOutcome::Normal));
        scope.end();

        // `.err` reply from `with_lock` STILL installs its replacement!
        let err_reply: Result<(), &'static str> = count
            .with_lock(|old| Ok((old + 100, Err("domain_denial"))))
            .unwrap();
        assert_eq!(err_reply, Err("domain_denial"));
        assert_eq!(count.read().unwrap(), 112);

        // Suspension while holding a mutex: contender cannot enter while owner
        // is parked on a channel inside `with_lock`, and closure runs once.
        let gate_ch: Channel<i64> = Channel::new(0);
        let owner_inside = Signal::new();
        let contender_entered = Arc::new(AtomicBool::new(false));
        let closure_calls = Arc::new(AtomicUsize::new(0));

        let scope2 = Scope::begin(None);
        let m_owner = count.clone();
        let ch_owner = gate_ch.clone();
        let oi = Arc::clone(&owner_inside);
        let calls_ref = Arc::clone(&closure_calls);
        let owner_h = scope2
            .spawn_par_let(move |_| {
                m_owner
                    .with_lock(|old| {
                        calls_ref.fetch_add(1, Ordering::SeqCst);
                        oi.set();
                        let delta = ch_owner.recv().unwrap();
                        Ok((old + delta, old + delta))
                    })
                    .unwrap()
            })
            .unwrap();

        owner_inside.wait();

        let m_contender = count.clone();
        let ce = Arc::clone(&contender_entered);
        let contender_h = scope2
            .spawn_par_let(move |_| {
                let v = m_contender.read().unwrap();
                ce.store(true, Ordering::SeqCst);
                v
            })
            .unwrap();

        // Wait until contender is queued behind parked owner.
        while count.waiter_count() == 0 {
            thread::yield_now();
        }
        assert!(!contender_entered.load(Ordering::SeqCst));

        // Unblock owner's parked read.
        gate_ch.send(8).unwrap();

        assert_eq!(scope2.join_typed::<i64>(owner_h).unwrap(), 120);
        assert_eq!(scope2.join_typed::<i64>(contender_h).unwrap(), 120);
        assert_eq!(closure_calls.load(Ordering::SeqCst), 1);
        assert!(matches!(scope2.drain(), ScopeExitOutcome::Normal));
        scope2.end();
    });
}

#[test]
fn mutex_grant_before_resumption_conserves_ownership_and_admits_b() {
    // historical design archive: `book/plan.md` line 812 & `guide/src/stdlib/prelude.md#scoped`:
    // Holder releases -> grants to A; pause A right after grant before resuming;
    // cancel A + inject duplicate wakes; verify B cannot take grant while A paused;
    // resume A -> 0 body calls for A, 1 release by A, B admitted!
    run_in_fresh_task(|_| {
        let mutex = Mutex::new(100_i32);
        let holder_grant = mutex.lock_at("holder").unwrap();

        let a_tid_slot = Arc::new(StdMutex::new(None::<TaskId>));
        let a_paused_after_grant = Signal::new();
        let allow_a_resume = Signal::new();
        let a_body_calls = Arc::new(AtomicUsize::new(0));
        let b_entered = Signal::new();

        let scope = Scope::begin(None);

        // Queue waiter A first.
        let m_a = mutex.clone();
        let a_tid_w = Arc::clone(&a_tid_slot);
        let apg = Arc::clone(&a_paused_after_grant);
        let aar = Arc::clone(&allow_a_resume);
        let abc = Arc::clone(&a_body_calls);
        let h_a = scope
            .spawn_par_let(move |ctx| {
                *a_tid_w.lock().unwrap() = Some(ctx.task_id());
                m_a.with_lock_at_with_hooks(
                    "waiter_a",
                    || {},
                    move || {
                        apg.set();
                        aar.wait();
                    },
                    move |old| {
                        abc.fetch_add(1, Ordering::SeqCst);
                        Ok((old + 1, old))
                    },
                )
            })
            .unwrap();

        while mutex.waiter_count() < 1 {
            thread::yield_now();
        }

        // Queue waiter B second.
        let m_b = mutex.clone();
        let be = Arc::clone(&b_entered);
        let h_b = scope
            .spawn_par_let(move |_| {
                m_b.with_lock(|old| {
                    be.set();
                    Ok((old + 10, old))
                })
                .unwrap()
            })
            .unwrap();

        while mutex.waiter_count() < 2 {
            thread::yield_now();
        }

        // A task that has waited for a while is given the mutex at unlock.
        thread::sleep(Duration::from_millis(5));

        // Release holder -> commits direct grant to A!
        drop(holder_grant);

        // Wait until A is paused between grant assignment and resumption.
        a_paused_after_grant.wait();
        let a_tid = a_tid_slot.lock().unwrap().unwrap();
        assert_eq!(mutex.owner(), Some(a_tid));

        // Cancel A and inject duplicate cancellation notifications while paused.
        scheduler_hooks().notify_task_interrupted(a_tid, Interruption::Cancelled);
        scheduler_hooks().notify_task_interrupted(a_tid, Interruption::Cancelled);

        // While A is paused, B MUST NOT take the grant!
        thread::sleep(Duration::from_millis(10));
        assert!(!b_entered.is_set());
        assert_eq!(mutex.owner(), Some(a_tid));

        // Resume A -> arms cleanup, observes cancel, skips body (0 calls), unlocks -> admits B!
        allow_a_resume.set();

        let res_a = scope.join_typed::<Result<i32, MutexError>>(h_a).unwrap();
        assert_eq!(res_a, Err(MutexError::Interrupted(Interruption::Cancelled)));
        assert_eq!(a_body_calls.load(Ordering::SeqCst), 0);

        let res_b = scope.join_typed::<i32>(h_b).unwrap();
        assert_eq!(res_b, 100);
        assert_eq!(mutex.read().unwrap(), 110);

        assert!(matches!(scope.drain(), ScopeExitOutcome::Normal));
        scope.end();

        // Also test uncontended grant + post-assignment cancellation -> 0 body calls, 1 unlock!
        run_in_fresh_task(|me| {
            let uncontended_calls = Arc::new(AtomicUsize::new(0));
            let uc = Arc::clone(&uncontended_calls);
            let res = mutex.with_lock_at_with_hooks(
                "uncontended",
                move || {
                    scheduler_hooks().notify_task_interrupted(me, Interruption::Cancelled);
                },
                || {},
                move |old| {
                    uc.fetch_add(1, Ordering::SeqCst);
                    Ok((old + 1, old))
                },
            );
            assert_eq!(res, Err(MutexError::Interrupted(Interruption::Cancelled)));
            assert_eq!(uncontended_calls.load(Ordering::SeqCst), 0);
            assert_eq!(mutex.owner(), None);
        });
    });
}

#[test]
fn with_locks_2_through_10_validation_order_and_concurrency() {
    run_in_fresh_task(|_| {
        // Validation: reject 0, 1, 11 mutexes, duplicates, and recursive ownership BEFORE locking!
        let m0 = Mutex::new(0_i32);
        let m1 = Mutex::new(1_i32);
        let extra: Vec<Mutex<i32>> = (0..11).map(Mutex::new).collect();
        let extra_cores: Vec<_> = extra.iter().map(|m| m.core()).collect();

        assert_eq!(
            acquire_multi_cores(&[], "zero").err(),
            Some(MutexError::InvalidLockCount { count: 0 })
        );
        assert_eq!(
            acquire_multi_cores(&[m0.core()], "one").err(),
            Some(MutexError::InvalidLockCount { count: 1 })
        );
        assert_eq!(
            acquire_multi_cores(&extra_cores, "eleven").err(),
            Some(MutexError::InvalidLockCount { count: 11 })
        );

        let alias = m0.clone();
        assert_eq!(
            acquire_multi_cores(&[m0.core(), alias.core()], "dup").err(),
            Some(MutexError::DuplicateMutex { mutex_id: m0.id() })
        );
        assert_eq!(m0.owner(), None);

        // Recursive check BEFORE taking any lock (`m1` must never be locked!).
        let held = m0.lock_at("first_hold").unwrap();
        assert!(matches!(
            acquire_multi_cores(&[m1.core(), m0.core()], "second_hold"),
            Err(MutexError::RecursiveAcquisition { mutex_id, .. }) if mutex_id == m0.id()
        ));
        assert_eq!(m1.owner(), None);
        drop(held);

        // Exercise ALL 9 fixed signatures (2..=10) with mixed types & reversed order!
        let ma = Mutex::new(1_i32);
        let mb = Mutex::new("hello".to_string());
        let mc = Mutex::new(true);
        let md = Mutex::new(4_u64);
        let me = Mutex::new(5_i64);
        let mf = Mutex::new(6_usize);
        let mg = Mutex::new(7_i32);
        let mh = Mutex::new(8_i32);
        let mi = Mutex::new(9_i32);
        let mj = Mutex::new(10_i32);

        // Reversed argument order `(mb, ma)` must preserve caller positions!
        let r2 = with_locks_2(&mb, &ma, |s, n| {
            assert_eq!(s, "hello");
            assert_eq!(n, 1);
            Ok(((format!("{s}!"), n + 10), (s, n)))
        })
        .unwrap();
        assert_eq!(r2, ("hello".to_string(), 1));
        assert_eq!(mb.read().unwrap(), "hello!");
        assert_eq!(ma.read().unwrap(), 11);

        assert_eq!(
            with_locks_3(&mc, &mb, &ma, |c, b, a| Ok(((!c, b, a + 1), a))).unwrap(),
            11
        );
        assert_eq!(
            with_locks_4(&md, &mc, &mb, &ma, |d, c, b, a| Ok(((d + 1, c, b, a), d))).unwrap(),
            4
        );
        assert_eq!(
            with_locks_5(&me, &md, &mc, &mb, &ma, |e, d, c, b, a| Ok((
                (e + 1, d, c, b, a),
                e
            )))
            .unwrap(),
            5
        );
        assert_eq!(
            with_locks_6(&mf, &me, &md, &mc, &mb, &ma, |f, e, d, c, b, a| Ok((
                (f + 1, e, d, c, b, a),
                f
            )))
            .unwrap(),
            6
        );
        assert_eq!(
            with_locks_7(&mg, &mf, &me, &md, &mc, &mb, &ma, |g, f, e, d, c, b, a| {
                Ok(((g + 1, f, e, d, c, b, a), g))
            })
            .unwrap(),
            7
        );
        assert_eq!(
            with_locks_8(
                &mh,
                &mg,
                &mf,
                &me,
                &md,
                &mc,
                &mb,
                &ma,
                |h, g, f, e, d, c, b, a| Ok(((h + 1, g, f, e, d, c, b, a), h))
            )
            .unwrap(),
            8
        );
        assert_eq!(
            with_locks_9(
                &mi,
                &mh,
                &mg,
                &mf,
                &me,
                &md,
                &mc,
                &mb,
                &ma,
                |i, h, g, f, e, d, c, b, a| Ok(((i + 1, h, g, f, e, d, c, b, a), i))
            )
            .unwrap(),
            9
        );
        assert_eq!(
            with_locks_10(
                &mj,
                &mi,
                &mh,
                &mg,
                &mf,
                &me,
                &md,
                &mc,
                &mb,
                &ma,
                |j, i, h, g, f, e, d, c, b, a| Ok(((j + 1, i, h, g, f, e, d, c, b, a), j))
            )
            .unwrap(),
            10
        );
        assert_eq!(mj.read().unwrap(), 11);

        // Concurrent opposite-direction `moveOne` + `moveAndRecord` (`guide/src/stdlib/sync.md`, historical design archive: `book/plan.md` line 860).
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        enum Transfer {
            Moved,
            Empty,
        }

        let src = Mutex::new(1_i64);
        let dst = Mutex::new(4_i64);
        let move_one = |a: &Mutex<i64>, b: &Mutex<i64>| -> Transfer {
            with_locks_2(a, b, |from, to| {
                if from == 0 {
                    Ok(((from, to), Transfer::Empty))
                } else {
                    Ok(((from - 1, to + 1), Transfer::Moved))
                }
            })
            .unwrap()
        };
        assert_eq!(move_one(&src, &dst), Transfer::Moved);
        assert_eq!(move_one(&src, &dst), Transfer::Empty);
        assert_eq!((src.read().unwrap(), dst.read().unwrap()), (0, 5));

        // Stress race in both directions + 3-lock logger -> zero deadlock, conserved sum & exact log count!
        let acc_a = Mutex::new(50_i64);
        let acc_b = Mutex::new(50_i64);
        let log_m = Mutex::new(Vec::<i32>::new());

        let scope = Scope::begin(None);
        let a1 = acc_a.clone();
        let b1 = acc_b.clone();
        let h1 = scope
            .spawn_par_let(move |_| {
                for _ in 0..80 {
                    let _ = with_locks_2(&a1, &b1, |from, to| {
                        if from == 0 {
                            Ok(((from, to), Transfer::Empty))
                        } else {
                            Ok(((from - 1, to + 1), Transfer::Moved))
                        }
                    })
                    .unwrap();
                }
            })
            .unwrap();

        let a2 = acc_a.clone();
        let b2 = acc_b.clone();
        let h2 = scope
            .spawn_par_let(move |_| {
                for _ in 0..80 {
                    let _ = with_locks_2(&b2, &a2, |from, to| {
                        if from == 0 {
                            Ok(((from, to), Transfer::Empty))
                        } else {
                            Ok(((from - 1, to + 1), Transfer::Moved))
                        }
                    })
                    .unwrap();
                }
            })
            .unwrap();

        let a3 = acc_a.clone();
        let b3 = acc_b.clone();
        let l3 = log_m.clone();
        let h3 = scope
            .spawn_par_let(move |_| {
                let mut moved_count = 0usize;
                for i in 0..40 {
                    let t = with_locks_3(&a3, &b3, &l3, |from, to, mut entries| {
                        if from == 0 {
                            Ok(((from, to, entries), Transfer::Empty))
                        } else {
                            entries.push(i);
                            Ok(((from - 1, to + 1, entries), Transfer::Moved))
                        }
                    })
                    .unwrap();
                    if t == Transfer::Moved {
                        moved_count += 1;
                    }
                }
                moved_count
            })
            .unwrap();

        let _ = scope.join(h1);
        let _ = scope.join(h2);
        let recorded = scope.join_typed::<usize>(h3).unwrap();
        assert!(matches!(scope.drain(), ScopeExitOutcome::Normal));
        scope.end();

        assert_eq!(acc_a.read().unwrap() + acc_b.read().unwrap(), 100);
        assert_eq!(log_m.read().unwrap().len(), recorded);
    });
}

#[test]
fn partial_acquisition_cancellation_across_all_10_positions() {
    // historical design archive: `book/plan.md` line 864: for EVERY position 0..10 in a 10-lock call,
    // cancel right after granting that step -> all acquired locks (including
    // the new grant!) unlock in reverse order, 0 closure calls, all 10 free!
    let mutexes: Vec<Mutex<i32>> = (0..10).map(Mutex::new).collect();
    let cores: Vec<_> = mutexes.iter().map(|m| m.core()).collect();
    // Pass in reversed order to also verify global ID sorting.
    let reversed_cores: Vec<_> = cores.iter().copied().rev().collect();

    for cancel_pos in 0..10 {
        run_in_fresh_task(|me| {
            let res = acquire_multi_cores_with_hook(&reversed_cores, "ten_lock", |step, _| {
                if step == cancel_pos {
                    scheduler_hooks().notify_task_interrupted(me, Interruption::Cancelled);
                }
            });
            assert_eq!(
                res.err(),
                Some(MutexError::Interrupted(Interruption::Cancelled)),
                "position {cancel_pos} must observe cancellation"
            );
            // Every single mutex MUST be completely unlocked!
            for m in &mutexes {
                assert_eq!(
                    m.owner(),
                    None,
                    "mutex {} leaked at pos {cancel_pos}",
                    m.id()
                );
            }
        });
    }

    // Confirm a subsequent 10-lock `with_locks_slice` succeeds cleanly.
    run_in_fresh_task(|_| {
        let refs: Vec<&Mutex<i32>> = mutexes.iter().collect();
        let sum = with_locks_slice(&refs, "confirm_all_free", |vals| {
            let s: i32 = vals.iter().sum();
            let next: Vec<i32> = vals.into_iter().map(|v| v + 1).collect();
            Ok((next, s))
        })
        .unwrap();
        assert_eq!(sum, 45);
        for (i, m) in mutexes.iter().enumerate() {
            assert_eq!(m.read().unwrap(), i as i32 + 1);
        }
    });
}

#[test]
fn lock_diagnostics_long_hold_vs_wait_no_false_socket_cycle_and_real_cycle() {
    // historical design archive: `book/plan.md` line 878 & `guide/src/stdlib/sync.md#mutext`.
    let clock = Arc::new(FakeClock::new(1000));
    let diag = Arc::new(LockDiagnostics::new());

    // 1. Slow socket hold: task A holds M at t=1000ms, parks on socket at
    // t=1120ms; task B waits for M at t=1210ms; dump at t=1630ms ->
    // hold=630ms, socket=510ms, wait=420ms, ZERO confirmed cycles!
    let m = Mutex::with_diagnostics_and_clock(
        0_i32,
        Arc::clone(&diag),
        Arc::clone(&clock) as Arc<dyn finch_rt::sync::Clock>,
    );
    let m_id = m.id();

    let scope = Scope::begin(None);
    let a_holding = Signal::new();
    let release_a = Signal::new();
    let a_tid_slot = Arc::new(StdMutex::new(None::<TaskId>));

    let m_a = m.clone();
    let ah = Arc::clone(&a_holding);
    let ra = Arc::clone(&release_a);
    let diag_a = Arc::clone(&diag);
    let clock_a = Arc::clone(&clock);
    let atid = Arc::clone(&a_tid_slot);
    let _ha = scope.spawn(move |ctx| {
        *atid.lock().unwrap() = Some(ctx.task_id());
        let _g = m_a.lock_at("cache.finch:18").unwrap();
        clock_a.set_ms(1120);
        diag_a.record_wait_start(
            ctx.task_id(),
            WaitReason::Socket {
                description: "read".to_string(),
            },
            "client.finch:91",
            clock_a.now_ns(),
            99,
        );
        ah.set();
        ra.wait();
        diag_a.record_wait_end(ctx.task_id(), 99);
    });

    a_holding.wait();
    clock.set_ms(1210);

    let m_b = m.clone();
    let _hb = scope.spawn(move |_| {
        let _ = m_b.lock_at("dashboard.finch:52");
    });

    while m.waiter_count() < 1 {
        thread::yield_now();
    }

    clock.set_ms(1630);
    assert!(
        diag.detect_cycles().is_empty(),
        "slow socket must NEVER produce a false lock cycle"
    );
    let dump = format_task_lock_dump(&diag, clock.now_ns(), DumpThresholds::default());
    assert!(dump.contains(&format!("mutex {m_id}  held 630 ms")));
    assert!(dump.contains("cache.finch:18"));
    assert!(dump.contains("waiting 420 ms"));
    assert!(dump.contains("dashboard.finch:52"));
    assert!(dump.contains("parked 510 ms on socket read at client.finch:91"));

    release_a.set();
    assert!(matches!(scope.drain(), ScopeExitOutcome::Normal));
    scope.end();

    // 2. Real two-task lock cycle: T1 holds M1 waits M2; T2 holds M2 waits M1.
    let diag2 = Arc::new(LockDiagnostics::new());
    let m1 = Mutex::with_diagnostics_and_clock(
        1_i32,
        Arc::clone(&diag2),
        Arc::clone(&clock) as Arc<dyn finch_rt::sync::Clock>,
    );
    let m2 = Mutex::with_diagnostics_and_clock(
        2_i32,
        Arc::clone(&diag2),
        Arc::clone(&clock) as Arc<dyn finch_rt::sync::Clock>,
    );

    let both_locked_first = Arc::new(Barrier::new(2));
    let t2_tid_slot = Arc::new(StdMutex::new(None::<TaskId>));
    let scope2 = Scope::begin(None);

    let m1_a = m1.clone();
    let m2_a = m2.clone();
    let b1 = Arc::clone(&both_locked_first);
    let h1 = scope2
        .spawn_par_let(move |_| {
            let _g1 = m1_a.lock_at("t1_hold_m1:10").unwrap();
            b1.wait();
            let _g2 = m2_a.lock_at("t1_wait_m2:11").unwrap();
            "t1_finished"
        })
        .unwrap();

    let m1_b = m1.clone();
    let m2_b = m2.clone();
    let b2 = Arc::clone(&both_locked_first);
    let t2_tid_w = Arc::clone(&t2_tid_slot);
    let h2 = scope2
        .spawn_par_let(move |ctx| {
            *t2_tid_w.lock().unwrap() = Some(ctx.task_id());
            let _g2 = m2_b.lock_at("t2_hold_m2:20").unwrap();
            b2.wait();
            m1_b.lock_at("t2_wait_m1:21").err()
        })
        .unwrap();

    while m1.waiter_count() < 1 || m2.waiter_count() < 1 {
        thread::yield_now();
    }

    let cycles = diag2.detect_cycles();
    assert_eq!(cycles.len(), 1);
    assert_eq!(cycles[0].edges.len(), 2);
    let cycle_dump = diag2.format_task_lock_dump(clock.now_ns(), DumpThresholds::default());
    assert!(cycle_dump.contains("confirmed wait cycle (2 edges)"));
    assert!(cycle_dump.contains("t1_wait_m2:11"));
    assert!(cycle_dump.contains("t2_wait_m1:21"));

    // Cancel T2 to break the cycle and verify stale edges retire cleanly!
    let t2_tid = t2_tid_slot.lock().unwrap().unwrap();
    scheduler_hooks().notify_task_interrupted(t2_tid, Interruption::Cancelled);

    assert_eq!(
        scope2.join_typed::<&'static str>(h1).unwrap(),
        "t1_finished"
    );
    assert_eq!(
        scope2.join_typed::<Option<MutexError>>(h2).unwrap(),
        Some(MutexError::Interrupted(Interruption::Cancelled))
    );
    assert!(diag2.detect_cycles().is_empty());
    assert!(matches!(scope2.drain(), ScopeExitOutcome::Normal));
    scope2.end();
}

#[test]
fn c_abi_mutex_single_and_multi() {
    run_in_fresh_task(|_| {
        let mut objects = [(); 3].map(|()| MaybeUninit::<RtMutex>::uninit());
        let [a, b, c] = objects.each_mut().map(MaybeUninit::as_mut_ptr);
        let list = [c, a, b];
        // SAFETY: Each lock is made once in room of its own, used while it
        // lives and ended once.
        unsafe {
            for mutex in list {
                rt_mutex_init(mutex);
            }
            assert_eq!(
                rt_mutex_lock(a, core::ptr::null(), 0),
                CallStatus::Ok.as_u8()
            );
            rt_mutex_unlock(a);

            assert_eq!(
                rt_mutex_lock_multi(list.as_ptr(), list.len(), core::ptr::null(), 0),
                CallStatus::Ok.as_u8()
            );
            rt_mutex_unlock_multi(list.as_ptr(), list.len());

            for mutex in list {
                rt_mutex_destroy(mutex);
            }
        }
    });
}

// ===========================================================================
// 6. `Semaphore` Conservation & Grant-Before-Resumption (historical design archive: `book/plan.md`)
// ===========================================================================

#[test]
fn semaphore_grant_before_resumption_withdrawal_and_try_acquire() {
    run_in_fresh_task(|_| {
        let gate = Semaphore::new(1);
        assert_eq!(gate.stats().available, 1);

        // Busy attempt when held returns `Busy` / `Ok(None)` with 0 work & 0 releases.
        let initial_permit = gate.acquire().unwrap();
        assert_eq!(gate.try_acquire(), PermitAttempt::Busy);
        let busy_work_calls = Arc::new(AtomicUsize::new(0));
        let bwc = Arc::clone(&busy_work_calls);
        let try_res = gate
            .try_with_permit(move || {
                bwc.fetch_add(1, Ordering::SeqCst);
                Ok(42)
            })
            .unwrap();
        assert_eq!(try_res, None);
        assert_eq!(busy_work_calls.load(Ordering::SeqCst), 0);

        // Grant before resumption: queue A and B on 1-permit gate!
        let a_tid_slot = Arc::new(StdMutex::new(None::<TaskId>));
        let a_paused = Signal::new();
        let allow_a_resume = Signal::new();
        let a_body_calls = Arc::new(AtomicUsize::new(0));
        let b_entered = Signal::new();

        let scope = Scope::begin(None);

        let g_a = gate.clone();
        let atid_w = Arc::clone(&a_tid_slot);
        let ap = Arc::clone(&a_paused);
        let aar = Arc::clone(&allow_a_resume);
        let abc = Arc::clone(&a_body_calls);
        let ha = scope
            .spawn_par_let(move |ctx| {
                *atid_w.lock().unwrap() = Some(ctx.task_id());
                g_a.with_permit_with_hooks(
                    || {},
                    move || {
                        ap.set();
                        aar.wait();
                    },
                    move || {
                        abc.fetch_add(1, Ordering::SeqCst);
                        Ok("a_ran")
                    },
                )
            })
            .unwrap();

        while gate.stats().queued_waiters < 1 {
            thread::yield_now();
        }

        let g_b = gate.clone();
        let be = Arc::clone(&b_entered);
        let hb = scope
            .spawn_par_let(move |_| {
                g_b.with_permit(move || {
                    be.set();
                    Ok("b_ran")
                })
                .unwrap()
            })
            .unwrap();

        while gate.stats().queued_waiters < 2 {
            thread::yield_now();
        }

        // Release initial permit -> directly grants to A (`in_transit == 1`)!
        drop(initial_permit);
        a_paused.wait();

        let st = gate.stats();
        assert_eq!(st.available + st.held + st.in_transit, st.capacity);
        assert_eq!(st.in_transit, 1);
        assert_eq!(st.available, 0);
        assert_eq!(st.held, 0);

        // Cancel A and send duplicate wakes while paused; B must NOT enter!
        let a_tid = a_tid_slot.lock().unwrap().unwrap();
        scheduler_hooks().notify_task_interrupted(a_tid, Interruption::Cancelled);
        scheduler_hooks().notify_task_interrupted(a_tid, Interruption::Cancelled);
        thread::sleep(Duration::from_millis(10));
        assert!(!b_entered.is_set());

        // Resume A -> skips body (0 calls), releases once -> admits B!
        allow_a_resume.set();

        assert_eq!(
            scope
                .join_typed::<Result<&'static str, Interruption>>(ha)
                .unwrap(),
            Err(Interruption::Cancelled)
        );
        assert_eq!(a_body_calls.load(Ordering::SeqCst), 0);
        assert_eq!(scope.join_typed::<&'static str>(hb).unwrap(), "b_ran");

        let final_st = gate.stats();
        assert_eq!(final_st.available, 1);
        assert_eq!(final_st.held, 0);
        assert_eq!(final_st.in_transit, 0);

        assert!(matches!(scope.drain(), ScopeExitOutcome::Normal));
        scope.end();

        // Withdrawal before grant: A withdraws while queued -> 0 releases owed,
        // B receives permit directly!
        let hold2 = gate.acquire().unwrap();
        let scope2 = Scope::begin(None);
        let a2_tid_slot = Arc::new(StdMutex::new(None::<TaskId>));
        let g_a2 = gate.clone();
        let a2_w = Arc::clone(&a2_tid_slot);
        let ha2 = scope2
            .spawn_par_let(move |ctx| {
                *a2_w.lock().unwrap() = Some(ctx.task_id());
                g_a2.with_permit(|| Ok(1))
            })
            .unwrap();
        while gate.stats().queued_waiters < 1 {
            thread::yield_now();
        }
        let g_b2 = gate.clone();
        let hb2 = scope2
            .spawn_par_let(move |_| g_b2.with_permit(|| Ok(2)).unwrap())
            .unwrap();
        while gate.stats().queued_waiters < 2 {
            thread::yield_now();
        }

        // Cancel A BEFORE release!
        let a2_tid = a2_tid_slot.lock().unwrap().unwrap();
        scheduler_hooks().notify_task_interrupted(a2_tid, Interruption::Cancelled);
        assert_eq!(
            scope2.join_typed::<Result<i32, Interruption>>(ha2).unwrap(),
            Err(Interruption::Cancelled)
        );

        drop(hold2);
        assert_eq!(scope2.join_typed::<i32>(hb2).unwrap(), 2);
        assert_eq!(gate.stats().available, 1);
        assert!(matches!(scope2.drain(), ScopeExitOutcome::Normal));
        scope2.end();
    });
}

// It waits for real time, which Miri does not provide.
#[cfg(not(miri))]
#[test]
fn a_limited_permit_wait_leaves_no_place_behind() {
    run_in_fresh_task(|_| {
        let gate = Semaphore::new(1);
        let held = gate.acquire().unwrap();
        assert!(matches!(gate.acquire_within(0), Err(NoPermit::TooLate)));
        assert!(matches!(gate.acquire_within(5), Err(NoPermit::TooLate)));
        assert_eq!(gate.stats().queued_waiters, 0);

        // The permit that a late task did not take goes to the next one.
        let scope = Scope::begin(None);
        let waiting = gate.clone();
        let next = scope
            .spawn_par_let(move |_| waiting.acquire_within(60_000).is_ok())
            .unwrap();
        while gate.stats().queued_waiters < 1 {
            thread::yield_now();
        }
        drop(held);
        assert!(scope.join_typed::<bool>(next).unwrap());
        assert!(matches!(scope.drain(), ScopeExitOutcome::Normal));
        scope.end();
        let stats = gate.stats();
        assert_eq!((stats.available, stats.held, stats.in_transit), (1, 0, 0));
    });
}

#[test]
fn c_abi_semaphore_operations() {
    run_in_fresh_task(|_| {
        let sem = rt_semaphore_new(1);
        // SAFETY: Valid handle from `rt_semaphore_new`.
        unsafe {
            assert_eq!(rt_semaphore_try_acquire(sem), 1);
            assert_eq!(rt_semaphore_try_acquire(sem), 0);
            rt_semaphore_release(sem);
            assert_eq!(rt_semaphore_acquire(sem), CallStatus::Ok.as_u8());
            assert_eq!(rt_semaphore_acquire_within(sem, -1), 0);
            rt_semaphore_release(sem);
            assert_eq!(rt_semaphore_acquire_within(sem, 1), 1);
            rt_semaphore_release(sem);
            rt_semaphore_free(sem);
        }
    });
}

// ===========================================================================
// 7. Internal `Channel` (`guide/src/stdlib/prelude.md#scoped`)
// ===========================================================================

#[test]
fn internal_channel_rendezvous_bounded_and_single_drop_on_rejection() {
    run_in_fresh_task(|_| {
        // Rendezvous (`capacity == 0`) commit & single-drop.
        let ch: Channel<DropTracker> = Channel::new(0);
        let drops = Arc::new(AtomicUsize::new(0));
        let scope = Scope::begin(None);

        let ch_s = ch.clone();
        let d_s = Arc::clone(&drops);
        let hs = scope
            .spawn_par_let(move |_| ch_s.send(DropTracker::new(d_s, 77)).is_ok())
            .unwrap();

        let item = ch.recv().unwrap();
        assert_eq!(item.value, 77);
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        drop(item);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert!(scope.join_typed::<bool>(hs).unwrap());

        // Pending -> Rejected on close: sender adopts & drops value exactly once!
        let ch_s2 = ch.clone();
        let d_s2 = Arc::clone(&drops);
        let sender_drops = Arc::new(AtomicUsize::new(0));
        let sd_clone = Arc::clone(&sender_drops);
        let hs2 = scope
            .spawn_par_let(move |_| match ch_s2.send(DropTracker::new(d_s2, 88)) {
                Err(ChannelSendError::Closed(rejected)) => {
                    assert_eq!(rejected.value, 88);
                    drop(rejected);
                    sd_clone.fetch_add(1, Ordering::SeqCst);
                    true
                }
                other => panic!("expected Closed(88), got {other:?}"),
            })
            .unwrap();

        thread::sleep(Duration::from_millis(10));
        ch.close();
        assert!(scope.join_typed::<bool>(hs2).unwrap());
        assert_eq!(sender_drops.load(Ordering::SeqCst), 1);
        assert_eq!(drops.load(Ordering::SeqCst), 2);
        assert!(matches!(scope.drain(), ScopeExitOutcome::Normal));
        scope.end();
    });
}

#[test]
fn c_abi_channel_drop_on_reject_vs_transfer_on_recv() {
    static C_DROPS: AtomicUsize = AtomicUsize::new(0);
    unsafe extern "C" fn count_drop(_word: usize) {
        C_DROPS.fetch_add(1, Ordering::SeqCst);
    }

    run_in_fresh_task(|_| {
        C_DROPS.store(0, Ordering::SeqCst);
        let ch = rt_channel_new(1);
        // SAFETY: Valid pointer from `rt_channel_new`.
        unsafe {
            assert_eq!(
                rt_channel_send(ch, 55, Some(count_drop)),
                CallStatus::Ok.as_u8()
            );
            let mut out: usize = 0;
            assert_eq!(rt_channel_recv(ch, &mut out), CallStatus::Ok.as_u8());
            assert_eq!(out, 55);
            assert_eq!(C_DROPS.load(Ordering::SeqCst), 0);

            rt_channel_close(ch);
            // Send on closed channel rejects and drops `word` exactly once!
            assert_eq!(
                rt_channel_send(ch, 66, Some(count_drop)),
                CallStatus::Err.as_u8()
            );
            assert_eq!(C_DROPS.load(Ordering::SeqCst), 1);
            rt_channel_free(ch);
        }
    });
}

// ===========================================================================
// 8. `Service<State>` Mailbox, Startup/Retry, Self-Call, & Lost Reply
// ===========================================================================

#[test]
fn service_startup_retry_duplicate_task_local_state_and_self_call() {
    // Task-local `!Send` state (`Rc<RefCell<...>>`) proving `State` never leaves
    // its owner task (`guide/src/stdlib/sync.md#servicestate-structured-actors`).
    struct ProfileCache {
        owner_tid: TaskId,
        entries: Rc<RefCell<HashMap<i64, String>>>,
    }

    run_in_fresh_task(|_| {
        let profiles = Service::<ProfileCache>::with_capacity(1);

        // Call before readiness -> Unavailable (0 invocations).
        let before = profiles.call(|c| c.entries.borrow().len());
        assert_eq!(
            before,
            Err(ServiceCallError::Service(ServiceError::Unavailable))
        );

        let scope = Scope::begin(None);

        // Fallible startup: first attempt fails -> failed owner joined & handle reset for retry!
        let failed_owner_cleaned = Arc::new(AtomicBool::new(false));
        let foc = Arc::clone(&failed_owner_cleaned);
        let init_err = profiles.serve(&scope, move || -> Result<ProfileCache, &'static str> {
            foc.store(true, Ordering::SeqCst);
            Err("db_unavailable")
        });
        assert_eq!(
            init_err,
            Err(StartupError::Initialization("db_unavailable"))
        );
        assert!(failed_owner_cleaned.load(Ordering::SeqCst));

        // Retry succeeds!
        profiles
            .serve(&scope, || -> Result<ProfileCache, &'static str> {
                Ok(ProfileCache {
                    owner_tid: scheduler_hooks().current_task_id(),
                    entries: Rc::new(RefCell::new(HashMap::new())),
                })
            })
            .unwrap();

        // Duplicate `serve` -> Service(Unavailable) skipping factory (0 invocations)!
        let dup_factory_calls = Arc::new(AtomicUsize::new(0));
        let dfc = Arc::clone(&dup_factory_calls);
        let dup = profiles.serve(&scope, move || -> Result<ProfileCache, &'static str> {
            dfc.fetch_add(1, Ordering::SeqCst);
            Err("never_runs")
        });
        assert_eq!(dup, Err(StartupError::Service(ServiceError::Unavailable)));
        assert_eq!(dup_factory_calls.load(Ordering::SeqCst), 0);

        // Typed calls across aliases all execute on the SAME owner task!
        let alias = profiles.clone();
        profiles
            .call(|cache| {
                assert_eq!(cache.owner_tid, scheduler_hooks().current_task_id());
                cache.entries.borrow_mut().insert(42, "Ada".to_string());
            })
            .unwrap();
        let saved: Option<String> = alias
            .call(|cache| {
                assert_eq!(cache.owner_tid, scheduler_hooks().current_task_id());
                cache.entries.borrow().get(&42).cloned()
            })
            .unwrap();
        assert_eq!(saved.as_deref(), Some("Ada"));

        let removed: bool = profiles
            .call(|cache| cache.entries.borrow_mut().remove(&42).is_some())
            .unwrap();
        assert!(removed);
        assert_eq!(
            alias
                .call(|cache| cache.entries.borrow().get(&42).cloned())
                .unwrap(),
            None
        );

        // Synchronous self-call from owner task with a FULL mailbox (`capacity == 1`)!
        // Fill mailbox capacity = 1 while owner is running, then have owner call itself ->
        // MUST fail immediately with `Unavailable` without waiting for capacity!
        let owner_in_call = Signal::new();
        let mailbox_full = Signal::new();
        let oic = Arc::clone(&owner_in_call);
        let mf = Arc::clone(&mailbox_full);
        let self_handle = profiles.clone();

        let self_call_caller = scope
            .spawn_par_let(move |_| {
                profiles
                    .call(move |_| {
                        oic.set();
                        mf.wait();
                        // Now mailbox is full (1 queued caller)! Self-call MUST fail immediately!
                        self_handle.call(|_| 123_i32)
                    })
                    .unwrap()
            })
            .unwrap();

        owner_in_call.wait();

        // Enqueue 1 request to fill capacity=1.
        let filler_handle = alias.clone();
        let filler_h = scope
            .spawn_par_let(move |_| filler_handle.call(|_| 999_i32).unwrap())
            .unwrap();
        thread::sleep(Duration::from_millis(10));
        mailbox_full.set();

        let self_res = scope
            .join_typed::<Result<i32, ServiceCallError>>(self_call_caller)
            .unwrap();
        assert_eq!(
            self_res,
            Err(ServiceCallError::Service(ServiceError::Unavailable))
        );
        assert_eq!(scope.join_typed::<i32>(filler_h).unwrap(), 999);

        // Scope exit shuts down service; retained handle stays permanently `.closed`!
        assert!(matches!(scope.drain(), ScopeExitOutcome::Normal));
        scope.end();
        assert!(alias.is_closed());
        assert_eq!(
            alias.call(|_| 1),
            Err(ServiceCallError::Service(ServiceError::Closed))
        );
    });
}

#[test]
fn service_lost_reply_closed_outcome_unknown_preserved_reply_and_abandoned_drop() {
    // historical design archive: `book/plan.md` lines 570–588:
    // 1. Shutdown before dispatch (both waiting for capacity and queued) -> `.closed` (0 invocations).
    // 2. Shutdown after dispatch before reply -> `.outcomeUnknown`, late reply dropped ONCE!
    // 3. Reply published BEFORE shutdown with delayed caller resumption -> preserved `Ok(reply)`!
    // 4. Caller cancelled after dispatch -> late reply dropped ONCE, update persists!
    run_in_fresh_task(|_| {
        // --- Scenarios 1 & 2: closed vs outcomeUnknown from caller outside service scope ---
        let service = Service::<i64>::with_capacity(1);
        let svc_scope = Scope::begin(None);
        service
            .serve(&svc_scope, || -> Result<i64, ()> { Ok(0) })
            .unwrap();

        let in_flight_dispatched = Signal::new();
        let allow_in_flight_finish = Signal::new();
        let late_drops = Arc::new(AtomicUsize::new(0));
        let queued_invocations = Arc::new(AtomicUsize::new(0));
        let cap_invocations = Arc::new(AtomicUsize::new(0));

        // External caller scope (outside `svc_scope`).
        let ext_scope = Scope::begin(None);

        // Call 1: Dispatched and paused after durable write (`*state += 1`).
        let s1 = service.clone();
        let ifd = Arc::clone(&in_flight_dispatched);
        let aif = Arc::clone(&allow_in_flight_finish);
        let ld = Arc::clone(&late_drops);
        let h_in_flight = ext_scope
            .spawn_par_let(move |_| {
                s1.call(move |state| {
                    *state += 1;
                    ifd.set();
                    aif.wait();
                    DropTracker::new(ld, *state as usize)
                })
            })
            .unwrap();

        in_flight_dispatched.wait();

        // Call 2: Sits in the bounded queue (capacity = 1).
        let s2 = service.clone();
        let qi = Arc::clone(&queued_invocations);
        let h_queued = ext_scope
            .spawn_par_let(move |_| {
                s2.call(move |_| {
                    qi.fetch_add(1, Ordering::SeqCst);
                    2_i32
                })
            })
            .unwrap();

        thread::sleep(Duration::from_millis(10));

        // Call 3: Parks waiting for capacity!
        let s3 = service.clone();
        let ci = Arc::clone(&cap_invocations);
        let h_cap = ext_scope
            .spawn_par_let(move |_| {
                s3.call(move |_| {
                    ci.fetch_add(1, Ordering::SeqCst);
                    3_i32
                })
            })
            .unwrap();

        thread::sleep(Duration::from_millis(10));

        // Initiate service scope shutdown while Call 1 is paused mid-dispatch!
        svc_scope.cancel();

        // Call 2 (queued) & Call 3 (waiting for capacity) MUST get `.closed` with 0 invocations!
        assert_eq!(
            ext_scope
                .join_typed::<Result<i32, ServiceCallError>>(h_queued)
                .unwrap(),
            Err(ServiceCallError::Service(ServiceError::Closed))
        );
        assert_eq!(
            ext_scope
                .join_typed::<Result<i32, ServiceCallError>>(h_cap)
                .unwrap(),
            Err(ServiceCallError::Service(ServiceError::Closed))
        );
        assert_eq!(queued_invocations.load(Ordering::SeqCst), 0);
        assert_eq!(cap_invocations.load(Ordering::SeqCst), 0);

        // Call 1 (dispatched, paused before reply) MUST get `.outcomeUnknown` immediately!
        let in_flight_res = ext_scope
            .join_typed::<Result<DropTracker, ServiceCallError>>(h_in_flight)
            .unwrap();
        assert!(matches!(
            in_flight_res,
            Err(ServiceCallError::Service(ServiceError::OutcomeUnknown))
        ));

        // Now let Call 1's owner finish -> late reply dropped ONCE and owner drains cleanly!
        allow_in_flight_finish.set();
        assert!(matches!(svc_scope.drain(), ScopeExitOutcome::Normal));
        svc_scope.end();
        assert_eq!(late_drops.load(Ordering::SeqCst), 1);

        assert!(matches!(ext_scope.drain(), ScopeExitOutcome::Normal));
        ext_scope.end();

        // --- Scenario 3: Reply published BEFORE shutdown survives delayed caller resumption ---
        let svc2 = Service::<i64>::new();
        let svc2_scope = Scope::begin(None);
        svc2.serve(&svc2_scope, || -> Result<i64, ()> { Ok(10) })
            .unwrap();

        let reply_ready_and_caller_paused = Signal::new();
        let shutdown_done = Signal::new();
        let rrcp = Arc::clone(&reply_ready_and_caller_paused);
        let sd = Arc::clone(&shutdown_done);

        let ext2 = Scope::begin(None);
        let s2_call = svc2.clone();
        let h_preserved = ext2
            .spawn_par_let(move |_| {
                s2_call.call_with_hooks(
                    move || {
                        // Delay caller resumption until AFTER service shuts down!
                        rrcp.set();
                        sd.wait();
                    },
                    |state| {
                        *state += 5;
                        Result::<i64, &'static str>::Err("domain_err_preserved")
                    },
                )
            })
            .unwrap();

        reply_ready_and_caller_paused.wait();
        assert!(matches!(svc2_scope.drain(), ScopeExitOutcome::Normal));
        svc2_scope.end();
        shutdown_done.set();

        let preserved = ext2
            .join_typed::<Result<Result<i64, &'static str>, ServiceCallError>>(h_preserved)
            .unwrap();
        assert_eq!(preserved, Ok(Err("domain_err_preserved")));
        assert!(matches!(ext2.drain(), ScopeExitOutcome::Normal));
        ext2.end();

        // --- Scenario 4: Abandoned caller wait after dispatch drops late reply ONCE ---
        let svc3 = Service::<i64>::new();
        let svc3_scope = Scope::begin(None);
        svc3.serve(&svc3_scope, || -> Result<i64, ()> { Ok(0) })
            .unwrap();

        let dispatched = Signal::new();
        let allow_finish = Signal::new();
        let abandoned_drops = Arc::new(AtomicUsize::new(0));
        let caller_tid_slot = Arc::new(StdMutex::new(None::<TaskId>));

        let ext3 = Scope::begin(None);
        let s3_call = svc3.clone();
        let disp = Arc::clone(&dispatched);
        let af = Arc::clone(&allow_finish);
        let ad = Arc::clone(&abandoned_drops);
        let ctid_w = Arc::clone(&caller_tid_slot);
        let h_abandoned = ext3
            .spawn_par_let(move |ctx| {
                *ctid_w.lock().unwrap() = Some(ctx.task_id());
                s3_call.call(move |state| {
                    disp.set();
                    af.wait();
                    *state = 777;
                    DropTracker::new(ad, 777)
                })
            })
            .unwrap();

        dispatched.wait();
        let ctid = caller_tid_slot.lock().unwrap().unwrap();
        scheduler_hooks().notify_task_interrupted(ctid, Interruption::Cancelled);
        let ab_res = ext3
            .join_typed::<Result<DropTracker, ServiceCallError>>(h_abandoned)
            .unwrap();
        assert!(matches!(
            ab_res,
            Err(ServiceCallError::Interrupted(Interruption::Cancelled))
        ));

        // Let owner complete: late reply drops ONCE and new caller observes updated state `777`!
        allow_finish.set();
        let observed = svc3.call(|state| *state).unwrap();
        assert_eq!(observed, 777);
        assert_eq!(abandoned_drops.load(Ordering::SeqCst), 1);

        assert!(matches!(svc3_scope.drain(), ScopeExitOutcome::Normal));
        svc3_scope.end();
        assert!(matches!(ext3.drain(), ScopeExitOutcome::Normal));
        ext3.end();
    });
}

#[test]
fn service_shutdown_racing_successful_open_drops_state_once_on_owner() {
    run_in_fresh_task(|_| {
        let state_drops = Arc::new(AtomicUsize::new(0));
        let owner_tid_slot = Arc::new(StdMutex::new(None::<TaskId>));
        let drop_tid_slot = Arc::new(StdMutex::new(None::<TaskId>));

        struct TrackedState {
            drops: Arc<AtomicUsize>,
            drop_tid: Arc<StdMutex<Option<TaskId>>>,
        }
        impl Drop for TrackedState {
            fn drop(&mut self) {
                self.drops.fetch_add(1, Ordering::SeqCst);
                *self.drop_tid.lock().unwrap() = Some(scheduler_hooks().current_task_id());
            }
        }

        let service = Service::<TrackedState>::new();
        let scope = Scope::begin(None);

        let factory_entered = Signal::new();
        let allow_factory_return = Signal::new();
        let fe = Arc::clone(&factory_entered);
        let afr = Arc::clone(&allow_factory_return);
        let sd = Arc::clone(&state_drops);
        let otid = Arc::clone(&owner_tid_slot);
        let dtid = Arc::clone(&drop_tid_slot);

        let s_bg = service.clone();
        let scope_bg = Arc::clone(&scope);
        let starter = thread::spawn(move || {
            s_bg.serve(&scope_bg, move || -> Result<TrackedState, ()> {
                *otid.lock().unwrap() = Some(scheduler_hooks().current_task_id());
                fe.set();
                afr.wait();
                Ok(TrackedState {
                    drops: sd,
                    drop_tid: dtid,
                })
            })
        });

        factory_entered.wait();
        // While opening, calls MUST return Unavailable!
        assert_eq!(
            service.call(|_| 1),
            Err(ServiceCallError::Service(ServiceError::Unavailable))
        );

        // Close service BEFORE factory returns!
        service.close();
        allow_factory_return.set();

        let serve_res = starter.join().unwrap();
        assert_eq!(serve_res, Err(StartupError::Service(ServiceError::Closed)));

        assert!(matches!(scope.drain(), ScopeExitOutcome::Normal));
        scope.end();

        // State was dropped exactly ONCE on the owner task!
        assert_eq!(state_drops.load(Ordering::SeqCst), 1);
        assert_eq!(
            *drop_tid_slot.lock().unwrap(),
            *owner_tid_slot.lock().unwrap()
        );
    });
}

#[test]
fn c_abi_service_serve_call_and_close() {
    static STATE_DROPS: AtomicUsize = AtomicUsize::new(0);

    unsafe extern "C" fn make_state(
        _ctx: *mut u8,
        out_state: *mut usize,
        _out_err: *mut usize,
    ) -> u8 {
        // SAFETY: `out_state` is writable.
        unsafe { *out_state = 100 };
        CallStatus::Ok.as_u8()
    }

    unsafe extern "C" fn drop_state(_state: usize) {
        STATE_DROPS.fetch_add(1, Ordering::SeqCst);
    }

    unsafe extern "C" fn add_work(state_word: usize, ctx: *mut u8, out_reply: *mut usize) -> u8 {
        // SAFETY: `out_reply` is writable.
        unsafe { *out_reply = state_word + ctx.addr() };
        CallStatus::Ok.as_u8()
    }

    run_in_fresh_task(|_| {
        STATE_DROPS.store(0, Ordering::SeqCst);
        // SAFETY: Valid FFI handles and pointers.
        unsafe {
            let scope = rt_scope_begin(std::ptr::null_mut());
            let svc = rt_service_new(4);

            let mut err_kind: u8 = 0;
            let mut err_word: usize = 0;
            assert_eq!(
                rt_service_serve(
                    svc,
                    scope,
                    make_state,
                    std::ptr::null_mut(),
                    Some(drop_state),
                    &mut err_kind,
                    &mut err_word,
                ),
                CallStatus::Ok.as_u8()
            );

            let mut reply: usize = 0;
            assert_eq!(
                rt_service_call(
                    svc,
                    add_work,
                    std::ptr::without_provenance_mut(23),
                    None,
                    &mut reply,
                    &mut err_kind,
                ),
                CallStatus::Ok.as_u8()
            );
            assert_eq!(reply, 123);

            rt_service_close(svc);
            assert_eq!(
                rt_scope_drain(scope, std::ptr::null_mut()),
                CallStatus::Ok.as_u8()
            );
            rt_scope_end(scope);
            assert_eq!(STATE_DROPS.load(Ordering::SeqCst), 1);

            // Call after close reports Closed (err_kind == 2).
            assert_eq!(
                rt_service_call(
                    svc,
                    add_work,
                    std::ptr::without_provenance_mut(1),
                    None,
                    &mut reply,
                    &mut err_kind,
                ),
                CallStatus::Err.as_u8()
            );
            assert_eq!(err_kind, 2);

            rt_service_free(svc);
        }
    });
}

#[test]
fn cancellation_ancestor_during_drain_overrides_local_recovery() {
    run_in_fresh_task(|tid| {
        let stop = Cancellation::new();
        let in_drain = Signal::new();
        let allow_drain_finish = Signal::new();
        let id_bg = Arc::clone(&in_drain);
        let adf_bg = Arc::clone(&allow_drain_finish);

        let canceller = thread::spawn(move || {
            id_bg.wait();
            scheduler_hooks().notify_task_interrupted(tid, Interruption::Cancelled);
            adf_bg.set();
        });

        let id_child = Arc::clone(&in_drain);
        let adf_child = Arc::clone(&allow_drain_finish);
        let child_entered = Signal::new();
        let ce = Arc::clone(&child_entered);
        let out = with_cancellation(&stop, None, |boundary| {
            boundary.spawn(move |_| {
                ce.set();
                let _ = park_until_interrupted();
                id_child.set();
                adf_child.wait();
            });
            child_entered.wait();
            // Body finishes normally, but ancestor cancels while `boundary` drains!
            BodyOutcome::<i32, &'static str>::Result(Ok(123))
        });

        canceller.join().unwrap();
        assert_eq!(
            out,
            WithCancellationOutcome::AncestorInterrupted(Interruption::Cancelled)
        );
    });
}

#[test]
fn with_scope_drains_children_before_return() {
    run_in_fresh_task(|_| {
        // 1. Joined `par let` children all run and complete before return.
        let counter = AtomicInt::new(0);
        let res = with_scope(None, |scope| {
            let mut handles = Vec::new();
            for _ in 0..8 {
                let c = counter.clone();
                handles.push(scope.spawn_par_let(move |_| c.add(1)).unwrap());
            }
            for h in handles {
                let _ = scope.join_typed::<i64>(h).unwrap();
            }
            "ok"
        });
        assert_eq!(res.unwrap(), "ok");
        assert_eq!(counter.read(), 8);

        // 2. Normal `with_scope` exit (`!scope_cancelled`) waits for already-started
        // `scope.spawn` children to complete WITHOUT spuriously cancelling them!
        let started_normal = Arc::new(Barrier::new(5));
        let completed_uncancelled = AtomicInt::new(0);
        let saw_spurious_cancel = Arc::new(AtomicBool::new(false));
        let res_normal = with_scope(None, |scope| {
            for _ in 0..4 {
                let b = Arc::clone(&started_normal);
                let done = completed_uncancelled.clone();
                let spurious = Arc::clone(&saw_spurious_cancel);
                scope.spawn(move |ctx| {
                    // Synchronize so all 4 children are guaranteed `slot.started == true`
                    // before the parent body returns normally and enters `Scope::drain()`.
                    b.wait();
                    thread::sleep(Duration::from_millis(15));
                    if ctx.is_cancelled() || scheduler_hooks().check_interruption().is_some() {
                        spurious.store(true, Ordering::SeqCst);
                    }
                    let _ = done.add(1);
                });
            }
            started_normal.wait();
            "normal_done"
        });
        assert_eq!(res_normal.unwrap(), "normal_done");
        assert!(!saw_spurious_cancel.load(Ordering::SeqCst));
        assert_eq!(completed_uncancelled.read(), 4);

        // 3. Explicitly cancelled `with_scope` cancels unjoined stragglers and
        // completely drains them before returning (no surviving child).
        let started = Arc::new(Barrier::new(5));
        let cleaned = AtomicInt::new(0);
        let res2 = with_scope(None, |scope| {
            for _ in 0..4 {
                let b = Arc::clone(&started);
                let cl = cleaned.clone();
                scope.spawn(move |_| {
                    b.wait();
                    let _ = park_until_interrupted();
                    let _ = cl.add(1);
                });
            }
            started.wait();
            scope.cancel();
            "drained"
        });
        assert_eq!(res2.unwrap(), "drained");
        assert_eq!(cleaned.read(), 4);
    });
}

// ===========================================================================
// 9. Verifier Audit Regression Tests (Fixes 1–4)
// ===========================================================================

#[test]
fn late_targeted_notify_after_scope_exit_does_not_poison_task() {
    // Regression for Fix #1: a preempted timer/cancel thread calling
    // `notify_owner_targeted()` AFTER `scope.drain()`/`scope.end()` must NOT
    // insert a ghost `Targeted(dead_scope_id)` into the task's interrupts.
    run_in_fresh_task(|_| {
        let scope = Scope::begin(None);
        assert!(matches!(scope.drain(), ScopeExitOutcome::Normal));
        scope.end();

        // Simulate late timer / cancel delivery after scope exit!
        scope.notify_owner_targeted();

        // Task must NOT be poisoned with a ghost interruption!
        assert_eq!(scheduler_hooks().check_interruption(), None);
        let m = Mutex::new(42_i32);
        assert_eq!(m.read().unwrap(), 42);
        let ch = Channel::new(1);
        ch.send(7_i32).unwrap();
        assert_eq!(ch.recv().unwrap(), 7);
    });
}

#[test]
fn service_failed_startup_scope_exit_does_not_close_retried_service() {
    // Regression for Fix #2:
    // Case A: Failed startup in `scope1`, retried in `scope2`, THEN `scope1`
    // exits -> `scope1`'s stale cancel hook MUST NOT close `scope2`'s service!
    run_in_fresh_task(|_| {
        let svc = Service::<i64>::new();
        let scope1 = Scope::begin(None);
        assert_eq!(
            svc.serve(&scope1, || -> Result<i64, &'static str> { Err("boom") }),
            Err(StartupError::Initialization("boom"))
        );

        let scope2 = Scope::begin(None);
        svc.serve(&scope2, || -> Result<i64, &'static str> { Ok(42) })
            .unwrap();

        // Exiting `scope1` must leave `scope2`'s running service untouched!
        assert!(matches!(scope1.drain(), ScopeExitOutcome::Normal));
        scope1.end();

        assert!(svc.is_running());
        assert_eq!(svc.call(|s| *s).unwrap(), 42);

        assert!(matches!(scope2.drain(), ScopeExitOutcome::Normal));
        scope2.end();
        assert!(svc.is_closed());
    });

    // Case B: Failed startup in `scope1`, `scope1` exits BEFORE retry ->
    // handle stays `Idle` and retry in `scope2` succeeds!
    run_in_fresh_task(|_| {
        let svc = Service::<i64>::new();
        let scope1 = Scope::begin(None);
        assert_eq!(
            svc.serve(&scope1, || -> Result<i64, &'static str> { Err("boom") }),
            Err(StartupError::Initialization("boom"))
        );
        assert!(matches!(scope1.drain(), ScopeExitOutcome::Normal));
        scope1.end();

        assert!(!svc.is_closed());
        let scope2 = Scope::begin(None);
        svc.serve(&scope2, || -> Result<i64, &'static str> { Ok(99) })
            .unwrap();
        assert_eq!(svc.call(|s| *s).unwrap(), 99);
        assert!(matches!(scope2.drain(), ScopeExitOutcome::Normal));
        scope2.end();
    });
}

#[test]
fn service_serve_caller_interrupted_cancels_owner_and_prevents_running() {
    // Regression for Fix #3: if the caller waiting inside `Service::serve` is
    // interrupted before `make_state()` finishes, `serve` closes the startup
    // generation so the owner cannot transition `Starting -> Running` later!
    run_in_fresh_task(|caller_tid| {
        let state_drops = Arc::new(AtomicUsize::new(0));
        let factory_entered = Signal::new();
        let allow_factory_return = Signal::new();

        let svc = Service::<DropTracker>::new();
        let scope = Scope::begin(None);

        let fe = Arc::clone(&factory_entered);
        let afr = Arc::clone(&allow_factory_return);
        let sd = Arc::clone(&state_drops);

        // Interrupt caller from background thread once factory is running.
        let fe_bg = Arc::clone(&factory_entered);
        let canceller = thread::spawn(move || {
            fe_bg.wait();
            scheduler_hooks().notify_task_interrupted(caller_tid, Interruption::Cancelled);
        });

        let serve_res = svc.serve(&scope, move || -> Result<DropTracker, ()> {
            fe.set();
            afr.wait();
            Ok(DropTracker::new(sd, 1))
        });

        canceller.join().unwrap();
        assert_eq!(serve_res, Err(StartupError::Service(ServiceError::Closed)));
        assert!(svc.is_closed());

        // Now allow factory to return `Ok(state)` -> owner sees `Closed`,
        // drops state once, NEVER transitions to `Running`!
        allow_factory_return.set();
        assert!(matches!(
            scope.drain(),
            ScopeExitOutcome::Interrupted(Interruption::Cancelled)
        ));
        scope.end();

        assert!(!svc.is_running());
        assert!(svc.is_closed());
        assert_eq!(state_drops.load(Ordering::SeqCst), 1);
        assert_eq!(
            svc.call(|t| t.value),
            Err(ServiceCallError::Interrupted(Interruption::Cancelled))
        );
        run_in_fresh_task(move |_| {
            assert_eq!(
                svc.call(|t| t.value),
                Err(ServiceCallError::Service(ServiceError::Closed))
            );
        });
    });
}

#[test]
fn masked_scope_join_waits_for_child_despite_sibling_first_error() {
    // Regression for Fix #4: `Scope::join` inside `CancelMaskGuard` MUST NOT
    // return early with `Interrupted(Targeted(scope_id))` when a sibling has
    // already set `first_error` on `scope`!
    run_in_fresh_task(|_| {
        let scope = Scope::begin(None);
        let c2_entered = Signal::new();
        let err_recorded = Signal::new();
        let allow_c2_finish = Signal::new();

        let c2e = Arc::clone(&c2_entered);
        let ac2 = Arc::clone(&allow_c2_finish);
        let c2 = scope
            .spawn_par_let(move |_| {
                c2e.set();
                ac2.wait();
                555_i32
            })
            .unwrap();
        c2_entered.wait();

        let er = Arc::clone(&err_recorded);
        let _c1 = scope
            .spawn_par_let_fallible::<(), &'static str, _>(move |ctx| {
                ctx.signal_err();
                er.set();
                Err("sibling_err")
            })
            .unwrap();

        err_recorded.wait();

        // Release c2 shortly after entering masked join.
        let ac2_rel = Arc::clone(&allow_c2_finish);
        let releaser = thread::spawn(move || {
            thread::sleep(Duration::from_millis(10));
            ac2_rel.set();
        });

        {
            let _mask = CancelMaskGuard::enter();
            let val = scope.join_typed::<i32>(c2).unwrap();
            assert_eq!(val, 555);
        }

        releaser.join().unwrap();
        let exit = scope.drain();
        scope.end();
        match exit {
            ScopeExitOutcome::Error(p) => {
                assert_eq!(p.into_typed::<&'static str>().unwrap(), "sibling_err");
            }
            other => panic!("expected sibling_err, got {other:?}"),
        }
    });
}

#[test]
fn rt_service_call_closure_early_return_on_cancel_avoids_uaf_and_drops_uninvoked_env() {
    use finch_abi::{OUTCOME_HEADER_SIZE, ObjHeader, TypeDesc, TypeFlags};
    use finch_rt::arc::header::{rt_alloc_obj, rt_make_shared, rt_rc_dec};
    use finch_rt::collections::{ElemOps, array_elem_ops_copy, array_elem_ops_rc};
    use finch_rt::sync::{rt_service_call_closure, rt_service_serve_closure};

    #[repr(C)]
    struct Reply {
        handle: *mut ObjHeader,
        words: [u64; 3],
    }
    const _: () = assert!(size_of::<Reply>() == 32);
    static RESULT_OPS: ElemOps = array_elem_ops_copy::<[usize; 2]>();
    static STATE_OPS: ElemOps = array_elem_ops_copy::<usize>();
    static ERROR_OPS: ElemOps = array_elem_ops_copy::<()>();
    // The only ARC field is at offset zero, so the existing retain, release
    // and visitor callbacks work on the entire 32-byte slot.
    static REPLY_OPS: ElemOps = ElemOps {
        elem_size: size_of::<Reply>(),
        elem_align: align_of::<Reply>(),
        ..array_elem_ops_rc()
    };

    static ENV_DROPS: AtomicUsize = AtomicUsize::new(0);
    static REPLY_DROPS: AtomicUsize = AtomicUsize::new(0);
    static OBSERVED_STATE: AtomicUsize = AtomicUsize::new(0);
    static WORK_ENTERED: AtomicBool = AtomicBool::new(false);
    static ALLOW_WORK_FINISH: AtomicBool = AtomicBool::new(false);
    static WORK_COMPLETED: AtomicBool = AtomicBool::new(false);

    extern "C" fn env_drop(_payload: *mut u8) {
        ENV_DROPS.fetch_add(1, Ordering::SeqCst);
    }

    extern "C" fn reply_drop(_payload: *mut u8) {
        REPLY_DROPS.fetch_add(1, Ordering::SeqCst);
    }

    static ENV_DESC: TypeDesc = TypeDesc {
        type_id: 0x5356_4345_4E56_0001,
        size: finch_abi::OBJ_HEADER_SIZE + 8,
        align: 8,
        payload_offset: finch_abi::OBJ_HEADER_SIZE,
        flags: TypeFlags::IS_CLASS
            .union(TypeFlags::SHAREABLE)
            .union(TypeFlags::HAS_DROP),
        drop_hook: Some(env_drop),
        destroy_fields: None,
        visit_strong: None,
        promote_children: None,
    };

    static REPLY_DESC: TypeDesc = TypeDesc {
        type_id: 0x5356_4345_4E56_0002,
        drop_hook: Some(reply_drop),
        ..ENV_DESC
    };

    // SAFETY: The caller provides an aligned Result slot and transfers any non-null environment.
    unsafe extern "C" fn factory_ok(outcome_ptr: *mut u8, env_ptr: *mut u8) -> u8 {
        if !env_ptr.is_null() {
            // SAFETY: Compiled closures consume their transferred `env_ptr`.
            unsafe { rt_rc_dec(env_ptr.cast()) };
        }
        // SAFETY: RESULT_OPS reserves two words for the tag and scalar payload.
        unsafe {
            outcome_ptr
                .add(OUTCOME_HEADER_SIZE)
                .cast::<[usize; 2]>()
                .write([0, 0x1234]);
        }
        CallStatus::Ok.as_u8()
    }

    // SAFETY: The caller transfers one environment and one scalar argument and
    // keeps the aligned outcome storage alive until the thunk finishes.
    unsafe extern "C" fn slow_work(
        outcome_ptr: *mut u8,
        env_ptr: *mut u8,
        state_slot: *mut u8,
    ) -> u8 {
        WORK_ENTERED.store(true, Ordering::SeqCst);
        while !ALLOW_WORK_FINISH.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(2));
        }
        // The caller has already unwound. Both slots must still be owned by the
        // service task. Transfer the handle into the reply without releasing it.
        // SAFETY: STATE_OPS describes one initialized word. REPLY_OPS covers a
        // complete Reply, and the fresh handle uses a static class descriptor.
        unsafe {
            OBSERVED_STATE.store(state_slot.cast::<usize>().read(), Ordering::SeqCst);
            outcome_ptr
                .add(OUTCOME_HEADER_SIZE)
                .cast::<Reply>()
                .write(Reply {
                    handle: rt_alloc_obj(&REPLY_DESC),
                    words: [
                        0xDEAD_BEEF_CAFE_0001,
                        0xDEAD_BEEF_CAFE_0002,
                        0xDEAD_BEEF_CAFE_0003,
                    ],
                });
            if !env_ptr.is_null() {
                rt_rc_dec(env_ptr.cast());
            }
        }
        WORK_COMPLETED.store(true, Ordering::SeqCst);
        CallStatus::Ok.as_u8()
    }

    // SAFETY: This sentinel must never be invoked and dereferences no pointers.
    unsafe extern "C" fn never_called(_outcome: *mut u8, _env: *mut u8, _state: *mut u8) -> u8 {
        panic!("work closure must not run on closed/idle service");
    }

    run_in_fresh_task(|_| {
        ENV_DROPS.store(0, Ordering::SeqCst);
        REPLY_DROPS.store(0, Ordering::SeqCst);
        OBSERVED_STATE.store(0, Ordering::SeqCst);
        WORK_ENTERED.store(false, Ordering::SeqCst);
        ALLOW_WORK_FINISH.store(false, Ordering::SeqCst);
        WORK_COMPLETED.store(false, Ordering::SeqCst);

        // 1. Rejected call on idle service must release caller's transferred `env_ptr`!
        let idle_svc = rt_service_new(4);
        // SAFETY: `ENV_DESC` is a valid static descriptor.
        let idle_env = unsafe { rt_alloc_obj(&ENV_DESC) };
        // SAFETY: `idle_env` is a valid live ARC header.
        unsafe { rt_make_shared(idle_env) };
        let mut err_kind: u8 = 0;
        let mut reply = [0u64; 4];
        // SAFETY: `idle_svc`, `never_called`, `idle_env`, `reply`, `err_kind` satisfy contract.
        let st_idle = unsafe {
            rt_service_call_closure(
                idle_svc,
                never_called,
                idle_env.cast::<u8>(),
                &REPLY_OPS,
                reply.as_mut_ptr().cast(),
                &mut err_kind,
            )
        };
        assert_eq!(st_idle, CallStatus::Err.as_u8());
        assert_eq!(err_kind, 1, "expected ServiceError::Unavailable");
        assert_eq!(
            ENV_DROPS.load(Ordering::SeqCst),
            1,
            "rejected call must drop uninvoked env_ptr once"
        );
        // SAFETY: `idle_svc` was allocated by `rt_service_new`.
        unsafe { rt_service_free(idle_svc) };

        // 2. Active service: cancel caller while owner is mid-flight inside `slow_work`,
        // unwind caller's stack frame completely, THEN let owner finish writing its reply!
        // SAFETY: null parent scope begins a fresh root scope.
        let scope = unsafe { rt_scope_begin(std::ptr::null_mut()) };
        let svc = rt_service_new(4);
        let mut serve_err: u8 = 0;
        // SAFETY: `svc`, `scope`, `factory_ok`, `serve_err` satisfy contract.
        let serve_st = unsafe {
            rt_service_serve_closure(
                svc,
                scope,
                factory_ok,
                std::ptr::null_mut(),
                &RESULT_OPS,
                size_of::<usize>(),
                &STATE_OPS,
                &ERROR_OPS,
                &mut serve_err,
                std::ptr::null_mut(),
            )
        };
        assert_eq!(serve_st, CallStatus::Ok.as_u8());

        struct SendPtr<T>(*mut T);
        // SAFETY: Test transfers pointers to live `RtService` and shared ARC env across threads.
        unsafe impl<T> Send for SendPtr<T> {}

        #[inline(never)]
        fn call_on_inner_stack_frame(
            svc_ptr: *mut finch_rt::sync::RtService,
            env_ptr: *mut u8,
        ) -> u8 {
            let mut stack_reply = [0xAAAA_AAAA_AAAA_AAAAu64; 4];
            let mut stack_err: u8 = 0;
            // SAFETY: `svc_ptr` and `env_ptr` are valid live pointers for this call.
            unsafe {
                rt_service_call_closure(
                    svc_ptr,
                    slow_work,
                    env_ptr,
                    &REPLY_OPS,
                    stack_reply.as_mut_ptr().cast(),
                    &mut stack_err,
                )
            }
        }

        // SAFETY: `ENV_DESC` is a valid static descriptor.
        let work_env = unsafe { rt_alloc_obj(&ENV_DESC) };
        // SAFETY: `work_env` is a valid live ARC header.
        unsafe { rt_make_shared(work_env) };

        let svc_send = SendPtr(svc);
        let env_send = SendPtr(work_env.cast::<u8>());
        let caller_tid_box = Arc::new(StdMutex::new(None::<TaskId>));
        let caller_tid_clone = Arc::clone(&caller_tid_box);
        let caller_done = Signal::new();
        let caller_done_clone = Arc::clone(&caller_done);
        let caller_status = Arc::new(AtomicUsize::new(99));
        let caller_status_clone = Arc::clone(&caller_status);

        let caller_handle = thread::spawn(move || {
            let svc_send = svc_send;
            let env_send = env_send;
            run_in_fresh_task(|tid| {
                *caller_tid_clone.lock().unwrap() = Some(tid);
                let st = call_on_inner_stack_frame(svc_send.0, env_send.0);
                // Scrub inner stack frame immediately after returning early!
                let mut scrub = [0x55u8; 1024];
                std::hint::black_box(&mut scrub);
                caller_status_clone.store(st as usize, Ordering::SeqCst);
                caller_done_clone.set();
            });
        });

        while !WORK_ENTERED.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(2));
        }
        let caller_tid = caller_tid_box.lock().unwrap().expect("caller tid");
        scheduler_hooks().notify_task_interrupted(caller_tid, Interruption::Cancelled);
        // Wait for caller thread to return early AND unwind/scrub its stack frame!
        caller_done.wait();
        caller_handle.join().unwrap();
        assert_eq!(
            caller_status.load(Ordering::SeqCst),
            CallStatus::Cancel as usize
        );

        // No reply exists until the cancelled caller has left its stack frame.
        assert_eq!(REPLY_DROPS.load(Ordering::SeqCst), 0);
        ALLOW_WORK_FINISH.store(true, Ordering::SeqCst);
        while !WORK_COMPLETED.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(2));
        }

        // SAFETY: `scope` and `svc` are valid live pointers.
        unsafe {
            rt_scope_cancel(scope);
            let _ = rt_scope_drain(scope, std::ptr::null_mut());
            rt_scope_end(scope);
            rt_service_free(svc);
        }
        assert_eq!(OBSERVED_STATE.load(Ordering::SeqCst), 0x1234);
        assert_eq!(
            REPLY_DROPS.load(Ordering::SeqCst),
            1,
            "the unclaimed composite reply must release its ARC handle exactly once"
        );
        assert_eq!(
            ENV_DROPS.load(Ordering::SeqCst),
            2,
            "both rejected env and in-flight env must be released exactly once"
        );
    });
}

#[test]
fn rt_timeout_call_three_exit_releases_env_on_pre_cancelled_task() {
    use finch_abi::{TypeDesc, TypeFlags};
    use finch_rt::arc::header::{rt_alloc_obj, rt_make_shared};
    use finch_rt::scope::rt_timeout_call_three_exit;

    static TIMEOUT_ENV_DROPS: AtomicUsize = AtomicUsize::new(0);
    static BODY_CALLED: AtomicBool = AtomicBool::new(false);

    extern "C" fn env_drop(_payload: *mut u8) {
        TIMEOUT_ENV_DROPS.fetch_add(1, Ordering::SeqCst);
    }

    static TIMEOUT_ENV_DESC: TypeDesc = TypeDesc {
        type_id: 0x544D_4F45_4E56_0002,
        size: finch_abi::OBJ_HEADER_SIZE + 8,
        align: 8,
        payload_offset: finch_abi::OBJ_HEADER_SIZE,
        flags: TypeFlags::IS_CLASS
            .union(TypeFlags::SHAREABLE)
            .union(TypeFlags::HAS_DROP),
        drop_hook: Some(env_drop),
        destroy_fields: None,
        visit_strong: None,
        promote_children: None,
    };

    unsafe extern "C" fn skipped_body(_outcome: *mut u8, _env: *mut u8) -> u8 {
        BODY_CALLED.store(true, Ordering::SeqCst);
        CallStatus::Ok.as_u8()
    }

    run_in_fresh_task(|tid| {
        TIMEOUT_ENV_DROPS.store(0, Ordering::SeqCst);
        BODY_CALLED.store(false, Ordering::SeqCst);

        // Pre-cancel current task so `with_timeout` short-circuits with `AncestorInterrupted`.
        scheduler_hooks().notify_task_interrupted(tid, Interruption::Cancelled);

        // SAFETY: `TIMEOUT_ENV_DESC` is a valid static descriptor.
        let env = unsafe { rt_alloc_obj(&TIMEOUT_ENV_DESC) };
        // SAFETY: `env` is a valid live ARC header.
        unsafe { rt_make_shared(env) };

        let mut outcome = [0u64; 4];
        let mut expired: u8 = 0;
        // SAFETY: `outcome` and `expired` are valid writable buffers; `env` is transferred.
        let status = unsafe {
            rt_timeout_call_three_exit(
                50,
                skipped_body,
                env.cast::<u8>(),
                outcome.as_mut_ptr().cast::<u8>(),
                &mut expired,
            )
        };
        assert_eq!(status, CallStatus::Cancel.as_u8());
        assert_eq!(expired, 2, "expected ancestor-cancelled expired code 2");
        assert!(!BODY_CALLED.load(Ordering::SeqCst));
        assert_eq!(
            TIMEOUT_ENV_DROPS.load(Ordering::SeqCst),
            1,
            "pre-cancelled timeout must release transferred env_ptr once"
        );
    });
}

#[test]
fn rt_channel_arc_retains_handle_across_aliases_and_drops_rejected_items_once() {
    use finch_rt::arc::{rt_rc_inc, rt_rc_is_unique};

    static DROPPED_SUM: AtomicUsize = AtomicUsize::new(0);
    unsafe extern "C" fn record_drop(word: usize) {
        DROPPED_SUM.fetch_add(word, Ordering::SeqCst);
    }

    DROPPED_SUM.store(0, Ordering::SeqCst);
    let ch = rt_channel_new(2);
    assert!(!ch.is_null());
    // SAFETY: `ch` is a live ARC-backed `RtChannel` handle; we retain a second
    // alias with `rt_rc_inc`, drop the first via `rt_channel_free`, continue
    // operating through the surviving alias, and release the last claim once.
    unsafe {
        assert!(rt_rc_is_unique(ch));
        rt_rc_inc(ch);
        assert!(!rt_rc_is_unique(ch));

        assert_eq!(
            rt_channel_send(ch, 11, Some(record_drop)),
            CallStatus::Ok.as_u8()
        );
        assert_eq!(
            rt_channel_send(ch, 23, Some(record_drop)),
            CallStatus::Ok.as_u8()
        );

        // Drop first alias; surviving alias keeps buffered items intact.
        rt_channel_free(ch);
        assert!(rt_rc_is_unique(ch));

        let mut out = 0usize;
        assert_eq!(rt_channel_recv(ch, &mut out), CallStatus::Ok.as_u8());
        assert_eq!(out, 11);
        assert_eq!(DROPPED_SUM.load(Ordering::SeqCst), 0);

        // Close with `23` still buffered, reject `37`, then free final handle:
        // both `37` (rejected) and `23` (undelivered buffered) drop once!
        rt_channel_close(ch);
        assert_eq!(
            rt_channel_send(ch, 37, Some(record_drop)),
            CallStatus::Err.as_u8()
        );
        assert_eq!(DROPPED_SUM.load(Ordering::SeqCst), 37);

        rt_channel_free(ch);
    }
    assert_eq!(DROPPED_SUM.load(Ordering::SeqCst), 37 + 23);
}
