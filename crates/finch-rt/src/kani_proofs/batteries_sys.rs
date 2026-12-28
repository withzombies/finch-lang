//! Bounded Kani proofs covering every `unsafe` site and pure wire/validation
//! kernel in `crates/finch-rt/src/batteries_sys/**`.

#![allow(dead_code)]

#[cfg(all(feature = "kani-check", not(kani)))]
use super::kani;

use finch_abi::{EMPTY_OBJ_HANDLE, ObjHeader};

use crate::batteries_sys::datetime_rt::{normalize_tz_env_value, pre_epoch_to_utc};
use crate::batteries_sys::fs_rt::{distinct_files, permissions, validate_temp_affix};

/// Compressed and expanded counters never move backwards, consume past a
/// slice or stall indefinitely. A completed ZIP stream consumes every byte.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_zip_inflate_progress() {
    use crate::batteries::zip_step::advance;
    let available = kani::any::<usize>();
    let capacity = kani::any::<usize>();
    let before = (kani::any::<u64>(), kani::any::<u64>());
    let after = (kani::any::<u64>(), kani::any::<u64>());
    let done = kani::any::<bool>();
    if let Some((used, written)) = advance(available, capacity, before, after, done) {
        assert!(used <= available && written <= capacity);
        assert_eq!(before.0.checked_add(used as u64), Some(after.0));
        assert_eq!(before.1.checked_add(written as u64), Some(after.1));
        if done {
            assert_eq!(used, available);
        } else {
            assert!(used != 0 || written != 0);
        }
    }
}

/// Check every byte string of up to five bytes against the component
/// grammar, including a complete parent traversal like `a/../b`.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(8))]
pub(super) fn proof_fs_root_components() {
    use crate::batteries_sys::fs_rt::valid_components;
    let raw = kani::any::<[u8; 5]>();
    let end = usize::from(kani::any::<u8>() % 6);
    let bytes = &raw[..end];
    let mut legal = end != 0;
    for i in 0..end {
        legal &= bytes[i] != 0;
        if i == 0 || bytes[i - 1] == b'/' {
            legal &= bytes[i] != b'/';
            if bytes[i] == b'.' {
                legal &= i + 1 < end && bytes[i + 1] != b'/';
                if i + 1 < end && bytes[i + 1] == b'.' {
                    legal &= i + 2 < end && bytes[i + 2] != b'/';
                }
            }
        }
    }
    legal &= end != 0 && bytes[end - 1] != b'/';
    assert_eq!(valid_components(bytes), legal);
}

/// A table reaches exactly as far as its head says, and other bytes are no table.
/// The search and the lists read it through checked slices. The list of the tables is
/// trusted, because the compiler writes it. The index comes from Finch and can be anything.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(34))]
pub(super) fn proof_packed_table_bounds() {
    use crate::batteries_sys::fs_rt::packed::{Table, listed};
    use finch_abi::packed::{HEAD, MAGIC};
    let mut bytes = kani::any::<[u8; HEAD + 8]>();
    // The packer never names more bytes than it wrote.
    let length = kani::any::<usize>() % (bytes.len() + 1);
    bytes[8..16].copy_from_slice(&(length as u64).to_le_bytes());
    let known = kani::any::<bool>();
    if known {
        bytes[..8].copy_from_slice(&MAGIC);
    } else {
        kani::assume(bytes[..8] != MAGIC);
    }
    let owned = Box::into_raw(Box::new(bytes));
    let list = [owned.cast::<u8>().cast_const(), core::ptr::null()];
    // SAFETY: Nothing changes the bytes before they are freed below, and they hold a
    // whole table, as far as its head says. The list has two addresses.
    // KANI: proof_packed_table_bounds
    let tables = unsafe { listed(list.as_ptr(), list.len()) };
    let index = kani::any::<i64>();
    let picked = Table::pick(&tables, index);
    let (table, none) = (Table::pick(&tables, 0), Table::pick(&tables, 1));
    let expected = if known { &bytes[..length] } else { &[] };
    assert!(
        table.contents() == expected,
        "a table is as long as its head says"
    );
    assert!(none.contents().is_empty(), "null is no table");
    assert!(
        index == 0 || picked.contents().is_empty(),
        "an index outside the list is no table"
    );
    #[cfg(kani)]
    kani::cover!(known && length == bytes.len(), "a whole table");
    #[cfg(kani)]
    kani::cover!(!known, "other bytes");
    #[cfg(kani)]
    kani::cover!(!(0..2).contains(&index), "an index outside the list");
    // SAFETY: The box above is freed once, and its slices are not used again.
    // KANI: proof_packed_table_bounds
    drop(unsafe { Box::from_raw(owned) });
}

