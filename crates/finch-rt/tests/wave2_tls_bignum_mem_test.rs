//! Integration tests for Wave 2A runtime batteries:
//! - Sans-IO `rustls` TLS 1.3 full in-memory handshake + ALPN `"h2"` + encrypted
//!   bidirectional data exchange + clean `close_notify` using `rcgen` self-signed certs
//! - Rust `num-bigint` C-ABI (`rt_batt_bignum_op` & `rt_batt_bignum_str_op`)
//! - Volatile in-place secret buffer wipe & constant-time compare (`rt_batt_mem_*`)
//! - Native libm math (`rt_batt_math_unary` & `rt_batt_math_binary`)

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![cfg(feature = "batteries")]

use finch_abi::{BufferHeader, EMPTY_BUFFER_HANDLE, ObjHeader};
use finch_rt::arc::header::{rt_rc_dec, rt_rc_inc};
use finch_rt::batteries::{
    rt_batt_bignum_op, rt_batt_bignum_str_op, rt_batt_math_binary, rt_batt_math_unary,
    rt_batt_mem_ct_eq, rt_batt_mem_wipe_handle, rt_batt_tls_client_new, rt_batt_tls_free,
    rt_batt_tls_io, rt_batt_tls_self_signed_cert, rt_batt_tls_server_new,
};
use finch_rt::collections::array::{
    array_elem_ops_copy, rt_array_len, rt_array_new, rt_array_push,
};
use finch_rt::collections::string::string_from_str;

struct OwnedHandle(*mut ObjHeader);

impl OwnedHandle {
    fn from_raw(ptr: *mut ObjHeader) -> Self {
        Self(ptr)
    }

    fn from_bytes(bytes: &[u8]) -> Self {
        if bytes.is_empty() {
            return Self(EMPTY_BUFFER_HANDLE.cast::<ObjHeader>());
        }
        let ops = array_elem_ops_copy::<u8>();
        let mut bh = unsafe { rt_array_new(bytes.len(), &ops) };
        for &b in bytes {
            bh = unsafe { rt_array_push(bh, (&b as *const u8).cast::<u8>(), &ops) };
        }
        Self(bh.cast::<ObjHeader>())
    }

    fn from_str(s: &str) -> Self {
        Self(string_from_str(s).cast::<ObjHeader>())
    }

    fn as_ptr(&self) -> *const ObjHeader {
        self.0.cast_const()
    }

    fn as_mut_ptr(&self) -> *mut ObjHeader {
        self.0
    }

    fn as_u8_vec(&self) -> Vec<u8> {
        if self.0.is_null() {
            return Vec::new();
        }
        let bh = self.0.cast::<BufferHeader>();
        let len = unsafe { rt_array_len(bh) };
        let mut out = Vec::with_capacity(len);
        for i in 0..len {
            let mut b = 0u8;
            unsafe {
                finch_rt::collections::array::rt_array_get(bh, i, (&mut b as *mut u8).cast::<u8>())
            };
            out.push(b);
        }
        out
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { rt_rc_dec(self.0) };
        }
    }
}

fn build_alpn_wire(protos: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&(protos.len() as u16).to_be_bytes());
    for p in protos {
        out.extend_from_slice(&(p.len() as u16).to_be_bytes());
        out.extend_from_slice(p);
    }
    out
}

fn build_client_config_wire(
    flags: u8,
    alpn: &[&[u8]],
    ca_pem: &[u8],
    client_cert: &[u8],
    client_key: &[u8],
) -> Vec<u8> {
    let mut out = Vec::new();
    out.push(flags);
    out.extend_from_slice(&build_alpn_wire(alpn));
    out.extend_from_slice(&(ca_pem.len() as u32).to_be_bytes());
    out.extend_from_slice(ca_pem);
    out.extend_from_slice(&(client_cert.len() as u32).to_be_bytes());
    out.extend_from_slice(client_cert);
    out.extend_from_slice(&(client_key.len() as u32).to_be_bytes());
    out.extend_from_slice(client_key);
    out
}

