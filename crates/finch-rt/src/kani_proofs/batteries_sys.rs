//! Bounded Kani proofs covering every `unsafe` site and pure wire/validation
//! kernel in `crates/finch-rt/src/batteries_sys/**`.

#![allow(dead_code)]

#[cfg(all(feature = "kani-check", not(kani)))]
use super::kani;

#[cfg(not(kani))]
use std::collections::BTreeSet;

use finch_abi::{EMPTY_OBJ_HANDLE, ObjHeader};

use crate::batteries_sys::datetime_rt::{normalize_tz_env_value, pre_epoch_to_utc};
use crate::batteries_sys::fs_rt::{validate_fs_op_flags, validate_temp_affix};
use crate::batteries_sys::http_rt::{
    CURL_HTTP_VERSION_1_1, CURL_HTTP_VERSION_2_0, CURL_HTTP_VERSION_3, CURL_HTTP_VERSION_NONE,
    clamp_http_status, curl_rc_to_u8, map_curl_negotiated_version, map_http_version_pref,
};
use crate::batteries_sys::process_rt::{
    PROC_ERR_CLOSED, PROC_ERR_INVALID_INPUT, PROC_ERR_NOT_FOUND, PROC_ERR_PERMISSION_DENIED,
    STDERR_MODE_PIPED, STDIN_MODE_PIPED, STDOUT_MODE_PIPED, clamp_pipe_read_max,
    encode_host_info_wire, encode_process_run_wire, encode_process_spawn_wire,
    encode_process_wait_wire, map_io_error_kind_code, parse_process_spec_wire,
    which_candidate_names,
};
use crate::batteries_sys::sqlite_rt::{
    SQLITE_OPEN_CREATE, SQLITE_OPEN_FULLMUTEX, SQLITE_OPEN_MEMORY, SQLITE_OPEN_READONLY,
    SQLITE_OPEN_READWRITE, map_sqlite_open_flags, resolve_sqlite_open_path, sqlite_rc_to_u8,
};
use crate::batteries_sys::watch_rt::{
    VNODE_NOTE_ATTRIB, VNODE_NOTE_DELETE, VNODE_NOTE_EXTEND, VNODE_NOTE_RENAME, VNODE_NOTE_WRITE,
    clamp_timeout_ms_to_timespec, classify_vnode_fflags, diff_dir_snapshots, join_dir_child,
};
use crate::batteries_sys::wire_sys::{
    FS_ERR_ALREADY_EXISTS, FS_ERR_INVALID_INPUT, FS_ERR_IS_DIRECTORY, FS_ERR_NOT_FOUND,
    FS_ERR_OTHER, FS_ERR_PERMISSION_DENIED, FS_KIND_FILE, HTTP_VER_1_1, HTTP_VER_2, HTTP_VER_3,
    HTTP_VER_AUTO, SqlValue, WATCH_KIND_ATTRIB, WATCH_KIND_CREATED, WATCH_KIND_MODIFIED,
    WATCH_KIND_REMOVED, WATCH_KIND_RENAMED, WIRE_ERR, WIRE_OK, WatchEventRecord, WireReader,
    WireWriter, alloc_u8_array_handle, encode_err_wire, encode_fs_list_dir,
    encode_fs_metadata_absent, encode_fs_metadata_present, encode_http_response_wire,
    encode_ok_wire, encode_sql_params_wire, encode_sql_result_wire, encode_utc_timestamp,
    encode_watch_events_wire, extract_zoneinfo_tz, format_hex_128, fs_error_code,
    parse_http_header_line, parse_http_request_wire, parse_sql_params_wire, parse_watch_paths_wire,
    read_bytes_handle, read_string_handle, validate_http_header_pair, validate_http_method,
    validate_http_url, validate_no_nul, validate_non_empty_path, validate_tz_name,
};

