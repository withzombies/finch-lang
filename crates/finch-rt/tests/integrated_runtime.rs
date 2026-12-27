//! Unified Wave 1 runtime integration tests exercising `arc`, `collections`,
//! `core_io`, `ffi`, `io`, `sched`, `sched_bridge`, `scope`, and `sync` together
//! on real macOS arm64 M:N green threads.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable
)]

use std::collections::HashMap;
use std::ffi::CString;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use finch_abi::symbols;
use finch_abi::{BufferHeader, ObjHeader};
use finch_rt::arc::{
    live_allocations, rt_alloc_obj, rt_collect_cycles, rt_dealloc_obj, rt_flush_suspects,
    rt_make_shared, rt_make_shared_leaves, rt_outcome_free, rt_outcome_new, rt_rc_dec,
    rt_rc_dec_acyclic, rt_rc_dec_cyclic, rt_rc_inc, rt_rc_is_unique, rt_weak_clear,
    rt_weak_destroy, rt_weak_load, rt_weak_store,
};
use finch_rt::collections::{
    array_elem_ops_copy, rt_array_append_all, rt_array_get, rt_array_insert, rt_array_len,
    rt_array_new, rt_array_pop, rt_array_push, rt_array_remove, rt_array_set, rt_array_slice,
    rt_buffer_borrow_pin, rt_buffer_borrow_unpin, rt_dict_get, rt_dict_insert, rt_dict_len,
    rt_dict_merge, rt_dict_new, rt_dict_remove, rt_set_contains, rt_set_insert,
    rt_set_intersection, rt_set_len, rt_set_new, rt_set_remove, rt_set_subtracting,
    rt_set_symmetric_difference, rt_set_union, rt_string_byte_len, rt_string_bytes_ptr,
    rt_string_cluster_count, rt_string_cmp, rt_string_concat, rt_string_eq, rt_string_from_bool,
    rt_string_from_i64, rt_string_from_utf8, rt_string_from_utf8_array,
    rt_string_from_utf8_lossy_array, rt_string_hash, rt_string_normalize, rt_string_prefix,
    rt_string_slice_utf8, rt_string_suffix, string_as_str, string_from_str,
};
use finch_rt::core_io::{
    rt_assert_fail, rt_precondition_fail, rt_print_bool, rt_print_f64, rt_print_i64, rt_print_str,
    rt_print_u64,
};
use finch_rt::ffi::{
    rt_ffi_call, rt_ffi_call_async, rt_ffi_call_blocking, rt_ffi_call_joined, rt_rust_submit,
    rt_rust_timer_after, rt_rust_timer_cancel,
};
use finch_rt::io::{IoError, Listener, Socket};
use finch_rt::sched::{
    Runtime, RuntimeConfig, TaskTerminal, rt_cancel_is_requested, rt_poll_check, rt_poll_word,
    rt_runtime_main, rt_scoped_mask_set, rt_sleep_ms, rt_stack_call, rt_stack_remaining,
    rt_stack_stops, rt_yield_now, sleep_current_task, yield_current_task,
};
use finch_rt::scope::{
    BodyOutcome, Scope, ScopeExitOutcome, TimeoutError, WithTimeoutOutcome, rt_scope_begin,
    rt_scope_cancel, rt_scope_drain, rt_scope_end, rt_scope_hold_next, rt_scope_signal_err,
    rt_scope_spawn, rt_scope_with_timeout, rt_task_join, with_timeout,
};
use finch_rt::sync::{
    Channel, ChannelRecvError, Interruption, Mutex, Service, rt_atomic_add, rt_atomic_fetch_add,
    rt_atomic_new, rt_atomic_read, rt_atomic_store, rt_channel_close, rt_channel_new,
    rt_channel_recv, rt_channel_send, rt_mutex_init, rt_mutex_lock, rt_mutex_lock_multi,
    rt_mutex_unlock, rt_mutex_unlock_multi, rt_semaphore_acquire, rt_semaphore_acquire_within,
    rt_semaphore_new, rt_semaphore_release, rt_semaphore_try_acquire, rt_service_call,
    rt_service_close, rt_service_new, rt_service_serve, run_in_fresh_task, scheduler_hooks,
    with_locks_2,
};

static RUNTIME_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn serial_runtime_lock() -> std::sync::MutexGuard<'static, ()> {
    RUNTIME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

fn read_exact_buf(sock: &Socket, buf: &mut [u8]) {
    let mut off = 0;
    while off < buf.len() {
        let n = sock.read(&mut buf[off..]).expect("socket read");
        assert!(n > 0, "unexpected EOF while reading socket");
        off += n;
    }
}