/// Any two names for the same live inode must fail the truncate gate.
/// Native tests obtain the identities via same paths, symlinks and hard links.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_fs_copy_identity() {
    let source = (kani::any::<u64>(), kani::any::<u64>());
    let dest = (kani::any::<u64>(), kani::any::<u64>());
    assert!(!distinct_files(source, source));
    assert_eq!(
        distinct_files(source, dest),
        source.0 != dest.0 || source.1 != dest.1
    );
}
use crate::batteries_sys::http_rt::{
    BodyAccumulator, CURL_HTTP_VERSION_1_1, CURL_HTTP_VERSION_2_0, CURL_HTTP_VERSION_3,
    CURL_HTTP_VERSION_NONE, HeaderAccumulator, MAX_RESP_BODY_BYTES, SocketInterests, body_write_cb,
    clamp_http_status, curl_rc_to_u8, header_write_cb, map_curl_negotiated_version,
    map_http_version_pref, socket_cb,
};
use crate::batteries_sys::process_rt::{
    PROC_ERR_CLOSED, PROC_ERR_INVALID_INPUT, PROC_ERR_NOT_FOUND, PROC_ERR_PERMISSION_DENIED,
    clamp_pipe_read_max, encode_host_info_wire, encode_process_spawn_wire,
    encode_process_wait_wire, map_io_error_kind_code, parse_process_spec_wire,
};
use crate::batteries_sys::sqlite_rt::{
    SQLITE_OPEN_CREATE, SQLITE_OPEN_FULLMUTEX, SQLITE_OPEN_MEMORY, SQLITE_OPEN_READONLY,
    SQLITE_OPEN_READWRITE, map_sqlite_open_flags, resolve_sqlite_open_path, sqlite_blob_from_raw,
    sqlite_next_stmt_offset, sqlite_rc_to_u8, sqlite_text_from_raw,
};
use crate::batteries_sys::watch_rt::{
    VNODE_NOTE_ATTRIB, VNODE_NOTE_DELETE, VNODE_NOTE_EXTEND, VNODE_NOTE_RENAME, VNODE_NOTE_WRITE,
    clamp_timeout_ms_to_timespec, classify_vnode_fflags,
};
use crate::batteries_sys::wire_sys::{
    FS_ERR_ALREADY_EXISTS, FS_ERR_INVALID_INPUT, FS_ERR_IS_DIRECTORY, FS_ERR_NOT_FOUND,
    FS_ERR_OTHER, FS_ERR_PERMISSION_DENIED, FS_KIND_FILE, HTTP_VER_1_1, HTTP_VER_2, HTTP_VER_3,
    HTTP_VER_AUTO, SqlValue, WATCH_KIND_ATTRIB, WATCH_KIND_MODIFIED, WATCH_KIND_REMOVED,
    WATCH_KIND_RENAMED, WIRE_ERR, WIRE_OK, WireReader, WireWriter, encode_err_wire,
    encode_fs_list_dir, encode_fs_metadata_absent, encode_fs_metadata_present, encode_ok_wire,
    encode_utc_timestamp, extract_zoneinfo_tz, format_hex_128, fs_error_code,
    parse_watch_paths_wire, read_bytes_handle, read_string_handle, validate_http_header_pair,
    validate_http_method, validate_http_url, validate_no_nul, validate_non_empty_path,
    validate_tz_name,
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

    // Read back a real byte array and a string from their live handles.
    #[cfg(kani)]
    {
        use crate::batteries::wire::alloc_u8_array_from_parts;
        use crate::collections::array::array_free_storage_only;
        use crate::collections::string::{string_free_storage_only, string_from_str};

        let p0: u8 = kani::any();
        let p1: u8 = kani::any();
        let arr = alloc_u8_array_from_parts(&[p0], &[p1]);
        assert!(!arr.is_null());
        // SAFETY: `arr` is a live, uniquely owned `Array<UInt8>` freed exactly once below;
        // `s_obj` is a live `String` buffer freed exactly once below.
        unsafe {
            let got = read_bytes_handle(arr.cast_const());
            assert_eq!(got.len(), 2);
            assert_eq!(got[0], p0);
            assert_eq!(got[1], p1);
            array_free_storage_only(arr);

            let s_obj = string_from_str("hi").cast::<ObjHeader>();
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
}

/// Proves filesystem permission mode validation, metadata 27-byte layout, error code mapping,
/// path/affix validation, directory list framing, and 128-bit hex formatting.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(36))]
pub(super) fn proof_batt_sys_fs_op_validation_and_metadata() {
    let mode: i64 = kani::any();
    match permissions(mode) {
        Ok(bits) => {
            assert!(mode >= 0);
            assert_eq!(bits, (mode as u32) & 0o7777);
        }
        Err(_) => {
            assert!(mode < 0);
        }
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

/// Proves watch timeout conversion, symbolic vnode `fflags` classification, and
/// bounded path wire decoding without panics.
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

    let sym_flags: u32 = kani::any();
    let kind = classify_vnode_fflags(sym_flags);
    assert!((1..=5).contains(&kind));

    assert_eq!(parse_watch_paths_wire(&[]), Ok(Vec::new()));
    assert!(parse_watch_paths_wire(&[0, 0, 0, 2, 0, 0]).is_err());
}

/// Proves UTC 12-byte big-endian timestamp encoding, pre-epoch sign normalization,
/// and strict TZif path traversal rejection directly in CBMC.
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

    // Path traversal, leading slash, NUL, and empty names MUST be rejected.
    assert!(validate_tz_name("").is_err());
    assert!(validate_tz_name("/etc/passwd").is_err());
    assert!(validate_tz_name("../a").is_err());
    assert!(validate_tz_name("a/../b").is_err());
    assert!(validate_tz_name("UT\0C").is_err());
    assert!(validate_tz_name("UTC").is_ok());
    assert!(validate_tz_name("US/East").is_ok());

    assert_eq!(extract_zoneinfo_tz("/x/zoneinfo/UTC"), Some("UTC"));
    assert_eq!(extract_zoneinfo_tz("/x/zoneinfo/../etc"), None);
    assert_eq!(normalize_tz_env_value(":UTC"), Some("UTC"));
}

/// A decoder cannot overwrite unread input or resume after EOF. Positive
/// requests always produce a bounded output window.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(8))]
pub(super) fn proof_streaming_codec_window() {
    use crate::batteries::codec_input::{Feed, WINDOW, read_size};
    use std::io::BufRead;
    let input: [u8; 3] = kani::any();
    let consumed: usize = kani::any();
    let limit: i64 = kani::any();
    let mut source = Feed::default();
    assert!(source.offer(&input));
    assert!(!source.offer(&[]));
    source.consume(consumed);
    if consumed < input.len() {
        assert!(!source.offer(&input));
        let result = source.fill_buf();
        assert!(result.is_ok());
        let bytes = result.unwrap_or_default();
        assert_eq!(bytes.len(), input.len() - consumed);
        assert_eq!(bytes[0], input[consumed]);
        let left = bytes.len();
        source.consume(left);
    }
    assert!(source.offer(&[]));
    assert!(!source.offer(&input));
    assert!(source.fill_buf().is_ok_and(|bytes| bytes.is_empty()));
    let size = read_size(limit);
    assert_eq!(size.is_some(), limit > 0);
    if let Some(bytes) = size {
        assert!(bytes > 0 && bytes <= WINDOW && bytes as i64 <= limit);
    }
}

/// Model the request budget transitions shared by SQLite and HTTP.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_sqlite_wait_budget() {
    use crate::batteries_sys::sqlite_rt::{
        sqlite_busy_cap, sqlite_must_stop, sqlite_outcome_is_unknown,
    };
    use crate::scope::deadline::limit_millis;
    let local: i32 = kani::any();
    let remaining: i64 = kani::any();
    let task_waits: bool = kani::any();
    let cap = sqlite_busy_cap(local, Some(remaining), task_waits);
    let timeout = limit_millis(i64::from(local), Some(remaining));
    assert_eq!(cap.is_none(), remaining <= 0);
    assert_eq!(timeout.is_none(), remaining <= 0);
    if let (Some(cap), Some(timeout)) = (cap, timeout) {
        assert!(timeout > 0 && cap >= 0);
        assert!(timeout <= remaining);
        if local > 0 && !task_waits {
            assert!(cap > 0 && cap <= local);
            assert_eq!(i64::from(cap), timeout);
        } else {
            assert_eq!(cap, 0, "SQLite does not wait if the task does");
        }
        #[cfg(kani)]
        {
            kani::cover!(local > 0 && task_waits, "the task waits instead");
            kani::cover!(cap > 0 && cap < local, "the deadline is earlier");
        }
    }
    assert_eq!(limit_millis(i64::from(local), None), Some(i64::from(local)));
    // Without a deadline SQLite waits for its own timeout, unless the task waits.
    let own = if task_waits { 0 } else { local.max(0) };
    assert_eq!(
        sqlite_busy_cap(local, None, task_waits),
        Some(own),
        "SQLite does not wait if the task does"
    );
    // A statement can stop at any time until it stores its changes.
    let is_wanted: bool = kani::any();
    let commits: bool = kani::any();
    let rc: i32 = kani::any();
    let stops = sqlite_must_stop(is_wanted, commits);
    assert!(!(stops && commits), "a write that is stored is not stopped");
    assert_eq!(
        stops,
        is_wanted && !commits,
        "a statement that stores nothing yet can stop"
    );
    let is_unknown = sqlite_outcome_is_unknown(rc, commits);
    assert!(
        commits || !is_unknown,
        "before the commit nothing is stored"
    );
    assert!(
        is_unknown || !commits || (rc as u8 != 9 && rc as u8 != 10),
        "nobody knows how a commit ends that the disk failed"
    );
}

/// Proves SQLite open flags mapping (`SQLITE_OPEN_FULLMUTEX`), return code clamping,
/// path resolution, and the production `unsafe` raw column marshaling kernels directly.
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

    // Every extended SQLite error keeps its primary code, and a violated
    // constraint keeps its sort instead. None of these
    // results can impersonate a bridge validation or transport error.
    let rc: i32 = kani::any();
    let primary = rc as u8;
    let encoded = sqlite_rc_to_u8(rc);
    assert!(encoded > 0 && encoded < 0xf8);
    let sort = (rc >> 8) as u8;
    if primary == 5 && sort == 2 {
        assert!(encoded == 199, "a conflict is no ordinary lock");
    } else if primary == 19 && sort > 0 && sort < 48 {
        assert!(
            encoded == 200 + sort,
            "a violated constraint keeps its sort"
        );
    } else if primary > 0 && primary < 0xf8 {
        assert_eq!(encoded, primary);
    }
    #[cfg(kani)]
    {
        kani::cover!(rc > 0xff && encoded == 5, "extended SQLITE_BUSY");
        kani::cover!(primary >= 0xf8, "SQLite code in the reserved range");
        kani::cover!(encoded == 208, "SQLITE_CONSTRAINT_UNIQUE");
        kani::cover!(encoded == 199, "SQLITE_BUSY_SNAPSHOT");
    }

    assert_eq!(resolve_sqlite_open_path("", 2), Ok(":memory:"));
    assert!(resolve_sqlite_open_path("", 0).is_err());
    assert!(resolve_sqlite_open_path("a\0b", 0).is_err());
    assert_eq!(resolve_sqlite_open_path("a.db", 0), Ok("a.db"));

    // Directly prove production `unsafe` SQLite column marshaling kernels.
    // SAFETY: Null pointer and negative lengths are explicitly guarded.
    assert_eq!(
        unsafe { sqlite_text_from_raw(core::ptr::null(), 4) },
        Some(SqlValue::Text(String::new()))
    );
    // SAFETY: Negative length is clamped to 0 before any pointer dereference.
    assert_eq!(
        unsafe { sqlite_text_from_raw(b"ok".as_ptr(), -1) },
        Some(SqlValue::Text(String::new()))
    );
    let txt = *b"hi";
    // SAFETY: `txt` is valid for reads of 2 bytes.
    assert_eq!(
        unsafe { sqlite_text_from_raw(txt.as_ptr(), 2) },
        Some(SqlValue::Text("hi".to_owned()))
    );
    let bad = [0xff_u8, b'A'];
    // SAFETY: `bad` is valid for reads of 2 bytes.
    let refused = unsafe { sqlite_text_from_raw(bad.as_ptr(), 2) }.is_none();
    assert!(refused, "SQLite text that is not UTF-8 is refused");
    // SAFETY: Null pointer and negative lengths are explicitly guarded.
    assert_eq!(
        unsafe { sqlite_blob_from_raw(core::ptr::null(), 4) },
        SqlValue::Blob(Vec::new())
    );
    let blob: [u8; 3] = [1, 2, 3];
    // SAFETY: `blob` is valid for reads of 3 bytes.
    assert_eq!(
        unsafe { sqlite_blob_from_raw(blob.as_ptr().cast(), 3) },
        SqlValue::Blob(vec![1, 2, 3])
    );

    let sql_buf = b"SELECT 1;";
    assert_eq!(
        sqlite_next_stmt_offset(sql_buf.len(), 0, sql_buf, core::ptr::null()),
        sql_buf.len()
    );
    // SAFETY: `sql_buf.as_ptr().add(6)` is in-bounds of `sql_buf`.
    let mid_tail = unsafe { sql_buf.as_ptr().add(6).cast::<core::ffi::c_char>() };
    assert_eq!(
        sqlite_next_stmt_offset(sql_buf.len(), 0, sql_buf, mid_tail),
        6
    );
}