/// Proves null-handle guards, `WireReader`/`WireWriter` bounds safety, ok/err
/// wire framing, and (under Miri/`kani-check`) RC=1 `[UInt8]` / `String` roundtrips.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(12))]
pub(super) fn proof_batt_sys_u8_array_and_string_handles() {
    // Null handles must never dereference and always yield empty results.
    // SAFETY: Null pointer is explicitly handled by `read_bytes_handle` and `read_string_handle`.
    unsafe {
        assert!(read_bytes_handle(EMPTY_OBJ_HANDLE).is_empty());
        assert_eq!(read_string_handle(EMPTY_OBJ_HANDLE), Ok(String::new()));
    }

    // Live `Array<UInt8>` and `String` handles built through the `Once`-free raw
    // allocation kernels (production `rt_array_new` registers a global free hook
    // through `std::sync::Once`, which CBMC cannot model) are read back exactly.
    #[cfg(kani)]
    {
        use crate::batteries::wire::alloc_u8_array_raw_from_parts;
        use crate::collections::array::array_free_storage_only;
        use crate::collections::string::{alloc_string_buffer_raw, string_free_storage_only};

        let p0: u8 = kani::any();
        let p1: u8 = kani::any();
        let arr = alloc_u8_array_raw_from_parts(&[p0], &[p1]);
        assert!(!arr.is_null());
        // SAFETY: `arr` is a live, uniquely owned `Array<UInt8>` freed exactly once below;
        // `s_obj` is a live `String` buffer freed exactly once below.
        unsafe {
            let got = read_bytes_handle(arr.cast_const());
            assert_eq!(got.len(), 2);
            assert_eq!(got[0], p0);
            assert_eq!(got[1], p1);
            array_free_storage_only(arr);

            let s_obj = alloc_string_buffer_raw("hi").cast::<ObjHeader>();
            assert!(!s_obj.is_null());
            assert_eq!(read_string_handle(s_obj.cast_const()), Ok("hi".to_owned()));
            string_free_storage_only(s_obj);
        }
    }

    let b0: u8 = kani::any();
    let b1: u8 = kani::any();
    let ok = encode_ok_wire(&[b0, b1]);
    assert_eq!(ok.len(), 3);
    assert_eq!(ok[0], WIRE_OK);
    assert_eq!(ok[1], b0);
    assert_eq!(ok[2], b1);

    let err = encode_err_wire(b0, "err");
    assert_eq!(err.len(), 5);
    assert_eq!(err[0], WIRE_ERR);
    assert_eq!(err[1], b0);

    // WireReader bounds check on truncated buffers.
    let mut short = WireReader::new(&[1u8, 2u8]);
    assert!(short.read_u32_be().is_err());

    let mut w = WireWriter::with_capacity(16);
    let val_u32: u32 = kani::any();
    let val_i64: i64 = kani::any();
    w.push_u32_be(val_u32);
    w.push_i64_be(val_i64);
    let bytes = w.into_vec();
    let mut r = WireReader::new(&bytes);
    assert_eq!(r.read_u32_be(), Ok(val_u32));
    assert_eq!(r.read_i64_be(), Ok(val_i64));
    assert_eq!(r.remaining(), 0);

    #[cfg(not(kani))]
    {
        use crate::arc::header::rt_rc_dec;
        use crate::collections::string::string_from_str;

        assert!(alloc_u8_array_handle(&[]).is_null());
        let arr_h = alloc_u8_array_handle(&[10, 20, 30]);
        assert!(!arr_h.is_null());
        // SAFETY: `arr_h` is a live RC=1 `Array<UInt8>` handle.
        unsafe {
            assert_eq!(read_bytes_handle(arr_h.cast_const()), vec![10, 20, 30]);
            rt_rc_dec(arr_h);
        }

        let str_h = string_from_str("hello");
        assert!(!str_h.is_null());
        // SAFETY: `str_h` is a live RC=1 `String` handle.
        unsafe {
            assert_eq!(
                read_string_handle(str_h.cast::<ObjHeader>().cast_const()),
                Ok("hello".to_owned())
            );
            rt_rc_dec(str_h.cast::<ObjHeader>());
        }
    }
}

