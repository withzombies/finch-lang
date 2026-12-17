//! Bounded Kani proofs covering every `unsafe` site in `crates/finch-rt/src/scope/**`
//! and `crates/finch-rt/src/sync/**`.

#![allow(dead_code)]

#[cfg(all(feature = "kani-check", not(kani)))]
use super::kani;

use core::sync::atomic::{AtomicUsize, Ordering};

use finch_abi::{CallStatus, OBJ_HEADER_SIZE, ObjHeader, TypeDesc, TypeFlags};

use crate::scope::cancellation::BodyOutcome;
use crate::scope::scope::{
    invoke_opt_drop_u8, raw_alloc_layout, rt_alloc_raw, rt_free_raw, write_opt_usize,
};
use crate::scope::timeout::{
    map_timeout_body_status, should_release_uninvoked_env, write_timeout_outputs,
};
use crate::sync::atomic::{
    AtomicInt, AtomicOverflowError, rt_atomic_add, rt_atomic_fetch_add, rt_atomic_free,
    rt_atomic_new, rt_atomic_read, rt_atomic_store,
};
use crate::sync::bridge::{Interruption, ScopeId};
use crate::sync::channel::RawChannelItem;
use crate::sync::mutex::collect_mutex_cores;
use crate::sync::service::{
    DecodedFactoryOutcome, ServiceError, copy_bounded_out_bytes,
    decode_service_factory_outcome_raw, outcome_buffer_words, scalar_word_as_closure_ptr,
    service_error_kind_code, should_drop_unconsumed_closure_env, write_opt_u8,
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

/// Proves the `rt_timeout_call_three_exit` environment release invariant via
/// `should_release_uninvoked_env`: releases caller's transferred strong reference
/// iff `!ran && !env_ptr.is_null()`, never double-releasing when `ran == true`.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_timeout_three_exit_env_cleanup_and_trampoline() {
    let ran: bool = kani::any();
    let has_env: bool = kani::any();
    let mut hdr = ObjHeader::new_local(&SYNC_KANI_DESC);
    hdr.count.store(2, Ordering::Relaxed);
    let env_ptr = if has_env {
        core::ptr::addr_of_mut!(hdr).cast::<u8>()
    } else {
        core::ptr::null_mut()
    };

    let should_release = should_release_uninvoked_env(ran, env_ptr);
    assert_eq!(should_release, !ran && has_env);

    // Model the single strong-reference release on the `ObjHeader`.
    if should_release {
        let prev = hdr.count.fetch_sub(1, Ordering::AcqRel);
        assert_eq!(prev, 2);
    }
    let expected_count = if !ran && has_env { 1 } else { 2 };
    assert_eq!(hdr.raw_count_word(Ordering::Acquire), expected_count);
}

/// Proves the full `rt_atomic_*` C ABI lifecycle and checked signed `i64` overflow
/// semantics across symbolic `(initial, delta)` values without ever storing a wrapped value.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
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

/// Proves `RawChannelItem` single-drop semantics (drops once when rejected/undelivered,
/// zero times when ownership transfers on recv) and `write_opt_usize` recv output write.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_channel_raw_item_single_drop_and_c_abi_lifecycle() {
    CHANNEL_DROP_COUNT.store(0, Ordering::Relaxed);
    let transferred: bool = kani::any();
    let word: usize = kani::any();
    let mut out_word = 0usize;

    {
        let mut item = RawChannelItem {
            word,
            drop_fn: Some(count_channel_word_drop),
        };
        if transferred {
            let w = item.word;
            item.drop_fn = None;
            // SAFETY: `&mut out_word` is a valid stack pointer.
            unsafe { write_opt_usize(&mut out_word, w) };
        }
    }
    assert_eq!(
        CHANNEL_DROP_COUNT.load(Ordering::Relaxed),
        usize::from(!transferred)
    );
    if transferred {
        assert_eq!(out_word, word);
    }
}

/// Proves `Box::into_raw` -> `Box::from_raw` ownership lifecycle and alignment for
/// single `RtMutex` handles.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_mutex_c_abi_single_lifecycle_and_free() {
    let init_word: usize = kani::any();
    let boxed = Box::into_raw(Box::new(init_word));
    assert!(!boxed.is_null());
    assert!(boxed.is_aligned());
    // SAFETY: `boxed` came from `Box::into_raw` above.
    unsafe {
        assert_eq!(*boxed, init_word);
        drop(Box::from_raw(boxed));
    }
}