/// Proves HTTP method/URL/header injection guards, version preference & negotiated
/// version mapping, status clamping and the request wire. Each libcurl callback has a proof
/// of its own, because one proof of everything needs more than 20 GB.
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

    assert!(validate_http_method("GET").is_ok());
    assert!(validate_http_method("G\r\n").is_err());
    assert!(validate_http_url("http://a").is_ok());
    assert!(validate_http_url("file:///x").is_err());
    assert!(validate_http_header_pair("X-A", b"ok\xe9").is_ok());
    assert!(validate_http_header_pair("X\r\n", b"ok").is_err());

    // Exactly two bytes follow the length. Reject both truncation and
    // trailing bytes for every other declared length.
    let mut wire = [0_u8; 20];
    wire[0] = HTTP_VER_1_1;
    let len: u32 = kani::any();
    wire[14..18].copy_from_slice(&len.to_be_bytes());
    wire[18] = kani::any();
    wire[19] = kani::any();
    match crate::batteries_sys::wire_sys::parse_http_request_wire(&wire) {
        Ok(spec) => {
            assert_eq!(len, 2);
            assert_eq!(spec.body, &wire[18..]);
            assert_eq!(spec.body.as_ptr(), wire[18..].as_ptr());
        }
        Err(_) => assert_ne!(len, 2),
    }
}