/// Proves filesystem op/flag validation, metadata 27-byte layout, error code mapping,
/// path/affix validation, directory list framing, and 128-bit hex formatting.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(36))]
pub(super) fn proof_batt_sys_fs_op_validation_and_metadata() {
    let op: i64 = kani::any();
    let flags: i64 = kani::any();
    let valid = validate_fs_op_flags(op, flags).is_ok();
    if !(1..=14).contains(&op) {
        assert!(!valid);
    }
    if op == 2 {
        assert_eq!(valid, (0..=3).contains(&flags));
    }
    if op == 3 || op == 4 || op == 14 {
        assert_eq!(valid, flags == 0 || flags == 1);
    }
    if op == 5 {
        assert_eq!(valid, (0..=2).contains(&flags));
    }

    assert_eq!(
        fs_error_code(std::io::ErrorKind::NotFound, None),
        FS_ERR_NOT_FOUND
    );
    assert_eq!(
        fs_error_code(std::io::ErrorKind::PermissionDenied, None),
        FS_ERR_PERMISSION_DENIED
    );
    assert_eq!(
        fs_error_code(std::io::ErrorKind::Other, Some(libc::EISDIR)),
        FS_ERR_IS_DIRECTORY
    );
    assert_eq!(
        fs_error_code(std::io::ErrorKind::AlreadyExists, None),
        FS_ERR_ALREADY_EXISTS
    );
    assert_eq!(
        fs_error_code(std::io::ErrorKind::InvalidInput, None),
        FS_ERR_INVALID_INPUT
    );
    assert_eq!(fs_error_code(std::io::ErrorKind::Other, None), FS_ERR_OTHER);

    let absent = encode_fs_metadata_absent();
    assert_eq!(absent.len(), 27);
    assert_eq!(absent[0], WIRE_OK);
    assert_eq!(absent[1], 0);
    assert_eq!(absent[2], 0);

    let size: u64 = kani::any();
    let mode: u32 = kani::any();
    let sec: i64 = kani::any();
    let nsec: u32 = kani::any();
    let present = encode_fs_metadata_present(FS_KIND_FILE, size, mode, sec, nsec);
    assert_eq!(present.len(), 27);
    assert_eq!(present[0], WIRE_OK);
    assert_eq!(present[1], 1);
    assert_eq!(present[2], FS_KIND_FILE);

    assert!(validate_non_empty_path("").is_err());
    assert!(validate_non_empty_path("a\0b").is_err());
    assert!(validate_non_empty_path("/tmp/ok").is_ok());
    assert!(validate_no_nul("a\0b").is_err());
    assert!(validate_temp_affix("pre/bad").is_err());
    assert!(validate_temp_affix("pre_ok").is_ok());

    let hex = format_hex_128([0x01; 16]);
    assert_eq!(hex.len(), 32);

    let listed = encode_fs_list_dir(&[(FS_KIND_FILE, "a".to_owned())]);
    assert!(listed.is_ok());
}

/// Proves watch timeout conversion, vnode `fflags` classification, path wire
/// decoding, event encoding, and directory snapshot diffing.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(12))]
pub(super) fn proof_batt_sys_watch_wire_and_diff() {
    let timeout_ms: i64 = kani::any();
    let (sec, nsec) = clamp_timeout_ms_to_timespec(timeout_ms);
    if timeout_ms <= 0 {
        assert_eq!(sec, 0);
        assert_eq!(nsec, 0);
    } else {
        assert!(sec >= 0);
        assert!((0..1_000_000_000).contains(&nsec));
    }

    assert_eq!(classify_vnode_fflags(VNODE_NOTE_DELETE), WATCH_KIND_REMOVED);
    assert_eq!(classify_vnode_fflags(VNODE_NOTE_RENAME), WATCH_KIND_RENAMED);
    assert_eq!(
        classify_vnode_fflags(VNODE_NOTE_WRITE | VNODE_NOTE_EXTEND),
        WATCH_KIND_MODIFIED
    );
    assert_eq!(classify_vnode_fflags(VNODE_NOTE_ATTRIB), WATCH_KIND_ATTRIB);

    // String/`Vec`-heavy concrete checks below exercise safe-code parsers with no
    // `unsafe` sites; they are intractable for CBMC within CI time bounds, so they
    // run concretely in the `kani-check` smoke suite (native + Miri) instead.
    #[cfg(not(kani))]
    {
        let mut w = WireWriter::with_capacity(16);
        w.push_u32_be(1);
        let _ = w.push_len_prefixed_str("/tmp");
        let wire = w.into_vec();
        let parsed = parse_watch_paths_wire(&wire);
        assert_eq!(parsed, Ok(vec!["/tmp".to_owned()]));

        assert_eq!(join_dir_child("/tmp/", "a"), "/tmp/a");
        assert_eq!(join_dir_child("/tmp", "a"), "/tmp/a");

        let mut before = BTreeSet::new();
        before.insert("old".to_owned());
        let mut after = BTreeSet::new();
        after.insert("new".to_owned());
        let diff = diff_dir_snapshots("/tmp", &before, &after, VNODE_NOTE_WRITE);
        assert_eq!(diff.len(), 2);
        assert_eq!(diff[0].kind, WATCH_KIND_CREATED);
        assert_eq!(diff[1].kind, WATCH_KIND_REMOVED);

        let enc = encode_watch_events_wire(&[WatchEventRecord {
            kind: WATCH_KIND_CREATED,
            raw_fflags: VNODE_NOTE_WRITE,
            path: "/tmp/new".to_owned(),
        }]);
        assert!(enc.is_ok());
    }
}