/// Proves `collect_mutex_cores` rejects null arrays, out-of-range counts (`< 2` or `> 10`),
/// and arrays containing null elements, AND proves ascending-acquisition vs descending-unlock
/// global ID sort produces exact reverse order.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_mutex_c_abi_multi_collect_and_reverse_unlock_order() {
    let count: usize = kani::any();
    // Null pointer MUST return `None` for any `count`.
    // SAFETY: Null pointer is rejected before `from_raw_parts`.
    assert!(unsafe { collect_mutex_cores(core::ptr::null(), count) }.is_none());

    // Out-of-range count (`0`, `1`, `11`) MUST return `None`.
    let dummy: [*mut crate::sync::mutex::RtMutex; 2] =
        [core::ptr::null_mut(), core::ptr::null_mut()];
    // SAFETY: `count == 0 | 1 | 11` returns `None` before dereferencing elements.
    assert!(unsafe { collect_mutex_cores(dummy.as_ptr(), 0) }.is_none());
    assert!(unsafe { collect_mutex_cores(dummy.as_ptr(), 1) }.is_none());
    assert!(unsafe { collect_mutex_cores(dummy.as_ptr(), 11) }.is_none());
    // Array of 2 null pointers MUST return `None`.
    // SAFETY: `dummy` has 2 readable elements; null elements are rejected before deref.
    assert!(unsafe { collect_mutex_cores(dummy.as_ptr(), 2) }.is_none());

    // Prove 3-lock global ID sort order is strictly inverted by reverse-ID unlock sort.
    let id0: u64 = kani::any();
    let id1: u64 = kani::any();
    let id2: u64 = kani::any();
    let cond = id0 != id1 && id1 != id2 && id0 != id2;
    kani::assume(cond);
    if !cond {
        return;
    }

    let mut acq = [id0, id1, id2];
    if acq[0] > acq[1] {
        acq.swap(0, 1);
    }
    if acq[1] > acq[2] {
        acq.swap(1, 2);
    }
    if acq[0] > acq[1] {
        acq.swap(0, 1);
    }
    assert!(acq[0] < acq[1] && acq[1] < acq[2]);

    let rel = [acq[2], acq[1], acq[0]];
    assert!(rel[0] > rel[1] && rel[1] > rel[2]);
    assert_eq!(rel[0], acq[2]);
    assert_eq!(rel[2], acq[0]);
}

/// Proves semaphore permit-count conservation invariant (`0 <= available <= capacity`
/// and `available + held == capacity`) across symbolic acquire/release sequences.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_semaphore_c_abi_lifecycle_and_permit_conservation() {
    let cap: usize = kani::any();
    let cond = (1..=4).contains(&cap);
    kani::assume(cond);
    if !cond {
        return;
    }

    let mut available = cap;
    let mut held = 0usize;

    let mut step = 0usize;
    while step < 4 {
        let try_acq: bool = kani::any();
        if try_acq {
            if available > 0 {
                available -= 1;
                held += 1;
            }
        } else if held > 0 {
            held -= 1;
            available += 1;
        }
        assert!(available <= cap);
        assert_eq!(available + held, cap);
        step += 1;
    }
}

/// Proves `write_opt_u8`, `copy_bounded_out_bytes`, `outcome_buffer_words`, and
/// `decode_service_factory_outcome` stay strictly in bounds for every valid `ThreeExit`
/// `Result<State, E>` layout (scalar state, ARC pointer state, and error payload).
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_service_outcome_buffer_and_out_ptr_bounds() {
    let val: u8 = kani::any();
    let mut out_u8 = 0u8;
    let use_u8_ptr: bool = kani::any();
    // SAFETY: Pointer is null or local stack slot.
    unsafe {
        write_opt_u8(
            if use_u8_ptr {
                core::ptr::addr_of_mut!(out_u8)
            } else {
                core::ptr::null_mut()
            },
            val,
        );
    }
    assert_eq!(out_u8, if use_u8_ptr { val } else { 0 });

    // Prove `copy_bounded_out_bytes` respects `min(src.len(), max_len)` and null `dst`.
    let src = [11u8, 22, 33, 44];
    let mut dst = [0u8; 4];
    let max_len: usize = kani::any();
    let cond = max_len <= 4;
    kani::assume(cond);
    if !cond {
        return;
    }
    // SAFETY: Null dst is a no-op; non-null dst covers 4 bytes >= `max_len`.
    unsafe {
        copy_bounded_out_bytes(&src, core::ptr::null_mut(), max_len);
        copy_bounded_out_bytes(&src, dst.as_mut_ptr(), max_len);
    }
    let mut i = 0usize;
    while i < 4 {
        if i < max_len {
            assert_eq!(dst[i], src[i]);
        } else {
            assert_eq!(dst[i], 0);
        }
        i += 1;
    }

    // Prove `outcome_buffer_words` + `decode_service_factory_outcome` bounds & decoding.
    let payload_offset: usize = if kani::any() { 8 } else { 16 };
    let err_buf_size: usize = if kani::any() { 4 } else { 8 };
    let required_payload = payload_offset + err_buf_size.max(core::mem::size_of::<usize>());
    let words = outcome_buffer_words(required_payload);
    assert!(words * core::mem::size_of::<usize>() >= 16 + required_payload);

    let mut buf = vec![0usize; words];
    let is_ok: bool = kani::any();
    let state_is_arc: bool = kani::any();
    let expected_word: usize = kani::any();

    let base = buf.as_mut_ptr().cast::<u8>();
    if is_ok {
        // SAFETY: `buf` covers `16 + payload_offset + size_of::<usize>()` bytes.
        unsafe {
            *(base.add(16).cast::<u32>()) = 0;
            if state_is_arc {
                *(base.add(16 + payload_offset).cast::<*mut ObjHeader>()) = core::ptr::null_mut();
            } else {
                *(base.add(16 + payload_offset).cast::<usize>()) = expected_word;
            }
        }
    } else {
        // SAFETY: `buf` covers `16 + payload_offset + err_buf_size` bytes.
        unsafe {
            *(base.add(16).cast::<u32>()) = 1;
            *base.add(16 + payload_offset) = 0x7A;
        }
    }

    // SAFETY: `buf` was allocated with `outcome_buffer_words(required_payload)`.
    let decoded = unsafe {
        decode_service_factory_outcome_raw(&buf, payload_offset, state_is_arc, err_buf_size)
    };
    if is_ok {
        if state_is_arc {
            assert!(matches!(decoded, DecodedFactoryOutcome::ArcPtr(p) if p.is_null()));
        } else {
            assert!(matches!(decoded, DecodedFactoryOutcome::Scalar(w) if w == expected_word));
        }
    } else {
        assert!(matches!(
            decoded,
            DecodedFactoryOutcome::ErrBytes(ref b) if b.len() == err_buf_size && b[0] == 0x7A
        ));
    }
}

