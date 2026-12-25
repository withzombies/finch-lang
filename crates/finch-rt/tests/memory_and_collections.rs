//! Comprehensive TDD and stress tests for Wave 1 `finch-rt` memory management
//! (`core_io`, ARC, weak control blocks, iterative drop worklist, publication
//! promotion, lazy CoW demotion, Bacon–Rajan cycle collector, outcome records)
//! and Copy-on-Write collections (`String`, `Array`, `Dictionary`, `Set`).

#[path = "memory_and_collections/ownership.rs"]
mod collection_ownership;
#[path = "memory_and_collections/algebra.rs"]
mod set_algebra;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};

use finch_abi::{
    BufferHeader, CycleColor, EMPTY_BUFFER_HANDLE, OBJ_HEADER_SIZE, ObjHeader, RcMode, TypeDesc,
    TypeFlags, VisitCallbackFn,
};
use finch_rt::arc::{
    TaskSuspectList, TelemetrySnapshot, WeakControlBlock, alloc_obj_shared, collect_cycles_current,
    flush_suspects_current, is_sweeping_current, live_outcomes, live_weak_blocks,
    outcome_payload_ptr, rt_alloc_obj, rt_collect_cycles, rt_dealloc_obj, rt_flush_suspects,
    rt_make_shared, rt_make_shared_leaves, rt_outcome_free, rt_outcome_new, rt_rc_dec,
    rt_rc_dec_acyclic, rt_rc_dec_cyclic, rt_rc_inc, rt_rc_is_unique, rt_weak_clear,
    rt_weak_destroy, rt_weak_load, rt_weak_store, suspect_count_current,
    try_demote_unique_cow_buffer,
};
use finch_rt::collections::array::array_new_cyclic;
use finch_rt::collections::{
    ElemOps, NormalizationForm, StringGraphemeCursor, array_elem_ops_copy, array_elem_ops_rc,
    dict_entries, dict_ops_i64_key, dict_ops_string_key, rt_array_append_all, rt_array_get,
    rt_array_insert, rt_array_len, rt_array_new, rt_array_pop, rt_array_push, rt_array_remove,
    rt_array_set, rt_array_slice, rt_buffer_borrow_pin, rt_buffer_borrow_unpin, rt_dict_get,
    rt_dict_insert, rt_dict_len, rt_dict_new, rt_dict_remove, rt_set_contains, rt_set_insert,
    rt_set_len, rt_set_new, rt_set_remove, rt_string_byte_len, rt_string_bytes_ptr,
    rt_string_cluster_count, rt_string_cmp, rt_string_concat, rt_string_eq, rt_string_from_bool,
    rt_string_from_i64, rt_string_from_utf8, rt_string_hash, rt_string_normalize, rt_string_prefix,
    rt_string_slice_utf8, rt_string_suffix, set_ops_i64, set_ops_string, string_as_str,
    string_from_str, string_scalar_count,
};
use finch_rt::core_io::{
    capture_output, format_trap_message, rt_print_bool, rt_print_f64, rt_print_i64, rt_print_str,
    rt_print_u64,
};

// Serialize tests that assert global telemetry deltas (`TelemetrySnapshot::delta_live() == 0`)
// so parallel test threads do not cross-contaminate global counter snapshots.
static TELEMETRY_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn lock_telemetry() -> std::sync::MutexGuard<'static, ()> {
    TELEMETRY_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

// ===========================================================================
// 1. core_io tests
// ===========================================================================

#[test]
fn core_io_prints_all_primitives_and_strings_to_thread_local_sink() {
    let _guard = lock_telemetry();
    let snap = TelemetrySnapshot::capture();

    let hello = string_from_str("hello finch 🐦");
    let (_, out) = capture_output(|| {
        // SAFETY: All print intrinsics accept primitive values or valid/null string handles.
        unsafe {
            rt_print_i64(42);
            rt_print_i64(-7);
            rt_print_u64(18_446_744_073_709_551_615);
            rt_print_f64(3.5);
            rt_print_bool(true);
            rt_print_bool(false);
            rt_print_str(EMPTY_BUFFER_HANDLE);
            rt_print_str(hello);
        }
    });

    assert_eq!(
        out,
        "42\n-7\n18446744073709551615\n3.5\ntrue\nfalse\n\nhello finch 🐦\n"
    );

    // SAFETY: Release owned string handle.
    unsafe {
        rt_rc_dec_acyclic(hello.cast::<ObjHeader>());
    }
    assert_eq!(snap.delta_live(), 0);
}

#[test]
fn core_io_trap_message_formatting() {
    assert_eq!(
        format_trap_message("assertion", "x > 0", "main.finch", 12),
        "finch runtime trap: assertion failed at main.finch:12: x > 0"
    );
    assert_eq!(
        format_trap_message("precondition", "", "lib.finch", 4),
        "finch runtime trap: precondition failed at lib.finch:4"
    );
    assert_eq!(
        format_trap_message("assertion", "boom", "", 0),
        "finch runtime trap: assertion failed: boom"
    );
    assert_eq!(
        format_trap_message("precondition", "", "", 0),
        "finch runtime trap: precondition failed"
    );
}

// ===========================================================================
// 2. Outcome records & partial-init raw dealloc
// ===========================================================================

#[test]
fn outcome_records_allocate_aligned_payload_and_free_cleanly() {
    let before = live_outcomes();
    // SAFETY: Allocate a 24-byte outcome payload, inspect header & payload, then free.
    unsafe {
        let out = rt_outcome_new(24);
        assert!(!out.is_null());
        assert_eq!((*out).payload_size, 24);
        let payload = outcome_payload_ptr(out);
        assert_eq!(payload.addr() % 16, 0);
        // Zero-initialized payload
        for i in 0..24 {
            assert_eq!(*payload.add(i), 0);
        }
        payload.cast::<i64>().write(123456);
        assert_eq!(payload.cast::<i64>().read(), 123456);
        assert_eq!(live_outcomes(), before + 1);
        rt_outcome_free(out);
        rt_outcome_free(core::ptr::null_mut());
    }
    assert_eq!(live_outcomes(), before);
}

// ===========================================================================
// 3. Screen / Token replacement order + weak invalidation + Drop (`guide/src/stdlib/intro.md#value-vs-reference-semantics`)
// ===========================================================================

#[repr(C)]
struct ScreenPayload {
    version: i64,
    token: *mut ObjHeader,
    observed: i64,
}

#[repr(C)]
struct TokenPayload {
    screen_weak: *mut WeakControlBlock,
    token_self_weak_observed_nil: *mut AtomicBool,
    token_self_weak_slot: *mut *mut WeakControlBlock,
}

extern "C" fn screen_destroy_fields(payload: *mut u8) {
    // SAFETY: `payload` points to `ScreenPayload`.
    let screen = unsafe { &mut *payload.cast::<ScreenPayload>() };
    let tok = core::mem::replace(&mut screen.token, core::ptr::null_mut());
    if !tok.is_null() {
        // SAFETY: `Screen` owned one strong claim on `tok`.
        unsafe {
            rt_rc_dec(tok);
        }
    }
}

extern "C" fn token_drop_hook(payload: *mut u8) {
    // SAFETY: `payload` points to `TokenPayload`.
    let tok = unsafe { &mut *payload.cast::<TokenPayload>() };

    // Verify weak references to the dying Token ALREADY yield `nil` before Drop runs!
    if !tok.token_self_weak_slot.is_null() {
        // SAFETY: Slot holds a weak link to this dying token.
        let loaded_self = unsafe { rt_weak_load(tok.token_self_weak_slot) };
        assert!(
            loaded_self.is_null(),
            "weak link to dying Token must yield nil inside Drop"
        );
        // SAFETY: AtomicBool pointer is valid for the test duration.
        unsafe {
            (*tok.token_self_weak_observed_nil).store(true, Ordering::SeqCst);
        }
    }

    // Upgrade `weak var screen: Screen?` — screen is still alive and already at version 2!
    // SAFETY: `screen_weak` is a valid weak slot.
    let screen_obj = unsafe { rt_weak_load(core::ptr::addr_of_mut!(tok.screen_weak)) };
    if !screen_obj.is_null() {
        // SAFETY: `screen_obj` is a live retained strong reference to `Screen`.
        unsafe {
            let screen = &mut *screen_obj
                .cast::<u8>()
                .add(OBJ_HEADER_SIZE)
                .cast::<ScreenPayload>();
            // Replacement order invariant: version is already 2 and token is already nil!
            assert_eq!(screen.version, 2);
            assert!(screen.token.is_null());
            screen.observed = screen.version;
            rt_rc_dec(screen_obj);
        }
    }
}

extern "C" fn token_destroy_fields(payload: *mut u8) {
    // SAFETY: `payload` points to `TokenPayload`.
    let tok = unsafe { &mut *payload.cast::<TokenPayload>() };
    // SAFETY: Destroy the weak slot's control-block claim during field teardown.
    unsafe {
        rt_weak_destroy(core::ptr::addr_of_mut!(tok.screen_weak));
    }
}

static SCREEN_DESC: TypeDesc = TypeDesc {
    type_id: 1001,
    size: OBJ_HEADER_SIZE + core::mem::size_of::<ScreenPayload>(),
    align: 8,
    payload_offset: OBJ_HEADER_SIZE,
    flags: TypeFlags::IS_CLASS,
    drop_hook: None,
    destroy_fields: Some(screen_destroy_fields),
    visit_strong: None,
    promote_children: None,
};

static TOKEN_DESC: TypeDesc = TypeDesc {
    type_id: 1002,
    size: OBJ_HEADER_SIZE + core::mem::size_of::<TokenPayload>(),
    align: 8,
    payload_offset: OBJ_HEADER_SIZE,
    flags: TypeFlags::IS_CLASS.union(TypeFlags::HAS_DROP),
    drop_hook: Some(token_drop_hook),
    destroy_fields: Some(token_destroy_fields),
    visit_strong: None,
    promote_children: None,
};

#[test]
fn screen_token_replacement_order_weak_invalidation_and_drop() {
    let _guard = lock_telemetry();
    let snap = TelemetrySnapshot::capture();
    let weak_before = live_weak_blocks();

    let saw_self_weak_nil = AtomicBool::new(false);
    let mut external_weak_to_token: *mut WeakControlBlock = core::ptr::null_mut();

    // SAFETY: All pointers are properly allocated and released according to ARC rules.
    unsafe {
        let screen_obj = rt_alloc_obj(&SCREEN_DESC);
        let screen: *mut ScreenPayload = screen_obj
            .cast::<u8>()
            .add(OBJ_HEADER_SIZE)
            .cast::<ScreenPayload>();
        (*screen).version = 0;
        (*screen).token = core::ptr::null_mut();
        (*screen).observed = 0;

        // First assignment: version = 1, token = .some(Token(screen: .some(screen)))
        let token_obj = rt_alloc_obj(&TOKEN_DESC);
        let token: *mut TokenPayload = token_obj
            .cast::<u8>()
            .add(OBJ_HEADER_SIZE)
            .cast::<TokenPayload>();
        rt_weak_store(core::ptr::addr_of_mut!((*token).screen_weak), screen_obj);
        (*token).token_self_weak_observed_nil = core::ptr::addr_of!(saw_self_weak_nil).cast_mut();
        (*token).token_self_weak_slot = core::ptr::addr_of_mut!(external_weak_to_token);

        // Create an external weak link to `token_obj` and verify it upgrades while live.
        rt_weak_store(core::ptr::addr_of_mut!(external_weak_to_token), token_obj);
        let check_live = rt_weak_load(core::ptr::addr_of_mut!(external_weak_to_token));
        assert_eq!(check_live, token_obj);
        rt_rc_dec(check_live);

        // Install (version: 1, token: .some(token_obj))
        (*screen).version = 1;
        (*screen).token = token_obj; // moves ownership into screen

        // Second assignment (strict replacement order):
        // 1. Stash displaced claim (`old_tok`).
        // 2. Install complete new state (`version = 2, token = nil`).
        // 3. Release displaced claim (`rt_rc_dec(old_tok)`).
        let old_tok = (*screen).token;
        (*screen).version = 2;
        (*screen).token = core::ptr::null_mut();
        rt_rc_dec(old_tok);

        // Expect observed == 2, weak link to Token observed nil during Drop, Drop ran once.
        assert_eq!((*screen).observed, 2);
        assert!(saw_self_weak_nil.load(Ordering::SeqCst));
        assert_eq!(snap.delta_drops(), 1);

        // Clear external weak slot and drop screen.
        rt_weak_clear(core::ptr::addr_of_mut!(external_weak_to_token));
        rt_rc_dec(screen_obj);
    }

    assert_eq!(snap.delta_live(), 0);
    assert_eq!(live_weak_blocks(), weak_before);
}

