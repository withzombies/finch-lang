//! Canonical `rt_*` C ABI runtime symbol names and effect metadata.
//!
//! Both `finch-codegen` (when importing runtime helpers into Cranelift modules)
//! and `finch-rt` (when exporting `#[unsafe(no_mangle)] extern "C"` symbols)
//! reference this single source of truth so symbol spellings never drift.

/// High-level runtime subsystem owning a `rt_*` symbol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SymbolCategory {
    /// Printing, assertions, preconditions, and traps.
    Core,
    /// Allocation, ARC, weak references, promotion, cycle collection, outcomes.
    Memory,
    /// Runtime bootstrap, cooperative polls, scopes, spawning, joining, cancellation.
    Scheduler,
    /// Native stack bridge and buffer borrow pinning.
    Ffi,
    /// UTF-8 Copy-on-Write string operations.
    String,
    /// Copy-on-Write `Array`, `Dictionary`, and `Set` operations.
    Collection,
    /// `Atomic`, `Mutex`, `Semaphore`, `Service`, and internal `Channel`.
    Sync,
    /// Non-blocking `File`, `Socket`, and `Listener` I/O.
    Io,
    /// TBB-inspired `Pool` quotas, `Stream` pipelines, worklists, adaptive
    /// parallel `Array` kernels, `parRace`, and `Cancellation` shims.
    Parallel,
}

/// Static metadata describing a canonical `rt_*` runtime symbol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RuntimeSymbol {
    /// Unprefixed C symbol name (e.g. `"rt_print_i64"`).
    pub name: &'static str,
    /// Owning runtime subsystem.
    pub category: SymbolCategory,
    /// Whether this runtime call may cooperatively park the calling green thread.
    pub may_park: bool,
    /// Whether this runtime call may abort/trap the process on invariant failure.
    pub may_trap: bool,
}

// ---------------------------------------------------------------------------
// Core / Prelude / Diagnostics
// ---------------------------------------------------------------------------

pub const RT_PRINT_I64: &str = "rt_print_i64";
pub const RT_PRINT_U64: &str = "rt_print_u64";
pub const RT_PRINT_F64: &str = "rt_print_f64";
pub const RT_PRINT_STR: &str = "rt_print_str";
pub const RT_PRINT_BOOL: &str = "rt_print_bool";
pub const RT_ASSERT_FAIL: &str = "rt_assert_fail";
pub const RT_PRECONDITION_FAIL: &str = "rt_precondition_fail";
pub const RT_TEST_CASE_INDEX: &str = "rt_test_case_index";
pub const RT_TEST_CASE_PROGRESS: &str = "rt_test_case_progress";
/// Private append-only progress log for serial test subprocesses. Each
/// entry holds a zero-based case index encoded as a little-endian i64.
pub const TEST_CASE_PROGRESS_ENV: &str = "FINCH_INTERNAL_TEST_CASE_PROGRESS";
/// Private child-process selector. Zero executes the whole suite in one process.
pub const TEST_CASE_INDEX_ENV: &str = "FINCH_INTERNAL_TEST_CASE_INDEX";

// ---------------------------------------------------------------------------
// Memory / ARC / Weak / Cycle Collection / Outcomes
// ---------------------------------------------------------------------------

pub const RT_ALLOC_OBJ: &str = "rt_alloc_obj";
pub const RT_DEALLOC_OBJ: &str = "rt_dealloc_obj";
pub const RT_RC_INC: &str = "rt_rc_inc";
pub const RT_RC_DEC: &str = "rt_rc_dec";
pub const RT_RC_DEC_ACYCLIC: &str = "rt_rc_dec_acyclic";
pub const RT_RC_DEC_CYCLIC: &str = "rt_rc_dec_cyclic";
pub const RT_RC_IS_UNIQUE: &str = "rt_rc_is_unique";
pub const RT_MAKE_SHARED: &str = "rt_make_shared";
pub const RT_MAKE_SHARED_LEAVES: &str = "rt_make_shared_leaves";
pub const RT_FLUSH_SUSPECTS: &str = "rt_flush_suspects";
pub const RT_COLLECT_CYCLES: &str = "rt_collect_cycles";
pub const RT_WEAK_STORE: &str = "rt_weak_store";
pub const RT_WEAK_LOAD: &str = "rt_weak_load";
pub const RT_WEAK_CLEAR: &str = "rt_weak_clear";
pub const RT_WEAK_DESTROY: &str = "rt_weak_destroy";
pub const RT_OUTCOME_NEW: &str = "rt_outcome_new";
pub const RT_OUTCOME_FREE: &str = "rt_outcome_free";

// ---------------------------------------------------------------------------
// Scheduler / Tasks / Scopes / Cancellation
// ---------------------------------------------------------------------------

