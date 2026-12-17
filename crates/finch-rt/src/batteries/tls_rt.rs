//! Sans-IO `rustls` TLS 1.2 / 1.3 byte-pump engine C-ABI intrinsics for Finch
//! (`stdlib/tls/tls.finch`).
//!
//! Exposes the 5 exact sans-IO C-ABI symbols:
//! 1. `rt_batt_tls_client_new`
//! 2. `rt_batt_tls_server_new`
//! 3. `rt_batt_tls_io`
//! 4. `rt_batt_tls_free`
//! 5. `rt_batt_tls_self_signed_cert`

use std::collections::HashMap;
use std::io::{Cursor, ErrorKind, Read, Write};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use finch_abi::ObjHeader;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::{
    ClientConfig, ClientConnection, Connection, DigitallySignedStruct, Error as TlsError,
    ProtocolVersion, RootCertStore, ServerConfig, ServerConnection, SignatureScheme,
};
use rustls_pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};

use crate::batteries::wire::{
    ERR_INTERNAL, ERR_INVALID_INPUT, encode_len_prefixed_pair, encode_tls_io_step_payload,
    encode_tls_session_info_payload, parse_tls_alpn_wire, parse_tls_client_config_wire,
    read_bytes_obj, read_str_obj, wire_err, wire_ok,
};

struct TlsSession {
    conn: Connection,
    peer_closed: bool,
}

static NEXT_SESSION_ID: AtomicI64 = AtomicI64::new(1);
static SESSIONS: OnceLock<Mutex<HashMap<i64, TlsSession>>> = OnceLock::new();

fn session_table() -> &'static Mutex<HashMap<i64, TlsSession>> {
    SESSIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

#[allow(deprecated)]
fn ring_provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

#[derive(Debug)]
struct NoCertificateVerification {
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for NoCertificateVerification {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn parse_pem_certs(pem: &[u8]) -> Result<Vec<CertificateDer<'static>>, String> {
    let mut cursor = Cursor::new(pem);
    let mut certs = Vec::new();
    for item in rustls_pemfile::certs(&mut cursor) {
        let cert = item.map_err(|e| format!("failed to parse PEM certificate: {e}"))?;
        certs.push(cert);
    }
    Ok(certs)
}

fn parse_pem_private_key(pem: &[u8]) -> Result<PrivateKeyDer<'static>, String> {
    let mut cursor = Cursor::new(pem);
    match rustls_pemfile::private_key(&mut cursor) {
        Ok(Some(key)) => Ok(key),
        Ok(None) => Err("no private key found in PEM".to_owned()),
        Err(e) => Err(format!("failed to parse PEM private key: {e}")),
    }
}

fn drain_outbound_tls(conn: &mut Connection) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    while conn.wants_write() {
        let n = conn
            .write_tls(&mut out)
            .map_err(|e| format!("tls write_tls failed: {e}"))?;
        if n == 0 {
            break;
        }
    }
    Ok(out)
}

fn drain_inbound_plaintext(
    conn: &mut Connection,
    plain: &mut Vec<u8>,
    peer_closed: &mut bool,
) -> Result<(), String> {
    let mut chunk = [0u8; 4096];
    loop {
        match conn.reader().read(&mut chunk) {
            Ok(0) => {
                *peer_closed = true;
                break;
            }
            Ok(n) => {
                plain.extend_from_slice(&chunk[..n]);
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                break;
            }
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => {
                *peer_closed = true;
                break;
            }
            Err(e) => {
                return Err(format!("tls plaintext read failed: {e}"));
            }
        }
    }
    Ok(())
}