// ===========================================================================
// 4. 100,000-node linked list iterative drop on small stack (`guide/src/stdlib/intro.md#value-vs-reference-semantics`)
// ===========================================================================

static LIST_DROP_COUNTER: AtomicUsize = AtomicUsize::new(0);

#[repr(C)]
struct ListNodePayload {
    value: i64,
    next: *mut ObjHeader,
}

extern "C" fn list_node_drop(_payload: *mut u8) {
    LIST_DROP_COUNTER.fetch_add(1, Ordering::Relaxed);
}

extern "C" fn list_node_destroy_fields(payload: *mut u8) {
    // SAFETY: `payload` points to `ListNodePayload`.
    let node = unsafe { &mut *payload.cast::<ListNodePayload>() };
    let next = core::mem::replace(&mut node.next, core::ptr::null_mut());
    if !next.is_null() {
        // SAFETY: `next` is an owned child reference; iterative worklist intercepts recursion!
        unsafe {
            rt_rc_dec_acyclic(next);
        }
    }
}

static LIST_NODE_DESC: TypeDesc = TypeDesc {
    type_id: 1003,
    size: OBJ_HEADER_SIZE + core::mem::size_of::<ListNodePayload>(),
    align: 8,
    payload_offset: OBJ_HEADER_SIZE,
    flags: TypeFlags::IS_CLASS.union(TypeFlags::HAS_DROP),
    drop_hook: Some(list_node_drop),
    destroy_fields: Some(list_node_destroy_fields),
    visit_strong: None,
    promote_children: None,
};

#[test]
fn drop_100k_node_linked_list_iteratively_without_stack_overflow() {
    let _guard = lock_telemetry();
    let snap = TelemetrySnapshot::capture();
    let drops_before = LIST_DROP_COUNTER.load(Ordering::SeqCst);

    // Run on a tiny 128 KiB OS thread stack where 100,000 recursive calls would overflow immediately.
    let handle = std::thread::Builder::new()
        .name("finch-100k-drop".into())
        .stack_size(128 * 1024)
        .spawn(|| {
            #[cfg(miri)]
            const N: usize = 200;
            #[cfg(not(miri))]
            const N: usize = 100_000;
            // SAFETY: Allocates and links `N` nodes, then drops head iteratively.
            unsafe {
                let mut head: *mut ObjHeader = core::ptr::null_mut();
                for i in 0..N {
                    let node_obj = rt_alloc_obj(&LIST_NODE_DESC);
                    let payload = &mut *node_obj
                        .cast::<u8>()
                        .add(OBJ_HEADER_SIZE)
                        .cast::<ListNodePayload>();
                    payload.value = i as i64;
                    payload.next = head;
                    head = node_obj;
                }
                rt_rc_dec_acyclic(head);
            }
        })
        .expect("failed to spawn 128 KiB stack test thread");

    handle
        .join()
        .expect("100,000-node iterative drop panicked or overflowed stack");

    #[cfg(miri)]
    const EXPECTED_N: usize = 200;
    #[cfg(not(miri))]
    const EXPECTED_N: usize = 100_000;
    assert_eq!(
        LIST_DROP_COUNTER.load(Ordering::SeqCst) - drops_before,
        EXPECTED_N
    );
    assert_eq!(snap.delta_drops(), EXPECTED_N);
    assert_eq!(snap.delta_live(), 0);
}

// ===========================================================================
// 5. Weak reference address reuse & concurrent upgrade-vs-drop race (`guide/src/structs-and-classes.md#breaking-reference-cycles-with-weak-var`)
// ===========================================================================

static SIMPLE_CLASS_DROPS: AtomicUsize = AtomicUsize::new(0);

#[repr(C)]
struct SimplePayload {
    tag: i64,
}

extern "C" fn simple_drop(_payload: *mut u8) {
    SIMPLE_CLASS_DROPS.fetch_add(1, Ordering::Relaxed);
}

static SIMPLE_CLASS_DESC: TypeDesc = TypeDesc {
    type_id: 1004,
    size: OBJ_HEADER_SIZE + core::mem::size_of::<SimplePayload>(),
    align: 8,
    payload_offset: OBJ_HEADER_SIZE,
    flags: TypeFlags::IS_CLASS.union(TypeFlags::HAS_DROP),
    drop_hook: Some(simple_drop),
    destroy_fields: None,
    visit_strong: None,
    promote_children: None,
};

#[test]
fn weak_reference_never_revives_on_recycled_address_and_failed_init_skips_drop() {
    let _guard = lock_telemetry();
    let snap = TelemetrySnapshot::capture();
    let weak_before = live_weak_blocks();

    // SAFETY: Exercises weak invalidation across address reuse and raw `rt_dealloc_obj`.
    unsafe {
        let obj1 = rt_alloc_obj(&SIMPLE_CLASS_DESC);
        let orig_addr = obj1 as usize;
        let mut weak_slot: *mut WeakControlBlock = core::ptr::null_mut();
        rt_weak_store(core::ptr::addr_of_mut!(weak_slot), obj1);

        // Drop `obj1` -> weak_slot expires.
        rt_rc_dec(obj1);
        assert!(rt_weak_load(core::ptr::addr_of_mut!(weak_slot)).is_null());

        // Allocate many identical objects to trigger allocator address reuse.
        let mut fresh = Vec::new();
        let mut reused_address = false;
        #[cfg(miri)]
        const REUSE_ROUNDS: usize = 16;
        #[cfg(not(miri))]
        const REUSE_ROUNDS: usize = 128;
        for _ in 0..REUSE_ROUNDS {
            let candidate = rt_alloc_obj(&SIMPLE_CLASS_DESC);
            if candidate as usize == orig_addr {
                reused_address = true;
            }
            // Expired weak slot must NEVER revive even when `orig_addr` is reused!
            assert!(rt_weak_load(core::ptr::addr_of_mut!(weak_slot)).is_null());
            fresh.push(candidate);
        }
        // Sanity: allocator usually reuses freed slab address, and either way weak never revives.
        let _ = reused_address;

        // Also verify `rt_dealloc_obj` (failed construction rollback) skips `Drop` and invalidates weak.
        let drops_before_dealloc = snap.delta_drops();
        let partial = rt_alloc_obj(&SIMPLE_CLASS_DESC);
        let mut partial_weak: *mut WeakControlBlock = core::ptr::null_mut();
        rt_weak_store(core::ptr::addr_of_mut!(partial_weak), partial);
        rt_dealloc_obj(partial);
        assert_eq!(snap.delta_drops(), drops_before_dealloc);
        assert!(rt_weak_load(core::ptr::addr_of_mut!(partial_weak)).is_null());
        rt_weak_clear(core::ptr::addr_of_mut!(partial_weak));

        for obj in fresh {
            rt_rc_dec(obj);
        }
        rt_weak_clear(core::ptr::addr_of_mut!(weak_slot));
    }

    assert_eq!(snap.delta_live(), 0);
    assert_eq!(live_weak_blocks(), weak_before);
}

#[test]
fn concurrent_shared_arc_and_weak_load_vs_final_release_race() {
    let _guard = lock_telemetry();
    let snap = TelemetrySnapshot::capture();
    let weak_before = live_weak_blocks();

    #[cfg(miri)]
    const ITERS: usize = 4;
    #[cfg(not(miri))]
    const ITERS: usize = 500;
    #[cfg(miri)]
    const WEAK_LOADS: usize = 4;
    #[cfg(not(miri))]
    const WEAK_LOADS: usize = 16;
    let drops_before = SIMPLE_CLASS_DROPS.load(Ordering::SeqCst);

    for _ in 0..ITERS {
        // SAFETY: Allocate one shared object and race weak upgrades from 4 worker threads
        // against the main thread releasing the final strong reference.
        unsafe {
            let obj = alloc_obj_shared(&SIMPLE_CLASS_DESC);
            let mut weak_slots: [*mut WeakControlBlock; 4] = [core::ptr::null_mut(); 4];
            for slot in &mut weak_slots {
                rt_weak_store(slot as *mut *mut WeakControlBlock, obj);
            }

            struct SendWeakPtr(*mut WeakControlBlock);
            // SAFETY: Each thread receives its own weak control block reference to upgrade and destroy.
            unsafe impl Send for SendWeakPtr {}

            let barrier = Arc::new(std::sync::Barrier::new(5));
            let mut threads = Vec::with_capacity(4);
            for slot in weak_slots {
                let b = Arc::clone(&barrier);
                let send_slot = SendWeakPtr(slot);
                threads.push(std::thread::spawn(move || {
                    let send_slot = send_slot;
                    let mut local_slot = send_slot.0;
                    b.wait();
                    for _ in 0..WEAK_LOADS {
                        let upgraded = rt_weak_load(core::ptr::addr_of_mut!(local_slot));
                        if !upgraded.is_null() {
                            // Verify strong count is strictly > 0 while we hold our upgraded claim.
                            assert!((*upgraded).strong_count(Ordering::Acquire) >= 1);
                            rt_rc_dec(upgraded);
                        }
                    }
                    rt_weak_destroy(core::ptr::addr_of_mut!(local_slot));
                }));
            }

            barrier.wait();
            rt_rc_dec(obj);

            for t in threads {
                t.join().expect("weak race thread panicked");
            }
        }
    }

    assert_eq!(
        SIMPLE_CLASS_DROPS.load(Ordering::SeqCst) - drops_before,
        ITERS
    );
    assert_eq!(snap.delta_live(), 0);
    assert_eq!(live_weak_blocks(), weak_before);
}

// ===========================================================================
// 6. Promotion (diamond + exclusive send leaves) & Lazy CoW Demotion (`guide/src/stdlib/intro.md#value-vs-reference-semantics`)
// ===========================================================================

#[repr(C)]
struct PairPayload {
    left: *mut ObjHeader,
    right: *mut ObjHeader,
}

extern "C" fn pair_destroy(payload: *mut u8) {
    // SAFETY: `payload` points to `PairPayload`.
    let pair = unsafe { &mut *payload.cast::<PairPayload>() };
    let l = core::mem::replace(&mut pair.left, core::ptr::null_mut());
    let r = core::mem::replace(&mut pair.right, core::ptr::null_mut());
    // SAFETY: Owned child references.
    unsafe {
        rt_rc_dec(l);
        rt_rc_dec(r);
    }
}

