//! Comprehensive native + Miri verification suite for Wave 1C `batteries_sys`:
//! - Direct filesystem and temporary resource operations
//! - `rt_watch_poll` (real macOS `kqueue` `EVFILT_VNODE` + snapshot diffing)
//! - `rt_datetime_now_utc` & `rt_datetime_read_tzif` and `rt_datetime_system_tz` (real UTC & TZif)
//! - `rt_sqlite_open` / `close` / `query` (real `-lsqlite3` TLV + batch)
//! - `rt_http_exchange` (real `-lcurl` against local HTTP server)
//! - Concrete smoke execution of every Kani proof in `src/kani_proofs/batteries_sys.rs`.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use finch_rt::batteries_sys;

use finch_abi::{EMPTY_OBJ_HANDLE, ObjHeader};
use finch_rt::arc::header::rt_rc_dec;
use finch_rt::collections::string::string_from_str;

use batteries_sys::http_rt::{
    BodyAccumulator, HeaderAccumulator, MAX_RESP_BODY_BYTES, body_write_cb, header_write_cb,
};
use batteries_sys::sqlite_rt::{
    SQL_BRIDGE_INPUT, sqlite_blob_from_raw, sqlite_next_stmt_offset, sqlite_text_from_raw,
};
#[cfg(miri)]
use batteries_sys::wire_sys::FS_ERR_OTHER;
#[cfg(not(miri))]
use batteries_sys::wire_sys::{
    FS_ERR_ALREADY_EXISTS, FS_ERR_IS_DIRECTORY, FS_ERR_NOT_FOUND, FS_KIND_DIR, FS_KIND_FILE,
    FS_KIND_SYMLINK, HTTP_VER_AUTO, SQL_TAG_BLOB, SQL_TAG_FLOAT, SQL_TAG_INT, SQL_TAG_NULL,
    SQL_TAG_TEXT, WireReader,
};
use batteries_sys::wire_sys::{
    FS_ERR_INVALID_INPUT, HTTP_VER_1_1, SqlValue, WIRE_ERR, WIRE_OK, WireWriter,
    alloc_u8_array_handle, encode_sql_params_wire, read_bytes_handle,
};
use batteries_sys::{
    fs_rt::*, rt_datetime_now_utc, rt_datetime_read_tzif, rt_datetime_system_tz, rt_http_exchange,
    rt_sqlite_close, rt_sqlite_dispose, rt_sqlite_open, rt_sqlite_query, rt_sqlite_rollback,
    rt_watch_poll,
};

/// Owned RC=1 Finch handle guard that releases the handle via `rt_rc_dec` on drop.
struct OwnedHandle(*mut ObjHeader);

impl OwnedHandle {
    fn from_str(s: &str) -> Self {
        Self(string_from_str(s).cast::<ObjHeader>())
    }

    fn from_bytes(bytes: &[u8]) -> Self {
        Self(alloc_u8_array_handle(bytes))
    }

    fn take(raw: *mut ObjHeader) -> Self {
        Self(raw)
    }

    fn as_const(&self) -> *const ObjHeader {
        self.0.cast_const()
    }

    fn to_bytes(&self) -> Vec<u8> {
        // SAFETY: `self.0` is null or a live RC=1 Finch handle owned by `self`.
        unsafe { read_bytes_handle(self.0.cast_const()) }
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is a live owned Finch handle.
            unsafe {
                rt_rc_dec(self.0);
            }
            self.0 = EMPTY_OBJ_HANDLE;
        }
    }
}

fn build_http_req_wire(
    version_pref: u8,
    follow_redirects: bool,
    timeout_ms: i64,
    headers: &[(&str, &str)],
    body: &[u8],
) -> Vec<u8> {
    let mut w = WireWriter::with_capacity(64 + body.len());
    w.push_u8(version_pref);
    w.push_u8(u8::from(follow_redirects));
    w.push_i64_be(timeout_ms);
    w.push_u32_be(headers.len() as u32);
    for (k, v) in headers {
        w.push_len_prefixed_str(k).unwrap();
        w.push_len_prefixed_str(v).unwrap();
    }
    w.push_len_prefixed_bytes(body).unwrap();
    w.into_vec()
}

fn build_watch_paths_wire(paths: &[&str]) -> Vec<u8> {
    let mut w = WireWriter::with_capacity(64);
    w.push_u32_be(paths.len() as u32);
    for p in paths {
        w.push_len_prefixed_str(p).unwrap();
    }
    w.into_vec()
}

// ---------------------------------------------------------------------------
// Miri-Safe Cross-Platform C-ABI & Wire Tests (Run under both Native & Miri!)
// ---------------------------------------------------------------------------

#[test]
fn miri_safe_fs_c_abi_and_validation() {
    // Invalid permission modes fail before contacting the OS.
    let p = OwnedHandle::from_str("/tmp/ignored");
    let res = OwnedHandle::take(unsafe { rt_fs_set_permissions(p.as_const(), -1) });
    assert_eq!(res.to_bytes()[0..2], [WIRE_ERR, FS_ERR_INVALID_INPUT]);

    // NUL byte in path -> err_code 5
    let bad_p = OwnedHandle::from_str("abc\0def");
    let res = OwnedHandle::take(unsafe { rt_fs_read_bytes(bad_p.as_const()) });
    assert_eq!(res.to_bytes()[0..2], [WIRE_ERR, FS_ERR_INVALID_INPUT]);

    // system_temp_dir: real OS path natively, honest unavailable error under Miri
    let tmp = OwnedHandle::take(unsafe { rt_fs_system_temp_dir() });
    let tmp_bytes = tmp.to_bytes();
    #[cfg(not(miri))]
    {
        assert_eq!(tmp_bytes[0], WIRE_OK);
        assert!(tmp_bytes.len() > 1);
    }
    #[cfg(miri)]
    {
        assert_eq!(tmp_bytes[0..2], [WIRE_ERR, FS_ERR_OTHER]);
    }

    // Invalid create_temp prefix containing '/' -> err_code 5
    let bad_prefix = OwnedHandle::from_str("../escape");
    let res = OwnedHandle::take(unsafe {
        rt_fs_create_temp_file(EMPTY_OBJ_HANDLE, bad_prefix.as_const(), EMPTY_OBJ_HANDLE)
    });
    assert_eq!(res.to_bytes()[0..2], [WIRE_ERR, FS_ERR_INVALID_INPUT]);
}

