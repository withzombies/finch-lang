//! The runtime functions that compiled code calls, one row for each.
//!
//! A row gives the C name, the signature and the effects. MIR lowering, ARC,
//! codegen, the interpreter and the runtime all read them from here.

use crate::builtins::Scalar::{self, F64, I8, I32, I64, Pointer as Ptr};
use crate::status::Failure::{self, Io, Syntax, Tag, UnknownKey};

/// The signature and effects of one runtime function.
#[derive(Debug, Clone, Copy)]
pub struct RuntimeSymbol {
    pub name: &'static str,
    /// Parameters and results in the C calling convention. An inline
    /// operation has none. For the two channel functions codegen infers one
    /// from the call.
    pub signature: Option<(&'static [Scalar], &'static [Scalar])>,
    /// May the call park the task?
    pub parks: bool,
    /// Does a cancelled call return a refusal? The caller then has no
    /// cancellation edge.
    pub refuses: bool,
    /// The argument whose claim passes from the caller to the runtime. A
    /// collection or string without another owner is edited in place and
    /// otherwise released after making a copy.
    pub takes: Option<usize>,
    /// For a checked call, how the code of a failure selects the case of the
    /// error. Such a call returns [`crate::status::CHECKED_CALL_OK`] or a
    /// code, and its last parameter is where the message of the error goes.
    /// Before that comes where the value of `.ok` goes, if it has one.
    pub fails: Option<Failure>,
    /// Does the function find a mistake itself and look up its caller to name
    /// the line? A function that calls it lists its return addresses in the
    /// table of [`crate::traps`].
    pub names_caller: bool,
}

impl RuntimeSymbol {
    const fn new(
        name: &'static str,
        signature: Option<(&'static [Scalar], &'static [Scalar])>,
    ) -> Self {
        Self {
            name,
            signature,
            parks: false,
            refuses: false,
            takes: None,
            fails: None,
            names_caller: false,
        }
    }

    const fn names_caller(mut self) -> Self {
        self.names_caller = true;
        self
    }

    const fn parks(mut self) -> Self {
        self.parks = true;
        self
    }

    const fn refuses(mut self) -> Self {
        self.refuses = true;
        self
    }

    const fn takes(mut self, argument: usize) -> Self {
        self.takes = Some(argument);
        self
    }

    const fn fails(mut self, failure: Failure) -> Self {
        self.fails = Some(failure);
        self
    }
}