extern "C" fn pair_visit(payload: *mut u8, cb: VisitCallbackFn, ctx: *mut u8) {
    // SAFETY: `payload` points to `PairPayload`.
    let pair = unsafe { &*payload.cast::<PairPayload>() };
    if !pair.left.is_null() {
        cb(pair.left, ctx);
    }
    if !pair.right.is_null() {
        cb(pair.right, ctx);
    }
}

static SHAREABLE_PAIR_DESC: TypeDesc = TypeDesc {
    type_id: 1005,
    size: OBJ_HEADER_SIZE + core::mem::size_of::<PairPayload>(),
    align: 8,
    payload_offset: OBJ_HEADER_SIZE,
    flags: TypeFlags::SHAREABLE,
    drop_hook: None,
    destroy_fields: Some(pair_destroy),
    visit_strong: Some(pair_visit),
    promote_children: None,
};

static LOCAL_NODE_PAIR_DESC: TypeDesc = TypeDesc {
    type_id: 1006,
    size: OBJ_HEADER_SIZE + core::mem::size_of::<PairPayload>(),
    align: 8,
    payload_offset: OBJ_HEADER_SIZE,
    flags: TypeFlags::IS_CLASS, // NOT SHAREABLE
    drop_hook: None,
    destroy_fields: Some(pair_destroy),
    visit_strong: Some(pair_visit),
    promote_children: None,
};

#[test]
fn diamond_promotion_visits_once_and_make_shared_leaves_preserves_local_classes() {
    let _guard = lock_telemetry();
    let snap = TelemetrySnapshot::capture();

    // SAFETY: Builds a diamond `root -> (left, right) -> shared_leaf` and tests `rt_make_shared`.
    unsafe {
        let leaf = string_from_str("diamond-leaf").cast::<ObjHeader>();
        let already_shared = string_from_str("already-shared").cast::<ObjHeader>();
        rt_make_shared(already_shared);
        assert_eq!((*already_shared).raw_count_word(Ordering::Acquire), -1);

        let left = rt_alloc_obj(&SHAREABLE_PAIR_DESC);
        let right = rt_alloc_obj(&SHAREABLE_PAIR_DESC);
        let root = rt_alloc_obj(&SHAREABLE_PAIR_DESC);

        // Retain `leaf` for both `left` and `right` (total count = 2, Local(+2)).
        rt_rc_inc(leaf);
        let lp = &mut *left.cast::<u8>().add(OBJ_HEADER_SIZE).cast::<PairPayload>();
        lp.left = leaf;
        lp.right = already_shared;

        let rp = &mut *right
            .cast::<u8>()
            .add(OBJ_HEADER_SIZE)
            .cast::<PairPayload>();
        rp.left = leaf;
        rp.right = core::ptr::null_mut();

        let root_p = &mut *root.cast::<u8>().add(OBJ_HEADER_SIZE).cast::<PairPayload>();
        root_p.left = left;
        root_p.right = right;

        assert_eq!((*leaf).raw_count_word(Ordering::Relaxed), 2);
        assert_eq!((*root).mode(Ordering::Relaxed), RcMode::Local);

        // Promote diamond: `leaf` must flip from `+2` to `-2` ONCE (not twice!).
        rt_make_shared(root);
        assert_eq!((*root).raw_count_word(Ordering::Acquire), -1);
        assert_eq!((*left).raw_count_word(Ordering::Acquire), -1);
        assert_eq!((*right).raw_count_word(Ordering::Acquire), -1);
        assert_eq!((*leaf).raw_count_word(Ordering::Acquire), -2);
        assert_eq!((*already_shared).raw_count_word(Ordering::Acquire), -1);

        rt_rc_dec(root);
    }

    // Now test `rt_make_shared_leaves`: local non-Send class owning a shareable String.
    // SAFETY: Builds `local_box -> (local_name, null)` and calls `rt_make_shared_leaves`.
    unsafe {
        let name = string_from_str("shared-leaf-name").cast::<ObjHeader>();
        rt_rc_inc(name); // sender keeps an alias (`Local(2)`)
        let local_box = rt_alloc_obj(&LOCAL_NODE_PAIR_DESC);
        let p = &mut *local_box
            .cast::<u8>()
            .add(OBJ_HEADER_SIZE)
            .cast::<PairPayload>();
        p.left = name;
        p.right = core::ptr::null_mut();

        rt_make_shared_leaves(local_box);
        // Local class stays `Local(+1)` for exclusive transfer, while shareable `String` becomes `Shared(-2)`!
        assert_eq!((*local_box).raw_count_word(Ordering::Acquire), 1);
        assert_eq!((*name).raw_count_word(Ordering::Acquire), -2);

        rt_rc_dec(local_box);
        assert_eq!((*name).raw_count_word(Ordering::Acquire), -1);
        rt_rc_dec(name);
    }

    assert_eq!(snap.delta_live(), 0);
}

/// A closure that captures another closure has no static `Send` flag. Several
/// tasks may still own the inner environment, so its count must be atomic. An
/// environment that reaches a private object belongs to the receiver alone.
#[test]
fn leaves_promotion_follows_what_an_unflagged_environment_holds() {
    static ENV_DESC: TypeDesc = TypeDesc {
        flags: TypeFlags::NONE,
        ..SHAREABLE_PAIR_DESC
    };
    let _guard = lock_telemetry();
    let snap = TelemetrySnapshot::capture();

    // SAFETY: Each `pair` stores two owned or null handles in a live payload.
    // The graph is released once through its root.
    unsafe {
        let pair = |desc: &'static TypeDesc, left: *mut ObjHeader, right: *mut ObjHeader| {
            let object = rt_alloc_obj(desc);
            let payload = &mut *object
                .cast::<u8>()
                .add(OBJ_HEADER_SIZE)
                .cast::<PairPayload>();
            payload.left = left;
            payload.right = right;
            object
        };
        let null = core::ptr::null_mut();
        let word = |object: *mut ObjHeader| (*object).raw_count_word(Ordering::Acquire);

        let text = string_from_str("captured").cast::<ObjHeader>();
        let inner = pair(&ENV_DESC, text, null);
        rt_rc_inc(inner); // another task keeps the same closure
        let outer = pair(&ENV_DESC, inner, null);

        let item = pair(&LOCAL_NODE_PAIR_DESC, null, null);
        let holds_item = pair(&ENV_DESC, item, null);
        let nested = pair(&ENV_DESC, holds_item, null);
        let root = pair(&ENV_DESC, outer, nested);

        rt_make_shared_leaves(root);
        assert_eq!((word(text), word(inner), word(outer)), (-1, -2, -1));
        assert_eq!((word(item), word(holds_item)), (1, 1));
        assert_eq!((word(nested), word(root)), (1, 1));

        rt_rc_dec(root);
        assert_eq!(word(inner), -1);
        rt_rc_dec(inner);
    }
    assert_eq!(snap.delta_live(), 0);
}

#[test]
fn lazy_cow_demotion_last_owner_foreign_borrow_and_republication() {
    let _guard = lock_telemetry();
    let snap = TelemetrySnapshot::capture();

    let ops = array_elem_ops_rc();

    // SAFETY: Follows `guide/src/stdlib/intro.md#value-vs-reference-semantics`.
    unsafe {
        // Allocate array of Strings with spare capacity (cap = 4).
        let mut arr = rt_array_new(4, &ops);
        let s1 = string_from_str("alpha");
        let s2 = string_from_str("beta");
        arr = rt_array_push(arr, core::ptr::addr_of!(s1).cast::<u8>(), &ops);
        arr = rt_array_push(arr, core::ptr::addr_of!(s2).cast::<u8>(), &ops);
        // Release local temps (array holds the sole claims on s1 and s2).
        rt_rc_dec(s1.cast::<ObjHeader>());
        rt_rc_dec(s2.cast::<ObjHeader>());

        assert_eq!((*arr).header.raw_count_word(Ordering::Relaxed), 1);
        assert_eq!((*s1).header.raw_count_word(Ordering::Relaxed), 1);

        // Publish to child: retain + promote to Shared(-2).
        rt_rc_inc(arr.cast::<ObjHeader>());
        rt_make_shared(arr.cast::<ObjHeader>());
        assert_eq!((*arr).header.raw_count_word(Ordering::Acquire), -2);
        assert_eq!((*s1).header.raw_count_word(Ordering::Acquire), -1);
        assert_eq!((*s2).header.raw_count_word(Ordering::Acquire), -1);

        // Child finishes and releases its claim (`-2 -> -1`).
        rt_rc_dec(arr.cast::<ObjHeader>());
        assert_eq!((*arr).header.raw_count_word(Ordering::Acquire), -1);

        // Verify reads, `is_unique`, retains, and drops NEVER demote!
        let demotions_before = snap.delta_demotions();
        assert_eq!(rt_array_len(arr), 2);
        assert!(rt_rc_is_unique(arr.cast::<ObjHeader>()));
        let mut read_elem: *mut BufferHeader = EMPTY_BUFFER_HANDLE;
        rt_array_get(arr, 0, core::ptr::addr_of_mut!(read_elem).cast::<u8>());
        assert_eq!(string_as_str(read_elem), "alpha");
        rt_rc_dec(read_elem.cast::<ObjHeader>());
        // Retain & drop handle: `-1 -> -2 -> -1`, still Shared, zero demotions!
        rt_rc_inc(arr.cast::<ObjHeader>());
        assert_eq!((*arr).header.raw_count_word(Ordering::Acquire), -2);
        rt_rc_dec(arr.cast::<ObjHeader>());
        assert_eq!((*arr).header.raw_count_word(Ordering::Acquire), -1);
        assert_eq!(snap.delta_demotions(), demotions_before);

        // Pin foreign borrow: `try_demote_unique_cow_buffer` MUST refuse, and
        // `rt_array_push` MUST take the CoW copy path preserving the pinned buffer!
        rt_buffer_borrow_pin(arr);
        assert!(!try_demote_unique_cow_buffer(arr));
        let pinned_orig = arr;
        // Keep a separate handle so `pinned_orig` stays alive while pinned.
        rt_rc_inc(pinned_orig.cast::<ObjHeader>());
        let s_pinned = string_from_str("pinned-copy");
        let copied = rt_array_push(arr, core::ptr::addr_of!(s_pinned).cast::<u8>(), &ops);
        rt_rc_dec(s_pinned.cast::<ObjHeader>());
        assert_ne!(copied, pinned_orig);
        assert_eq!(rt_array_len(pinned_orig), 2);
        assert_eq!(rt_array_len(copied), 3);
        rt_rc_dec(copied.cast::<ObjHeader>());
        rt_buffer_borrow_unpin(pinned_orig);
        // Now `pinned_orig` is back to sole owner `Shared(-1)` with `foreign_borrows == 0`!
        arr = pinned_orig;
        assert_eq!((*arr).header.raw_count_word(Ordering::Acquire), -1);

        // Exclusive in-place append: MUST lazily demote outer buffer `-1 -> +1`,
        // reuse the exact same buffer pointer, and leave existing children `Shared`
        // while the newly appended string stays `Local`!
        let s3 = string_from_str("gamma");
        assert_eq!((*s3).header.raw_count_word(Ordering::Relaxed), 1);
        let addr_before = arr as usize;
        arr = rt_array_push(arr, core::ptr::addr_of!(s3).cast::<u8>(), &ops);
        rt_rc_dec(s3.cast::<ObjHeader>());

        assert_eq!(
            arr as usize, addr_before,
            "unique buffer with spare cap must reuse storage"
        );
        assert_eq!(
            (*arr).header.raw_count_word(Ordering::Acquire),
            1,
            "outer buffer must demote to Local(+1)"
        );
        assert_eq!(snap.delta_demotions(), demotions_before + 1);
        assert_eq!(
            (*s1).header.raw_count_word(Ordering::Acquire),
            -1,
            "existing child stays Shared"
        );
        assert_eq!(
            (*s3).header.raw_count_word(Ordering::Acquire),
            1,
            "new child stays Local"
        );

        // Re-publish: promotes demoted outer array and new Local child `s3`, skipping `s1`/`s2`!
        rt_make_shared(arr.cast::<ObjHeader>());
        assert_eq!((*arr).header.raw_count_word(Ordering::Acquire), -1);
        assert_eq!((*s1).header.raw_count_word(Ordering::Acquire), -1);
        assert_eq!((*s3).header.raw_count_word(Ordering::Acquire), -1);

        rt_rc_dec(arr.cast::<ObjHeader>());
    }

    assert_eq!(snap.delta_live(), 0);
}

