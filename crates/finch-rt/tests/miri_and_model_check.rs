//! Exhaustive deterministic state-space model checks and Miri-compatible
//! end-to-end `unsafe` verification across `finch-abi` and `finch-rt`.
//!
//! Designed to pass cleanly under BOTH Stacked Borrows and Tree Borrows with:
//! - `-Zmiri-strict-provenance`
//! - `-Zmiri-symbolic-alignment-check`
//! - `-Zmiri-preemption-rate=0.05`
//! - Miri's default memory-leak and thread-leak detectors enabled!

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use core::mem::{MaybeUninit, align_of, size_of};
use core::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;

use finch_abi::{
    BufferHeader, CallStatus, CycleColor, DESC_TAG_MASK, EMPTY_BUFFER_HANDLE, ExistentialBox,
    MethodPtr, OBJ_HEADER_SIZE, OUTCOME_HEADER_SIZE, ObjHeader, OutcomeHeader, RcMode, TypeDesc,
    TypeFlags, VisitCallbackFn, WitnessTable, buffer_cap, buffer_data_ptr, buffer_len,
    pack_tagged_desc, unpack_buffered, unpack_cycle_color, unpack_desc_ptr,
};
use finch_rt::arc::{
    TaskSuspectList, WeakControlBlock, alloc_obj_shared, collect_cycles_current,
    flush_suspects_current, is_sweeping_current, live_outcomes, live_weak_blocks,
    outcome_payload_ptr, rt_alloc_obj, rt_make_shared, rt_make_shared_leaves, rt_outcome_free,
    rt_outcome_new, rt_rc_dec, rt_rc_dec_acyclic, rt_rc_dec_cyclic, rt_rc_inc, rt_rc_is_unique,
    rt_weak_clear, rt_weak_destroy, rt_weak_load, rt_weak_store, try_demote_unique_cow_buffer,
};
use finch_rt::codec::{
    RtCodecHandle, rt_codec_dec_boolean, rt_codec_dec_check_unknown, rt_codec_dec_free,
    rt_codec_dec_integer, rt_codec_dec_is_null, rt_codec_dec_record, rt_codec_dec_string,
    rt_codec_dec_unsigned, rt_codec_enc_begin_record, rt_codec_enc_boolean,
    rt_codec_enc_end_record, rt_codec_enc_field_end, rt_codec_enc_field_key, rt_codec_enc_finish,
    rt_codec_enc_integer, rt_codec_enc_new, rt_codec_enc_null, rt_codec_enc_string,
    rt_codec_enc_unsigned, rt_codec_parse_json, rt_codec_parse_tiny, rt_codec_rec_field_decoder,
};
use finch_rt::collections::array::array_new_cyclic;
use finch_rt::collections::{
    NormalizationForm, array_elem_ops_copy, array_elem_ops_rc, dict_ops_string_key, rt_array_get,
    rt_array_len, rt_array_new, rt_array_pop, rt_array_push, rt_array_set, rt_array_slice,
    rt_dict_get, rt_dict_insert, rt_dict_len, rt_dict_new, rt_dict_remove, rt_set_contains,
    rt_set_insert, rt_set_len, rt_set_new, rt_set_remove, rt_string_byte_len,
    rt_string_cluster_count, rt_string_concat, rt_string_eq, rt_string_hash, rt_string_normalize,
    rt_string_slice_utf8, set_ops_string, string_as_str, string_from_str,
};
use finch_rt::sched::park::{
    ParkCommit, ParkState, ParkStateMachine, WakeDecision, WakeReason, WakeReasons,
};
use finch_rt::sched::poller_kqueue::{FakePoller, PollDirection};
use finch_rt::scope::{rt_scope_begin, rt_scope_cancel, rt_scope_drain, rt_scope_end, with_scope};
use finch_rt::sync::{
    AtomicInt, Channel, Interruption, Mutex, PermitAttempt, RtMutex, Semaphore, Service,
    rt_atomic_add, rt_atomic_fetch_add, rt_atomic_free, rt_atomic_new, rt_atomic_read,
    rt_atomic_store, rt_channel_close, rt_channel_free, rt_channel_new, rt_channel_recv,
    rt_channel_send, rt_mutex_destroy, rt_mutex_init, rt_mutex_lock_multi, rt_mutex_unlock_multi,
    rt_semaphore_acquire, rt_semaphore_free, rt_semaphore_new, rt_semaphore_release,
    rt_semaphore_try_acquire, rt_service_call_closure, rt_service_close, rt_service_free,
    rt_service_new, rt_service_serve_closure, run_in_fresh_task, scheduler_hooks, with_locks_2,
    with_locks_3, with_locks_10,
};

// ===========================================================================
// 1. Exhaustive Deterministic State-Space Model Checks
// ===========================================================================

/// Exhaustively explores all step interleavings of the `Parking(gen)` protocol:
/// - Wake event kinds (`Ready`, `Grant`, `TimedOut`, `Closed`, `Cancelled`)
/// - Arrival timing (before commit during `Parking`, after commit during `Parked`,
///   duplicate wake while `Runnable`, stale-generation wake on next cycle)
/// - Pre-switch abort (`abort_wait_before_switch`) vs full switch (`commit_park_after_switch`)
/// - Masked vs unmasked cancellation
/// - Simultaneous committed grant + cancellation
///
/// Asserts across every single schedule:
/// - Zero lost wakes (if a wake or unmasked cancel occurred, the task becomes `Runnable`
///   or observes it on abort)
/// - Zero double-enqueues (exact `total_enqueues` count equals 1 per wake cycle)
/// - Committed grants are NEVER dropped even when cancellation arrives concurrently
/// - Stale-generation events are ALWAYS rejected (`IgnoredStale`)
#[test]
fn model_check_parking_protocol_all_interleavings() {
    #[derive(Clone, Copy)]
    enum ArrivalTiming {
        DuringParking,
        AfterCommitParked,
        BeforeAndAfterDuplicate,
        AbortBeforeSwitch,
    }

    let reasons = [
        WakeReason::Ready,
        WakeReason::Grant { payload: 0x1337 },
        WakeReason::TimedOut,
        WakeReason::Closed,
        WakeReason::Cancelled { scope_id: 42 },
    ];
    let timings = [
        ArrivalTiming::DuringParking,
        ArrivalTiming::AfterCommitParked,
        ArrivalTiming::BeforeAndAfterDuplicate,
        ArrivalTiming::AbortBeforeSwitch,
    ];

    let mut explored = 0usize;

    for &reason in &reasons {
        for &timing in &timings {
            for &cancel_masked in &[false, true] {
                for &also_cancel in &[false, true] {
                    explored += 1;
                    let pm = ParkStateMachine::new_running();
                    if cancel_masked {
                        assert!(!pm.set_cancel_masked(true));
                    }

                    let gen1 = pm.prepare_wait();
                    assert_eq!(pm.state(), ParkState::Parking { generation: gen1 });

                    let is_cancel_only = matches!(reason, WakeReason::Cancelled { .. });
                    let wake_actually_unblocks = !is_cancel_only || !cancel_masked;

                    match timing {
                        ArrivalTiming::AbortBeforeSwitch => {
                            let d = pm.wake(gen1, reason);
                            assert_eq!(d, WakeDecision::RecordedPending);
                            if also_cancel {
                                let cd = pm.request_cancel(7);
                                assert_eq!(cd, WakeDecision::RecordedPending);
                            }
                            assert_eq!(pm.total_enqueues(), 0);
                            let outcome = pm.abort_wait_before_switch(gen1);
                            assert_eq!(pm.state(), ParkState::Running);
                            if let WakeReason::Grant { payload } = reason {
                                assert_eq!(outcome.committed_grant, Some(payload));
                                assert!(outcome.reasons.contains(WakeReasons::GRANT));
                            }
                            if (also_cancel || is_cancel_only) && !cancel_masked {
                                assert!(outcome.cancel_requested);
                            } else {
                                assert!(!outcome.cancel_requested);
                            }
                        }
                        ArrivalTiming::DuringParking => {
                            let d = pm.wake(gen1, reason);
                            assert_eq!(d, WakeDecision::RecordedPending);
                            if also_cancel {
                                assert_eq!(pm.request_cancel(7), WakeDecision::RecordedPending);
                            }
                            assert_eq!(pm.total_enqueues(), 0);

                            let commit = pm.commit_park_after_switch(gen1);
                            let should_enqueue =
                                wake_actually_unblocks || (also_cancel && !cancel_masked);
                            if should_enqueue {
                                assert_eq!(commit, ParkCommit::EnqueueNow);
                                assert_eq!(pm.state(), ParkState::Runnable);
                                assert_eq!(pm.total_enqueues(), 1);
                            } else {
                                // Masked cancellation leaves task Parked until a real wake arrives!
                                assert_eq!(commit, ParkCommit::Parked);
                                assert_eq!(pm.state(), ParkState::Parked { generation: gen1 });
                                assert_eq!(pm.total_enqueues(), 0);
                                assert_eq!(
                                    pm.wake(gen1, WakeReason::Ready),
                                    WakeDecision::EnqueueOnce
                                );
                                assert_eq!(pm.total_enqueues(), 1);
                            }

                            pm.claim_runnable().unwrap();
                            let outcome = pm.retire_after_resume(gen1);
                            if let WakeReason::Grant { payload } = reason {
                                assert_eq!(outcome.committed_grant, Some(payload));
                            }
                            if (also_cancel || is_cancel_only) && !cancel_masked {
                                assert!(outcome.cancel_requested);
                            }
                        }
                        ArrivalTiming::AfterCommitParked => {
                            assert_eq!(pm.commit_park_after_switch(gen1), ParkCommit::Parked);
                            assert_eq!(pm.state(), ParkState::Parked { generation: gen1 });

                            let d1 = pm.wake(gen1, reason);
                            let mut enqueues = usize::from(d1 == WakeDecision::EnqueueOnce);
                            if wake_actually_unblocks {
                                assert_eq!(d1, WakeDecision::EnqueueOnce);
                                assert_eq!(pm.state(), ParkState::Runnable);
                            } else {
                                assert_eq!(d1, WakeDecision::RecordedPending);
                                assert_eq!(pm.state(), ParkState::Parked { generation: gen1 });
                            }

                            if also_cancel {
                                let d2 = pm.request_cancel(7);
                                enqueues += usize::from(d2 == WakeDecision::EnqueueOnce);
                            }

                            if enqueues == 0 {
                                // Masked cancel-only path: wake explicitly to complete cycle.
                                assert_eq!(
                                    pm.wake(gen1, WakeReason::Ready),
                                    WakeDecision::EnqueueOnce
                                );
                                enqueues += 1;
                            }
                            assert_eq!(enqueues, 1, "must enqueue strictly once");
                            assert_eq!(pm.total_enqueues(), 1);

                            pm.claim_runnable().unwrap();
                            let outcome = pm.retire_after_resume(gen1);
                            if let WakeReason::Grant { payload } = reason {
                                assert_eq!(outcome.committed_grant, Some(payload));
                            }
                        }
                        ArrivalTiming::BeforeAndAfterDuplicate => {
                            let d1 = pm.wake(gen1, reason);
                            assert_eq!(d1, WakeDecision::RecordedPending);
                            let commit = pm.commit_park_after_switch(gen1);
                            if commit == ParkCommit::Parked {
                                assert_eq!(
                                    pm.wake(gen1, WakeReason::Ready),
                                    WakeDecision::EnqueueOnce
                                );
                            }
                            // Duplicate wake while Runnable must NEVER double-enqueue!
                            assert_eq!(
                                pm.wake(gen1, WakeReason::Ready),
                                WakeDecision::RecordedPending
                            );
                            if also_cancel {
                                assert_eq!(pm.request_cancel(9), WakeDecision::RecordedPending);
                            }
                            assert_eq!(pm.total_enqueues(), 1);
                            pm.claim_runnable().unwrap();
                            let outcome = pm.retire_after_resume(gen1);
                            if let WakeReason::Grant { payload } = reason {
                                assert_eq!(outcome.committed_grant, Some(payload));
                            }
                        }
                    }

                    // Next wait cycle MUST reject stale events targeting `gen1`!
                    if cancel_masked {
                        assert!(pm.set_cancel_masked(false));
                    }
                    let gen2 = pm.prepare_wait_with_cancel_policy(false);
                    assert_ne!(gen2, gen1);
                    assert_eq!(pm.commit_park_after_switch(gen2), ParkCommit::Parked);
                    assert_eq!(pm.wake(gen1, WakeReason::Ready), WakeDecision::IgnoredStale);
                    assert_eq!(pm.state(), ParkState::Parked { generation: gen2 });
                    assert_eq!(pm.wake(gen2, WakeReason::Ready), WakeDecision::EnqueueOnce);
                    pm.claim_runnable().unwrap();
                    let _ = pm.retire_after_resume(gen2);
                    pm.mark_completed();
                    assert_eq!(pm.state(), ParkState::Completed);
                }
            }
        }
    }

    assert_eq!(explored, 5 * 4 * 2 * 2);
}

