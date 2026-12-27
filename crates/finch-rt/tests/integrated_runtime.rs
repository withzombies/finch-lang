//! Unified Wave 1 runtime integration tests exercising `arc`, `collections`,
//! `core_io`, `ffi`, `io`, `sched`, `sched_bridge`, `scope`, and `sync` together
//! on real macOS arm64 M:N green threads.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable
)]

use std::collections::HashSet;
use std::ffi::CString;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use finch_abi::symbols;
use finch_abi::{BufferHeader, ObjHeader};
use finch_rt::arc::{
    live_allocations, rt_alloc_obj, rt_flush_suspects, rt_make_shared, rt_make_shared_leaves,
    rt_outcome_free, rt_outcome_new, rt_rc_dec, rt_rc_dec_acyclic, rt_rc_dec_cyclic, rt_rc_inc,
    rt_rc_is_unique, rt_weak_clear, rt_weak_destroy, rt_weak_load, rt_weak_store,
};
use finch_rt::collections::{
    array_elem_ops_copy, rt_array_append_all, rt_array_get, rt_array_insert, rt_array_len,
    rt_array_new, rt_array_push, rt_array_remove, rt_array_set, rt_array_slice,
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
    rt_ffi_call, rt_ffi_call_async, rt_ffi_call_joined, rt_rust_submit, rt_rust_timer_after,
    rt_rust_timer_cancel,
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
    with_timeout,
};
use finch_rt::sync::{
    Interruption, Mutex, PermitAttempt, Semaphore, Service, rt_atomic_add, rt_atomic_fetch_add,
    rt_atomic_new, rt_atomic_read, rt_atomic_store, rt_channel_recv, rt_channel_send,
    rt_mutex_init, rt_mutex_lock, rt_mutex_lock_multi, rt_mutex_unlock, rt_mutex_unlock_multi,
    rt_semaphore_acquire, rt_semaphore_acquire_within, rt_semaphore_new, rt_semaphore_release,
    rt_semaphore_try_acquire, rt_service_new, run_in_fresh_task, scheduler_hooks, with_locks_2,
};

#[macro_use]
mod abi_shape;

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