/// Proves that the production `unsafe` `socket_cb` keeps one entry for a socket and
/// forgets a removed one.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(6))]
pub(super) fn proof_batt_sys_http_socket_callback() {
    let mut interests = SocketInterests::default();
    let (first, second): (i32, i32) = (kani::any(), kani::any());
    for what in [first, second] {
        // SAFETY: `interests` is live and has no other user during the call.
        let code = unsafe {
            socket_cb(
                core::ptr::null_mut(),
                7,
                what,
                (&raw mut interests).cast(),
                core::ptr::null_mut(),
            )
        };
        assert_eq!(code, 0);
        let expected = [(7, what & 3)];
        let known = if what & 3 == 0 { 0 } else { 1 };
        assert!(
            interests.as_slice() == &expected[..known],
            "one entry for each socket that curl waits for"
        );
    }
    #[cfg(kani)]
    kani::cover!(
        first & 3 != 0 && second & 3 != 0,
        "a waiting socket changes its interest"
    );
}

/// Proves the production `unsafe` `body_write_cb`: its guards, both limits and the bytes.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(6))]
pub(super) fn proof_batt_sys_http_body_callback() {
    // Re-derive raw `userdata` pointers after each direct access to `body_acc`
    // so Stacked Borrows stays valid across calls.
    let mut body_acc = BodyAccumulator::default();
    // SAFETY: Null pointer returns 0 before any dereference.
    assert_eq!(
        unsafe {
            body_write_cb(
                core::ptr::null(),
                1,
                4,
                core::ptr::addr_of_mut!(body_acc).cast(),
            )
        },
        0
    );
    // SAFETY: Overflow (`usize::MAX * 2`) returns 0 before any dereference.
    assert_eq!(
        unsafe {
            body_write_cb(
                b"x".as_ptr(),
                usize::MAX,
                2,
                core::ptr::addr_of_mut!(body_acc).cast(),
            )
        },
        0
    );
    // SAFETY: Overflow check occurs before `from_raw_parts`.
    assert_eq!(
        unsafe {
            body_write_cb(
                b"x".as_ptr(),
                1,
                MAX_RESP_BODY_BYTES + 1,
                core::ptr::addr_of_mut!(body_acc).cast(),
            )
        },
        0
    );
    assert!(body_acc.overflowed);
    body_acc.overflowed = false;
    let payload = *b"ok";
    // SAFETY: `payload` is valid for reads of 2 bytes and `body_acc` is uniquely borrowed.
    assert_eq!(
        unsafe {
            body_write_cb(
                payload.as_ptr(),
                1,
                2,
                core::ptr::addr_of_mut!(body_acc).cast(),
            )
        },
        2
    );
    assert_eq!(body_acc.bytes, b"ok");
    let cap: u8 = kani::any();
    body_acc.max_bytes = Some(usize::from(cap));
    // SAFETY: The payload still has two readable bytes. The call borrows
    // the accumulator exclusively and cannot retain the slice.
    let written = unsafe {
        body_write_cb(
            payload.as_ptr(),
            1,
            2,
            core::ptr::addr_of_mut!(body_acc).cast(),
        )
    };
    assert_eq!(written, if cap < 4 { 0 } else { 2 });
    assert_eq!(body_acc.overflowed, cap < 4);
    assert_eq!(body_acc.bytes.len(), 2 + written);
}