/// Exhaustively verifies all 64 directed state transitions of `ObjHeader`'s 8
/// packed `(CycleColor x buffered)` states alongside `Local`/`Shared`/`Dead`
/// counts, checking strict pointer provenance preservation on every step.
#[test]
fn model_check_obj_header_all_8_tag_states_and_transitions() {
    static MODEL_DESC: TypeDesc = TypeDesc {
        type_id: 0x4D4F_4445_4C5F_0001,
        size: OBJ_HEADER_SIZE + 8,
        align: 8,
        payload_offset: OBJ_HEADER_SIZE,
        flags: TypeFlags::SHAREABLE.union(TypeFlags::IS_CLASS),
        drop_hook: None,
        destroy_fields: None,
        visit_strong: None,
        promote_children: None,
    };

    let colors = [
        CycleColor::Black,
        CycleColor::Gray,
        CycleColor::White,
        CycleColor::Purple,
    ];
    let states: Vec<(CycleColor, bool)> = colors
        .iter()
        .flat_map(|&c| [(c, false), (c, true)])
        .collect();
    assert_eq!(states.len(), 8);

    // Exhaustive pack/unpack check over representative 8-byte-aligned addresses.
    for addr in [
        0x0usize,
        0x8,
        0x1000,
        0xFFFF_FFFF_FFF8usize & !DESC_TAG_MASK,
    ] {
        let raw_ptr: *const TypeDesc = core::ptr::without_provenance(addr);
        for &(color, buffered) in &states {
            let packed = pack_tagged_desc(raw_ptr, color, buffered);
            assert_eq!(unpack_desc_ptr(packed).addr(), addr);
            assert_eq!(unpack_cycle_color(packed), color);
            assert_eq!(unpack_buffered(packed), buffered);
        }
    }

    // Exhaustive 8 x 8 = 64 state transitions on a live `ObjHeader` across modes.
    for &init_word in &[1isize, 2, -1, -3, 0] {
        let hdr = ObjHeader::new_local(&MODEL_DESC);
        hdr.count.store(init_word, Ordering::Relaxed);
        let expected_mode = if init_word > 0 {
            RcMode::Local
        } else if init_word < 0 {
            RcMode::Shared
        } else {
            RcMode::Dead
        };

        for &(from_c, from_b) in &states {
            for &(to_c, to_b) in &states {
                hdr.set_cycle_color(from_c);
                hdr.set_buffered(from_b);
                hdr.set_cycle_color(to_c);
                assert_eq!(hdr.cycle_color(), to_c);
                assert_eq!(hdr.is_buffered(), from_b);
                hdr.set_buffered(to_b);
                assert_eq!(hdr.cycle_color(), to_c);
                assert_eq!(hdr.is_buffered(), to_b);
                assert_eq!(hdr.desc_ptr(), &MODEL_DESC as *const TypeDesc);
                assert_eq!(hdr.mode(Ordering::Acquire), expected_mode);
                // SAFETY: `hdr` holds a valid static `MODEL_DESC` pointer with intact provenance.
                let desc = unsafe { hdr.desc() };
                assert_eq!(desc.type_id, MODEL_DESC.type_id);
            }
        }
    }
}

/// Exhaustively checks the full `(count_word, foreign_borrows, buffered)` state
/// space of `BufferHeader` uniqueness and lazy CoW demotion.
#[test]
fn model_check_buffer_header_borrow_pinning_vs_cow_demotion() {
    static BUF_DESC: TypeDesc = TypeDesc {
        type_id: 0x4D4F_4445_4C5F_0002,
        size: size_of::<BufferHeader>(),
        align: align_of::<BufferHeader>(),
        payload_offset: 0,
        flags: TypeFlags::SHAREABLE.union(TypeFlags::VARIABLE_SIZE),
        drop_hook: None,
        destroy_fields: None,
        visit_strong: None,
        promote_children: None,
    };

    let count_words = [-3isize, -2, -1, 0, 1, 2, 3];
    let borrow_counts = [0usize, 1, 2];
    let buffered_states = [false, true];

    for &count in &count_words {
        for &borrows in &borrow_counts {
            for &buffered in &buffered_states {
                let mut buf = BufferHeader::new_local(&BUF_DESC, 2, 4);
                buf.header.count.store(count, Ordering::Relaxed);
                for _ in 0..borrows {
                    let _ = buf.acquire_foreign_borrow();
                }
                buf.header.set_buffered(buffered);

                let expect_unique = (count == 1 || count == -1) && borrows == 0;
                assert_eq!(buf.is_uniquely_owned(), expect_unique);

                let expect_demote = expect_unique && !buffered;
                // SAFETY: `buf` is exclusively owned on the stack.
                let can_mutate_in_place =
                    unsafe { try_demote_unique_cow_buffer(core::ptr::addr_of_mut!(buf)) };
                assert_eq!(can_mutate_in_place, expect_demote);

                if expect_demote {
                    assert_eq!(buf.header.raw_count_word(Ordering::Acquire), 1);
                } else {
                    assert_eq!(buf.header.raw_count_word(Ordering::Acquire), count);
                }

                for _ in 0..borrows {
                    let _ = buf.release_foreign_borrow();
                }
                assert_eq!(buf.foreign_borrows.load(Ordering::Acquire), 0);
            }
        }
    }
}