// ===========================================================================
// 7. Per-task Bacon–Rajan cycle collector (`guide/src/structs-and-classes.md#breaking-reference-cycles-with-weak-var`)
// ===========================================================================

#[repr(C)]
struct CycleNodePayload {
    edge1: *mut ObjHeader,
    edge2: *mut ObjHeader,
    aux: *mut ObjHeader,
}

extern "C" fn cycle_node_destroy(payload: *mut u8) {
    // SAFETY: `payload` points to `CycleNodePayload`.
    let n = unsafe { &mut *payload.cast::<CycleNodePayload>() };
    let e1 = core::mem::replace(&mut n.edge1, core::ptr::null_mut());
    let e2 = core::mem::replace(&mut n.edge2, core::ptr::null_mut());
    let aux = core::mem::replace(&mut n.aux, core::ptr::null_mut());
    // SAFETY: Release owned children.
    unsafe {
        rt_rc_dec_cyclic(e1);
        rt_rc_dec_cyclic(e2);
        rt_rc_dec(aux);
    }
}

extern "C" fn cycle_node_visit(payload: *mut u8, cb: VisitCallbackFn, ctx: *mut u8) {
    // SAFETY: `payload` points to `CycleNodePayload`.
    let n = unsafe { &*payload.cast::<CycleNodePayload>() };
    if !n.edge1.is_null() {
        cb(n.edge1, ctx);
    }
    if !n.edge2.is_null() {
        cb(n.edge2, ctx);
    }
    if !n.aux.is_null() {
        cb(n.aux, ctx);
    }
}

static CYCLE_NODE_DESC: TypeDesc = TypeDesc {
    type_id: 1007,
    size: OBJ_HEADER_SIZE + core::mem::size_of::<CycleNodePayload>(),
    align: 8,
    payload_offset: OBJ_HEADER_SIZE,
    flags: TypeFlags::IS_CLASS
        .union(TypeFlags::CAN_CYCLE)
        .union(TypeFlags::REACHES_CYCLE),
    drop_hook: None,
    destroy_fields: Some(cycle_node_destroy),
    visit_strong: Some(cycle_node_visit),
    promote_children: None,
};

#[repr(C)]
struct SubSlotPayload {
    active: AtomicBool,
    drop_ran_while_sweeping: AtomicBool,
    drop_count: AtomicUsize,
}

static SUB_SLOT_DESC: TypeDesc = TypeDesc {
    type_id: 1008,
    size: OBJ_HEADER_SIZE + core::mem::size_of::<SubSlotPayload>(),
    align: 8,
    payload_offset: OBJ_HEADER_SIZE,
    flags: TypeFlags::IS_CLASS,
    drop_hook: None,
    destroy_fields: None,
    visit_strong: None,
    promote_children: None,
};

#[repr(C)]
struct SubscriptionPayload {
    slot: *mut ObjHeader,
}

extern "C" fn subscription_drop(payload: *mut u8) {
    // SAFETY: `payload` points to `SubscriptionPayload`.
    let sub = unsafe { &*payload.cast::<SubscriptionPayload>() };
    if !sub.slot.is_null() {
        // SAFETY: `slot` is still alive until after `Drop` returns.
        let slot = unsafe {
            &*sub
                .slot
                .cast::<u8>()
                .add(OBJ_HEADER_SIZE)
                .cast::<SubSlotPayload>()
        };
        if is_sweeping_current() {
            slot.drop_ran_while_sweeping.store(true, Ordering::SeqCst);
        }
        slot.active.store(false, Ordering::SeqCst);
        slot.drop_count.fetch_add(1, Ordering::SeqCst);
    }
}

extern "C" fn subscription_destroy(payload: *mut u8) {
    // SAFETY: `payload` points to `SubscriptionPayload`.
    let sub = unsafe { &mut *payload.cast::<SubscriptionPayload>() };
    let slot = core::mem::replace(&mut sub.slot, core::ptr::null_mut());
    if !slot.is_null() {
        // SAFETY: Release owned `Slot` reference.
        unsafe {
            rt_rc_dec_acyclic(slot);
        }
    }
}

static SUBSCRIPTION_DESC: TypeDesc = TypeDesc {
    type_id: 1009,
    size: OBJ_HEADER_SIZE + core::mem::size_of::<SubscriptionPayload>(),
    align: 8,
    payload_offset: OBJ_HEADER_SIZE,
    flags: TypeFlags::IS_CLASS.union(TypeFlags::HAS_DROP), // !CAN_CYCLE, !REACHES_CYCLE
    drop_hook: Some(subscription_drop),
    destroy_fields: Some(subscription_destroy),
    visit_strong: None,
    promote_children: None,
};

#[test]
fn cycle_collector_reclaims_ring_invalidates_weak_and_runs_acyclic_drop_post_sweep() {
    let _guard = lock_telemetry();
    // SAFETY: Ensure clean suspect list before test.
    unsafe {
        flush_suspects_current();
    }
    let snap = TelemetrySnapshot::capture();
    let weak_before = live_weak_blocks();

    // Test: `A ⇄ B -> Subscription (Drop) -> Slot <- Publisher`, plus two edges from ring
    // to Subscription (`A.aux = sub`, `B.aux = sub`), plus a shared String S, plus weak links to A & B!
    // SAFETY: Builds the exact graph from `guide/src/structs-and-classes.md#deterministic-final-cleanup-with-drop`.
    unsafe {
        let slot_obj = rt_alloc_obj(&SUB_SLOT_DESC);
        let slot = &*slot_obj
            .cast::<u8>()
            .add(OBJ_HEADER_SIZE)
            .cast::<SubSlotPayload>();
        slot.active.store(true, Ordering::SeqCst);

        let sub_obj = rt_alloc_obj(&SUBSCRIPTION_DESC);
        rt_rc_inc(slot_obj); // Subscription retains Slot (Publisher keeps `slot_obj`)
        let sub_p = &mut *sub_obj
            .cast::<u8>()
            .add(OBJ_HEADER_SIZE)
            .cast::<SubscriptionPayload>();
        sub_p.slot = slot_obj;

        let shared_str = string_from_str("ring-outgoing-shared").cast::<ObjHeader>();
        rt_make_shared(shared_str);

        let a = rt_alloc_obj(&CYCLE_NODE_DESC);
        let b = rt_alloc_obj(&CYCLE_NODE_DESC);

        let mut weak_a: *mut WeakControlBlock = core::ptr::null_mut();
        let mut weak_b: *mut WeakControlBlock = core::ptr::null_mut();
        rt_weak_store(core::ptr::addr_of_mut!(weak_a), a);
        rt_weak_store(core::ptr::addr_of_mut!(weak_b), b);

        // Tie ring: A -> B, B -> A; BOTH A and B own Subscription; B also owns shared_str.
        rt_rc_inc(b);
        rt_rc_inc(a);
        rt_rc_inc(sub_obj); // second edge to Subscription
        let ap = &mut *a
            .cast::<u8>()
            .add(OBJ_HEADER_SIZE)
            .cast::<CycleNodePayload>();
        ap.edge1 = b;
        ap.aux = sub_obj;

        let bp = &mut *b
            .cast::<u8>()
            .add(OBJ_HEADER_SIZE)
            .cast::<CycleNodePayload>();
        bp.edge1 = a;
        bp.edge2 = shared_str;
        bp.aux = sub_obj;

        // Drop external roots `a` and `b` -> ring becomes unreachable garbage, buffered as Purple!
        rt_rc_dec_cyclic(a);
        rt_rc_dec_cyclic(b);
        assert!(suspect_count_current() >= 1);
        assert!(slot.active.load(Ordering::SeqCst)); // Drop hasn't run yet

        // Collect cycles!
        let reclaimed = collect_cycles_current();
        assert_eq!(reclaimed, 2, "must reclaim both A and B");

        // Weak links to BOTH A and B must now read nil!
        assert!(rt_weak_load(core::ptr::addr_of_mut!(weak_a)).is_null());
        assert!(rt_weak_load(core::ptr::addr_of_mut!(weak_b)).is_null());
        rt_weak_clear(core::ptr::addr_of_mut!(weak_a));
        rt_weak_clear(core::ptr::addr_of_mut!(weak_b));

        // Subscription's Drop hook must have run EXACTLY ONCE and strictly OUTSIDE the sweep!
        assert!(!slot.active.load(Ordering::SeqCst));
        assert_eq!(slot.drop_count.load(Ordering::SeqCst), 1);
        assert!(
            !slot.drop_ran_while_sweeping.load(Ordering::SeqCst),
            "ZERO user Drop code may execute inside the collector sweep!"
        );

        // Publisher releases `slot_obj`.
        rt_rc_dec_acyclic(slot_obj);
    }

    assert_eq!(suspect_count_current(), 0);
    assert_eq!(snap.delta_live(), 0);
    assert_eq!(live_weak_blocks(), weak_before);
}