/// Creates a sans-IO `rustls::ClientConnection`, drains the initial ClientHello
/// ciphertext, and stores the session handle.
///
/// Wire response: `[1, session_id_i64_be, ..initial_outbound_ciphertext]` or
/// `[0, err_code, ..utf8_msg]`.
///
/// # Safety
/// `server_name` and `config_wire` must each be null or a valid live Finch `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_batteries_tls_wire_parsing_and_encoding
pub unsafe extern "C" fn rt_batt_tls_client_new(
    server_name: *const ObjHeader,
    config_wire: *const ObjHeader,
) -> *mut ObjHeader {
    // SAFETY: Caller guarantees `server_name` and `config_wire` are null or live `BufferHeader`s.
    // KANI: proof_batteries_tls_wire_parsing_and_encoding
    let (sni_res, wire_bytes) = unsafe { (read_str_obj(server_name), read_bytes_obj(config_wire)) };
    let sni_str = match sni_res {
        Ok(s) => s,
        Err(_) => return wire_err(ERR_INVALID_INPUT, "invalid utf-8 server name"),
    };
    let parsed_cfg = match parse_tls_client_config_wire(wire_bytes) {
        Ok(c) => c,
        Err((code, msg)) => return wire_err(code, msg),
    };
    let server_name_typed = match ServerName::try_from(sni_str.to_owned()) {
        Ok(s) => s,
        Err(_) => return wire_err(ERR_INVALID_INPUT, "invalid TLS server name"),
    };

    let provider = ring_provider();
    let builder = match ClientConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()
    {
        Ok(b) => b,
        Err(e) => return wire_err(ERR_INTERNAL, &format!("tls protocol config failed: {e}")),
    };

    let mut root_store = RootCertStore::empty();
    if parsed_cfg.use_webpki_roots {
        root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    }
    if !parsed_cfg.ca_pem.is_empty() {
        let ca_certs = match parse_pem_certs(parsed_cfg.ca_pem) {
            Ok(c) => c,
            Err(msg) => return wire_err(ERR_INVALID_INPUT, &msg),
        };
        let (added, _) = root_store.add_parsable_certificates(ca_certs);
        if added == 0 {
            return wire_err(ERR_INVALID_INPUT, "no valid CA certificates in PEM");
        }
    }

    let wants_client_auth =
        !parsed_cfg.client_cert_pem.is_empty() || !parsed_cfg.client_key_pem.is_empty();
    let mut client_cfg = if parsed_cfg.danger_accept_invalid_certs {
        let verifier = Arc::new(NoCertificateVerification {
            provider: Arc::clone(&provider),
        });
        let w = builder
            .dangerous()
            .with_custom_certificate_verifier(verifier);
        if wants_client_auth {
            let chain = match parse_pem_certs(parsed_cfg.client_cert_pem) {
                Ok(c) if !c.is_empty() => c,
                Ok(_) => return wire_err(ERR_INVALID_INPUT, "empty client certificate PEM"),
                Err(msg) => return wire_err(ERR_INVALID_INPUT, &msg),
            };
            let key = match parse_pem_private_key(parsed_cfg.client_key_pem) {
                Ok(k) => k,
                Err(msg) => return wire_err(ERR_INVALID_INPUT, &msg),
            };
            match w.with_client_auth_cert(chain, key) {
                Ok(cfg) => cfg,
                Err(e) => return wire_err(ERR_INVALID_INPUT, &format!("invalid client auth: {e}")),
            }
        } else {
            w.with_no_client_auth()
        }
    } else {
        let w = builder.with_root_certificates(root_store);
        if wants_client_auth {
            let chain = match parse_pem_certs(parsed_cfg.client_cert_pem) {
                Ok(c) if !c.is_empty() => c,
                Ok(_) => return wire_err(ERR_INVALID_INPUT, "empty client certificate PEM"),
                Err(msg) => return wire_err(ERR_INVALID_INPUT, &msg),
            };
            let key = match parse_pem_private_key(parsed_cfg.client_key_pem) {
                Ok(k) => k,
                Err(msg) => return wire_err(ERR_INVALID_INPUT, &msg),
            };
            match w.with_client_auth_cert(chain, key) {
                Ok(cfg) => cfg,
                Err(e) => return wire_err(ERR_INVALID_INPUT, &format!("invalid client auth: {e}")),
            }
        } else {
            w.with_no_client_auth()
        }
    };

    client_cfg.alpn_protocols = parsed_cfg.alpn_protocols;

    let client_conn = match ClientConnection::new(Arc::new(client_cfg), server_name_typed) {
        Ok(c) => c,
        Err(e) => return wire_err(ERR_INTERNAL, &format!("tls client init failed: {e}")),
    };
    let mut conn = Connection::Client(client_conn);
    let initial_out = match drain_outbound_tls(&mut conn) {
        Ok(b) => b,
        Err(msg) => return wire_err(ERR_INTERNAL, &msg),
    };

    let session_id = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
    {
        let Ok(mut map) = session_table().lock() else {
            return wire_err(ERR_INTERNAL, "tls session table poisoned");
        };
        map.insert(
            session_id,
            TlsSession {
                conn,
                peer_closed: false,
            },
        );
    }

    let mut payload = Vec::with_capacity(8 + initial_out.len());
    payload.extend_from_slice(&session_id.to_be_bytes());
    payload.extend_from_slice(&initial_out);
    wire_ok(&payload)
}