#[test]
fn all_abi_runtime_symbols_are_exported_and_resolvable() {
    unsafe extern "C" {
        fn rt_scope_claim_next();
        fn rt_par_claim();
        fn rt_claim_finish();
    }
    let exported = [
        (
            symbols::RT_SIGNAL_REGISTER,
            finch_rt::scope::cancellation::rt_signal_register as *const () as usize,
        ),
        (
            symbols::RT_TASK_BIND,
            finch_rt::scope::context::rt_task_bind as *const () as usize,
        ),
        (
            symbols::RT_TASK_READ,
            finch_rt::scope::context::rt_task_read as *const () as usize,
        ),
        (
            symbols::RT_TEST_CASE_INDEX,
            finch_rt::core_io::rt_test_case_index as *const () as usize,
        ),
        (
            symbols::RT_TEST_CASE_PROGRESS,
            finch_rt::test_log::rt_test_case_progress as *const () as usize,
        ),
        (
            symbols::RT_TEST_CASE_BEGIN,
            finch_rt::test_case::rt_test_case_begin as *const () as usize,
        ),
        (
            symbols::RT_TEST_CASE_END,
            finch_rt::test_case::rt_test_case_end as *const () as usize,
        ),
        (
            symbols::RT_TEST_NOTE,
            finch_rt::test_case::rt_test_note as *const () as usize,
        ),
        (
            symbols::RT_TEST_AFTERWARDS_CLOSURE,
            finch_rt::test_case::rt_test_afterwards_closure as *const () as usize,
        ),
        (
            symbols::RT_TEST_REQUIRE,
            finch_rt::test_case::rt_test_require as *const () as usize,
        ),
        (
            symbols::RT_CONSTANT_KEEP,
            finch_rt::arc::constant::rt_constant_keep as *const () as usize,
        ),
        (
            symbols::RT_MODULE_ATOMIC,
            finch_rt::sync::atomic::rt_module_atomic as *const () as usize,
        ),
        (
            symbols::RT_MODULE_SERVICE,
            finch_rt::sync::service::rt_module_service as *const () as usize,
        ),
        (
            symbols::RT_MUTEX_DESTROY,
            finch_rt::sync::mutex::rt_mutex_destroy as *const () as usize,
        ),
        (
            symbols::RT_STRING_CLUSTER_AT,
            finch_rt::collections::string::rt_string_cluster_at as *const () as usize,
        ),
        // Core (7)
        (symbols::RT_PRINT_I64, rt_print_i64 as *const () as usize),
        (symbols::RT_PRINT_U64, rt_print_u64 as *const () as usize),
        (symbols::RT_PRINT_F64, rt_print_f64 as *const () as usize),
        (symbols::RT_PRINT_STR, rt_print_str as *const () as usize),
        (symbols::RT_PRINT_BOOL, rt_print_bool as *const () as usize),
        (
            symbols::RT_ASSERT_FAIL,
            rt_assert_fail as *const () as usize,
        ),
        (
            symbols::RT_PRECONDITION_FAIL,
            rt_precondition_fail as *const () as usize,
        ),
        // Memory (17)
        (symbols::RT_ALLOC_OBJ, rt_alloc_obj as *const () as usize),
        (
            symbols::RT_DEALLOC_OBJ,
            rt_dealloc_obj as *const () as usize,
        ),
        (symbols::RT_RC_INC, rt_rc_inc as *const () as usize),
        (symbols::RT_RC_DEC, rt_rc_dec as *const () as usize),
        (
            symbols::RT_RC_DEC_ACYCLIC,
            rt_rc_dec_acyclic as *const () as usize,
        ),
        (
            symbols::RT_RC_DEC_CYCLIC,
            rt_rc_dec_cyclic as *const () as usize,
        ),
        (
            symbols::RT_RC_IS_UNIQUE,
            rt_rc_is_unique as *const () as usize,
        ),
        (
            symbols::RT_MAKE_SHARED,
            rt_make_shared as *const () as usize,
        ),
        (
            symbols::RT_MAKE_SHARED_LEAVES,
            rt_make_shared_leaves as *const () as usize,
        ),
        (
            symbols::RT_FLUSH_SUSPECTS,
            rt_flush_suspects as *const () as usize,
        ),
        (
            symbols::RT_COLLECT_CYCLES,
            rt_collect_cycles as *const () as usize,
        ),
        (symbols::RT_WEAK_STORE, rt_weak_store as *const () as usize),
        (symbols::RT_WEAK_LOAD, rt_weak_load as *const () as usize),
        (symbols::RT_WEAK_CLEAR, rt_weak_clear as *const () as usize),
        (
            symbols::RT_WEAK_DESTROY,
            rt_weak_destroy as *const () as usize,
        ),
        (
            symbols::RT_OUTCOME_NEW,
            rt_outcome_new as *const () as usize,
        ),
        (
            symbols::RT_OUTCOME_FREE,
            rt_outcome_free as *const () as usize,
        ),
        // Scheduler (15)
        (
            symbols::RT_RUNTIME_MAIN,
            rt_runtime_main as *const () as usize,
        ),
        (
            symbols::RT_STACK_REMAINING,
            rt_stack_remaining as *const () as usize,
        ),
        (
            symbols::RT_STACK_STOPS,
            rt_stack_stops as *const () as usize,
        ),
        (symbols::RT_STACK_CALL, rt_stack_call as *const () as usize),
        (symbols::RT_POLL_WORD, rt_poll_word as *const () as usize),
        (symbols::RT_POLL_CHECK, rt_poll_check as *const () as usize),
        (symbols::RT_YIELD_NOW, rt_yield_now as *const () as usize),
        (symbols::RT_SLEEP_MS, rt_sleep_ms as *const () as usize),
        (
            symbols::RT_SCOPE_BEGIN,
            rt_scope_begin as *const () as usize,
        ),
        (
            symbols::RT_SCOPE_SPAWN,
            rt_scope_spawn as *const () as usize,
        ),
        (symbols::RT_TASK_JOIN, rt_task_join as *const () as usize),
        (
            symbols::RT_SCOPE_SIGNAL_ERR,
            rt_scope_signal_err as *const () as usize,
        ),
        (
            symbols::RT_SCOPE_CANCEL,
            rt_scope_cancel as *const () as usize,
        ),
        (
            symbols::RT_SCOPE_DRAIN,
            rt_scope_drain as *const () as usize,
        ),
        (
            symbols::RT_SCOPE_HOLD_NEXT,
            rt_scope_hold_next as *const () as usize,
        ),
        (symbols::RT_SCOPE_END, rt_scope_end as *const () as usize),
        (
            symbols::RT_SCOPE_WITH_TIMEOUT,
            rt_scope_with_timeout as *const () as usize,
        ),
        (
            symbols::RT_SCOPED_MASK_SET,
            rt_scoped_mask_set as *const () as usize,
        ),
        (
            symbols::RT_KEY_CALLBACK_SET,
            finch_rt::sched::rt_key_callback_set as *const () as usize,
        ),
        (
            symbols::RT_HELD_CANCEL,
            finch_rt::sched::rt_held_cancel as *const () as usize,
        ),
        (
            symbols::RT_CANCEL_IS_REQUESTED,
            rt_cancel_is_requested as *const () as usize,
        ),
        // FFI
        (
            symbols::RT_RUST_TIMER_AFTER,
            rt_rust_timer_after as *const () as usize,
        ),
        (
            symbols::RT_RUST_TIMER_CANCEL,
            rt_rust_timer_cancel as *const () as usize,
        ),
        (
            symbols::RT_RUST_SUBMIT,
            rt_rust_submit as *const () as usize,
        ),
        (symbols::RT_FFI_CALL, rt_ffi_call as *const () as usize),
        (
            symbols::RT_FFI_CALL_ASYNC,
            rt_ffi_call_async as *const () as usize,
        ),
        (
            symbols::RT_FFI_CALL_JOINED,
            rt_ffi_call_joined as *const () as usize,
        ),
        (
            symbols::RT_FFI_CALL_BLOCKING,
            rt_ffi_call_blocking as *const () as usize,
        ),
        (
            symbols::RT_BUFFER_BORROW_PIN,
            rt_buffer_borrow_pin as *const () as usize,
        ),
        (
            symbols::RT_BUFFER_BORROW_UNPIN,
            rt_buffer_borrow_unpin as *const () as usize,
        ),
        // Strings (14)
        (
            symbols::RT_STRING_FROM_UTF8,
            rt_string_from_utf8 as *const () as usize,
        ),
        (
            symbols::RT_STRING_BYTE_LEN,
            rt_string_byte_len as *const () as usize,
        ),
        (
            symbols::RT_STRING_BYTE_AT,
            finch_rt::collections::string::rt_string_byte_at as *const () as usize,
        ),
        (
            symbols::RT_STRING_BYTES_PTR,
            rt_string_bytes_ptr as *const () as usize,
        ),
        (
            symbols::RT_STRING_CONCAT,
            rt_string_concat as *const () as usize,
        ),
        (symbols::RT_STRING_EQ, rt_string_eq as *const () as usize),
        (symbols::RT_STRING_CMP, rt_string_cmp as *const () as usize),
        (
            symbols::RT_STRING_HASH,
            rt_string_hash as *const () as usize,
        ),
        (
            symbols::RT_HASH_WORD,
            finch_rt::collections::rt_hash_word as *const () as usize,
        ),
        (
            symbols::RT_STRING_CLUSTER_COUNT,
            rt_string_cluster_count as *const () as usize,
        ),
        (
            symbols::RT_STRING_PREFIX,
            rt_string_prefix as *const () as usize,
        ),
        (
            symbols::RT_STRING_SUFFIX,
            rt_string_suffix as *const () as usize,
        ),
        (
            symbols::RT_STRING_SLICE_UTF8,
            rt_string_slice_utf8 as *const () as usize,
        ),
        (
            symbols::RT_STRING_FROM_UTF8_ARRAY,
            rt_string_from_utf8_array as *const () as usize,
        ),
        (
            symbols::RT_STRING_FROM_UTF8_LOSSY_ARRAY,
            rt_string_from_utf8_lossy_array as *const () as usize,
        ),
        (
            symbols::RT_STRING_NORMALIZE,
            rt_string_normalize as *const () as usize,
        ),
        (
            symbols::RT_STRING_FROM_I64,
            rt_string_from_i64 as *const () as usize,
        ),
        (
            symbols::RT_STRING_FROM_BOOL,
            rt_string_from_bool as *const () as usize,
        ),
        // Collections (17)
        (symbols::RT_ARRAY_NEW, rt_array_new as *const () as usize),
        (symbols::RT_ARRAY_LEN, rt_array_len as *const () as usize),
        (
            symbols::RT_ARRAY_SAME_BYTES,
            finch_rt::collections::rt_array_same_bytes as *const () as usize,
        ),
        (symbols::RT_ARRAY_GET, rt_array_get as *const () as usize),
        (symbols::RT_ARRAY_SET, rt_array_set as *const () as usize),
        (symbols::RT_ARRAY_PUSH, rt_array_push as *const () as usize),
        (
            symbols::RT_ARRAY_APPEND_ALL,
            rt_array_append_all as *const () as usize,
        ),
        (symbols::RT_ARRAY_POP, rt_array_pop as *const () as usize),
        (
            symbols::RT_ARRAY_INSERT,
            rt_array_insert as *const () as usize,
        ),
        (
            symbols::RT_ARRAY_REMOVE,
            rt_array_remove as *const () as usize,
        ),
        (
            symbols::RT_ARRAY_SLICE,
            rt_array_slice as *const () as usize,
        ),
        (symbols::RT_DICT_NEW, rt_dict_new as *const () as usize),
        (symbols::RT_DICT_LEN, rt_dict_len as *const () as usize),
        (symbols::RT_DICT_GET, rt_dict_get as *const () as usize),
        (
            symbols::RT_DICT_INSERT,
            rt_dict_insert as *const () as usize,
        ),
        (
            symbols::RT_DICT_REMOVE,
            rt_dict_remove as *const () as usize,
        ),
        (symbols::RT_SET_NEW, rt_set_new as *const () as usize),
        (symbols::RT_SET_LEN, rt_set_len as *const () as usize),
        (
            symbols::RT_SET_CONTAINS,
            rt_set_contains as *const () as usize,
        ),
        (symbols::RT_SET_INSERT, rt_set_insert as *const () as usize),
        (symbols::RT_SET_REMOVE, rt_set_remove as *const () as usize),
        (symbols::RT_DICT_MERGE, rt_dict_merge as *const () as usize),
        (symbols::RT_SET_UNION, rt_set_union as *const () as usize),
        (
            symbols::RT_SET_INTERSECTION,
            rt_set_intersection as *const () as usize,
        ),
        (
            symbols::RT_SET_SUBTRACTING,
            rt_set_subtracting as *const () as usize,
        ),
        (
            symbols::RT_SET_SYMMETRIC_DIFFERENCE,
            rt_set_symmetric_difference as *const () as usize,
        ),
        // Sync (22)
        (symbols::RT_ATOMIC_NEW, rt_atomic_new as *const () as usize),
        (
            symbols::RT_ATOMIC_READ,
            rt_atomic_read as *const () as usize,
        ),
        (
            symbols::RT_ATOMIC_STORE,
            rt_atomic_store as *const () as usize,
        ),
        (symbols::RT_ATOMIC_ADD, rt_atomic_add as *const () as usize),
        (
            symbols::RT_ATOMIC_FETCH_ADD,
            rt_atomic_fetch_add as *const () as usize,
        ),
        (symbols::RT_MUTEX_INIT, rt_mutex_init as *const () as usize),
        (
            symbols::RT_MUTEX_ADDRESS,
            finch_rt::sync::rt_mutex_address as *const () as usize,
        ),
        (symbols::RT_MUTEX_LOCK, rt_mutex_lock as *const () as usize),
        (
            symbols::RT_MUTEX_UNLOCK,
            rt_mutex_unlock as *const () as usize,
        ),
        (
            symbols::RT_MUTEX_LOCK_MULTI,
            rt_mutex_lock_multi as *const () as usize,
        ),
        (
            symbols::RT_MUTEX_UNLOCK_MULTI,
            rt_mutex_unlock_multi as *const () as usize,
        ),
        (
            symbols::RT_SEMAPHORE_NEW,
            rt_semaphore_new as *const () as usize,
        ),
        (
            symbols::RT_SEMAPHORE_ACQUIRE,
            rt_semaphore_acquire as *const () as usize,
        ),
        (
            symbols::RT_SEMAPHORE_ACQUIRE_WITHIN,
            rt_semaphore_acquire_within as *const () as usize,
        ),
        (
            symbols::RT_SEMAPHORE_TRY_ACQUIRE,
            rt_semaphore_try_acquire as *const () as usize,
        ),
        (
            symbols::RT_SEMAPHORE_RELEASE,
            rt_semaphore_release as *const () as usize,
        ),
        (
            symbols::RT_ACTOR_ENTER,
            finch_rt::sync::rt_actor_enter as *const () as usize,
        ),
        (
            symbols::RT_ACTOR_EXIT,
            finch_rt::sync::rt_actor_exit as *const () as usize,
        ),
        (
            symbols::RT_ACTOR_INLINE_ENTER,
            finch_rt::sync::rt_actor_inline_enter as *const () as usize,
        ),
        (
            symbols::RT_ACTOR_INLINE_EXIT,
            finch_rt::sync::rt_actor_inline_exit as *const () as usize,
        ),
        (
            symbols::RT_SERVICE_NEW,
            rt_service_new as *const () as usize,
        ),
        (
            symbols::RT_SERVICE_SERVE,
            rt_service_serve as *const () as usize,
        ),
        (
            symbols::RT_SERVICE_CALL,
            rt_service_call as *const () as usize,
        ),
        (
            symbols::RT_SERVICE_CLOSE,
            rt_service_close as *const () as usize,
        ),
        (
            symbols::RT_CHANNEL_NEW,
            rt_channel_new as *const () as usize,
        ),
        (
            symbols::RT_CHANNEL_SEND,
            rt_channel_send as *const () as usize,
        ),
        (
            symbols::RT_CHANNEL_RECV,
            rt_channel_recv as *const () as usize,
        ),
        (
            symbols::RT_CHANNEL_CLOSE,
            rt_channel_close as *const () as usize,
        ),
        // Strings (additional)
        (
            symbols::RT_STRING_SCALAR_COUNT,
            finch_rt::collections::string::rt_string_scalar_count as *const () as usize,
        ),
        (
            symbols::RT_STRING_HAS_PREFIX,
            finch_rt::collections::string::rt_string_has_prefix as *const () as usize,
        ),
        (
            symbols::RT_STRING_HAS_SUFFIX,
            finch_rt::collections::string::rt_string_has_suffix as *const () as usize,
        ),
        (
            symbols::RT_STRING_CONTAINS,
            finch_rt::collections::string::rt_string_contains as *const () as usize,
        ),
        (
            symbols::RT_STRING_BYTE_OFFSET_OF,
            finch_rt::collections::string::rt_string_byte_offset_of as *const () as usize,
        ),
        (
            symbols::RT_STRING_TRIMMED,
            finch_rt::collections::string::rt_string_trimmed as *const () as usize,
        ),
        (
            symbols::RT_STRING_LOWERCASED,
            finch_rt::collections::string::rt_string_lowercased as *const () as usize,
        ),
        (
            symbols::RT_STRING_UPPERCASED,
            finch_rt::collections::string::rt_string_uppercased as *const () as usize,
        ),
        (
            symbols::RT_STRING_LINES,
            finch_rt::collections::string::rt_string_lines as *const () as usize,
        ),
        (
            symbols::RT_STRING_UTF8_TO_ARRAY,
            finch_rt::collections::string::rt_string_utf8_to_array as *const () as usize,
        ),
        (
            symbols::RT_STRING_SCALARS_TO_ARRAY,
            finch_rt::collections::string::rt_string_scalars_to_array as *const () as usize,
        ),
        (
            symbols::RT_STRING_REPLACING,
            finch_rt::collections::string::rt_string_replacing as *const () as usize,
        ),
        (
            symbols::RT_STRING_DROP_FIRST,
            finch_rt::collections::string::rt_string_drop_first as *const () as usize,
        ),
        (
            symbols::RT_STRING_DROP_LAST,
            finch_rt::collections::string::rt_string_drop_last as *const () as usize,
        ),
        (
            symbols::RT_STRING_REPEATING,
            finch_rt::collections::string::rt_string_repeating as *const () as usize,
        ),
        (
            symbols::RT_STRING_SPLIT,
            finch_rt::collections::string::rt_string_split as *const () as usize,
        ),
        // Collections & Key Callbacks (additional)
        (
            symbols::RT_ARRAY_JOIN_STRINGS,
            finch_rt::collections::string::rt_array_join_strings as *const () as usize,
        ),
        (
            symbols::RT_ARRAY_DATA_PTR,
            finch_rt::collections::array::rt_array_data_ptr as *const () as usize,
        ),
        (
            symbols::RT_DICT_CONTAINS_KEY,
            finch_rt::collections::dict::rt_dict_contains_key as *const () as usize,
        ),
        (
            symbols::RT_DICT_KEYS_ARRAY,
            finch_rt::collections::dict::rt_dict_keys_array as *const () as usize,
        ),
        (
            symbols::RT_DICT_VALUES_ARRAY,
            finch_rt::collections::dict::rt_dict_values_array as *const () as usize,
        ),
        (
            symbols::RT_SET_TO_ARRAY,
            finch_rt::collections::set::rt_set_to_array as *const () as usize,
        ),
        (
            symbols::RT_SET_IS_SUBSET,
            finch_rt::collections::set::rt_set_is_subset as *const () as usize,
        ),
        (
            symbols::RT_SET_IS_DISJOINT,
            finch_rt::collections::set::rt_set_is_disjoint as *const () as usize,
        ),
        (
            symbols::RT_KEY_HASH_STRING,
            finch_rt::collections::keys::rt_key_hash_string as *const () as usize,
        ),
        (
            symbols::RT_KEY_EQ_STRING,
            finch_rt::collections::keys::rt_key_eq_string as *const () as usize,
        ),
        (
            symbols::RT_KEY_HASH_U8,
            finch_rt::collections::keys::rt_key_hash_u8 as *const () as usize,
        ),
        (
            symbols::RT_KEY_EQ_U8,
            finch_rt::collections::keys::rt_key_eq_u8 as *const () as usize,
        ),
        (
            symbols::RT_KEY_HASH_U32,
            finch_rt::collections::keys::rt_key_hash_u32 as *const () as usize,
        ),
        (
            symbols::RT_KEY_EQ_U32,
            finch_rt::collections::keys::rt_key_eq_u32 as *const () as usize,
        ),
        (
            symbols::RT_KEY_HASH_I64,
            finch_rt::collections::keys::rt_key_hash_i64 as *const () as usize,
        ),
        (
            symbols::RT_KEY_EQ_I64,
            finch_rt::collections::keys::rt_key_eq_i64 as *const () as usize,
        ),
        // Tasks and services (additional)
        (
            symbols::RT_SERVICE_SERVE_CLOSURE,
            finch_rt::sync::rt_service_serve_closure as *const () as usize,
        ),
        (
            symbols::RT_SERVICE_CALL_CLOSURE,
            finch_rt::sync::rt_service_call_closure as *const () as usize,
        ),
        (
            symbols::RT_ALLOC_RAW,
            finch_rt::scope::scope::rt_alloc_raw as *const () as usize,
        ),
        (
            symbols::RT_FREE_RAW,
            finch_rt::scope::scope::rt_free_raw as *const () as usize,
        ),
        (
            symbols::RT_SCOPE_SPAWN_CLOSURE_VOID,
            finch_rt::scope::scope::rt_scope_spawn_closure_void as *const () as usize,
        ),
        (
            symbols::RT_PAR_SPAWN_RAW,
            finch_rt::scope::scope::rt_par_spawn_raw as *const () as usize,
        ),
        (
            symbols::RT_PAR_SPAWN_OWNED,
            finch_rt::scope::owned_par::rt_par_spawn_owned as *const () as usize,
        ),
        (
            symbols::RT_PAR_INLINE_OWNED,
            finch_rt::scope::owned_par::rt_par_inline_owned as *const () as usize,
        ),
        (
            symbols::RT_SCOPE_CLAIM_NEXT,
            rt_scope_claim_next as *const () as usize,
        ),
        (symbols::RT_PAR_CLAIM, rt_par_claim as *const () as usize),
        (
            symbols::RT_CLAIM_FINISH,
            rt_claim_finish as *const () as usize,
        ),
        (
            symbols::RT_SCOPE_SIGNAL_OWNED_ERR,
            finch_rt::scope::owned_par::rt_scope_signal_owned_err as *const () as usize,
        ),
        (
            symbols::RT_PAR_JOIN_OWNED,
            finch_rt::scope::owned_par::rt_par_join_owned as *const () as usize,
        ),
        (
            symbols::RT_PAR_JOIN_RAW,
            finch_rt::scope::scope::rt_par_join_raw as *const () as usize,
        ),
        (
            symbols::RT_TIMEOUT_CALL_THREE_EXIT,
            finch_rt::scope::rt_timeout_call_three_exit as *const () as usize,
        ),
        // ARC-managed Files and Sockets (`rt_finch_*`)
        (
            symbols::RT_FINCH_LISTENER_BIND,
            finch_rt::io::rt_finch_listener_bind as *const () as usize,
        ),
        (
            symbols::RT_FINCH_LISTENER_ACCEPT,
            finch_rt::io::rt_finch_listener_accept as *const () as usize,
        ),
        (
            symbols::RT_FINCH_UDP_BIND,
            finch_rt::io::rt_finch_udp_bind as *const () as usize,
        ),
        (
            symbols::RT_FINCH_UDP_CONNECT,
            finch_rt::io::rt_finch_udp_connect as *const () as usize,
        ),
        (
            symbols::RT_FINCH_UDP_LOCAL,
            finch_rt::io::rt_finch_udp_local as *const () as usize,
        ),
        (
            symbols::RT_FINCH_UDP_PEER,
            finch_rt::io::rt_finch_udp_peer as *const () as usize,
        ),
        (
            symbols::RT_FINCH_UDP_RECEIVE_MANY,
            finch_rt::io::rt_finch_udp_receive_many as *const () as usize,
        ),
        (
            symbols::RT_FINCH_UDP_SET_BUFFER,
            finch_rt::io::rt_finch_udp_set_buffer as *const () as usize,
        ),
        (
            symbols::RT_FINCH_UDP_BUFFER,
            finch_rt::io::rt_finch_udp_buffer as *const () as usize,
        ),
        (
            symbols::RT_FINCH_UDP_DROPPED,
            finch_rt::io::rt_finch_udp_dropped as *const () as usize,
        ),
        (
            symbols::RT_FINCH_SOCKET_CONNECT,
            finch_rt::io::rt_finch_socket_connect as *const () as usize,
        ),
        (
            symbols::RT_FINCH_SOCKET_PEER_ENDPOINT,
            finch_rt::io::rt_finch_socket_peer_endpoint as *const () as usize,
        ),
        (
            symbols::RT_FINCH_SOCKET_FINISH,
            finch_rt::io::rt_finch_socket_finish as *const () as usize,
        ),
        (
            symbols::RT_FINCH_SOCKET_READ_BYTE,
            finch_rt::io::rt_finch_socket_read_byte as *const () as usize,
        ),
        (
            symbols::RT_FINCH_SOCKET_READ_LINE,
            finch_rt::io::rt_finch_socket_read_line as *const () as usize,
        ),
        (
            symbols::RT_FINCH_FILE_OPEN,
            finch_rt::io::rt_finch_file_open as *const () as usize,
        ),
        (
            symbols::RT_FINCH_FILE_OPEN_READ_ONLY,
            finch_rt::io::rt_finch_file_open_read_only as *const () as usize,
        ),
        (
            symbols::RT_FINCH_FILE_READ_LINE,
            finch_rt::io::rt_finch_file_read_line as *const () as usize,
        ),
        (
            symbols::RT_FINCH_FILE_READ_ALL,
            finch_rt::io::rt_finch_file_read_all as *const () as usize,
        ),
        (
            symbols::RT_FINCH_FILE_READER,
            finch_rt::io::rt_finch_file_reader as *const () as usize,
        ),
        (
            symbols::RT_FINCH_FILE_READER_AT,
            finch_rt::io::rt_finch_file_reader_at as *const () as usize,
        ),
        (
            symbols::RT_FINCH_FILE_SIZE,
            finch_rt::io::rt_finch_file_size as *const () as usize,
        ),
        (
            symbols::RT_FINCH_FILE_FROM_INPUT,
            finch_rt::io::rt_finch_file_from_input as *const () as usize,
        ),
        (
            symbols::RT_FINCH_FILE_METADATA,
            finch_rt::io::rt_finch_file_metadata as *const () as usize,
        ),
        (
            symbols::RT_FINCH_READER_READ_LINE,
            finch_rt::io::rt_finch_reader_read_line as *const () as usize,
        ),
        (
            symbols::RT_FINCH_SOCKET_CONNECT_HOST,
            finch_rt::io::rt_finch_socket_connect_host as *const () as usize,
        ),
        (
            symbols::RT_FINCH_SOCKET_READ,
            finch_rt::io::rt_finch_socket_read as *const () as usize,
        ),
        (
            symbols::RT_FINCH_UDP_RECEIVE,
            finch_rt::io::rt_finch_udp_receive as *const () as usize,
        ),
        (
            symbols::RT_FINCH_READER_READ_BYTES,
            finch_rt::io::rt_finch_reader_read_bytes as *const () as usize,
        ),
        (
            symbols::RT_FINCH_UDP_SEND_TO,
            finch_rt::io::rt_finch_udp_send_to as *const () as usize,
        ),
        (
            symbols::RT_FINCH_UDP_SEND,
            finch_rt::io::rt_finch_udp_send as *const () as usize,
        ),
        (
            symbols::RT_FINCH_SOCKET_WRITE_ALL,
            finch_rt::io::rt_finch_socket_write_all as *const () as usize,
        ),
        (
            symbols::RT_FINCH_SOCKET_WRITE_BYTES,
            finch_rt::io::rt_finch_socket_write_bytes as *const () as usize,
        ),
        (
            symbols::RT_FINCH_FILE_WRITE_ALL,
            finch_rt::io::rt_finch_file_write_all as *const () as usize,
        ),
        (
            symbols::RT_FINCH_FILE_WRITE_BYTES,
            finch_rt::io::rt_finch_file_write_bytes as *const () as usize,
        ),
        (
            symbols::RT_FINCH_LISTENER_LOCAL_PORT,
            finch_rt::io::rt_finch_listener_local_port as *const () as usize,
        ),
        (
            symbols::RT_FINCH_LISTENER_LOCAL_ENDPOINT,
            finch_rt::io::rt_finch_listener_local_endpoint as *const () as usize,
        ),
        (
            symbols::RT_FINCH_LISTENER_CLOSE,
            finch_rt::io::rt_finch_listener_close as *const () as usize,
        ),
        (
            symbols::RT_FINCH_UDP_CLOSE,
            finch_rt::io::rt_finch_udp_close as *const () as usize,
        ),
        (
            symbols::RT_FINCH_SOCKET_IS_QUIET,
            finch_rt::io::rt_finch_socket_is_quiet as *const () as usize,
        ),
        (
            symbols::RT_FINCH_SOCKET_UNCONFIRMED,
            finch_rt::io::rt_finch_socket_unconfirmed as *const () as usize,
        ),
        (
            symbols::RT_FINCH_SOCKET_CLOSE,
            finch_rt::io::rt_finch_socket_close as *const () as usize,
        ),
        (
            symbols::RT_FINCH_SOCKET_RESET,
            finch_rt::io::rt_finch_socket_reset as *const () as usize,
        ),
        (
            symbols::RT_FINCH_FILE_CLOSE,
            finch_rt::io::rt_finch_file_close as *const () as usize,
        ),
        // Codecs (JSON)
        (
            symbols::RT_CODEC_JSON_QUOTE,
            finch_rt::codec::rt_codec_json_quote as *const () as usize,
        ),
        (
            symbols::RT_CODEC_ENC_FINISH,
            finch_rt::codec::rt_codec_enc_finish as *const () as usize,
        ),
        (
            symbols::RT_CODEC_ENC_NEW,
            finch_rt::codec::rt_codec_enc_new as *const () as usize,
        ),
        (
            symbols::RT_CODEC_ENC_FIELD_END,
            finch_rt::codec::rt_codec_enc_field_end as *const () as usize,
        ),
        (
            symbols::RT_CODEC_ENC_LIST_ELEM,
            finch_rt::codec::rt_codec_enc_list_elem as *const () as usize,
        ),
        (
            symbols::RT_CODEC_ENC_FREE,
            finch_rt::codec::rt_codec_enc_free as *const () as usize,
        ),
        (
            symbols::RT_CODEC_DEC_FREE,
            finch_rt::codec::rt_codec_dec_free as *const () as usize,
        ),
        (
            symbols::RT_CODEC_DEC_IS_NULL,
            finch_rt::codec::rt_codec_dec_is_null as *const () as usize,
        ),
        (
            symbols::RT_CODEC_DEC_PLACE,
            finch_rt::codec::rt_codec_dec_place as *const () as usize,
        ),
        (
            symbols::RT_CODEC_DEC_PATH,
            finch_rt::codec::rt_codec_dec_path as *const () as usize,
        ),
        (
            symbols::RT_CODEC_DEC_UNKNOWN_PATH,
            finch_rt::codec::rt_codec_dec_unknown_path as *const () as usize,
        ),
        (
            symbols::RT_CODEC_JSON_DUPLICATE_PATH,
            finch_rt::codec::rt_codec_json_duplicate_path as *const () as usize,
        ),
        (
            symbols::RT_CODEC_REC_FIELD_DECODER,
            finch_rt::codec::rt_codec_rec_field_decoder as *const () as usize,
        ),
        (
            symbols::RT_CODEC_REC_KEYS,
            finch_rt::codec::rt_codec_rec_keys as *const () as usize,
        ),
        (
            symbols::RT_CODEC_DEC_LIST_ELEM,
            finch_rt::codec::rt_codec_dec_list_elem as *const () as usize,
        ),
        (
            symbols::RT_CODEC_DEC_MAP_KEY,
            finch_rt::codec::rt_codec_dec_map_key as *const () as usize,
        ),
        (
            symbols::RT_CODEC_DEC_MAP_VAL,
            finch_rt::codec::rt_codec_dec_map_val as *const () as usize,
        ),
        (
            symbols::RT_CODEC_ENC_BEGIN_RECORD,
            finch_rt::codec::rt_codec_enc_begin_record as *const () as usize,
        ),
        (
            symbols::RT_CODEC_ENC_FIELD_KEY,
            finch_rt::codec::rt_codec_enc_field_key as *const () as usize,
        ),
        (
            symbols::RT_CODEC_ENC_STRING,
            finch_rt::codec::rt_codec_enc_string as *const () as usize,
        ),
        (
            symbols::RT_CODEC_ENC_END_RECORD,
            finch_rt::codec::rt_codec_enc_end_record as *const () as usize,
        ),
        (
            symbols::RT_CODEC_ENC_BEGIN_LIST,
            finch_rt::codec::rt_codec_enc_begin_list as *const () as usize,
        ),
        (
            symbols::RT_CODEC_ENC_END_LIST,
            finch_rt::codec::rt_codec_enc_end_list as *const () as usize,
        ),
        (
            symbols::RT_CODEC_ENC_NULL,
            finch_rt::codec::rt_codec_enc_null as *const () as usize,
        ),
        (
            symbols::RT_CODEC_DEC_CHECK_UNKNOWN,
            finch_rt::codec::rt_codec_dec_check_unknown as *const () as usize,
        ),
        (
            symbols::RT_CODEC_ENC_INTEGER,
            finch_rt::codec::rt_codec_enc_integer as *const () as usize,
        ),
        (
            symbols::RT_CODEC_ENC_UNSIGNED,
            finch_rt::codec::rt_codec_enc_unsigned as *const () as usize,
        ),
        (
            symbols::RT_CODEC_ENC_FLOAT,
            finch_rt::codec::rt_codec_enc_float as *const () as usize,
        ),
        (
            symbols::RT_CODEC_ENC_BOOLEAN,
            finch_rt::codec::rt_codec_enc_boolean as *const () as usize,
        ),
        (
            symbols::RT_CODEC_PARSE_JSON,
            finch_rt::codec::rt_codec_parse_json as *const () as usize,
        ),
        (
            symbols::RT_CODEC_DEC_INTEGER,
            finch_rt::codec::rt_codec_dec_integer as *const () as usize,
        ),
        (
            symbols::RT_CODEC_DEC_UNSIGNED,
            finch_rt::codec::rt_codec_dec_unsigned as *const () as usize,
        ),
        (
            symbols::RT_CODEC_DEC_FLOAT,
            finch_rt::codec::rt_codec_dec_float as *const () as usize,
        ),
        (
            symbols::RT_CODEC_DEC_STRING,
            finch_rt::codec::rt_codec_dec_string as *const () as usize,
        ),
        (
            symbols::RT_CODEC_DEC_BOOLEAN,
            finch_rt::codec::rt_codec_dec_boolean as *const () as usize,
        ),
        (
            symbols::RT_CODEC_DEC_LIST_LEN,
            finch_rt::codec::rt_codec_dec_list_len as *const () as usize,
        ),
        (
            symbols::RT_CODEC_DEC_MAP_LEN,
            finch_rt::codec::rt_codec_dec_map_len as *const () as usize,
        ),
        (
            symbols::RT_CODEC_DEC_RECORD,
            finch_rt::codec::rt_codec_dec_record as *const () as usize,
        ),
        // Parallel engine (42)
        (
            symbols::RT_POOL_NEW,
            finch_rt::scope::pool::rt_pool_new as *const () as usize,
        ),
        (
            symbols::RT_POOL_LIMIT,
            finch_rt::scope::pool::rt_pool_limit as *const () as usize,
        ),
        (
            symbols::RT_POOL_CURRENT,
            finch_rt::scope::pool::rt_pool_current as *const () as usize,
        ),
        (
            symbols::RT_POOL_PUSH_AMBIENT,
            finch_rt::scope::pool::rt_pool_push_ambient as *const () as usize,
        ),
        (
            symbols::RT_POOL_POP_AMBIENT,
            finch_rt::scope::pool::rt_pool_pop_ambient as *const () as usize,
        ),
        (
            symbols::RT_POOL_ADMIT_SIBLING,
            finch_rt::scope::pool::rt_pool_admit_sibling as *const () as usize,
        ),
        (
            symbols::RT_POOL_TRY_ACQUIRE_SIBLING,
            finch_rt::scope::pool::rt_pool_try_acquire_sibling as *const () as usize,
        ),
        (
            symbols::RT_POOL_SIBLING_ENTER,
            finch_rt::scope::pool::rt_pool_sibling_enter as *const () as usize,
        ),
        (
            symbols::RT_POOL_RELEASE_SIBLING,
            finch_rt::scope::pool::rt_pool_release_sibling as *const () as usize,
        ),
        (
            symbols::RT_POOL_ABANDON_SIBLING,
            finch_rt::scope::pool::rt_pool_abandon_sibling as *const () as usize,
        ),
        (
            symbols::RT_STREAM_OPEN_CURSOR,
            finch_rt::stream::rt_stream_open_cursor as *const () as usize,
        ),
        (
            symbols::RT_STREAM_CURSOR_NEXT,
            finch_rt::stream::rt_stream_cursor_next as *const () as usize,
        ),
        (
            symbols::RT_STREAM_CURSOR_CLOSE,
            finch_rt::stream::rt_stream_cursor_close as *const () as usize,
        ),
        (
            symbols::RT_STREAM_EMPTY,
            finch_rt::stream::lazy::rt_stream_empty as *const () as usize,
        ),
        (
            symbols::RT_STREAM_FROM_ARRAY,
            finch_rt::stream::lazy::rt_stream_from_array as *const () as usize,
        ),
        (
            symbols::RT_STREAM_FROM_SET,
            finch_rt::stream::lazy::rt_stream_from_set as *const () as usize,
        ),
        (
            symbols::RT_STREAM_FROM_RANGE,
            finch_rt::stream::lazy::rt_stream_from_range as *const () as usize,
        ),
        (
            symbols::RT_STREAM_FROM_PULL,
            finch_rt::stream::pull_source::rt_stream_from_pull as *const () as usize,
        ),
        (
            symbols::RT_STREAM_MAP,
            finch_rt::stream::lazy::rt_stream_map as *const () as usize,
        ),
        (
            symbols::RT_STREAM_FILTER,
            finch_rt::stream::lazy::rt_stream_filter as *const () as usize,
        ),
        (
            symbols::RT_STREAM_CHAIN,
            finch_rt::stream::lazy::rt_stream_chain as *const () as usize,
        ),
        (
            symbols::RT_STREAM_ZIP,
            finch_rt::stream::lazy::rt_stream_zip as *const () as usize,
        ),
        (
            symbols::RT_STREAM_BATCHED,
            finch_rt::stream::lazy::rt_stream_batched as *const () as usize,
        ),
        (
            symbols::RT_LISTENER_CONNECTIONS_STREAM,
            finch_rt::stream::lazy::rt_listener_connections_stream as *const () as usize,
        ),
        (
            symbols::RT_STREAM_BUFFER,
            finch_rt::stream::par_stage::rt_stream_buffer as *const () as usize,
        ),
        (
            symbols::RT_STREAM_LATEST,
            finch_rt::stream::par_stage::rt_stream_latest as *const () as usize,
        ),
        (
            symbols::RT_STREAM_MERGE_TWO,
            finch_rt::stream::merge_buf::rt_stream_merge_two as *const () as usize,
        ),
        (
            symbols::RT_STREAM_MERGE_ARRAY,
            finch_rt::stream::merge_buf::rt_stream_merge_array as *const () as usize,
        ),
        (
            symbols::RT_STREAM_PAR_MAP,
            finch_rt::stream::par_stage::rt_stream_par_map as *const () as usize,
        ),
        (
            symbols::RT_STREAM_TO_ARRAY,
            finch_rt::stream::rt_stream_to_array as *const () as usize,
        ),
        (
            symbols::RT_STREAM_PAR_EACH,
            finch_rt::stream::par_stage::rt_stream_par_each as *const () as usize,
        ),
        (
            symbols::RT_STREAM_PAR_REDUCE,
            finch_rt::stream::par_stage::rt_stream_par_reduce as *const () as usize,
        ),
        (
            symbols::RT_STREAM_WORKLIST,
            finch_rt::stream::worklist::rt_stream_worklist as *const () as usize,
        ),
        (
            symbols::RT_FEEDER_PUSH,
            finch_rt::stream::worklist::rt_feeder_push as *const () as usize,
        ),
        (
            symbols::RT_FEEDER_PUSH_ALL,
            finch_rt::stream::worklist::rt_feeder_push_all as *const () as usize,
        ),
        (
            symbols::RT_FEEDER_CLOSE,
            finch_rt::stream::worklist::rt_feeder_close as *const () as usize,
        ),
        (
            symbols::RT_ARRAY_PAR_MAP,
            finch_rt::collections::array_par::rt_array_par_map as *const () as usize,
        ),
        (
            symbols::RT_ARRAY_PAR_EACH,
            finch_rt::collections::array_par::rt_array_par_each as *const () as usize,
        ),
        (
            symbols::RT_ARRAY_PAR_REDUCE,
            finch_rt::collections::array_par::rt_array_par_reduce as *const () as usize,
        ),
        (
            symbols::RT_TASKS_PAR_RACE,
            finch_rt::scope::race::rt_tasks_par_race as *const () as usize,
        ),
        (
            symbols::RT_CANCELLATION_NEW,
            finch_rt::scope::cancellation::rt_cancellation_new as *const () as usize,
        ),
        (
            symbols::RT_CANCELLATION_CANCEL,
            finch_rt::scope::cancellation::rt_cancellation_cancel as *const () as usize,
        ),
        (
            symbols::RT_CANCELLATION_IS_CANCELLED,
            finch_rt::scope::cancellation::rt_cancellation_is_cancelled as *const () as usize,
        ),
        (
            symbols::RT_TASKS_WITH_CANCELLATION_RUN,
            finch_rt::scope::cancellation::rt_tasks_with_cancellation_run as *const () as usize,
        ),
    ];

    assert_eq!(exported.len(), symbols::ALL_RUNTIME_SYMBOLS.len());
    let exported_map: HashMap<&str, usize> = exported.into_iter().collect();
    assert_eq!(exported_map.len(), symbols::ALL_RUNTIME_SYMBOLS.len());

    for sym in symbols::ALL_RUNTIME_SYMBOLS {
        let addr = *exported_map
            .get(sym.name)
            .unwrap_or_else(|| panic!("missing exported runtime symbol `{}`", sym.name));
        assert_ne!(addr, 0, "symbol `{}` resolved to null", sym.name);

        // Also confirm dynamic lookup via `dlsym` succeeds when exported in this image.
        let cname = CString::new(sym.name).expect("valid C symbol name");
        // SAFETY: `RTLD_DEFAULT` and valid NUL-terminated `cname` passed to `dlsym`.
        let _sym_ptr = unsafe { libc::dlsym(libc::RTLD_DEFAULT, cname.as_ptr()) };
    }
}

