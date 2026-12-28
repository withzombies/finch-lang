//! Bounded Kani proofs covering every `unsafe` site in `crates/finch-rt/src/scope/**`
//! and `crates/finch-rt/src/sync/**`.

#![allow(dead_code)]

#[cfg(all(feature = "kani-check", not(kani)))]
use super::kani;

use core::sync::atomic::{AtomicUsize, Ordering};

use finch_abi::{CallStatus, OBJ_HEADER_SIZE, ObjHeader, TypeDesc, TypeFlags};

use crate::scope::cancellation::BodyOutcome;
use crate::scope::owned_par::Pack;
use crate::scope::scope::{
    RawPayload, invoke_opt_drop_u8, raw_alloc_layout, rt_alloc_raw, rt_free_raw, write_opt_usize,
};
use crate::scope::timeout::{
    map_timeout_body_status, run_timeout_closure, should_release_uninvoked_env,
    write_timeout_outputs,
};
use crate::sync::atomic::{
    AtomicInt, AtomicOverflowError, rt_atomic_add, rt_atomic_fetch_add, rt_atomic_free,
    rt_atomic_new, rt_atomic_read, rt_atomic_store,
};
use crate::sync::bridge::{Interruption, ScopeId};
use crate::sync::channel::{channel_ref, rt_channel_free, rt_channel_new};
use crate::sync::semaphore::{
    PermitAttempt, PermitCounts, rt_semaphore_free, rt_semaphore_new, semaphore,
};
use crate::sync::service::{
    ServiceError, service_error_kind_code, take_factory_payload, write_opt_u8,
};

static SCOPE_DROP_COUNT: AtomicUsize = AtomicUsize::new(0);
static CHANNEL_DROP_COUNT: AtomicUsize = AtomicUsize::new(0);
static SERVICE_STATE_DROP_COUNT: AtomicUsize = AtomicUsize::new(0);

static SYNC_KANI_DESC: TypeDesc = TypeDesc {
    type_id: 0x4B41_4E49_591C_0001,
    size: OBJ_HEADER_SIZE,
    align: 8,
    payload_offset: OBJ_HEADER_SIZE,
    flags: TypeFlags::SHAREABLE,
    drop_hook: None,
    destroy_fields: None,
    visit_strong: None,
    promote_children: None,
};

unsafe extern "C" fn count_scope_ctx_drop(_ctx: *mut u8) {
    SCOPE_DROP_COUNT.fetch_add(1, Ordering::Relaxed);
}

unsafe extern "C" fn count_channel_word_drop(_word: usize) {
    CHANNEL_DROP_COUNT.fetch_add(1, Ordering::Relaxed);
}

unsafe extern "C" fn count_service_state_drop(_word: usize) {
    SERVICE_STATE_DROP_COUNT.fetch_add(1, Ordering::Relaxed);
}

/// Proves `write_opt_usize` null/non-null write safety and `Box::into_raw` / `Box::from_raw`
/// handle ownership lifecycle used by `rt_scope_*` and `rt_task_join`.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_scope_c_abi_handle_and_null_guards() {
    let val: usize = kani::any();
    let write_flag: bool = kani::any();
    let mut slot = 0usize;
    let out_ptr = if write_flag {
        core::ptr::addr_of_mut!(slot)
    } else {
        core::ptr::null_mut()
    };
    // SAFETY: `out_ptr` is null or points to stack `slot`.
    unsafe { write_opt_usize(out_ptr, val) };
    if write_flag {
        assert_eq!(slot, val);
    } else {
        assert_eq!(slot, 0);
    }

    // Prove boxed opaque handle roundtrip preserves alignment and payload.
    let raw = Box::into_raw(Box::new(val));
    assert!(!raw.is_null());
    assert!(raw.is_aligned());
    // SAFETY: `raw` was allocated by `Box::into_raw` above.
    unsafe {
        assert_eq!(*raw, val);
        drop(Box::from_raw(raw));
    }
}

/// Proves `raw_alloc_layout`, `rt_alloc_raw`, and `rt_free_raw` always produce
/// 16-byte-aligned zero-initialized storage of `size.max(16)` bytes and handle null free.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_scope_raw_alloc_free_alignment_and_zeroing() {
    let size: usize = kani::any();
    let cond = size <= 32;
    kani::assume(cond);
    if !cond {
        return;
    }

    let layout = raw_alloc_layout(size);
    assert!(layout.is_some());
    if let Some(l) = layout {
        assert_eq!(l.align(), 16);
        assert_eq!(l.size(), size.max(16));
    }

    let ptr = rt_alloc_raw(size);
    assert!(!ptr.is_null());
    assert_eq!(ptr.addr() % 16, 0);

    // Check an arbitrary symbolic byte index `idx < alloc_len` is zero-initialized (loop-free!).
    let alloc_len = size.max(16);
    let idx: usize = kani::any();
    let idx_cond = idx < alloc_len;
    kani::assume(idx_cond);
    if !idx_cond {
        // SAFETY: `ptr` was allocated by `rt_alloc_raw(size)` above.
        unsafe { rt_free_raw(ptr, size) };
        return;
    }
    // SAFETY: `ptr` points to `alloc_len` zero-initialized bytes and `idx < alloc_len`.
    assert_eq!(unsafe { *ptr.add(idx) }, 0);

    // SAFETY: `ptr` was allocated by `rt_alloc_raw(size)` above.
    unsafe {
        rt_free_raw(ptr, size);
        rt_free_raw(core::ptr::null_mut(), size);
    }
}