/// Finch executables import this versioned entry point so the linker
/// rejects stale objects after a change to the runtime ABI.
pub const RT_RUNTIME_MAIN: &str = crate::runtime_abi!(entry);
pub const RT_STACK_REMAINING: &str = "rt_stack_remaining";
pub const RT_STACK_CALL: &str = "rt_stack_call";
pub const RT_POLL_CHECK: &str = "rt_poll_check";
pub const RT_YIELD_NOW: &str = "rt_yield_now";
pub const RT_SLEEP_MS: &str = "rt_sleep_ms";
pub const RT_SCOPE_BEGIN: &str = "rt_scope_begin";
pub const RT_SCOPE_SPAWN: &str = "rt_scope_spawn";
pub const RT_SIGNAL_REGISTER: &str = "rt_signal_register";
pub const RT_TASK_BIND: &str = "rt_task_bind";
pub const RT_TASK_READ: &str = "rt_task_read";
pub const RT_TASK_JOIN: &str = "rt_task_join";
pub const RT_SCOPE_SIGNAL_ERR: &str = "rt_scope_signal_err";
pub const RT_SCOPE_CANCEL: &str = "rt_scope_cancel";
pub const RT_SCOPE_HOLD_NEXT: &str = "rt_scope_hold_next";
pub const RT_SCOPE_DRAIN: &str = "rt_scope_drain";
pub const RT_SCOPE_END: &str = "rt_scope_end";
pub const RT_SCOPE_WITH_TIMEOUT: &str = "rt_scope_with_timeout";
pub const RT_SCOPED_MASK_SET: &str = "rt_scoped_mask_set";
pub const RT_CANCEL_IS_REQUESTED: &str = "rt_cancel_is_requested";

// ---------------------------------------------------------------------------
// FFI Bridge
// ---------------------------------------------------------------------------

pub const RT_FFI_CALL: &str = "rt_ffi_call";
pub const RT_FFI_CALL_ASYNC: &str = "rt_ffi_call_async";
pub const RT_RUST_TIMER_AFTER: &str = "rt_rust_timer_after";
pub const RT_RUST_TIMER_CANCEL: &str = "rt_rust_timer_cancel";
pub const RT_RUST_SUBMIT: &str = "rt_rust_submit";
pub const RT_FFI_CALL_JOINED: &str = "rt_ffi_call_joined";
pub const RT_FFI_CALL_BLOCKING: &str = "rt_ffi_call_blocking";
pub const RT_BUFFER_BORROW_PIN: &str = "rt_buffer_borrow_pin";
pub const RT_BUFFER_BORROW_UNPIN: &str = "rt_buffer_borrow_unpin";

// ---------------------------------------------------------------------------
// Strings
// ---------------------------------------------------------------------------

pub const RT_STRING_FROM_UTF8: &str = "rt_string_from_utf8";
pub const RT_STRING_FROM_UTF8_ARRAY: &str = "rt_string_from_utf8_array";
pub const RT_STRING_FROM_UTF8_LOSSY_ARRAY: &str = "rt_string_from_utf8_lossy_array";
pub const RT_STRING_BYTE_LEN: &str = "rt_string_byte_len";
pub const RT_STRING_BYTE_AT: &str = "rt_string_byte_at";
pub const RT_STRING_BYTES_PTR: &str = "rt_string_bytes_ptr";
pub const RT_STRING_CONCAT: &str = "rt_string_concat";
pub const RT_STRING_EQ: &str = "rt_string_eq";
pub const RT_STRING_CMP: &str = "rt_string_cmp";
pub const RT_STRING_HASH: &str = "rt_string_hash";
pub const RT_STRING_CLUSTER_COUNT: &str = "rt_string_cluster_count";
pub const RT_STRING_CLUSTER_AT: &str = "rt_string_cluster_at";
pub const RT_STRING_PREFIX: &str = "rt_string_prefix";
pub const RT_STRING_SUFFIX: &str = "rt_string_suffix";
pub const RT_STRING_SLICE_UTF8: &str = "rt_string_slice_utf8";
pub const RT_STRING_NORMALIZE: &str = "rt_string_normalize";
pub const RT_STRING_FROM_I64: &str = "rt_string_from_i64";
pub const RT_STRING_FROM_BOOL: &str = "rt_string_from_bool";

// ---------------------------------------------------------------------------
// Collections (Array, Dictionary, Set)
// ---------------------------------------------------------------------------