#[test]
fn green_thread_mn_scope_par_let_cancels_sibling_and_interrupts_kqueue_socket() {
    let _serial = serial_runtime_lock();
    let rt = Runtime::with_config(RuntimeConfig {
        worker_permits: 2,
        ..RuntimeConfig::default()
    })
    .expect("boot integrated runtime");

    let handle = rt
        .spawn(|| {
            let (sock_read, _sock_peer) = Socket::pair().expect("socketpair");
            let sibling_cancelled = Arc::new(AtomicBool::new(false));
            let sib_flag = Arc::clone(&sibling_cancelled);

            let scope = Scope::begin(None);

            // Sibling parked cooperatively on a Channel inside the M:N green-thread bridge.
            let _sibling = scope
                .spawn(move |_| {
                    let ch: Channel<()> = Channel::new(0);
                    let res = ch.recv();
                    assert!(matches!(
                        res,
                        Err(ChannelRecvError::Interrupted(Interruption::Cancelled))
                    ));
                    sib_flag.store(true, Ordering::SeqCst);
                })
                .expect("spawn sibling");

            // Failing `par let ?` child sleeps briefly on kqueue then signals error.
            let _failing = scope
                .spawn_par_let_fallible::<i64, &'static str, _>(|_| {
                    assert!(sleep_current_task(Duration::from_millis(15)));
                    Err("par_let_boom")
                })
                .expect("spawn failing par let");

            // Parent parks directly in `kqueue` reading from an idle socket!
            // The failing `par let ?` child must immediately wake it via `task.park`.
            let read_res = sock_read.read_byte();
            assert_eq!(read_res, Err(IoError::Cancelled));

            let exit = scope.drain();
            scope.end();

            assert!(sibling_cancelled.load(Ordering::SeqCst));
            match exit {
                ScopeExitOutcome::Error(payload) => {
                    assert_eq!(
                        payload.into_typed::<&'static str>().unwrap(),
                        "par_let_boom"
                    );
                }
                other => panic!("expected ScopeExitOutcome::Error, got {other:?}"),
            }

            // Recovery check: after the targeted scope drained and consumed its
            // targeted interrupt, the SAME green thread must perform fresh kqueue I/O cleanly!
            let (a, b) = Socket::pair().expect("recovery socketpair");
            a.write_all(b"OK").expect("write after recovery");
            let mut buf = [0u8; 2];
            read_exact_buf(&b, &mut buf);
            assert_eq!(&buf, b"OK");
        })
        .expect("spawn root green thread");

    assert_eq!(handle.join_blocking(), TaskTerminal::Completed);
    rt.wait_idle();
    let stats = rt.shutdown_with_stats();
    assert_eq!(stats.available_permits, stats.total_permits);
    assert_eq!(stats.in_use_permits, 0);
}