/// A child owns its arguments exactly until it starts. Results belong to
/// the scope until delivered, even when the payload word itself is zero.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_par_result_ownership() {
    use crate::scope::owned_par::{Pack, deliver, finish_outcome};
    use crate::scope::scope::{ChildOutcome, Payload};
    static ABANDONED: AtomicUsize = AtomicUsize::new(0);
    static DISCARDED: AtomicUsize = AtomicUsize::new(0);
    // SAFETY: Takes no ownership of external storage and accepts any pointer.
    unsafe extern "C" fn abandon(_: *mut u8) {
        ABANDONED.fetch_add(1, Ordering::Relaxed);
    }
    extern "C" fn discard(_: usize) {
        DISCARDED.fetch_add(1, Ordering::Relaxed);
    }
    ABANDONED.store(0, Ordering::Relaxed);
    DISCARDED.store(0, Ordering::Relaxed);
    let started: bool = kani::any();
    let read: bool = kani::any();
    let word: usize = kani::any();
    let mut storage = 0_u8;
    let ptr = &raw mut storage;
    // SAFETY: The local is live until after pack destruction. Abandon
    // accepts its address, and the started case takes it exactly once.
    let pack = unsafe { Pack::new(ptr, abandon) };
    if started {
        assert_eq!(pack.take(), ptr);
    } else {
        drop(pack);
    }
    assert!(
        ABANDONED.load(Ordering::Relaxed) == usize::from(!started),
        "only an unstarted child abandons its pack"
    );
    #[cfg(kani)]
    kani::cover!(!started, "admission refused");
    if !started {
        return;
    }

    static ERRORS: AtomicUsize = AtomicUsize::new(0);
    extern "C" fn discard_error(_: usize) {
        ERRORS.fetch_add(1, Ordering::Relaxed);
    }
    ERRORS.store(0, Ordering::Relaxed);
    let failed: bool = kani::any();
    let status: u8 = kani::any();
    let error = failed.then(|| Payload::raw(!word, Some(discard_error)));
    let result = finish_outcome(status, word, discard, error);
    let success = !failed && status == CallStatus::Ok.as_u8();
    if failed {
        assert!(
            matches!(result, ChildOutcome::PropagatedErr(Payload::Raw(_))),
            "a published error takes priority over the entry status"
        );
    } else if success {
        assert!(
            matches!(result, ChildOutcome::Value(Payload::Raw(_))),
            "success must deliver the ordinary result"
        );
    } else {
        assert!(
            matches!(result, ChildOutcome::Cancelled),
            "a non-success without a published error cancels the child"
        );
    }
    assert!(
        DISCARDED.load(Ordering::Relaxed) == usize::from(!success),
        "a result remains owned until delivered or rejected"
    );
    assert_eq!(ERRORS.load(Ordering::Relaxed), 0);

    let mut value = !word;
    match result {
        ChildOutcome::Value(payload) => {
            let code = deliver(payload, read.then_some(&mut value));
            assert_eq!(code, CallStatus::Ok.as_u8());
            assert!(
                value == if read { word } else { !word },
                "a join must deliver the exact word"
            );
        }
        ChildOutcome::PropagatedErr(Payload::Raw(error)) => {
            assert_eq!(error.word, !word);
            drop(error);
        }
        // The assertions above exclude Pending and other payload kinds.
        _ => {}
    }
    assert!(
        DISCARDED.load(Ordering::Relaxed) == usize::from(!(success && read)),
        "an undelivered word is discarded exactly once"
    );
    assert_eq!(ERRORS.load(Ordering::Relaxed), usize::from(failed));
    #[cfg(kani)]
    {
        kani::cover!(success && read && word == 0, "join a zero word");
        kani::cover!(success && !read && word == 0, "discard a zero word");
        kani::cover!(
            success && read && word == usize::MAX,
            "join the largest word"
        );
        kani::cover!(success && !read && word != 0, "discard an unread result");
        let cancelled = status == CallStatus::Cancel.as_u8();
        kani::cover!(
            failed && status == CallStatus::Ok.as_u8(),
            "error signalled during entry"
        );
        kani::cover!(
            failed && status == CallStatus::Err.as_u8(),
            "separate error slot and status"
        );
        kani::cover!(
            !failed && status == CallStatus::Err.as_u8(),
            "error status without a slot"
        );
        kani::cover!(failed && cancelled, "cancellation during error cleanup");
        kani::cover!(!failed && cancelled, "cancellation without an error");
    }
}

/// Run the two locked transitions in both orders. A normal drain closes
/// admission, while an error can cancel this child or the entire scope.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_scope_child_entry_and_publication() {
    use crate::scope::scope::{Admission, ChildSlot};
    use crate::sync::TaskId;

    let mut admission = Admission::Open;
    assert!(admission.is_open());
    let mut child = ChildSlot::new(kani::any());
    assert!(
        child.task_id.is_none()
            && child.runner == crate::scope::claim::Runner::Queue
            && !child.finished
    );
    let task = TaskId(kani::any::<u64>().max(1));
    let draining = !kani::any::<bool>();
    if draining {
        admission.close();
        assert!(admission == Admission::Draining);
        assert!(!admission.is_open());
    }

    let publish_first: bool = kani::any();
    let before: bool = kani::any();
    let between: bool = kani::any();
    let cancel_before: bool = kani::any();
    let cancel_between: bool = kani::any();
    let finished = !publish_first && kani::any::<bool>();
    // Each interruption can be an individual failure or explicit scope
    // cancellation. Repeated explicit cancellation skips a second fanout.
    let interrupt = |admission: &mut Admission, child: &mut ChildSlot, whole: bool| {
        let was_cancelled = *admission == Admission::Cancelled;
        if whole {
            let first = admission.cancel();
            assert_eq!(first, !was_cancelled);
            if !first {
                assert!(*admission == Admission::Cancelled);
                return;
            }
        }
        admission.close();
        assert!(!admission.is_open());
        assert_eq!(
            *admission == Admission::Cancelled,
            was_cancelled || whole,
            "scope cancellation must close child admission"
        );
        let known = child.task_id;
        assert!(child.cancel() == known);
    };
    if before {
        interrupt(&mut admission, &mut child, cancel_before);
    }
    let first = if publish_first {
        child.publish_task(admission, task)
    } else {
        child.enter(admission, task)
    };
    assert!(child.task_id == Some(task));
    if between {
        interrupt(&mut admission, &mut child, cancel_between);
    }
    child.finished = finished;
    let (entered, notify) = if publish_first {
        (child.enter(admission, task), first)
    } else {
        (first, child.publish_task(admission, task))
    };
    let cancelled_at_entry = before || (publish_first && between);
    let cancelled_at_publication = before || (!publish_first && between);
    assert_eq!(entered, !cancelled_at_entry);
    assert_eq!(notify, cancelled_at_publication && !finished);
    assert_eq!(child.runner == crate::scope::claim::Runner::Worker, entered);
    assert!(child.task_id == Some(task));
    assert_eq!(child.finished, finished);
    if finished {
        assert!(child.cancel().is_none());
    }
    #[cfg(kani)]
    {
        kani::cover!(draining && !before && !between && entered && !admission.is_open());
        kani::cover!(publish_first && !before && between && cancel_between && !entered);
        kani::cover!(publish_first && before && notify);
        kani::cover!(before && !cancel_before && between && cancel_between && !entered);
        kani::cover!(cancelled_at_publication && finished && !notify);
    }
}

/// The owner may claim a published child before a worker enters it. Try each
/// order, with a cancellation before, between or after the two attempts.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::stub_verified(crate::scope::claim::take_child))]
pub(super) fn proof_child_has_one_runner() {
    use crate::scope::claim::Runner;
    use crate::scope::scope::{Admission, ChildSlot};
    use crate::sync::TaskId;

    let task = TaskId(kani::any::<u64>().max(1));
    let mut child = ChildSlot::new(kani::any());
    let draining: bool = kani::any();
    let mut admission = if draining {
        Admission::Draining
    } else {
        Admission::Open
    };
    assert!(!child.publish_task(admission, task));
    let stop_at: u8 = kani::any();
    let whole: bool = kani::any();
    let stop = |now: u8, admission: &mut Admission, child: &mut ChildSlot| {
        if now == stop_at {
            if whole {
                admission.cancel();
            }
            let told = child.cancel();
            // A sticky signal would outlive the scope on the owner's task.
            assert!(
                told == (child.runner != Runner::Owner).then_some(task),
                "cancel the owner through its scope only"
            );
        }
    };
    let owner_first: bool = kani::any();
    stop(0, &mut admission, &mut child);
    let first = if owner_first {
        child.claim(admission)
    } else {
        child.enter(admission, task)
    };
    stop(1, &mut admission, &mut child);
    let second = if owner_first {
        child.enter(admission, task)
    } else {
        child.claim(admission)
    };
    stop(2, &mut admission, &mut child);
    assert_eq!(first, stop_at != 0, "only cancellation refuses a child");
    assert!(!second || !first, "run a child once");
    assert!(!second, "a cancelled child never starts");
    let expected = match (first, owner_first) {
        (false, _) => Runner::Queue,
        (true, true) => Runner::Owner,
        (true, false) => Runner::Worker,
    };
    assert!(child.runner == expected);
    #[cfg(kani)]
    {
        kani::cover!(first && owner_first && stop_at == 1, "stop a claimed child");
        kani::cover!(
            first && !owner_first && stop_at == 2,
            "stop a worker's child"
        );
        kani::cover!(!first && draining && whole, "cancel during a drain");
    }
}