#[test]
fn cycle_collector_regression_cases_live_ring_self_loop_chained_rings_and_array_cycle() {
    let _guard = lock_telemetry();
    // SAFETY: Drain any prior suspects.
    unsafe {
        flush_suspects_current();
    }
    let snap = TelemetrySnapshot::capture();

    // 1. Live ring kept alive by external root -> survives, restored to Black, not requeued.
    // SAFETY: Constructs live ring `A ⇄ B` with external root on `B`.
    unsafe {
        let a = rt_alloc_obj(&CYCLE_NODE_DESC);
        let b = rt_alloc_obj(&CYCLE_NODE_DESC);
        rt_rc_inc(b);
        rt_rc_inc(a);
        let ap = &mut *a
            .cast::<u8>()
            .add(OBJ_HEADER_SIZE)
            .cast::<CycleNodePayload>();
        ap.edge1 = b;
        let bp = &mut *b
            .cast::<u8>()
            .add(OBJ_HEADER_SIZE)
            .cast::<CycleNodePayload>();
        bp.edge1 = a;

        // Drop `a` only; `b` still holds external claim.
        rt_rc_dec_cyclic(a);
        assert_eq!(flush_suspects_current(), 0);
        assert_eq!((*a).cycle_color(), CycleColor::Black);
        assert!(!(*a).is_buffered());
        assert_eq!((*b).cycle_color(), CycleColor::Black);
        assert_eq!(suspect_count_current(), 0);

        // Now drop `b` -> ring becomes dead and gets collected!
        rt_rc_dec_cyclic(b);
        assert_eq!(flush_suspects_current(), 2);
    }

    // 2. Self-loop (`A -> A`) & candidate freed before collection threshold.
    // SAFETY: Tests self-loop and premature unlink-on-free.
    unsafe {
        let self_loop = rt_alloc_obj(&CYCLE_NODE_DESC);
        rt_rc_inc(self_loop);
        let p = &mut *self_loop
            .cast::<u8>()
            .add(OBJ_HEADER_SIZE)
            .cast::<CycleNodePayload>();
        p.edge1 = self_loop;
        rt_rc_dec_cyclic(self_loop);
        assert_eq!(collect_cycles_current(), 1);

        // Candidate buffered, then manually freed before sweep -> unlinked cleanly!
        let transient = rt_alloc_obj(&CYCLE_NODE_DESC);
        rt_rc_inc(transient);
        rt_rc_dec_cyclic(transient); // buffered as Purple (count 1)
        assert_eq!(suspect_count_current(), 1);
        rt_rc_dec_cyclic(transient); // count 0 -> destroyed & unlinked!
        assert_eq!(suspect_count_current(), 0);
        assert_eq!(collect_cycles_current(), 0);
    }

    // 3. Dead ring 1 pointing into dead ring 2 -> `rt_flush_suspects` reclaims all 4!
    // SAFETY: Builds `R1 (a1 ⇄ b1)` pointing into `R2 (a2 ⇄ b2)`.
    unsafe {
        let a1 = rt_alloc_obj(&CYCLE_NODE_DESC);
        let b1 = rt_alloc_obj(&CYCLE_NODE_DESC);
        let a2 = rt_alloc_obj(&CYCLE_NODE_DESC);
        let b2 = rt_alloc_obj(&CYCLE_NODE_DESC);

        rt_rc_inc(b1);
        rt_rc_inc(a1);
        rt_rc_inc(b2);
        rt_rc_inc(a2);
        rt_rc_inc(a2); // b1 -> a2

        (*a1.cast::<u8>()
            .add(OBJ_HEADER_SIZE)
            .cast::<CycleNodePayload>())
        .edge1 = b1;
        (*b1.cast::<u8>()
            .add(OBJ_HEADER_SIZE)
            .cast::<CycleNodePayload>())
        .edge1 = a1;
        (*b1.cast::<u8>()
            .add(OBJ_HEADER_SIZE)
            .cast::<CycleNodePayload>())
        .edge2 = a2;

        (*a2.cast::<u8>()
            .add(OBJ_HEADER_SIZE)
            .cast::<CycleNodePayload>())
        .edge1 = b2;
        (*b2.cast::<u8>()
            .add(OBJ_HEADER_SIZE)
            .cast::<CycleNodePayload>())
        .edge1 = a2;

        rt_rc_dec_cyclic(a1);
        rt_rc_dec_cyclic(b1);
        rt_rc_dec_cyclic(a2);
        rt_rc_dec_cyclic(b2);

        let reclaimed = rt_flush_suspects(core::ptr::null_mut());
        assert_eq!(reclaimed, 4);
    }

    // 4. Cycle going through a CoW `Array<Node>` (`Node -> Array<Node> -> Node`).
    // SAFETY: Allocates cyclic node + cyclic array pointing back to the node.
    unsafe {
        let ops = array_elem_ops_rc();
        let node = rt_alloc_obj(&CYCLE_NODE_DESC);
        let arr = array_new_cyclic(2, ops);
        let arr = rt_array_push(arr, core::ptr::addr_of!(node).cast::<u8>(), &ops);
        (*node
            .cast::<u8>()
            .add(OBJ_HEADER_SIZE)
            .cast::<CycleNodePayload>())
        .edge1 = arr.cast::<ObjHeader>();

        rt_rc_dec_cyclic(node);
        let reclaimed = rt_flush_suspects(core::ptr::null_mut());
        assert_eq!(
            reclaimed, 2,
            "must reclaim both Node and cyclic Array buffer"
        );
    }

    // 5. Explicit standalone `TaskSuspectList` API (embeddable in `Task`).
    // SAFETY: Uses an explicit `TaskSuspectList` instance via C ABI entry points.
    unsafe {
        let mut task_list = TaskSuspectList::with_threshold(4);
        let n = rt_alloc_obj(&CYCLE_NODE_DESC);
        rt_rc_inc(n);
        (*n.cast::<u8>()
            .add(OBJ_HEADER_SIZE)
            .cast::<CycleNodePayload>())
        .edge1 = n;
        // Decrement via acyclic to simulate direct suspect registration on custom list.
        rt_rc_dec_acyclic(n);
        task_list.record_suspect(n);
        assert!(task_list.contains(n));
        assert_eq!(rt_collect_cycles(&mut task_list), 1);
        assert_eq!(rt_flush_suspects(&mut task_list), 0);
        assert_eq!(task_list.reclaimed_count(), 1);
    }

    assert_eq!(snap.delta_live(), 0);
}

// ===========================================================================
// 8. CoW UTF-8 String tests (`guide/src/basics.md`, historical design archive: `book/plan.md`)
// ===========================================================================

#[test]
fn string_cluster_counts_clamp_signed_int_arguments() {
    use finch_rt::collections::string::{rt_string_drop_first, rt_string_drop_last};
    let _guard = lock_telemetry();
    let snap = TelemetrySnapshot::capture();
    let text = "e\u{301}👩🏽‍💻";
    let input = string_from_str(text);
    // SAFETY: The input stays live through all borrowed calls. Each returned
    // string, including the null empty handle, is released exactly once.
    unsafe {
        for (count, expected) in [
            (i64::MIN, ["", "", text, text]),
            (-1, ["", "", text, text]),
            (0, ["", "", text, text]),
            (1, ["e\u{301}", "👩🏽‍💻", "👩🏽‍💻", "e\u{301}"]),
            (2, [text, text, "", ""]),
            (i64::MAX, [text, text, "", ""]),
        ] {
            let bits = count as usize;
            let actual = [
                rt_string_prefix(input, bits),
                rt_string_suffix(input, bits),
                rt_string_drop_first(input, bits),
                rt_string_drop_last(input, bits),
            ];
            for (result, want) in actual.into_iter().zip(expected) {
                assert_eq!(string_as_str(result), want, "Finch count {count}");
                rt_rc_dec_acyclic(result.cast::<ObjHeader>());
            }
        }
        rt_rc_dec_acyclic(input.cast::<ObjHeader>());
    }
    assert_eq!(snap.delta_live(), 0);
}

#[test]
fn string_utf8_validation_exact_equality_hash_normalization_graphemes_and_slice() {
    let _guard = lock_telemetry();
    let snap = TelemetrySnapshot::capture();

    // SAFETY: Exercises all `rt_string_*` C ABI exports and checks 0-leak balance.
    unsafe {
        // Empty null handle contract
        assert_eq!(rt_string_byte_len(EMPTY_BUFFER_HANDLE), 0);
        assert!(!rt_string_bytes_ptr(EMPTY_BUFFER_HANDLE).is_null());
        assert_eq!(rt_string_cluster_count(EMPTY_BUFFER_HANDLE), 0);
        assert!(rt_string_eq(EMPTY_BUFFER_HANDLE, EMPTY_BUFFER_HANDLE));
        assert_eq!(rt_string_cmp(EMPTY_BUFFER_HANDLE, EMPTY_BUFFER_HANDLE), 0);

        // Checked UTF-8 construction (valid, empty, invalid)
        let mut h_empty = EMPTY_BUFFER_HANDLE;
        assert!(rt_string_from_utf8(core::ptr::null(), 0, &mut h_empty));
        assert!(h_empty.is_null());

        let invalid_bytes = [0xFFu8, 0xFE, 0x80];
        let mut h_bad = EMPTY_BUFFER_HANDLE;
        assert!(!rt_string_from_utf8(
            invalid_bytes.as_ptr(),
            invalid_bytes.len(),
            &mut h_bad
        ));
        assert!(h_bad.is_null());

        // Exact UTF-8 equality & hashing: "\u{E9}" != "e\u{301}"
        let a = string_from_str("\u{E9}");
        let b = string_from_str("e\u{301}");
        assert!(!rt_string_eq(a, b));
        assert_ne!(rt_string_cmp(a, b), 0);
        let a2 = string_from_str("\u{E9}");
        assert!(rt_string_eq(a, a2));
        assert_eq!(rt_string_hash(a, 1, 2), rt_string_hash(a2, 1, 2));

        // Explicit NFC normalization makes both equal!
        let a_nfc = rt_string_normalize(a, NormalizationForm::Nfc as u8);
        let b_nfc = rt_string_normalize(b, NormalizationForm::Nfc as u8);
        assert!(rt_string_eq(a_nfc, b_nfc));
        assert_eq!(rt_string_hash(a_nfc, 7, 9), rt_string_hash(b_nfc, 7, 9));

        // NFD / NFKC / NFKD
        let a_nfd = rt_string_normalize(a, NormalizationForm::Nfd as u8);
        assert!(rt_string_eq(a_nfd, b));
        let lig = string_from_str("ﬁ");
        let lig_nfkc = rt_string_normalize(lig, NormalizationForm::Nfkc as u8);
        let lig_nfkd = rt_string_normalize(lig, NormalizationForm::Nfkd as u8);
        assert_eq!(string_as_str(lig_nfkc), "fi");
        assert_eq!(string_as_str(lig_nfkd), "fi");

        // Mixed text grapheme test (`guide/src/strings-and-collections.md#grapheme-clusters-scalars-and-utf-8-bytes`):
        // "e\u{301}👩🏽‍💻" -> 2 clusters, 6 scalars, 18 bytes!
        let mixed = string_from_str("e\u{301}👩🏽‍💻");
        assert_eq!(rt_string_cluster_count(mixed), 2);
        assert_eq!(string_scalar_count(mixed), 6);
        assert_eq!(rt_string_byte_len(mixed), 18);

        let p1 = rt_string_prefix(mixed, 1);
        assert_eq!(rt_string_byte_len(p1), 3);
        assert!(rt_string_eq(p1, b));
        assert!(!rt_string_eq(p1, a));

        let s1 = rt_string_suffix(mixed, 1);
        assert_eq!(string_as_str(s1), "👩🏽‍💻");
        assert_eq!(rt_string_byte_len(s1), 15);

        // Cursor traversal yields each cluster as a String; joining reproduces original bytes!
        let mut cursor = StringGraphemeCursor::new(mixed);
        let c1 = cursor.next_cluster().expect("first cluster");
        let c2 = cursor.next_cluster().expect("second cluster");
        assert!(cursor.next_cluster().is_none());
        let rejoined = rt_string_concat(c1, c2);
        assert!(rt_string_eq(rejoined, mixed));

        // Checked `slice(utf8:)` (`guide/src/strings-and-collections.md#no-integer-indexing--use-checked-sliceutf8`)
        let mut out = EMPTY_BUFFER_HANDLE;
        // "e\u{301}": 0..<1 -> Some("e"), 0..<2 -> None
        assert!(rt_string_slice_utf8(b, 0, 1, &mut out));
        assert_eq!(string_as_str(out), "e");
        rt_rc_dec_acyclic(out.cast::<ObjHeader>());

        assert!(!rt_string_slice_utf8(b, 0, 2, &mut out));
        assert!(out.is_null());

        // Empty slice at valid boundary yields Some("")
        assert!(rt_string_slice_utf8(b, 1, 1, &mut out));
        assert!(out.is_null());

        // "\u{E9}": 0..<1 -> None, 0..<2 -> Some("é")
        assert!(!rt_string_slice_utf8(a, 0, 1, &mut out));
        assert!(rt_string_slice_utf8(a, 0, 2, &mut out));
        assert!(rt_string_eq(out, a));
        rt_rc_dec_acyclic(out.cast::<ObjHeader>());

        // `rt_string_from_i64` & `rt_string_from_bool`
        let s_num = rt_string_from_i64(-42);
        let s_min = rt_string_from_i64(i64::MIN);
        let s_true = rt_string_from_bool(true);
        let s_false = rt_string_from_bool(false);
        assert_eq!(string_as_str(s_num), "-42");
        assert_eq!(string_as_str(s_min), "-9223372036854775808");
        assert_eq!(string_as_str(s_true), "true");
        assert_eq!(string_as_str(s_false), "false");

        // Concat with empty shares CoW handle
        let shared_concat = rt_string_concat(EMPTY_BUFFER_HANDLE, a);
        assert_eq!(shared_concat, a);

        for h in [
            a,
            b,
            a2,
            a_nfc,
            b_nfc,
            a_nfd,
            lig,
            lig_nfkc,
            lig_nfkd,
            mixed,
            p1,
            s1,
            c2,
            rejoined,
            s_num,
            s_min,
            s_true,
            s_false,
            shared_concat,
        ] {
            rt_rc_dec_acyclic(h.cast::<ObjHeader>());
        }
        drop(cursor);
    }

    assert_eq!(snap.delta_live(), 0);
}