/// Proves the guards of the production `unsafe` `header_write_cb`, and that a value keeps
/// bytes that are not UTF-8.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(6))]
pub(super) fn proof_batt_sys_http_header_value() {
    // Re-derive raw `userdata` pointers after each direct access to `hdr_acc`
    // so Stacked Borrows stays valid across calls.
    let mut hdr_acc = HeaderAccumulator::default();
    // SAFETY: Null pointer returns 0 before any dereference.
    assert_eq!(
        unsafe {
            header_write_cb(
                core::ptr::null(),
                1,
                4,
                core::ptr::addr_of_mut!(hdr_acc).cast(),
            )
        },
        0
    );
    // SAFETY: `size * nmemb` overflow returns 0 before any dereference.
    assert_eq!(
        unsafe {
            header_write_cb(
                b"x".as_ptr(),
                usize::MAX,
                2,
                core::ptr::addr_of_mut!(hdr_acc).cast(),
            )
        },
        0
    );
    // Bytes that are not UTF-8 are a value.
    let h1 = *b"X:\xe9\r\n";
    // SAFETY: `h1` is valid for reads of 5 bytes and `hdr_acc` is uniquely borrowed.
    assert_eq!(
        unsafe {
            header_write_cb(
                h1.as_ptr(),
                1,
                h1.len(),
                core::ptr::addr_of_mut!(hdr_acc).cast(),
            )
        },
        h1.len()
    );
    assert_eq!(hdr_acc.headers.len(), 1);
    assert!(hdr_acc.fault.is_none());
    let value = &hdr_acc.headers[0].1;
    assert!(
        value.len() == 1 && value[0] == 0xe9,
        "a value keeps its bytes"
    );
}

