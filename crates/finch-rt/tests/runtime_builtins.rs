//! Check the *actual* linker name and Rust C signature of each runtime
//! declaration. Keep this list independent of the compiler's ABI table.
//! A changed Rust argument type is a compilation error, a renamed symbol a
//! link error, and a missing entry or a compiler width mismatch a test failure.

#![cfg(all(feature = "batteries", not(miri)))]

use std::collections::HashSet;

use finch_abi::ObjHeader;
use finch_abi::builtins::{ALL, BuiltinId, Lowering, Scalar};
use finch_rt::sched::{rt_keep_begin, rt_keep_end};
use finch_rt::{batteries::*, batteries_sys::*};

type Borrow = *const ObjHeader;
type Owned = *mut ObjHeader;
type BufferOut = *mut Owned;
type IntOut = *mut i64;
type WordOut = *mut u64;
type FloatOut = *mut f64;
type FlagOut = *mut u8;
type Files = *const u8;
type Void = ();

macro_rules! scalar {
    (u8) => {
        Scalar::I8
    };
    (i64) => {
        Scalar::I64
    };
    (u64) => {
        Scalar::I64
    };
    (f64) => {
        Scalar::F64
    };
    // Finch passes the address of packed files as an `Int`.
    (Files) => {
        Scalar::I64
    };
    ($handle:ident) => {
        Scalar::Pointer
    };
}

macro_rules! returns {
    (Void) => {
        vec![]
    };
    ($result:ident) => {
        vec![scalar!($result)]
    };
}