// ===========================================================================
// 9. CoW Array, Dictionary, and Set tests (`guide/src/stdlib/intro.md#value-vs-reference-semantics`, `guide/src/basics.md`)
// ===========================================================================

#[test]
fn cow_array_trace_aliased_push_across_resize_pop_and_slice() {
    let _guard = lock_telemetry();
    let snap = TelemetrySnapshot::capture();

    let int_ops = array_elem_ops_copy::<i64>();
    let rc_ops = array_elem_ops_rc();

    // SAFETY: Replays `guide/src/stdlib/intro.md#value-vs-reference-semantics` and aliased resize.
    unsafe {
        // `let a = [1, 2]; var b = a; b = b.appending(3);`
        let mut a = EMPTY_BUFFER_HANDLE;
        for v in [1i64, 2] {
            a = rt_array_push(a, core::ptr::addr_of!(v).cast::<u8>(), &int_ops);
        }
        rt_rc_inc(a.cast::<ObjHeader>()); // `var b = a`
        let mut b = a;
        let three = 3i64;
        b = rt_array_push(b, core::ptr::addr_of!(three).cast::<u8>(), &int_ops);

        assert_ne!(a, b);
        assert_eq!(rt_array_len(a), 2);
        assert_eq!(rt_array_len(b), 3);

        // Unique `b` with spare capacity reuses buffer in place on `4`!
        let b_addr = b as usize;
        let four = 4i64;
        b = rt_array_push(b, core::ptr::addr_of!(four).cast::<u8>(), &int_ops);
        assert_eq!(b as usize, b_addr);

        // Slice & pop
        let sliced = rt_array_slice(b, 1, 3);
        assert_eq!(rt_array_len(sliced), 2);
        let mut out = 0i64;
        rt_array_get(sliced, 0, core::ptr::addr_of_mut!(out).cast::<u8>());
        assert_eq!(out, 2);
        rt_array_get(sliced, 1, core::ptr::addr_of_mut!(out).cast::<u8>());
        assert_eq!(out, 3);

        let mut popped = 0i64;
        assert!(rt_array_pop(
            &mut b,
            core::ptr::addr_of_mut!(popped).cast::<u8>()
        ));
        assert_eq!(popped, 4);
        assert_eq!(rt_array_len(b), 3);

        // Replace element at index 1
        let ninety_nine = 99i64;
        b = rt_array_set(b, 1, core::ptr::addr_of!(ninety_nine).cast::<u8>());
        rt_array_get(b, 1, core::ptr::addr_of_mut!(out).cast::<u8>());
        assert_eq!(out, 99);

        rt_rc_dec(a.cast::<ObjHeader>());
        rt_rc_dec(b.cast::<ObjHeader>());
        rt_rc_dec(sliced.cast::<ObjHeader>());

        // Aliased element across resize (`guide/src/stdlib/intro.md#value-vs-reference-semantics`):
        // Create full capacity-2 array `[s0, s1]`, then push `arr[0]` onto `arr` triggering grow!
        let mut s_arr = rt_array_new(2, &rc_ops);
        let s0 = string_from_str("aliased-zero");
        let s1 = string_from_str("elem-one");
        s_arr = rt_array_push(s_arr, core::ptr::addr_of!(s0).cast::<u8>(), &rc_ops);
        s_arr = rt_array_push(s_arr, core::ptr::addr_of!(s1).cast::<u8>(), &rc_ops);
        rt_rc_dec(s0.cast::<ObjHeader>());
        rt_rc_dec(s1.cast::<ObjHeader>());
        assert_eq!((*s0).header.raw_count_word(Ordering::Relaxed), 1);

        // Read back the handle pointer stored inside `s_arr[0]` and pass it while resizing!
        let mut alias_ptr = EMPTY_BUFFER_HANDLE;
        rt_array_get(s_arr, 0, core::ptr::addr_of_mut!(alias_ptr).cast::<u8>());
        rt_rc_dec(alias_ptr.cast::<ObjHeader>()); // drop extra claim so count is back to 1
        assert_eq!((*alias_ptr).header.raw_count_word(Ordering::Relaxed), 1);

        s_arr = rt_array_push(s_arr, core::ptr::addr_of!(alias_ptr).cast::<u8>(), &rc_ops);
        assert_eq!(rt_array_len(s_arr), 3);
        assert_eq!((*alias_ptr).header.raw_count_word(Ordering::Relaxed), 2);

        let mut e0 = EMPTY_BUFFER_HANDLE;
        let mut e2 = EMPTY_BUFFER_HANDLE;
        rt_array_get(s_arr, 0, core::ptr::addr_of_mut!(e0).cast::<u8>());
        rt_array_get(s_arr, 2, core::ptr::addr_of_mut!(e2).cast::<u8>());
        assert_eq!(string_as_str(e0), "aliased-zero");
        assert_eq!(string_as_str(e2), "aliased-zero");
        rt_rc_dec(e0.cast::<ObjHeader>());
        rt_rc_dec(e2.cast::<ObjHeader>());
        rt_rc_dec(s_arr.cast::<ObjHeader>());
    }

    assert_eq!(snap.delta_live(), 0);
}

#[test]
fn cow_dictionary_optional_values_some_nil_vs_none_and_stress() {
    let _guard = lock_telemetry();
    let snap = TelemetrySnapshot::capture();

    // `Dictionary<String, Int?>` (`guide/src/strings-and-collections.md#distinguishing-nil-values-from-absent-keys-k-v`)
    #[repr(C)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct OptInt {
        is_some: u8,
        value: i64,
    }

    let opt_int_ops = ElemOps {
        elem_size: core::mem::size_of::<OptInt>(),
        elem_align: core::mem::align_of::<OptInt>(),
        retain: None,
        release: None,
        visit_strong: None,
        ownership: finch_abi::collections::ElementOwnership::SHARED_LEAF,
    };
    let ops = dict_ops_string_key(opt_int_ops);

    // SAFETY: Replays exact `scores: [String: Int?]` trace from `guide/src/basics.md`.
    unsafe {
        let mut scores = EMPTY_BUFFER_HANDLE;
        let ada = string_from_str("Ada");
        let missing_key = string_from_str("Missing");

        // `scores["Ada"] = .some(42)`
        let some_42 = OptInt {
            is_some: 1,
            value: 42,
        };
        scores = rt_dict_insert(
            scores,
            core::ptr::addr_of!(ada).cast::<u8>(),
            core::ptr::addr_of!(some_42).cast::<u8>(),
            &ops,
        );

        // `let saved = scores`
        rt_rc_inc(scores.cast::<ObjHeader>());
        let saved = scores;

        // `scores["Ada"] = nil` (CoW copies so `saved` stays untouched!)
        let nil_val = OptInt {
            is_some: 0,
            value: 0,
        };
        scores = rt_dict_insert(
            scores,
            core::ptr::addr_of!(ada).cast::<u8>(),
            core::ptr::addr_of!(nil_val).cast::<u8>(),
            &ops,
        );
        assert_ne!(scores, saved);

        // `let present = scores["Ada"]` -> `.some(nil)`!
        let mut out = OptInt {
            is_some: 99,
            value: 99,
        };
        assert!(rt_dict_get(
            scores,
            core::ptr::addr_of!(ada).cast::<u8>(),
            core::ptr::addr_of_mut!(out).cast::<u8>()
        ));
        assert_eq!(out, nil_val);

        // `saved["Ada"]` -> still `.some(.some(42))`!
        assert!(rt_dict_get(
            saved,
            core::ptr::addr_of!(ada).cast::<u8>(),
            core::ptr::addr_of_mut!(out).cast::<u8>()
        ));
        assert_eq!(out, some_42);

        // Removing missing key is a zero-copy no-op!
        let before_missing = scores as usize;
        scores = rt_dict_remove(scores, core::ptr::addr_of!(missing_key).cast::<u8>());
        assert_eq!(scores as usize, before_missing);

        // `scores = scores.removing("Ada")` -> `absent` is `.none`!
        scores = rt_dict_remove(scores, core::ptr::addr_of!(ada).cast::<u8>());
        assert_eq!(rt_dict_len(scores), 0);
        assert!(!rt_dict_get(
            scores,
            core::ptr::addr_of!(ada).cast::<u8>(),
            core::ptr::addr_of_mut!(out).cast::<u8>()
        ));

        rt_rc_dec(ada.cast::<ObjHeader>());
        rt_rc_dec(missing_key.cast::<ObjHeader>());
        rt_rc_dec(saved.cast::<ObjHeader>());
        rt_rc_dec(scores.cast::<ObjHeader>());

        // Distinct UTF-8 spellings `"\u{E9}"` and `"e\u{301}"` are distinct keys!
        let str_dict_ops = dict_ops_string_key(array_elem_ops_copy::<i64>());
        let k_a = string_from_str("\u{E9}");
        let k_b = string_from_str("e\u{301}");
        let v1 = 1i64;
        let v2 = 2i64;
        let mut d = rt_dict_new(4, &str_dict_ops);
        d = rt_dict_insert(
            d,
            core::ptr::addr_of!(k_a).cast::<u8>(),
            core::ptr::addr_of!(v1).cast::<u8>(),
            &str_dict_ops,
        );
        d = rt_dict_insert(
            d,
            core::ptr::addr_of!(k_b).cast::<u8>(),
            core::ptr::addr_of!(v2).cast::<u8>(),
            &str_dict_ops,
        );
        assert_eq!(rt_dict_len(d), 2);
        assert_eq!(dict_entries(d).len(), 2);
        let mut got = 0i64;
        assert!(rt_dict_get(
            d,
            core::ptr::addr_of!(k_a).cast::<u8>(),
            core::ptr::addr_of_mut!(got).cast::<u8>()
        ));
        assert_eq!(got, 1);
        assert!(rt_dict_get(
            d,
            core::ptr::addr_of!(k_b).cast::<u8>(),
            core::ptr::addr_of_mut!(got).cast::<u8>()
        ));
        assert_eq!(got, 2);
        rt_rc_dec(k_a.cast::<ObjHeader>());
        rt_rc_dec(k_b.cast::<ObjHeader>());
        rt_rc_dec(d.cast::<ObjHeader>());

        // Stress test with resizes, overwrites, and backward-shift deletions.
        #[cfg(miri)]
        const DICT_N: i64 = 40;
        #[cfg(not(miri))]
        const DICT_N: i64 = 500;
        let i64_ops = dict_ops_i64_key(array_elem_ops_copy::<i64>());
        let mut big = EMPTY_BUFFER_HANDLE;
        for i in 0..DICT_N {
            let v = i * 10;
            big = rt_dict_insert(
                big,
                core::ptr::addr_of!(i).cast::<u8>(),
                core::ptr::addr_of!(v).cast::<u8>(),
                &i64_ops,
            );
        }
        assert_eq!(rt_dict_len(big), DICT_N as usize);
        // Remove all even keys, verify all odd keys remain intact across backward-shift chains!
        for i in (0..DICT_N).step_by(2) {
            big = rt_dict_remove(big, core::ptr::addr_of!(i).cast::<u8>());
        }
        assert_eq!(rt_dict_len(big), (DICT_N / 2) as usize);
        for i in 0..DICT_N {
            let mut v = -1i64;
            let found = rt_dict_get(
                big,
                core::ptr::addr_of!(i).cast::<u8>(),
                core::ptr::addr_of_mut!(v).cast::<u8>(),
            );
            if i % 2 == 0 {
                assert!(!found, "even key {i} should be removed");
            } else {
                assert!(
                    found,
                    "odd key {i} must remain findable after backward-shift"
                );
                assert_eq!(v, i * 10);
            }
        }
        rt_rc_dec(big.cast::<ObjHeader>());
    }

    assert_eq!(snap.delta_live(), 0);
}