/// Proves that `header_write_cb` reports a line that is no header, and that the status line
/// of the next response forgets the headers and the report.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(9))]
pub(super) fn proof_batt_sys_http_header_reset() {
    let mut hdr_acc = HeaderAccumulator::default();
    let has_header: bool = kani::any();
    if has_header {
        hdr_acc.headers.push((String::new(), Vec::new()));
    }
    // A line without a name is no header.
    let odd = [b':', b'x', b'y'];
    // SAFETY: `odd` is valid for reads of 3 bytes and `hdr_acc` is uniquely borrowed.
    let taken = unsafe {
        header_write_cb(
            odd.as_ptr(),
            1,
            odd.len(),
            core::ptr::addr_of_mut!(hdr_acc).cast(),
        )
    };
    assert_eq!(taken, odd.len());
    assert!(
        hdr_acc.headers.len() == usize::from(has_header) && hdr_acc.fault.is_some(),
        "a header that is left out is reported"
    );
    #[cfg(kani)]
    kani::cover!(has_header, "a status line follows a header and a report");
    let redir = *b"HTTP/1.1";
    // SAFETY: `redir` is valid for reads of 8 bytes; status line resets headers.
    assert_eq!(
        unsafe {
            header_write_cb(
                redir.as_ptr(),
                1,
                redir.len(),
                core::ptr::addr_of_mut!(hdr_acc).cast(),
            )
        },
        redir.len()
    );
    assert!(hdr_acc.headers.is_empty() && hdr_acc.fault.is_none());
}