#[test]
fn miri_safe_datetime_and_tz_validation() {
    let now = OwnedHandle::take(unsafe { rt_datetime_now_utc() });
    let bytes = now.to_bytes();
    assert_eq!(bytes.len(), 12);
    let sec = i64::from_be_bytes(bytes[0..8].try_into().unwrap());
    let nsec = u32::from_be_bytes(bytes[8..12].try_into().unwrap());
    #[cfg(not(miri))]
    assert!(sec >= 1_600_000_000, "unexpected UTC sec={sec}");
    #[cfg(miri)]
    assert_eq!(sec, 0);
    assert!(nsec < 1_000_000_000, "unexpected UTC nsec={nsec}");

    // detect system timezone
    let sys_tz = OwnedHandle::take(unsafe { rt_datetime_system_tz() });
    let tz_bytes = sys_tz.to_bytes();
    assert_eq!(tz_bytes[0], WIRE_OK);
    let tz_str = std::str::from_utf8(&tz_bytes[1..]).unwrap();
    assert!(!tz_str.is_empty());

    // reject path traversal, leading slash, NUL, empty
    for bad in [
        "",
        "/etc/passwd",
        "../etc/passwd",
        "America/../UTC",
        "UTC\0x",
    ] {
        let h = OwnedHandle::from_str(bad);
        let r = OwnedHandle::take(unsafe { rt_datetime_read_tzif(h.as_const()) });
        let rb = r.to_bytes();
        assert_eq!(rb[0], WIRE_ERR, "expected error for bad tz `{bad:?}`");
        assert_eq!(rb[1], FS_ERR_INVALID_INPUT);
    }

    // valid UTC TZif (real file natively; honest unavailable error under Miri)
    let utc = OwnedHandle::from_str("UTC");
    let tzif = OwnedHandle::take(unsafe { rt_datetime_read_tzif(utc.as_const()) });
    let tb = tzif.to_bytes();
    #[cfg(not(miri))]
    {
        assert_eq!(tb[0], WIRE_OK);
        assert!(tb.len() >= 5);
        assert_eq!(&tb[1..5], b"TZif");
    }
    #[cfg(miri)]
    {
        assert_eq!(tb[0..2], [WIRE_ERR, FS_ERR_OTHER]);
    }
}

#[test]
fn miri_safe_watch_sqlite_http_c_abi_stubs_and_errors() {
    // Watch: empty wire returns [1, 0, 0, 0, 0]
    let w_empty = OwnedHandle::take(unsafe { rt_watch_poll(EMPTY_OBJ_HANDLE, 0) });
    assert_eq!(w_empty.to_bytes(), vec![WIRE_OK, 0, 0, 0, 0]);

    // Watch: malformed truncated wire returns err_code 5
    let bad_wire = OwnedHandle::from_bytes(&[0, 0, 0, 2, 0, 0]);
    let w_bad = OwnedHandle::take(unsafe { rt_watch_poll(bad_wire.as_const(), 0) });
    assert_eq!(w_bad.to_bytes()[0..2], [WIRE_ERR, FS_ERR_INVALID_INPUT]);

    // SQLite: invalid open flags
    let mem = OwnedHandle::from_str(":memory:");
    let s_bad_flag = OwnedHandle::take(unsafe { rt_sqlite_open(mem.as_const(), 99) });
    assert_eq!(s_bad_flag.to_bytes()[0..2], [WIRE_ERR, SQL_BRIDGE_INPUT]);

    // SQLite: open in-memory + query + close (real -lsqlite3 natively; honest unavailable error under Miri)
    let s_open = OwnedHandle::take(unsafe { rt_sqlite_open(EMPTY_OBJ_HANDLE, 2) });
    let open_b = s_open.to_bytes();
    #[cfg(not(miri))]
    {
        assert_eq!(open_b[0], WIRE_OK);
        assert_eq!(open_b.len(), 9);
        let db_id = i64::from_be_bytes(open_b[1..9].try_into().unwrap());
        assert!(db_id > 0);

        let sql = OwnedHandle::from_str("SELECT ?1 AS val");
        let params_vec = encode_sql_params_wire(&[SqlValue::Int(77)]).unwrap();
        let params = OwnedHandle::from_bytes(&params_vec);
        let q = OwnedHandle::take(unsafe {
            rt_sqlite_query(db_id, sql.as_const(), params.as_const(), 1)
        });
        let qb = q.to_bytes();
        assert_eq!(qb[0], WIRE_OK);
        let mut r = WireReader::new(&qb[1..]);
        let _changes = r.read_i64_be().unwrap();
        let _ = r.read_u8().unwrap();
        let _rowid = r.read_i64_be().unwrap();
        assert_eq!(r.read_u32_be().unwrap(), 1);
        assert_eq!(r.read_len_prefixed_str().unwrap(), "val");
        assert_eq!(r.read_u32_be().unwrap(), 1);
        assert_eq!(r.read_u8().unwrap(), SQL_TAG_INT);
        assert_eq!(r.read_i64_be().unwrap(), 77);

        let s_close = OwnedHandle::take(unsafe { rt_sqlite_close(db_id) });
        assert_eq!(s_close.to_bytes(), vec![WIRE_OK]);
    }
    #[cfg(miri)]
    {
        use batteries_sys::sqlite_rt::SQL_BRIDGE_FAILURE;
        assert_eq!(open_b[0..2], [WIRE_ERR, SQL_BRIDGE_FAILURE]);
        let sql = OwnedHandle::from_str("SELECT ?1 AS val");
        let params_vec = encode_sql_params_wire(&[SqlValue::Int(77)]).unwrap();
        let params = OwnedHandle::from_bytes(&params_vec);
        let q =
            OwnedHandle::take(unsafe { rt_sqlite_query(1, sql.as_const(), params.as_const(), 1) });
        assert_eq!(q.to_bytes()[0..2], [WIRE_ERR, SQL_BRIDGE_FAILURE]);
        let s_close = OwnedHandle::take(unsafe { rt_sqlite_close(1) });
        assert_eq!(s_close.to_bytes()[0..2], [WIRE_ERR, SQL_BRIDGE_FAILURE]);
    }

    // SAFETY: Disposal accepts any scalar ID and retains no Finch storage.
    // This covers the OS-free stub under Miri and an absent ID natively.
    assert_eq!(unsafe { rt_sqlite_dispose(-1) }, 0);
    // SAFETY: As for disposal.
    assert_eq!(unsafe { rt_sqlite_rollback(-1) }, 0);

    // HTTP: reject header injection, invalid scheme, invalid method
    let get = OwnedHandle::from_str("GET");
    let bad_url = OwnedHandle::from_str("file:///etc/passwd");
    let req_ok = OwnedHandle::from_bytes(&build_http_req_wire(HTTP_VER_1_1, false, 1000, &[], b""));
    let h_bad_url = OwnedHandle::take(unsafe {
        rt_http_exchange(get.as_const(), bad_url.as_const(), req_ok.as_const())
    });
    assert_eq!(h_bad_url.to_bytes()[0..2], [WIRE_ERR, FS_ERR_INVALID_INPUT]);

    let ok_url = OwnedHandle::from_str("http://127.0.0.1:9/");
    let bad_hdr_req = OwnedHandle::from_bytes(&build_http_req_wire(
        HTTP_VER_1_1,
        false,
        1000,
        &[("X-Test", "bad\r\nInjected: 1")],
        b"",
    ));
    let h_bad_hdr = OwnedHandle::take(unsafe {
        rt_http_exchange(get.as_const(), ok_url.as_const(), bad_hdr_req.as_const())
    });
    assert_eq!(h_bad_hdr.to_bytes()[0..2], [WIRE_ERR, FS_ERR_INVALID_INPUT]);

    #[cfg(miri)]
    {
        // Under Miri, non-empty watch and libcurl HTTP FFI honestly report unavailability.
        let w_wire = OwnedHandle::from_bytes(&build_watch_paths_wire(&["/tmp/miri_file"]));
        let w_res = OwnedHandle::take(unsafe { rt_watch_poll(w_wire.as_const(), 10) });
        assert_eq!(w_res.to_bytes()[0..2], [WIRE_ERR, FS_ERR_OTHER]);

        let post = OwnedHandle::from_str("POST");
        let req_echo = OwnedHandle::from_bytes(&build_http_req_wire(
            HTTP_VER_1_1,
            true,
            5000,
            &[("Accept", "*/*")],
            b"miri-body",
        ));
        let h_unavail = OwnedHandle::take(unsafe {
            rt_http_exchange(post.as_const(), ok_url.as_const(), req_echo.as_const())
        });
        assert_eq!(h_unavail.to_bytes()[0..2], [WIRE_ERR, FS_ERR_OTHER]);
    }
}