/// Every address handed to a claimed child points into its own live frame.
/// The child writes them as generated code would, then the frame closes.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_claimed_call_frame() {
    use crate::scope::claim::{Compiled, close_frame, open_frame};
    use crate::scope::owned_par::Pack;
    static ABANDONED: AtomicUsize = AtomicUsize::new(0);
    // SAFETY: Counts a release and never reads the pointer.
    unsafe extern "C" fn abandon(_: *mut u8) {
        ABANDONED.fetch_add(1, Ordering::Relaxed);
    }
    extern "C" fn discard(_: usize) {}
    // SAFETY: Never called here. The proof stands in for the generated call.
    unsafe extern "C" fn value(
        _: *mut u8,
        _: *mut crate::scope::RtScope,
        _: u64,
        _: *mut usize,
    ) -> u8 {
        0
    }
    // SAFETY: Never called here, like the entry above.
    unsafe extern "C" fn closure(_: *mut u8, _: *mut u8) -> u8 {
        0
    }
    ABANDONED.store(0, Ordering::Relaxed);
    let mut captures = 0_u8;
    let ptr = &raw mut captures;
    // SAFETY: The local outlives the frame, which takes the pack once.
    let pack = unsafe { Pack::new(ptr, abandon) };
    let returns: bool = kani::any();
    let (before, after): (u64, u64) = (kani::any(), kani::any());
    let (id, word): (u64, usize) = (kani::any(), kani::any());
    let work = if returns {
        Compiled::Value {
            entry: value,
            pack,
            discard,
            propagates_err: false,
        }
    } else {
        Compiled::Closure {
            entry: closure,
            env: pack,
        }
    };
    let frame = open_frame(work, before, id);
    // SAFETY: The frame is live and only this block writes through the
    // addresses that it gives the child.
    let done = unsafe {
        let call = &raw const (*frame).call;
        assert_eq!((*call).child, id);
        if returns {
            assert_eq!((*call).first, ptr, "pass the captures first");
            *(*call).second.cast::<u64>() = after;
            *(*call).word = word;
        } else {
            assert_eq!((*call).second, ptr, "pass the captures second");
            let header = (*call).first;
            assert!(header.addr().is_multiple_of(16));
            header.write_bytes(1, 32);
        }
        close_frame(frame)
    };
    assert_eq!(done.scope, if returns { after } else { before });
    assert_eq!(done.word, if returns { word } else { 0 });
    assert_eq!(done.child, id);
    assert_eq!(done.discard.is_some(), returns);
    assert_eq!(
        ABANDONED.load(Ordering::Relaxed),
        0,
        "the child consumes its captures"
    );
    #[cfg(kani)]
    {
        kani::cover!(returns && word == usize::MAX, "a value child");
        kani::cover!(!returns, "a closure child");
    }
}

/// Proves `invoke_opt_drop_u8` invokes `drop_ctx` exactly once when `Some` and zero times
/// when `None`, matching rejected `rt_scope_spawn` / `rt_par_spawn_raw` cleanup semantics.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_scope_spawn_ctx_single_drop_and_par_task() {
    SCOPE_DROP_COUNT.store(0, Ordering::Relaxed);
    let has_drop: bool = kani::any();
    let drop_fn: Option<unsafe extern "C" fn(*mut u8)> = if has_drop {
        Some(count_scope_ctx_drop)
    } else {
        None
    };

    // SAFETY: `count_scope_ctx_drop` accepts null `ctx` and increments `SCOPE_DROP_COUNT`.
    unsafe { invoke_opt_drop_u8(drop_fn, core::ptr::null_mut()) };
    assert_eq!(
        SCOPE_DROP_COUNT.load(Ordering::Relaxed),
        usize::from(has_drop)
    );

    let consumed: bool = kani::any();
    // SAFETY: `count_scope_ctx_drop` accepts null `ctx` and runs at most once.
    let pack = unsafe { Pack::from_optional(core::ptr::null_mut(), drop_fn) };
    assert!(pack.as_ptr().is_null());
    if consumed {
        assert!(pack.take().is_null());
    } else {
        drop(pack);
    }
    assert_eq!(
        SCOPE_DROP_COUNT.load(Ordering::Relaxed),
        usize::from(has_drop) + usize::from(has_drop && !consumed)
    );
}

/// Proves `write_timeout_outputs` null/non-null writes and `map_timeout_body_status`
/// across all `u8` status codes (`0..=255`).
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_timeout_c_abi_outputs_and_status_mapping() {
    let status: u8 = kani::any();
    let payload: usize = kani::any();
    let scope_id = ScopeId(7);

    let mapped = map_timeout_body_status(status, payload, scope_id);
    if status == CallStatus::Ok.as_u8() {
        assert!(matches!(mapped, BodyOutcome::Result(Ok(v)) if v == payload));
    } else if status == CallStatus::Err.as_u8() {
        assert!(matches!(mapped, BodyOutcome::Result(Err(v)) if v == payload));
    } else {
        assert!(matches!(
            mapped,
            BodyOutcome::Interrupted(Interruption::Targeted(id)) if id == scope_id
        ));
    }

    let write_payload: bool = kani::any();
    let write_expired: bool = kani::any();
    let has_payload: bool = kani::any();
    let expired_tag: u8 = kani::any();

    let mut p_slot = 0xAA_usize;
    let mut e_slot = 0x55_u8;
    let p_ptr = if write_payload {
        core::ptr::addr_of_mut!(p_slot)
    } else {
        core::ptr::null_mut()
    };
    let e_ptr = if write_expired {
        core::ptr::addr_of_mut!(e_slot)
    } else {
        core::ptr::null_mut()
    };
    let opt_payload = if has_payload { Some(payload) } else { None };

    // SAFETY: Non-null pointers point to local stack slots.
    unsafe { write_timeout_outputs(p_ptr, e_ptr, opt_payload, expired_tag) };
    if write_payload && has_payload {
        assert_eq!(p_slot, payload);
    } else {
        assert_eq!(p_slot, 0xAA_usize);
    }
    if write_expired {
        assert_eq!(e_slot, expired_tag);
    } else {
        assert_eq!(e_slot, 0x55_u8);
    }
}

/// Both Err and Cancel are possible before or after entry. Exercise the
/// production trampoline and release path with each ownership decision.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
        unexpected_timeout_destroy
    )
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::cycles::record_suspect_current, unexpected_handle_suspect)
)]
pub(super) fn proof_timeout_three_exit_env_cleanup_and_trampoline() {
    #[cfg(kani)]
    check_timeout_closure(kani::any(), kani::any(), kani::any(), kani::any());
    #[cfg(not(kani))]
    for enter in [false, true] {
        for has_env in [false, true] {
            for cancelled in [false, true] {
                for body_failed in [false, true] {
                    check_timeout_closure(enter, has_env, cancelled, body_failed);
                }
            }
        }
    }
}

// Two extra claims keep the stack fixture live even if a regression releases
// the transferred claim twice. No final destruction or collector is expected.
#[cfg(kani)]
unsafe fn unexpected_timeout_destroy(_: *mut ObjHeader) {
    panic!("timeout consumed retained claims");
}