#[test]
fn every_native_builtin_links_with_its_declared_c_signature() {
    use finch_rt::collections::copies::rt_copied_items;
    use finch_rt::io::address::*;
    use finch_rt::io::resolver::*;
    use finch_rt::scope::signals::rt_signal_unregister;
    use finch_rt::scope::{
        context::{
            rt_task_cores, rt_task_finish_set, rt_task_key, rt_task_nested_update, rt_task_pop,
        },
        deadline::rt_task_remaining_ms,
    };
    use finch_rt::test_case::{rt_test_comparison, rt_test_fail, rt_test_skip};
    use finch_rt::test_draws::calls::{
        rt_draw_bytes, rt_draw_float, rt_draw_int, rt_draw_more, rt_draw_show, rt_draw_shown,
        rt_draw_text,
    };
    let mut checked = HashSet::new();
    macro_rules! check {
        (($($arg:ident),*) -> $result:ident, $name:ident) => {{
            // SAFETY: This declares the C export for address comparison only.
            // No symbol is invoked through a prototype supplied by the test.
            unsafe extern "C" {
                #[link_name = stringify!($name)]
                fn linked($(_: $arg),*) -> $result;
            }
            let actual: unsafe extern "C" fn($($arg),*) -> $result = $name;
            let id = BuiltinId::$name;
            assert!(checked.insert(id), "duplicate {id:?}");
            assert_eq!(actual as *const (), linked as *const (), "{id:?}");
            let entry = id.declaration();
            assert_eq!(entry.symbol, stringify!($name));
            assert_eq!(entry.lowering, Lowering::Runtime);
            assert_eq!(entry.signature(), (vec![$(scalar!($arg)),*], returns!($result)), "{id:?}");
        }};
    }
    macro_rules! verify {
        ($params:tt -> $result:ident; $($name:ident),+ $(,)?) => {
            $(check!($params -> $result, $name);)+
        };
    }

    verify!((i64, i64, Borrow, i64, i64) -> Owned; rt_format_int);
    verify!((u8) -> i64; rt_task_finish_set, rt_term_detect);
    verify!((Borrow, u8) -> u8; rt_term_write);
    verify!((Borrow) -> Owned; rt_term_escape, rt_term_boundaries);
    verify!((Borrow, u8) -> i64; rt_term_columns);
    verify!((Borrow, i64, u8) -> i64; rt_term_prefix);
    verify!((i64, i64, i64, u8) -> i64; rt_term_nearest);
    verify!((i64) -> i64; rt_term_basic, rt_time_below_zero);
    verify!((Borrow, Borrow, i64, i64, u8) -> i64; rt_text_find);
    verify!((Borrow, Borrow) -> i64; rt_text_count_occurrences);
    verify!((Borrow, Borrow, i64) -> i64; rt_bytes_find);
    verify!((Borrow, i64) -> Owned; rt_text_previous_cluster);
    verify!((Borrow) -> u8; rt_text_valid_utf8);
    verify!((Borrow, FloatOut) -> u8; rt_text_parse_float64);
    verify!((Borrow, u8) -> Owned; rt_hex_encode);
    verify!((Borrow, BufferOut, IntOut) -> Void; rt_hex_decode);
    verify!(() -> i64; rt_keep_begin, rt_keep_end);
    verify!(() -> i64; rt_task_cores, rt_task_key, rt_task_nested_update, rt_task_remaining_ms, rt_copied_items);
    verify!((i64) -> u8; rt_signal_unregister, rt_task_pop, rt_text_valid_scalar);
    verify!((Borrow, i64, u8, u8, BufferOut, IntOut, IntOut, IntOut) -> Void; rt_text_decode);
    verify!((Borrow, BufferOut, IntOut, IntOut, IntOut) -> Void; rt_text_decode_utf16, rt_text_decode_utf32);
    verify!((Borrow, i64, BufferOut, IntOut, IntOut) -> Void; rt_text_encode);
    verify!((Borrow) -> Owned; rt_text_from_scalars, rt_text_utf16_units);
    verify!((Borrow, Borrow, Borrow, Borrow, u8) -> Owned; rt_test_comparison);
    verify!((i64, i64, u8) -> i64; rt_draw_int);
    verify!((f64, f64, u8) -> f64; rt_draw_float);
    verify!((i64) -> Owned; rt_draw_text, rt_draw_bytes);
    verify!((i64, i64) -> u8; rt_draw_more);
    verify!(() -> i64; rt_draw_shown);
    verify!((i64, Borrow) -> i64; rt_draw_show);
    verify!((Borrow) -> i64; rt_test_fail, rt_test_skip, rt_text_utf16_count);
    verify!((f64, i64, Borrow, i64, i64) -> Owned; rt_format_float);
    verify!((Borrow, i64, Borrow, i64, i64) -> Owned; rt_format_text);
    verify!((Borrow) -> Owned;
        rt_fs_read_bytes,
        rt_fs_output_create_new, rt_fs_output_truncate, rt_fs_output_append, rt_fs_output_replace,
        rt_fs_open_root, rt_fs_walk_dir, rt_fs_disk_usage,
        rt_fs_read_link,
        rt_fs_canonicalize,
        rt_fs_list_dir,
        rt_fs_create_dir,
        rt_fs_create_dir_all,
        rt_fs_remove_file,
        rt_fs_remove_dir,
        rt_fs_remove_dir_all,
        rt_fs_metadata,
        rt_fs_symlink_metadata,
        rt_datetime_read_tzif,
        rt_process_env_var,
        rt_process_which,
        rt_crypto_ed25519_pubkey,
        rt_crypto_x25519_pubkey,
        rt_tls_self_signed_cert,
        rt_process_run,
        rt_process_stream,
        rt_process_spawn,
    );
    verify!((Borrow, Borrow) -> Owned;
        rt_fs_rename,
        rt_fs_copy_file,
        rt_fs_symlink,
        rt_fs_write_bytes,
        rt_fs_append_bytes,
        rt_fs_write_atomic,
        rt_fs_create_file,
        rt_fs_create_temp_dir,
        rt_crypto_ed25519_sign,
        rt_crypto_x25519_dh,
        rt_tls_client_new,
        rt_bignum_add,
        rt_bignum_mul,
        rt_bignum_gcd,
        rt_bignum_lcm,
    );
    verify!((Borrow, i64) -> Owned;
        rt_fs_set_permissions,
        rt_regex_validate,
        rt_watch_poll, rt_watch_open,
        rt_sqlite_open,
        rt_bignum_format_radix,
    );
    verify!(() -> Owned;
        rt_fs_system_temp_dir,
        rt_datetime_system_tz,
        rt_process_host_info,
        rt_process_env_map,
        rt_process_args,
        rt_datetime_now_utc,
    );
    verify!((Borrow, Borrow, Borrow) -> Owned;
        rt_fs_create_temp_file,
        rt_http_exchange,
        rt_tls_server_new,
    );
    verify!((Borrow) -> i64; rt_fs_dispose_file, rt_fs_dispose_dir_all, rt_bignum_bit_len);
    verify!(() -> i64; rt_sha256_writer, rt_gzip_encoder, rt_gzip_decoder, rt_zip_inflate_new, rt_zip_deflate_new);
    verify!((i64, Borrow) -> i64; rt_sha256_update, rt_gzip_feed, rt_zip_inflate_feed);
    verify!((i64) -> i64; rt_codec_abandon, rt_sqlite_dispose, rt_sqlite_in_transaction, rt_sqlite_rollback, rt_tls_dispose);
    verify!((i64) -> Owned; rt_sha256_finish, rt_gzip_finish, rt_zip_deflate_finish);
    verify!((i64, i64) -> Owned; rt_gzip_read, rt_zip_inflate_read);
    verify!((i64, Borrow) -> Owned;
        rt_gzip_write,
        rt_zip_deflate_write,
        rt_process_write_stdin,
        rt_tls_write_plaintext,
        rt_hash_digest,
    );
    verify!((i64, Borrow, i64) -> Owned; rt_tls_feed_ciphertext);
    verify!((i64) -> Owned;
        rt_process_close_stdin,
        rt_process_read_stdout_line,
        rt_process_read_stderr_line,
        rt_process_try_wait,
        rt_process_next_chunk, rt_process_finish_child,
        rt_process_wait,
        rt_process_request_terminate,
        rt_process_kill,
        rt_tls_send_close_notify,
        rt_tls_session_info,
        rt_tls_server_end_point,
        rt_crypto_random_bytes,
        rt_sqlite_close,
        rt_tls_free,
    );
    verify!((i64, i64) -> Owned;
        rt_process_read_stdout,
        rt_process_read_stderr,
        rt_process_wait_timeout,
    );
    verify!((i64, i64) -> Owned; rt_watch_read);
    verify!((i64) -> i64; rt_watch_close, rt_process_dispose_child, rt_fs_dispose_input, rt_fs_dispose_root);
    verify!((Borrow, Borrow) -> u8; rt_fs_glob_match);
    verify!((Borrow, Borrow, Borrow) -> Owned; rt_fs_copy_tree);
    verify!((Borrow, Borrow, u8) -> Owned; rt_fs_move);
    verify!((i64, Borrow, u8, u8) -> Owned; rt_fs_stage_file);
    verify!((i64) -> i64; rt_fs_output_abandon, rt_fs_directory_abandon);
    verify!((i64, Borrow) -> Owned; rt_fs_root_remove_file, rt_fs_root_file_token, rt_fs_stage_directory);
    verify!((i64, Borrow, Borrow) -> Owned; rt_fs_root_open_input, rt_fs_root_remove_matching);
    verify!((i64) -> Owned; rt_fs_read_chunk, rt_fs_output_file_token);
    verify!((i64) -> Owned; rt_fs_directory_finish, rt_fs_directory_discard);
    verify!((i64) -> Owned; rt_fs_output_finish, rt_fs_output_discard);
    verify!((i64, Borrow) -> Owned; rt_fs_output_write);
    verify!((i64, Borrow) -> Owned; rt_fs_root_read_bytes, rt_fs_root_read_dir, rt_fs_root_metadata, rt_fs_root_create_dirs);
    verify!((Files, Borrow, i64, i64) -> Owned; rt_fs_packed_bytes);
    verify!((Files, Borrow) -> Owned; rt_fs_packed_list, rt_fs_packed_metadata);
    verify!((i64, Borrow, Borrow, u8) -> Owned; rt_fs_root_create_new, rt_fs_root_write_atomic);
    verify!((Borrow, Borrow, Borrow, i64) -> Owned; rt_crypto_hkdf_sha256);
    verify!((i64, Borrow, Borrow, Borrow, Borrow) -> Owned;
        rt_crypto_aead_seal,
        rt_crypto_aead_open,
    );
    verify!((Borrow, Borrow, Borrow) -> i64; rt_crypto_ed25519_verify);
    verify!((Borrow, Borrow, i64, i64, i64) -> Owned; rt_crypto_argon2id_hash);
    verify!((Borrow, Borrow) -> i64; rt_crypto_argon2id_verify, rt_mem_ct_eq, rt_bignum_cmp);
    verify!((i64, Borrow, Borrow) -> Owned; rt_hash_hmac, rt_sqlite_rows_open);
    verify!((i64, Borrow, Borrow, u8) -> Owned; rt_sqlite_query);
    verify!((i64, i64, u8) -> Owned; rt_sqlite_rows_next);
    verify!((i64, i64) -> i64; rt_sqlite_rows_end);
    verify!((i64, i64, Borrow) -> Owned; rt_compress, rt_decompress);
    verify!((Borrow, i64, Borrow) -> i64; rt_regex_is_match);
    verify!((Borrow, i64, Borrow, i64) -> Owned; rt_regex_find_all, rt_regex_split);
    verify!((Borrow, i64, Borrow) -> Owned; rt_regex_captures);
    verify!((Borrow, i64, Borrow, Borrow, i64) -> Owned; rt_regex_replace);
    verify!((Owned) -> i64; rt_mem_wipe_handle);
    verify!((Owned) -> Owned; rt_mem_secret_bytes);
    verify!(() -> i64; rt_monotonic_micros);
    verify!((u64) -> f64; rt_endian_widen_f32);
    verify!((f64) -> u64; rt_endian_narrow_f32);
    verify!((Borrow, i64, u8, WordOut) -> u8; rt_endian_read_u16, rt_endian_read_u32, rt_endian_read_u64);
    verify!((Borrow, u64, u8) -> Owned; rt_endian_append_u16, rt_endian_append_u32, rt_endian_append_u64);
    verify!((Borrow, i64, u64, u8, BufferOut) -> u8; rt_endian_write_u16, rt_endian_write_u32, rt_endian_write_u64);
    verify!((f64) -> f64;
        rt_math_sqrt,
        rt_math_sin,
        rt_math_cos,
        rt_math_tan,
        rt_math_exp,
        rt_math_ln,
        rt_math_log2,
        rt_math_log10,
        rt_math_floor,
        rt_math_ceil,
        rt_math_round,
    );
    verify!((f64, f64) -> f64; rt_math_pow, rt_math_atan2);
    verify!((Borrow, i64, BufferOut) -> u8;
        rt_bignum_parse_radix,
        rt_bignum_pow,
        rt_bignum_shl,
        rt_bignum_shr,
    );
    verify!((Borrow, Borrow, BufferOut) -> u8; rt_bignum_checked_sub);
    verify!((Borrow, Borrow, BufferOut, BufferOut) -> u8; rt_bignum_div_rem);
    verify!((Borrow, Borrow, Borrow, BufferOut) -> u8; rt_bignum_mod_pow);
    verify!((Borrow, i64) -> u8; rt_bignum_test_bit);
    verify!((i64, Borrow, i64, Borrow, IntOut, BufferOut, IntOut, BufferOut, IntOut, BufferOut) -> Void;
        rt_bignum_signed_extended_gcd,
    );
    verify!((i64, Borrow, i64, Borrow, FlagOut, IntOut, BufferOut) -> u8;
        rt_bignum_signed_mod_inverse,
    );
    verify!((i64, Borrow, i64, Borrow, IntOut, BufferOut, IntOut, BufferOut) -> u8;
        rt_bignum_signed_div_rem_euclid,
        rt_bignum_signed_div_rem_trunc,
    );
    verify!((Borrow, u8, i64, BufferOut, IntOut) -> Void; rt_bignum_strip_trailing_tens);

    verify!((Borrow, i64, IntOut, IntOut, BufferOut) -> Void; rt_dns_lookup);
    verify!((Borrow, FlagOut, WordOut, WordOut) -> u8; rt_ip_parse);
    verify!((Borrow, FlagOut, WordOut, WordOut, IntOut, BufferOut) -> u8; rt_ip_parse_endpoint);
    verify!((u8, u64, u64) -> Owned; rt_ip_describe);
    verify!((u64, i64) -> u64; rt_ip_mask);
    verify!((Borrow) -> u8; rt_ip_valid_host);

    for entry in ALL {
        assert_eq!(
            checked.contains(&entry.id),
            entry.lowering == Lowering::Runtime,
            "update the ABI checks for {}",
            entry.symbol
        );
    }
}
