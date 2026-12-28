//! Sans-IO `rustls` TLS 1.2 / 1.3 byte-pump engine C-ABI intrinsics for Finch
//! (`stdlib/tls/tls.finch`).
//!
//! Each TLS call has one purpose. Session lookup and locking are shared.

use crate::batteries::input::{Input, NewBytes, buffer_export};
use crate::batteries::registry::Registry;
use crate::batteries::server_end_point::server_end_point;
use std::io::{Cursor, ErrorKind, Read, Write};
use std::sync::{Arc, Mutex};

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
    ERR_INTERNAL, ERR_INVALID_INPUT, ERR_LIMIT_EXCEEDED, Fault, WIRE_OK, alloc_u8_array_parts,
    alloc_u8_array_slices, encode_len_prefixed_pair, encode_tls_session_info_payload,
    parse_tls_alpn_wire, parse_tls_client_config_wire, wire_ok, wire_reply,
};

struct TlsSession {
    conn: Connection,
    /// The certificate that a server shows. A client learns it from its peer.
    shown: Option<CertificateDer<'static>>,
    peer_closed: bool,
}

/// Each session has its own lock, so that connections encrypt in parallel.
static SESSIONS: Registry<Arc<Mutex<TlsSession>>> = Registry::new();

fn open_session(conn: Connection, shown: Option<CertificateDer<'static>>) -> Result<i64, Fault> {
    let session = TlsSession {
        conn,
        shown,
        peer_closed: false,
    };
    Ok(SESSIONS
        .open(Arc::new(Mutex::new(session)))
        .map_err(|_| (ERR_INTERNAL, "tls session limit"))?)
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

/// The certificates and the key that prove one side's identity. `empty` is
/// the message for a PEM without a certificate.
fn parse_identity(
    chain: &[u8],
    key: &[u8],
    empty: &'static str,
) -> Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>), Fault> {
    let invalid = |message| (ERR_INVALID_INPUT, message);
    let chain = parse_pem_certs(chain).map_err(invalid)?;
    if chain.is_empty() {
        return Err((ERR_INVALID_INPUT, empty).into());
    }
    Ok((chain, parse_pem_private_key(key).map_err(invalid)?))
}

fn drain_outbound_tls(conn: &mut Connection, out: &mut Vec<u8>) -> Result<(), Fault> {
    while conn.wants_write() {
        let n = conn
            .write_tls(out)
            .map_err(|e| (ERR_INTERNAL, format!("tls write_tls failed: {e}")))?;
        if n == 0 {
            break;
        }
    }
    Ok(())
}

fn drain_inbound_plaintext(
    conn: &mut Connection,
    plain: &mut Vec<u8>,
    peer_closed: &mut bool,
) -> Result<(), Fault> {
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
                return Err((ERR_INTERNAL, format!("tls plaintext read failed: {e}")).into());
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
    #[builtin("tls", Allocate)]
    fn rt_tls_client_new(
        server_name: text,
        config_wire: bytes,
    ) -> NewBytes => tls_client_new, worker;
}