/// Proves UTC 12-byte big-endian timestamp encoding, pre-epoch sign normalization,
/// and strict TZif path traversal rejection.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(24))]
pub(super) fn proof_batt_sys_datetime_and_tz_validation() {
    let sec: i64 = kani::any();
    let nsec: u32 = kani::any();
    let enc = encode_utc_timestamp(sec, nsec);
    assert_eq!(enc.len(), 12);
    assert_eq!(&enc[0..8], &sec.to_be_bytes());
    assert_eq!(&enc[8..12], &nsec.to_be_bytes());

    let (psec, pnsec) = pre_epoch_to_utc(1, 250_000_000);
    assert_eq!(psec, -2);
    assert_eq!(pnsec, 750_000_000);
    assert_eq!(pre_epoch_to_utc(5, 0), (-5, 0));

    // String/`Vec`-heavy concrete checks below exercise safe-code parsers with no
    // `unsafe` sites; they are intractable for CBMC within CI time bounds, so they
    // run concretely in the `kani-check` smoke suite (native + Miri) instead.
    #[cfg(not(kani))]
    {
        // Path traversal, leading slash, NUL, and empty names MUST be rejected.
        assert!(validate_tz_name("").is_err());
        assert!(validate_tz_name("/etc/passwd").is_err());
        assert!(validate_tz_name("../etc/passwd").is_err());
        assert!(validate_tz_name("America/../UTC").is_err());
        assert!(validate_tz_name("UTC\0evil").is_err());
        assert!(validate_tz_name("America/New_York").is_ok());
        assert!(validate_tz_name("UTC").is_ok());

        assert_eq!(
            extract_zoneinfo_tz("/var/db/timezone/zoneinfo/America/New_York"),
            Some("America/New_York")
        );
        assert_eq!(
            extract_zoneinfo_tz("/var/db/timezone/zoneinfo/../etc/passwd"),
            None
        );
        assert_eq!(normalize_tz_env_value(":UTC"), Some("UTC"));
    }
}