/// Proves process wire validation, bounds clamping, error code mapping, and
/// fixed-size response encoders, and the byte lengths and PID in host information.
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

    // The path length counts UTF-8 bytes. Include a non-ASCII character so
    // a change to character counts cannot silently break the Finch reader.
    let pid: u32 = kani::any();
    let wire = encode_host_info_wire("os", pid, "/π");
    assert!(wire.is_ok());
    if let Ok(bytes) = wire {
        assert_eq!(bytes.len(), 18);
        assert_eq!(bytes[0], WIRE_OK);
        assert_eq!(&bytes[1..7], &[0, 0, 0, 2, b'o', b's']);
        assert_eq!(&bytes[7..11], &pid.to_be_bytes());
        assert_eq!(&bytes[11..15], &[0, 0, 0, 3]);
        assert_eq!(&bytes[15..], "/π".as_bytes());
    }

    assert!(parse_process_spec_wire(&[]).is_err());
}

/// Runs every Kani proof harness in this module as a concrete smoke test under `kani-check`.
#[cfg(all(feature = "kani-check", not(kani)))]
pub fn run_smoke_proofs() {
    proof_zip_inflate_progress();
    proof_spawn_directory_action();
    proof_process_capture_budget();
    proof_fs_copy_identity();
    proof_fs_root_components();
    proof_packed_table_bounds();
    proof_batt_sys_u8_array_and_string_handles();
    proof_batt_sys_fs_op_validation_and_metadata();
    proof_batt_sys_watch_wire_and_diff();
    proof_watch_loss_requires_rescan();
    proof_batt_sys_datetime_and_tz_validation();
    proof_streaming_codec_window();
    proof_sqlite_wait_budget();
    proof_batt_sys_sqlite_tlv_and_flags();
    proof_batt_sys_http_wire_and_headers();
    proof_batt_sys_http_socket_callback();
    proof_batt_sys_http_body_callback();
    proof_batt_sys_http_header_value();
    proof_batt_sys_http_header_reset();
    proof_batt_sys_process_wire_and_validation();

    // Run full ARC teardown under the native and Miri schedulers.
    use crate::arc::header::rt_rc_dec;
    use crate::batteries_sys::wire_sys::alloc_u8_array_handle;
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

/// The new total is charged once for all pipes, with no wrapping.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_process_capture_budget() {
    use crate::batteries_sys::process_rt::charge;
    let used = kani::any::<usize>();
    let add = kani::any::<usize>();
    let limit = kani::any::<usize>();
    let sum = used as u128 + add as u128;
    assert_eq!(
        charge(used, add, limit),
        (sum <= limit as u128).then_some(sum as usize)
    );
}