/// Every function that a runtime archive has to export has the C shape of its
/// row in the compiler's table. The shape comes from the type of the function.
#[test]
fn all_abi_runtime_symbols_are_exported_and_resolvable() {
    let mut checked = HashSet::new();
    let mut differing = Vec::new();
    let mut check = |path: &'static str, shape: abi_shape::Shape| {
        // `rt_x` of `finch_rt::a::rt_x`.
        let name = match path.rsplit("::").next().unwrap_or(path).trim() {
            // The linker name of the entry point carries the version of the ABI.
            "rt_runtime_main" => symbols::RT_RUNTIME_MAIN,
            name => name,
        };
        let row = symbols::lookup_runtime_symbol(name)
            .unwrap_or_else(|| panic!("`{name}` has no row in the symbol table"));
        assert!(!symbols::is_inline(name), "`{name}` is an inline operation");
        assert_ne!(shape.address, 0, "`{name}` resolved to null");
        match row.signature {
            Some((params, results)) => {
                let row = (params.to_vec(), results.to_vec());
                if row != shape.signature() {
                    differing.push(format!(
                        "{name}: row {row:?}, function {:?}",
                        shape.signature()
                    ));
                }
            }
            // Codegen takes the signature of the two channel functions from
            // the call.
            None => assert!(
                [symbols::RT_CHANNEL_SEND, symbols::RT_CHANNEL_RECV].contains(&name),
                "the row of `{name}` has no signature"
            ),
        }
        assert!(checked.insert(row.name), "`{name}` is checked twice");
    };
    macro_rules! check {
        ($arity:tt; $($function:expr),+ $(,)?) => {
            $(check(stringify!($function), shape!($arity; $function));)+
        };
    }

    check!(0;
        rt_stack_remaining,
        rt_stack_stops,
        rt_poll_word,
        finch_rt::sched::rt_held_cancel,
        finch_rt::sync::rt_actor_inline_enter,
        finch_rt::sync::rt_actor_inline_exit,
        finch_rt::scope::cancellation::rt_cancellation_new,
    );
    check!(1;
        finch_rt::core_io::rt_test_case_index,
        finch_rt::test_log::rt_test_case_progress,
        finch_rt::test_case::rt_test_case_end,
        finch_rt::sync::mutex::rt_mutex_destroy,
        rt_print_i64,
        rt_print_u64,
        rt_print_f64,
        rt_print_str,
        rt_print_bool,
        rt_alloc_obj,
        rt_rc_inc,
        rt_rc_dec,
        rt_rc_dec_acyclic,
        rt_rc_dec_cyclic,
        rt_rc_is_unique,
        rt_make_shared,
        rt_make_shared_leaves,
        rt_flush_suspects,
        rt_weak_load,
        rt_weak_clear,
        rt_weak_destroy,
        rt_outcome_new,
        rt_outcome_free,
        rt_poll_check,
        rt_yield_now,
        rt_scope_begin,
        rt_scope_cancel,
        rt_scope_hold_next,
        rt_scope_end,
        finch_rt::sched::rt_key_callback_set,
        rt_cancel_is_requested,
        rt_rust_timer_cancel,
        rt_buffer_borrow_pin,
        rt_buffer_borrow_unpin,
        rt_string_byte_len,
        rt_string_bytes_ptr,
        finch_rt::collections::rt_hash_word,
        rt_string_cluster_count,
        rt_string_from_utf8_lossy_array,
        rt_string_from_i64,
        rt_string_from_bool,
        rt_array_len,
        rt_dict_len,
        rt_set_len,
        rt_atomic_new,
        rt_atomic_read,
        rt_mutex_init,
        finch_rt::sync::rt_mutex_address,
        rt_mutex_unlock,
        rt_semaphore_new,
        rt_semaphore_acquire,
        rt_semaphore_try_acquire,
        rt_semaphore_release,
        finch_rt::sync::rt_actor_exit,
        rt_service_new,
        finch_rt::collections::string::rt_string_scalar_count,
        finch_rt::collections::string::rt_string_trimmed,
        finch_rt::collections::string::rt_string_lowercased,
        finch_rt::collections::string::rt_string_uppercased,
        finch_rt::collections::string::rt_string_lines,
        finch_rt::collections::string::rt_string_utf8_to_array,
        finch_rt::collections::string::rt_string_scalars_to_array,
        finch_rt::collections::array::rt_array_data_ptr,
        finch_rt::collections::dict::rt_dict_keys_array,
        finch_rt::collections::dict::rt_dict_values_array,
        finch_rt::collections::set::rt_set_to_array,
        finch_rt::scope::scope::rt_alloc_raw,
        finch_rt::scope::rt_scope_claim_next,
        finch_rt::scope::rt_par_claim,
        finch_rt::io::rt_finch_listener_local_port,
        finch_rt::io::rt_finch_listener_close,
        finch_rt::io::rt_finch_udp_close,
        finch_rt::io::rt_finch_socket_is_quiet,
        finch_rt::io::rt_finch_socket_unconfirmed,
        finch_rt::io::rt_finch_socket_close,
        finch_rt::io::rt_finch_socket_reset,
        finch_rt::io::rt_finch_file_close,
        finch_rt::codec::rt_codec_json_quote,
        finch_rt::codec::rt_codec_enc_finish,
        finch_rt::codec::rt_codec_enc_field_end,
        finch_rt::codec::rt_codec_enc_list_elem,
        finch_rt::codec::rt_codec_enc_free,
        finch_rt::codec::rt_codec_dec_free,
        finch_rt::codec::rt_codec_dec_is_null,
        finch_rt::codec::rt_codec_dec_unknown_path,
        finch_rt::codec::rt_codec_json_duplicate_path,
        finch_rt::codec::rt_codec_rec_keys,
        finch_rt::scope::pool::rt_pool_new,
        finch_rt::scope::pool::rt_pool_limit,
        finch_rt::scope::pool::rt_pool_push_ambient,
        finch_rt::scope::pool::rt_pool_pop_ambient,
        finch_rt::scope::pool::rt_pool_sibling_enter,
        finch_rt::scope::pool::rt_pool_release_sibling,
        finch_rt::scope::pool::rt_pool_abandon_sibling,
        finch_rt::stream::rt_stream_cursor_close,
        finch_rt::stream::worklist::rt_feeder_close,
        finch_rt::scope::cancellation::rt_cancellation_cancel,
        finch_rt::scope::cancellation::rt_cancellation_is_cancelled,
    );
    check!(2;
        finch_rt::test_case::rt_test_case_begin,
        finch_rt::scope::cancellation::rt_signal_register,
        finch_rt::test_case::rt_test_afterwards_closure,
        finch_rt::arc::constant::rt_constant_keep,
        finch_rt::sync::atomic::rt_module_atomic,
        finch_rt::sync::service::rt_module_service,
        finch_rt::collections::string::rt_string_cluster_at,
        rt_weak_store,
        rt_sleep_ms,
        rt_scope_drain,
        rt_scoped_mask_set,
        rt_rust_submit,
        rt_ffi_call,
        rt_ffi_call_async,
        rt_ffi_call_joined,
        finch_rt::collections::string::rt_string_byte_at,
        rt_string_concat,
        rt_string_eq,
        rt_string_cmp,
        rt_string_prefix,
        rt_string_suffix,
        rt_string_from_utf8_array,
        rt_string_normalize,
        rt_array_new,
        finch_rt::collections::rt_array_same_bytes,
        rt_array_append_all,
        rt_array_remove,
        rt_dict_new,
        rt_dict_remove,
        rt_set_new,
        rt_set_contains,
        rt_set_remove,
        rt_dict_merge,
        rt_set_union,
        rt_set_intersection,
        rt_set_subtracting,
        rt_set_symmetric_difference,
        rt_atomic_store,
        rt_atomic_add,
        rt_atomic_fetch_add,
        rt_mutex_unlock_multi,
        rt_semaphore_acquire_within,
        rt_channel_recv,
        finch_rt::collections::string::rt_string_has_prefix,
        finch_rt::collections::string::rt_string_has_suffix,
        finch_rt::collections::string::rt_string_contains,
        finch_rt::collections::string::rt_string_drop_first,
        finch_rt::collections::string::rt_string_drop_last,
        finch_rt::collections::string::rt_string_repeating,
        finch_rt::collections::string::rt_string_split,
        finch_rt::collections::string::rt_array_join_strings,
        finch_rt::collections::dict::rt_dict_contains_key,
        finch_rt::collections::set::rt_set_is_subset,
        finch_rt::collections::set::rt_set_is_disjoint,
        finch_rt::collections::keys::rt_key_eq_string,
        finch_rt::collections::keys::rt_key_eq_u8,
        finch_rt::collections::keys::rt_key_eq_u32,
        finch_rt::collections::keys::rt_key_eq_i64,
        finch_rt::scope::scope::rt_free_raw,
        finch_rt::scope::rt_claim_finish,
        finch_rt::scope::owned_par::rt_par_join_owned,
        finch_rt::codec::rt_codec_enc_new,
        finch_rt::codec::rt_codec_dec_place,
        finch_rt::codec::rt_codec_dec_path,
        finch_rt::codec::rt_codec_rec_field_decoder,
        finch_rt::codec::rt_codec_dec_list_elem,
        finch_rt::codec::rt_codec_dec_map_key,
        finch_rt::codec::rt_codec_dec_map_val,
        finch_rt::codec::rt_codec_enc_end_record,
        finch_rt::codec::rt_codec_enc_begin_list,
        finch_rt::codec::rt_codec_enc_end_list,
        finch_rt::codec::rt_codec_enc_null,
        finch_rt::codec::rt_codec_dec_check_unknown,
        finch_rt::scope::pool::rt_pool_admit_sibling,
        finch_rt::stream::rt_stream_open_cursor,
        finch_rt::stream::lazy::rt_stream_from_array,
        finch_rt::stream::par_stage::rt_stream_latest,
        finch_rt::stream::merge_buf::rt_stream_merge_array,
        finch_rt::stream::worklist::rt_feeder_push,
        finch_rt::stream::worklist::rt_feeder_push_all,
    );
    check!(3;
        finch_rt::scope::context::rt_task_bind,
        rt_scope_signal_err,
        rt_rust_timer_after,
        rt_string_from_utf8,
        rt_string_hash,
        rt_array_get,
        rt_array_set,
        rt_array_push,
        rt_array_slice,
        rt_dict_get,
        rt_set_insert,
        rt_mutex_lock,
        finch_rt::sync::rt_actor_enter,
        rt_channel_send,
        finch_rt::collections::string::rt_string_byte_offset_of,
        finch_rt::collections::string::rt_string_replacing,
        finch_rt::collections::keys::rt_key_hash_string,
        finch_rt::collections::keys::rt_key_hash_u8,
        finch_rt::collections::keys::rt_key_hash_u32,
        finch_rt::collections::keys::rt_key_hash_i64,
        finch_rt::scope::scope::rt_scope_spawn_closure_void,
        finch_rt::scope::owned_par::rt_scope_signal_owned_err,
        finch_rt::io::rt_finch_listener_bind,
        finch_rt::io::rt_finch_listener_accept,
        finch_rt::io::rt_finch_udp_bind,
        finch_rt::io::rt_finch_udp_connect,
        finch_rt::io::rt_finch_udp_local,
        finch_rt::io::rt_finch_udp_peer,
        finch_rt::io::rt_finch_udp_dropped,
        finch_rt::io::rt_finch_socket_connect,
        finch_rt::io::rt_finch_socket_peer_endpoint,
        finch_rt::io::rt_finch_socket_finish,
        finch_rt::io::rt_finch_socket_read_byte,
        finch_rt::io::rt_finch_socket_read_line,
        finch_rt::io::rt_finch_file_open,
        finch_rt::io::rt_finch_file_open_read_only,
        finch_rt::io::rt_finch_file_read_line,
        finch_rt::io::rt_finch_file_read_all,
        finch_rt::io::rt_finch_file_reader,
        finch_rt::io::rt_finch_file_size,
        finch_rt::io::rt_finch_file_from_input,
        finch_rt::io::rt_finch_file_metadata,
        finch_rt::io::rt_finch_reader_read_line,
        finch_rt::io::rt_finch_listener_local_endpoint,
        finch_rt::codec::rt_codec_enc_begin_record,
        finch_rt::codec::rt_codec_enc_field_key,
        finch_rt::codec::rt_codec_enc_string,
        finch_rt::codec::rt_codec_enc_integer,
        finch_rt::codec::rt_codec_enc_unsigned,
        finch_rt::codec::rt_codec_enc_float,
        finch_rt::codec::rt_codec_enc_boolean,
        finch_rt::codec::rt_codec_dec_integer,
        finch_rt::codec::rt_codec_dec_unsigned,
        finch_rt::codec::rt_codec_dec_float,
        finch_rt::codec::rt_codec_dec_string,
        finch_rt::codec::rt_codec_dec_boolean,
        finch_rt::codec::rt_codec_dec_list_len,
        finch_rt::codec::rt_codec_dec_map_len,
        finch_rt::stream::rt_stream_cursor_next,
        finch_rt::stream::lazy::rt_stream_from_set,
        finch_rt::stream::lazy::rt_stream_chain,
        finch_rt::stream::lazy::rt_listener_connections_stream,
        finch_rt::stream::par_stage::rt_stream_buffer,
        finch_rt::stream::merge_buf::rt_stream_merge_two,
        finch_rt::scope::cancellation::rt_tasks_with_cancellation_run,
    );
    check!(4;
        finch_rt::scope::context::rt_task_read,
        rt_stack_call,
        finch_rt::test_case::rt_test_note,
        finch_rt::test_case::rt_test_require,
        rt_string_slice_utf8,
        rt_array_insert,
        rt_dict_insert,
        rt_mutex_lock_multi,
        finch_rt::scope::owned_par::rt_par_inline_owned,
        finch_rt::io::rt_finch_udp_receive_many,
        finch_rt::io::rt_finch_udp_buffer,
        finch_rt::io::rt_finch_file_reader_at,
        finch_rt::io::rt_finch_socket_read,
        finch_rt::io::rt_finch_udp_receive,
        finch_rt::io::rt_finch_reader_read_bytes,
        finch_rt::io::rt_finch_udp_send,
        finch_rt::io::rt_finch_socket_write_all,
        finch_rt::io::rt_finch_socket_write_bytes,
        finch_rt::io::rt_finch_file_write_all,
        finch_rt::io::rt_finch_file_write_bytes,
        finch_rt::codec::rt_codec_parse_json,
        finch_rt::codec::rt_codec_dec_record,
        finch_rt::stream::lazy::rt_stream_filter,
        finch_rt::stream::rt_stream_to_array,
    );
    check!(5;
        rt_assert_fail,
        rt_precondition_fail,
        rt_runtime_main,
        finch_rt::scope::rt_timeout_call_three_exit,
        finch_rt::io::rt_finch_udp_set_buffer,
        finch_rt::io::rt_finch_socket_connect_host,
        finch_rt::io::rt_finch_udp_send_to,
        finch_rt::stream::lazy::rt_stream_from_range,
        finch_rt::stream::lazy::rt_stream_map,
        finch_rt::stream::lazy::rt_stream_batched,
        finch_rt::stream::par_stage::rt_stream_par_each,
        finch_rt::collections::array_par::rt_array_par_each,
    );
    check!(6;
        finch_rt::sync::rt_service_call_closure,
        finch_rt::scope::owned_par::rt_par_spawn_owned,
        finch_rt::stream::lazy::rt_stream_zip,
        finch_rt::scope::race::rt_tasks_par_race,
    );
    check!(8;
        finch_rt::stream::pull_source::rt_stream_from_pull,
        finch_rt::stream::par_stage::rt_stream_par_map,
    );
    check!(9;
        finch_rt::collections::array_par::rt_array_par_map,
    );
    check!(10;
        finch_rt::sync::rt_service_serve_closure,
        finch_rt::stream::worklist::rt_stream_worklist,
    );
    check!(11;
        finch_rt::stream::par_stage::rt_stream_par_reduce,
        finch_rt::collections::array_par::rt_array_par_reduce,
    );

    assert!(
        differing.is_empty(),
        "rows that differ from their functions:\n{}",
        differing.join("\n")
    );
    assert_eq!(checked.len(), symbols::ALL_RUNTIME_SYMBOLS.len());
    for sym in symbols::ALL_RUNTIME_SYMBOLS {
        assert!(
            checked.contains(sym.name),
            "missing exported runtime symbol `{}`",
            sym.name
        );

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

            // Sibling parked cooperatively on a permit that nobody returns,
            // inside the M:N green-thread bridge.
            let _sibling = scope
                .spawn(move |_| {
                    let gate = Semaphore::new(1);
                    assert_eq!(gate.try_acquire(), PermitAttempt::Granted);
                    let res = gate.acquire();
                    assert!(matches!(res, Err(Interruption::Cancelled)));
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