/// Exhaustively checks `Semaphore` permit conservation
/// (`available + held + in_transit == capacity`) across all grant-commit vs
/// cancellation interleavings (uncontended cancel before assign, cancel after
/// uncontended assign, cancel before queued grant, cancel after queued grant).
#[test]
fn model_check_semaphore_grant_commit_vs_cancellation() {
    for capacity in [1usize, 2, 3] {
        // Case A: Cancel BEFORE uncontended acquire -> Err(Cancelled), no permit held.
        run_in_fresh_task(|tid| {
            let sem = Semaphore::new(capacity);
            scheduler_hooks().notify_task_interrupted(tid, Interruption::Cancelled);
            let res = sem.acquire();
            assert_eq!(res.err(), Some(Interruption::Cancelled));
            let s = sem.stats();
            assert_eq!(s.available + s.held + s.in_transit, capacity);
            assert_eq!(s.available, capacity);
        });

        // Case B: Cancel AFTER uncontended assignment -> MUST return Ok(PermitGuard),
        // releasing permit cleanly on drop!
        run_in_fresh_task(|tid| {
            let sem = Semaphore::new(capacity);
            let guard = sem
                .acquire_with_hooks(
                    || scheduler_hooks().notify_task_interrupted(tid, Interruption::Cancelled),
                    || {},
                )
                .expect("committed uncontended grant must survive post-assign cancel");
            let mid = sem.stats();
            assert_eq!(mid.available + mid.held + mid.in_transit, capacity);
            assert_eq!(mid.held, 1);
            drop(guard);
            let after = sem.stats();
            assert_eq!(after.available, capacity);
            assert_eq!(after.held, 0);
            assert_eq!(after.in_transit, 0);
        });

        // Case C: Contended waiter cancelled BEFORE grant -> withdraws cleanly, zero leaked permits.
        run_in_fresh_task(|_| {
            let sem = Semaphore::new(capacity);
            let mut holders = Vec::new();
            for _ in 0..capacity {
                holders.push(sem.acquire().unwrap());
            }
            assert_eq!(sem.try_acquire(), PermitAttempt::Busy);

            let sem_c = sem.clone();
            let waiter_tid = Arc::new(std::sync::Mutex::new(None));
            let waiter_tid_c = Arc::clone(&waiter_tid);
            let t = thread::spawn(move || {
                run_in_fresh_task(|tid| {
                    *waiter_tid_c.lock().unwrap() = Some(tid);
                    let res = sem_c.acquire();
                    assert_eq!(res.err(), Some(Interruption::Cancelled));
                });
            });

            while sem.stats().queued_waiters == 0 {
                thread::yield_now();
            }
            let tid = waiter_tid.lock().unwrap().unwrap();
            scheduler_hooks().notify_task_interrupted(tid, Interruption::Cancelled);
            t.join().unwrap();

            drop(holders);
            let final_stats = sem.stats();
            assert_eq!(final_stats.available, capacity);
            assert_eq!(final_stats.held, 0);
            assert_eq!(final_stats.in_transit, 0);
            assert_eq!(final_stats.queued_waiters, 0);
        });

        // Case D: Contended waiter granted THEN cancelled before resuming -> MUST receive
        // committed PermitGuard and return permit on drop!
        run_in_fresh_task(|_| {
            let sem = Semaphore::new(capacity);
            let mut holders = Vec::new();
            for _ in 0..capacity {
                holders.push(sem.acquire().unwrap());
            }

            let sem_c = sem.clone();
            let t = thread::spawn(move || {
                run_in_fresh_task(|tid| {
                    let guard = sem_c
                        .acquire_with_hooks(
                            || {},
                            || {
                                scheduler_hooks()
                                    .notify_task_interrupted(tid, Interruption::Cancelled);
                            },
                        )
                        .expect("committed queued grant must survive cancel before resume");
                    let mid = sem_c.stats();
                    assert_eq!(mid.available + mid.held + mid.in_transit, capacity);
                    drop(guard);
                });
            });

            while sem.stats().queued_waiters == 0 {
                thread::yield_now();
            }
            // Drop one holder -> directly commits grant (`in_transit += 1`) to queued waiter.
            holders.pop();
            t.join().unwrap();
            drop(holders);

            let final_stats = sem.stats();
            assert_eq!(final_stats.available, capacity);
            assert_eq!(final_stats.held, 0);
            assert_eq!(final_stats.in_transit, 0);
        });
    }
}

// ===========================================================================
// 2. End-to-End Miri Unsafe Verification: `finch-abi`
// ===========================================================================

#[test]
fn miri_finch_abi_existential_witness_outcome_and_buffer_layouts() {
    extern "C" fn get_answer(payload: *const u8) -> i64 {
        // SAFETY: `payload` points to a valid `i64` payload following `ObjHeader`.
        unsafe { *payload.cast::<i64>() }
    }

    static BOX_DESC: TypeDesc = TypeDesc {
        type_id: 0x4142_495F_0001,
        size: OBJ_HEADER_SIZE + size_of::<i64>(),
        align: align_of::<i64>(),
        payload_offset: OBJ_HEADER_SIZE,
        flags: TypeFlags::SHAREABLE,
        drop_hook: None,
        destroy_fields: None,
        visit_strong: None,
        promote_children: None,
    };
    static METHODS: [MethodPtr; 1] = [MethodPtr(get_answer as *const ())];
    static WITNESS: WitnessTable = WitnessTable::from_static(&BOX_DESC, 777, &METHODS);

    // SAFETY: Allocates one boxed object, dispatches via `WitnessTable`, checks `OutcomeHeader`
    // 16B payload alignment, and frees all allocations cleanly.
    unsafe {
        let obj = rt_alloc_obj(&BOX_DESC);
        let payload = obj.cast::<u8>().add(BOX_DESC.payload_offset);
        *payload.cast::<i64>() = 42;

        let boxed = ExistentialBox::from_parts(obj, &WITNESS);
        assert!(!boxed.is_null());

        let fn_raw = (*boxed.witness).method_ptr(0).expect("slot 0");
        // SAFETY: `METHODS[0]` was constructed directly from `get_answer`.
        let dispatch: extern "C" fn(*const u8) -> i64 = core::mem::transmute(fn_raw);
        let result = dispatch(
            boxed
                .payload
                .cast::<u8>()
                .add((*boxed.payload).desc().payload_offset),
        );
        assert_eq!(result, 42);
        rt_rc_dec(obj);

        // Verify `OutcomeHeader` 16-byte payload alignment & zero leaks.
        let before_outcomes = live_outcomes();
        let out = rt_outcome_new(32);
        assert_eq!(out.addr() % 16, 0);
        let p = outcome_payload_ptr(out);
        assert_eq!(p.addr() % 16, 0);
        assert_eq!(p.addr() - out.addr(), OUTCOME_HEADER_SIZE);
        *p.cast::<u128>() = 0xDEAD_BEEF_CAFE_BABE_0123_4567_89AB_CDEF;
        assert_eq!(*p.cast::<u128>(), 0xDEAD_BEEF_CAFE_BABE_0123_4567_89AB_CDEF);
        *out = OutcomeHeader::targeted_cancel(99);
        assert_eq!((*out).call_status(), Some(CallStatus::Cancel));
        assert!((*out).is_targeted_cancel());
        (*out).payload_size = 32;
        rt_outcome_free(out);
        assert_eq!(live_outcomes(), before_outcomes);

        // Verify `BufferHeader` helper functions on null and live inline allocation.
        assert_eq!(buffer_len(EMPTY_BUFFER_HANDLE), 0);
        assert_eq!(buffer_cap(EMPTY_BUFFER_HANDLE), 0);
        let dangling = buffer_data_ptr(EMPTY_BUFFER_HANDLE, 16);
        assert_eq!(dangling.addr() % 16, 0);
    }
}

// ===========================================================================
// 3. End-to-End Miri Unsafe Verification: `finch-rt::arc` (ARC, Weak, Worklist, Cycles)
// ===========================================================================

