//! Private declarations shared by semantic checking, MIR and the native ABI.
//!
//! Only a trusted module loader may attach one of these IDs to a declaration.
//! No ID or operation selector is passed at runtime. Every output buffer has
//! one owned reference. The caller retains all input handles until return.

use crate::SupportedTarget;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Type {
    Int,
    UInt,
    Bool,
    Float64,
    Text,
    Bytes,
    Utf16Units,
    Utf32Units,
    Scalars,
    /// The callee can modify a buffer only after an exclusive-access check.
    ExclusiveBytes,
    Tuple(&'static [Type]),
    Optional(&'static Type),
    /// A typed Finch Result with a fixed integer code on failure.
    Fallible(&'static Type),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ownership {
    Scalar,
    Borrow,
    ExclusiveBorrow,
    Owned,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scalar {
    I8,
    I32,
    I64,
    F64,
    Pointer,
}

impl Type {
    pub const fn input_ownership(self) -> Ownership {
        match self {
            Type::Text | Type::Bytes | Type::Utf16Units | Type::Utf32Units | Type::Scalars => {
                Ownership::Borrow
            }
            Type::ExclusiveBytes => Ownership::ExclusiveBorrow,
            Type::Optional(t) | Type::Fallible(t) => t.input_ownership(),
            Type::Tuple(_) => Ownership::Borrow,
            _ => Ownership::Scalar,
        }
    }

    pub const fn output_ownership(self) -> Ownership {
        match self.input_ownership() {
            Ownership::Scalar => Ownership::Scalar,
            _ => Ownership::Owned,
        }
    }

    /// Flatten a typed argument or the payload of a multi-output operation.
    pub fn flatten(self, slots: &mut Vec<Scalar>) {
        match self {
            Type::Int | Type::UInt => slots.push(Scalar::I64),
            Type::Bool => slots.push(Scalar::I8),
            Type::Float64 => slots.push(Scalar::F64),
            Type::Text
            | Type::Bytes
            | Type::ExclusiveBytes
            | Type::Utf16Units
            | Type::Utf32Units
            | Type::Scalars => slots.push(Scalar::Pointer),
            Type::Optional(t) | Type::Fallible(t) => {
                slots.push(Scalar::I8);
                t.flatten(slots);
            }
            Type::Tuple(fields) => {
                for field in fields {
                    field.flatten(slots);
                }
            }
        }
    }
}

/// No implicit effect summary. A new operation must specify its contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effects {
    /// Bounded scalar work, with no allocation, callback or suspension.
    Pure,
    /// Work scales with the input and may allocate temporary or output buffers.
    Allocate,
    /// May block a worker or suspend the caller while an owned job runs.
    Blocking,
    /// Consumes an existing resource. May block, but must still release
    /// the resource if cancellation arrives before the call begins.
    Release,
    /// Returns an ordinary owned result after an interruptible wait. Check
    /// cancellation after taking ownership and before resuming Finch code.
    /// Never use this for an acquisition whose cleanup is not yet armed.
    Wait,
    /// Parks the current task. The first Int result is -1 on cancellation
    /// with all other slots empty, and nonnegative on normal completion.
    Suspend,
    /// Bounded, non-suspending disposal of an already acquired resource.
    Cleanup,
}

impl Effects {
    /// A committed grant must have cleanup armed before any of these calls.
    /// This is independent of cancellation polling. A release can block
    /// even though it must run when cancellation is already pending.
    pub const fn may_block_or_suspend(self) -> bool {
        match self {
            Self::Blocking | Self::Release | Self::Wait | Self::Suspend => true,
            Self::Pure | Self::Allocate | Self::Cleanup => false,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Parameter {
    pub label: Option<&'static str>,
    pub ty: Type,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lowering {
    /// Private runtime declaration, linked by its exact source name.
    Runtime,
    /// Optional acceleration of the public Finch body on supported targets.
    Popcount,
    /// The index of the packed files that the literal argument names, in the
    /// list that the program gives the runtime. No call happens.
    PackedFiles,
}

impl Lowering {
    /// Whether the compiler declares it. The others have a body in Finch.
    pub const fn is_declared(self) -> bool {
        !matches!(self, Self::Popcount)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Builtin {
    pub lowering: Lowering,
    pub id: BuiltinId,
    pub symbol: &'static str,
    pub modules: &'static [&'static str],
    pub params: &'static [Parameter],
    pub result: Type,
    pub effects: Effects,
    /// Does the function look up its caller to name the line in a message?
    /// See [`crate::traps::names_caller`].
    pub names_caller: bool,
    pub targets: &'static [SupportedTarget],
}

impl Builtin {
    /// Scalar results return directly. Optional and Result return an i8
    /// presence flag or status respectively. Tuples return via output
    /// pointers. Each field gets its own slot, with no native Rust layout.
    pub fn signature(self) -> (Vec<Scalar>, Vec<Scalar>) {
        let mut args = Vec::new();
        for p in self.params {
            p.ty.flatten(&mut args);
        }
        let mut outputs = Vec::new();
        self.result.flatten(&mut outputs);
        match self.result {
            Type::Optional(_) | Type::Fallible(_) => {
                args.extend(std::iter::repeat_n(Scalar::Pointer, outputs.len() - 1));
                outputs.truncate(1);
            }
            Type::Tuple(_) => {
                args.extend(std::iter::repeat_n(Scalar::Pointer, outputs.len()));
                outputs.clear();
            }
            _ => {}
        }
        (args, outputs)
    }
}

macro_rules! registry {
    ($($name:ident [$($module:literal),+] ($($arg:ident $(as $label:ident)?),*) -> $result:expr, $effects:ident $(+ $flag:ident)? $(, $lowering:ident)?;)+) => {
        #[allow(non_camel_case_types)]
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        #[repr(usize)]
        pub enum BuiltinId { $($name,)+ }

        pub const ALL: &[Builtin] = &[$(Builtin {
            id: BuiltinId::$name,
            symbol: stringify!($name),
            modules: &[$($module),+],
            params: &[$(Parameter {
                label: registry!(@label $($label)?),
                ty: $arg,
            }),*],
            result: $result,
            effects: Effects::$effects,
            names_caller: registry!(@flag $($flag)?),
            lowering: registry!(@lowering $($lowering)?),
            targets: &SupportedTarget::ALL,
        },)+];

        impl BuiltinId {
            pub fn declaration(self) -> &'static Builtin {
                &ALL[self as usize]
            }
        }

        /// Used by native linkage and diagnostics only. User source lookup
        /// goes through ordinary declaration resolution.
        pub fn lookup_symbol(name: &str) -> Option<&'static Builtin> {
            match name {
                $(stringify!($name) => {
                    let decl = BuiltinId::$name.declaration();
                    (decl.lowering == Lowering::Runtime).then_some(decl)
                },)+
                _ => None,
            }
        }
    };
    (@lowering $name:ident) => { Lowering::$name };
    (@lowering) => { Lowering::Runtime };
    (@label $name:ident) => { Some(stringify!($name)) };
    (@label) => { None };
    (@flag names_caller) => { true };
    (@flag) => { false };
}

use Type::*;
const LIMIT: Type = Optional(&Int);
const SIGNED: Type = Tuple(&[Int, Bytes]);
const SIGNED_PAIR: Type = Tuple(&[SIGNED, SIGNED]);
const DECODED: Type = Tuple(&[Text, Int, Int, Int]);

registry! {
    rt_term_detect ["term"] (Bool) -> Int, Blocking;
    rt_term_write ["http", "term"] (Text, Bool) -> Bool, Blocking;
    rt_term_escape ["term", "strings"] (Text) -> Text, Allocate;
    rt_term_boundaries ["term"] (Text) -> Bytes, Allocate;
    rt_term_columns ["term"] (Text, Bool) -> Int, Allocate;
    rt_term_prefix ["term"] (Text, Int, Bool) -> Int, Allocate;
    rt_term_nearest ["term"] (Int, Int, Int, Bool) -> Int, Pure;
    rt_term_basic ["term"] (Int) -> Int, Pure;
    rt_text_parse_float64 ["strings"] (Text) -> Optional(&Float64), Pure;
    rt_text_find ["strings"] (Text, Text, Int, Int, Bool) -> Int, Allocate;
    rt_text_count_occurrences ["strings"] (Text, Text) -> Int, Allocate;
    rt_text_previous_cluster ["strings"] (Text, Int) -> Text, Allocate;
    rt_text_valid_utf8 ["encoding"] (Bytes) -> Bool, Allocate;
    rt_hex_encode ["encoding"] (Bytes, Bool) -> Text, Allocate;
    rt_hex_decode ["encoding"] (Text) -> Tuple(&[Bytes, Int]), Allocate;
    rt_text_decode ["strings"] (Bytes, Int, Bool, Bool) -> DECODED, Allocate;
    rt_text_decode_utf16 ["strings"] (Utf16Units) -> DECODED, Allocate;
    rt_text_decode_utf32 ["strings"] (Utf32Units) -> DECODED, Allocate;
    rt_text_encode ["strings"] (Text, Int) -> Tuple(&[Bytes, Int, Int]), Allocate;
    rt_text_from_scalars ["strings"] (Scalars) -> Text, Allocate;
    rt_text_utf16_units ["strings"] (Text) -> Utf16Units, Allocate;
    rt_text_utf16_count ["strings"] (Text) -> Int, Allocate;
    rt_text_valid_scalar ["strings"] (Int) -> Bool, Pure;
    countOnes ["bits"] (UInt) -> Int, Pure, Popcount;
    rt_dns_lookup ["dns"] (Text, Int) -> Tuple(&[Int, Int, Bytes]), Suspend;
    rt_ip_parse ["ip"] (Text) -> Optional(&Tuple(&[Bool, UInt, UInt])), Allocate;
    rt_ip_parse_endpoint ["ip"] (Text) -> Optional(&Tuple(&[Bool, UInt, UInt, Int, Text])), Allocate;
    rt_ip_describe ["ip"] (Bool, UInt, UInt) -> Text, Allocate;
    rt_ip_mask ["ip"] (UInt, Int) -> UInt, Pure;
    rt_ip_valid_host ["io"] (Text) -> Bool, Allocate;
    rt_format_int ["fmt"] (Int, Int, Text, Int, Int) -> Text, Allocate;
    rt_format_float ["fmt"] (Float64, Int, Text, Int, Int) -> Text, Allocate;
    rt_format_text ["fmt"] (Text, Int, Text, Int, Int) -> Text, Allocate;
    rt_fs_output_create_new ["fs"] (Text) -> Bytes, Blocking;
    rt_fs_output_truncate ["fs"] (Text) -> Bytes, Blocking;
    rt_fs_output_append ["fs"] (Text) -> Bytes, Blocking;
    rt_fs_output_replace ["fs"] (Text) -> Bytes, Blocking;
    rt_fs_root_remove_file ["fs"] (Int, Text) -> Bytes, Blocking;
    rt_fs_root_remove_matching ["fs"] (Int, Text, Text) -> Bytes, Blocking;
    rt_fs_root_file_token ["fs"] (Int, Text) -> Bytes, Blocking;
    rt_fs_output_file_token ["fs"] (Int) -> Bytes, Blocking;
    rt_fs_stage_directory ["fs"] (Int, Text) -> Bytes, Blocking;
    rt_fs_directory_finish ["fs"] (Int) -> Bytes, Release;
    rt_fs_directory_discard ["fs"] (Int) -> Bytes, Release;
    rt_fs_directory_abandon ["fs"] (Int) -> Int, Cleanup;
    rt_fs_stage_file ["fs"] (Int, Text, Bool, Bool) -> Bytes, Blocking;
    rt_fs_output_write ["fs"] (Int, Bytes) -> Bytes, Blocking;
    rt_fs_output_finish ["fs"] (Int) -> Bytes, Release;
    rt_fs_output_discard ["fs"] (Int) -> Bytes, Release;
    rt_fs_output_abandon ["fs"] (Int) -> Int, Cleanup;
    rt_fs_open_root ["fs"] (Text) -> Bytes, Blocking;
    rt_fs_dispose_root ["fs"] (Int) -> Int, Cleanup;
    rt_fs_root_open_input ["fs"] (Int, Text, Text) -> Bytes, Blocking;
    rt_fs_read_chunk ["fs"] (Int) -> Bytes, Blocking;
    rt_fs_dispose_input ["fs"] (Int) -> Int, Cleanup;
    rt_fs_root_read_bytes ["fs"] (Int, Text) -> Bytes, Blocking;
    rt_fs_root_read_dir ["fs"] (Int, Text) -> Bytes, Blocking;
    rt_fs_root_metadata ["fs"] (Int, Text) -> Bytes, Blocking;
    rt_fs_root_create_dirs ["fs"] (Int, Text) -> Bytes, Blocking;
    rt_fs_root_create_new ["fs"] (Int, Text, Bytes, Bool) -> Bytes, Blocking;
    rt_fs_root_write_atomic ["fs"] (Int, Text, Bytes, Bool) -> Bytes, Blocking;
    rt_fs_packed_table ["fs"] (Text) -> Int, Pure, PackedFiles;
    rt_fs_packed_bytes ["fs"] (Int, Text, Int, Int) -> Bytes, Blocking;
    rt_fs_packed_list ["fs"] (Int, Text) -> Bytes, Blocking;
    rt_fs_packed_metadata ["fs"] (Int, Text) -> Bytes, Blocking;
    rt_fs_walk_dir ["fs"] (Text) -> Bytes, Blocking;
    rt_fs_disk_usage ["fs"] (Text) -> Bytes, Blocking;
    rt_fs_read_bytes ["fs"] (Text) -> Bytes, Blocking;
    rt_fs_rename ["fs"] (Text, Text) -> Bytes, Blocking;
    rt_fs_glob_match ["fs"] (Text, Text) -> Bool, Allocate;
    rt_fs_copy_tree ["fs"] (Text, Text, Text) -> Bytes, Blocking;
    rt_fs_move ["fs"] (Text, Text, Bool) -> Bytes, Blocking;
    rt_fs_copy_file ["fs"] (Text, Text) -> Bytes, Blocking;
    rt_fs_symlink ["fs"] (Text, Text) -> Bytes, Blocking;
    rt_fs_read_link ["fs"] (Text) -> Bytes, Blocking;
    rt_fs_canonicalize ["fs"] (Text) -> Bytes, Blocking;
    rt_fs_list_dir ["fs"] (Text) -> Bytes, Blocking;
    rt_fs_set_permissions ["fs"] (Text, Int) -> Bytes, Blocking;
    rt_fs_system_temp_dir ["fs"] () -> Bytes, Blocking;
    rt_fs_write_bytes ["fs"] (Text, Bytes) -> Bytes, Blocking;
    rt_fs_append_bytes ["fs"] (Text, Bytes) -> Bytes, Blocking;
    rt_fs_write_atomic ["fs"] (Text, Bytes) -> Bytes, Blocking;
    rt_fs_create_file ["fs"] (Text, Bytes) -> Bytes, Blocking;
    rt_fs_create_dir ["fs"] (Text) -> Bytes, Blocking;
    rt_fs_create_dir_all ["fs"] (Text) -> Bytes, Blocking;
    rt_fs_remove_file ["fs"] (Text) -> Bytes, Blocking;
    rt_fs_remove_dir ["fs"] (Text) -> Bytes, Blocking;
    rt_fs_remove_dir_all ["fs"] (Text) -> Bytes, Blocking;
    rt_fs_metadata ["fs"] (Text) -> Bytes, Blocking;
    rt_fs_symlink_metadata ["fs"] (Text) -> Bytes, Blocking;
    rt_fs_create_temp_dir ["fs", "tempfile"] (Text, Text) -> Bytes, Blocking;
    rt_fs_create_temp_file ["tempfile"] (Text, Text, Text) -> Bytes, Blocking;
    rt_fs_dispose_file ["tempfile"] (Text) -> Int, Cleanup;
    rt_fs_dispose_dir_all ["fs", "tempfile"] (Text) -> Int, Cleanup;
    rt_datetime_system_tz ["datetime"] () -> Bytes, Blocking;
    rt_datetime_read_tzif ["datetime"] (Text) -> Bytes, Blocking;
    rt_process_write_stdin ["process"] (Int, Bytes) -> Bytes, Wait;
    rt_process_close_stdin ["process"] (Int) -> Bytes, Release;
    rt_process_read_stdout ["process"] (Int, Int) -> Bytes, Wait;
    rt_process_read_stdout_line ["process"] (Int) -> Bytes, Wait;
    rt_process_read_stderr ["process"] (Int, Int) -> Bytes, Wait;
    rt_process_read_stderr_line ["process"] (Int) -> Bytes, Wait;
    rt_process_try_wait ["process"] (Int) -> Bytes, Blocking;
    rt_process_wait ["process"] (Int) -> Bytes, Wait;
    rt_process_wait_timeout ["process"] (Int, Int) -> Bytes, Wait;
    rt_process_request_terminate ["process"] (Int) -> Bytes, Blocking;
    rt_process_kill ["process"] (Int) -> Bytes, Blocking;
    rt_process_host_info ["process"] () -> Bytes, Blocking;
    rt_process_env_var ["process"] (Text) -> Bytes, Blocking;
    rt_process_env_map ["process"] () -> Bytes, Blocking;
    rt_process_args ["process"] () -> Bytes, Blocking;
    rt_process_which ["process"] (Text) -> Bytes, Blocking;
    rt_process_dispose_child ["process"] (Int) -> Int, Cleanup;
    rt_tls_feed_ciphertext ["tls"] (Int, Bytes, Int) -> Bytes, Blocking;
    rt_tls_write_plaintext ["tls"] (Int, Bytes) -> Bytes, Blocking;
    rt_tls_send_close_notify ["tls"] (Int) -> Bytes, Blocking;
    rt_tls_session_info ["tls"] (Int) -> Bytes, Blocking;
    rt_tls_server_end_point ["tls"] (Int) -> Bytes, Blocking;
    rt_crypto_random_bytes ["crypto"] (Int) -> Bytes, Blocking;
    rt_crypto_hkdf_sha256 ["crypto"] (Bytes, Bytes, Bytes, Int) -> Bytes, Allocate;
    rt_crypto_aead_seal ["crypto"] (Int, Bytes, Bytes, Bytes, Bytes) -> Bytes, Allocate;
    rt_crypto_aead_open ["crypto"] (Int, Bytes, Bytes, Bytes, Bytes) -> Bytes, Allocate;
    rt_crypto_ed25519_pubkey ["crypto"] (Bytes) -> Bytes, Allocate;
    rt_crypto_ed25519_sign ["crypto"] (Bytes, Bytes) -> Bytes, Allocate;
    rt_crypto_ed25519_verify ["crypto"] (Bytes, Bytes, Bytes) -> Int, Allocate;
    rt_crypto_x25519_pubkey ["crypto"] (Bytes) -> Bytes, Allocate;
    rt_crypto_x25519_dh ["crypto"] (Bytes, Bytes) -> Bytes, Allocate;
    rt_crypto_argon2id_hash ["crypto"] (Bytes, Bytes, Int, Int, Int) -> Bytes, Allocate;
    rt_crypto_argon2id_verify ["crypto"] (Bytes, Text) -> Int, Allocate;
    rt_sha256_writer ["hash"] () -> Int, Allocate;
    rt_sha256_update ["hash"] (Int, Bytes) -> Int, Allocate;
    rt_sha256_finish ["hash"] (Int) -> Bytes, Allocate;
    rt_gzip_encoder ["compress"] () -> Int, Allocate;
    rt_gzip_write ["compress"] (Int, Bytes) -> Bytes, Allocate;
    rt_gzip_finish ["compress"] (Int) -> Bytes, Allocate;
    rt_gzip_decoder ["compress"] () -> Int, Allocate;
    rt_gzip_feed ["compress"] (Int, Bytes) -> Int, Allocate;
    rt_gzip_read ["compress"] (Int, Int) -> Bytes, Allocate;
    rt_zip_deflate_new ["zip"] () -> Int, Allocate;
    rt_zip_deflate_write ["zip"] (Int, Bytes) -> Bytes, Allocate;
    rt_zip_deflate_finish ["zip"] (Int) -> Bytes, Allocate;
    rt_zip_inflate_new ["zip"] () -> Int, Allocate;
    rt_zip_inflate_feed ["zip"] (Int, Bytes) -> Int, Allocate;
    rt_zip_inflate_read ["zip"] (Int, Int) -> Bytes, Allocate;
    rt_codec_abandon ["hash", "compress", "zip"] (Int) -> Int, Cleanup;
    rt_hash_digest ["hash"] (Int, Bytes) -> Bytes, Allocate;
    rt_hash_hmac ["hash"] (Int, Bytes, Bytes) -> Bytes, Allocate;
    rt_compress ["compress"] (Int, Int, Bytes) -> Bytes, Allocate;
    rt_decompress ["compress"] (Int, Int, Bytes) -> Bytes, Allocate;
    rt_regex_validate ["regex"] (Text, Int) -> Bytes, Allocate;
    rt_regex_is_match ["regex"] (Text, Int, Text) -> Int, Allocate;
    rt_regex_find_all ["regex"] (Text, Int, Text, Int) -> Bytes, Allocate;
    rt_regex_captures ["regex"] (Text, Int, Text) -> Bytes, Allocate;
    rt_regex_replace ["regex"] (Text, Int, Text, Text, Int) -> Bytes, Allocate;
    rt_regex_split ["regex"] (Text, Int, Text, Int) -> Bytes, Allocate;
    rt_watch_open ["watch"] (Bytes, Int) -> Bytes, Blocking;
    rt_watch_read ["watch"] (Int, Int) -> Bytes, Wait;
    rt_watch_close ["watch"] (Int) -> Int, Cleanup;
    rt_watch_poll ["watch"] (Bytes, Int) -> Bytes, Wait;
    rt_task_key ["tasks"] () -> Int, Pure;
    rt_task_remaining_ms ["tasks"] () -> Int, Pure;
    rt_task_cores ["sql"] () -> Int, Pure;
    rt_copied_items ["testing"] () -> Int, Pure;
    rt_task_pop ["tasks"] (Int) -> Bool, Cleanup;
    rt_task_finish_set ["tasks"] (Bool) -> Int, Cleanup;
    rt_task_nested_update ["tasks"] () -> Int, Cleanup + names_caller;
    rt_test_comparison ["testing"] (Text, Text, Text, Text, Bool) -> Text, Allocate;
    rt_test_fail ["testing"] (Text) -> Int, Suspend + names_caller;
    rt_test_skip ["testing"] (Text) -> Int, Suspend + names_caller;
    rt_draw_int ["testing"] (Int, Int, Bool) -> Int, Allocate;
    rt_draw_float ["testing"] (Float64, Float64, Bool) -> Float64, Allocate;
    rt_draw_text ["testing"] (Int) -> Text, Allocate;
    rt_draw_bytes ["testing"] (Int) -> Bytes, Allocate;
    rt_draw_more ["testing"] (Int, Int) -> Bool, Allocate;
    rt_draw_shown ["testing"] () -> Int, Pure;
    rt_draw_show ["testing"] (Int, Text) -> Int, Allocate + names_caller;
    rt_signal_unregister ["process"] (Int) -> Bool, Cleanup;
    rt_monotonic_micros ["connections", "http", "log", "sqlite", "time", "trace"] () -> Int, Cleanup;
    rt_time_below_zero ["time"] (Int) -> Int, Cleanup + names_caller;
    rt_datetime_now_utc ["datetime"] () -> Bytes, Allocate;
    rt_sqlite_open ["sqlite"] (Text, Int) -> Bytes, Blocking;
    rt_sqlite_close ["sqlite"] (Int) -> Bytes, Release;
    rt_sqlite_dispose ["sqlite"] (Int) -> Int, Cleanup;
    rt_sqlite_rollback ["sqlite"] (Int) -> Int, Cleanup;
    rt_sqlite_in_transaction ["sqlite"] (Int) -> Int, Blocking;
    rt_sqlite_query ["sqlite"] (Int, Text, Bytes, Bool) -> Bytes, Blocking;
    rt_bytes_find ["http"] (Bytes, Bytes, Int) -> Int, Allocate;
    rt_sqlite_rows_open ["sqlite"] (Int, Text, Bytes) -> Bytes, Blocking;
    rt_sqlite_rows_next ["sqlite"] (Int, Int, Bool) -> Bytes, Blocking;
    rt_sqlite_rows_end ["sqlite"] (Int, Int) -> Int, Cleanup;
    rt_http_exchange ["http"] (Text, Text, Bytes) -> Bytes, Wait;
    rt_mem_ct_eq ["mem"] (Bytes, Bytes) -> Int, Allocate;
    rt_mem_secret_bytes ["mem"] (ExclusiveBytes) -> Bytes, Allocate;
    rt_mem_wipe_handle ["mem"] (ExclusiveBytes) -> Int, Allocate;
    rt_tls_client_new ["tls"] (Text, Bytes) -> Bytes, Allocate;
    rt_tls_server_new ["tls"] (Text, Text, Bytes) -> Bytes, Allocate;
    rt_tls_free ["tls"] (Int) -> Bytes, Release;
    rt_tls_dispose ["tls"] (Int) -> Int, Cleanup;
    rt_keep_begin ["io", "tls"] () -> Int, Cleanup;
    rt_keep_end ["io", "tls"] () -> Int, Cleanup;
    rt_tls_self_signed_cert ["tls"] (Text) -> Bytes, Allocate;
    rt_process_run ["process"] (Bytes) -> Bytes, Wait;
    rt_process_stream ["process"] (Bytes) -> Bytes, Blocking;
    rt_process_next_chunk ["process"] (Int) -> Bytes, Wait;
    rt_process_finish_child ["process"] (Int) -> Bytes, Release;
    rt_process_spawn ["process"] (Bytes) -> Bytes, Blocking;

    rt_endian_widen_f32 ["endian"] (UInt) -> Float64, Pure;
    rt_endian_narrow_f32 ["endian"] (Float64) -> UInt, Pure;
    rt_endian_read_u16 ["endian"] (Bytes, Int as at, Bool as little) -> Optional(&UInt), Pure;
    rt_endian_append_u16 ["endian"] (Bytes, UInt, Bool as little) -> Bytes, Allocate;
    rt_endian_write_u16 ["endian"] (Bytes, Int as at, UInt, Bool as little) -> Optional(&Bytes), Allocate;
    rt_endian_read_u32 ["endian"] (Bytes, Int as at, Bool as little) -> Optional(&UInt), Pure;
    rt_endian_append_u32 ["endian"] (Bytes, UInt, Bool as little) -> Bytes, Allocate;
    rt_endian_write_u32 ["endian"] (Bytes, Int as at, UInt, Bool as little) -> Optional(&Bytes), Allocate;
    rt_endian_read_u64 ["endian"] (Bytes, Int as at, Bool as little) -> Optional(&UInt), Pure;
    rt_endian_append_u64 ["endian"] (Bytes, UInt, Bool as little) -> Bytes, Allocate;
    rt_endian_write_u64 ["endian"] (Bytes, Int as at, UInt, Bool as little) -> Optional(&Bytes), Allocate;
    rt_math_sqrt ["math"] (Float64) -> Float64, Pure;
    rt_math_sin ["math"] (Float64) -> Float64, Pure;
    rt_math_cos ["math"] (Float64) -> Float64, Pure;
    rt_math_tan ["math"] (Float64) -> Float64, Pure;
    rt_math_exp ["math"] (Float64) -> Float64, Pure;
    rt_math_ln ["math"] (Float64) -> Float64, Pure;
    rt_math_log2 ["math"] (Float64) -> Float64, Pure;
    rt_math_log10 ["math"] (Float64) -> Float64, Pure;
    rt_math_floor ["math"] (Float64) -> Float64, Pure;
    rt_math_ceil ["math"] (Float64) -> Float64, Pure;
    rt_math_round ["math"] (Float64) -> Float64, Pure;
    rt_math_pow ["math"] (Float64, Float64) -> Float64, Pure;
    rt_math_atan2 ["math"] (Float64, Float64) -> Float64, Pure;

    rt_bignum_parse_radix ["bignum"] (Text, Int as radix) -> Optional(&Bytes), Allocate;
    rt_bignum_format_radix ["bignum"] (Bytes, Int as radix) -> Text, Allocate;
    rt_bignum_add ["bignum"] (Bytes, Bytes) -> Bytes, Allocate;
    rt_bignum_checked_sub ["bignum"] (Bytes, Bytes) -> Optional(&Bytes), Allocate;
    rt_bignum_mul ["bignum"] (Bytes, Bytes) -> Bytes, Allocate;
    rt_bignum_div_rem ["bignum"] (Bytes, Bytes) -> Fallible(&Tuple(&[Bytes, Bytes])), Allocate;
    rt_bignum_pow ["bignum"] (Bytes, Int) -> Fallible(&Bytes), Allocate;
    rt_bignum_mod_pow ["bignum"] (Bytes, Bytes, Bytes) -> Fallible(&Bytes), Allocate;
    rt_bignum_gcd ["bignum"] (Bytes, Bytes) -> Bytes, Allocate;
    rt_bignum_lcm ["bignum"] (Bytes, Bytes) -> Bytes, Allocate;
    rt_bignum_shl ["bignum"] (Bytes, Int) -> Fallible(&Bytes), Allocate;
    rt_bignum_shr ["bignum"] (Bytes, Int) -> Fallible(&Bytes), Allocate;
    rt_bignum_cmp ["bignum"] (Bytes, Bytes) -> Int, Allocate;
    rt_bignum_bit_len ["bignum"] (Bytes) -> Int, Allocate;
    rt_bignum_test_bit ["bignum"] (Bytes, Int) -> Bool, Allocate;
    rt_bignum_signed_extended_gcd ["bignum"] (Int, Bytes, Int, Bytes) -> Tuple(&[SIGNED, SIGNED, SIGNED]), Allocate;
    rt_bignum_signed_mod_inverse ["bignum"] (Int, Bytes, Int, Bytes) -> Fallible(&Optional(&SIGNED)), Allocate;
    rt_bignum_signed_div_rem_euclid ["bignum"] (Int, Bytes, Int, Bytes) -> Fallible(&SIGNED_PAIR), Allocate;
    rt_bignum_signed_div_rem_trunc ["bignum"] (Int, Bytes, Int, Bytes) -> Fallible(&SIGNED_PAIR), Allocate;
    rt_bignum_strip_trailing_tens ["bignum"] (Bytes, LIMIT as limit) -> Tuple(&[Bytes, Int]), Allocate;
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_hash_uses_the_private_hmac_operation() {
        assert_eq!(BuiltinId::rt_hash_hmac.declaration().modules, &["hash"]);
    }

    #[test]
    fn unique_private_names_and_complete_target_signatures() {
        let mut names = std::collections::HashSet::new();
        for entry in ALL {
            assert!(names.insert(entry.symbol));
            assert!(crate::lookup_runtime_symbol(entry.symbol).is_none());
            let expected = (entry.lowering == Lowering::Runtime).then_some(entry.id);
            assert_eq!(lookup_symbol(entry.symbol).map(|d| d.id), expected);
            assert_eq!(entry.id.declaration().symbol, entry.symbol);
            for target in SupportedTarget::ALL {
                assert!(entry.targets.contains(&target));
            }
        }
        for operation in [
            "bignum_op",
            "bignum_str_op",
            "math_unary",
            "math_binary",
            "fs_op",
            "datetime_tz_info",
            "tls_io",
            "process_child_io",
            "process_env_op",
        ] {
            for prefix in ["rt_", "__rt_", "rt_batt_"] {
                let old = format!("{prefix}{operation}");
                assert!(lookup_symbol(&old).is_none(), "retired dispatcher {old}");
                assert!(
                    crate::lookup_runtime_symbol(&old).is_none(),
                    "retired export {old}"
                );
            }
        }
        assert_eq!(
            BuiltinId::rt_bignum_parse_radix.declaration().signature(),
            (
                vec![Scalar::Pointer, Scalar::I64, Scalar::Pointer],
                vec![Scalar::I8]
            )
        );
    }
}