pub const RT_ARRAY_NEW: &str = "rt_array_new";
pub const RT_ARRAY_LEN: &str = "rt_array_len";
pub const RT_ARRAY_GET: &str = "rt_array_get";
pub const RT_ARRAY_SET: &str = "rt_array_set";
pub const RT_ARRAY_PUSH: &str = "rt_array_push";
pub const RT_ARRAY_POP: &str = "rt_array_pop";
pub const RT_ARRAY_INSERT: &str = "rt_array_insert";
pub const RT_ARRAY_REMOVE: &str = "rt_array_remove";
pub const RT_ARRAY_SLICE: &str = "rt_array_slice";
pub const RT_DICT_NEW: &str = "rt_dict_new";
pub const RT_DICT_LEN: &str = "rt_dict_len";
pub const RT_DICT_GET: &str = "rt_dict_get";
pub const RT_DICT_INSERT: &str = "rt_dict_insert";
pub const RT_DICT_REMOVE: &str = "rt_dict_remove";
pub const RT_DICT_MERGE: &str = "rt_dict_merge";
pub const RT_SET_NEW: &str = "rt_set_new";
pub const RT_SET_LEN: &str = "rt_set_len";
pub const RT_SET_CONTAINS: &str = "rt_set_contains";
pub const RT_SET_INSERT: &str = "rt_set_insert";
pub const RT_SET_REMOVE: &str = "rt_set_remove";
pub const RT_SET_UNION: &str = "rt_set_union";
pub const RT_SET_INTERSECTION: &str = "rt_set_intersection";
pub const RT_SET_SUBTRACTING: &str = "rt_set_subtracting";
pub const RT_SET_SYMMETRIC_DIFFERENCE: &str = "rt_set_symmetric_difference";

// ---------------------------------------------------------------------------
// Sync / Atomics / Mutex / Semaphore / Service / Internal Channel
// ---------------------------------------------------------------------------

pub const RT_ATOMIC_NEW: &str = "rt_atomic_new";
pub const RT_MODULE_ATOMIC: &str = "rt_module_atomic";
pub const RT_ATOMIC_READ: &str = "rt_atomic_read";
pub const RT_ATOMIC_STORE: &str = "rt_atomic_store";
pub const RT_ATOMIC_ADD: &str = "rt_atomic_add";
pub const RT_ATOMIC_FETCH_ADD: &str = "rt_atomic_fetch_add";
pub const RT_ACTOR_ENTER: &str = "rt_actor_enter";
pub const RT_ACTOR_EXIT: &str = "rt_actor_exit";
pub const RT_ACTOR_INLINE_ENTER: &str = "rt_actor_inline_enter";
pub const RT_ACTOR_INLINE_EXIT: &str = "rt_actor_inline_exit";
pub const RT_MUTEX_NEW: &str = "rt_mutex_new";
pub const RT_MUTEX_FREE: &str = "rt_mutex_free";
pub const RT_MUTEX_LOCK: &str = "rt_mutex_lock";
pub const RT_MUTEX_UNLOCK: &str = "rt_mutex_unlock";
pub const RT_MUTEX_LOCK_MULTI: &str = "rt_mutex_lock_multi";
pub const RT_MUTEX_UNLOCK_MULTI: &str = "rt_mutex_unlock_multi";
pub const RT_SEMAPHORE_NEW: &str = "rt_semaphore_new";
pub const RT_SEMAPHORE_ACQUIRE: &str = "rt_semaphore_acquire";
pub const RT_SEMAPHORE_TRY_ACQUIRE: &str = "rt_semaphore_try_acquire";
pub const RT_SEMAPHORE_RELEASE: &str = "rt_semaphore_release";
pub const RT_SERVICE_NEW: &str = "rt_service_new";
pub const RT_MODULE_SERVICE: &str = "rt_module_service";
pub const RT_SERVICE_SERVE: &str = "rt_service_serve";
pub const RT_SERVICE_CALL: &str = "rt_service_call";
pub const RT_SERVICE_CLOSE: &str = "rt_service_close";
pub const RT_CHANNEL_NEW: &str = "rt_channel_new";
pub const RT_CHANNEL_SEND: &str = "rt_channel_send";
pub const RT_CHANNEL_RECV: &str = "rt_channel_recv";
pub const RT_CHANNEL_CLOSE: &str = "rt_channel_close";

// ---------------------------------------------------------------------------
// I/O (File, Socket, Listener)
// ---------------------------------------------------------------------------

pub const RT_FILE_OPEN: &str = "rt_file_open";
pub const RT_FILE_READ: &str = "rt_file_read";
pub const RT_FILE_PREAD: &str = "rt_file_pread";
pub const RT_FILE_WRITE: &str = "rt_file_write";
pub const RT_FILE_CLOSE: &str = "rt_file_close";
pub const RT_SOCKET_CONNECT: &str = "rt_socket_connect";
pub const RT_SOCKET_READ: &str = "rt_socket_read";
pub const RT_SOCKET_WRITE: &str = "rt_socket_write";
pub const RT_SOCKET_CLOSE: &str = "rt_socket_close";
pub const RT_LISTENER_BIND: &str = "rt_listener_bind";
pub const RT_LISTENER_ACCEPT: &str = "rt_listener_accept";
pub const RT_LISTENER_LOCAL_PORT: &str = "rt_listener_local_port";
pub const RT_LISTENER_CLOSE: &str = "rt_listener_close";