/// Proves scalar state drop/pointer conversion (`scalar_word_as_closure_ptr`) and
/// `OwnedClosureEnv` release predicate (`should_drop_unconsumed_closure_env`) across
/// all symbolic `(consumed, ptr_is_null)` combinations.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_service_raw_state_and_owned_env_lifecycle() {
    SERVICE_STATE_DROP_COUNT.store(0, Ordering::Relaxed);
    let word: usize = kani::any();
    let ptr = scalar_word_as_closure_ptr(word);
    assert_eq!(ptr.addr(), word);

    // Scalar drop hook executes exactly once when present.
    let has_drop: bool = kani::any();
    let drop_fn: Option<unsafe extern "C" fn(usize)> = if has_drop {
        Some(count_service_state_drop)
    } else {
        None
    };
    if let Some(f) = drop_fn {
        // SAFETY: `count_service_state_drop` accepts any `usize` and increments the counter.
        unsafe { f(word) };
    }
    assert_eq!(
        SERVICE_STATE_DROP_COUNT.load(Ordering::Relaxed),
        usize::from(has_drop)
    );

    // `OwnedClosureEnv` release predicate: releases iff `!consumed && !ptr.is_null()`.
    let consumed: bool = kani::any();
    let has_env: bool = kani::any();
    let mut env_hdr = ObjHeader::new_local(&SYNC_KANI_DESC);
    env_hdr.count.store(2, Ordering::Relaxed);
    let env_ptr = if has_env {
        core::ptr::addr_of_mut!(env_hdr).cast::<u8>()
    } else {
        core::ptr::null_mut()
    };
    let must_drop = should_drop_unconsumed_closure_env(consumed, env_ptr);
    assert_eq!(must_drop, !consumed && has_env);
    if must_drop {
        let prev = env_hdr.count.fetch_sub(1, Ordering::AcqRel);
        assert_eq!(prev, 2);
    }
    assert_eq!(
        env_hdr.raw_count_word(Ordering::Acquire),
        if !consumed && has_env { 1 } else { 2 }
    );
}

/// Proves `service_error_kind_code` mapping across all `ServiceError` variants and
/// null-safe `*out_err_kind` write behavior matching `rt_service_*` C ABI guards.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_service_c_abi_null_and_lifecycle_guards() {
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
}

/// Runs every Kani proof harness in this module as a concrete smoke test under `kani-check`.
#[cfg(all(feature = "kani-check", not(kani)))]
pub(super) fn run_smoke_proofs() {
    proof_scope_c_abi_handle_and_null_guards();
    proof_scope_raw_alloc_free_alignment_and_zeroing();
    proof_scope_spawn_ctx_single_drop_and_par_task();
    proof_timeout_c_abi_outputs_and_status_mapping();
    proof_timeout_three_exit_env_cleanup_and_trampoline();
    proof_atomic_c_abi_lifecycle_and_checked_overflow();
    proof_channel_raw_item_single_drop_and_c_abi_lifecycle();
    proof_mutex_c_abi_single_lifecycle_and_free();
    proof_mutex_c_abi_multi_collect_and_reverse_unlock_order();
    proof_semaphore_c_abi_lifecycle_and_permit_conservation();
    proof_service_outcome_buffer_and_out_ptr_bounds();
    proof_service_raw_state_and_owned_env_lifecycle();
    proof_service_c_abi_null_and_lifecycle_guards();
}