fn tls_client_new(
    sni_res: Result<&str, core::str::Utf8Error>,
    wire_bytes: &[u8],
) -> *mut ObjHeader {
    wire_reply(|| {
        let sni = sni_res.map_err(|_| (ERR_INVALID_INPUT, "invalid utf-8 server name"))?;
        let parsed = parse_tls_client_config_wire(wire_bytes)?;
        let server_name = ServerName::try_from(sni.to_owned())
            .map_err(|_| (ERR_INVALID_INPUT, "invalid TLS server name"))?;

        let provider = ring_provider();
        let builder = ClientConfig::builder_with_provider(Arc::clone(&provider))
            .with_safe_default_protocol_versions()
            .map_err(|e| (ERR_INTERNAL, format!("tls protocol config failed: {e}")))?;

        let mut roots = RootCertStore::empty();
        if parsed.use_webpki_roots {
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        }
        if !parsed.ca_pem.is_empty() {
            let certs = parse_pem_certs(parsed.ca_pem).map_err(|e| (ERR_INVALID_INPUT, e))?;
            let (added, _) = roots.add_parsable_certificates(certs);
            if added == 0 {
                return Err((ERR_INVALID_INPUT, "no valid CA certificates in PEM").into());
            }
        }

        let builder = if parsed.danger_accept_invalid_certs {
            builder
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(NoCertificateVerification { provider }))
        } else {
            builder.with_root_certificates(roots)
        };
        let anonymous = parsed.client_cert_pem.is_empty() && parsed.client_key_pem.is_empty();
        let mut config = if anonymous {
            builder.with_no_client_auth()
        } else {
            let (chain, key) = parse_identity(
                parsed.client_cert_pem,
                parsed.client_key_pem,
                "empty client certificate PEM",
            )?;
            builder
                .with_client_auth_cert(chain, key)
                .map_err(|e| (ERR_INVALID_INPUT, format!("invalid client auth: {e}")))?
        };
        config.alpn_protocols = parsed.alpn_protocols;

        let mut conn = ClientConnection::new(Arc::new(config), server_name)
            .map(Connection::Client)
            .map_err(|e| (ERR_INTERNAL, format!("tls client init failed: {e}")))?;
        let mut hello = Vec::new();
        drain_outbound_tls(&mut conn, &mut hello)?;
        let id = open_session(conn, None)?.to_be_bytes();
        Ok(alloc_u8_array_parts([&[WIRE_OK], &id, hello.as_slice()]))
    })
}

buffer_export! {
    /// Creates a sans-IO `rustls::ServerConnection` from PEM cert chain + private
    /// key + ALPN wire list, storing it in the session handle table.
    ///
    /// Wire response: `[1, session_id_i64_be]` or `[0, err_code, ..utf8_msg]`.
    #[builtin("tls", Allocate)]
    fn rt_tls_server_new(
        cert_pem: text_bytes,
        key_pem: text_bytes,
        alpn_wire: bytes,
    ) -> NewBytes => tls_server_new, worker;
}

fn tls_server_new(cert_bytes: &[u8], key_bytes: &[u8], alpn_bytes: &[u8]) -> *mut ObjHeader {
    wire_reply(|| {
        let alpn_protocols = parse_tls_alpn_wire(alpn_bytes)?;
        let (chain, key) = parse_identity(cert_bytes, key_bytes, "empty server certificate PEM")?;
        let shown = chain.first().cloned();
        let mut config = ServerConfig::builder_with_provider(ring_provider())
            .with_safe_default_protocol_versions()
            .map_err(|e| {
                (
                    ERR_INTERNAL,
                    format!("tls server protocol config failed: {e}"),
                )
            })?
            .with_no_client_auth()
            .with_single_cert(chain, key)
            .map_err(|e| (ERR_INVALID_INPUT, format!("invalid server cert/key: {e}")))?;
        config.alpn_protocols = alpn_protocols;

        let conn = ServerConnection::new(Arc::new(config))
            .map_err(|e| (ERR_INTERNAL, format!("tls server init failed: {e}")))?;
        Ok(wire_ok(
            &open_session(Connection::Server(conn), shown)?.to_be_bytes(),
        ))
    })
}

fn with_session(
    id: i64,
    action: impl FnOnce(&mut TlsSession) -> Result<*mut ObjHeader, Fault>,
) -> *mut ObjHeader {
    wire_reply(|| {
        let shared = SESSIONS
            .get(id)
            .ok_or((ERR_INVALID_INPUT, "unknown tls session id"))?;
        let mut session = shared
            .lock()
            .map_err(|_| (ERR_INTERNAL, "tls session poisoned"))?;
        action(&mut session)
    })
}

buffer_export! {
    /// Decrypts input. A nonzero `hold` leaves outgoing records queued, so that
    /// a caller which cannot write now keeps them in encryption order.
    #[builtin("tls", Blocking)]
    fn rt_tls_feed_ciphertext(
        id: i64,
        data: bytes,
        hold: i64,
    ) -> NewBytes => feed_ciphertext, worker;
}