fn check_timeout_closure(enter: bool, has_env: bool, cancelled: bool, body_failed: bool) {
    #[repr(C, align(16))]
    struct Outcome {
        calls: u8,
        body_status: u8,
        received: *mut u8,
    }

    unsafe extern "C" fn body(out: *mut u8, env: *mut u8) -> u8 {
        // SAFETY: The driver below supplies one writable Outcome and the
        // closure consumes its transferred environment claim on entry.
        unsafe {
            let out = &mut *out.cast::<Outcome>();
            out.calls += 1;
            out.received = env;
            crate::arc::header::rt_rc_dec(env.cast());
            out.body_status
        }
    }

    let mut header = ObjHeader::new_local(&SYNC_KANI_DESC);
    header.count.store(3, Ordering::Relaxed);
    let env = if has_env {
        (&raw mut header).cast()
    } else {
        core::ptr::null_mut()
    };
    let mut out = Outcome {
        calls: 0,
        body_status: if body_failed {
            CallStatus::Err.as_u8()
        } else {
            CallStatus::Ok.as_u8()
        },
        received: core::ptr::null_mut(),
    };

    // SAFETY: Both stack objects remain live through the synchronous call.
    // The trampoline ignores the scope and payload pointers.
    let status = unsafe {
        run_timeout_closure(body, env, (&raw mut out).cast(), |invoke, ctx| {
            let result = if enter {
                invoke(ctx, core::ptr::null_mut(), core::ptr::null_mut())
            } else {
                CallStatus::Err.as_u8() // local deadline expired before entry
            };
            if cancelled {
                CallStatus::Cancel.as_u8()
            } else {
                result
            }
        })
    };
    assert_eq!(should_release_uninvoked_env(enter, env), !enter && has_env);
    assert_eq!(out.calls, u8::from(enter));
    assert_eq!(
        out.received,
        if enter { env } else { core::ptr::null_mut() }
    );
    let expected = if cancelled {
        CallStatus::Cancel
    } else if enter && !body_failed {
        CallStatus::Ok
    } else {
        CallStatus::Err
    };
    assert_eq!(status, expected.as_u8());
    let remaining = header.raw_count_word(Ordering::Acquire);
    assert_eq!(remaining, if has_env { 2 } else { 3 });
    #[cfg(kani)]
    {
        let consumed = has_env && remaining == 2;
        kani::cover!(out.calls == 1 && consumed && status == CallStatus::Ok.as_u8());
        kani::cover!(out.calls == 1 && consumed && status == CallStatus::Err.as_u8());
        kani::cover!(out.calls == 1 && consumed && status == CallStatus::Cancel.as_u8());
        kani::cover!(out.calls == 0 && consumed && status == CallStatus::Err.as_u8());
        kani::cover!(out.calls == 0 && consumed && status == CallStatus::Cancel.as_u8());
        kani::cover!(out.calls == 1 && !has_env && remaining == 3);
        kani::cover!(out.calls == 0 && !has_env && remaining == 3);
    }
}

/// Proves the full `rt_atomic_*` C ABI lifecycle and checked signed `i64` overflow
/// semantics across symbolic `(initial, delta)` values without ever storing a wrapped value.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::destroy::destroy_object_iterative, destroy_handle_leaf)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::cycles::record_suspect_current, unexpected_handle_suspect)
)]
pub(super) fn proof_atomic_c_abi_lifecycle_and_checked_overflow() {
    let initial: i64 = kani::any();
    let delta: i64 = kani::any();

    let counter = AtomicInt::new(initial);
    match initial.checked_add(delta) {
        Some(expected_next) => {
            assert_eq!(counter.try_add(delta), Ok(expected_next));
            assert_eq!(counter.read(), expected_next);
        }
        None => {
            assert_eq!(
                counter.try_add(delta),
                Err(AtomicOverflowError {
                    current: initial,
                    delta,
                })
            );
            // Overflow MUST leave stored value completely unchanged (never wrapped!).
            assert_eq!(counter.read(), initial);
        }
    }

    // Full C ABI lifecycle on bounded non-overflowing inputs.
    let small_init: i64 = kani::any();
    let small_delta: i64 = kani::any();
    let cond = (-1_000_000..=1_000_000).contains(&small_init)
        && (-1_000_000..=1_000_000).contains(&small_delta);
    kani::assume(cond);
    if !cond {
        return;
    }

    let raw = rt_atomic_new(small_init);
    assert!(!raw.is_null());
    // SAFETY: `raw` was freshly allocated by `rt_atomic_new` and inputs cannot overflow.
    unsafe {
        assert_eq!(rt_atomic_read(raw), small_init);
        let after_add = rt_atomic_add(raw, small_delta);
        assert_eq!(after_add, small_init + small_delta);
        let prev = rt_atomic_fetch_add(raw, -small_delta);
        assert_eq!(prev, small_init + small_delta);
        assert_eq!(rt_atomic_read(raw), small_init);
        rt_atomic_store(raw, 42);
        assert_eq!(rt_atomic_read(raw), 42);
        rt_atomic_free(raw);
        rt_atomic_free(core::ptr::null_mut());
    }
}

#[cfg(kani)]
unsafe fn unexpected_channel_destruction(_: *mut ObjHeader) {
    panic!("discarding a non-final claim destroyed the channel handle");
}

/// Proves `RawPayload` single-drop semantics across `RtChannel` (`HandleDesc` +
/// `rt_handle`), null handles, and ownership transfer on `rt_channel_recv`.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
        unexpected_channel_destruction
    )
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::cycles::record_suspect_current, unexpected_handle_suspect)
)]
pub(super) fn proof_channel_raw_item_single_drop_and_c_abi_lifecycle() {
    CHANNEL_DROP_COUNT.store(0, Ordering::Relaxed);
    let transferred: bool = kani::any();
    let word: usize = kani::any();
    let mut out_word = 0usize;

    {
        // SAFETY: `count_channel_word_drop` accepts any `word` once.
        let item = unsafe { RawPayload::from_unsafe(word, Some(count_channel_word_drop)) };
        if transferred {
            let w = item.into_word();
            // SAFETY: `&mut out_word` is a valid stack pointer.
            unsafe { write_opt_usize(&mut out_word, w) };
        } else {
            drop(item);
        }
    }
    assert_eq!(
        CHANNEL_DROP_COUNT.load(Ordering::Relaxed),
        usize::from(!transferred)
    );
    if transferred {
        assert_eq!(out_word, word);
    }

    // Verify ARC-backed `RtChannel` handle lifecycle, descriptor borrow, and null guards.
    let ch = rt_channel_new(0);
    assert!(!ch.is_null());
    // SAFETY: `ch` is a live `RtChannel` handle; null is explicitly handled.
    unsafe {
        use crate::arc::header::{rt_rc_inc, rt_rc_is_unique};
        assert!(channel_ref(core::ptr::null()).is_none());
        rt_rc_inc(ch);
        assert!(!rt_rc_is_unique(ch));
        let first = channel_ref(ch).map(core::ptr::from_ref);
        assert!(first.is_some());
        rt_channel_free(ch);
        assert!(rt_rc_is_unique(ch));
        assert_eq!(channel_ref(ch).map(core::ptr::from_ref), first);
        rt_channel_free(core::ptr::null_mut());

        #[cfg(kani)]
        assert_eq!(
            crate::arc::header::rc_dec_step_kernel(ch, false),
            crate::arc::header::RcDecStep::DestroyNow
        );
        #[cfg(not(kani))]
        rt_channel_free(ch);
    }
}