fn decode_step_wire(wire: &[u8]) -> (u8, Vec<u8>, Vec<u8>) {
    assert_eq!(
        wire[0],
        1,
        "tls_io error: {:?}",
        String::from_utf8_lossy(&wire[2..])
    );
    let state = wire[1];
    let c_len = u32::from_be_bytes([wire[2], wire[3], wire[4], wire[5]]) as usize;
    let c_end = 6 + c_len;
    let out_cipher = wire[6..c_end].to_vec();
    let p_len = u32::from_be_bytes([
        wire[c_end],
        wire[c_end + 1],
        wire[c_end + 2],
        wire[c_end + 3],
    ]) as usize;
    let plain = wire[c_end + 4..c_end + 4 + p_len].to_vec();
    (state, out_cipher, plain)
}

#[test]
fn sans_io_tls13_handshake_alpn_h2_bidirectional_exchange_and_close_notify() {
    // 1. Generate self-signed cert for localhost + 127.0.0.1 via rcgen.
    let hostnames = OwnedHandle::from_str("localhost,127.0.0.1");
    let cert_wire =
        OwnedHandle::from_raw(unsafe { rt_batt_tls_self_signed_cert(hostnames.as_ptr()) })
            .as_u8_vec();
    assert_eq!(cert_wire[0], 1);
    let cert_len =
        u32::from_be_bytes([cert_wire[1], cert_wire[2], cert_wire[3], cert_wire[4]]) as usize;
    let cert_pem = &cert_wire[5..5 + cert_len];
    let key_off = 5 + cert_len;
    let key_len = u32::from_be_bytes([
        cert_wire[key_off],
        cert_wire[key_off + 1],
        cert_wire[key_off + 2],
        cert_wire[key_off + 3],
    ]) as usize;
    let key_pem = &cert_wire[key_off + 4..key_off + 4 + key_len];
    assert!(
        std::str::from_utf8(cert_pem)
            .unwrap()
            .contains("BEGIN CERTIFICATE")
    );
    assert!(
        std::str::from_utf8(key_pem)
            .unwrap()
            .contains("BEGIN PRIVATE KEY")
    );

    // 2. Start TLS server offering ALPN ["h2", "http/1.1"].
    let srv_cert_h = OwnedHandle::from_bytes(cert_pem);
    let srv_key_h = OwnedHandle::from_bytes(key_pem);
    let srv_alpn_h = OwnedHandle::from_bytes(&build_alpn_wire(&[b"h2", b"http/1.1"]));
    let srv_wire = OwnedHandle::from_raw(unsafe {
        rt_batt_tls_server_new(srv_cert_h.as_ptr(), srv_key_h.as_ptr(), srv_alpn_h.as_ptr())
    })
    .as_u8_vec();
    assert_eq!(srv_wire[0], 1);
    let srv_id = i64::from_be_bytes(srv_wire[1..9].try_into().unwrap());
    assert!(srv_id >= 1);

    // 3. Start TLS client trusting the self-signed cert as CA, requesting ALPN ["h2"].
    let cli_sni = OwnedHandle::from_str("localhost");
    let cli_cfg_wire = build_client_config_wire(0, &[b"h2"], cert_pem, &[], &[]);
    let cli_cfg_h = OwnedHandle::from_bytes(&cli_cfg_wire);
    let cli_wire = OwnedHandle::from_raw(unsafe {
        rt_batt_tls_client_new(cli_sni.as_ptr(), cli_cfg_h.as_ptr())
    })
    .as_u8_vec();
    assert_eq!(cli_wire[0], 1);
    let cli_id = i64::from_be_bytes(cli_wire[1..9].try_into().unwrap());
    assert!(cli_id > srv_id);

    // 4. Pump sans-IO TLS 1.3 handshake to completion in memory!
    let mut c2s = cli_wire[9..].to_vec();
    let mut s2c = Vec::new();
    let mut client_ready = false;
    let mut server_ready = false;
    for _ in 0..16 {
        if !c2s.is_empty() {
            let h = OwnedHandle::from_bytes(&c2s);
            c2s.clear();
            let w =
                OwnedHandle::from_raw(unsafe { rt_batt_tls_io(srv_id, 1, h.as_ptr()) }).as_u8_vec();
            let (st, out, plain) = decode_step_wire(&w);
            assert!(plain.is_empty());
            s2c.extend_from_slice(&out);
            if st == 1 {
                server_ready = true;
            }
        }
        if !s2c.is_empty() {
            let h = OwnedHandle::from_bytes(&s2c);
            s2c.clear();
            let w =
                OwnedHandle::from_raw(unsafe { rt_batt_tls_io(cli_id, 1, h.as_ptr()) }).as_u8_vec();
            let (st, out, plain) = decode_step_wire(&w);
            assert!(plain.is_empty());
            c2s.extend_from_slice(&out);
            if st == 1 {
                client_ready = true;
            }
        }
        if client_ready && server_ready && c2s.is_empty() && s2c.is_empty() {
            break;
        }
    }
    assert!(
        client_ready && server_ready,
        "TLS 1.3 handshake did not complete"
    );

    // 5. Verify session_info reports TLS 1.3 (13) and ALPN "h2" on both sides!
    let empty_h = OwnedHandle::from_bytes(&[]);
    for id in [cli_id, srv_id] {
        let info =
            OwnedHandle::from_raw(unsafe { rt_batt_tls_io(id, 4, empty_h.as_ptr()) }).as_u8_vec();
        assert_eq!(info[0], 1);
        assert_eq!(info[1], 1); // ready
        assert_eq!(info[2], 13); // TLS 1.3
        let alpn_len = u16::from_be_bytes([info[3], info[4]]) as usize;
        assert_eq!(&info[5..5 + alpn_len], b"h2");
    }

    // 6. Client -> Server encrypted message.
    let req_msg = b"GET /finch-tls13 HTTP/2\r\nHost: localhost\r\n\r\n";
    let req_h = OwnedHandle::from_bytes(req_msg);
    let enc_req =
        OwnedHandle::from_raw(unsafe { rt_batt_tls_io(cli_id, 2, req_h.as_ptr()) }).as_u8_vec();
    assert_eq!(enc_req[0], 1);
    assert!(enc_req.len() > req_msg.len());

    let enc_req_h = OwnedHandle::from_bytes(&enc_req[1..]);
    let srv_recv =
        OwnedHandle::from_raw(unsafe { rt_batt_tls_io(srv_id, 1, enc_req_h.as_ptr()) }).as_u8_vec();
    let (srv_st, _, srv_plain) = decode_step_wire(&srv_recv);
    assert_eq!(srv_st, 1);
    assert_eq!(srv_plain.as_slice(), req_msg);

    // 7. Server -> Client encrypted reply.
    let resp_msg = b"HTTP/2 200 OK\r\ncontent-length: 5\r\n\r\nhello";
    let resp_h = OwnedHandle::from_bytes(resp_msg);
    let enc_resp =
        OwnedHandle::from_raw(unsafe { rt_batt_tls_io(srv_id, 2, resp_h.as_ptr()) }).as_u8_vec();
    assert_eq!(enc_resp[0], 1);

    let enc_resp_h = OwnedHandle::from_bytes(&enc_resp[1..]);
    let cli_recv = OwnedHandle::from_raw(unsafe { rt_batt_tls_io(cli_id, 1, enc_resp_h.as_ptr()) })
        .as_u8_vec();
    let (cli_st, _, cli_plain) = decode_step_wire(&cli_recv);
    assert_eq!(cli_st, 1);
    assert_eq!(cli_plain.as_slice(), resp_msg);

    // 8. Clean close_notify from client -> server sees peer_closed_cleanly (state == 2).
    let close_wire =
        OwnedHandle::from_raw(unsafe { rt_batt_tls_io(cli_id, 3, empty_h.as_ptr()) }).as_u8_vec();
    assert_eq!(close_wire[0], 1);
    let close_h = OwnedHandle::from_bytes(&close_wire[1..]);
    let srv_eof =
        OwnedHandle::from_raw(unsafe { rt_batt_tls_io(srv_id, 1, close_h.as_ptr()) }).as_u8_vec();
    let (eof_st, _, eof_plain) = decode_step_wire(&srv_eof);
    assert_eq!(eof_st, 2);
    assert!(eof_plain.is_empty());

    // 9. Free both sessions cleanly.
    let f1 = OwnedHandle::from_raw(unsafe { rt_batt_tls_free(cli_id) }).as_u8_vec();
    let f2 = OwnedHandle::from_raw(unsafe { rt_batt_tls_free(srv_id) }).as_u8_vec();
    assert_eq!(f1, vec![1]);
    assert_eq!(f2, vec![1]);
}