#[test]
fn miri_arc_deep_worklist_weak_race_and_cyclic_class_graphs() {
    // --- A. Deep iterative drop worklist (500 nodes -> zero leaks, zero stack overflow) ---
    #[repr(C)]
    struct Node {
        next: *mut ObjHeader,
    }

    extern "C" fn node_visit(payload: *mut u8, cb: VisitCallbackFn, ctx: *mut u8) {
        // SAFETY: `payload` points to `Node`.
        let next = unsafe { (*payload.cast::<Node>()).next };
        if !next.is_null() {
            cb(next, ctx);
        }
    }

    static NODE_DESC: TypeDesc = TypeDesc {
        type_id: 0x4152_435F_0001,
        size: OBJ_HEADER_SIZE + size_of::<Node>(),
        align: 8,
        payload_offset: OBJ_HEADER_SIZE,
        flags: TypeFlags::IS_CLASS,
        drop_hook: None,
        destroy_fields: None,
        visit_strong: Some(node_visit),
        promote_children: None,
    };

    // SAFETY: Builds a 500-node singly linked list and releases head via iterative worklist.
    unsafe {
        let mut head = rt_alloc_obj(&NODE_DESC);
        for _ in 0..500 {
            let next = rt_alloc_obj(&NODE_DESC);
            (*next.cast::<u8>().add(OBJ_HEADER_SIZE).cast::<Node>()).next = head;
            head = next;
        }
        rt_rc_dec_acyclic(head);
    }

    // --- B. Bacon–Rajan cycle collector on multi-node cyclic graphs + weak invalidation
    //        + post-sweep acyclic Drop hook ---
    static ACYCLIC_DROPS: AtomicUsize = AtomicUsize::new(0);
    static DROP_SAW_SWEEPING: AtomicUsize = AtomicUsize::new(0);

    extern "C" fn acyclic_drop(_payload: *mut u8) {
        if is_sweeping_current() {
            DROP_SAW_SWEEPING.fetch_add(1, Ordering::SeqCst);
        }
        ACYCLIC_DROPS.fetch_add(1, Ordering::SeqCst);
    }

    static ACYCLIC_RES_DESC: TypeDesc = TypeDesc {
        type_id: 0x4152_435F_0002,
        size: OBJ_HEADER_SIZE + 8,
        align: 8,
        payload_offset: OBJ_HEADER_SIZE,
        flags: TypeFlags::IS_CLASS.union(TypeFlags::HAS_DROP),
        drop_hook: Some(acyclic_drop),
        destroy_fields: None,
        visit_strong: None,
        promote_children: None,
    };

    #[repr(C)]
    struct CycleNode {
        next: *mut ObjHeader,
        res: *mut ObjHeader,
    }

    extern "C" fn cycle_visit(payload: *mut u8, cb: VisitCallbackFn, ctx: *mut u8) {
        // SAFETY: `payload` points to `CycleNode`.
        let cn = unsafe { &*payload.cast::<CycleNode>() };
        if !cn.next.is_null() {
            cb(cn.next, ctx);
        }
        if !cn.res.is_null() {
            cb(cn.res, ctx);
        }
    }

    static CYCLE_DESC: TypeDesc = TypeDesc {
        type_id: 0x4152_435F_0003,
        size: OBJ_HEADER_SIZE + size_of::<CycleNode>(),
        align: 8,
        payload_offset: OBJ_HEADER_SIZE,
        flags: TypeFlags::IS_CLASS
            .union(TypeFlags::CAN_CYCLE)
            .union(TypeFlags::REACHES_CYCLE),
        drop_hook: None,
        destroy_fields: None,
        visit_strong: Some(cycle_visit),
        promote_children: None,
    };

    // SAFETY: Constructs a 3-node cycle (`a -> b -> c -> a`) owning an acyclic Drop resource
    // plus weak references to every node, plus an array-mediated self-cycle, then collects!
    unsafe {
        let _ = flush_suspects_current();
        let weak_before = live_weak_blocks();
        let drops_before = ACYCLIC_DROPS.load(Ordering::SeqCst);

        let a = rt_alloc_obj(&CYCLE_DESC);
        let b = rt_alloc_obj(&CYCLE_DESC);
        let c = rt_alloc_obj(&CYCLE_DESC);
        let res = rt_alloc_obj(&ACYCLIC_RES_DESC);

        // Create cycle: a -> b -> c -> a, and c -> res.
        rt_rc_inc(b);
        (*a.cast::<u8>().add(OBJ_HEADER_SIZE).cast::<CycleNode>()).next = b;
        rt_rc_inc(c);
        (*b.cast::<u8>().add(OBJ_HEADER_SIZE).cast::<CycleNode>()).next = c;
        rt_rc_inc(a);
        (*c.cast::<u8>().add(OBJ_HEADER_SIZE).cast::<CycleNode>()).next = a;
        (*c.cast::<u8>().add(OBJ_HEADER_SIZE).cast::<CycleNode>()).res = res;

        let mut weak_a: *mut WeakControlBlock = core::ptr::null_mut();
        let mut weak_b: *mut WeakControlBlock = core::ptr::null_mut();
        rt_weak_store(&mut weak_a, a);
        rt_weak_store(&mut weak_b, b);

        // Drop all external strong references -> ring is dead and buffered as purple suspects.
        rt_rc_dec_cyclic(a);
        rt_rc_dec_cyclic(b);
        rt_rc_dec_cyclic(c);

        let reclaimed = collect_cycles_current();
        assert_eq!(reclaimed, 3);
        assert_eq!(ACYCLIC_DROPS.load(Ordering::SeqCst) - drops_before, 1);
        assert_eq!(DROP_SAW_SWEEPING.load(Ordering::SeqCst), 0);

        // Weak references to collected cycle members MUST return null!
        assert!(rt_weak_load(&mut weak_a).is_null());
        assert!(rt_weak_load(&mut weak_b).is_null());
        rt_weak_clear(&mut weak_a);
        rt_weak_destroy(&mut weak_b);
        assert_eq!(live_weak_blocks(), weak_before);

        // Also verify array-mediated cycle (`arr -> node -> arr`) via explicit `TaskSuspectList`.
        let rc_ops = array_elem_ops_rc();
        let holder = rt_alloc_obj(&CYCLE_DESC);
        let arr = array_new_cyclic(2, rc_ops);
        let arr = rt_array_push(arr, core::ptr::addr_of!(holder).cast::<u8>(), &rc_ops);
        (*holder.cast::<u8>().add(OBJ_HEADER_SIZE).cast::<CycleNode>()).next =
            arr.cast::<ObjHeader>();
        let mut explicit_list = TaskSuspectList::new();
        rt_rc_dec_cyclic(holder);
        let _ = explicit_list.collect_once();
        assert!(flush_suspects_current() >= 2);
    }

    // --- C. Promotion (`rt_make_shared` + `rt_make_shared_leaves`) + multi-threaded weak race ---
    static SHARED_LEAF_DESC: TypeDesc = TypeDesc {
        type_id: 0x4152_435F_0004,
        size: OBJ_HEADER_SIZE + 8,
        align: 8,
        payload_offset: OBJ_HEADER_SIZE,
        flags: TypeFlags::SHAREABLE.union(TypeFlags::IS_CLASS),
        drop_hook: None,
        destroy_fields: None,
        visit_strong: None,
        promote_children: None,
    };

    struct SendWeak(*mut WeakControlBlock);
    // SAFETY: Each thread exclusively owns one weak slot claim to upgrade and destroy.
    unsafe impl Send for SendWeak {}

    // SAFETY: Tests local-to-shared promotion, `make_shared_leaves`, and concurrent weak upgrades
    // racing against final strong release under Miri's weak-memory / data-race detector!
    unsafe {
        let leaf = rt_alloc_obj(&SHARED_LEAF_DESC);
        let container = rt_alloc_obj(&NODE_DESC);
        (*container.cast::<u8>().add(OBJ_HEADER_SIZE).cast::<Node>()).next = leaf;
        rt_make_shared_leaves(container);
        assert!((*container).is_local(Ordering::Acquire));
        assert!((*leaf).is_shared(Ordering::Acquire));
        rt_make_shared(container);
        assert!((*container).is_shared(Ordering::Acquire));
        assert!(rt_rc_is_unique(container));
        rt_rc_dec(container);

        // Concurrent weak upgrade vs final strong release race (3 threads, 4 rounds).
        for _ in 0..4 {
            let target = alloc_obj_shared(&SHARED_LEAF_DESC);
            let mut slots = [core::ptr::null_mut::<WeakControlBlock>(); 3];
            for s in &mut slots {
                rt_weak_store(s, target);
            }
            let barrier = Arc::new(Barrier::new(4));
            let mut handles = Vec::new();
            for s in slots {
                let b = Arc::clone(&barrier);
                let sw = SendWeak(s);
                handles.push(thread::spawn(move || {
                    let sw = sw;
                    let mut local_slot = sw.0;
                    b.wait();
                    for _ in 0..4 {
                        let up = rt_weak_load(&mut local_slot);
                        if !up.is_null() {
                            assert!((*up).strong_count(Ordering::Acquire) >= 1);
                            rt_rc_dec(up);
                        }
                    }
                    rt_weak_destroy(&mut local_slot);
                }));
            }
            barrier.wait();
            rt_rc_dec(target);
            for h in handles {
                h.join().unwrap();
            }
        }
    }
}

// ===========================================================================
// 4. End-to-End Miri Unsafe Verification: `collections` (ARC elements) & `codec`
// ===========================================================================