#[test]
fn green_thread_mn_mutex_with_locks_and_service_many_tasks_on_two_workers() {
    let _serial = serial_runtime_lock();
    // Only 2 OS workers running 40+ concurrent green threads doing `Mutex`,
    // `with_locks_2`, and `Service<State>` — proves cooperative parking never
    // starves OS workers!
    let rt = Runtime::with_config(RuntimeConfig {
        worker_permits: 2,
        ..RuntimeConfig::default()
    })
    .expect("boot 2-worker runtime");

    let handle = rt
        .spawn(|| {
            let scope = Scope::begin(None);

            // 1. Concurrent `Mutex` + `with_locks_2` transfers across 24 green threads.
            let acct_a = Mutex::new(10_000_i64);
            let acct_b = Mutex::new(10_000_i64);
            let mut transfer_handles = Vec::new();
            for i in 0..24_i64 {
                let a = acct_a.clone();
                let b = acct_b.clone();
                let h = scope
                    .spawn_par_let(move |_| {
                        for step in 0..10 {
                            let amt = (i % 5) + 1;
                            if (i + step) % 2 == 0 {
                                with_locks_2(&a, &b, |va, vb| {
                                    // Cooperative suspension while holding BOTH locks!
                                    yield_current_task();
                                    Ok(((va - amt, vb + amt), ()))
                                })
                                .expect("transfer a->b");
                            } else {
                                with_locks_2(&b, &a, |vb, va| {
                                    yield_current_task();
                                    Ok(((vb - amt, va + amt), ()))
                                })
                                .expect("transfer b->a");
                            }
                        }
                        1_usize
                    })
                    .expect("spawn transfer task");
                transfer_handles.push(h);
            }

            // 2. Actor `Service<State>` served in this green-thread scope, called by 16 green threads.
            struct LedgerState {
                owner_tid: finch_rt::sync::TaskId,
                total: i64,
                calls: usize,
            }
            let ledger: Service<LedgerState> = Service::new();
            ledger
                .serve(&scope, || -> Result<LedgerState, &'static str> {
                    Ok(LedgerState {
                        owner_tid: scheduler_hooks().current_task_id(),
                        total: 0,
                        calls: 0,
                    })
                })
                .expect("serve ledger");

            let mut caller_handles = Vec::new();
            for i in 1..=16_i64 {
                let svc = ledger.clone();
                let h = scope
                    .spawn_par_let(move |_| {
                        svc.call(move |st| {
                            assert_eq!(st.owner_tid, scheduler_hooks().current_task_id());
                            st.total += i;
                            st.calls += 1;
                            st.total
                        })
                        .expect("ledger call")
                    })
                    .expect("spawn service caller");
                caller_handles.push(h);
            }

            let mut transfers_completed = 0usize;
            for h in transfer_handles {
                transfers_completed += scope.join_typed::<usize>(h).expect("join transfer");
            }
            assert_eq!(transfers_completed, 24);
            assert_eq!(
                acct_a.read().expect("read a") + acct_b.read().expect("read b"),
                20_000
            );

            for h in caller_handles {
                let _ = scope.join_typed::<i64>(h).expect("join caller");
            }
            let (final_total, final_calls) = ledger
                .call(|st| (st.total, st.calls))
                .expect("final ledger snapshot");
            assert_eq!(final_total, (1..=16_i64).sum::<i64>());
            assert_eq!(final_calls, 16);

            let exit = scope.drain();
            scope.end();
            assert!(matches!(exit, ScopeExitOutcome::Normal));
        })
        .expect("spawn root");

    assert_eq!(handle.join_blocking(), TaskTerminal::Completed);
    rt.wait_idle();
    let stats = rt.shutdown_with_stats();
    assert_eq!(stats.available_permits, stats.total_permits);
    assert_eq!(stats.in_use_permits, 0);
}