// ---------------------------------------------------------------------------
// TBB-inspired parallel engine: pools, streams, worklists, kernels, races
// (`crate::tbb` documents handle type IDs, thunk ABIs, and `+0`/`+1` rules)
// ---------------------------------------------------------------------------

pub const RT_POOL_NEW: &str = "rt_pool_new";
pub const RT_POOL_LIMIT: &str = "rt_pool_limit";
pub const RT_POOL_CURRENT: &str = "rt_pool_current";
pub const RT_POOL_PUSH_AMBIENT: &str = "rt_pool_push_ambient";
pub const RT_POOL_POP_AMBIENT: &str = "rt_pool_pop_ambient";
pub const RT_POOL_ADMIT_SIBLING: &str = "rt_pool_admit_sibling";
pub const RT_POOL_TRY_ACQUIRE_SIBLING: &str = "rt_pool_try_acquire_sibling";
pub const RT_POOL_SIBLING_ENTER: &str = "rt_pool_sibling_enter";
pub const RT_POOL_RELEASE_SIBLING: &str = "rt_pool_release_sibling";
pub const RT_POOL_ABANDON_SIBLING: &str = "rt_pool_abandon_sibling";
pub const RT_STREAM_OPEN_CURSOR: &str = "rt_stream_open_cursor";
pub const RT_STREAM_CURSOR_NEXT: &str = "rt_stream_cursor_next";
pub const RT_STREAM_CURSOR_CLOSE: &str = "rt_stream_cursor_close";
pub const RT_STREAM_EMPTY: &str = "rt_stream_empty";
pub const RT_STREAM_FROM_ARRAY: &str = "rt_stream_from_array";
pub const RT_STREAM_FROM_SET: &str = "rt_stream_from_set";
pub const RT_STREAM_FROM_RANGE: &str = "rt_stream_from_range";
pub const RT_STREAM_FROM_PULL: &str = "rt_stream_from_pull";
pub const RT_STREAM_MAP: &str = "rt_stream_map";
pub const RT_STREAM_FILTER: &str = "rt_stream_filter";
pub const RT_STREAM_CHAIN: &str = "rt_stream_chain";
pub const RT_STREAM_ZIP: &str = "rt_stream_zip";
pub const RT_STREAM_BATCHED: &str = "rt_stream_batched";
pub const RT_LISTENER_CONNECTIONS_STREAM: &str = "rt_listener_connections_stream";
pub const RT_STREAM_BUFFER: &str = "rt_stream_buffer";
pub const RT_STREAM_LATEST: &str = "rt_stream_latest";
pub const RT_STREAM_MERGE_TWO: &str = "rt_stream_merge_two";
pub const RT_STREAM_MERGE_ARRAY: &str = "rt_stream_merge_array";
pub const RT_STREAM_PAR_MAP: &str = "rt_stream_par_map";
pub const RT_STREAM_TO_ARRAY: &str = "rt_stream_to_array";
pub const RT_STREAM_PAR_EACH: &str = "rt_stream_par_each";
pub const RT_STREAM_PAR_REDUCE: &str = "rt_stream_par_reduce";
pub const RT_STREAM_WORKLIST: &str = "rt_stream_worklist";
pub const RT_FEEDER_PUSH: &str = "rt_feeder_push";
pub const RT_FEEDER_PUSH_ALL: &str = "rt_feeder_push_all";
pub const RT_FEEDER_CLOSE: &str = "rt_feeder_close";
pub const RT_ARRAY_PAR_MAP: &str = "rt_array_par_map";
pub const RT_ARRAY_PAR_EACH: &str = "rt_array_par_each";
pub const RT_ARRAY_PAR_REDUCE: &str = "rt_array_par_reduce";
pub const RT_TASKS_PAR_RACE: &str = "rt_tasks_par_race";
pub const RT_CANCELLATION_NEW: &str = "rt_cancellation_new";
pub const RT_CANCELLATION_CANCEL: &str = "rt_cancellation_cancel";
pub const RT_CANCELLATION_IS_CANCELLED: &str = "rt_cancellation_is_cancelled";
pub const RT_TASKS_WITH_CANCELLATION_RUN: &str = "rt_tasks_with_cancellation_run";