fn feed_ciphertext(id: i64, in_bytes: &[u8], hold: i64) -> *mut ObjHeader {
    with_session(id, |session| {
        let mut remaining = in_bytes;
        let mut plain = Vec::new();
        let mut out_cipher = Vec::new();
        loop {
            // RFC 8446, section 6.1: ignore whatever follows a closing alert. rustls takes no
            // more bytes then, and the records before the alert must still get through.
            if session.peer_closed {
                remaining = &[];
            }
            if !remaining.is_empty() {
                let mut cursor = Cursor::new(remaining);
                let n = session
                    .conn
                    .read_tls(&mut cursor)
                    .map_err(|e| (ERR_INTERNAL, format!("tls read_tls failed: {e}")))?;
                let consumed = cursor.position() as usize;
                remaining = &remaining[consumed..];
                if n == 0 && !remaining.is_empty() {
                    return Err((ERR_INTERNAL, "tls read_tls made no progress").into());
                }
            }

            let io_state = session
                .conn
                .process_new_packets()
                .map_err(|e| (ERR_INVALID_INPUT, format!("tls protocol error: {e}")))?;
            if io_state.plaintext_bytes_to_read() > 0 || io_state.peer_has_closed() {
                drain_inbound_plaintext(&mut session.conn, &mut plain, &mut session.peer_closed)?;
                session.peer_closed |= io_state.peer_has_closed();
            }

            if hold == 0 {
                drain_outbound_tls(&mut session.conn, &mut out_cipher)?;
            }

            if remaining.is_empty() {
                break;
            }
        }

        // The caller learns that it still has to send what it left queued.
        let owes = if session.conn.wants_write() { 4u8 } else { 0 };
        let state_u8 = if session.peer_closed {
            2u8
        } else if session.conn.is_handshaking() {
            0u8
        } else {
            1u8
        };
        let c_len = u32::try_from(out_cipher.len())
            .map_err(|_| (ERR_LIMIT_EXCEEDED, "tls ciphertext exceeds u32::MAX"))?
            .to_be_bytes();
        let p_len = u32::try_from(plain.len())
            .map_err(|_| (ERR_LIMIT_EXCEEDED, "tls plaintext exceeds u32::MAX"))?
            .to_be_bytes();
        let header = [
            WIRE_OK,
            state_u8 | owes,
            c_len[0],
            c_len[1],
            c_len[2],
            c_len[3],
        ];
        Ok(alloc_u8_array_slices(&[
            &header,
            &out_cipher,
            &p_len,
            &plain,
        ]))
    })
}

buffer_export! {
    #[builtin("tls", Blocking)]
    fn rt_tls_write_plaintext(id: i64, data: bytes) -> NewBytes => write_plaintext, worker;
}

fn write_plaintext(id: i64, in_bytes: &[u8]) -> *mut ObjHeader {
    with_session(id, |session| {
        // rustls holds at most 64 KiB of unsent data. Take each part out as
        // records before adding the next.
        let mut out_cipher = Vec::new();
        let mut rest = in_bytes;
        loop {
            let (part, later) = rest.split_at(rest.len().min(32 * 1024));
            session
                .conn
                .writer()
                .write_all(part)
                .map_err(|e| (ERR_INTERNAL, format!("tls write plaintext failed: {e}")))?;
            drain_outbound_tls(&mut session.conn, &mut out_cipher)?;
            if later.is_empty() {
                return Ok(wire_ok(&out_cipher));
            }
            rest = later;
        }
    })
}

buffer_export! {
    #[builtin("tls", Blocking)]
    fn rt_tls_send_close_notify(id: i64) -> NewBytes => send_close_notify, worker;
}

fn send_close_notify(id: i64) -> *mut ObjHeader {
    with_session(id, |session| {
        session.conn.send_close_notify();
        let mut out = Vec::new();
        drain_outbound_tls(&mut session.conn, &mut out)?;
        Ok(wire_ok(&out))
    })
}

buffer_export! {
    #[builtin("tls", Blocking)]
    fn rt_tls_session_info(id: i64) -> NewBytes => session_info, worker;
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
        let payload = encode_tls_session_info_payload(state_u8, proto_u8, alpn)?;
        Ok(wire_ok(&payload))
    })
}

buffer_export! {
    /// The channel binding `tls-server-end-point`, which is the same at both ends.
    #[builtin("tls", Blocking)]
    fn rt_tls_server_end_point(id: i64) -> NewBytes => session_end_point, worker;
}