/// Creates a sans-IO `rustls::ServerConnection` from PEM cert chain + private
/// key + ALPN wire list, storing it in the session handle table.
///
/// Wire response: `[1, session_id_i64_be]` or `[0, err_code, ..utf8_msg]`.
///
/// # Safety
/// `cert_pem`, `key_pem`, and `alpn_wire` must each be null or a valid live Finch `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_batteries_tls_wire_parsing_and_encoding
pub unsafe extern "C" fn rt_batt_tls_server_new(
    cert_pem: *const ObjHeader,
    key_pem: *const ObjHeader,
    alpn_wire: *const ObjHeader,
) -> *mut ObjHeader {
    // SAFETY: Caller guarantees all handles are null or live `BufferHeader`s.
    // KANI: proof_batteries_tls_wire_parsing_and_encoding
    let (cert_bytes, key_bytes, alpn_bytes) = unsafe {
        (
            read_bytes_obj(cert_pem),
            read_bytes_obj(key_pem),
            read_bytes_obj(alpn_wire),
        )
    };
    let alpn_protocols = match parse_tls_alpn_wire(alpn_bytes) {
        Ok(a) => a,
        Err((code, msg)) => return wire_err(code, msg),
    };
    let certs = match parse_pem_certs(cert_bytes) {
        Ok(c) if !c.is_empty() => c,
        Ok(_) => return wire_err(ERR_INVALID_INPUT, "empty server certificate PEM"),
        Err(msg) => return wire_err(ERR_INVALID_INPUT, &msg),
    };
    let key = match parse_pem_private_key(key_bytes) {
        Ok(k) => k,
        Err(msg) => return wire_err(ERR_INVALID_INPUT, &msg),
    };

    let provider = ring_provider();
    let builder =
        match ServerConfig::builder_with_provider(provider).with_safe_default_protocol_versions() {
            Ok(b) => b,
            Err(e) => {
                return wire_err(
                    ERR_INTERNAL,
                    &format!("tls server protocol config failed: {e}"),
                );
            }
        };
    let mut server_cfg = match builder.with_no_client_auth().with_single_cert(certs, key) {
        Ok(cfg) => cfg,
        Err(e) => return wire_err(ERR_INVALID_INPUT, &format!("invalid server cert/key: {e}")),
    };
    server_cfg.alpn_protocols = alpn_protocols;

    let server_conn = match ServerConnection::new(Arc::new(server_cfg)) {
        Ok(c) => c,
        Err(e) => return wire_err(ERR_INTERNAL, &format!("tls server init failed: {e}")),
    };

    let session_id = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
    {
        let Ok(mut map) = session_table().lock() else {
            return wire_err(ERR_INTERNAL, "tls session table poisoned");
        };
        map.insert(
            session_id,
            TlsSession {
                conn: Connection::Server(server_conn),
                peer_closed: false,
            },
        );
    }

    wire_ok(&session_id.to_be_bytes())
}