#[test]
fn miri_collections_nested_arc_cow_and_codec_zero_leaks() {
    let rc_ops = array_elem_ops_rc();
    let i64_ops = array_elem_ops_copy::<i64>();
    let dict_ops = dict_ops_string_key(rc_ops);
    let set_ops = set_ops_string();

    // SAFETY: Exercises String, Array<String>, Array<i64>, Dictionary<String, Array<String>>,
    // Set<String>, and Json + Tiny encoder/decoder roundtrips with zero leaks.
    unsafe {
        // --- Strings ---
        let s1 = string_from_str("caf\u{00E9}");
        let s2 = string_from_str("cafe\u{0301}");
        assert!(!rt_string_eq(s1, s2));
        let norm = rt_string_normalize(s2, NormalizationForm::Nfc as u8);
        assert!(rt_string_eq(s1, norm));
        assert_eq!(rt_string_hash(s1, 1, 2), rt_string_hash(norm, 1, 2));
        assert_eq!(rt_string_cluster_count(s1), 4);

        // The left operand is consumed, and `s1` is used again below.
        rt_rc_inc(s1.cast());
        let joined = rt_string_concat(s1, s2);
        assert_eq!(
            rt_string_byte_len(joined),
            rt_string_byte_len(s1) + rt_string_byte_len(s2)
        );
        let mut sliced = EMPTY_BUFFER_HANDLE;
        assert!(rt_string_slice_utf8(
            joined,
            0,
            rt_string_byte_len(s1),
            &mut sliced
        ));
        assert_eq!(string_as_str(sliced), "caf\u{00E9}");

        // --- Nested Array<String> with shared CoW + in-place mutation + pop + slice ---
        let mut arr = rt_array_new(2, &rc_ops);
        arr = rt_array_push(arr, core::ptr::addr_of!(s1).cast::<u8>(), &rc_ops);
        arr = rt_array_push(arr, core::ptr::addr_of!(s2).cast::<u8>(), &rc_ops);
        arr = rt_array_push(arr, core::ptr::addr_of!(joined).cast::<u8>(), &rc_ops);
        assert_eq!(rt_array_len(arr), 3);

        // Share `arr` and trigger CoW set + CoW push + CoW pop!
        rt_rc_inc(arr.cast::<ObjHeader>());
        let snap = arr;
        arr = rt_array_set(arr, 1, core::ptr::addr_of!(norm).cast::<u8>());
        let mut popped: *mut BufferHeader = EMPTY_BUFFER_HANDLE;
        assert!(rt_array_pop(
            &mut arr,
            core::ptr::addr_of_mut!(popped).cast::<u8>()
        ));
        assert!(rt_string_eq(popped, joined));
        rt_rc_dec(popped.cast::<ObjHeader>());

        let sub = rt_array_slice(snap, 0, 2);
        assert_eq!(rt_array_len(sub), 2);

        // --- Dictionary<String, Array<String>> with rehashing, backward-shift deletion & CoW ---
        let mut dict = rt_dict_new(4, &dict_ops);
        let mut keys = Vec::new();
        for idx in 0..14usize {
            let k = string_from_str(&format!("key-{idx}"));
            dict = rt_dict_insert(
                dict,
                core::ptr::addr_of!(k).cast::<u8>(),
                core::ptr::addr_of!(sub).cast::<u8>(),
                &dict_ops,
            );
            keys.push(k);
        }
        assert_eq!(rt_dict_len(dict), 14);

        // Shared CoW snapshot + remove half of the keys (exercises backward-shift deletion).
        rt_rc_inc(dict.cast::<ObjHeader>());
        let dict_snap = dict;
        for k in keys.iter().step_by(2) {
            dict = rt_dict_remove(dict, core::ptr::addr_of!(*k).cast::<u8>());
        }
        assert_eq!(rt_dict_len(dict), 7);
        assert_eq!(rt_dict_len(dict_snap), 14);

        let mut got_arr: *mut BufferHeader = EMPTY_BUFFER_HANDLE;
        assert!(rt_dict_get(
            dict,
            core::ptr::addr_of!(keys[1]).cast::<u8>(),
            core::ptr::addr_of_mut!(got_arr).cast::<u8>(),
        ));
        assert_eq!(rt_array_len(got_arr), 2);
        rt_rc_dec(got_arr.cast::<ObjHeader>());

        // --- Set<String> with rehashing, shared CoW, and removal ---
        let mut set = rt_set_new(4, &set_ops);
        for k in &keys {
            set = rt_set_insert(set, core::ptr::addr_of!(*k).cast::<u8>(), &set_ops);
        }
        assert_eq!(rt_set_len(set), 14);
        rt_rc_inc(set.cast::<ObjHeader>());
        let set_snap = set;
        for k in keys.iter().take(7) {
            set = rt_set_remove(set, core::ptr::addr_of!(*k).cast::<u8>());
        }
        assert_eq!(rt_set_len(set), 7);
        assert_eq!(rt_set_len(set_snap), 14);
        assert!(rt_set_contains(
            set_snap,
            core::ptr::addr_of!(keys[0]).cast::<u8>()
        ));
        assert!(!rt_set_contains(
            set,
            core::ptr::addr_of!(keys[0]).cast::<u8>()
        ));

        // Scalar i64 array CoW check
        let mut nums = rt_array_new(0, &i64_ops);
        for v in 0..10i64 {
            nums = rt_array_push(nums, core::ptr::addr_of!(v).cast::<u8>(), &i64_ops);
        }
        let mut read_v = 0i64;
        rt_array_get(nums, 9, core::ptr::addr_of_mut!(read_v).cast::<u8>());
        assert_eq!(read_v, 9);

        // Release all collection handles cleanly.
        rt_rc_dec(nums.cast::<ObjHeader>());
        rt_rc_dec(set.cast::<ObjHeader>());
        rt_rc_dec(set_snap.cast::<ObjHeader>());
        rt_rc_dec(dict.cast::<ObjHeader>());
        rt_rc_dec(dict_snap.cast::<ObjHeader>());
        for k in keys {
            rt_rc_dec(k.cast::<ObjHeader>());
        }
        rt_rc_dec(sub.cast::<ObjHeader>());
        rt_rc_dec(snap.cast::<ObjHeader>());
        rt_rc_dec(arr.cast::<ObjHeader>());
        rt_rc_dec(sliced.cast::<ObjHeader>());
        rt_rc_dec(joined.cast::<ObjHeader>());
        rt_rc_dec(norm.cast::<ObjHeader>());
        rt_rc_dec(s2.cast::<ObjHeader>());
        rt_rc_dec(s1.cast::<ObjHeader>());

        // --- Codec (Json & Tiny) encode + decode arena roundtrip (verifies zero leaks!) ---
        for is_tiny in [0u8, 1u8] {
            // Exercise the full unsigned range with both parsers. Reject
            // signed narrowing without writing the destination or leaking.
            let numbers = rt_codec_enc_new(is_tiny, 1);
            let mut err = EMPTY_BUFFER_HANDLE;
            assert_eq!(rt_codec_enc_unsigned(numbers, u64::MAX, &mut err), -1);
            let text = rt_codec_enc_finish(numbers);
            assert_eq!(string_as_str(text), "18446744073709551615");
            let mut number = core::ptr::null_mut();
            let parse = if is_tiny == 0 {
                rt_codec_parse_json
            } else {
                rt_codec_parse_tiny
            };
            assert_eq!(parse(text, 9, &mut number, &mut err), -1);
            let mut unsigned = 0;
            let mut signed = 42;
            assert_eq!(rt_codec_dec_unsigned(number, &mut unsigned, &mut err), -1);
            assert_eq!(unsigned, u64::MAX);
            assert_eq!(rt_codec_dec_integer(number, &mut signed, &mut err), 3);
            assert_eq!(signed, 42);
            assert_eq!(string_as_str(err), "Int");
            rt_rc_dec(err.cast::<ObjHeader>());
            rt_codec_dec_free(number);
            rt_rc_dec(text.cast::<ObjHeader>());

            let rec_name = string_from_str("Item");
            let k_id = string_from_str("id");
            let k_name = string_from_str("name");
            let k_ok = string_from_str("ok");
            let k_opt = string_from_str("opt");
            let v_name = string_from_str("finch");

            let enc = rt_codec_enc_new(is_tiny, 1);
            let mut enc_err: *mut BufferHeader = EMPTY_BUFFER_HANDLE;
            assert_eq!(rt_codec_enc_begin_record(enc, rec_name, &mut enc_err), -1);
            assert_eq!(rt_codec_enc_field_key(enc, k_id, &mut enc_err), -1);
            assert_eq!(rt_codec_enc_integer(enc, 42, &mut enc_err), -1);
            rt_codec_enc_field_end(enc);
            assert_eq!(rt_codec_enc_field_key(enc, k_name, &mut enc_err), -1);
            assert_eq!(rt_codec_enc_string(enc, v_name, &mut enc_err), -1);
            rt_codec_enc_field_end(enc);
            assert_eq!(rt_codec_enc_field_key(enc, k_ok, &mut enc_err), -1);
            assert_eq!(rt_codec_enc_boolean(enc, 1, &mut enc_err), -1);
            rt_codec_enc_field_end(enc);
            assert_eq!(rt_codec_enc_field_key(enc, k_opt, &mut enc_err), -1);
            assert_eq!(rt_codec_enc_null(enc, &mut enc_err), -1);
            rt_codec_enc_field_end(enc);
            assert_eq!(rt_codec_enc_end_record(enc, &mut enc_err), -1);
            assert!(enc_err.is_null());
            let encoded = rt_codec_enc_finish(enc);

            let mut root: *mut RtCodecHandle = core::ptr::null_mut();
            let mut err: *mut BufferHeader = EMPTY_BUFFER_HANDLE;
            let parse_res = if is_tiny == 0 {
                rt_codec_parse_json(encoded, 9, &mut root, &mut err)
            } else {
                rt_codec_parse_tiny(encoded, 9, &mut root, &mut err)
            };
            assert_eq!(parse_res, -1);
            assert!(err.is_null());

            let mut rec: *mut RtCodecHandle = core::ptr::null_mut();
            assert_eq!(rt_codec_dec_record(root, rec_name, &mut rec, &mut err), -1);

            let mut out_i = 0i64;
            let d_id = rt_codec_rec_field_decoder(rec, k_id);
            assert_eq!(rt_codec_dec_integer(d_id, &mut out_i, &mut err), -1);
            assert_eq!(out_i, 42);

            let mut out_s = EMPTY_BUFFER_HANDLE;
            let d_name = rt_codec_rec_field_decoder(rec, k_name);
            assert_eq!(rt_codec_dec_string(d_name, &mut out_s, &mut err), -1);
            assert_eq!(string_as_str(out_s), "finch");
            rt_rc_dec(out_s.cast::<ObjHeader>());

            let mut out_b = 0u8;
            let d_ok = rt_codec_rec_field_decoder(rec, k_ok);
            assert_eq!(rt_codec_dec_boolean(d_ok, &mut out_b, &mut err), -1);
            assert_eq!(out_b, 1);

            let d_opt = rt_codec_rec_field_decoder(rec, k_opt);
            assert_eq!(rt_codec_dec_is_null(d_opt), 1);

            assert_eq!(rt_codec_dec_check_unknown(root, &mut err), -1);
            rt_codec_dec_free(root);

            for h in [encoded, v_name, k_opt, k_ok, k_name, k_id, rec_name] {
                rt_rc_dec(h.cast::<ObjHeader>());
            }
        }
    }
}