/// Proves SQLite open flags mapping (`SQLITE_OPEN_FULLMUTEX`), return code clamping,
/// path resolution, and SQLite TLV parameter/result wire framing.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(16))]
pub(super) fn proof_batt_sys_sqlite_tlv_and_flags() {
    assert_eq!(
        map_sqlite_open_flags(0),
        Ok(SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE | SQLITE_OPEN_FULLMUTEX)
    );
    assert_eq!(
        map_sqlite_open_flags(1),
        Ok(SQLITE_OPEN_READONLY | SQLITE_OPEN_FULLMUTEX)
    );
    assert_eq!(
        map_sqlite_open_flags(2),
        Ok(SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE | SQLITE_OPEN_MEMORY | SQLITE_OPEN_FULLMUTEX)
    );
    assert!(map_sqlite_open_flags(3).is_err());
    assert!(map_sqlite_open_flags(-1).is_err());

    let rc: i32 = kani::any();
    assert_ne!(sqlite_rc_to_u8(rc), 0);

    // String/`Vec`-heavy concrete checks below exercise safe-code parsers with no
    // `unsafe` sites; they are intractable for CBMC within CI time bounds, so they
    // run concretely in the `kani-check` smoke suite (native + Miri) instead.
    #[cfg(not(kani))]
    {
        assert_eq!(resolve_sqlite_open_path("", 2), Ok(":memory:"));
        assert!(resolve_sqlite_open_path("", 0).is_err());
        assert!(resolve_sqlite_open_path("a\0b", 0).is_err());

        assert_eq!(parse_sql_params_wire(&[]), Ok(Vec::new()));
        let params = vec![
            SqlValue::Null,
            SqlValue::Int(42),
            SqlValue::Text("ok".to_owned()),
        ];
        if let Ok(wire) = encode_sql_params_wire(&params) {
            let decoded = parse_sql_params_wire(&wire);
            assert_eq!(decoded, Ok(params));
        }

        let res = encode_sql_result_wire(1, 7, &["id".to_owned()], &[vec![SqlValue::Int(7)]]);
        assert!(res.is_ok());
    }
}

/// Proves HTTP method/URL/header injection guards, version preference & negotiated
/// version mapping, status clamping, and request/response wire framing.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(24))]
pub(super) fn proof_batt_sys_http_wire_and_headers() {
    assert_eq!(map_http_version_pref(HTTP_VER_AUTO), CURL_HTTP_VERSION_NONE);
    assert_eq!(map_http_version_pref(HTTP_VER_1_1), CURL_HTTP_VERSION_1_1);
    assert_eq!(map_http_version_pref(HTTP_VER_2), CURL_HTTP_VERSION_2_0);
    assert_eq!(map_http_version_pref(HTTP_VER_3), CURL_HTTP_VERSION_3);

    assert_eq!(
        map_curl_negotiated_version(CURL_HTTP_VERSION_1_1),
        HTTP_VER_1_1
    );
    assert_eq!(
        map_curl_negotiated_version(CURL_HTTP_VERSION_2_0),
        HTTP_VER_2
    );
    assert_eq!(map_curl_negotiated_version(CURL_HTTP_VERSION_3), HTTP_VER_3);

    let raw_status: i64 = kani::any();
    let clamped = clamp_http_status(raw_status);
    if raw_status <= 0 {
        assert_eq!(clamped, 0);
    } else if raw_status > u16::MAX as i64 {
        assert_eq!(clamped, u16::MAX);
    } else {
        assert_eq!(clamped, raw_status as u16);
    }

    let curl_rc: i32 = kani::any();
    assert_ne!(curl_rc_to_u8(curl_rc), 0);

    // String/`Vec`-heavy concrete checks below exercise safe-code parsers with no
    // `unsafe` sites; they are intractable for CBMC within CI time bounds, so they
    // run concretely in the `kani-check` smoke suite (native + Miri) instead.
    #[cfg(not(kani))]
    {
        assert!(validate_http_method("GET").is_ok());
        assert!(validate_http_method("GET\r\n").is_err());
        assert!(validate_http_url("https://example.com").is_ok());
        assert!(validate_http_url("file:///etc/passwd").is_err());
        assert!(validate_http_url("http://x\r\n").is_err());
        assert!(validate_http_header_pair("X-Test", "ok").is_ok());
        assert!(validate_http_header_pair("X-Bad\r\n", "ok").is_err());
        assert!(validate_http_header_pair("X-Test", "bad\nval").is_err());

        assert_eq!(
            parse_http_header_line(b"Content-Type: text/plain\r\n"),
            Some(("Content-Type".to_owned(), "text/plain".to_owned()))
        );
        assert_eq!(parse_http_header_line(b"HTTP/1.1 200 OK\r\n"), None);

        let mut w = WireWriter::with_capacity(32);
        w.push_u8(HTTP_VER_1_1);
        w.push_u8(1);
        w.push_i64_be(5000);
        w.push_u32_be(1);
        let _ = w.push_len_prefixed_str("Accept");
        let _ = w.push_len_prefixed_str("*/*");
        let _ = w.push_len_prefixed_bytes(b"hi");
        let req_wire = w.into_vec();
        let parsed = parse_http_request_wire(&req_wire);
        assert!(parsed.is_ok());

        let resp = encode_http_response_wire(
            200,
            HTTP_VER_1_1,
            &[("content-type".to_owned(), "text/plain".to_owned())],
            b"ok",
        );
        assert!(resp.is_ok());
    }
}