#[test]
fn bignum_rust_num_bigint_modpow_parse_format_and_egcd() {
    let empty = OwnedHandle::from_bytes(&[]);
    let base_s = OwnedHandle::from_str("2");
    let base_w = OwnedHandle::from_raw(unsafe {
        rt_batt_bignum_str_op(1, base_s.as_ptr(), empty.as_ptr(), 10)
    })
    .as_u8_vec();
    assert_eq!(base_w, vec![1, 2]);

    // 2^256 via OP_POW (5)
    let base_h = OwnedHandle::from_bytes(&base_w[1..]);
    let p256_w = OwnedHandle::from_raw(unsafe {
        rt_batt_bignum_op(5, base_h.as_ptr(), empty.as_ptr(), empty.as_ptr(), 256)
    })
    .as_u8_vec();
    assert_eq!(p256_w[0], 1);

    let p256_h = OwnedHandle::from_bytes(&p256_w[1..]);
    let dec_w = OwnedHandle::from_raw(unsafe {
        rt_batt_bignum_str_op(2, empty.as_ptr(), p256_h.as_ptr(), 10)
    })
    .as_u8_vec();
    assert_eq!(dec_w[0], 1);
    assert_eq!(
        std::str::from_utf8(&dec_w[1..]).unwrap(),
        "115792089237316195423570985008687907853269984665640564039457584007913129639936"
    );

    // Signed modular inverse: 17^-1 mod 3120 == 2753
    let a_signed = OwnedHandle::from_bytes(&[1u8, 17u8]);
    let m_signed = OwnedHandle::from_bytes(&[1u8, 0x30u8, 0x0Cu8]); // 3120 = 0x0C30
    let inv_w = OwnedHandle::from_raw(unsafe {
        rt_batt_bignum_op(15, a_signed.as_ptr(), m_signed.as_ptr(), empty.as_ptr(), 0)
    })
    .as_u8_vec();
    assert_eq!(inv_w[0], 1);
    assert_eq!(inv_w[1], 1);
    let inv_h = OwnedHandle::from_bytes(&inv_w[2..]);
    let inv_str = OwnedHandle::from_raw(unsafe {
        rt_batt_bignum_str_op(2, empty.as_ptr(), inv_h.as_ptr(), 10)
    })
    .as_u8_vec();
    assert_eq!(std::str::from_utf8(&inv_str[1..]).unwrap(), "2753");
}