#[test]
fn cow_set_operations_snapshot_isolation_and_stress() {
    let _guard = lock_telemetry();
    let snap = TelemetrySnapshot::capture();

    let s_ops = set_ops_string();
    let i_ops = set_ops_i64();

    // SAFETY: Exercises `rt_set_*` with both String and i64 elements.
    unsafe {
        let mut set = rt_set_new(4, &s_ops);
        let a = string_from_str("finch");
        let b = string_from_str("swift");

        set = rt_set_insert(set, core::ptr::addr_of!(a).cast::<u8>(), &s_ops);
        assert_eq!(rt_set_len(set), 1);
        assert!(rt_set_contains(set, core::ptr::addr_of!(a).cast::<u8>()));
        assert!(!rt_set_contains(set, core::ptr::addr_of!(b).cast::<u8>()));

        // Duplicate insert is a zero-copy no-op even when shared!
        rt_rc_inc(set.cast::<ObjHeader>());
        let saved = set;
        let dup_res = rt_set_insert(set, core::ptr::addr_of!(a).cast::<u8>(), &s_ops);
        assert_eq!(dup_res, saved);

        // Inserting new element `b` triggers CoW copy preserving `saved`.
        set = rt_set_insert(dup_res, core::ptr::addr_of!(b).cast::<u8>(), &s_ops);
        assert_ne!(set, saved);
        assert_eq!(rt_set_len(saved), 1);
        assert_eq!(rt_set_len(set), 2);
        assert!(!rt_set_contains(saved, core::ptr::addr_of!(b).cast::<u8>()));
        assert!(rt_set_contains(set, core::ptr::addr_of!(b).cast::<u8>()));

        // Remove from `set`, leaving `saved` intact.
        set = rt_set_remove(set, core::ptr::addr_of!(a).cast::<u8>());
        assert_eq!(rt_set_len(set), 1);
        assert!(!rt_set_contains(set, core::ptr::addr_of!(a).cast::<u8>()));
        assert!(rt_set_contains(saved, core::ptr::addr_of!(a).cast::<u8>()));

        rt_rc_dec(a.cast::<ObjHeader>());
        rt_rc_dec(b.cast::<ObjHeader>());
        rt_rc_dec(set.cast::<ObjHeader>());
        rt_rc_dec(saved.cast::<ObjHeader>());

        // Stress test with backward-shift deletions.
        #[cfg(miri)]
        const SET_N: i64 = 40;
        #[cfg(not(miri))]
        const SET_N: i64 = 500;
        let mut iset = EMPTY_BUFFER_HANDLE;
        for i in 0..SET_N {
            iset = rt_set_insert(iset, core::ptr::addr_of!(i).cast::<u8>(), &i_ops);
        }
        assert_eq!(rt_set_len(iset), SET_N as usize);
        for i in (0..SET_N).step_by(3) {
            iset = rt_set_remove(iset, core::ptr::addr_of!(i).cast::<u8>());
        }
        for i in 0..SET_N {
            assert_eq!(
                rt_set_contains(iset, core::ptr::addr_of!(i).cast::<u8>()),
                i % 3 != 0
            );
        }
        rt_rc_dec(iset.cast::<ObjHeader>());
    }

    assert_eq!(snap.delta_live(), 0);
}

#[test]
fn array_set_replacement_order_sees_updated_array_in_drop() {
    let _guard = lock_telemetry();
    let snap = TelemetrySnapshot::capture();

    static OBSERVED_LEN_AND_VAL: AtomicI64 = AtomicI64::new(0);

    #[repr(C)]
    struct ObserverPayload {
        arr_ptr_slot: *const core::cell::Cell<*mut BufferHeader>,
        id: i64,
    }

    extern "C" fn observer_drop(payload: *mut u8) {
        // SAFETY: `payload` points to `ObserverPayload`.
        let obs = unsafe { &*payload.cast::<ObserverPayload>() };
        if !obs.arr_ptr_slot.is_null() {
            // SAFETY: Array slot holds the live array whose element 0 was just replaced.
            let arr = unsafe { (*obs.arr_ptr_slot).get() };
            let mut elem0: *mut ObjHeader = core::ptr::null_mut();
            // SAFETY: Array has length 1; reading index 0 sees the NEW element already installed!
            unsafe {
                rt_array_get(arr, 0, core::ptr::addr_of_mut!(elem0).cast::<u8>());
                let new_obs = &*elem0
                    .cast::<u8>()
                    .add(OBJ_HEADER_SIZE)
                    .cast::<ObserverPayload>();
                OBSERVED_LEN_AND_VAL.store(new_obs.id, Ordering::SeqCst);
                rt_rc_dec(elem0);
            }
        }
    }

    static OBSERVER_DESC: TypeDesc = TypeDesc {
        type_id: 1010,
        size: OBJ_HEADER_SIZE + core::mem::size_of::<ObserverPayload>(),
        align: 8,
        payload_offset: OBJ_HEADER_SIZE,
        flags: TypeFlags::IS_CLASS.union(TypeFlags::HAS_DROP),
        drop_hook: Some(observer_drop),
        destroy_fields: None,
        visit_strong: None,
        promote_children: None,
    };

    let rc_ops = array_elem_ops_rc();
    // SAFETY: Verifies `rt_array_set` installs replacement BEFORE releasing displaced element.
    unsafe {
        let arr_cell = core::cell::Cell::new(rt_array_new(2, &rc_ops));
        let arr_slot: *const core::cell::Cell<*mut BufferHeader> = core::ptr::addr_of!(arr_cell);

        let first = rt_alloc_obj(&OBSERVER_DESC);
        let fp = &mut *first
            .cast::<u8>()
            .add(OBJ_HEADER_SIZE)
            .cast::<ObserverPayload>();
        fp.arr_ptr_slot = arr_slot;
        fp.id = 1;

        let second = rt_alloc_obj(&OBSERVER_DESC);
        let sp = &mut *second
            .cast::<u8>()
            .add(OBJ_HEADER_SIZE)
            .cast::<ObserverPayload>();
        sp.arr_ptr_slot = core::ptr::null();
        sp.id = 2;

        arr_cell.set(rt_array_push(
            arr_cell.get(),
            core::ptr::addr_of!(first).cast::<u8>(),
            &rc_ops,
        ));
        rt_rc_dec(first); // array now owns the sole claim on `first`

        // Replace slot 0 with `second` -> `first`'s Drop hook MUST observe `second` (id == 2)!
        arr_cell.set(rt_array_set(
            arr_cell.get(),
            0,
            core::ptr::addr_of!(second).cast::<u8>(),
        ));
        assert_eq!(OBSERVED_LEN_AND_VAL.load(Ordering::SeqCst), 2);

        rt_rc_dec(second);
        rt_rc_dec(arr_cell.get().cast::<ObjHeader>());
    }

    assert_eq!(snap.delta_live(), 0);
}

#[test]
fn multithreaded_all_atomic_arc_hammer_balanced_drop() {
    let _guard = lock_telemetry();
    let snap = TelemetrySnapshot::capture();
    let drops_before = SIMPLE_CLASS_DROPS.load(Ordering::SeqCst);

    // SAFETY: Allocates one shared object, retains for 8 OS threads, each hammers
    // 2,000 retain+release cycles concurrently, then releases its thread claim.
    unsafe {
        #[cfg(miri)]
        const THREADS: usize = 3;
        #[cfg(not(miri))]
        const THREADS: usize = 8;
        #[cfg(miri)]
        const HAMMER_ITERS: usize = 20;
        #[cfg(not(miri))]
        const HAMMER_ITERS: usize = 2_000;

        let obj = alloc_obj_shared(&SIMPLE_CLASS_DESC);
        let barrier = Arc::new(std::sync::Barrier::new(THREADS));
        let mut threads = Vec::with_capacity(THREADS);

        struct SendObjPtr(*mut ObjHeader);
        // SAFETY: `obj` was allocated in shared atomic RC mode (`alloc_obj_shared`).
        unsafe impl Send for SendObjPtr {}

        for _ in 0..THREADS {
            rt_rc_inc(obj);
            let b = Arc::clone(&barrier);
            let send_obj = SendObjPtr(obj);
            threads.push(std::thread::spawn(move || {
                let send_obj = send_obj;
                let ptr = send_obj.0;
                b.wait();
                for _ in 0..HAMMER_ITERS {
                    rt_rc_inc(ptr);
                    rt_rc_dec(ptr);
                }
                rt_rc_dec(ptr);
            }));
        }

        // Release main thread's original claim while workers are still active.
        rt_rc_dec(obj);
        for t in threads {
            t.join().expect("ARC hammer thread panicked");
        }
    }

    assert_eq!(SIMPLE_CLASS_DROPS.load(Ordering::SeqCst) - drops_before, 1);
    assert_eq!(snap.delta_live(), 0);
}