// ===========================================================================
// 5. End-to-End Miri Multi-Threaded Verification: `park`, `FakePoller`, `sync`, `scope`
// ===========================================================================

#[test]
fn miri_multithreaded_sync_primitives_with_locks_and_fake_poller() {
    // --- A. FakePoller FD-reuse generation check (no kqueue syscall!) ---
    let poller = FakePoller::new();
    let tok1 = poller.register_fd(17);
    assert!(poller.inject_close(tok1));
    let tok2 = poller.register_fd(17);
    assert_eq!(tok2.slot_index, tok1.slot_index);
    assert_ne!(tok2.open_gen, tok1.open_gen);
    assert_eq!(
        poller.inject_event(tok1, PollDirection::Read, WakeReason::Ready),
        WakeDecision::IgnoredStale
    );
    assert!(poller.inject_close(tok2));

    // --- B. AtomicInt (Rust + C ABI) across threads ---
    let counter = Arc::new(AtomicInt::new(0));
    let mut threads = Vec::new();
    for _ in 0..4 {
        let c = Arc::clone(&counter);
        threads.push(thread::spawn(move || {
            for _ in 0..10 {
                let prev = c.fetch_add(1);
                let next = c.add(1);
                assert!(next > prev);
            }
        }));
    }
    for t in threads {
        t.join().unwrap();
    }
    assert_eq!(counter.read(), 80);

    // SAFETY: Exercises C ABI `rt_atomic_*` lifecycle cleanly.
    unsafe {
        let raw = rt_atomic_new(10);
        assert_eq!(rt_atomic_read(raw), 10);
        assert_eq!(rt_atomic_fetch_add(raw, 5), 10);
        assert_eq!(rt_atomic_add(raw, 7), 22);
        rt_atomic_store(raw, 99);
        assert_eq!(rt_atomic_read(raw), 99);
        rt_atomic_free(raw);
    }

    // --- C. Mutex + with_locks_2 / with_locks_3 / with_locks_10 (deadlock-free identity order) ---
    let m_a = Mutex::new(100i64);
    let m_b = Mutex::new(50i64);
    let m_c = Mutex::new(25i64);

    let a_clone = m_a.clone();
    let b_clone = m_b.clone();
    let t1 = thread::spawn(move || {
        run_in_fresh_task(|_| {
            for _ in 0..8 {
                with_locks_2(&a_clone, &b_clone, |a, b| Ok(((a - 1, b + 1), ()))).unwrap();
            }
        });
    });
    let a_clone2 = m_a.clone();
    let b_clone2 = m_b.clone();
    let t2 = thread::spawn(move || {
        run_in_fresh_task(|_| {
            for _ in 0..8 {
                // Deliberately reversed argument order — identity ordering prevents deadlock!
                with_locks_2(&b_clone2, &a_clone2, |b, a| Ok(((b - 1, a + 1), ()))).unwrap();
            }
        });
    });
    t1.join().unwrap();
    t2.join().unwrap();
    assert_eq!(m_a.read().unwrap(), 100);
    assert_eq!(m_b.read().unwrap(), 50);

    let sum3 = run_in_fresh_task(|_| {
        with_locks_3(&m_c, &m_a, &m_b, |c, a, b| {
            Ok(((c + 1, a + 1, b + 1), c + a + b))
        })
        .unwrap()
    });
    assert_eq!(sum3, 175);

    // 10 distinct mutexes in reverse order.
    let ms: Vec<Mutex<i64>> = (1..=10).map(Mutex::new).collect();
    let sum10 = run_in_fresh_task(|_| {
        with_locks_10(
            &ms[9],
            &ms[8],
            &ms[7],
            &ms[6],
            &ms[5],
            &ms[4],
            &ms[3],
            &ms[2],
            &ms[1],
            &ms[0],
            |v9, v8, v7, v6, v5, v4, v3, v2, v1, v0| {
                Ok((
                    (v9, v8, v7, v6, v5, v4, v3, v2, v1, v0),
                    v0 + v1 + v2 + v3 + v4 + v5 + v6 + v7 + v8 + v9,
                ))
            },
        )
        .unwrap()
    });
    assert_eq!(sum10, 55);

    // C ABI multi-mutex + semaphore + channel lifecycle.
    run_in_fresh_task(|_| {
        // SAFETY: Allocates and frees C ABI mutexes, semaphore, and channel cleanly.
        unsafe {
            let mut objects = [(); 2].map(|()| MaybeUninit::<RtMutex>::uninit());
            let pair = objects.each_mut().map(MaybeUninit::as_mut_ptr);
            for mutex in pair {
                rt_mutex_init(mutex);
            }
            assert_eq!(
                rt_mutex_lock_multi(pair.as_ptr(), pair.len(), core::ptr::null(), 0),
                CallStatus::Ok.as_u8()
            );
            rt_mutex_unlock_multi(pair.as_ptr(), pair.len());
            for mutex in pair {
                rt_mutex_destroy(mutex);
            }

            let original = rt_semaphore_new(1);
            let rs = original;
            rt_rc_inc(rs);
            assert_eq!(rt_semaphore_try_acquire(original), 1);
            rt_semaphore_free(original);
            assert!(rt_rc_is_unique(rs));
            assert_eq!(rt_semaphore_try_acquire(rs), 0);
            rt_semaphore_release(rs);
            assert_eq!(rt_semaphore_acquire(rs), CallStatus::Ok.as_u8());
            rt_semaphore_release(rs);
            rt_semaphore_free(rs);

            let rc = rt_channel_new(2);
            assert_eq!(rt_channel_send(rc, 777, None), CallStatus::Ok.as_u8());
            let mut out = 0usize;
            assert_eq!(rt_channel_recv(rc, &mut out), CallStatus::Ok.as_u8());
            assert_eq!(out, 777);
            rt_channel_close(rc);
            rt_channel_free(rc);
        }
    });

    // --- D. Bounded Channel across producer & consumer threads ---
    let ch = Channel::<i64>::new(2);
    let tx = ch.clone();
    let prod = thread::spawn(move || {
        run_in_fresh_task(|_| {
            for i in 1..=6i64 {
                tx.send(i).unwrap();
            }
            tx.close();
        });
    });
    let sum = run_in_fresh_task(|_| {
        let mut acc = 0i64;
        while let Ok(v) = ch.recv() {
            acc += v;
        }
        acc
    });
    prod.join().unwrap();
    assert_eq!(sum, 21);
}