fn session_end_point(id: i64) -> *mut ObjHeader {
    with_session(id, |session| {
        // Before the end of the handshake nobody has proved to own the certificate.
        if session.conn.is_handshaking() {
            return Err((ERR_INVALID_INPUT, "tls handshake is not complete").into());
        }
        let certificate = match &session.conn {
            Connection::Client(client) => client.peer_certificates().and_then(<[_]>::first),
            Connection::Server(_) => session.shown.as_ref(),
        }
        .ok_or((ERR_INTERNAL, "tls server showed no certificate"))?;
        let binding = server_end_point(certificate).map_err(|why| (ERR_INVALID_INPUT, why))?;
        Ok(wire_ok(&binding))
    })
}

/// Frees a TLS session handle idempotently, returning `[1]`.
///
/// # Safety
/// Pure scalar C-ABI entry point; returns a freshly owned RC=1 `[UInt8]` handle.
#[builtin("tls", Release)]
#[unsafe(no_mangle)]
// KANI: proof_batteries_wire_ok_and_err_encoding
pub unsafe extern "C" fn rt_tls_free(session_id: i64) -> NewBytes {
    remove_session(session_id);
    wire_ok(&[])
}

fn remove_session(session_id: i64) {
    drop(SESSIONS.take(session_id));
}

buffer_export! {
    /// Final release never runs a transport callback or sends a record.
    #[builtin("tls", Cleanup)]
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
    #[builtin("tls", Allocate)]
    fn rt_tls_self_signed_cert(hostnames_csv: raw_text) -> NewBytes => tls_self_signed_cert, worker;
}

fn tls_self_signed_cert(hostnames_csv: Input<'_>) -> *mut ObjHeader {
    wire_reply(|| {
        let csv = hostnames_csv
            .text()
            .map_err(|_| (ERR_INVALID_INPUT, "invalid utf-8 hostnames"))?;
        let mut sans: Vec<String> = csv
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .collect();
        if sans.is_empty() {
            sans.push("localhost".to_owned());
        }
        let ck = rcgen::generate_simple_self_signed(sans).map_err(|e| {
            (
                ERR_INTERNAL,
                format!("self-signed cert generation failed: {e}"),
            )
        })?;
        let (cert, key) = (ck.cert.pem(), ck.signing_key.serialize_pem());
        let payload = encode_len_prefixed_pair(cert.as_bytes(), key.as_bytes())?;
        Ok(wire_ok(&payload))
    })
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
        let client = open_session(conn.into(), None).map_err(|fault| fault.1)?;
        let mut to_server = payload(write_plaintext(client, b""));
        while !to_server.is_empty() {
            let (to_client, _) = step(server, &to_server, 0);
            (to_server, _) = step(client, &to_client, 0);
        }

        // The server asks for new keys while another client task is writing.
        let refreshed = with_session(server, |session| {
            assert!(session.conn.refresh_traffic_keys().is_ok());
            Ok(wire_ok(&[]))
        });
        assert!(payload(refreshed).is_empty());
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
    fn a_freed_session_releases_its_connection_and_its_number() -> Result<(), String> {
        let identity = rcgen::generate_simple_self_signed(vec!["localhost".into()])
            .map_err(|e| e.to_string())?;
        let cert = identity.cert.pem();
        let key = identity.signing_key.serialize_pem();
        let server = payload(tls_server_new(cert.as_bytes(), key.as_bytes(), &[0, 0]));
        let id = i64::from_be_bytes(server[..8].try_into().map_err(|_| "id")?);
        let session = SESSIONS.get(id).map(|shared| Arc::downgrade(&shared));
        assert!(
            session
                .as_ref()
                .is_some_and(|weak| weak.strong_count() == 1)
        );
        for _ in 0..2 {
            // SAFETY: This takes only a number. A repeated free is allowed.
            assert!(payload(unsafe { rt_tls_free(id) }).is_empty());
            assert!(SESSIONS.get(id).is_none(), "the number names nothing now");
            assert!(
                session
                    .as_ref()
                    .is_some_and(|weak| weak.strong_count() == 0),
                "the connection and its keys are gone"
            );
        }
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
