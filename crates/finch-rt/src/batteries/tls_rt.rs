//! Sans-IO `rustls` TLS 1.2 / 1.3 byte-pump engine C-ABI intrinsics for Finch
//! (`stdlib/tls/tls.finch`).
//!
//! Each TLS call has one purpose. Session lookup and locking are shared.

use crate::batteries::input::{Input, buffer_export};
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
use rustls_pki_types::pem::{self, PemObject};
use rustls_pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};

use crate::batteries::wire::{
    ERR_INTERNAL, ERR_INVALID_INPUT, encode_len_prefixed_pair, encode_tls_io_step_payload,
    encode_tls_session_info_payload, parse_tls_alpn_wire, parse_tls_client_config_wire, wire_err,
    wire_ok,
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
    CertificateDer::pem_slice_iter(pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("failed to parse PEM certificate: {e}"))
}

fn parse_pem_private_key(pem: &[u8]) -> Result<PrivateKeyDer<'static>, String> {
    PrivateKeyDer::from_pem_slice(pem).map_err(|e| match e {
        pem::Error::NoItemsFound => "no private key found in PEM".to_owned(),
        _ => format!("failed to parse PEM private key: {e}"),
    })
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

buffer_export! {
    /// Creates a sans-IO `rustls::ClientConnection`, drains the initial ClientHello
    /// ciphertext, and stores the session handle.
    ///
    /// Wire response: `[1, session_id_i64_be, ..initial_outbound_ciphertext]` or
    /// `[0, err_code, ..utf8_msg]`.
    fn rt_tls_client_new(
        server_name: text,
        config_wire: bytes,
    ) -> *mut ObjHeader => tls_client_new, worker;
}