#[test]
fn miri_service_arc_state_closure_transfer_and_scope_cancellation_drain() {
    use finch_rt::collections::ElemOps;

    static STATE_DROPS: AtomicUsize = AtomicUsize::new(0);
    static ENV_DROPS: AtomicUsize = AtomicUsize::new(0);
    static RESULT_OPS: ElemOps = array_elem_ops_copy::<[usize; 2]>();
    static STATE_OPS: ElemOps = array_elem_ops_rc();
    static ERROR_OPS: ElemOps = array_elem_ops_copy::<()>();
    static REPLY_OPS: ElemOps = array_elem_ops_copy::<i64>();

    #[repr(C)]
    struct CounterState {
        val: AtomicI64,
    }

    extern "C" fn state_drop(_payload: *mut u8) {
        STATE_DROPS.fetch_add(1, Ordering::SeqCst);
    }

    extern "C" fn env_drop(_payload: *mut u8) {
        ENV_DROPS.fetch_add(1, Ordering::SeqCst);
    }

    static STATE_DESC: TypeDesc = TypeDesc {
        type_id: 0x5356_435F_0001,
        size: OBJ_HEADER_SIZE + size_of::<CounterState>(),
        align: 8,
        payload_offset: OBJ_HEADER_SIZE,
        flags: TypeFlags::IS_CLASS
            .union(TypeFlags::SHAREABLE)
            .union(TypeFlags::HAS_DROP),
        drop_hook: Some(state_drop),
        destroy_fields: None,
        visit_strong: None,
        promote_children: None,
    };

    static ENV_DESC: TypeDesc = TypeDesc {
        type_id: 0x5356_435F_0002,
        size: OBJ_HEADER_SIZE + size_of::<i64>(),
        align: 8,
        payload_offset: OBJ_HEADER_SIZE,
        flags: TypeFlags::IS_CLASS
            .union(TypeFlags::SHAREABLE)
            .union(TypeFlags::HAS_DROP),
        drop_hook: Some(env_drop),
        destroy_fields: None,
        visit_strong: None,
        promote_children: None,
    };

    // SAFETY: The caller provides room for RESULT_OPS and transfers one environment claim.
    unsafe extern "C" fn factory_arc_state(outcome_ptr: *mut u8, env_ptr: *mut u8) -> u8 {
        let init_val = if !env_ptr.is_null() {
            // SAFETY: `env_ptr` points to a live `ENV_DESC` object transferred to the closure.
            let v = unsafe { *env_ptr.add(OBJ_HEADER_SIZE).cast::<i64>() };
            // SAFETY: Compiled closure consumes its transferred `env_ptr` claim.
            unsafe { rt_rc_dec(env_ptr.cast::<ObjHeader>()) };
            v
        } else {
            0
        };
        // SAFETY: `STATE_DESC` is a valid static descriptor.
        let obj = unsafe { rt_alloc_obj(&STATE_DESC) };
        // SAFETY: The fresh object holds CounterState. The aligned result slot
        // contains one tag word and one owned handle with its original provenance.
        unsafe {
            obj.cast::<u8>()
                .add(OBJ_HEADER_SIZE)
                .cast::<CounterState>()
                .write(CounterState {
                    val: AtomicI64::new(init_val),
                });
            let result = outcome_ptr.add(OUTCOME_HEADER_SIZE);
            result.cast::<usize>().write(0);
            result
                .add(size_of::<usize>())
                .cast::<*mut ObjHeader>()
                .write(obj);
        }
        CallStatus::Ok.as_u8()
    }

    // SAFETY: The caller provides an i64 output slot and transfers the environment
    // and one retained state claim through the typed argument slot.
    unsafe extern "C" fn add_to_arc_state(
        outcome_ptr: *mut u8,
        env_ptr: *mut u8,
        state_slot: *mut u8,
    ) -> u8 {
        let delta = if !env_ptr.is_null() {
            // SAFETY: `env_ptr` is a transferred `ENV_DESC` ARC object.
            let d = unsafe { *env_ptr.add(OBJ_HEADER_SIZE).cast::<i64>() };
            // SAFETY: Closure consumes its transferred `env_ptr` claim.
            unsafe { rt_rc_dec(env_ptr.cast::<ObjHeader>()) };
            d
        } else {
            0
        };
        // SAFETY: The owned argument slot contains one live STATE_DESC handle.
        // Consume this claim, leaving the service's original state intact.
        let new_val = unsafe {
            let state = state_slot.cast::<*mut ObjHeader>().read();
            let st = &*state
                .cast::<u8>()
                .add(OBJ_HEADER_SIZE)
                .cast::<CounterState>();
            let res = st.val.fetch_add(delta, Ordering::SeqCst) + delta;
            rt_rc_dec(state);
            res
        };
        // SAFETY: REPLY_OPS reserves an aligned i64 immediately after the header.
        unsafe {
            outcome_ptr
                .add(OUTCOME_HEADER_SIZE)
                .cast::<i64>()
                .write(new_val);
        }
        CallStatus::Ok.as_u8()
    }

    // 1. Verify Rust `Service<State>` + `with_scope` drain cleanly under Miri.
    run_in_fresh_task(|_| {
        let svc = Service::<i64>::new();
        let exit = with_scope(None, |scope| {
            svc.serve(scope, || Ok::<i64, ()>(10)).unwrap();
            let v1 = svc
                .call(|st| {
                    *st += 5;
                    *st
                })
                .unwrap();
            let v2 = svc
                .call(|st| {
                    *st *= 2;
                    *st
                })
                .unwrap();
            assert_eq!((v1, v2), (15, 30));
            svc.close();
            v2
        });
        assert_eq!(exit.ok(), Some(30));
    });

    // 2. Pass an owned ARC state slot to each invocation and release the
    //    environment of a rejected call before cancelling and draining the owner.
    run_in_fresh_task(|_| {
        STATE_DROPS.store(0, Ordering::SeqCst);
        ENV_DROPS.store(0, Ordering::SeqCst);

        // SAFETY: Exercises complete C ABI scope + service + ARC state + ARC env lifecycle.
        unsafe {
            let scope = rt_scope_begin(core::ptr::null_mut());
            let svc = rt_service_new(4);

            let init_env = rt_alloc_obj(&ENV_DESC);
            *init_env.cast::<u8>().add(OBJ_HEADER_SIZE).cast::<i64>() = 100;
            rt_make_shared(init_env);

            let mut err_kind = 0u8;
            let st = rt_service_serve_closure(
                svc,
                scope,
                factory_arc_state,
                init_env.cast::<u8>(),
                &RESULT_OPS,
                size_of::<usize>(),
                &STATE_OPS,
                &ERROR_OPS,
                &mut err_kind,
                core::ptr::null_mut(),
            );
            assert_eq!(st, CallStatus::Ok.as_u8());

            // Submit two calls mutating the ARC state object with transferred ARC env handles.
            for (delta, expected) in [(25i64, 125i64), (17i64, 142i64)] {
                let env = rt_alloc_obj(&ENV_DESC);
                *env.cast::<u8>().add(OBJ_HEADER_SIZE).cast::<i64>() = delta;
                rt_make_shared(env);
                let mut reply = 0i64;
                let call_st = rt_service_call_closure(
                    svc,
                    add_to_arc_state,
                    env.cast::<u8>(),
                    &REPLY_OPS,
                    core::ptr::addr_of_mut!(reply).cast::<u8>(),
                    &mut err_kind,
                );
                assert_eq!(call_st, CallStatus::Ok.as_u8());
                assert_eq!(reply, expected);
            }

            // Close service & verify a rejected call drops its uninvoked `OwnedClosureEnv`!
            rt_service_close(svc);
            let rejected_env = rt_alloc_obj(&ENV_DESC);
            *rejected_env.cast::<u8>().add(OBJ_HEADER_SIZE).cast::<i64>() = 999;
            rt_make_shared(rejected_env);
            let mut reply = 0i64;
            let rej_st = rt_service_call_closure(
                svc,
                add_to_arc_state,
                rejected_env.cast::<u8>(),
                &REPLY_OPS,
                core::ptr::addr_of_mut!(reply).cast::<u8>(),
                &mut err_kind,
            );
            assert_eq!(rej_st, CallStatus::Err.as_u8());
            assert_eq!(err_kind, 2, "expected ServiceError::Closed");

            // Owner teardown releases its final state claim.
            rt_scope_cancel(scope);
            let _ = rt_scope_drain(scope, core::ptr::null_mut());
            rt_scope_end(scope);
            rt_service_free(svc);
        }

        assert_eq!(
            STATE_DROPS.load(Ordering::SeqCst),
            1,
            "ARC service state must drop exactly once on owner teardown"
        );
        assert_eq!(
            ENV_DROPS.load(Ordering::SeqCst),
            4,
            "all 4 closure environments (init + 2 calls + 1 rejected) must drop once each"
        );
    });
}

// ===========================================================================
// 7. End-to-End Miri Unsafe Verification: `ffi` & `core_io` C-ABI Edge Cases
// ===========================================================================