#[test]
fn cycle_collector_duplicate_edges_dead_ring_to_live_ring_and_surviving_drop_handle() {
    let _guard = lock_telemetry();
    // SAFETY: Ensure clean suspect list.
    unsafe {
        flush_suspects_current();
    }
    let snap = TelemetrySnapshot::capture();

    // 1. Dead ring with duplicate edges (`A` holds two edges to `B`, `B -> A`)
    //    pointing into a LIVE ring (`C ⇄ D` held by external root `D`), AND pointing
    //    to a `Subscription` that ALSO has a surviving external handle!
    // SAFETY: Builds both rings and checks only the dead ring is collected while
    // the live ring and surviving `Subscription` remain intact.
    unsafe {
        let slot_obj = rt_alloc_obj(&SUB_SLOT_DESC);
        let slot = &*slot_obj
            .cast::<u8>()
            .add(OBJ_HEADER_SIZE)
            .cast::<SubSlotPayload>();
        slot.active.store(true, Ordering::SeqCst);

        let sub_obj = rt_alloc_obj(&SUBSCRIPTION_DESC);
        rt_rc_inc(slot_obj);
        (*sub_obj
            .cast::<u8>()
            .add(OBJ_HEADER_SIZE)
            .cast::<SubscriptionPayload>())
        .slot = slot_obj;

        // Surviving external handle to `sub_obj`:
        rt_rc_inc(sub_obj);
        let surviving_sub = sub_obj;

        // Live ring: C ⇄ D (external root keeps D alive).
        let c = rt_alloc_obj(&CYCLE_NODE_DESC);
        let d = rt_alloc_obj(&CYCLE_NODE_DESC);
        rt_rc_inc(d);
        rt_rc_inc(c);
        (*c.cast::<u8>()
            .add(OBJ_HEADER_SIZE)
            .cast::<CycleNodePayload>())
        .edge1 = d;
        (*d.cast::<u8>()
            .add(OBJ_HEADER_SIZE)
            .cast::<CycleNodePayload>())
        .edge1 = c;
        rt_rc_dec_cyclic(c); // D still externally rooted

        // Dead ring: A has TWO edges to B (`edge1`, `edge2`); B -> A, B -> C (live ring), B -> sub_obj.
        let a = rt_alloc_obj(&CYCLE_NODE_DESC);
        let b = rt_alloc_obj(&CYCLE_NODE_DESC);
        rt_rc_inc(b);
        rt_rc_inc(b); // duplicate edge A -> B!
        rt_rc_inc(a);
        rt_rc_inc(c); // outgoing edge from dead ring into live ring!
        let ap = &mut *a
            .cast::<u8>()
            .add(OBJ_HEADER_SIZE)
            .cast::<CycleNodePayload>();
        ap.edge1 = b;
        ap.edge2 = b;
        ap.aux = sub_obj; // consumes initial claim on sub_obj
        let bp = &mut *b
            .cast::<u8>()
            .add(OBJ_HEADER_SIZE)
            .cast::<CycleNodePayload>();
        bp.edge1 = a;
        bp.edge2 = c;

        rt_rc_dec_cyclic(a);
        rt_rc_dec_cyclic(b);

        let reclaimed = flush_suspects_current();
        assert_eq!(
            reclaimed, 2,
            "must collect ONLY dead ring (A, B), preserving live ring (C, D)"
        );

        // Surviving external handle keeps `Subscription` alive and `Slot` active!
        assert!(slot.active.load(Ordering::SeqCst));
        assert_eq!(slot.drop_count.load(Ordering::SeqCst), 0);

        // Live ring (C, D) still alive with C count == 1 (only D -> C remains).
        assert_eq!((*c).strong_count(Ordering::Acquire), 1);

        // Now drop surviving Subscription handle -> Drop runs once!
        rt_rc_dec_acyclic(surviving_sub);
        assert!(!slot.active.load(Ordering::SeqCst));
        assert_eq!(slot.drop_count.load(Ordering::SeqCst), 1);
        rt_rc_dec_acyclic(slot_obj);

        // Finally drop external root D -> live ring becomes dead and is collected!
        rt_rc_dec_cyclic(d);
        assert_eq!(flush_suspects_current(), 2);
    }

    assert_eq!(snap.delta_live(), 0);
}

#[test]
fn cow_shared_pop_remove_dict_set_promotion_and_large_zst_elements() {
    let _guard = lock_telemetry();
    let snap = TelemetrySnapshot::capture();

    // 1. Shared Array pop (len > 1 and len == 1) and shared set preserving snapshot.
    let int_ops = array_elem_ops_copy::<i64>();
    // SAFETY: Tests shared CoW paths on `rt_array_set`, `rt_array_pop`, `rt_dict_*`, `rt_set_*`.
    unsafe {
        let mut a = EMPTY_BUFFER_HANDLE;
        for v in [10i64, 20, 30] {
            a = rt_array_push(a, core::ptr::addr_of!(v).cast::<u8>(), &int_ops);
        }
        rt_rc_inc(a.cast::<ObjHeader>());
        let snap_a = a;

        // Shared `rt_array_set` copies buffer without mutating `snap_a`.
        let v99 = 99i64;
        a = rt_array_set(a, 1, core::ptr::addr_of!(v99).cast::<u8>());
        assert_ne!(a, snap_a);
        let mut got = 0i64;
        rt_array_get(snap_a, 1, core::ptr::addr_of_mut!(got).cast::<u8>());
        assert_eq!(got, 20);
        rt_array_get(a, 1, core::ptr::addr_of_mut!(got).cast::<u8>());
        assert_eq!(got, 99);

        // Shared `rt_array_pop` (len == 3 -> len == 2).
        rt_rc_inc(a.cast::<ObjHeader>());
        let snap_a2 = a;
        let mut popped = 0i64;
        assert!(rt_array_pop(
            &mut a,
            core::ptr::addr_of_mut!(popped).cast::<u8>()
        ));
        assert_eq!(popped, 30);
        assert_eq!(rt_array_len(a), 2);
        assert_eq!(rt_array_len(snap_a2), 3);

        // Shared `rt_array_pop` on 1-element array -> `EMPTY_BUFFER_HANDLE`.
        let one = 7i64;
        let mut single = rt_array_push(
            EMPTY_BUFFER_HANDLE,
            core::ptr::addr_of!(one).cast::<u8>(),
            &int_ops,
        );
        rt_rc_inc(single.cast::<ObjHeader>());
        let single_saved = single;
        assert!(rt_array_pop(
            &mut single,
            core::ptr::addr_of_mut!(popped).cast::<u8>()
        ));
        assert_eq!(popped, 7);
        assert!(single.is_null());
        assert_eq!(rt_array_len(single_saved), 1);

        for h in [a, snap_a, snap_a2, single_saved] {
            rt_rc_dec(h.cast::<ObjHeader>());
        }

        // 2. Dictionary promotion (`rt_make_shared`) + lazy demotion + shared len==1 remove.
        let d_ops = dict_ops_string_key(array_elem_ops_rc());
        let k = string_from_str("key");
        let v = string_from_str("val");
        let mut d = rt_dict_insert(
            EMPTY_BUFFER_HANDLE,
            core::ptr::addr_of!(k).cast::<u8>(),
            core::ptr::addr_of!(v).cast::<u8>(),
            &d_ops,
        );
        rt_rc_dec(k.cast::<ObjHeader>());
        rt_rc_dec(v.cast::<ObjHeader>());

        rt_make_shared(d.cast::<ObjHeader>());
        assert_eq!((*d).header.raw_count_word(Ordering::Acquire), -1);
        assert_eq!((*k).header.raw_count_word(Ordering::Acquire), -1);
        assert_eq!((*v).header.raw_count_word(Ordering::Acquire), -1);

        // Shared remove when `len == 1` returns `EMPTY_BUFFER_HANDLE` and preserves `saved_d`!
        rt_rc_inc(d.cast::<ObjHeader>());
        let saved_d = d;
        let k_lookup = string_from_str("key");
        d = rt_dict_remove(d, core::ptr::addr_of!(k_lookup).cast::<u8>());
        assert!(d.is_null());
        assert_eq!(rt_dict_len(saved_d), 1);

        // Now `saved_d` is back to `Shared(-1)`; sole-owner insert lazily demotes it to `Local(+1)`!
        let demotions_before = snap.delta_demotions();
        let k2 = string_from_str("key2");
        let v2 = string_from_str("val2");
        let d2 = rt_dict_insert(
            saved_d,
            core::ptr::addr_of!(k2).cast::<u8>(),
            core::ptr::addr_of!(v2).cast::<u8>(),
            &d_ops,
        );
        assert_eq!((*d2).header.raw_count_word(Ordering::Acquire), 1);
        assert_eq!(snap.delta_demotions(), demotions_before + 1);
        rt_rc_dec(k_lookup.cast::<ObjHeader>());
        rt_rc_dec(k2.cast::<ObjHeader>());
        rt_rc_dec(v2.cast::<ObjHeader>());
        rt_rc_dec(d2.cast::<ObjHeader>());

        // 3. Set promotion (`rt_make_shared`) + shared len==1 remove.
        let s_ops = set_ops_string();
        let elem = string_from_str("only");
        let mut s = rt_set_insert(
            EMPTY_BUFFER_HANDLE,
            core::ptr::addr_of!(elem).cast::<u8>(),
            &s_ops,
        );
        rt_rc_dec(elem.cast::<ObjHeader>());
        rt_make_shared(s.cast::<ObjHeader>());
        assert_eq!((*s).header.raw_count_word(Ordering::Acquire), -1);
        assert_eq!((*elem).header.raw_count_word(Ordering::Acquire), -1);
        rt_rc_inc(s.cast::<ObjHeader>());
        let saved_s = s;
        let probe = string_from_str("only");
        s = rt_set_remove(s, core::ptr::addr_of!(probe).cast::<u8>());
        assert!(s.is_null());
        assert_eq!(rt_set_len(saved_s), 1);
        rt_rc_dec(probe.cast::<ObjHeader>());
        rt_rc_dec(saved_s.cast::<ObjHeader>());

        // 4. Large elements (> 128 bytes, heap temp slot path) & ZST elements (`()`).
        #[repr(C, align(32))]
        #[derive(Clone, Copy, PartialEq, Eq, Debug)]
        struct BigBlock([u64; 24]); // 192 bytes, 32-byte aligned
        let big_ops = array_elem_ops_copy::<BigBlock>();
        let mut big_arr = EMPTY_BUFFER_HANDLE;
        let blk1 = BigBlock([11u64; 24]);
        let blk2 = BigBlock([22u64; 24]);
        big_arr = rt_array_push(big_arr, core::ptr::addr_of!(blk1).cast::<u8>(), &big_ops);
        big_arr = rt_array_set(big_arr, 0, core::ptr::addr_of!(blk2).cast::<u8>());
        let mut out_blk = BigBlock([0u64; 24]);
        rt_array_get(big_arr, 0, core::ptr::addr_of_mut!(out_blk).cast::<u8>());
        assert_eq!(out_blk, blk2);
        rt_rc_dec(big_arr.cast::<ObjHeader>());

        let zst_ops = array_elem_ops_copy::<()>();
        let mut zst_arr = EMPTY_BUFFER_HANDLE;
        let unit = ();
        for _ in 0..5 {
            zst_arr = rt_array_push(zst_arr, core::ptr::addr_of!(unit).cast::<u8>(), &zst_ops);
        }
        assert_eq!(rt_array_len(zst_arr), 5);
        let mut out_unit = ();
        assert!(rt_array_pop(
            &mut zst_arr,
            core::ptr::addr_of_mut!(out_unit).cast::<u8>()
        ));
        assert_eq!(rt_array_len(zst_arr), 4);
        rt_rc_dec(zst_arr.cast::<ObjHeader>());
    }

    assert_eq!(snap.delta_live(), 0);
}

/// An edit in place takes its buffer off the list of candidates. A buffer
/// that carries the mark of a list that does not hold it is copied instead.
#[test]
fn a_unique_candidate_leaves_its_list_for_an_edit() {
    use finch_rt::arc::cycles::{suspect_count_current, with_current_suspects};
    let _guard = lock_telemetry();
    let snap = TelemetrySnapshot::capture();
    // SAFETY: The test owns the only claim on a live local buffer.
    unsafe {
        let buf = string_from_str("candidate");
        let obj = buf.cast::<ObjHeader>();
        with_current_suspects(|list| list.record_suspect(obj));
        assert!((*buf).header.is_buffered());
        assert_eq!(suspect_count_current(), 1);

        assert!(try_demote_unique_cow_buffer(buf));
        assert!(!(*buf).header.is_buffered());
        assert_eq!(suspect_count_current(), 0);

        // The mark of a list that this task does not have.
        (*buf).header.set_buffered(true);
        assert!(!try_demote_unique_cow_buffer(buf));
        assert!((*buf).header.is_buffered());
        (*buf).header.set_buffered(false);

        // Two claims: the list keeps its candidate.
        rt_rc_inc(obj);
        with_current_suspects(|list| list.record_suspect(obj));
        assert!(!try_demote_unique_cow_buffer(buf));
        assert_eq!(suspect_count_current(), 1);
        with_current_suspects(|list| list.unlink(obj));
        rt_rc_dec(obj);
        rt_rc_dec(obj);
    }
    assert_eq!(snap.delta_live(), 0);
}