/// Proves process wire parsing, validation, bounds clamping, Windows `PATHEXT`
/// candidate expansion, and response encoders are total and panic-free.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(12))]
pub(super) fn proof_batt_sys_process_wire_and_validation() {
    let max_in: i64 = kani::any();
    let clamped = clamp_pipe_read_max(max_in);
    assert!((1..=(16 * 1024 * 1024)).contains(&clamped));

    assert_eq!(
        map_io_error_kind_code(std::io::ErrorKind::NotFound),
        PROC_ERR_NOT_FOUND
    );
    assert_eq!(
        map_io_error_kind_code(std::io::ErrorKind::PermissionDenied),
        PROC_ERR_PERMISSION_DENIED
    );
    assert_eq!(
        map_io_error_kind_code(std::io::ErrorKind::InvalidInput),
        PROC_ERR_INVALID_INPUT
    );
    assert_eq!(
        map_io_error_kind_code(std::io::ErrorKind::BrokenPipe),
        PROC_ERR_CLOSED
    );

    let spawn_w = encode_process_spawn_wire(7, 1234);
    assert_eq!(spawn_w.len(), 13);
    assert_eq!(spawn_w[0], WIRE_OK);

    let wait_w = encode_process_wait_wire(1, 0, 42);
    assert_eq!(wait_w.len(), 7);
    assert_eq!(wait_w[0], WIRE_OK);

    // Concrete spec wire roundtrip & encoding checks under kani-check / Miri smoke.
    #[cfg(not(kani))]
    {
        let mut w = WireWriter::with_capacity(64);
        w.push_u32_be(1); // 1 stage
        w.push_i64_be(500); // timeout_ms
        w.push_u8(STDIN_MODE_PIPED);
        assert!(w.push_len_prefixed_bytes(b"hi").is_ok());
        w.push_u8(STDOUT_MODE_PIPED);
        w.push_u8(STDERR_MODE_PIPED);
        assert!(w.push_len_prefixed_str("echo").is_ok());
        w.push_u32_be(1); // 1 arg
        assert!(w.push_len_prefixed_str("ok").is_ok());
        w.push_u8(0); // no cwd
        w.push_u8(1); // clear_env
        w.push_u32_be(1); // 1 env_set
        assert!(w.push_len_prefixed_str("K").is_ok());
        assert!(w.push_len_prefixed_str("V").is_ok());
        w.push_u32_be(0); // 0 env_remove
        let wire = w.into_vec();

        let parsed = parse_process_spec_wire(&wire);
        assert!(parsed.is_ok());
        assert!(parse_process_spec_wire(&[]).is_err());

        let run_w = encode_process_run_wire(0, 0, false, b"out", b"err");
        assert!(run_w.is_ok());

        let host_w = encode_host_info_wire("macos", 99, "/tmp");
        assert!(host_w.is_ok());

        let unix_cands = which_candidate_names("sh", None, false);
        assert_eq!(unix_cands, vec!["sh".to_owned()]);
        let win_cands = which_candidate_names("git", Some(".EXE;.CMD"), true);
        assert_eq!(
            win_cands,
            vec!["git".to_owned(), "git.EXE".to_owned(), "git.CMD".to_owned()]
        );
    }
}

/// Runs every Kani proof harness in this module as a concrete smoke test under `kani-check`.
#[cfg(all(feature = "kani-check", not(kani)))]
pub fn run_smoke_proofs() {
    proof_batt_sys_u8_array_and_string_handles();
    proof_batt_sys_fs_op_validation_and_metadata();
    proof_batt_sys_watch_wire_and_diff();
    proof_batt_sys_datetime_and_tz_validation();
    proof_batt_sys_sqlite_tlv_and_flags();
    proof_batt_sys_http_wire_and_headers();
    proof_batt_sys_process_wire_and_validation();
}