/// Complete registry of canonical Finch runtime symbols and their effect contracts.
pub const ALL_RUNTIME_SYMBOLS: &[RuntimeSymbol] = &[
    // Core
    RuntimeSymbol {
        name: RT_PRINT_I64,
        category: SymbolCategory::Core,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_PRINT_U64,
        category: SymbolCategory::Core,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_PRINT_F64,
        category: SymbolCategory::Core,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_PRINT_STR,
        category: SymbolCategory::Core,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_PRINT_BOOL,
        category: SymbolCategory::Core,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_TEST_CASE_INDEX,
        category: SymbolCategory::Core,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_TEST_CASE_PROGRESS,
        category: SymbolCategory::Core,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_ASSERT_FAIL,
        category: SymbolCategory::Core,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_PRECONDITION_FAIL,
        category: SymbolCategory::Core,
        may_park: false,
        may_trap: true,
    },
    // Memory
    RuntimeSymbol {
        name: RT_ALLOC_OBJ,
        category: SymbolCategory::Memory,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_DEALLOC_OBJ,
        category: SymbolCategory::Memory,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_RC_INC,
        category: SymbolCategory::Memory,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_RC_DEC,
        category: SymbolCategory::Memory,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_RC_DEC_ACYCLIC,
        category: SymbolCategory::Memory,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_RC_DEC_CYCLIC,
        category: SymbolCategory::Memory,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_RC_IS_UNIQUE,
        category: SymbolCategory::Memory,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_MAKE_SHARED,
        category: SymbolCategory::Memory,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_MAKE_SHARED_LEAVES,
        category: SymbolCategory::Memory,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_FLUSH_SUSPECTS,
        category: SymbolCategory::Memory,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_COLLECT_CYCLES,
        category: SymbolCategory::Memory,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_WEAK_STORE,
        category: SymbolCategory::Memory,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_WEAK_LOAD,
        category: SymbolCategory::Memory,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_WEAK_CLEAR,
        category: SymbolCategory::Memory,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_WEAK_DESTROY,
        category: SymbolCategory::Memory,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_OUTCOME_NEW,
        category: SymbolCategory::Memory,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_OUTCOME_FREE,
        category: SymbolCategory::Memory,
        may_park: false,
        may_trap: false,
    },
    // Scheduler
    RuntimeSymbol {
        name: RT_RUNTIME_MAIN,
        category: SymbolCategory::Scheduler,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_STACK_REMAINING,
        category: SymbolCategory::Scheduler,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_STACK_CALL,
        category: SymbolCategory::Scheduler,
        may_park: true,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_POLL_CHECK,
        category: SymbolCategory::Scheduler,
        may_park: true,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_YIELD_NOW,
        category: SymbolCategory::Scheduler,
        may_park: true,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_SLEEP_MS,
        category: SymbolCategory::Scheduler,
        may_park: true,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_SCOPE_BEGIN,
        category: SymbolCategory::Scheduler,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_SCOPE_SPAWN,
        category: SymbolCategory::Scheduler,
        // A `par let` uses this operation to wait for a bounded pool slot.
        may_park: true,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_SIGNAL_REGISTER,
        category: SymbolCategory::Scheduler,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_TASK_BIND,
        category: SymbolCategory::Scheduler,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_TASK_READ,
        category: SymbolCategory::Scheduler,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_TASK_JOIN,
        category: SymbolCategory::Scheduler,
        may_park: true,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_SCOPE_SIGNAL_ERR,
        category: SymbolCategory::Scheduler,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_SCOPE_CANCEL,
        category: SymbolCategory::Scheduler,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_SCOPE_HOLD_NEXT,
        category: SymbolCategory::Scheduler,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_SCOPE_DRAIN,
        category: SymbolCategory::Scheduler,
        may_park: true,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_SCOPE_END,
        category: SymbolCategory::Scheduler,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_SCOPE_WITH_TIMEOUT,
        category: SymbolCategory::Scheduler,
        may_park: true,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_SCOPED_MASK_SET,
        category: SymbolCategory::Scheduler,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_CANCEL_IS_REQUESTED,
        category: SymbolCategory::Scheduler,
        may_park: false,
        may_trap: false,
    },
    // FFI
    RuntimeSymbol {
        name: RT_FFI_CALL,
        category: SymbolCategory::Ffi,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_FFI_CALL_ASYNC,
        category: SymbolCategory::Ffi,
        may_park: true,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_RUST_TIMER_AFTER,
        category: SymbolCategory::Ffi,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_RUST_TIMER_CANCEL,
        category: SymbolCategory::Ffi,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_RUST_SUBMIT,
        category: SymbolCategory::Ffi,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_FFI_CALL_JOINED,
        category: SymbolCategory::Ffi,
        may_park: true,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_FFI_CALL_BLOCKING,
        category: SymbolCategory::Ffi,
        may_park: true,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_BUFFER_BORROW_PIN,
        category: SymbolCategory::Ffi,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_BUFFER_BORROW_UNPIN,
        category: SymbolCategory::Ffi,
        may_park: false,
        may_trap: true,
    },
    // Strings
    RuntimeSymbol {
        name: RT_STRING_FROM_UTF8,
        category: SymbolCategory::String,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_STRING_BYTE_LEN,
        category: SymbolCategory::String,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_STRING_BYTE_AT,
        category: SymbolCategory::String,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_STRING_BYTES_PTR,
        category: SymbolCategory::String,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_STRING_CONCAT,
        category: SymbolCategory::String,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_STRING_EQ,
        category: SymbolCategory::String,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_STRING_CMP,
        category: SymbolCategory::String,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_STRING_HASH,
        category: SymbolCategory::String,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_STRING_CLUSTER_COUNT,
        category: SymbolCategory::String,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_STRING_CLUSTER_AT,
        category: SymbolCategory::String,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_STRING_PREFIX,
        category: SymbolCategory::String,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_STRING_SUFFIX,
        category: SymbolCategory::String,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_STRING_SLICE_UTF8,
        category: SymbolCategory::String,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_STRING_FROM_UTF8_ARRAY,
        category: SymbolCategory::String,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_STRING_FROM_UTF8_LOSSY_ARRAY,
        category: SymbolCategory::String,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_STRING_NORMALIZE,
        category: SymbolCategory::String,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_STRING_FROM_I64,
        category: SymbolCategory::String,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_STRING_FROM_BOOL,
        category: SymbolCategory::String,
        may_park: false,
        may_trap: false,
    },
    // Collections
    RuntimeSymbol {
        name: RT_ARRAY_NEW,
        category: SymbolCategory::Collection,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_ARRAY_LEN,
        category: SymbolCategory::Collection,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_ARRAY_GET,
        category: SymbolCategory::Collection,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_ARRAY_SET,
        category: SymbolCategory::Collection,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_ARRAY_PUSH,
        category: SymbolCategory::Collection,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_ARRAY_POP,
        category: SymbolCategory::Collection,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_ARRAY_INSERT,
        category: SymbolCategory::Collection,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_ARRAY_REMOVE,
        category: SymbolCategory::Collection,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_ARRAY_SLICE,
        category: SymbolCategory::Collection,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_DICT_NEW,
        category: SymbolCategory::Collection,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_DICT_LEN,
        category: SymbolCategory::Collection,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_DICT_GET,
        category: SymbolCategory::Collection,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_DICT_INSERT,
        category: SymbolCategory::Collection,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_DICT_REMOVE,
        category: SymbolCategory::Collection,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_DICT_MERGE,
        category: SymbolCategory::Collection,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_SET_NEW,
        category: SymbolCategory::Collection,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_SET_LEN,
        category: SymbolCategory::Collection,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_SET_CONTAINS,
        category: SymbolCategory::Collection,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_SET_INSERT,
        category: SymbolCategory::Collection,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_SET_REMOVE,
        category: SymbolCategory::Collection,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_SET_UNION,
        category: SymbolCategory::Collection,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_SET_INTERSECTION,
        category: SymbolCategory::Collection,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_SET_SUBTRACTING,
        category: SymbolCategory::Collection,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_SET_SYMMETRIC_DIFFERENCE,
        category: SymbolCategory::Collection,
        may_park: false,
        may_trap: true,
    },
    // Sync
    RuntimeSymbol {
        name: RT_MODULE_ATOMIC,
        category: SymbolCategory::Sync,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_ATOMIC_NEW,
        category: SymbolCategory::Sync,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_ATOMIC_READ,
        category: SymbolCategory::Sync,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_ATOMIC_STORE,
        category: SymbolCategory::Sync,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_ATOMIC_ADD,
        category: SymbolCategory::Sync,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_ATOMIC_FETCH_ADD,
        category: SymbolCategory::Sync,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_ACTOR_ENTER,
        category: SymbolCategory::Sync,
        may_park: true,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_ACTOR_EXIT,
        category: SymbolCategory::Sync,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_ACTOR_INLINE_ENTER,
        category: SymbolCategory::Sync,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_ACTOR_INLINE_EXIT,
        category: SymbolCategory::Sync,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_MUTEX_FREE,
        category: SymbolCategory::Sync,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_MUTEX_NEW,
        category: SymbolCategory::Sync,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_MUTEX_LOCK,
        category: SymbolCategory::Sync,
        may_park: true,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_MUTEX_UNLOCK,
        category: SymbolCategory::Sync,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_MUTEX_LOCK_MULTI,
        category: SymbolCategory::Sync,
        may_park: true,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_MUTEX_UNLOCK_MULTI,
        category: SymbolCategory::Sync,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_SEMAPHORE_NEW,
        category: SymbolCategory::Sync,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_SEMAPHORE_ACQUIRE,
        category: SymbolCategory::Sync,
        may_park: true,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_SEMAPHORE_TRY_ACQUIRE,
        category: SymbolCategory::Sync,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_SEMAPHORE_RELEASE,
        category: SymbolCategory::Sync,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_MODULE_SERVICE,
        category: SymbolCategory::Sync,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_SERVICE_NEW,
        category: SymbolCategory::Sync,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_SERVICE_SERVE,
        category: SymbolCategory::Sync,
        may_park: true,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_SERVICE_CALL,
        category: SymbolCategory::Sync,
        may_park: true,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_SERVICE_CLOSE,
        category: SymbolCategory::Sync,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_CHANNEL_NEW,
        category: SymbolCategory::Sync,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_CHANNEL_SEND,
        category: SymbolCategory::Sync,
        may_park: true,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_CHANNEL_RECV,
        category: SymbolCategory::Sync,
        may_park: true,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_CHANNEL_CLOSE,
        category: SymbolCategory::Sync,
        may_park: false,
        may_trap: false,
    },
    // I/O
    RuntimeSymbol {
        name: RT_FILE_OPEN,
        category: SymbolCategory::Io,
        may_park: true,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_FILE_READ,
        category: SymbolCategory::Io,
        may_park: true,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_FILE_PREAD,
        category: SymbolCategory::Io,
        may_park: true,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_FILE_WRITE,
        category: SymbolCategory::Io,
        may_park: true,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_FILE_CLOSE,
        category: SymbolCategory::Io,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_SOCKET_CONNECT,
        category: SymbolCategory::Io,
        may_park: true,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_SOCKET_READ,
        category: SymbolCategory::Io,
        may_park: true,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_SOCKET_WRITE,
        category: SymbolCategory::Io,
        may_park: true,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_SOCKET_CLOSE,
        category: SymbolCategory::Io,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_LISTENER_BIND,
        category: SymbolCategory::Io,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_LISTENER_ACCEPT,
        category: SymbolCategory::Io,
        may_park: true,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_LISTENER_LOCAL_PORT,
        category: SymbolCategory::Io,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_LISTENER_CLOSE,
        category: SymbolCategory::Io,
        may_park: false,
        may_trap: false,
    },
    // Parallel engine (TBB-inspired)
    RuntimeSymbol {
        name: RT_POOL_NEW,
        category: SymbolCategory::Parallel,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_POOL_LIMIT,
        category: SymbolCategory::Parallel,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_POOL_CURRENT,
        category: SymbolCategory::Parallel,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_POOL_PUSH_AMBIENT,
        category: SymbolCategory::Parallel,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_POOL_POP_AMBIENT,
        category: SymbolCategory::Parallel,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_POOL_ADMIT_SIBLING,
        category: SymbolCategory::Parallel,
        may_park: true,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_POOL_TRY_ACQUIRE_SIBLING,
        category: SymbolCategory::Parallel,
        may_park: true,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_POOL_SIBLING_ENTER,
        category: SymbolCategory::Parallel,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_POOL_RELEASE_SIBLING,
        category: SymbolCategory::Parallel,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_POOL_ABANDON_SIBLING,
        category: SymbolCategory::Parallel,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_STREAM_OPEN_CURSOR,
        category: SymbolCategory::Parallel,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_STREAM_CURSOR_NEXT,
        category: SymbolCategory::Parallel,
        may_park: true,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_STREAM_CURSOR_CLOSE,
        category: SymbolCategory::Parallel,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_STREAM_EMPTY,
        category: SymbolCategory::Parallel,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_STREAM_FROM_ARRAY,
        category: SymbolCategory::Parallel,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_STREAM_FROM_SET,
        category: SymbolCategory::Parallel,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_STREAM_FROM_RANGE,
        category: SymbolCategory::Parallel,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_STREAM_FROM_PULL,
        category: SymbolCategory::Parallel,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_STREAM_MAP,
        category: SymbolCategory::Parallel,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_STREAM_FILTER,
        category: SymbolCategory::Parallel,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_STREAM_CHAIN,
        category: SymbolCategory::Parallel,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_STREAM_ZIP,
        category: SymbolCategory::Parallel,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_STREAM_BATCHED,
        category: SymbolCategory::Parallel,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_LISTENER_CONNECTIONS_STREAM,
        category: SymbolCategory::Parallel,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_STREAM_BUFFER,
        category: SymbolCategory::Parallel,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_STREAM_LATEST,
        category: SymbolCategory::Parallel,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_STREAM_MERGE_TWO,
        category: SymbolCategory::Parallel,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_STREAM_MERGE_ARRAY,
        category: SymbolCategory::Parallel,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_STREAM_PAR_MAP,
        category: SymbolCategory::Parallel,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_STREAM_TO_ARRAY,
        category: SymbolCategory::Parallel,
        may_park: true,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_STREAM_PAR_EACH,
        category: SymbolCategory::Parallel,
        may_park: true,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_STREAM_PAR_REDUCE,
        category: SymbolCategory::Parallel,
        may_park: true,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_STREAM_WORKLIST,
        category: SymbolCategory::Parallel,
        may_park: false,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_FEEDER_PUSH,
        category: SymbolCategory::Parallel,
        may_park: true,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_FEEDER_PUSH_ALL,
        category: SymbolCategory::Parallel,
        may_park: true,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_FEEDER_CLOSE,
        category: SymbolCategory::Parallel,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_ARRAY_PAR_MAP,
        category: SymbolCategory::Parallel,
        may_park: true,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_ARRAY_PAR_EACH,
        category: SymbolCategory::Parallel,
        may_park: true,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_ARRAY_PAR_REDUCE,
        category: SymbolCategory::Parallel,
        may_park: true,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_TASKS_PAR_RACE,
        category: SymbolCategory::Parallel,
        may_park: true,
        may_trap: true,
    },
    RuntimeSymbol {
        name: RT_CANCELLATION_NEW,
        category: SymbolCategory::Parallel,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_CANCELLATION_CANCEL,
        category: SymbolCategory::Parallel,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_CANCELLATION_IS_CANCELLED,
        category: SymbolCategory::Parallel,
        may_park: false,
        may_trap: false,
    },
    RuntimeSymbol {
        name: RT_TASKS_WITH_CANCELLATION_RUN,
        category: SymbolCategory::Parallel,
        may_park: true,
        may_trap: false,
    },
];