/// Exercise the production C action adapter. Only the OS operation is
/// substituted. The stand-in writes exactly one byte of caller storage.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_spawn_directory_action() {
    use crate::batteries_sys::process_rt::directory_action;
    type Action = libc::posix_spawn_file_actions_t;
    unsafe extern "C" fn apply(dst: *mut Action, path: *const libc::c_char) -> libc::c_int {
        // SAFETY: the harness supplies a writable byte and a live C string.
        let first = unsafe { path.cast::<u8>().read() };
        // SAFETY: the caller grants an exclusive byte to the mock adapter.
        unsafe {
            dst.cast::<u8>().write(first);
        }
        if first == b'x' { libc::EACCES } else { 0 }
    }
    let mut byte = 0u8;
    let ptr = std::ptr::from_mut(&mut byte).cast::<Action>();
    let bytes = [kani::any::<u8>().max(1), 0];
    let root = std::ffi::CStr::from_bytes_with_nul(&bytes).unwrap_or_default();
    let empty = std::ffi::CStr::from_bytes_with_nul(&bytes[1..]).unwrap_or_default();
    let expected = if bytes[0] == b'x' {
        Err(libc::EACCES)
    } else {
        Ok(())
    };
    // SAFETY: apply reads the first path byte and writes one output byte
    // when both inputs pass the production guards. No OS handles are used.
    unsafe {
        assert_eq!(
            directory_action(std::ptr::null_mut(), root, apply),
            Err(libc::EINVAL)
        );
        assert_eq!(directory_action(ptr, empty, apply), Err(libc::EINVAL));
        assert_eq!(directory_action(ptr, root, apply), expected);
    }
    assert_eq!(byte, bytes[0]);
}

/// An incoming duplicate is free. An overrun, including one reported by
/// the kernel before the first record, invalidates the entire batch.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_watch_loss_requires_rescan() {
    use crate::batteries_sys::watch_rt::requires_rescan;
    let used = kani::any::<usize>();
    let capacity = kani::any::<usize>();
    let duplicate = kani::any::<bool>();
    let overflow = kani::any::<bool>();
    let rescan = requires_rescan(used, capacity, duplicate, overflow);
    if overflow {
        assert!(rescan);
    } else if duplicate {
        assert!(!rescan);
    } else {
        assert_eq!(rescan, used as u128 + 1 > capacity as u128);
    }
}