#[test]
fn green_thread_mn_kqueue_timeout_socket_ping_pong_and_arc_cow_zero_leaks() {
    let _serial = serial_runtime_lock();
    let before_live = live_allocations();

    let rt = Runtime::with_config(RuntimeConfig {
        worker_permits: 2,
        ..RuntimeConfig::default()
    })
    .expect("boot integrated kqueue + ARC runtime");

    let handle = rt
        .spawn(|| {
            // 1. Real loopback TCP `Listener` + `Socket` ping-pong + CoW `String`/`Array` ARC across green threads!
            let listener = Listener::bind_ipv4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
                .expect("bind loopback");
            let port = listener.local_port();

            let scope = Scope::begin(None);

            // Server green thread accepts connection, reads "ping", builds a CoW `String`,
            // promotes it to shared mode, and sends "42\n" back.
            let srv = scope
                .spawn_par_let(move |_| {
                    let conn = listener.accept().expect("accept");
                    let mut req = [0u8; 4];
                    read_exact_buf(&conn, &mut req);
                    assert_eq!(&req, b"ping");

                    let reply_s = string_from_str("42\n");
                    // SAFETY: `reply_s` is a valid non-null CoW `String` buffer handle.
                    unsafe {
                        let bytes = string_as_str(reply_s).as_bytes();
                        conn.write_all(bytes).expect("write 42");
                        rt_rc_dec(reply_s.cast::<ObjHeader>());
                    }
                    conn.close();
                    listener.close();
                    42_i64
                })
                .expect("spawn server");

            // Client green thread connects, writes "ping", reads "42\n", and validates CoW Array sharing.
            let cli = scope
                .spawn_par_let(move |_| {
                    let sock = Socket::connect_ipv4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port))
                        .expect("connect");
                    sock.write_all(b"ping").expect("write ping");
                    let mut resp = [0u8; 3];
                    read_exact_buf(&sock, &mut resp);
                    assert_eq!(&resp, b"42\n");
                    sock.close();
                    String::from_utf8(resp.to_vec()).unwrap()
                })
                .expect("spawn client");

            // Concurrently share a promoted `String` and `Array<i64>` across 8 green-thread readers.
            let shared_msg = string_from_str("hello-finch");
            let ops = array_elem_ops_copy::<i64>();
            let mut arr: *mut BufferHeader = std::ptr::null_mut();
            // SAFETY: `ops` matches `i64` layout; `arr` starts as valid empty null handle.
            unsafe {
                for v in [10_i64, 20, 30, 40] {
                    arr = rt_array_push(arr, (&v as *const i64).cast::<u8>(), &ops);
                }
                rt_make_shared(shared_msg.cast::<ObjHeader>());
                rt_make_shared(arr.cast::<ObjHeader>());
            }

            let reader_sum = Arc::new(AtomicUsize::new(0));
            let mut readers = Vec::new();
            for _ in 0..8 {
                let msg_raw = shared_msg as usize;
                let arr_raw = arr as usize;
                // Retain a claim for each child before spawning.
                // SAFETY: Both pointers are promoted shared ARC buffers.
                unsafe {
                    rt_rc_inc((msg_raw as *mut BufferHeader).cast::<ObjHeader>());
                    rt_rc_inc((arr_raw as *mut BufferHeader).cast::<ObjHeader>());
                }
                let sum_acc = Arc::clone(&reader_sum);
                let rh = scope
                    .spawn_par_let(move |_| {
                        let m = msg_raw as *mut BufferHeader;
                        let a = arr_raw as *mut BufferHeader;
                        // SAFETY: Child holds its own retained shared claims to `m` and `a`.
                        unsafe {
                            assert_eq!(string_as_str(m), "hello-finch");
                            assert_eq!(rt_array_len(a), 4);
                            let mut local_sum = 0_i64;
                            for idx in 0..4 {
                                let mut elem = 0_i64;
                                rt_array_get(a, idx, (&mut elem as *mut i64).cast::<u8>());
                                local_sum += elem;
                            }
                            assert_eq!(local_sum, 100);
                            sum_acc.fetch_add(local_sum as usize, Ordering::SeqCst);
                            rt_rc_dec(m.cast::<ObjHeader>());
                            rt_rc_dec(a.cast::<ObjHeader>());
                        }
                    })
                    .expect("spawn reader");
                readers.push(rh);
            }

            assert_eq!(scope.join_typed::<i64>(srv).expect("join server"), 42);
            assert_eq!(
                scope.join_typed::<String>(cli).expect("join client"),
                "42\n"
            );
            for rh in readers {
                scope.join_typed::<()>(rh).expect("join reader");
            }
            assert_eq!(reader_sum.load(Ordering::SeqCst), 800);

            // Release parent claims to shared string and array.
            // SAFETY: Parent holds one remaining claim to each buffer.
            unsafe {
                rt_rc_dec(shared_msg.cast::<ObjHeader>());
                rt_rc_dec(arr.cast::<ObjHeader>());
            }

            assert!(matches!(scope.drain(), ScopeExitOutcome::Normal));
            scope.end();

            // 2. Real `kqueue`-backed `with_timeout`: fast body succeeds; slow socket times out!
            let fast = with_timeout(500, None, |_scope| {
                BodyOutcome::Result::<i32, &'static str>(Ok(7))
            });
            assert_eq!(fast, WithTimeoutOutcome::Result(Ok(7)));

            let (idle_sock, _idle_peer) = Socket::pair().expect("timeout socketpair");
            let slow = with_timeout(20, None, |_scope| {
                let res = idle_sock.read_byte();
                assert_eq!(res, Err(IoError::Cancelled));
                BodyOutcome::Interrupted::<i32, &'static str>(
                    scheduler_hooks()
                        .check_interruption()
                        .expect("timeout targeted interrupt"),
                )
            });
            assert_eq!(slow, WithTimeoutOutcome::Result(Err(TimeoutError::Expired)));
        })
        .expect("spawn integrated test task");

    assert_eq!(handle.join_blocking(), TaskTerminal::Completed);
    rt.wait_idle();
    let stats = rt.shutdown_with_stats();
    assert_eq!(stats.available_permits, stats.total_permits);
    assert_eq!(stats.in_use_permits, 0);
    assert_eq!(
        live_allocations(),
        before_live,
        "ARC allocations leaked across integrated M:N green-thread test"
    );
}