#[test]
fn http_upload_borrows_validated_headers_and_binary_body_from_the_request() {
    use batteries_sys::wire_sys::parse_http_request_wire;
    let headers = [("X-Test", "sample"), ("X-Empty", "")];
    let payload = b"\x00\r\n\xff";
    let wire = build_http_req_wire(HTTP_VER_1_1, false, 800, &headers, payload);
    let spec = parse_http_request_wire(&wire).unwrap();
    let sent = headers.map(|(key, value)| (key, value.as_bytes()));
    assert_eq!(spec.headers, sent);
    for (key, value) in spec.headers {
        assert!(wire.as_ptr_range().contains(&key.as_ptr()));
        assert!(wire.as_ptr_range().contains(&value.as_ptr()));
    }
    assert_eq!(spec.body, payload);
    assert!(std::ptr::eq(spec.body, &wire[wire.len() - payload.len()..]));
    assert!(parse_http_request_wire(&wire[..wire.len() - 1]).is_err());
    let mut trailing = wire;
    trailing.push(0);
    assert!(parse_http_request_wire(&trailing).is_err());
}

#[test]
fn response_limit_flags_are_independent_and_checked() {
    use batteries_sys::wire_sys::parse_http_request_wire;
    let mut wire = build_http_req_wire(HTTP_VER_1_1, false, 800, &[], b"");
    assert_eq!(
        parse_http_request_wire(&wire).unwrap().max_response_bytes,
        None
    );
    wire[1] = 4;
    assert!(parse_http_request_wire(&wire).is_err());
    wire[1] = 3;
    assert!(parse_http_request_wire(&wire).is_err());
    wire.splice(10..10, (-1_i64).to_be_bytes());
    assert!(parse_http_request_wire(&wire).is_err());
    wire[10..18].copy_from_slice(&0_i64.to_be_bytes());
    let empty = parse_http_request_wire(&wire).unwrap();
    assert!(empty.follow_redirects);
    assert_eq!(empty.max_response_bytes, Some(0));
    wire[1] = 2;
    assert!(!parse_http_request_wire(&wire).unwrap().follow_redirects);
}

#[test]
fn miri_real_unsafe_http_and_sqlite_kernels() {
    // Directly exercise the real production `unsafe` libcurl callbacks under Miri & native.
    let mut body_acc = BodyAccumulator::default();
    assert_eq!(
        unsafe {
            body_write_cb(
                core::ptr::null(),
                1,
                8,
                core::ptr::addr_of_mut!(body_acc).cast(),
            )
        },
        0
    );
    assert_eq!(
        unsafe { body_write_cb(b"abc".as_ptr(), 1, 3, core::ptr::null_mut()) },
        0
    );
    assert_eq!(
        unsafe {
            body_write_cb(
                b"abc".as_ptr(),
                usize::MAX,
                2,
                core::ptr::addr_of_mut!(body_acc).cast(),
            )
        },
        0
    );
    assert_eq!(
        unsafe {
            body_write_cb(
                b"hello ".as_ptr(),
                1,
                6,
                core::ptr::addr_of_mut!(body_acc).cast(),
            )
        },
        6
    );
    assert_eq!(
        unsafe {
            body_write_cb(
                b"world".as_ptr(),
                1,
                5,
                core::ptr::addr_of_mut!(body_acc).cast(),
            )
        },
        5
    );
    assert_eq!(body_acc.bytes, b"hello world");
    assert!(!body_acc.overflowed);
    assert_eq!(
        unsafe {
            body_write_cb(
                b"x".as_ptr(),
                1,
                MAX_RESP_BODY_BYTES,
                core::ptr::addr_of_mut!(body_acc).cast(),
            )
        },
        0
    );
    assert!(body_acc.overflowed);

    let mut limited = BodyAccumulator {
        max_bytes: Some(3),
        ..BodyAccumulator::default()
    };
    for (bytes, expected) in [(&b"abc"[..], 3), (&b"d"[..], 0)] {
        // SAFETY: The callback borrows valid bytes and the accumulator
        // exclusively for this invocation.
        let written = unsafe {
            body_write_cb(
                bytes.as_ptr(),
                1,
                bytes.len(),
                core::ptr::addr_of_mut!(limited).cast(),
            )
        };
        assert_eq!(written, expected);
    }
    assert!(limited.overflowed);
    assert_eq!(limited.bytes, b"abc");

    let mut hdr_acc = HeaderAccumulator::default();
    assert_eq!(
        unsafe {
            header_write_cb(
                core::ptr::null(),
                1,
                8,
                core::ptr::addr_of_mut!(hdr_acc).cast(),
            )
        },
        0
    );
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
    let h1 = b"X-Pre-Redirect: drop-me\r\n";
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
    let redir = b"HTTP/1.1 302 Found\r\n";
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
    assert!(hdr_acc.headers.is_empty());
    let h2 = b"Content-Type: application/json\r\n";
    assert_eq!(
        unsafe {
            header_write_cb(
                h2.as_ptr(),
                1,
                h2.len(),
                core::ptr::addr_of_mut!(hdr_acc).cast(),
            )
        },
        h2.len()
    );
    assert_eq!(
        hdr_acc.headers,
        vec![("Content-Type".to_owned(), b"application/json".to_vec())]
    );

    // Directly exercise the real production `unsafe` SQLite column marshaling & statement splitter.
    assert_eq!(
        unsafe { sqlite_text_from_raw(core::ptr::null(), 5) },
        Some(SqlValue::Text(String::new()))
    );
    assert_eq!(
        unsafe { sqlite_text_from_raw(b"abc".as_ptr(), -5) },
        Some(SqlValue::Text(String::new()))
    );
    assert_eq!(
        unsafe { sqlite_text_from_raw(b"finch".as_ptr(), 5) },
        Some(SqlValue::Text("finch".to_owned()))
    );
    assert_eq!(
        unsafe { sqlite_text_from_raw([0xff, b'A'].as_ptr(), 2) },
        None
    );
    assert_eq!(
        unsafe { sqlite_blob_from_raw(core::ptr::null(), 3) },
        SqlValue::Blob(Vec::new())
    );
    let raw_blob: [u8; 4] = [0xDE, 0xAD, 0xBE, 0xEF];
    assert_eq!(
        unsafe { sqlite_blob_from_raw(raw_blob.as_ptr().cast(), 4) },
        SqlValue::Blob(raw_blob.to_vec())
    );

    let batch = b"SELECT 1; SELECT 2;";
    assert_eq!(
        sqlite_next_stmt_offset(batch.len(), 0, batch, core::ptr::null()),
        batch.len()
    );
    let tail = unsafe { batch.as_ptr().add(9).cast::<core::ffi::c_char>() };
    assert_eq!(sqlite_next_stmt_offset(batch.len(), 0, batch, tail), 9);
}