macro_rules! runtime_symbols {
    ($(#[$about:meta])* $list:ident, $find:ident;
        $($(#[$doc:meta])* $symbol:ident $(($($param:ident),*) $(-> $result:ident)?)?
            = $name:expr $(, $effect:ident $(($fact:expr))?)*;)+
    ) => {
        $($(#[$doc])* pub const $symbol: &str = $name;)+

        $(#[$about])*
        pub const $list: &[RuntimeSymbol] = &[$(
            RuntimeSymbol::new($symbol, runtime_symbols!(@signature $(($($param),*) $(-> $result)?)?))
                $(.$effect($($fact)?))*,
        )+];

        fn $find(name: &str) -> Option<&'static RuntimeSymbol> {
            #[allow(non_camel_case_types, clippy::upper_case_acronyms)]
            enum Row { $($symbol,)+ }
            let row = match name {
                $($symbol => Row::$symbol,)+
                _ => return None,
            };
            $list.get(row as usize)
        }
    };
    (@signature ($($param:ident),*) $(-> $result:ident)?) => { Some((&[$($param),*], &[$($result)?])) };
    (@signature) => { None };
}

runtime_symbols! {
    /// The functions that every runtime archive has to export.
    ALL_RUNTIME_SYMBOLS, exported;

    // Core / Prelude / Diagnostics
    RT_PRINT_I64(I64) = "rt_print_i64";
    RT_PRINT_U64(I64) = "rt_print_u64";
    RT_PRINT_F64(F64) = "rt_print_f64";
    RT_PRINT_STR(Ptr) = "rt_print_str";
    RT_PRINT_BOOL(I8) = "rt_print_bool";
    RT_ASSERT_FAIL(Ptr, I64, Ptr, I64, I32) = "rt_assert_fail";
    RT_PRECONDITION_FAIL(Ptr, I64, Ptr, I64, I32) = "rt_precondition_fail";
    RT_TEST_CASE_INDEX(I64) -> I64 = "rt_test_case_index";
    RT_TEST_CASE_PROGRESS(I64) -> I8 = "rt_test_case_progress";
    /// Start a case, or its next try, in a cancellation boundary of its own. Takes
    /// the limit in milliseconds and the number of tries of a test that draws.
    RT_TEST_CASE_BEGIN(I64, I64) = "rt_test_case_begin";
    /// End its children and answer with a [`crate::test_case::Verdict`].
    RT_TEST_CASE_END(I8) -> I64 = "rt_test_case_end", parks;
    /// Fail the case and go on. Without a case the program stops.
    RT_TEST_NOTE(Ptr, Ptr, I64, I32) = "rt_test_note";
    /// Fail the case and cancel it. Always answers that the task is cancelled.
    RT_TEST_REQUIRE(Ptr, Ptr, I64, I32) -> I8 = "rt_test_require";
    /// Keep a closure for the end of the case.
    RT_TEST_AFTERWARDS_CLOSURE(Ptr, Ptr) = "rt_test_afterwards_closure", names_caller;

    // Memory / ARC / Weak / Cycle Collection / Outcomes
    RT_ALLOC_OBJ(Ptr) -> Ptr = "rt_alloc_obj";
    RT_RC_INC(Ptr) = "rt_rc_inc";
    RT_RC_DEC(Ptr) = "rt_rc_dec";
    RT_RC_DEC_ACYCLIC(Ptr) = "rt_rc_dec_acyclic";
    RT_RC_DEC_CYCLIC(Ptr) = "rt_rc_dec_cyclic";
    RT_RC_IS_UNIQUE(Ptr) -> I8 = "rt_rc_is_unique";
    RT_MAKE_SHARED(Ptr) = "rt_make_shared";
    RT_MAKE_SHARED_LEAVES(Ptr) = "rt_make_shared_leaves";
    RT_FLUSH_SUSPECTS(Ptr) -> I64 = "rt_flush_suspects";
    RT_WEAK_STORE(Ptr, Ptr) = "rt_weak_store";
    RT_WEAK_LOAD(Ptr) -> Ptr = "rt_weak_load";
    RT_WEAK_CLEAR(Ptr) = "rt_weak_clear";
    RT_WEAK_DESTROY(Ptr) = "rt_weak_destroy";
    /// Generated code no longer calls this: a caller keeps the outcome
    /// record in its own frame.
    RT_OUTCOME_NEW(I32) -> Ptr = "rt_outcome_new";
    /// Generated code no longer calls this either.
    RT_OUTCOME_FREE(Ptr) = "rt_outcome_free";

    // Scheduler / Tasks / Scopes / Cancellation
    /// Finch executables import this versioned entry point so the linker
    /// rejects stale objects after a change to the runtime ABI.
    RT_RUNTIME_MAIN(I32, Ptr, Ptr, I8, I64) -> I32 = crate::runtime_abi!(entry);
    RT_STACK_REMAINING() -> I64 = "rt_stack_remaining";
    /// Must a function that can call itself report a cancellation?
    RT_STACK_STOPS() -> I8 = "rt_stack_stops";
    /// The last argument is the frame record of the function that waits.
    RT_STACK_CALL(I64, Ptr, Ptr, Ptr) = "rt_stack_call", parks;
    /// Where a loop finds out whether it has to call [`RT_POLL_CHECK`].
    RT_POLL_WORD() -> Ptr = "rt_poll_word";
    RT_POLL_CHECK(Ptr) -> I8 = "rt_poll_check", parks;
    RT_YIELD_NOW(Ptr) -> I8 = "rt_yield_now", parks;
    RT_SLEEP_MS(Ptr, I64) -> I8 = "rt_sleep_ms", parks;
    RT_SCOPE_BEGIN(Ptr) -> Ptr = "rt_scope_begin";
    RT_SIGNAL_REGISTER(I64, Ptr) -> I64 = "rt_signal_register";
    RT_TASK_BIND(I64, Ptr, Ptr) -> I64 = "rt_task_bind";
    RT_TASK_READ(I64, Ptr, Ptr, Ptr) = "rt_task_read";
    /// The scope boxes the error without another retain.
    RT_SCOPE_SIGNAL_ERR(Ptr, I64, I64) = "rt_scope_signal_err", takes(1);
    RT_SCOPE_CANCEL(Ptr) = "rt_scope_cancel";
    RT_SCOPE_HOLD_NEXT(Ptr) = "rt_scope_hold_next";
    RT_SCOPE_DRAIN(Ptr, Ptr) -> I8 = "rt_scope_drain", parks;
    RT_SCOPE_END(Ptr) = "rt_scope_end";
    RT_SCOPED_MASK_SET(Ptr, I8) -> I8 = "rt_scoped_mask_set";
    /// Begin (1) or end (0) the `==` or `hash` of a key.
    RT_KEY_CALLBACK_SET(I8) = "rt_key_callback_set";
    /// Stop because a cancellation reached code that holds it back.
    RT_HELD_CANCEL() = "rt_held_cancel", names_caller;
    RT_CANCEL_IS_REQUESTED(Ptr) -> I8 = "rt_cancel_is_requested";

    // FFI Bridge
    RT_FFI_CALL(Ptr, Ptr) -> I32 = "rt_ffi_call";
    RT_FFI_CALL_ASYNC(Ptr, Ptr) -> I32 = "rt_ffi_call_async", parks;
    RT_RUST_TIMER_AFTER(I64, I64, Ptr) -> I64 = "rt_rust_timer_after";
    RT_RUST_TIMER_CANCEL(I64) = "rt_rust_timer_cancel";
    RT_RUST_SUBMIT(I64, Ptr) -> I32 = "rt_rust_submit";
    RT_FFI_CALL_JOINED(Ptr, Ptr) -> I32 = "rt_ffi_call_joined", parks;
    RT_BUFFER_BORROW_PIN(Ptr) = "rt_buffer_borrow_pin";
    RT_BUFFER_BORROW_UNPIN(Ptr) = "rt_buffer_borrow_unpin";

    // Strings
    RT_STRING_FROM_UTF8(Ptr, I64, Ptr) -> I8 = "rt_string_from_utf8";
    RT_STRING_FROM_UTF8_ARRAY(Ptr, Ptr) -> I8 = "rt_string_from_utf8_array";
    RT_STRING_FROM_UTF8_LOSSY_ARRAY(Ptr) -> Ptr = "rt_string_from_utf8_lossy_array";
    RT_STRING_BYTE_LEN(Ptr) -> I64 = "rt_string_byte_len";
    RT_STRING_BYTE_AT(Ptr, I64) -> I8 = "rt_string_byte_at", names_caller;
    RT_STRING_BYTES_PTR(Ptr) -> Ptr = "rt_string_bytes_ptr";
    RT_STRING_CONCAT(Ptr, Ptr) -> Ptr = "rt_string_concat", takes(0);
    RT_STRING_EQ(Ptr, Ptr) -> I8 = "rt_string_eq";
    RT_STRING_CMP(Ptr, Ptr) -> I32 = "rt_string_cmp";
    RT_STRING_HASH(Ptr, I64, I64) -> I64 = "rt_string_hash";
    RT_HASH_WORD(I64) -> I64 = "rt_hash_word";
    RT_STRING_CLUSTER_COUNT(Ptr) -> I64 = "rt_string_cluster_count";
    RT_STRING_CLUSTER_AT(Ptr, I64) -> Ptr = "rt_string_cluster_at";
    RT_STRING_PREFIX(Ptr, I64) -> Ptr = "rt_string_prefix";
    RT_STRING_SUFFIX(Ptr, I64) -> Ptr = "rt_string_suffix";
    RT_STRING_SLICE_UTF8(Ptr, I64, I64, Ptr) -> I8 = "rt_string_slice_utf8";
    RT_STRING_NORMALIZE(Ptr, I8) -> Ptr = "rt_string_normalize";
    RT_STRING_FROM_I64(I64) -> Ptr = "rt_string_from_i64";
    RT_STRING_FROM_BOOL(I8) -> Ptr = "rt_string_from_bool";
    RT_STRING_SCALAR_COUNT(Ptr) -> I64 = "rt_string_scalar_count";
    RT_STRING_HAS_PREFIX(Ptr, Ptr) -> I8 = "rt_string_has_prefix";
    RT_STRING_HAS_SUFFIX(Ptr, Ptr) -> I8 = "rt_string_has_suffix";
    RT_STRING_CONTAINS(Ptr, Ptr) -> I8 = "rt_string_contains";
    RT_STRING_BYTE_OFFSET_OF(Ptr, Ptr, Ptr) -> I8 = "rt_string_byte_offset_of";
    RT_STRING_TRIMMED(Ptr) -> Ptr = "rt_string_trimmed";
    RT_STRING_LOWERCASED(Ptr) -> Ptr = "rt_string_lowercased";
    RT_STRING_UPPERCASED(Ptr) -> Ptr = "rt_string_uppercased";
    RT_STRING_LINES(Ptr) -> Ptr = "rt_string_lines";
    RT_STRING_UTF8_TO_ARRAY(Ptr) -> Ptr = "rt_string_utf8_to_array";
    RT_STRING_SCALARS_TO_ARRAY(Ptr) -> Ptr = "rt_string_scalars_to_array";
    RT_STRING_REPLACING(Ptr, Ptr, Ptr) -> Ptr = "rt_string_replacing";
    RT_STRING_DROP_FIRST(Ptr, I64) -> Ptr = "rt_string_drop_first";
    RT_STRING_DROP_LAST(Ptr, I64) -> Ptr = "rt_string_drop_last";
    RT_STRING_REPEATING(Ptr, I64) -> Ptr = "rt_string_repeating";
    RT_STRING_SPLIT(Ptr, Ptr) -> Ptr = "rt_string_split";

    // Collections (Array, Dictionary, Set, Key Callbacks)
    RT_ARRAY_NEW(I64, Ptr) -> Ptr = "rt_array_new";
    RT_ARRAY_LEN(Ptr) -> I64 = "rt_array_len";
    RT_ARRAY_SAME_BYTES(Ptr, Ptr) -> I8 = "rt_array_same_bytes";
    RT_ARRAY_GET(Ptr, I64, Ptr) = "rt_array_get", names_caller;
    RT_ARRAY_SET(Ptr, I64, Ptr) -> Ptr = "rt_array_set", takes(0), names_caller;
    RT_ARRAY_PUSH(Ptr, Ptr, Ptr) -> Ptr = "rt_array_push", takes(0);
    RT_ARRAY_APPEND_ALL(Ptr, Ptr) -> Ptr = "rt_array_append_all", takes(0);
    RT_ARRAY_INSERT(Ptr, Ptr, Ptr, I64) -> Ptr = "rt_array_insert", takes(0);
    RT_ARRAY_REMOVE(Ptr, I64) -> Ptr = "rt_array_remove", takes(0);
    RT_ARRAY_SLICE(Ptr, I64, I64) -> Ptr = "rt_array_slice";
    RT_ARRAY_JOIN_STRINGS(Ptr, Ptr) -> Ptr = "rt_array_join_strings";
    RT_ARRAY_DATA_PTR(Ptr) -> Ptr = "rt_array_data_ptr";
    RT_DICT_NEW(I64, Ptr) -> Ptr = "rt_dict_new";
    RT_DICT_LEN(Ptr) -> I64 = "rt_dict_len";
    RT_DICT_GET(Ptr, Ptr, Ptr) -> I8 = "rt_dict_get";
    RT_DICT_INSERT(Ptr, Ptr, Ptr, Ptr) -> Ptr = "rt_dict_insert", takes(0);
    RT_DICT_REMOVE(Ptr, Ptr) -> Ptr = "rt_dict_remove", takes(0);
    RT_DICT_MERGE(Ptr, Ptr) -> Ptr = "rt_dict_merge", takes(0);
    RT_DICT_CONTAINS_KEY(Ptr, Ptr) -> I8 = "rt_dict_contains_key";
    RT_DICT_KEYS_ARRAY(Ptr) -> Ptr = "rt_dict_keys_array";
    RT_DICT_VALUES_ARRAY(Ptr) -> Ptr = "rt_dict_values_array";
    RT_SET_NEW(I64, Ptr) -> Ptr = "rt_set_new";
    RT_SET_LEN(Ptr) -> I64 = "rt_set_len";
    RT_SET_CONTAINS(Ptr, Ptr) -> I8 = "rt_set_contains";
    RT_SET_INSERT(Ptr, Ptr, Ptr) -> Ptr = "rt_set_insert", takes(0);
    RT_SET_REMOVE(Ptr, Ptr) -> Ptr = "rt_set_remove", takes(0);
    RT_SET_UNION(Ptr, Ptr) -> Ptr = "rt_set_union", takes(0);
    RT_SET_INTERSECTION(Ptr, Ptr) -> Ptr = "rt_set_intersection";
    RT_SET_SUBTRACTING(Ptr, Ptr) -> Ptr = "rt_set_subtracting", takes(0);
    RT_SET_SYMMETRIC_DIFFERENCE(Ptr, Ptr) -> Ptr = "rt_set_symmetric_difference", takes(0);
    RT_SET_TO_ARRAY(Ptr) -> Ptr = "rt_set_to_array";
    RT_SET_IS_SUBSET(Ptr, Ptr) -> I8 = "rt_set_is_subset";
    RT_SET_IS_DISJOINT(Ptr, Ptr) -> I8 = "rt_set_is_disjoint";
    RT_KEY_HASH_STRING(Ptr, I64, I64) -> I64 = "rt_key_hash_string";
    RT_KEY_EQ_STRING(Ptr, Ptr) -> I8 = "rt_key_eq_string";
    RT_KEY_HASH_U8(Ptr, I64, I64) -> I64 = "rt_key_hash_u8";
    RT_KEY_EQ_U8(Ptr, Ptr) -> I8 = "rt_key_eq_u8";
    RT_KEY_HASH_U32(Ptr, I64, I64) -> I64 = "rt_key_hash_u32";
    RT_KEY_EQ_U32(Ptr, Ptr) -> I8 = "rt_key_eq_u32";
    RT_KEY_HASH_I64(Ptr, I64, I64) -> I64 = "rt_key_hash_i64";
    RT_KEY_EQ_I64(Ptr, Ptr) -> I8 = "rt_key_eq_i64";

    // Sync / Atomics / Mutex / Semaphore / Service / Internal Channel / Par Tasks
    RT_ATOMIC_NEW(I64) -> Ptr = "rt_atomic_new";
    RT_MODULE_ATOMIC(Ptr, I64) -> Ptr = "rt_module_atomic";
    RT_CONSTANT_KEEP(Ptr, Ptr) = "rt_constant_keep", takes(1);
    RT_ATOMIC_READ(Ptr) -> I64 = "rt_atomic_read";
    RT_ATOMIC_STORE(Ptr, I64) = "rt_atomic_store";
    RT_ATOMIC_ADD(Ptr, I64) -> I64 = "rt_atomic_add", names_caller;
    RT_ATOMIC_FETCH_ADD(Ptr, I64) -> I64 = "rt_atomic_fetch_add", names_caller;
    RT_ACTOR_ENTER(Ptr, Ptr, I64) -> I8 = "rt_actor_enter", parks;
    RT_ACTOR_EXIT(Ptr) = "rt_actor_exit";
    RT_ACTOR_INLINE_ENTER() = "rt_actor_inline_enter";
    RT_ACTOR_INLINE_EXIT() = "rt_actor_inline_exit";
    RT_MUTEX_INIT(Ptr) = "rt_mutex_init";
    RT_MUTEX_DESTROY(Ptr) = "rt_mutex_destroy";
    RT_MUTEX_ADDRESS(Ptr) -> Ptr = "rt_mutex_address";
    RT_MUTEX_LOCK(Ptr, Ptr, I64) -> I8 = "rt_mutex_lock", parks, names_caller;
    RT_MUTEX_UNLOCK(Ptr) = "rt_mutex_unlock";
    RT_MUTEX_LOCK_MULTI(Ptr, I64, Ptr, I64) -> I8 = "rt_mutex_lock_multi", parks, names_caller;
    RT_MUTEX_UNLOCK_MULTI(Ptr, I64) = "rt_mutex_unlock_multi";
    RT_SEMAPHORE_NEW(I64) -> Ptr = "rt_semaphore_new", names_caller;
    RT_SEMAPHORE_ACQUIRE(Ptr) -> I8 = "rt_semaphore_acquire", parks;
    RT_SEMAPHORE_ACQUIRE_WITHIN(Ptr, I64) -> I8 = "rt_semaphore_acquire_within", parks;
    RT_SEMAPHORE_TRY_ACQUIRE(Ptr) -> I8 = "rt_semaphore_try_acquire";
    RT_SEMAPHORE_RELEASE(Ptr) = "rt_semaphore_release";
    RT_SERVICE_NEW(I64) -> Ptr = "rt_service_new";
    RT_MODULE_SERVICE(Ptr, I64) -> Ptr = "rt_module_service";
    RT_SERVICE_SERVE_CLOSURE(Ptr, Ptr, Ptr, Ptr, Ptr, I64, Ptr, Ptr, Ptr, Ptr) -> I8 = "rt_service_serve_closure", parks;
    RT_SERVICE_CALL_CLOSURE(Ptr, Ptr, Ptr, Ptr, Ptr, Ptr) -> I8 = "rt_service_call_closure", parks;
    RT_CHANNEL_SEND = "rt_channel_send", parks;
    RT_CHANNEL_RECV = "rt_channel_recv", parks;
    RT_ALLOC_RAW(I64) -> Ptr = "rt_alloc_raw";
    RT_FREE_RAW(Ptr, I64) = "rt_free_raw";
    RT_SCOPE_SPAWN_CLOSURE_VOID(Ptr, Ptr, Ptr) -> I8 = "rt_scope_spawn_closure_void", names_caller;
    RT_PAR_SPAWN_OWNED(Ptr, Ptr, Ptr, Ptr, Ptr, I8) -> Ptr = "rt_par_spawn_owned", names_caller;
    RT_PAR_INLINE_OWNED(Ptr, I8, I64, Ptr) -> Ptr = "rt_par_inline_owned";
    RT_SCOPE_CLAIM_NEXT(Ptr) -> Ptr = "rt_scope_claim_next", names_caller;
    RT_PAR_CLAIM(Ptr) -> Ptr = "rt_par_claim";
    RT_CLAIM_FINISH(Ptr, I8) = "rt_claim_finish";
    RT_SCOPE_SIGNAL_OWNED_ERR(Ptr, I64, Ptr) = "rt_scope_signal_owned_err";
    RT_PAR_JOIN_OWNED(Ptr, Ptr) -> I8 = "rt_par_join_owned", parks;
    RT_TIMEOUT_CALL_THREE_EXIT(I64, Ptr, Ptr, Ptr, Ptr) -> I8 = "rt_timeout_call_three_exit", parks;

    // ARC-managed Files and Sockets (`rt_finch_*`)
    RT_FINCH_LISTENER_BIND(Ptr, Ptr, Ptr) -> I32 = "rt_finch_listener_bind", parks, fails(Io);
    RT_FINCH_LISTENER_ACCEPT(Ptr, Ptr, Ptr) -> I32 = "rt_finch_listener_accept", parks, fails(Io);
    RT_FINCH_UDP_BIND(Ptr, Ptr, Ptr) -> I32 = "rt_finch_udp_bind", parks, fails(Io);
    RT_FINCH_UDP_CONNECT(Ptr, Ptr, Ptr) -> I32 = "rt_finch_udp_connect", parks, fails(Io);
    RT_FINCH_UDP_LOCAL(Ptr, Ptr, Ptr) -> I32 = "rt_finch_udp_local", parks, fails(Io);
    RT_FINCH_UDP_PEER(Ptr, Ptr, Ptr) -> I32 = "rt_finch_udp_peer", parks, fails(Io);
    RT_FINCH_UDP_RECEIVE_MANY(Ptr, I64, Ptr, Ptr) -> I32 = "rt_finch_udp_receive_many", parks, fails(Io);
    RT_FINCH_UDP_SET_BUFFER(Ptr, I64, I64, Ptr, Ptr) -> I32 = "rt_finch_udp_set_buffer", parks, fails(Io);
    RT_FINCH_UDP_BUFFER(Ptr, I64, Ptr, Ptr) -> I32 = "rt_finch_udp_buffer", parks, fails(Io);
    RT_FINCH_UDP_DROPPED(Ptr, Ptr, Ptr) -> I32 = "rt_finch_udp_dropped", parks, fails(Io);
    RT_FINCH_SOCKET_CONNECT(Ptr, Ptr, Ptr) -> I32 = "rt_finch_socket_connect", parks, fails(Io);
    RT_FINCH_SOCKET_PEER_ENDPOINT(Ptr, Ptr, Ptr) -> I32 = "rt_finch_socket_peer_endpoint", parks, fails(Io);
    RT_FINCH_SOCKET_FINISH(Ptr, Ptr, Ptr) -> I32 = "rt_finch_socket_finish", parks, fails(Io);
    RT_FINCH_SOCKET_READ_BYTE(Ptr, Ptr, Ptr) -> I32 = "rt_finch_socket_read_byte", parks, fails(Io);
    RT_FINCH_SOCKET_READ_LINE(Ptr, Ptr, Ptr) -> I32 = "rt_finch_socket_read_line", parks, fails(Io);
    RT_FINCH_FILE_OPEN(Ptr, Ptr, Ptr) -> I32 = "rt_finch_file_open", parks, fails(Io);
    RT_FINCH_FILE_OPEN_READ_ONLY(Ptr, Ptr, Ptr) -> I32 = "rt_finch_file_open_read_only", parks, fails(Io);
    RT_FINCH_FILE_READ_LINE(Ptr, Ptr, Ptr) -> I32 = "rt_finch_file_read_line", parks, fails(Io);
    RT_FINCH_FILE_READ_ALL(Ptr, Ptr, Ptr) -> I32 = "rt_finch_file_read_all", parks, fails(Io);
    RT_FINCH_FILE_READER(Ptr, Ptr, Ptr) -> I32 = "rt_finch_file_reader", parks, fails(Io);
    RT_FINCH_FILE_READER_AT(Ptr, I64, Ptr, Ptr) -> I32 = "rt_finch_file_reader_at", parks, fails(Io);
    RT_FINCH_FILE_SIZE(Ptr, Ptr, Ptr) -> I32 = "rt_finch_file_size", parks, fails(Io);
    RT_FINCH_FILE_FROM_INPUT(I64, Ptr, Ptr) -> I32 = "rt_finch_file_from_input", fails(Io);
    RT_FINCH_FILE_METADATA(Ptr, Ptr, Ptr) -> I32 = "rt_finch_file_metadata", parks, fails(Io);
    RT_FINCH_READER_READ_LINE(Ptr, Ptr, Ptr) -> I32 = "rt_finch_reader_read_line", parks, fails(Io);
    RT_FINCH_SOCKET_CONNECT_HOST(Ptr, I64, I64, Ptr, Ptr) -> I32 = "rt_finch_socket_connect_host", parks, fails(Io);
    RT_FINCH_SOCKET_READ(Ptr, I64, Ptr, Ptr) -> I32 = "rt_finch_socket_read", parks, fails(Io);
    RT_FINCH_UDP_RECEIVE(Ptr, I64, Ptr, Ptr) -> I32 = "rt_finch_udp_receive", parks, fails(Io);
    RT_FINCH_READER_READ_BYTES(Ptr, I64, Ptr, Ptr) -> I32 = "rt_finch_reader_read_bytes", parks, fails(Io);
    RT_FINCH_UDP_SEND_TO(Ptr, Ptr, Ptr, Ptr, Ptr) -> I32 = "rt_finch_udp_send_to", parks, fails(Io);
    RT_FINCH_UDP_SEND(Ptr, Ptr, Ptr, Ptr) -> I32 = "rt_finch_udp_send", parks, fails(Io);
    RT_FINCH_SOCKET_WRITE_ALL(Ptr, Ptr, Ptr, Ptr) -> I32 = "rt_finch_socket_write_all", parks, fails(Io);
    RT_FINCH_SOCKET_WRITE_BYTES(Ptr, Ptr, Ptr, Ptr) -> I32 = "rt_finch_socket_write_bytes", parks, fails(Io);
    RT_FINCH_FILE_WRITE_ALL(Ptr, Ptr, Ptr, Ptr) -> I32 = "rt_finch_file_write_all", parks, fails(Io);
    RT_FINCH_FILE_WRITE_BYTES(Ptr, Ptr, Ptr, Ptr) -> I32 = "rt_finch_file_write_bytes", parks, fails(Io);
    RT_FINCH_LISTENER_LOCAL_PORT(Ptr) -> I64 = "rt_finch_listener_local_port";
    RT_FINCH_LISTENER_LOCAL_ENDPOINT(Ptr, Ptr, Ptr) -> I32 = "rt_finch_listener_local_endpoint", fails(Io);
    RT_FINCH_LISTENER_CLOSE(Ptr) = "rt_finch_listener_close";
    RT_FINCH_UDP_CLOSE(Ptr) = "rt_finch_udp_close";
    RT_FINCH_SOCKET_IS_QUIET(Ptr) -> I8 = "rt_finch_socket_is_quiet";
    RT_FINCH_SOCKET_UNCONFIRMED(Ptr) -> I64 = "rt_finch_socket_unconfirmed";
    RT_FINCH_SOCKET_CLOSE(Ptr) = "rt_finch_socket_close";
    RT_FINCH_SOCKET_RESET(Ptr) = "rt_finch_socket_reset";
    RT_FINCH_FILE_CLOSE(Ptr) = "rt_finch_file_close";

    // Codecs (JSON)
    RT_CODEC_JSON_QUOTE(Ptr) -> Ptr = "rt_codec_json_quote";
    RT_CODEC_ENC_FINISH(Ptr) -> Ptr = "rt_codec_enc_finish";
    RT_CODEC_ENC_NEW(I8, I64) -> Ptr = "rt_codec_enc_new";
    RT_CODEC_ENC_FIELD_END(Ptr) = "rt_codec_enc_field_end";
    RT_CODEC_ENC_LIST_ELEM(Ptr) = "rt_codec_enc_list_elem";
    RT_CODEC_ENC_FREE(Ptr) = "rt_codec_enc_free";
    RT_CODEC_DEC_FREE(Ptr) = "rt_codec_dec_free";
    RT_CODEC_DEC_IS_NULL(Ptr) -> I8 = "rt_codec_dec_is_null";
    RT_CODEC_DEC_PLACE(Ptr, I32) -> I32 = "rt_codec_dec_place";
    RT_CODEC_DEC_PATH(Ptr, I32) -> Ptr = "rt_codec_dec_path";
    RT_CODEC_DEC_UNKNOWN_PATH(Ptr) -> Ptr = "rt_codec_dec_unknown_path";
    RT_CODEC_JSON_DUPLICATE_PATH(Ptr) -> Ptr = "rt_codec_json_duplicate_path";
    RT_CODEC_REC_FIELD_DECODER(Ptr, Ptr) -> Ptr = "rt_codec_rec_field_decoder";
    RT_CODEC_REC_KEYS(Ptr) -> Ptr = "rt_codec_rec_keys";
    RT_CODEC_DEC_LIST_ELEM(Ptr, I64) -> Ptr = "rt_codec_dec_list_elem";
    RT_CODEC_DEC_MAP_KEY(Ptr, I64) -> Ptr = "rt_codec_dec_map_key";
    RT_CODEC_DEC_MAP_VAL(Ptr, I64) -> Ptr = "rt_codec_dec_map_val";
    RT_CODEC_ENC_BEGIN_RECORD(Ptr, Ptr, Ptr) -> I32 = "rt_codec_enc_begin_record", fails(Tag);
    RT_CODEC_ENC_FIELD_KEY(Ptr, Ptr, Ptr) -> I32 = "rt_codec_enc_field_key", fails(Tag);
    RT_CODEC_ENC_STRING(Ptr, Ptr, Ptr) -> I32 = "rt_codec_enc_string", fails(Tag);
    RT_CODEC_ENC_END_RECORD(Ptr, Ptr) -> I32 = "rt_codec_enc_end_record", fails(Tag);
    RT_CODEC_ENC_BEGIN_LIST(Ptr, Ptr) -> I32 = "rt_codec_enc_begin_list", fails(Tag);
    RT_CODEC_ENC_END_LIST(Ptr, Ptr) -> I32 = "rt_codec_enc_end_list", fails(Tag);
    RT_CODEC_ENC_NULL(Ptr, Ptr) -> I32 = "rt_codec_enc_null", fails(Tag);
    RT_CODEC_DEC_CHECK_UNKNOWN(Ptr, Ptr) -> I32 = "rt_codec_dec_check_unknown", fails(UnknownKey);
    RT_CODEC_ENC_INTEGER(Ptr, I64, Ptr) -> I32 = "rt_codec_enc_integer", fails(Tag);
    RT_CODEC_ENC_UNSIGNED(Ptr, I64, Ptr) -> I32 = "rt_codec_enc_unsigned", fails(Tag);
    RT_CODEC_ENC_FLOAT(Ptr, F64, Ptr) -> I32 = "rt_codec_enc_float", fails(Tag);
    RT_CODEC_ENC_BOOLEAN(Ptr, I8, Ptr) -> I32 = "rt_codec_enc_boolean", fails(Tag);
    RT_CODEC_PARSE_JSON(Ptr, I64, Ptr, Ptr) -> I32 = "rt_codec_parse_json", fails(Syntax);
    RT_CODEC_DEC_INTEGER(Ptr, Ptr, Ptr) -> I32 = "rt_codec_dec_integer", fails(Tag);
    RT_CODEC_DEC_UNSIGNED(Ptr, Ptr, Ptr) -> I32 = "rt_codec_dec_unsigned", fails(Tag);
    RT_CODEC_DEC_FLOAT(Ptr, Ptr, Ptr) -> I32 = "rt_codec_dec_float", fails(Tag);
    RT_CODEC_DEC_STRING(Ptr, Ptr, Ptr) -> I32 = "rt_codec_dec_string", fails(Tag);
    RT_CODEC_DEC_BOOLEAN(Ptr, Ptr, Ptr) -> I32 = "rt_codec_dec_boolean", fails(Tag);
    RT_CODEC_DEC_LIST_LEN(Ptr, Ptr, Ptr) -> I32 = "rt_codec_dec_list_len", fails(Tag);
    RT_CODEC_DEC_MAP_LEN(Ptr, Ptr, Ptr) -> I32 = "rt_codec_dec_map_len", fails(Tag);
    RT_CODEC_DEC_RECORD(Ptr, Ptr, Ptr, Ptr) -> I32 = "rt_codec_dec_record", fails(Tag);

    // TBB-inspired parallel engine: pools, streams, worklists, kernels, races
    // (`crate::tbb` documents handle type IDs, thunk ABIs, and `+0`/`+1` rules)
    RT_POOL_NEW(I64) -> Ptr = "rt_pool_new";
    RT_POOL_LIMIT(Ptr) -> I64 = "rt_pool_limit";
    RT_POOL_PUSH_AMBIENT(Ptr) -> Ptr = "rt_pool_push_ambient";
    RT_POOL_POP_AMBIENT(Ptr) = "rt_pool_pop_ambient";
    RT_POOL_ADMIT_SIBLING(Ptr, I8) -> I8 = "rt_pool_admit_sibling", parks;
    RT_POOL_SIBLING_ENTER(Ptr) = "rt_pool_sibling_enter";
    RT_POOL_RELEASE_SIBLING(Ptr) = "rt_pool_release_sibling";
    RT_POOL_ABANDON_SIBLING(Ptr) = "rt_pool_abandon_sibling";
    RT_STREAM_OPEN_CURSOR(Ptr, Ptr) -> Ptr = "rt_stream_open_cursor";
    RT_STREAM_CURSOR_NEXT(Ptr, Ptr, Ptr) -> I8 = "rt_stream_cursor_next", parks;
    RT_STREAM_CURSOR_CLOSE(Ptr) = "rt_stream_cursor_close";
    RT_STREAM_FROM_ARRAY(Ptr, Ptr) -> Ptr = "rt_stream_from_array";
    RT_STREAM_FROM_SET(Ptr, Ptr, Ptr) -> Ptr = "rt_stream_from_set";
    RT_STREAM_FROM_RANGE(I64, I64, I8, I8, I8) -> Ptr = "rt_stream_from_range";
    RT_STREAM_FROM_PULL(Ptr, Ptr, Ptr, Ptr, Ptr, Ptr, Ptr, I64) -> Ptr = "rt_stream_from_pull";
    RT_STREAM_MAP(Ptr, Ptr, Ptr, Ptr, Ptr) -> Ptr = "rt_stream_map";
    RT_STREAM_FILTER(Ptr, Ptr, Ptr, Ptr) -> Ptr = "rt_stream_filter";
    RT_STREAM_CHAIN(Ptr, Ptr, Ptr) -> Ptr = "rt_stream_chain";
    RT_STREAM_ZIP(Ptr, Ptr, Ptr, Ptr, Ptr, I64) -> Ptr = "rt_stream_zip";
    RT_STREAM_BATCHED(Ptr, I64, I64, Ptr, I8) -> Ptr = "rt_stream_batched";
    RT_LISTENER_CONNECTIONS_STREAM(Ptr, Ptr, Ptr) -> Ptr = "rt_listener_connections_stream";
    RT_STREAM_BUFFER(Ptr, I64, Ptr) -> Ptr = "rt_stream_buffer";
    RT_STREAM_LATEST(Ptr, Ptr) -> Ptr = "rt_stream_latest";
    RT_STREAM_MERGE_TWO(Ptr, Ptr, Ptr) -> Ptr = "rt_stream_merge_two";
    RT_STREAM_MERGE_ARRAY(Ptr, Ptr) -> Ptr = "rt_stream_merge_array";
    RT_STREAM_PAR_MAP(Ptr, I64, I64, I8, Ptr, Ptr, Ptr, Ptr) -> Ptr = "rt_stream_par_map";
    RT_STREAM_TO_ARRAY(Ptr, Ptr, I8, Ptr) -> I8 = "rt_stream_to_array", parks;
    RT_STREAM_PAR_EACH(Ptr, I64, Ptr, Ptr, Ptr) -> I8 = "rt_stream_par_each", parks;
    RT_STREAM_PAR_REDUCE(Ptr, I64, Ptr, Ptr, Ptr, Ptr, Ptr, Ptr, Ptr, Ptr, Ptr) -> I8 = "rt_stream_par_reduce", parks;
    RT_STREAM_WORKLIST(Ptr, I64, I64, Ptr, Ptr, Ptr, Ptr, Ptr, Ptr, Ptr) -> Ptr = "rt_stream_worklist";
    RT_FEEDER_PUSH(Ptr, Ptr) -> I8 = "rt_feeder_push", parks, refuses;
    RT_FEEDER_PUSH_ALL(Ptr, Ptr) = "rt_feeder_push_all", parks, refuses;
    RT_FEEDER_CLOSE(Ptr) = "rt_feeder_close";
    RT_ARRAY_PAR_MAP(Ptr, I64, I8, Ptr, Ptr, Ptr, Ptr, I8, Ptr) -> I8 = "rt_array_par_map", parks;
    RT_ARRAY_PAR_EACH(Ptr, I64, Ptr, Ptr, Ptr) -> I8 = "rt_array_par_each", parks;
    RT_ARRAY_PAR_REDUCE(Ptr, I64, Ptr, Ptr, Ptr, Ptr, Ptr, Ptr, Ptr, Ptr, Ptr) -> I8 = "rt_array_par_reduce", parks;
    RT_TASKS_PAR_RACE(Ptr, Ptr, Ptr, Ptr, Ptr, Ptr) -> I8 = "rt_tasks_par_race", parks;
    RT_CANCELLATION_NEW() -> Ptr = "rt_cancellation_new";
    RT_CANCELLATION_CANCEL(Ptr) = "rt_cancellation_cancel";
    RT_CANCELLATION_IS_CANCELLED(Ptr) -> I8 = "rt_cancellation_is_cancelled";
    RT_TASKS_WITH_CANCELLATION_RUN(Ptr, Ptr, Ptr) -> I8 = "rt_tasks_with_cancellation_run", parks;
}

runtime_symbols! {
    /// Operations that MIR writes as runtime calls and codegen expands into
    /// calls of other rows. A program imports none of them and a runtime
    /// archive need not export them.
    INLINE_RUNTIME_SYMBOLS, inline;

    /// A child task, with or without a result.
    RT_SCOPE_SPAWN = "rt_scope_spawn", parks;
    /// Claim a child and wait for its result.
    RT_TASK_JOIN = "rt_task_join", parks;
    /// A body with a deadline and its three exits.
    RT_SCOPE_WITH_TIMEOUT = "rt_scope_with_timeout", parks;
    /// Start a service from its factory closure.
    RT_SERVICE_SERVE = "rt_service_serve", parks;
    /// Run a closure on the state of a service.
    RT_SERVICE_CALL = "rt_service_call", parks;
    /// Codegen expands this into a read of the boxed error.
    RT_UNPACK_PAR_ERR = "rt_unpack_par_err";
    /// Codegen passes the two halves of the closure to
    /// [`RT_TEST_AFTERWARDS_CLOSURE`].
    RT_TEST_AFTERWARDS = "rt_test_afterwards";
}

/// Private file in which a test program records what became of its case. The
/// format is in [`crate::test_case`].
pub const TEST_CASE_PROGRESS_ENV: &str = "FINCH_INTERNAL_TEST_CASE_PROGRESS";
/// The number of the case that a test program runs, from one on. Without it the
/// program runs all of them.
pub const TEST_CASE_INDEX_ENV: &str = "FINCH_INTERNAL_TEST_CASE_INDEX";
/// The file with the [`crate::draws::Plan`] of a test that draws values. Without
/// it the program makes all tries with the usual seed.
pub const TEST_DRAWS_ENV: &str = "FINCH_INTERNAL_TEST_DRAWS";

/// The declaration of a runtime function or inline pseudo-operation.
pub fn lookup_runtime_symbol(name: &str) -> Option<&'static RuntimeSymbol> {
    exported(name).or_else(|| inline(name))
}

/// Does codegen expand this operation in place of importing a function?
pub fn is_inline(name: &str) -> bool {
    inline(name).is_some()
}

/// Does the claim on this argument pass to the runtime?
pub fn takes_argument(name: &str, index: usize) -> bool {
    lookup_runtime_symbol(name).is_some_and(|symbol| symbol.takes == Some(index))
}

/// The runtime descriptor of a string, which the text literals of a program
/// name in their header.
pub const STRING_DESCRIPTOR: &str = "rt_string_type_desc";

/// Does this call edit or release the collection or string in argument 0?
pub fn consumes_first_argument(name: &str) -> bool {
    takes_argument(name, 0)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn all_runtime_symbols_are_unique_and_well_formed() {
        let mut seen = HashSet::new();
        for sym in ALL_RUNTIME_SYMBOLS.iter().chain(INLINE_RUNTIME_SYMBOLS) {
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
        assert!(lookup_runtime_symbol("rt_file_open").is_none());
    }

    /// An inline operation is found by name, is never in the list a runtime
    /// archive has to export and has no C signature. Every exported function
    /// but the two of the channel has one.
    #[test]
    fn inline_operations_are_apart_from_the_exported_functions() {
        let inline = [
            RT_SCOPE_SPAWN,
            RT_TASK_JOIN,
            RT_SCOPE_WITH_TIMEOUT,
            RT_SERVICE_SERVE,
            RT_SERVICE_CALL,
            RT_UNPACK_PAR_ERR,
            RT_TEST_AFTERWARDS,
        ];
        let listed: Vec<_> = INLINE_RUNTIME_SYMBOLS.iter().map(|sym| sym.name).collect();
        assert_eq!(listed, inline);
        for sym in INLINE_RUNTIME_SYMBOLS {
            assert!(is_inline(sym.name), "{}", sym.name);
            assert!(sym.signature.is_none(), "{}", sym.name);
            assert!(lookup_runtime_symbol(sym.name).is_some(), "{}", sym.name);
            // The read of an error and the note of a cleanup action never wait.
            let waits = ![RT_UNPACK_PAR_ERR, RT_TEST_AFTERWARDS].contains(&sym.name);
            assert_eq!(sym.parks, waits, "{}", sym.name);
        }
        let unsigned: Vec<_> = ALL_RUNTIME_SYMBOLS
            .iter()
            .filter(|sym| sym.signature.is_none())
            .map(|sym| sym.name)
            .collect();
        assert_eq!(unsigned, [RT_CHANNEL_SEND, RT_CHANNEL_RECV]);
        for sym in ALL_RUNTIME_SYMBOLS {
            assert!(!is_inline(sym.name), "{}", sym.name);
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
            RT_STACK_STOPS,
            RT_STACK_CALL,
            RT_POLL_WORD,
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
            RT_KEY_HASH_STRING,
            RT_KEY_EQ_STRING,
            RT_FINCH_FILE_OPEN,
            RT_CODEC_PARSE_JSON,
        ];
        for name in required {
            assert!(
                lookup_runtime_symbol(name).is_some(),
                "missing required runtime symbol `{name}`"
            );
        }

        // Exit-action invariants: unlock/release/mask helpers must not park.
        assert!(!lookup_runtime_symbol(RT_MUTEX_UNLOCK).unwrap().parks);
        assert!(!lookup_runtime_symbol(RT_SEMAPHORE_RELEASE).unwrap().parks);
        assert!(!lookup_runtime_symbol(RT_SCOPED_MASK_SET).unwrap().parks);
        assert!(!lookup_runtime_symbol(RT_KEY_CALLBACK_SET).unwrap().parks);
        assert!(!lookup_runtime_symbol(RT_RC_DEC).unwrap().parks);

        // Blocking/parking invariants: join, drain, mutex lock, socket read may park.
        assert!(lookup_runtime_symbol(RT_TASK_JOIN).unwrap().parks);
        assert!(lookup_runtime_symbol(RT_SCOPE_DRAIN).unwrap().parks);
        assert!(lookup_runtime_symbol(RT_MUTEX_LOCK).unwrap().parks);
        assert!(lookup_runtime_symbol(RT_FINCH_SOCKET_READ).unwrap().parks);
    }
}