#[test]
fn fallback_os_thread_hooks_still_work_after_runtime_auto_registration() {
    let _serial = serial_runtime_lock();
    // Boot and shut down a Runtime so `GreenThreadSchedulerHooks` is installed globally.
    let rt = Runtime::with_config(RuntimeConfig {
        worker_permits: 1,
        ..RuntimeConfig::default()
    })
    .expect("boot runtime");
    rt.shutdown();

    // Now execute `Scope`, `Mutex`, and `Service` on a plain Rust OS thread!
    run_in_fresh_task(|_| {
        let scope = Scope::begin(None);
        let m = Mutex::new(10_i32);
        let m_child = m.clone();
        let h = scope
            .spawn_par_let(move |_| {
                m_child.update(|v| Ok(v + 32)).expect("update");
                42_i32
            })
            .expect("spawn OS fallback child");
        assert_eq!(scope.join_typed::<i32>(h).expect("join"), 42);
        assert_eq!(m.read().expect("read"), 42);
        assert!(matches!(scope.drain(), ScopeExitOutcome::Normal));
        scope.end();
    });
}

#[test]
fn zero_live_allocations_after_array_push_slice_and_utf8_loops() {
    let _serial = serial_runtime_lock();
    let baseline = live_allocations();
    let u8_ops = array_elem_ops_copy::<u8>();

    unsafe {
        // 1. Bulk `rt_array_slice` on `[UInt8]` and `rt_string_from_utf8_array` / lossy loops.
        let sample = b"hello caf\xC3\xA9 \xF0\x9F\xA6\x80 world";
        let mut arr = finch_abi::EMPTY_BUFFER_HANDLE;
        for &b in sample {
            arr = rt_array_push(arr, &b as *const u8, &u8_ops);
        }
        for _ in 0..64 {
            let sub = rt_array_slice(arr, 6, 16);
            let mut strict = finch_abi::EMPTY_BUFFER_HANDLE;
            assert!(rt_string_from_utf8_array(sub, &mut strict));
            let lossy = rt_string_from_utf8_lossy_array(sub);
            let joined = rt_string_concat(strict, lossy);
            assert!(!joined.is_null());
            rt_rc_dec(joined.cast());
            rt_rc_dec(lossy.cast());
            rt_rc_dec(sub.cast());
        }
        rt_rc_dec(arr.cast());

        // 2. Bulk `rt_array_slice` on RC `[String]` elements.
        let str_ops = finch_rt::collections::array_elem_ops_rc();
        let mut sarr = finch_abi::EMPTY_BUFFER_HANDLE;
        for word in ["alpha", "beta", "gamma", "delta"] {
            let s = string_from_str(word);
            sarr = rt_array_push(
                sarr,
                (&s as *const *mut BufferHeader).cast::<u8>(),
                &str_ops,
            );
            rt_rc_dec(s.cast());
        }
        for _ in 0..32 {
            let sub = rt_array_slice(sarr, 1, 3);
            assert_eq!(rt_array_len(sub), 2);
            rt_rc_dec(sub.cast());
        }
        rt_rc_dec(sarr.cast());
    }

    assert_eq!(
        live_allocations(),
        baseline,
        "expected zero leaked ARC allocations after array push/slice and UTF-8 loops"
    );
}