/// A lock starts and ends inside an object that the compiler allocated. It
/// leaves the count, the description and the value of the object alone.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
pub(super) fn proof_mutex_in_its_object() {
    use crate::sync::mutex::{RtMutex, id_of, note_if_free, rt_mutex_destroy, rt_mutex_init};
    #[repr(C)]
    struct Object {
        mutex: core::mem::MaybeUninit<RtMutex>,
        value: u64,
    }
    let (count, value): (isize, u64) = (kani::any(), kani::any());
    let mut object = Object {
        mutex: core::mem::MaybeUninit::uninit(),
        value,
    };
    let mutex = object.mutex.as_mut_ptr();
    let header = mutex.cast::<ObjHeader>();
    // SAFETY: The object has room for a header, which comes first, and for the
    // lock. The lock is made once, used while it lives and ended once.
    unsafe {
        header.write(ObjHeader::new_shared(&MUTEX_BOX));
        (*header).count.store(count, Ordering::Relaxed);
        rt_mutex_init(mutex);
        assert!(id_of(mutex) > 0, "a lock has its number from the start");
        let place = || crate::arc::actors::roots::place_of(header, &MUTEX_BOX, 64);
        let part = place();
        assert!(
            part as u64 == crate::sync::ids::block_of(id_of(mutex)) % 64,
            "the locks of one thread share a part of the root table"
        );
        assert!((*mutex).take_note().is_none(), "a new lock has no note");
        assert!(note_if_free(mutex), "a new lock is free");
        assert!(
            (*mutex).take_note() == Some(mutex.addr()),
            "the lock belongs to its object"
        );
        assert!(place() == part, "a root keeps its part while it lives");
        rt_mutex_destroy(mutex);
        assert!(
            (*header).count.load(Ordering::Relaxed) == count
                && (*header).desc_ptr() == &raw const MUTEX_BOX,
            "the header outlives the lock"
        );
    }
    assert!(
        object.value == value,
        "the lock stays in front of the value"
    );
    #[cfg(kani)]
    kani::cover!(count < -1, "a shared object with several claims");
}

static MUTEX_BOX: TypeDesc = TypeDesc {
    type_id: 0x4D55_5445_0001,
    size: finch_abi::MUTEX_VALUE_OFFSET,
    align: finch_abi::OBJ_HEADER_ALIGN,
    payload_offset: finch_abi::MUTEX_VALUE_OFFSET,
    flags: TypeFlags::IS_CLASS
        .union(TypeFlags::IS_MUTEX)
        .union(TypeFlags::SHAREABLE),
    drop_hook: None,
    destroy_fields: None,
    visit_strong: None,
    promote_children: None,
};

/// The search may read a value only while no task can own its mutex. A mutex
/// that is owned, or whose queue is being changed, takes no note. The next
/// owner finds the note.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
pub(super) fn proof_mutex_note() {
    use crate::sync::mutex::{RtMutex, note_if_free};
    let owned: bool = kani::any();
    let changing: bool = kani::any();
    let owner = owned.then_some(crate::sync::TaskId(7));
    let mutex = RtMutex::with_owner(&MUTEX_BOX, owner);
    // SAFETY: The object with its lock outlives the calls.
    let note = || unsafe { note_if_free(&raw const mutex) };
    if changing {
        let _change = mutex.hold_queue();
        assert!(!note(), "never wait for another holder");
    }
    let free = note();
    assert!(
        free != owned,
        "an owned mutex hides the value that its owner may replace"
    );
    assert!(
        mutex.take_note() == free.then_some((&raw const mutex).addr()),
        "the next owner finds the note and the address"
    );
    assert!(mutex.take_note().is_none(), "report once");
    #[cfg(kani)]
    {
        kani::cover!(owned && !changing, "owned");
        kani::cover!(!owned && changing, "free after a change of the queue");
    }
}

// A positive capacity must never reach the native diagnostic. Keep this
// branch a failure without expanding stack unwinding and stderr in CBMC.
#[cfg(kani)]
fn unexpected_semaphore_trap() -> ! {
    panic!("positive semaphore capacity must not trap");
}

/// A retained semaphore handle remains valid when its first owner exits.
/// The permit counters conserve capacity across acquisitions, releases
/// and committed grants waiting to resume.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(6))]
#[cfg_attr(
    kani,
    kani::stub(crate::trap::semaphore_without_permits, unexpected_semaphore_trap)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::destroy::destroy_object_iterative, destroy_handle_leaf)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::cycles::record_suspect_current, unexpected_handle_suspect)
)]
pub(super) fn proof_semaphore_c_abi_lifecycle_and_permit_conservation() {
    let cap: usize = kani::any();
    let cond = (1..=4).contains(&cap);
    kani::assume(cond);
    if !cond {
        return;
    }

    let gate = rt_semaphore_new(cap);
    assert!(!gate.is_null());
    // SAFETY: The original and its alias each own one strong reference.
    // Drop one, borrow through the survivor, then drop the last claim.
    unsafe {
        use crate::arc::header::{rt_rc_inc, rt_rc_is_unique};
        rt_rc_inc(gate);
        assert!(!rt_rc_is_unique(gate));
        let first = semaphore(gate) as *const _;
        rt_semaphore_free(gate);
        assert!(rt_rc_is_unique(gate));
        assert!(core::ptr::eq(first, semaphore(gate)));
        rt_semaphore_free(gate);
        rt_semaphore_free(core::ptr::null_mut());
    }

    let mut permits = PermitCounts::new(cap);
    for _ in 0..4 {
        match kani::any::<u8>() {
            0 => {
                let available = permits.available;
                assert_eq!(permits.try_take() == PermitAttempt::Granted, available > 0);
            }
            1 if permits.held > 0 => permits.release(false),
            2 if permits.held > 0 && permits.available == 0 => permits.release(true),
            _ if permits.in_transit > 0 => permits.accept_grant(),
            _ => {}
        }
        assert_eq!(permits.available + permits.held + permits.in_transit, cap);
    }
    #[cfg(kani)]
    {
        kani::cover!(cap == 1, "retain and release a single-permit semaphore");
        kani::cover!(cap == 4, "retain and release the largest tested semaphore");
        kani::cover!(permits.in_transit > 0, "commit a grant before resumption");
    }
}