/// Executes a sans-IO TLS byte-pump operation on `session_id`:
/// - `op = 1`: `feed_ciphertext_and_step` -> `[1, state_u8, out_cipher_len_u32_be, ..out_cipher, plain_len_u32_be, ..plain]`
/// - `op = 2`: `write_plaintext` -> `[1, ..out_cipher]`
/// - `op = 3`: `send_close_notify` -> `[1, ..out_cipher]`
/// - `op = 4`: `session_info` -> `[1, state_u8, proto_u8, alpn_len_u16_be, ..alpn]`
///
/// # Safety
/// `data` must be null or a valid live Finch `[UInt8]` / `String` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_batteries_tls_wire_parsing_and_encoding
pub unsafe extern "C" fn rt_batt_tls_io(
    session_id: i64,
    op: i64,
    data: *const ObjHeader,
) -> *mut ObjHeader {
    // SAFETY: Caller guarantees `data` is null or a live `BufferHeader`.
    // KANI: proof_batteries_tls_wire_parsing_and_encoding
    let in_bytes = unsafe { read_bytes_obj(data) };

    let Ok(mut map) = session_table().lock() else {
        return wire_err(ERR_INTERNAL, "tls session table poisoned");
    };
    let Some(session) = map.get_mut(&session_id) else {
        return wire_err(ERR_INVALID_INPUT, "unknown tls session id");
    };

    match op {
        1 => {
            let mut remaining = in_bytes;
            let mut plain = Vec::new();
            let mut out_cipher = Vec::new();
            loop {
                if !remaining.is_empty() {
                    let mut cursor = Cursor::new(remaining);
                    match session.conn.read_tls(&mut cursor) {
                        Ok(n) => {
                            let consumed = cursor.position() as usize;
                            remaining = &remaining[consumed..];
                            if n == 0 && !remaining.is_empty() {
                                return wire_err(ERR_INTERNAL, "tls read_tls made no progress");
                            }
                        }
                        Err(e) => {
                            return wire_err(ERR_INTERNAL, &format!("tls read_tls failed: {e}"));
                        }
                    }
                }

                match session.conn.process_new_packets() {
                    Ok(io_state) => {
                        if io_state.plaintext_bytes_to_read() > 0 || io_state.peer_has_closed() {
                            if let Err(msg) = drain_inbound_plaintext(
                                &mut session.conn,
                                &mut plain,
                                &mut session.peer_closed,
                            ) {
                                return wire_err(ERR_INTERNAL, &msg);
                            }
                            if io_state.peer_has_closed() {
                                session.peer_closed = true;
                            }
                        }
                    }
                    Err(e) => {
                        return wire_err(ERR_INVALID_INPUT, &format!("tls protocol error: {e}"));
                    }
                }

                match drain_outbound_tls(&mut session.conn) {
                    Ok(chunk) => out_cipher.extend_from_slice(&chunk),
                    Err(msg) => return wire_err(ERR_INTERNAL, &msg),
                }

                if remaining.is_empty() {
                    break;
                }
            }

            let state_u8 = if session.peer_closed {
                2u8
            } else if session.conn.is_handshaking() {
                0u8
            } else {
                1u8
            };
            match encode_tls_io_step_payload(state_u8, &out_cipher, &plain) {
                Ok(payload) => wire_ok(&payload),
                Err((code, msg)) => wire_err(code, msg),
            }
        }
        2 => {
            if !in_bytes.is_empty()
                && let Err(e) = session.conn.writer().write_all(in_bytes)
            {
                return wire_err(ERR_INTERNAL, &format!("tls write plaintext failed: {e}"));
            }
            match drain_outbound_tls(&mut session.conn) {
                Ok(out_cipher) => wire_ok(&out_cipher),
                Err(msg) => wire_err(ERR_INTERNAL, &msg),
            }
        }
        3 => {
            session.conn.send_close_notify();
            match drain_outbound_tls(&mut session.conn) {
                Ok(out_cipher) => wire_ok(&out_cipher),
                Err(msg) => wire_err(ERR_INTERNAL, &msg),
            }
        }
        4 => {
            let state_u8 = if session.conn.is_handshaking() {
                0u8
            } else {
                1u8
            };
            let proto_u8 = match session.conn.protocol_version() {
                Some(ProtocolVersion::TLSv1_2) => 12u8,
                Some(ProtocolVersion::TLSv1_3) => 13u8,
                _ => 0u8,
            };
            let alpn = session.conn.alpn_protocol().unwrap_or(&[]);
            match encode_tls_session_info_payload(state_u8, proto_u8, alpn) {
                Ok(payload) => wire_ok(&payload),
                Err((code, msg)) => wire_err(code, msg),
            }
        }
        _ => wire_err(ERR_INVALID_INPUT, "unknown tls io operation"),
    }
}

/// Frees a TLS session handle idempotently, returning `[1]`.
///
/// # Safety
/// Pure scalar C-ABI entry point; returns a freshly owned RC=1 `[UInt8]` handle.
#[unsafe(no_mangle)]
// KANI: proof_batteries_wire_ok_and_err_encoding
pub unsafe extern "C" fn rt_batt_tls_free(session_id: i64) -> *mut ObjHeader {
    if let Ok(mut map) = session_table().lock() {
        let _ = map.remove(&session_id);
    }
    wire_ok(&[])
}

/// Generates a self-signed X.509 certificate and private key in PEM format for
/// comma-separated SANs (e.g. `"localhost,127.0.0.1"`).
///
/// Wire response: `[1, cert_len_u32_be, ..cert_pem, key_len_u32_be, ..key_pem]`
/// or `[0, err_code, ..utf8_msg]`.
///
/// # Safety
/// `hostnames_csv` must be null or a valid live Finch `String` / `[UInt8]` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_batteries_tls_wire_parsing_and_encoding
pub unsafe extern "C" fn rt_batt_tls_self_signed_cert(
    hostnames_csv: *const ObjHeader,
) -> *mut ObjHeader {
    // SAFETY: Caller guarantees `hostnames_csv` is null or a live `BufferHeader`.
    // KANI: proof_batteries_tls_wire_parsing_and_encoding
    let csv = match unsafe { read_str_obj(hostnames_csv) } {
        Ok(s) => s,
        Err(_) => return wire_err(ERR_INVALID_INPUT, "invalid utf-8 hostnames"),
    };
    let mut sans: Vec<String> = csv
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    if sans.is_empty() {
        sans.push("localhost".to_owned());
    }
    let ck = match rcgen::generate_simple_self_signed(sans) {
        Ok(ck) => ck,
        Err(e) => {
            return wire_err(
                ERR_INTERNAL,
                &format!("self-signed cert generation failed: {e}"),
            );
        }
    };
    let cert_pem = ck.cert.pem();
    let key_pem = ck.key_pair.serialize_pem();
    match encode_len_prefixed_pair(cert_pem.as_bytes(), key_pem.as_bytes()) {
        Ok(payload) => wire_ok(&payload),
        Err((code, msg)) => wire_err(code, msg),
    }
}
