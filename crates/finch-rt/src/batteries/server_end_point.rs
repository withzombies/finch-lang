//! The channel binding `tls-server-end-point` of RFC 5929, section 4: a hash of
//! the server's certificate. The certificate names the hash in the algorithm of
//! its signature, and SHA-256 takes the place of MD5 and SHA-1.

use rustls_pki_types::alg_id;
use sha2::{Digest, Sha224, Sha256, Sha384, Sha512};

/// RFC 5929 defines no value for a signature with several hash functions or with
/// none of its own, as in Ed25519.
pub(super) const UNDEFINED: &str = "the server's certificate has no tls-server-end-point binding, because its signature algorithm does not name one hash function";
pub(super) const MALFORMED: &str = "the server's certificate is malformed";

const SEQUENCE: u8 = 0x30;

// What `alg_id` leaves out, because no verifier of today accepts it. A program that
// turned verification off can still meet these.
const RSA_MD5: &[u8] = b"\x06\x09\x2a\x86\x48\x86\xf7\x0d\x01\x01\x04";
const RSA_SHA1: &[u8] = b"\x06\x09\x2a\x86\x48\x86\xf7\x0d\x01\x01\x05";
const RSA_SHA224: &[u8] = b"\x06\x09\x2a\x86\x48\x86\xf7\x0d\x01\x01\x0e";
const ECDSA_SHA1: &[u8] = b"\x06\x07\x2a\x86\x48\xce\x3d\x04\x01";
const ECDSA_SHA224: &[u8] = b"\x06\x08\x2a\x86\x48\xce\x3d\x04\x03\x01";
/// RSA-PSS with empty parameters, whose default is SHA-1.
const RSA_PSS_SHA1: &[u8] = b"\x06\x09\x2a\x86\x48\x86\xf7\x0d\x01\x01\x0a\x30\x00";

/// The binding of `certificate`, which is DER as TLS carries it.
pub(super) fn server_end_point(certificate: &[u8]) -> Result<Vec<u8>, &'static str> {
    let named = signature_algorithm(certificate).ok_or(MALFORMED)?;
    // RFC 4055 asks readers to take an absent parameter of RSA for NULL.
    let bare = |id: &[u8]| id.strip_suffix(b"\x05\x00").unwrap_or(id).to_vec();
    let is_one_of = |known: &[&[u8]]| known.iter().any(|id| bare(id) == bare(named));
    if is_one_of(&[
        &alg_id::RSA_PKCS1_SHA256,
        &alg_id::RSA_PSS_SHA256,
        &alg_id::ECDSA_SHA256,
        RSA_MD5,
        RSA_SHA1,
        ECDSA_SHA1,
        RSA_PSS_SHA1,
    ]) {
        return Ok(Sha256::digest(certificate).to_vec());
    }
    if is_one_of(&[
        &alg_id::RSA_PKCS1_SHA384,
        &alg_id::RSA_PSS_SHA384,
        &alg_id::ECDSA_SHA384,
    ]) {
        return Ok(Sha384::digest(certificate).to_vec());
    }
    if is_one_of(&[
        &alg_id::RSA_PKCS1_SHA512,
        &alg_id::RSA_PSS_SHA512,
        &alg_id::ECDSA_SHA512,
    ]) {
        return Ok(Sha512::digest(certificate).to_vec());
    }
    if is_one_of(&[RSA_SHA224, ECDSA_SHA224]) {
        return Ok(Sha224::digest(certificate).to_vec());
    }
    Err(UNDEFINED)
}

/// The second of the three parts of a certificate, without its own header. That is how
/// `alg_id` writes an algorithm. Only the borders of the parts are read here.
fn signature_algorithm(certificate: &[u8]) -> Option<&[u8]> {
    let (parts, after) = sequence(certificate)?;
    if !after.is_empty() {
        return None;
    }
    let (_, rest) = sequence(parts)?;
    let (algorithm, _) = sequence(rest)?;
    Some(algorithm)
}

/// Splits `input` after its first element, which must be a sequence, and returns the
/// content of that and the rest.
fn sequence(input: &[u8]) -> Option<(&[u8], &[u8])> {
    let (&[tag, first], rest) = input.split_first_chunk::<2>()?;
    if tag != SEQUENCE {
        return None;
    }
    // A long length starts with the number of its bytes. Zero of them, for a length
    // that is not known yet, is not DER.
    let (length, rest) = match first {
        0..=0x7f => (usize::from(first), rest),
        0x81..=0x84 => {
            let (bytes, rest) = rest.split_at_checked(usize::from(first & 0x7f))?;
            let length = bytes
                .iter()
                .fold(0u32, |sum, byte| sum << 8 | u32::from(*byte));
            (usize::try_from(length).ok()?, rest)
        }
        _ => return None,
    };
    rest.split_at_checked(length)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls_pki_types::{CertificateDer, pem::PemObject};

    /// OpenSSL made the certificates, and Python's hashlib their values. See the script
    /// with the same name.
    const KNOWN: &str = include_str!("../../tests/data/server_end_points.txt");

    fn certificate(base64: &str) -> Vec<u8> {
        let pem = format!("-----BEGIN CERTIFICATE-----\n{base64}\n-----END CERTIFICATE-----\n");
        CertificateDer::from_pem_slice(pem.as_bytes())
            .map(|der| der.to_vec())
            .unwrap_or_default()
    }

    fn known() -> impl Iterator<Item = (&'static str, &'static str, Vec<u8>)> {
        KNOWN.lines().filter_map(|line| {
            let mut words = line.split(' ');
            Some((words.next()?, words.next()?, certificate(words.next()?)))
        })
    }

    #[test]
    fn every_signature_chooses_its_hash() {
        let mut count = 0;
        for (name, value, der) in known() {
            count += 1;
            let got = server_end_point(&der).map(|hash| {
                hash.iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect::<String>()
            });
            let want = if value == "-" {
                Err(UNDEFINED)
            } else {
                Ok(value.to_owned())
            };
            assert_eq!(got, want, "{name}");
        }
        assert_eq!(count, 17);
    }

    /// A piece of a certificate, or one with a wrong length, never counts as whole.
    #[test]
    fn a_damaged_certificate_is_refused() {
        for (name, _, der) in known() {
            for end in 0..der.len() {
                assert_eq!(
                    server_end_point(&der[..end]),
                    Err(MALFORMED),
                    "{name} cut at {end}"
                );
            }
            let longer = [der.as_slice(), b"\0"].concat();
            assert_eq!(
                server_end_point(&longer),
                Err(MALFORMED),
                "{name} with one more byte"
            );
        }
        for bytes in [
            b"\x30\x80\x00\x00".as_slice(),
            b"\x30\x84\xff\xff\xff\xff",
            b"\x30\x88\xff\xff\xff\xff\xff\xff\xff\xff",
            b"\x30\xff",
            b"\x31\x00",
            b"\x30\x02\x30\x00",
            b"\x30\x04\x30\x00\x02\x00",
        ] {
            assert_eq!(server_end_point(bytes), Err(MALFORMED), "{bytes:x?}");
        }
    }

    /// Any one changed byte gives an answer, and never the value of the original.
    #[test]
    fn a_changed_certificate_has_another_value() {
        for (name, _, der) in known() {
            let original = server_end_point(&der);
            for at in 0..der.len() {
                for flip in [0x01, 0x80, 0xff] {
                    let mut changed = der.clone();
                    changed[at] ^= flip;
                    let got = server_end_point(&changed);
                    assert!(got.is_err() || got != original, "{name} at {at}");
                }
            }
        }
    }
}