// ---------------------------------------------------------------------------
// Native OS Integration Tests (Real FS, kqueue, TZif, -lsqlite3, -lcurl)
// ---------------------------------------------------------------------------

#[cfg(not(miri))]
#[test]
fn native_fs_operations_end_to_end() {
    // create_temp dir (flags = 1)
    let prefix = OwnedHandle::from_str("finch_fs_test_");
    let tmp_dir_res =
        OwnedHandle::take(unsafe { rt_fs_create_temp_dir(EMPTY_OBJ_HANDLE, prefix.as_const()) });
    let td_bytes = tmp_dir_res.to_bytes();
    assert_eq!(td_bytes[0], WIRE_OK);
    let root_dir = std::str::from_utf8(&td_bytes[1..]).unwrap().to_owned();
    assert!(root_dir.contains("finch_fs_test_"));

    // mkdir (single & recursive)
    let sub_a = format!("{root_dir}/sub_a");
    let sub_nested = format!("{root_dir}/deep/nested/dir");
    let h_sub_a = OwnedHandle::from_str(&sub_a);
    let h_sub_nested = OwnedHandle::from_str(&sub_nested);
    assert_eq!(
        OwnedHandle::take(unsafe { rt_fs_create_dir(h_sub_a.as_const()) }).to_bytes(),
        vec![WIRE_OK]
    );
    assert_eq!(
        OwnedHandle::take(unsafe { rt_fs_create_dir_all(h_sub_nested.as_const()) }).to_bytes(),
        vec![WIRE_OK]
    );

    // write_bytes (create/truncate=0, append=1, atomic=2, create_new=3)
    let file_a = format!("{root_dir}/alpha.txt");
    let h_file_a = OwnedHandle::from_str(&file_a);
    let d1 = OwnedHandle::from_bytes(b"hello");
    assert_eq!(
        OwnedHandle::take(unsafe { rt_fs_write_bytes(h_file_a.as_const(), d1.as_const()) })
            .to_bytes(),
        vec![WIRE_OK]
    );
    let d2 = OwnedHandle::from_bytes(b" world");
    assert_eq!(
        OwnedHandle::take(unsafe { rt_fs_append_bytes(h_file_a.as_const(), d2.as_const()) })
            .to_bytes(),
        vec![WIRE_OK]
    );

    // read_bytes
    let read1 = OwnedHandle::take(unsafe { rt_fs_read_bytes(h_file_a.as_const()) }).to_bytes();
    assert_eq!(read1[0], WIRE_OK);
    assert_eq!(&read1[1..], b"hello world");

    // op 2 flags=2: atomic write overwrite
    let d3 = OwnedHandle::from_bytes(b"atomic-contents");
    assert_eq!(
        OwnedHandle::take(unsafe { rt_fs_write_atomic(h_file_a.as_const(), d3.as_const()) })
            .to_bytes(),
        vec![WIRE_OK]
    );
    let read2 = OwnedHandle::take(unsafe { rt_fs_read_bytes(h_file_a.as_const()) }).to_bytes();
    assert_eq!(&read2[1..], b"atomic-contents");

    // op 2 flags=3: create_new fails on existing file with FS_ERR_ALREADY_EXISTS (4)
    let create_new_err =
        OwnedHandle::take(unsafe { rt_fs_create_file(h_file_a.as_const(), d1.as_const()) })
            .to_bytes();
    assert_eq!(create_new_err[0..2], [WIRE_ERR, FS_ERR_ALREADY_EXISTS]);

    // op 1 on directory -> FS_ERR_IS_DIRECTORY (3)
    let dir_read_err =
        OwnedHandle::take(unsafe { rt_fs_read_bytes(h_sub_a.as_const()) }).to_bytes();
    assert_eq!(dir_read_err[0..2], [WIRE_ERR, FS_ERR_IS_DIRECTORY]);

    // op 1 on missing file -> FS_ERR_NOT_FOUND (1)
    let missing_path = format!("{root_dir}/does_not_exist.txt");
    let h_missing = OwnedHandle::from_str(&missing_path);
    let not_found = OwnedHandle::take(unsafe { rt_fs_read_bytes(h_missing.as_const()) }).to_bytes();
    assert_eq!(not_found[0..2], [WIRE_ERR, FS_ERR_NOT_FOUND]);

    // metadata on missing -> 27 bytes [1, 0, 0, ...]
    let meta_missing =
        OwnedHandle::take(unsafe { rt_fs_metadata(h_missing.as_const()) }).to_bytes();
    assert_eq!(meta_missing.len(), 27);
    assert_eq!(meta_missing[0], WIRE_OK);
    assert_eq!(meta_missing[1], 0);
    assert!(meta_missing[2..].iter().all(|&b| b == 0));

    // Every name below selects the same open inode. The source must
    // survive all three calls even if one name is a symlink.
    let original = std::fs::read(&file_a).unwrap();
    let hard = format!("{root_dir}/hard-link");
    let soft = format!("{root_dir}/soft-link");
    std::fs::hard_link(&file_a, &hard).unwrap();
    std::os::unix::fs::symlink(&file_a, &soft).unwrap();
    for dest in [&file_a, &hard, &soft] {
        let alias = OwnedHandle::from_str(dest);
        // SAFETY: Both owned string claims remain live through the call.
        let result =
            OwnedHandle::take(unsafe { rt_fs_copy_file(h_file_a.as_const(), alias.as_const()) })
                .to_bytes();
        assert_eq!(&result[..2], &[WIRE_ERR, FS_ERR_INVALID_INPUT]);
        assert_eq!(std::fs::read(&file_a).unwrap(), original);
    }
    std::fs::remove_file(hard).unwrap();
    std::fs::remove_file(soft).unwrap();

    // copy_file
    let file_b = format!("{root_dir}/beta.txt");
    let h_file_b = OwnedHandle::from_str(&file_b);
    let cp =
        OwnedHandle::take(unsafe { rt_fs_copy_file(h_file_a.as_const(), h_file_b.as_const()) })
            .to_bytes();
    assert_eq!(cp[0], WIRE_OK);
    assert_eq!(u64::from_be_bytes(cp[1..9].try_into().unwrap()), 15);

    // rename
    let file_c = format!("{root_dir}/gamma.txt");
    let h_file_c = OwnedHandle::from_str(&file_c);
    assert_eq!(
        OwnedHandle::take(unsafe { rt_fs_rename(h_file_b.as_const(), h_file_c.as_const()) })
            .to_bytes(),
        vec![WIRE_OK]
    );

    // op 8 (symlink) & op 9 (read_link) & op 10 (canonicalize)
    let link_p = format!("{root_dir}/link_to_alpha");
    let h_link = OwnedHandle::from_str(&link_p);
    assert_eq!(
        OwnedHandle::take(unsafe { rt_fs_symlink(h_file_a.as_const(), h_link.as_const()) })
            .to_bytes(),
        vec![WIRE_OK]
    );
    let rlink = OwnedHandle::take(unsafe { rt_fs_read_link(h_link.as_const()) }).to_bytes();
    assert_eq!(rlink[0], WIRE_OK);
    assert_eq!(std::str::from_utf8(&rlink[1..]).unwrap(), file_a);

    let canon = OwnedHandle::take(unsafe { rt_fs_canonicalize(h_link.as_const()) }).to_bytes();
    assert_eq!(canon[0], WIRE_OK);
    assert!(
        std::str::from_utf8(&canon[1..])
            .unwrap()
            .ends_with("/alpha.txt")
    );

    // stat (flags=0) follows symlink -> file; lstat (flags=1) -> symlink
    let stat_link = OwnedHandle::take(unsafe { rt_fs_metadata(h_link.as_const()) }).to_bytes();
    assert_eq!(stat_link.len(), 27);
    assert_eq!(stat_link[1], 1);
    assert_eq!(stat_link[2], FS_KIND_FILE);
    assert_eq!(u64::from_be_bytes(stat_link[3..11].try_into().unwrap()), 15);

    let lstat_link =
        OwnedHandle::take(unsafe { rt_fs_symlink_metadata(h_link.as_const()) }).to_bytes();
    assert_eq!(lstat_link.len(), 27);
    assert_eq!(lstat_link[1], 1);
    assert_eq!(lstat_link[2], FS_KIND_SYMLINK);

    // set_permissions (chmod 0o750)
    assert_eq!(
        OwnedHandle::take(unsafe { rt_fs_set_permissions(h_file_a.as_const(), 0o750) }).to_bytes(),
        vec![WIRE_OK]
    );
    let meta_after = OwnedHandle::take(unsafe { rt_fs_metadata(h_file_a.as_const()) }).to_bytes();
    let mode = u32::from_be_bytes(meta_after[11..15].try_into().unwrap());
    assert_eq!(mode & 0o7777, 0o750);

    // list_dir sorted deterministically
    let h_root = OwnedHandle::from_str(&root_dir);
    let listed = OwnedHandle::take(unsafe { rt_fs_list_dir(h_root.as_const()) }).to_bytes();
    assert_eq!(listed[0], WIRE_OK);
    let mut r = WireReader::new(&listed[1..]);
    let count = r.read_u32_be().unwrap();
    let mut entries = Vec::new();
    for _ in 0..count {
        let kind = r.read_u8().unwrap();
        let name = r.read_len_prefixed_str().unwrap().to_owned();
        entries.push((kind, name));
    }
    assert_eq!(
        entries,
        vec![
            (FS_KIND_FILE, "alpha.txt".to_owned()),
            (FS_KIND_DIR, "deep".to_owned()),
            (FS_KIND_FILE, "gamma.txt".to_owned()),
            (FS_KIND_SYMLINK, "link_to_alpha".to_owned()),
            (FS_KIND_DIR, "sub_a".to_owned()),
        ]
    );

    // create_temp file inside root_dir with 0o600
    let fpre = OwnedHandle::from_str("tmp_");
    let fsuf = OwnedHandle::from_str(".dat");
    let tmp_f = OwnedHandle::take(unsafe {
        rt_fs_create_temp_file(h_root.as_const(), fpre.as_const(), fsuf.as_const())
    })
    .to_bytes();
    assert_eq!(tmp_f[0], WIRE_OK);
    let tmp_file_path = std::str::from_utf8(&tmp_f[1..]).unwrap().to_owned();
    let h_tmp_f = OwnedHandle::from_str(&tmp_file_path);
    let meta_tf = OwnedHandle::take(unsafe { rt_fs_metadata(h_tmp_f.as_const()) }).to_bytes();
    let tf_mode = u32::from_be_bytes(meta_tf[11..15].try_into().unwrap());
    assert_eq!(tf_mode & 0o777, 0o600);

    // remove file (0), remove empty dir (1), remove_dir_all (2)
    assert_eq!(
        OwnedHandle::take(unsafe { rt_fs_remove_file(h_tmp_f.as_const()) }).to_bytes(),
        vec![WIRE_OK]
    );
    assert_eq!(
        OwnedHandle::take(unsafe { rt_fs_remove_dir(h_sub_a.as_const()) }).to_bytes(),
        vec![WIRE_OK]
    );
    assert_eq!(
        OwnedHandle::take(unsafe { rt_fs_remove_dir_all(h_root.as_const()) }).to_bytes(),
        vec![WIRE_OK]
    );
}