#[test]
fn mem_ct_eq_and_volatile_wipe_unique_vs_shared() {
    let a = OwnedHandle::from_bytes(b"top-secret-key-0123456789");
    let b = OwnedHandle::from_bytes(b"top-secret-key-0123456789");
    let c = OwnedHandle::from_bytes(b"top-secret-key-0123456780");

    assert_eq!(unsafe { rt_batt_mem_ct_eq(a.as_ptr(), b.as_ptr()) }, 1);
    assert_eq!(unsafe { rt_batt_mem_ct_eq(a.as_ptr(), c.as_ptr()) }, 0);

    // Shared handle (strong == 2) refuses in-place wipe to protect CoW aliases.
    unsafe { rt_rc_inc(b.as_mut_ptr()) };
    assert_eq!(unsafe { rt_batt_mem_wipe_handle(b.as_mut_ptr()) }, 0);
    assert_eq!(b.as_u8_vec(), b"top-secret-key-0123456789");
    unsafe { rt_rc_dec(b.as_mut_ptr()) };

    // Unique handle (strong == 1) is volatile-scrubbed in place to all zeros!
    assert_eq!(unsafe { rt_batt_mem_wipe_handle(a.as_mut_ptr()) }, 1);
    assert!(a.as_u8_vec().iter().all(|&byte| byte == 0));
    assert_eq!(a.as_u8_vec().len(), 25);
}