/// Moving a typed result into a state or error slot preserves the active
/// field and its ownership. An abandoned error has one release and a
/// delivered one transfers that release obligation to its recipient.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(18))]
pub(super) fn proof_service_outcome_buffer_and_out_ptr_bounds() {
    use crate::collections::array::array_elem_ops_copy;
    use crate::stream::elem_box::ElemBox;

    static DROPS: AtomicUsize = AtomicUsize::new(0);
    unsafe extern "C" fn count(_: *mut u8) {
        DROPS.fetch_add(1, Ordering::Relaxed);
    }
    DROPS.store(0, Ordering::Relaxed);
    let val: u8 = kani::any();
    let mut out_u8 = 0u8;
    let use_u8_ptr: bool = kani::any();
    // SAFETY: Pointer is null or a live stack slot.
    unsafe {
        write_opt_u8(
            if use_u8_ptr {
                &mut out_u8
            } else {
                core::ptr::null_mut()
            },
            val,
        );
    }
    assert_eq!(out_u8, if use_u8_ptr { val } else { 0 });

    let failure = kani::any::<bool>();
    let word = kani::any::<u64>();
    let mut layout = array_elem_ops_copy::<[u64; 2]>();
    layout.release = Some(count);
    let words = [u64::from(failure), word];
    // SAFETY: The two words match the counted result slot. Its claim moves.
    let result = unsafe { ElemBox::from_owned((&raw const words).cast(), layout) };
    let mut payload = array_elem_ops_copy::<u64>();
    payload.release = Some(count);
    // SAFETY: The result holds a tag and one owned aligned word at offset 8.
    let decoded = unsafe { take_factory_payload(result, 8, payload, payload) };
    assert_eq!(decoded.is_err(), failure);
    let slot = match decoded {
        Ok(value) | Err(value) => value,
    };
    assert_eq!(DROPS.load(Ordering::Relaxed), 0);
    if kani::any::<bool>() {
        let mut out = 0u64;
        // SAFETY: The recipient owns the moved slot and releases it once.
        unsafe {
            slot.move_into(core::ptr::addr_of_mut!(out).cast());
            assert_eq!(out, word);
            assert_eq!(DROPS.load(Ordering::Relaxed), 0);
            count(core::ptr::addr_of_mut!(out).cast());
        }
    } else {
        drop(slot);
    }
    assert_eq!(DROPS.load(Ordering::Relaxed), 1);
}

/// The low-level word ABI and the typed callback each have one claim.
/// A rejected callback releases its environment without invoking its body.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::destroy::destroy_object_iterative, destroy_handle_leaf)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::cycles::record_suspect_current, unexpected_handle_suspect)
)]
pub(super) fn proof_service_raw_state_and_owned_env_lifecycle() {
    use crate::stream::thunk::Closure;
    unsafe extern "C" fn unused(_: *mut u8, _: *mut u8) -> u8 {
        CallStatus::Cancel.as_u8()
    }
    SERVICE_STATE_DROP_COUNT.store(0, Ordering::Relaxed);
    let has_drop = kani::any::<bool>();
    // SAFETY: `count_service_state_drop` accepts any `word` once.
    drop(unsafe {
        RawPayload::from_unsafe(
            kani::any(),
            if has_drop {
                Some(count_service_state_drop)
            } else {
                None
            },
        )
    });
    assert_eq!(
        SERVICE_STATE_DROP_COUNT.load(Ordering::Relaxed),
        usize::from(has_drop)
    );

    let mut env = ObjHeader::new_shared(&SYNC_KANI_DESC);
    env.count.store(-2, Ordering::Relaxed);
    let has_env = kani::any::<bool>();
    let ptr = if has_env {
        core::ptr::addr_of_mut!(env).cast()
    } else {
        core::ptr::null_mut()
    };
    // SAFETY: One of the two claims belongs to the uninvoked closure.
    // The other keeps the stack header alive through the assertion.
    drop(unsafe { Closure::from_owned(unused as *const (), ptr) });
    assert_eq!(
        env.raw_count_word(Ordering::Relaxed),
        if has_env { -1 } else { -2 }
    );
}

/// Check service error encoding and independent ownership of a module's
/// permanent claim and the pins acquired by two readers.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
        unexpected_service_destruction
    )
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::cycles::record_suspect_current, unexpected_handle_suspect)
)]
pub(super) fn proof_service_c_abi_null_and_lifecycle_guards() {
    use crate::arc::header::rt_rc_is_unique;
    use crate::sync::service::{rt_module_service, rt_service_free, service_ref};
    use core::sync::atomic::AtomicPtr;

    let variant: u8 = kani::any();
    let cond = variant < 3;
    kani::assume(cond);
    if !cond {
        return;
    }
    let (err, expected) = match variant {
        0 => (ServiceError::Unavailable, 1u8),
        1 => (ServiceError::Closed, 2u8),
        _ => (ServiceError::OutcomeUnknown, 3u8),
    };
    let code = service_error_kind_code(err);
    assert_eq!(code, expected);

    let mut err_kind = 0u8;
    let use_ptr: bool = kani::any();
    // SAFETY: Pointer is null or local stack variable.
    unsafe {
        write_opt_u8(
            if use_ptr {
                &mut err_kind
            } else {
                core::ptr::null_mut()
            },
            code,
        );
    }
    assert_eq!(err_kind, if use_ptr { expected } else { 0 });

    let slot = AtomicPtr::new(core::ptr::null_mut());
    // SAFETY: Only rt_module_service manages this dedicated slot. It holds
    // the process-lifetime claim throughout both independent reads.
    unsafe {
        let first = rt_module_service(&slot, 1);
        let second = rt_module_service(&slot, 2);
        assert!(!first.is_null());
        assert_eq!(first, second);
        assert!(core::ptr::eq(service_ref(first), service_ref(second)));
        assert_eq!((*first).raw_count_word(Ordering::Relaxed), -3);
        rt_service_free(first);
        assert_eq!((*second).raw_count_word(Ordering::Relaxed), -2);
        rt_service_free(second);
        let last = slot.load(Ordering::Acquire);
        assert!(rt_rc_is_unique(last));
        rt_service_free(core::ptr::null_mut());
        // A compiled module never tears down the permanent slot. Check
        // the final count transition here. Miri and the native smoke test
        // also run the actual mailbox destructor after all readers exit.
        #[cfg(kani)]
        assert_eq!(
            crate::arc::header::rc_dec_step_kernel(slot.into_inner(), false),
            crate::arc::header::RcDecStep::DestroyNow
        );
        #[cfg(not(kani))]
        rt_service_free(slot.into_inner());
    }
}

// A pin release must never enter mailbox destruction. The failing stub
// also keeps unrelated dynamic job destructors outside this proof.
#[cfg(kani)]
unsafe fn unexpected_service_destruction(_: *mut ObjHeader) {
    panic!("discarding a reader pin destroyed the module service");
}

/// Runs every Kani proof harness in this module as a concrete smoke test under `kani-check`.
#[cfg(all(feature = "kani-check", not(kani)))]
pub(super) fn run_smoke_proofs() {
    proof_signal_subscription();
    proof_trap_site_lookup();
    proof_trap_caller_outside_the_library();
    proof_trap_addresses_of_a_start();
    proof_scope_child_entry_and_publication();
    proof_child_has_one_runner();
    proof_claimed_call_frame();
    proof_actor_static_site_and_mailbox();
    proof_actor_registry_transitions();
    proof_scope_c_abi_handle_and_null_guards();
    proof_scope_raw_alloc_free_alignment_and_zeroing();
    proof_scope_spawn_ctx_single_drop_and_par_task();
    proof_par_result_ownership();
    proof_timeout_c_abi_outputs_and_status_mapping();
    proof_timeout_three_exit_env_cleanup_and_trampoline();
    proof_atomic_c_abi_lifecycle_and_checked_overflow();
    proof_module_atomic_identity();
    proof_channel_raw_item_single_drop_and_c_abi_lifecycle();
    proof_mutex_in_its_object();
    proof_mutex_note();
    super::mutex_abi::run_smoke_proofs();
    proof_semaphore_c_abi_lifecycle_and_permit_conservation();
    proof_service_outcome_buffer_and_out_ptr_bounds();
    proof_service_raw_state_and_owned_env_lifecycle();
    proof_service_c_abi_null_and_lifecycle_guards();
}