fn tls_client_new(
    sni_res: Result<&str, core::str::Utf8Error>,
    wire_bytes: &[u8],
) -> *mut ObjHeader {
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

buffer_export! {
    /// Creates a sans-IO `rustls::ServerConnection` from PEM cert chain + private
    /// key + ALPN wire list, storing it in the session handle table.
    ///
    /// Wire response: `[1, session_id_i64_be]` or `[0, err_code, ..utf8_msg]`.
    fn rt_tls_server_new(
        cert_pem: bytes,
        key_pem: bytes,
        alpn_wire: bytes,
    ) -> *mut ObjHeader => tls_server_new, worker;
}

fn tls_server_new(cert_bytes: &[u8], key_bytes: &[u8], alpn_bytes: &[u8]) -> *mut ObjHeader {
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

fn with_session(id: i64, action: impl FnOnce(&mut TlsSession) -> *mut ObjHeader) -> *mut ObjHeader {
    let Ok(mut map) = session_table().lock() else {
        return wire_err(ERR_INTERNAL, "tls session table poisoned");
    };
    let Some(session) = map.get_mut(&id) else {
        return wire_err(ERR_INVALID_INPUT, "unknown tls session id");
    };
    action(session)
}

buffer_export! {
    /// Decrypts input. A nonzero `hold` leaves outgoing records queued, so that
    /// a caller which cannot write now keeps them in encryption order.
    fn rt_tls_feed_ciphertext(id: i64, data: bytes, hold: i64) -> *mut ObjHeader => feed_ciphertext, worker;
}

fn feed_ciphertext(id: i64, in_bytes: &[u8], hold: i64) -> *mut ObjHeader {
    with_session(id, |session| {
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

            if hold == 0 {
                match drain_outbound_tls(&mut session.conn) {
                    Ok(chunk) => out_cipher.extend_from_slice(&chunk),
                    Err(msg) => return wire_err(ERR_INTERNAL, &msg),
                }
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
    })
}

buffer_export! {
    fn rt_tls_write_plaintext(id: i64, data: bytes) -> *mut ObjHeader => write_plaintext, worker;
}

fn write_plaintext(id: i64, in_bytes: &[u8]) -> *mut ObjHeader {
    with_session(id, |session| {
        // rustls holds at most 64 KiB of unsent data. Take each part out as
        // records before adding the next.
        let mut out_cipher = Vec::new();
        let mut rest = in_bytes;
        loop {
            let (part, later) = rest.split_at(rest.len().min(32 * 1024));
            if let Err(e) = session.conn.writer().write_all(part) {
                return wire_err(ERR_INTERNAL, &format!("tls write plaintext failed: {e}"));
            }
            match drain_outbound_tls(&mut session.conn) {
                Ok(records) => out_cipher.extend_from_slice(&records),
                Err(msg) => return wire_err(ERR_INTERNAL, &msg),
            }
            if later.is_empty() {
                return wire_ok(&out_cipher);
            }
            rest = later;
        }
    })
}

buffer_export! {
    fn rt_tls_send_close_notify(id: i64) -> *mut ObjHeader => send_close_notify, worker;
}

fn send_close_notify(id: i64) -> *mut ObjHeader {
    with_session(id, |session| {
        session.conn.send_close_notify();
        match drain_outbound_tls(&mut session.conn) {
            Ok(out_cipher) => wire_ok(&out_cipher),
            Err(msg) => wire_err(ERR_INTERNAL, &msg),
        }
    })
}

buffer_export! {
    fn rt_tls_session_info(id: i64) -> *mut ObjHeader => session_info, worker;
}

fn session_info(id: i64) -> *mut ObjHeader {
    with_session(id, |session| {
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
    })
}

/// Frees a TLS session handle idempotently, returning `[1]`.
///
/// # Safety
/// Pure scalar C-ABI entry point; returns a freshly owned RC=1 `[UInt8]` handle.
#[unsafe(no_mangle)]
// KANI: proof_batteries_wire_ok_and_err_encoding
pub unsafe extern "C" fn rt_tls_free(session_id: i64) -> *mut ObjHeader {
    remove_session(session_id);
    wire_ok(&[])
}

fn remove_session(session_id: i64) {
    // Drop the session after releasing the registry lock.
    let removed = session_table()
        .lock()
        .ok()
        .and_then(|mut map| map.remove(&session_id));
    drop(removed);
}

buffer_export! {
    /// Final release never runs a transport callback or sends a record.
    fn rt_tls_dispose(session_id: i64) -> i64 => dispose_session;
}

fn dispose_session(session_id: i64) -> i64 {
    crate::batteries_sys::dispose::defer(move || remove_session(session_id));
    0
}

buffer_export! {
    /// Generates a self-signed X.509 certificate and private key in PEM format for
    /// comma-separated SANs (e.g. `"localhost,127.0.0.1"`).
    ///
    /// Wire response: `[1, cert_len_u32_be, ..cert_pem, key_len_u32_be, ..key_pem]`
    /// or `[0, err_code, ..utf8_msg]`.
    fn rt_tls_self_signed_cert(
        hostnames_csv: input,
    ) -> *mut ObjHeader => tls_self_signed_cert, worker;
}

fn tls_self_signed_cert(hostnames_csv: Input<'_>) -> *mut ObjHeader {
    let csv = match hostnames_csv.text() {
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
    let key_pem = ck.signing_key.serialize_pem();
    match encode_len_prefixed_pair(cert_pem.as_bytes(), key_pem.as_bytes()) {
        Ok(payload) => wire_ok(&payload),
        Err((code, msg)) => wire_err(code, msg),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload(wire: *mut ObjHeader) -> Vec<u8> {
        // SAFETY: Each operation returns one new byte array, released here.
        let bytes = unsafe {
            let array = wire.cast();
            let len = crate::collections::rt_array_len(array);
            let data = crate::collections::array::rt_array_data_ptr(array);
            let bytes = std::slice::from_raw_parts(data, len).to_vec();
            crate::arc::header::rt_rc_dec(wire);
            bytes
        };
        assert_eq!(
            bytes.first(),
            Some(&1),
            "{}",
            String::from_utf8_lossy(&bytes)
        );
        bytes[1..].to_vec()
    }

    /// The outgoing records and plaintext of one step.
    fn step(id: i64, input: &[u8], hold: i64) -> (Vec<u8>, Vec<u8>) {
        let bytes = payload(feed_ciphertext(id, input, hold));
        let size = |at: usize| {
            u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]) as usize
        };
        let end = 5 + size(1);
        (
            bytes[5..end].to_vec(),
            bytes[end + 4..end + 4 + size(end)].to_vec(),
        )
    }

    #[test]
    fn held_replies_keep_their_place_in_the_record_order() -> Result<(), String> {
        let identity = rcgen::generate_simple_self_signed(vec!["localhost".into()])
            .map_err(|e| e.to_string())?;
        let cert = identity.cert.pem();
        let key = identity.signing_key.serialize_pem();
        let server = payload(tls_server_new(cert.as_bytes(), key.as_bytes(), &[0, 0]));
        let server = i64::from_be_bytes(server[..8].try_into().map_err(|_| "id")?);
        let provider = ring_provider();
        let config = rustls::ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoCertificateVerification { provider }))
            .with_no_client_auth();
        let name = "localhost".try_into().map_err(|_| "name")?;
        let conn =
            rustls::ClientConnection::new(Arc::new(config), name).map_err(|e| e.to_string())?;
        let client = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
        session_table().lock().map_err(|e| e.to_string())?.insert(
            client,
            TlsSession {
                conn: conn.into(),
                peer_closed: false,
            },
        );
        let mut to_server = payload(write_plaintext(client, b""));
        while !to_server.is_empty() {
            let (to_client, _) = step(server, &to_server, 0);
            (to_server, _) = step(client, &to_client, 0);
        }

        // The server asks for new keys while another client task is writing.
        with_session(server, |session| {
            assert!(session.conn.refresh_traffic_keys().is_ok());
            wire_ok(&[])
        });
        let update = payload(write_plaintext(server, b""));
        let earlier = payload(write_plaintext(client, b"before "));
        let (reply, _) = step(client, &update, 1);
        assert!(
            reply.is_empty(),
            "the reply must wait for the writer's turn"
        );
        let later = payload(write_plaintext(client, b"after"));
        assert_eq!(
            step(server, &[earlier, later].concat(), 0).1,
            b"before after"
        );
        remove_session(client);
        remove_session(server);
        Ok(())
    }

    #[test]
    fn pem_bundle_selects_only_matching_sections() -> Result<(), String> {
        let identity = rcgen::generate_simple_self_signed(vec!["localhost".into()])
            .map_err(|e| e.to_string())?;
        let cert = identity.cert.pem();
        let key = identity.signing_key.serialize_pem();
        let bundle = format!("{cert}{key}{cert}");
        let chain = parse_pem_certs(bundle.as_bytes())?;
        assert_eq!(
            chain,
            [identity.cert.der().clone(), identity.cert.der().clone()]
        );
        let parsed = parse_pem_private_key(bundle.as_bytes())?;
        assert!(parsed.secret_der() == identity.signing_key.serialize_der());
        Ok(())
    }

    #[test]
    fn missing_and_malformed_pem_have_distinct_errors() {
        assert!(matches!(parse_pem_certs(b""), Ok(certs) if certs.is_empty()));
        assert!(matches!(
            parse_pem_private_key(b""),
            Err(message) if message == "no private key found in PEM"
        ));
        let invalid = b"-----BEGIN PRIVATE KEY-----\n!!!\n-----END PRIVATE KEY-----\n";
        assert!(matches!(
            parse_pem_private_key(invalid),
            Err(message) if message.starts_with("failed to parse PEM private key")
        ));
        let malformed = b"-----BEGIN CERTIFICATE-----\n!!!\n-----END CERTIFICATE-----\n";
        assert!(parse_pem_certs(malformed).is_err());
    }
}