#[test]
fn math_native_libm_unary_and_binary() {
    assert!((rt_batt_math_unary(0, 16.0) - 4.0).abs() < 1e-12);
    assert!((rt_batt_math_unary(1, std::f64::consts::FRAC_PI_2) - 1.0).abs() < 1e-12);
    assert!((rt_batt_math_unary(2, 0.0) - 1.0).abs() < 1e-12);
    assert!((rt_batt_math_unary(4, 1.0) - std::f64::consts::E).abs() < 1e-12);
    assert!((rt_batt_math_unary(5, std::f64::consts::E) - 1.0).abs() < 1e-12);
    assert!((rt_batt_math_unary(6, 256.0) - 8.0).abs() < 1e-12);
    assert!((rt_batt_math_unary(7, 1000.0) - 3.0).abs() < 1e-12);
    assert_eq!(rt_batt_math_unary(8, -2.1), -3.0);
    assert_eq!(rt_batt_math_unary(9, 2.1), 3.0);
    assert_eq!(rt_batt_math_unary(10, 2.5), 3.0);
    assert!((rt_batt_math_binary(0, 2.0, 10.0) - 1024.0).abs() < 1e-12);
    assert!((rt_batt_math_binary(1, 1.0, 1.0) - std::f64::consts::FRAC_PI_4).abs() < 1e-12);
}

#[test]
fn finch_io_write_bytes_null_guards_and_file_roundtrip() {
    use finch_rt::io::finch_io::{
        rt_finch_file_close, rt_finch_file_open, rt_finch_file_write_bytes,
        rt_finch_socket_write_bytes,
    };

    let raw_non_utf8 = OwnedHandle::from_bytes(&[0x00, 0xFF, 0xFE, 0x16, 0x03, 0x01, 0xDE, 0xAD]);

    // Null handle guards return IOERR_CLOSED (0).
    let mut out_ok = 0u64;
    let mut out_err: *mut BufferHeader = core::ptr::null_mut();
    let sock_rc = unsafe {
        rt_finch_socket_write_bytes(
            core::ptr::null_mut(),
            raw_non_utf8.as_ptr(),
            &mut out_ok,
            &mut out_err,
        )
    };
    assert_eq!(sock_rc, 0);
    let file_rc = unsafe {
        rt_finch_file_write_bytes(
            core::ptr::null_mut(),
            raw_non_utf8.as_ptr(),
            &mut out_ok,
            &mut out_err,
        )
    };
    assert_eq!(file_rc, 0);

    // Real temp file binary write (arbitrary non-UTF-8 bytes including NUL and 0xFF).
    let tmp_path = std::env::temp_dir().join(format!(
        "finch_rt_write_bytes_test_{}.bin",
        std::process::id()
    ));
    std::fs::write(&tmp_path, b"").unwrap();
    let path_h = OwnedHandle::from_str(tmp_path.to_str().unwrap());
    let open_rc = unsafe {
        rt_finch_file_open(
            path_h.as_ptr().cast::<BufferHeader>(),
            &mut out_ok,
            &mut out_err,
        )
    };
    assert_eq!(open_rc, -1); // STATUS_OK == -1
    let file_ptr = out_ok as *mut finch_rt::io::file::File;
    let wr_rc = unsafe {
        rt_finch_file_write_bytes(file_ptr, raw_non_utf8.as_ptr(), &mut out_ok, &mut out_err)
    };
    assert_eq!(wr_rc, -1); // STATUS_OK == -1
    unsafe { rt_finch_file_close(file_ptr) };
    let on_disk = std::fs::read(&tmp_path).unwrap();
    assert_eq!(
        on_disk,
        vec![0x00, 0xFF, 0xFE, 0x16, 0x03, 0x01, 0xDE, 0xAD]
    );
    let _ = std::fs::remove_file(&tmp_path);
}