/// Moving an immediate turn into the wait graph must preserve the owner
/// exactly once. A nested call on an inline child must restore the mask
/// before restoring the parent, even for identical actor IDs.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(6))]
pub(super) fn proof_actor_registry_transitions() {
    use crate::sync::actor::Request;
    use crate::sync::actor::registry::{Owner, Stack};
    use crate::sync::{TaskId, WaiterHandle};
    let request = Request {
        waiter: WaiterHandle {
            task_id: TaskId(kani::any()),
            generation: kani::any(),
        },
        site: "a",
    };
    let mut slot = Owner::Immediate(request);
    assert_eq!(slot.begin_queue(), Some(request));
    assert!(slot.begin_queue().is_none());
    assert!(matches!(slot, Owner::Queued));

    let parent: usize = kani::any();
    let child: usize = kani::any();
    let mut frames = Stack::new(Some(parent));
    frames.push(None);
    frames.push(Some(child));
    assert_eq!(frames.top, Some(child));
    assert!(frames.restore());
    assert_eq!(frames.top, None);
    assert!(frames.restore());
    assert_eq!(frames.top, Some(parent));
    assert!(!frames.restore());
}

/// Check both serialization orders of dispatch and cancellation, including
/// stale wakes on a previous wait generation and compiler-owned source text.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
pub(super) fn proof_actor_static_site_and_mailbox() {
    use crate::sync::actor::{Resume, resume_decision, static_site};
    use crate::sync::{TaskId, WaiterHandle};
    let present: bool = kani::any();
    let ptr = if present {
        b"A".as_ptr()
    } else {
        core::ptr::null()
    };
    // SAFETY: A one-byte static allocation or the documented null sentinel.
    let site = unsafe { static_site(ptr, 1) };
    assert_eq!(site.as_bytes()[0], if present { b'A' } else { b'<' });
    let make = || WaiterHandle {
        task_id: TaskId(kani::any()),
        generation: kani::any(),
    };
    let owner = make();
    let waiter = make();
    let interrupted: bool = kani::any();
    let decision = resume_decision(owner, waiter, interrupted);
    let dispatched = owner.task_id == waiter.task_id && owner.generation == waiter.generation;
    assert_eq!(decision == Resume::Run, dispatched);
    assert_eq!(decision == Resume::Withdraw, !dispatched && interrupted);
    assert_eq!(decision == Resume::Retry, !dispatched && !interrupted);
}

/// Two callers see the first initial value and the same counter. The
/// permanent slot claim survives independent destruction of both pins.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::destroy::destroy_object_iterative, destroy_handle_leaf)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::cycles::record_suspect_current, unexpected_handle_suspect)
)]
pub(super) fn proof_module_atomic_identity() {
    use crate::sync::rt_module_atomic;
    use core::sync::atomic::AtomicPtr;
    let slot = AtomicPtr::new(core::ptr::null_mut());
    let start: i64 = kani::any();
    let update: i64 = kani::any();
    // SAFETY: This cell is exclusively a runtime module slot. The final
    // release simulates process exit after both borrows have ended.
    unsafe {
        let first = rt_module_atomic(&slot, start);
        let second = rt_module_atomic(&slot, 0);
        assert_eq!(first, second);
        assert_eq!(rt_atomic_read(second), start);
        rt_atomic_store(first, update);
        rt_atomic_free(first);
        assert_eq!(rt_atomic_read(second), update);
        rt_atomic_free(second);
        rt_atomic_free(slot.into_inner());
    }
}

// These sync handles are fixed-size leaves with no weak slots. Check those
// preconditions before calling its actual descriptor destructor and
// allocator directly. The general thread-local destruction worklist has
// independent proofs and is exercised without stubs under Miri.
#[cfg(kani)]
unsafe fn destroy_handle_leaf(obj: *mut ObjHeader) {
    // SAFETY: rc_dec_step_kernel handed the last claim to this hook.
    unsafe {
        assert!(!obj.is_null());
        let desc = (*obj).desc();
        assert!(matches!(
            desc.type_id,
            0x4649_4E43_485F_4154 | 0x4649_4E43_485F_5350
        ));
        assert_eq!((*obj).count.load(Ordering::Relaxed), 0);
        assert!(!desc.flags.can_cycle() && !desc.flags.is_variable_size());
        assert!(desc.drop_hook.is_none() && desc.visit_strong.is_none());
        let Some(destroy) = desc.destroy_fields else {
            panic!("missing sync handle payload cleanup")
        };
        destroy(obj.cast::<u8>().add(desc.payload_offset));
        crate::arc::header::dealloc_fixed_object(obj, desc);
    }
}

#[cfg(kani)]
unsafe fn unexpected_handle_suspect(_: *mut ObjHeader) {
    panic!("sync handle cannot enter cycle collector");
}

/// Every listener observes at most one cancellation. Old pending events
/// do not affect listeners registered after a generation advanced.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_signal_subscription() {
    use crate::scope::signals::should_cancel;
    let mask: u32 = kani::any();
    let code: usize = kani::any();
    let start: u64 = kani::any();
    let first = should_cancel(mask, code, start, start.wrapping_add(1), false);
    assert!(!should_cancel(mask, code, start, start, false));
    assert!(!should_cancel(
        mask,
        code,
        start,
        start.wrapping_add(2),
        true
    ));
    if first {
        assert!(code > 0 && code < 32);
        assert_ne!(mask & (1_u32 << code), 0);
    }
    if code > 0 && code < 32 && mask & (1_u32 << code) != 0 {
        assert!(first);
    }
}