#[test]
fn miri_ffi_and_core_io_c_abi_null_and_empty_edge_cases() {
    use core::ffi::c_void;
    use finch_rt::collections::rt_string_from_utf8;
    use finch_rt::core_io::{
        capture_output, format_trap_message, rt_print_bool, rt_print_f64, rt_print_i64,
        rt_print_str, rt_print_u64,
    };
    use finch_rt::ffi::{FfiBorrowGuard, rt_ffi_call, rt_ffi_call_blocking, rt_ffi_call_joined};

    unsafe extern "C" fn add_ten_thunk(arg: *mut c_void) -> i32 {
        if arg.is_null() {
            return -1;
        }
        // SAFETY: Caller passes a valid heap/stack `*mut i32`.
        unsafe {
            let slot = arg.cast::<i32>();
            *slot += 10;
            *slot
        }
    }

    // 1. `rt_ffi_call` and `rt_ffi_call_blocking` with `None` thunk + live thunk + null arg.
    let mut value = 32i32;
    // SAFETY: `rt_ffi_call` and `rt_ffi_call_blocking` accept `None` thunks and valid thunks.
    unsafe {
        assert_eq!(rt_ffi_call(None, core::ptr::null_mut()), -libc::EINVAL);
        assert_eq!(
            rt_ffi_call_blocking(None, core::ptr::null_mut()),
            -libc::EINVAL
        );
        assert_eq!(rt_ffi_call(Some(add_ten_thunk), core::ptr::null_mut()), -1);
        assert_eq!(
            rt_ffi_call(
                Some(add_ten_thunk),
                core::ptr::addr_of_mut!(value).cast::<c_void>()
            ),
            42
        );
        assert_eq!(value, 42);
        assert_eq!(
            rt_ffi_call_blocking(
                Some(add_ten_thunk),
                core::ptr::addr_of_mut!(value).cast::<c_void>()
            ),
            52
        );
        assert_eq!(value, 52);
        assert_eq!(
            rt_ffi_call_joined(None, core::ptr::null_mut()),
            -libc::EINVAL
        );
        assert_eq!(
            rt_ffi_call_joined(Some(add_ten_thunk), (&raw mut value).cast()),
            62
        );
        assert_eq!(value, 62);

        // `FfiBorrowGuard::pin` on null (no-op) and live Finch `String` buffer.
        let null_guard = FfiBorrowGuard::pin(EMPTY_BUFFER_HANDLE);
        drop(null_guard);

        let s = string_from_str("pinned-for-ffi");
        assert!((*s).is_uniquely_owned());
        {
            let _pin = FfiBorrowGuard::pin(s);
            assert!(!(*s).is_uniquely_owned());
        }
        assert!((*s).is_uniquely_owned());
        rt_rc_dec_acyclic(s.cast::<ObjHeader>());
    }

    // 2. `core_io` C-ABI print routines + `rt_string_from_utf8` null/empty edge cases.
    let mut out_handle = EMPTY_BUFFER_HANDLE;
    // SAFETY: Null/empty pointers and valid stack pointers are explicitly supported.
    unsafe {
        assert!(!rt_string_from_utf8(
            core::ptr::null(),
            0,
            core::ptr::null_mut()
        ));
        assert!(rt_string_from_utf8(core::ptr::null(), 0, &mut out_handle));
        assert!(out_handle.is_null());
        assert!(!rt_string_from_utf8(core::ptr::null(), 4, &mut out_handle));
        assert!(out_handle.is_null());

        // Codec null-output-pointer zero-leak edge cases (regression check).
        let json_in = string_from_str(r#"{"msg":"ok"}"#);
        assert_eq!(
            rt_codec_parse_json(json_in, 9, core::ptr::null_mut(), core::ptr::null_mut()),
            -1
        );
        let mut root_dec: *mut RtCodecHandle = core::ptr::null_mut();
        assert_eq!(
            rt_codec_parse_json(json_in, 9, &mut root_dec, core::ptr::null_mut()),
            -1
        );
        let mut rec_dec: *mut RtCodecHandle = core::ptr::null_mut();
        assert_eq!(
            rt_codec_dec_record(
                root_dec,
                EMPTY_BUFFER_HANDLE,
                &mut rec_dec,
                core::ptr::null_mut()
            ),
            -1
        );
        let key_msg = string_from_str("msg");
        let msg_dec = rt_codec_rec_field_decoder(rec_dec, key_msg);
        assert!(!msg_dec.is_null());
        // Passing null `out_val` to `rt_codec_dec_string` must NOT leak a String allocation!
        assert_eq!(
            rt_codec_dec_string(msg_dec, core::ptr::null_mut(), core::ptr::null_mut()),
            -1
        );
        rt_codec_dec_free(root_dec);
        rt_rc_dec_acyclic(key_msg.cast::<ObjHeader>());
        rt_rc_dec_acyclic(json_in.cast::<ObjHeader>());
    }

    let hello = string_from_str("hello-miri");
    let (_, captured) = capture_output(|| {
        // SAFETY: All `rt_print_*` entrypoints accept primitives or null/live Finch strings.
        unsafe {
            rt_print_i64(-42);
            rt_print_u64(42);
            rt_print_f64(1.25);
            rt_print_bool(true);
            rt_print_bool(false);
            rt_print_str(EMPTY_BUFFER_HANDLE);
            rt_print_str(hello);
        }
    });
    assert_eq!(captured, "-42\n42\n1.25\ntrue\nfalse\n\nhello-miri\n");
    assert_eq!(
        format_trap_message("assertion", "x > 0", "test.finch", 7),
        "finch runtime trap: assertion failed at test.finch:7: x > 0"
    );
    // SAFETY: Release owned string handle.
    unsafe {
        rt_rc_dec_acyclic(hello.cast::<ObjHeader>());
    }
}
/// Exercise publication and pin reclamation on the actual module entry points.
/// Test teardown releases the otherwise process-lifetime claim after all joins.
#[test]
fn miri_module_handles_publish_once_and_survive_borrowers() {
    use finch_rt::sync::{rt_module_atomic, rt_module_service, rt_service_free};
    use std::sync::atomic::AtomicPtr;
    let counter = AtomicPtr::new(core::ptr::null_mut());
    let service = AtomicPtr::new(core::ptr::null_mut());
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                // SAFETY: Each slot starts empty, stays live for all readers
                // and each returned pin is released exactly once.
                unsafe {
                    let shared = rt_module_service(&service, 4);
                    let alias = rt_module_service(&service, 4);
                    assert_eq!(shared, alias);
                    rt_service_free(shared);
                    assert!(!rt_rc_is_unique(alias));
                    rt_service_free(alias);

                    let first = rt_module_atomic(&counter, 11);
                    let second = rt_module_atomic(&counter, 11);
                    assert_eq!(first, second);
                    rt_atomic_free(first);
                    let _ = rt_atomic_add(second, 1);
                    rt_atomic_free(second);
                }
            });
        }
    });
    // SAFETY: All borrowers have joined and all local pins have gone.
    unsafe {
        let last = counter.into_inner();
        assert_eq!(rt_atomic_read(last), 15);
        rt_atomic_free(last);
        let last_service = service.into_inner();
        assert!(rt_rc_is_unique(last_service));
        rt_service_free(last_service);
    }
}
/// Exercise the production loop with a real early wake, a duplicate, an
/// interrupted wait and a stale wake after the native state has been freed.
#[test]
fn miri_async_ffi_returns_before_park_and_destroys_on_interruption() {
    use core::ffi::c_void;
    use finch_abi::future::{CANCELLED, FutureStep, PENDING, READY};
    use finch_rt::ffi::rt_ffi_call_async;
    use finch_rt::sync::{Interruption, TaskId, run_in_fresh_task, scheduler_hooks};

    struct Input {
        cancel: bool,
        output: usize,
        releases: usize,
        wake: Option<(extern "C" fn(u64, u64), u64, u64)>,
    }
    // SAFETY: The test passes an exclusive frame, with args a live Input.
    unsafe extern "C" fn advance(ptr: *mut c_void) -> i32 {
        // SAFETY: The frame is live for the invocation. Its arguments
        // refer to a separate allocation owned by the test caller.
        let frame = unsafe { &mut *ptr.cast::<FutureStep>() };
        // SAFETY: Only this invocation accesses the input while polling.
        let input = unsafe { &mut *frame.args.cast::<Input>() };
        if frame.state.is_null() {
            frame.state = Box::into_raw(Box::new(42usize)).cast();
            input.wake = Some((frame.wake, frame.task, frame.generation));
            if input.cancel {
                scheduler_hooks()
                    .notify_task_interrupted(TaskId(frame.task), Interruption::Cancelled);
            } else {
                (frame.wake)(frame.task, frame.generation);
                (frame.wake)(frame.task, frame.generation);
            }
            return PENDING;
        }
        // SAFETY: Consume exactly once, on ready or cancellation.
        let value = unsafe { Box::from_raw(frame.state.cast::<usize>()) };
        frame.state = core::ptr::null_mut();
        input.releases += 1;
        if frame.generation == 0 {
            return CANCELLED;
        }
        input.output = *value;
        READY
    }

    for cancel in [false, true] {
        run_in_fresh_task(|_| {
            let mut input = Input {
                cancel,
                output: 0,
                releases: 0,
                wake: None,
            };
            // SAFETY: This typed frame stays exclusive through all polls.
            let result = unsafe { rt_ffi_call_async(Some(advance), (&raw mut input).cast()) };
            assert_eq!(result, if cancel { CANCELLED } else { READY });
            assert_eq!(input.output, if cancel { 0 } else { 42 });
            assert_eq!(input.releases, 1);
            let (wake, task, generation) = input.wake.unwrap();
            wake(task, generation);
        });
    }
    // SAFETY: Null inputs are rejected before invoking the callback.
    assert_eq!(
        unsafe { rt_ffi_call_async(Some(advance), core::ptr::null_mut()) },
        -libc::EINVAL
    );
}