/// Looks up static metadata for a runtime C symbol name.
pub fn lookup_runtime_symbol(name: &str) -> Option<&'static RuntimeSymbol> {
    ALL_RUNTIME_SYMBOLS.iter().find(|sym| sym.name == name)
}

/// Whether a runtime call takes over the caller's claim on its first
/// argument, a collection or string. It edits storage without another owner
/// in place and otherwise releases the claim after making a copy.
pub fn consumes_first_argument(name: &str) -> bool {
    matches!(
        name,
        RT_ARRAY_PUSH
            | RT_ARRAY_SET
            | RT_ARRAY_POP
            | RT_ARRAY_INSERT
            | RT_ARRAY_REMOVE
            | RT_DICT_INSERT
            | RT_DICT_REMOVE
            | RT_DICT_MERGE
            | RT_SET_INSERT
            | RT_SET_REMOVE
            | RT_SET_UNION
            | RT_SET_SUBTRACTING
            | RT_SET_SYMMETRIC_DIFFERENCE
            | RT_STRING_CONCAT
    )
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn all_runtime_symbols_are_unique_and_well_formed() {
        let mut seen = HashSet::new();
        for sym in ALL_RUNTIME_SYMBOLS {
            assert!(
                sym.name.starts_with("rt_"),
                "symbol `{}` must start with `rt_`",
                sym.name
            );
            assert!(
                sym.name
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
                "symbol `{}` contains invalid identifier characters",
                sym.name
            );
            assert!(
                seen.insert(sym.name),
                "duplicate runtime symbol `{}`",
                sym.name
            );
        }
    }

    #[test]
    fn required_core_symbols_are_registered() {
        let required = [
            RT_PRINT_I64,
            RT_PRINT_STR,
            RT_PRINT_BOOL,
            RT_ASSERT_FAIL,
            RT_ALLOC_OBJ,
            RT_RC_INC,
            RT_RC_DEC,
            RT_RC_IS_UNIQUE,
            RT_MAKE_SHARED,
            RT_FLUSH_SUSPECTS,
            RT_WEAK_STORE,
            RT_WEAK_LOAD,
            RT_WEAK_CLEAR,
            RT_RUNTIME_MAIN,
            RT_STACK_REMAINING,
            RT_STACK_CALL,
            RT_POLL_CHECK,
            RT_SCOPE_BEGIN,
            RT_SCOPE_SPAWN,
            RT_TASK_JOIN,
            RT_SCOPE_SIGNAL_ERR,
            RT_SCOPE_CANCEL,
            RT_SCOPE_DRAIN,
            RT_SCOPED_MASK_SET,
            RT_FFI_CALL,
            RT_FFI_CALL_ASYNC,
            RT_RUST_TIMER_AFTER,
            RT_RUST_TIMER_CANCEL,
            RT_RUST_SUBMIT,
            RT_FFI_CALL_JOINED,
        ];
        for name in required {
            assert!(
                lookup_runtime_symbol(name).is_some(),
                "missing required runtime symbol `{name}`"
            );
        }

        // Exit-action invariants: unlock/release/mask helpers must not park.
        assert!(!lookup_runtime_symbol(RT_MUTEX_UNLOCK).unwrap().may_park);
        assert!(
            !lookup_runtime_symbol(RT_SEMAPHORE_RELEASE)
                .unwrap()
                .may_park
        );
        assert!(!lookup_runtime_symbol(RT_SCOPED_MASK_SET).unwrap().may_park);
        assert!(!lookup_runtime_symbol(RT_RC_DEC).unwrap().may_park);

        // Blocking/parking invariants: join, drain, mutex lock, socket read may park.
        assert!(lookup_runtime_symbol(RT_TASK_JOIN).unwrap().may_park);
        assert!(lookup_runtime_symbol(RT_SCOPE_DRAIN).unwrap().may_park);
        assert!(lookup_runtime_symbol(RT_MUTEX_LOCK).unwrap().may_park);
        assert!(lookup_runtime_symbol(RT_SOCKET_READ).unwrap().may_park);
    }
}