/// The walk to the program's line reads one frame record for each library frame
/// and none above the first caller outside, or above a frame without a row. On
/// a new stack it goes on where the function waits for its body, and nowhere
/// else. It never enters the frame of a parent on the same stack.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(5))]
pub(super) fn proof_trap_caller_outside_the_library() {
    use crate::sched::callers::{Caller, Frame, Frames};
    use crate::sched::segments::Waiting;
    use crate::sched::traps::Found;
    use finch_abi::traps::{CALL, LIBRARY_CALL, NEW_STACK, Row, Site};
    let code = [0_u8; 16];
    let start = code.as_ptr().addr();
    let path = u32::from_ne_bytes(*b"m.fi");
    let words = [2, 4, 0, 4, 7, 1, LIBRARY_CALL, 8, 9, 1, CALL, path];
    let adapter = [1, 0, 0, 1, 0, 0, NEW_STACK];
    let rows = [
        Row {
            function: code.as_ptr(),
            sites: words.as_ptr(),
        },
        Row {
            function: &raw const code[9],
            sites: adapter.as_ptr(),
        },
    ];
    // The program calls the library, which calls itself `inner` times. The last
    // record has no readable neighbour, so one step too many is out of bounds.
    let inner: usize = kani::any();
    kani::assume(inner <= 2);
    let known: bool = kani::any();
    let grown: bool = kani::any();
    let last = start + if known { 8 } else { 12 };
    let back = |depth: usize| if depth < inner { start + 4 } else { last };
    let end = std::ptr::without_provenance(usize::MAX - 7);
    let top = Box::new(Frame {
        above: end,
        back: back(2),
    });
    let middle = Box::new(Frame {
        above: &raw const *top,
        back: back(1),
    });
    let bottom = Box::new(Frame {
        above: &raw const *middle,
        back: back(0),
    });
    // The innermost function may run on a stack of its own. The frame above it
    // belongs to the runtime.
    let body = Box::new(Frame {
        above: end,
        back: start + 10,
    });
    let waiting = Box::new(Waiting {
        frame: &raw const *bottom,
        earlier: std::ptr::without_provenance(usize::MAX - 7),
    });
    let (first, list) = if grown {
        (&raw const *body, &raw const *waiting)
    } else {
        (&raw const *bottom, waiting.earlier)
    };
    let site = Site {
        offset: 4,
        line: 5,
        column: 1,
        reason: LIBRARY_CALL,
    };
    let found = Found {
        site,
        path: b"m.fi",
        name: b"",
        pc: start + 4,
    };
    // How many records of library frames lie below the parent, if there is one.
    let below: usize = kani::any();
    kani::assume(below <= 2);
    let parent = [(&raw const *middle).addr(), (&raw const *top).addr(), 0][below];
    // SAFETY: The table, the linked records and the used list entry are live.
    // KANI: proof_trap_caller_outside_the_library
    let frames = unsafe { Frames::new(&rows, first, list) }.below(parent);
    let found = Caller::new(found, frames).outside().found.site;
    let ends_at_parent = below < 2 && below <= inner;
    let line = match (known && !ends_at_parent, inner.min(below)) {
        (true, _) => 9,
        (false, 0) => 5,
        (false, _) => 7,
    };
    assert!(
        found.line == line,
        "the walk names the first caller outside the library"
    );
    #[cfg(kani)]
    kani::cover!(
        known && inner == 2 && below == 2,
        "found above two library frames"
    );
    #[cfg(kani)]
    kani::cover!(
        known && ends_at_parent,
        "the program is above the parent's frame"
    );
    #[cfg(kani)]
    kani::cover!(!known, "stopped at a frame without a row");
    #[cfg(kani)]
    kani::cover!(known && grown, "found below a new stack");
}

/// The start of a task keeps the addresses of the calls that lead to it. The
/// walk passes the frames of the runtime, then those of generated code, and it
/// reads no record beyond them. It goes on at a new stack as a report does.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(5))]
pub(super) fn proof_trap_addresses_of_a_start() {
    use crate::sched::callers::{Caller, Frame};
    use crate::sched::segments::Waiting;
    use finch_abi::traps::{CALL, NEW_STACK, Row};
    // Generated code, and then the runtime.
    let code = [0_u8; 16];
    let start = code.as_ptr().addr();
    let path = u32::from_ne_bytes(*b"m.fi");
    let words = [2, 4, 0, 4, 7, 1, CALL, 8, 9, 1, CALL, path];
    let adapter = [1, 0, 0, 1, 0, 0, NEW_STACK];
    let rows = [
        Row {
            function: code.as_ptr(),
            sites: words.as_ptr(),
        },
        Row {
            function: &raw const code[9],
            sites: adapter.as_ptr(),
        },
    ];
    let runtime = start + 12;
    let end = std::ptr::without_provenance(usize::MAX - 7);
    // Another part of the runtime called the outer function.
    let outer = Box::new(Frame {
        above: end,
        back: runtime,
    });
    let inner = Box::new(Frame {
        above: &raw const *outer,
        back: start + 8,
    });
    // The first function may run on a stack of its own.
    let adapter = Box::new(Frame {
        above: end,
        back: runtime,
    });
    let body = Box::new(Frame {
        above: &raw const *adapter,
        back: start + 10,
    });
    let waiting = Box::new(Waiting {
        frame: &raw const *inner,
        earlier: end.cast(),
    });
    let grown: bool = kani::any();
    let (first, list) = if grown {
        (&raw const *body, &raw const *waiting)
    } else {
        (&raw const *inner, waiting.earlier)
    };
    // The runtime calls itself up to twice before it looks.
    let near = Box::new(Frame {
        above: first,
        back: start + 4,
    });
    let far = Box::new(Frame {
        above: &raw const *near,
        back: runtime,
    });
    let is_far: bool = kani::any();
    let from = if is_far {
        &raw const *far
    } else {
        &raw const *near
    };
    let is_child: bool = kani::any();
    let parent = if is_child {
        (&raw const *outer).addr()
    } else {
        0
    };
    // SAFETY: The table, the linked records and the used list entry are live.
    // KANI: proof_trap_addresses_of_a_start
    let caller = unsafe { Caller::above(&rows, from, list) };
    assert!(caller.is_some(), "a function of the program is there");
    let Some(caller) = caller else { return };
    assert_eq!(caller.found.pc, start + 4);
    let (mut seen, mut count) = ([0; 3], 0);
    let is_cut = caller.above.below(parent).addresses(|call| {
        seen[count] = call;
        count += 1;
    });
    let wanted = match (grown, is_child) {
        (false, false) => [start + 8, 0, 0],
        (false, true) => [0; 3],
        (true, false) => [start + 10, start + 8, 0],
        (true, true) => [start + 10, 0, 0],
    };
    let is_same = seen[0] == wanted[0] && seen[1] == wanted[1] && seen[2] == wanted[2];
    assert!(is_same, "a start keeps the calls of its own task");
    assert!(!is_cut);
    #[cfg(kani)]
    kani::cover!(grown && !is_child && is_far, "went on at the earlier stack");
    #[cfg(kani)]
    kani::cover!(!grown && is_child, "stopped below the parent");
}

/// A trap lookup reads only the counted record and returns the one site
/// whose instruction stopped, for any program counter.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(6))]
pub(super) fn proof_trap_site_lookup() {
    use crate::sched::traps::find;
    use finch_abi::traps::{CALL, LIBRARY_CALL, Row};
    let code = [0_u8; 16];
    let a: u32 = kani::any();
    let b: u32 = kani::any();
    kani::assume(a < b && b < 16);
    let path = u32::from_ne_bytes(*b"m.fi");
    // Two sites, and a name that ends exactly at the end of the record.
    let call: bool = kani::any();
    let library: bool = kani::any();
    let reason = match (call, library) {
        (true, true) => LIBRARY_CALL,
        (true, false) => CALL,
        (false, _) => 1,
    };
    let name = u32::from_ne_bytes(*b"main");
    let words = [2, 4, 4, a, 11, 1, reason, b, 12, 2, reason, path, name];
    let rows = [Row {
        function: code.as_ptr(),
        sites: words.as_ptr(),
    }];
    let pc: usize = kani::any();
    let start = code.as_ptr().addr();
    let wanted: bool = kani::any();
    // SAFETY: The array holds two complete sites and both texts.
    // KANI: proof_trap_site_lookup
    match unsafe { find(&rows, pc, wanted) } {
        Some(found) => {
            let site = found.site;
            assert_eq!(pc, start + site.offset as usize);
            assert_eq!(wanted, call);
            assert_eq!(site.line, if site.offset == a { 11 } else { 12 });
            assert_eq!((found.path, found.name), (&b"m.fi"[..], &b"main"[..]));
            #[cfg(kani)]
            kani::cover!(site.offset == b, "second site found");
        }
        None => {
            let offset = pc.wrapping_sub(start);
            assert!(wanted != call || (offset != a as usize && offset != b as usize));
            #[cfg(kani)]
            kani::cover!(offset == a as usize, "other kind of site skipped");
            #[cfg(kani)]
            kani::cover!(pc < start, "before the function");
        }
    }
}