#[cfg(all(any(target_os = "macos", target_os = "linux"), not(miri)))]
#[test]
fn native_kqueue_watch_poll_detects_create_and_modify() {
    use batteries_sys::wire_sys::{WATCH_KIND_CREATED, WATCH_KIND_MODIFIED};
    use batteries_sys::{rt_watch_close, rt_watch_open, rt_watch_read};
    use std::fs;
    use std::io::Write;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    fn assert_event(batch: &[u8], kind: u8, path: &str) {
        let mut reader = WireReader::new(batch);
        assert_eq!(reader.read_u8().unwrap(), WIRE_OK, "{batch:?}");
        let mut events = Vec::new();
        for _ in 0..reader.read_u32_be().unwrap() {
            let event_kind = reader.read_u8().unwrap();
            let _flags = reader.read_u32_be().unwrap();
            events.push((event_kind, reader.read_len_prefixed_str().unwrap()));
        }
        assert_eq!(reader.remaining(), 0);
        assert!(
            events.contains(&(kind, path)),
            "expected {kind} on {path}, got {events:?}"
        );
    }

    let dir = tempfile::tempdir().unwrap();
    let watch_dir = dir.path().to_str().unwrap();
    let existing = format!("{watch_dir}/existing.txt");
    let created = format!("{watch_dir}/created_item.txt");
    fs::write(&existing, b"v1").unwrap();
    let paths = OwnedHandle::from_bytes(&build_watch_paths_wire(&[watch_dir]));

    // SAFETY: paths owns the live, immutable array for each call.
    let idle = OwnedHandle::take(unsafe { rt_watch_poll(paths.as_const(), 30) }).to_bytes();
    assert_eq!(idle, [WIRE_OK, 0, 0, 0, 0]);

    // The registration is active before creation, including between reads.
    // SAFETY: paths owns the live, immutable array for this call.
    let opened = OwnedHandle::take(unsafe { rt_watch_open(paths.as_const(), 64) }).to_bytes();
    let mut reader = WireReader::new(&opened);
    assert_eq!(reader.read_u8().unwrap(), WIRE_OK);
    let id = reader.read_i64_be().unwrap();
    assert!(id > 0);
    assert_eq!(reader.remaining(), 0);
    fs::write(&created, b"hello-kqueue").unwrap();
    // SAFETY: id is an open subscription and this test is its only reader.
    let first = OwnedHandle::take(unsafe { rt_watch_read(id, 2_000) }).to_bytes();
    assert_event(&first, WATCH_KIND_CREATED, &created);

    // A one-shot poll has no registration callback. Continue appending
    // until it returns, so either thread can start first. The receive timeout
    // only limits the write rate and disconnect wakes the writer immediately.
    let file = OwnedHandle::from_bytes(&build_watch_paths_wire(&[&existing]));
    let mut append = fs::OpenOptions::new().append(true).open(&existing).unwrap();
    let (stop, stopped) = mpsc::channel::<()>();
    let writer = thread::spawn(move || {
        loop {
            append.write_all(b"+").unwrap();
            if !matches!(
                stopped.recv_timeout(Duration::from_millis(5)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ) {
                break;
            }
        }
    });
    // SAFETY: file owns the live, immutable path array throughout the poll.
    let once = OwnedHandle::take(unsafe { rt_watch_poll(file.as_const(), 2_000) }).to_bytes();
    drop(stop);
    writer.join().unwrap();

    // SAFETY: id is still open and the previous read has finished.
    let next = OwnedHandle::take(unsafe { rt_watch_read(id, 2_000) }).to_bytes();
    // SAFETY: the sole owner closes this handle after both reads.
    assert_eq!(unsafe { rt_watch_close(id) }, 0);
    assert_event(&once, WATCH_KIND_MODIFIED, &existing);
    assert_event(&next, WATCH_KIND_MODIFIED, &existing);
}

#[cfg(all(any(target_os = "macos", target_os = "linux"), not(miri)))]
#[test]
fn native_datetime_tzif_reads_real_zoneinfo() {
    for tz in ["UTC", "America/New_York", "Europe/London", "Asia/Tokyo"] {
        let h_tz = OwnedHandle::from_str(tz);
        let res = OwnedHandle::take(unsafe { rt_datetime_read_tzif(h_tz.as_const()) });
        let bytes = res.to_bytes();
        assert_eq!(
            bytes[0], WIRE_OK,
            "expected zoneinfo read to succeed for {tz}"
        );
        assert!(bytes.len() > 44, "TZif for {tz} unexpectedly short");
        assert_eq!(&bytes[1..5], b"TZif", "invalid TZif magic for {tz}");
    }
}

#[cfg(all(any(target_os = "macos", target_os = "linux"), not(miri)))]
#[test]
fn native_sqlite_real_queries_tlv_and_readonly() {
    // 1. In-memory DB: multi-statement batch + parameterized all-5-TLV roundtrip.
    let open_res = OwnedHandle::take(unsafe { rt_sqlite_open(EMPTY_OBJ_HANDLE, 2) }).to_bytes();
    assert_eq!(open_res[0], WIRE_OK);
    let db_id = i64::from_be_bytes(open_res[1..9].try_into().unwrap());

    let batch_sql = OwnedHandle::from_str(
        "CREATE TABLE items (id INTEGER PRIMARY KEY, n INTEGER, f REAL, t TEXT, b BLOB, opt TEXT);
         INSERT INTO items (n, f, t, b, opt) VALUES (10, 1.5, 'seed', X'DEADBEEF', NULL);",
    );
    let batch_res = OwnedHandle::take(unsafe {
        rt_sqlite_query(db_id, batch_sql.as_const(), EMPTY_OBJ_HANDLE, 1)
    })
    .to_bytes();
    assert_eq!(batch_res[0], WIRE_OK);
    let mut br = WireReader::new(&batch_res[1..]);
    assert_eq!(br.read_i64_be().unwrap(), 1); // 1 row inserted
    assert_eq!(br.read_u8().unwrap(), 1);
    assert_eq!(br.read_i64_be().unwrap(), 1); // last_insert_rowid == 1

    // Parameterized INSERT testing all 5 types + empty text & empty blob (must NOT become NULL!).
    let ins_sql =
        OwnedHandle::from_str("INSERT INTO items (n, f, t, b, opt) VALUES (?1, ?2, ?3, ?4, ?5)");
    let params_bytes = encode_sql_params_wire(&[
        SqlValue::Int(-999),
        SqlValue::Float(3.25),
        SqlValue::Text("finch-λ".to_owned()),
        SqlValue::Blob(vec![0, 1, 2, 255]),
        SqlValue::Null,
    ])
    .unwrap();
    let h_params = OwnedHandle::from_bytes(&params_bytes);
    let ins_res = OwnedHandle::take(unsafe {
        rt_sqlite_query(db_id, ins_sql.as_const(), h_params.as_const(), 1)
    })
    .to_bytes();
    assert_eq!(ins_res[0], WIRE_OK);
    let mut ir = WireReader::new(&ins_res[1..]);
    assert_eq!(ir.read_i64_be().unwrap(), 1);
    assert_eq!(ir.read_u8().unwrap(), 1);
    assert_eq!(ir.read_i64_be().unwrap(), 2);

    // Parameterized empty text & empty blob insert
    let empty_params_bytes = encode_sql_params_wire(&[
        SqlValue::Int(0),
        SqlValue::Float(0.0),
        SqlValue::Text(String::new()),
        SqlValue::Blob(Vec::new()),
        SqlValue::Null,
    ])
    .unwrap();
    let h_empty_params = OwnedHandle::from_bytes(&empty_params_bytes);
    let ins2 = OwnedHandle::take(unsafe {
        rt_sqlite_query(db_id, ins_sql.as_const(), h_empty_params.as_const(), 1)
    })
    .to_bytes();
    assert_eq!(ins2[0], WIRE_OK);

    // SELECT back row 2 and verify every column name and TLV cell!
    let sel_sql = OwnedHandle::from_str("SELECT id, n, f, t, b, opt FROM items WHERE id = ?1");
    let sel_p = OwnedHandle::from_bytes(&encode_sql_params_wire(&[SqlValue::Int(2)]).unwrap());
    let sel_res = OwnedHandle::take(unsafe {
        rt_sqlite_query(db_id, sel_sql.as_const(), sel_p.as_const(), 1)
    })
    .to_bytes();
    assert_eq!(sel_res[0], WIRE_OK);
    let mut sr = WireReader::new(&sel_res[1..]);
    let _changes = sr.read_i64_be().unwrap();
    let _ = sr.read_u8().unwrap();
    let _rowid = sr.read_i64_be().unwrap();
    let col_count = sr.read_u32_be().unwrap();
    assert_eq!(col_count, 6);
    let cols: Vec<String> = (0..col_count)
        .map(|_| sr.read_len_prefixed_str().unwrap().to_owned())
        .collect();
    assert_eq!(cols, vec!["id", "n", "f", "t", "b", "opt"]);
    assert_eq!(sr.read_u32_be().unwrap(), 1);

    assert_eq!(sr.read_u8().unwrap(), SQL_TAG_INT);
    assert_eq!(sr.read_i64_be().unwrap(), 2);
    assert_eq!(sr.read_u8().unwrap(), SQL_TAG_INT);
    assert_eq!(sr.read_i64_be().unwrap(), -999);
    assert_eq!(sr.read_u8().unwrap(), SQL_TAG_FLOAT);
    assert_eq!(f64::from_bits(sr.read_u64_be().unwrap()), 3.25);
    assert_eq!(sr.read_u8().unwrap(), SQL_TAG_TEXT);
    assert_eq!(sr.read_len_prefixed_str().unwrap(), "finch-λ");
    assert_eq!(sr.read_u8().unwrap(), SQL_TAG_BLOB);
    assert_eq!(sr.read_len_prefixed_bytes().unwrap(), &[0, 1, 2, 255]);
    assert_eq!(sr.read_u8().unwrap(), SQL_TAG_NULL);
    assert_eq!(sr.remaining(), 0);

    // Verify empty text & empty blob on row 3 stayed Text & Blob (not Null)
    let sel_p3 = OwnedHandle::from_bytes(&encode_sql_params_wire(&[SqlValue::Int(3)]).unwrap());
    let sel_res3 = OwnedHandle::take(unsafe {
        rt_sqlite_query(db_id, sel_sql.as_const(), sel_p3.as_const(), 1)
    })
    .to_bytes();
    let mut sr3 = WireReader::new(&sel_res3[1..]);
    let _ = sr3.read_i64_be().unwrap();
    let _ = sr3.read_u8().unwrap();
    let _ = sr3.read_i64_be().unwrap();
    for _ in 0..sr3.read_u32_be().unwrap() {
        let _ = sr3.read_len_prefixed_str().unwrap();
    }
    assert_eq!(sr3.read_u32_be().unwrap(), 1);
    assert_eq!(sr3.read_u8().unwrap(), SQL_TAG_INT);
    let _ = sr3.read_i64_be().unwrap();
    assert_eq!(sr3.read_u8().unwrap(), SQL_TAG_INT);
    let _ = sr3.read_i64_be().unwrap();
    assert_eq!(sr3.read_u8().unwrap(), SQL_TAG_FLOAT);
    let _ = sr3.read_u64_be().unwrap();
    assert_eq!(sr3.read_u8().unwrap(), SQL_TAG_TEXT);
    assert_eq!(sr3.read_len_prefixed_str().unwrap(), "");
    assert_eq!(sr3.read_u8().unwrap(), SQL_TAG_BLOB);
    assert_eq!(sr3.read_len_prefixed_bytes().unwrap(), &[]);
    assert_eq!(sr3.read_u8().unwrap(), SQL_TAG_NULL);

    // Syntax error returns WIRE_ERR + non-zero SQLite code + message
    let bad_sql = OwnedHandle::from_str("SELEC FROMM ???");
    let err_res = OwnedHandle::take(unsafe {
        rt_sqlite_query(db_id, bad_sql.as_const(), EMPTY_OBJ_HANDLE, 1)
    })
    .to_bytes();
    assert_eq!(err_res[0], WIRE_ERR);
    assert_ne!(err_res[1], 0);
    assert!(!err_res[2..].is_empty());

    // Close DB
    assert_eq!(
        OwnedHandle::take(unsafe { rt_sqlite_close(db_id) }).to_bytes(),
        vec![WIRE_OK]
    );
    // Double close fails cleanly
    assert_eq!(
        OwnedHandle::take(unsafe { rt_sqlite_close(db_id) }).to_bytes()[0],
        WIRE_ERR
    );

    // 2. File-backed DB rw_create (0) then readonly (1)
    let pre = OwnedHandle::from_str("finch_sql_");
    let suf = OwnedHandle::from_str(".db");
    let db_path_res = OwnedHandle::take(unsafe {
        rt_fs_create_temp_file(EMPTY_OBJ_HANDLE, pre.as_const(), suf.as_const())
    })
    .to_bytes();
    let db_path = std::str::from_utf8(&db_path_res[1..]).unwrap().to_owned();
    let h_db_path = OwnedHandle::from_str(&db_path);

    let rw_open = OwnedHandle::take(unsafe { rt_sqlite_open(h_db_path.as_const(), 0) }).to_bytes();
    assert_eq!(rw_open[0], WIRE_OK);
    let rw_id = i64::from_be_bytes(rw_open[1..9].try_into().unwrap());
    let init_sql =
        OwnedHandle::from_str("CREATE TABLE kv(k TEXT, v INT); INSERT INTO kv VALUES('a', 1);");
    assert_eq!(
        OwnedHandle::take(unsafe {
            rt_sqlite_query(rw_id, init_sql.as_const(), EMPTY_OBJ_HANDLE, 1)
        })
        .to_bytes()[0],
        WIRE_OK
    );
    assert_eq!(
        OwnedHandle::take(unsafe { rt_sqlite_close(rw_id) }).to_bytes(),
        vec![WIRE_OK]
    );

    let ro_open = OwnedHandle::take(unsafe { rt_sqlite_open(h_db_path.as_const(), 1) }).to_bytes();
    assert_eq!(ro_open[0], WIRE_OK);
    let ro_id = i64::from_be_bytes(ro_open[1..9].try_into().unwrap());
    let ro_write = OwnedHandle::from_str("INSERT INTO kv VALUES('b', 2);");
    assert_eq!(
        OwnedHandle::take(unsafe {
            rt_sqlite_query(ro_id, ro_write.as_const(), EMPTY_OBJ_HANDLE, 1)
        })
        .to_bytes()[0],
        WIRE_ERR
    );
    assert_eq!(
        OwnedHandle::take(unsafe { rt_sqlite_close(ro_id) }).to_bytes(),
        vec![WIRE_OK]
    );

    let _ = std::fs::remove_file(&db_path);
}

#[cfg(all(any(target_os = "macos", target_os = "linux"), not(miri)))]
#[test]
fn native_http_exchange_real_libcurl_local_server() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    // Also send two responses with a caller-specified body limit.
    let server = thread::spawn(move || {
        for _ in 0..8 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            let first_line = req.lines().next().unwrap_or("");
            if first_line.starts_with("GET /hello ") {
                let has_hdr = req
                    .lines()
                    .any(|l| l.eq_ignore_ascii_case("x-finch-client: wave1c"));
                let body = if has_hdr {
                    "hello-from-finch"
                } else {
                    "missing-hdr"
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nX-Server: local\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            } else if first_line.starts_with("POST /echo ") {
                let body = req.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
                let resp = format!(
                    "HTTP/1.1 201 Created\r\nX-Echoed: yes\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            } else if first_line.starts_with("GET /redir ") {
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://{addr}/final\r\nX-Hop: redirect\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(resp.as_bytes());
            } else if first_line.starts_with("GET /final ") {
                let body = "arrived";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nX-Hop: final\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            } else if first_line.starts_with("HEAD /ping ") {
                let resp = "HTTP/1.1 200 OK\r\nX-Ping: pong\r\nContent-Length: 123\r\nConnection: close\r\n\r\n";
                let _ = stream.write_all(resp.as_bytes());
            }
        }
    });

    // 1. GET /hello with custom header
    let get = OwnedHandle::from_str("GET");
    let url1 = OwnedHandle::from_str(&format!("http://{addr}/hello"));
    let req1 = OwnedHandle::from_bytes(&build_http_req_wire(
        HTTP_VER_1_1,
        false,
        5_000,
        &[("X-Finch-Client", "wave1c")],
        b"",
    ));
    let res1 = OwnedHandle::take(unsafe {
        rt_http_exchange(get.as_const(), url1.as_const(), req1.as_const())
    })
    .to_bytes();
    assert_eq!(res1[0], WIRE_OK);
    for (limit, tag) in [(16_i64, WIRE_OK), (15, WIRE_ERR)] {
        let mut wire = build_http_req_wire(
            HTTP_VER_1_1,
            false,
            5_000,
            &[("X-Finch-Client", "wave1c")],
            b"",
        );
        wire[1] = 2;
        wire.splice(10..10, limit.to_be_bytes());
        let bounded = OwnedHandle::from_bytes(&wire);
        // SAFETY: Owned method, URL and request buffers remain live and
        // immutable. The response transfers one claim to OwnedHandle.
        let result = OwnedHandle::take(unsafe {
            rt_http_exchange(get.as_const(), url1.as_const(), bounded.as_const())
        });
        assert_eq!(result.to_bytes()[0], tag);
    }
    let mut r1 = WireReader::new(&res1[1..]);
    let status1 = u16::from_be_bytes(r1.read_exact(2).unwrap().try_into().unwrap());
    let ver1 = r1.read_u8().unwrap();
    assert_eq!(status1, 200);
    assert_eq!(ver1, HTTP_VER_1_1);
    let hdr_cnt1 = r1.read_u32_be().unwrap();
    let mut hdrs1 = Vec::new();
    for _ in 0..hdr_cnt1 {
        let k = r1.read_len_prefixed_str().unwrap().to_owned();
        let v = r1.read_len_prefixed_str().unwrap().to_owned();
        hdrs1.push((k, v));
    }
    assert!(
        hdrs1
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("x-server") && v == "local")
    );
    assert_eq!(r1.read_len_prefixed_bytes().unwrap(), b"hello-from-finch");

    // 2. POST /echo with body
    let post = OwnedHandle::from_str("POST");
    let url2 = OwnedHandle::from_str(&format!("http://{addr}/echo"));
    let req2 = OwnedHandle::from_bytes(&build_http_req_wire(
        HTTP_VER_AUTO,
        false,
        5_000,
        &[("Content-Type", "text/plain")],
        b"payload-123",
    ));
    let res2 = OwnedHandle::take(unsafe {
        rt_http_exchange(post.as_const(), url2.as_const(), req2.as_const())
    })
    .to_bytes();
    assert_eq!(res2[0], WIRE_OK);
    let mut r2 = WireReader::new(&res2[1..]);
    let status2 = u16::from_be_bytes(r2.read_exact(2).unwrap().try_into().unwrap());
    let _ver2 = r2.read_u8().unwrap();
    assert_eq!(status2, 201);
    for _ in 0..r2.read_u32_be().unwrap() {
        let _ = r2.read_len_prefixed_str().unwrap();
        let _ = r2.read_len_prefixed_str().unwrap();
    }
    assert_eq!(r2.read_len_prefixed_bytes().unwrap(), b"payload-123");

    // 3. GET /redir without follow_redirects -> 302
    let url3 = OwnedHandle::from_str(&format!("http://{addr}/redir"));
    let req3 = OwnedHandle::from_bytes(&build_http_req_wire(HTTP_VER_1_1, false, 5_000, &[], b""));
    let res3 = OwnedHandle::take(unsafe {
        rt_http_exchange(get.as_const(), url3.as_const(), req3.as_const())
    })
    .to_bytes();
    assert_eq!(res3[0], WIRE_OK);
    assert_eq!(u16::from_be_bytes([res3[1], res3[2]]), 302);

    // 4. GET /redir with follow_redirects=true -> 200 "arrived" and only final headers
    let req4 = OwnedHandle::from_bytes(&build_http_req_wire(HTTP_VER_1_1, true, 5_000, &[], b""));
    let res4 = OwnedHandle::take(unsafe {
        rt_http_exchange(get.as_const(), url3.as_const(), req4.as_const())
    })
    .to_bytes();
    assert_eq!(res4[0], WIRE_OK);
    let mut r4 = WireReader::new(&res4[1..]);
    let status4 = u16::from_be_bytes(r4.read_exact(2).unwrap().try_into().unwrap());
    let _ver4 = r4.read_u8().unwrap();
    assert_eq!(status4, 200);
    let mut hops = Vec::new();
    for _ in 0..r4.read_u32_be().unwrap() {
        let k = r4.read_len_prefixed_str().unwrap().to_owned();
        let v = r4.read_len_prefixed_str().unwrap().to_owned();
        if k.eq_ignore_ascii_case("x-hop") {
            hops.push(v);
        }
    }
    assert_eq!(hops, vec!["final".to_owned()]);
    assert_eq!(r4.read_len_prefixed_bytes().unwrap(), b"arrived");

    // 5. HEAD /ping -> 200 empty body, does not hang
    let head = OwnedHandle::from_str("HEAD");
    let url5 = OwnedHandle::from_str(&format!("http://{addr}/ping"));
    let req5 = OwnedHandle::from_bytes(&build_http_req_wire(HTTP_VER_1_1, false, 5_000, &[], b""));
    let res5 = OwnedHandle::take(unsafe {
        rt_http_exchange(head.as_const(), url5.as_const(), req5.as_const())
    })
    .to_bytes();
    assert_eq!(res5[0], WIRE_OK);
    let mut r5 = WireReader::new(&res5[1..]);
    assert_eq!(
        u16::from_be_bytes(r5.read_exact(2).unwrap().try_into().unwrap()),
        200
    );
    let _ = r5.read_u8().unwrap();
    for _ in 0..r5.read_u32_be().unwrap() {
        let _ = r5.read_len_prefixed_str().unwrap();
        let _ = r5.read_len_prefixed_str().unwrap();
    }
    assert!(r5.read_len_prefixed_bytes().unwrap().is_empty());

    server.join().unwrap();
}

// ---------------------------------------------------------------------------
// Compile-Check & Miri Smoke Execution of `src/kani_proofs/batteries_sys.rs`
// ---------------------------------------------------------------------------

#[cfg(feature = "kani-check")]
#[test]
fn batteries_sys_kani_proofs_smoke_pass() {
    finch_rt::kani_proofs::batteries_sys::run_smoke_proofs();
}
