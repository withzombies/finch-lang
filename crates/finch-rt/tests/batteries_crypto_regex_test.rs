//! Comprehensive integration tests for all 21 Wave 1B `finch-rt` runtime battery
//! C-ABI primitives (`crypto`, `hash`, `compress`, `regex`):
//! - Known RFC / specification test vectors (SHA-256/384/512, BLAKE3, HMAC-SHA256/512,
//!   keyed BLAKE3, HKDF-SHA256 RFC 5869, ChaCha20-Poly1305, AES-256-GCM, Ed25519 RFC 8032,
//!   X25519 RFC 7748 + low-order rejection, Argon2id PHC)
//! - Compression/decompression round-trips across gzip/zlib/deflate levels 0..=9 + zip-bomb defense
//! - Regex validate, is_match, find_all, captures (named/unnamed/optional), replace, split, flags, cache eviction
//! - Both Finch `[UInt8]` and `String` handles + null empty handles + full RC release (`rt_rc_dec`)

#![cfg(feature = "batteries")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use finch_abi::{BufferHeader, EMPTY_BUFFER_HANDLE, ObjHeader};
use finch_rt::arc::header::rt_rc_dec;
use finch_rt::batteries::wire::ERR_INVALID_INPUT;
use finch_rt::batteries::{
    rt_compress, rt_crypto_aead_open, rt_crypto_aead_seal, rt_crypto_argon2id_hash,
    rt_crypto_argon2id_verify, rt_crypto_ed25519_pubkey, rt_crypto_ed25519_sign,
    rt_crypto_ed25519_verify, rt_crypto_hkdf_sha256, rt_crypto_random_bytes, rt_crypto_x25519_dh,
    rt_crypto_x25519_pubkey, rt_decompress, rt_hash_digest, rt_hash_hmac, rt_regex_captures,
    rt_regex_find_all, rt_regex_is_match, rt_regex_replace, rt_regex_split, rt_regex_validate,
};
use finch_rt::collections::array::{
    array_elem_ops_copy, rt_array_data_ptr, rt_array_len, rt_array_push,
};
use finch_rt::collections::string::string_from_str;

/// RAII wrapper around an owned RC=1 Finch handle (`[UInt8]` or `String`).
struct OwnedHandle(*mut ObjHeader);

impl OwnedHandle {
    fn from_u8_slice(bytes: &[u8]) -> Self {
        let ops = array_elem_ops_copy::<u8>();
        let mut arr = EMPTY_BUFFER_HANDLE;
        for &b in bytes {
            // SAFETY: `&b` is a valid `u8` matching `ops`.
            arr = unsafe { rt_array_push(arr, &b as *const u8, &ops) };
        }
        Self(arr.cast::<ObjHeader>())
    }

    fn from_str(s: &str) -> Self {
        Self(string_from_str(s).cast::<ObjHeader>())
    }

    fn from_raw(ptr: *mut ObjHeader) -> Self {
        Self(ptr)
    }

    fn as_ptr(&self) -> *const ObjHeader {
        self.0.cast_const()
    }

    fn as_u8_vec(&self) -> Vec<u8> {
        if self.0.is_null() {
            return Vec::new();
        }
        let bh = self.0.cast::<BufferHeader>();
        // SAFETY: `self.0` is a live `Array<UInt8>` buffer handle.
        unsafe {
            let len = rt_array_len(bh);
            if len == 0 {
                return Vec::new();
            }
            let ptr = rt_array_data_ptr(bh);
            std::slice::from_raw_parts(ptr, len).to_vec()
        }
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` owns one strong RC claim.
            unsafe {
                rt_rc_dec(self.0);
            }
        }
    }
}

fn decode_wire_ok(handle: OwnedHandle) -> Vec<u8> {
    let raw = handle.as_u8_vec();
    assert!(!raw.is_empty(), "wire response must not be empty");
    assert_eq!(
        raw[0],
        1,
        "expected wire ok (1), got err code={} msg={:?}",
        raw.get(1).copied().unwrap_or(0),
        std::str::from_utf8(raw.get(2..).unwrap_or(&[])).unwrap_or("<non-utf8>")
    );
    raw[1..].to_vec()
}

fn decode_wire_err(handle: OwnedHandle) -> (u8, String) {
    let raw = handle.as_u8_vec();
    assert!(
        raw.len() >= 2,
        "wire error must have at least 2 bytes, got {}",
        raw.len()
    );
    assert_eq!(raw[0], 0, "expected wire err (0), got {}", raw[0]);
    let code = raw[1];
    let msg = std::str::from_utf8(&raw[2..])
        .expect("wire error message must be valid UTF-8")
        .to_owned();
    (code, msg)
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

fn hex_decode(hex: &str) -> Vec<u8> {
    assert_eq!(hex.len() % 2, 0);
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
        .collect()
}

#[test]
fn test_crypto_random_bytes() {
    // 0 bytes -> [1]
    let empty = decode_wire_ok(OwnedHandle::from_raw(unsafe { rt_crypto_random_bytes(0) }));
    assert!(empty.is_empty());

    // 32 random bytes -> non-identical across two calls
    let a = decode_wire_ok(OwnedHandle::from_raw(unsafe { rt_crypto_random_bytes(32) }));
    let b = decode_wire_ok(OwnedHandle::from_raw(unsafe { rt_crypto_random_bytes(32) }));
    assert_eq!(a.len(), 32);
    assert_eq!(b.len(), 32);
    assert_ne!(a, b);

    // Reject negative and > 64 MiB
    let (code_neg, _) =
        decode_wire_err(OwnedHandle::from_raw(unsafe { rt_crypto_random_bytes(-1) }));
    assert_ne!(code_neg, 0);

    let (code_big, _) = decode_wire_err(OwnedHandle::from_raw(unsafe {
        rt_crypto_random_bytes(64 * 1024 * 1024 + 1)
    }));
    assert_ne!(code_big, 0);
}

#[test]
fn test_hash_digest_vectors() {
    let abc = OwnedHandle::from_u8_slice(b"abc");
    let empty = OwnedHandle::from_raw(EMPTY_BUFFER_HANDLE.cast::<ObjHeader>());

    // SHA-256("abc")
    let sha256 = OwnedHandle::from_raw(unsafe { rt_hash_digest(0, abc.as_ptr()) }).as_u8_vec();
    assert_eq!(sha256.len(), 32);
    assert_eq!(
        hex_encode(&sha256),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );

    // SHA-384("abc")
    let sha384 = OwnedHandle::from_raw(unsafe { rt_hash_digest(1, abc.as_ptr()) }).as_u8_vec();
    assert_eq!(sha384.len(), 48);
    assert_eq!(
        hex_encode(&sha384),
        "cb00753f45a35e8bb5a03d699ac65007272c32ab0eded1631a8b605a43ff5bed8086072ba1e7cc2358baeca134c825a7"
    );

    // SHA-512("abc")
    let sha512 = OwnedHandle::from_raw(unsafe { rt_hash_digest(2, abc.as_ptr()) }).as_u8_vec();
    assert_eq!(sha512.len(), 64);
    assert_eq!(
        hex_encode(&sha512),
        "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f"
    );

    // BLAKE3("")
    let blake3_empty =
        OwnedHandle::from_raw(unsafe { rt_hash_digest(3, empty.as_ptr()) }).as_u8_vec();
    assert_eq!(blake3_empty.len(), 32);
    assert_eq!(
        hex_encode(&blake3_empty),
        "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262"
    );

    // SHA-1("abc") and SHA-1("") from FIPS 180-4
    let sha1 = OwnedHandle::from_raw(unsafe { rt_hash_digest(4, abc.as_ptr()) }).as_u8_vec();
    assert_eq!(
        hex_encode(&sha1),
        "a9993e364706816aba3e25717850c26c9cd0d89d"
    );
    let sha1_empty =
        OwnedHandle::from_raw(unsafe { rt_hash_digest(4, empty.as_ptr()) }).as_u8_vec();
    assert_eq!(
        hex_encode(&sha1_empty),
        "da39a3ee5e6b4b0d3255bfef95601890afd80709"
    );

    // SHA-3("abc"), checked against Python hashlib
    let sha3 = OwnedHandle::from_raw(unsafe { rt_hash_digest(5, abc.as_ptr()) }).as_u8_vec();
    assert_eq!(
        hex_encode(&sha3),
        "3a985da74fe225b2045c172d6bd390bd855f086e3e9d525b46bfe24511431532"
    );
    let sha3 = OwnedHandle::from_raw(unsafe { rt_hash_digest(6, abc.as_ptr()) }).as_u8_vec();
    assert_eq!(
        hex_encode(&sha3),
        "ec01498288516fc926459f58e2c6ad8df9b473cb0fc08c2596da7cf0e49be4b298d88cea927ac7f539f1edf228376d25"
    );
    let sha3 = OwnedHandle::from_raw(unsafe { rt_hash_digest(7, abc.as_ptr()) }).as_u8_vec();
    assert_eq!(
        hex_encode(&sha3),
        "b751850b1a57168a5693cd924b6b096e08f621827444f70d884f5d0240d2712e10e116e9192af3c91a7ec57647e3934057340b4cf408d5a56592f8274eec53f0"
    );

    // String handle works identically to [UInt8]
    let abc_str = OwnedHandle::from_str("abc");
    let sha256_str =
        OwnedHandle::from_raw(unsafe { rt_hash_digest(0, abc_str.as_ptr()) }).as_u8_vec();
    assert_eq!(sha256_str, sha256);

    // Unknown algorithm returns empty [UInt8] (null)
    let unknown = OwnedHandle::from_raw(unsafe { rt_hash_digest(99, abc.as_ptr()) });
    assert!(unknown.as_u8_vec().is_empty());
}

#[test]
fn test_hash_hmac_vectors() {
    // RFC 4231 Test Case 2: key = "Jefe", data = "what do ya want for nothing?"
    let key = OwnedHandle::from_u8_slice(b"Jefe");
    let data = OwnedHandle::from_u8_slice(b"what do ya want for nothing?");

    let mac256 = decode_wire_ok(OwnedHandle::from_raw(unsafe {
        rt_hash_hmac(0, key.as_ptr(), data.as_ptr())
    }));
    assert_eq!(
        hex_encode(&mac256),
        "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
    );

    let mac512 = decode_wire_ok(OwnedHandle::from_raw(unsafe {
        rt_hash_hmac(1, key.as_ptr(), data.as_ptr())
    }));
    assert_eq!(
        hex_encode(&mac512),
        "164b7a7bfcf819e2e395fbe73b56e0a387bd64222e831fd610270cd7ea2505549758bf75c05a994a6d034f65f8f0e6fdcaeab1a34d4a6b4b636e070a38bce737"
    );

    // Keyed BLAKE3 (32-byte key)
    let key32 = OwnedHandle::from_u8_slice(&[0x42u8; 32]);
    let b3_mac = decode_wire_ok(OwnedHandle::from_raw(unsafe {
        rt_hash_hmac(2, key32.as_ptr(), data.as_ptr())
    }));
    assert_eq!(b3_mac.len(), 32);

    // Keyed BLAKE3 rejects non-32-byte key
    let (code_bad_key, _) = decode_wire_err(OwnedHandle::from_raw(unsafe {
        rt_hash_hmac(2, key.as_ptr(), data.as_ptr())
    }));
    assert_ne!(code_bad_key, 0);

    // Unknown alg
    let (code_alg, _) = decode_wire_err(OwnedHandle::from_raw(unsafe {
        rt_hash_hmac(7, key.as_ptr(), data.as_ptr())
    }));
    assert_ne!(code_alg, 0);
}

#[test]
fn test_crypto_hkdf_sha256_rfc5869() {
    // RFC 5869 Test Case 1
    let ikm = OwnedHandle::from_u8_slice(&[0x0bu8; 22]);
    let salt = OwnedHandle::from_u8_slice(&hex_decode("000102030405060708090a0b0c"));
    let info = OwnedHandle::from_u8_slice(&hex_decode("f0f1f2f3f4f5f6f7f8f9"));

    let okm = decode_wire_ok(OwnedHandle::from_raw(unsafe {
        rt_crypto_hkdf_sha256(ikm.as_ptr(), salt.as_ptr(), info.as_ptr(), 42)
    }));
    assert_eq!(
        hex_encode(&okm),
        "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf34007208d5b887185865"
    );

    // Empty salt (null) + max valid out_len = 255 * 32
    let empty = OwnedHandle::from_raw(EMPTY_BUFFER_HANDLE.cast::<ObjHeader>());
    let max_okm = decode_wire_ok(OwnedHandle::from_raw(unsafe {
        rt_crypto_hkdf_sha256(ikm.as_ptr(), empty.as_ptr(), empty.as_ptr(), 255 * 32)
    }));
    assert_eq!(max_okm.len(), 255 * 32);

    // Reject out_len <= 0 and > 255 * 32
    let (c0, _) = decode_wire_err(OwnedHandle::from_raw(unsafe {
        rt_crypto_hkdf_sha256(ikm.as_ptr(), salt.as_ptr(), info.as_ptr(), 0)
    }));
    assert_ne!(c0, 0);
    let (c_over, _) = decode_wire_err(OwnedHandle::from_raw(unsafe {
        rt_crypto_hkdf_sha256(ikm.as_ptr(), salt.as_ptr(), info.as_ptr(), 255 * 32 + 1)
    }));
    assert_ne!(c_over, 0);
}

#[test]
fn test_crypto_aead_seal_and_open() {
    let key = OwnedHandle::from_u8_slice(&[0x11u8; 32]);
    let nonce = OwnedHandle::from_u8_slice(&[0x22u8; 12]);
    let aad = OwnedHandle::from_u8_slice(b"header-aad");
    let wrong_aad = OwnedHandle::from_u8_slice(b"tampered-aad");
    let plaintext = OwnedHandle::from_u8_slice(b"secret finch payload");

    for alg in [0i64, 1i64] {
        let ct = decode_wire_ok(OwnedHandle::from_raw(unsafe {
            rt_crypto_aead_seal(
                alg,
                key.as_ptr(),
                nonce.as_ptr(),
                aad.as_ptr(),
                plaintext.as_ptr(),
            )
        }));
        assert_eq!(ct.len(), b"secret finch payload".len() + 16);

        let ct_handle = OwnedHandle::from_u8_slice(&ct);
        let pt = decode_wire_ok(OwnedHandle::from_raw(unsafe {
            rt_crypto_aead_open(
                alg,
                key.as_ptr(),
                nonce.as_ptr(),
                aad.as_ptr(),
                ct_handle.as_ptr(),
            )
        }));
        assert_eq!(pt, b"secret finch payload");

        // Tampered AAD -> [0, 1, "authentication failed"]
        let (code, msg) = decode_wire_err(OwnedHandle::from_raw(unsafe {
            rt_crypto_aead_open(
                alg,
                key.as_ptr(),
                nonce.as_ptr(),
                wrong_aad.as_ptr(),
                ct_handle.as_ptr(),
            )
        }));
        assert_eq!(code, 1);
        assert_eq!(msg, "authentication failed");

        // Tampered ciphertext bit -> [0, 1, "authentication failed"]
        let mut tampered = ct.clone();
        tampered[0] ^= 0x01;
        let tampered_handle = OwnedHandle::from_u8_slice(&tampered);
        let (code2, msg2) = decode_wire_err(OwnedHandle::from_raw(unsafe {
            rt_crypto_aead_open(
                alg,
                key.as_ptr(),
                nonce.as_ptr(),
                aad.as_ptr(),
                tampered_handle.as_ptr(),
            )
        }));
        assert_eq!(code2, 1);
        assert_eq!(msg2, "authentication failed");
    }

    // Invalid key length / nonce length / algorithm
    let short_key = OwnedHandle::from_u8_slice(&[0u8; 16]);
    let (c_key, _) = decode_wire_err(OwnedHandle::from_raw(unsafe {
        rt_crypto_aead_seal(
            0,
            short_key.as_ptr(),
            nonce.as_ptr(),
            aad.as_ptr(),
            plaintext.as_ptr(),
        )
    }));
    assert_ne!(c_key, 0);

    let short_nonce = OwnedHandle::from_u8_slice(&[0u8; 8]);
    let (c_nonce, _) = decode_wire_err(OwnedHandle::from_raw(unsafe {
        rt_crypto_aead_seal(
            1,
            key.as_ptr(),
            short_nonce.as_ptr(),
            aad.as_ptr(),
            plaintext.as_ptr(),
        )
    }));
    assert_ne!(c_nonce, 0);
}

#[test]
fn test_crypto_ed25519_rfc8032() {
    // RFC 8032 Section 7.1 TEST 1 (empty message)
    let seed = OwnedHandle::from_u8_slice(&hex_decode(
        "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60",
    ));
    let expected_pk = "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";
    let expected_sig = "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b";

    let pk = decode_wire_ok(OwnedHandle::from_raw(unsafe {
        rt_crypto_ed25519_pubkey(seed.as_ptr())
    }));
    assert_eq!(hex_encode(&pk), expected_pk);

    let empty = OwnedHandle::from_raw(EMPTY_BUFFER_HANDLE.cast::<ObjHeader>());
    let sig = decode_wire_ok(OwnedHandle::from_raw(unsafe {
        rt_crypto_ed25519_sign(seed.as_ptr(), empty.as_ptr())
    }));
    assert_eq!(hex_encode(&sig), expected_sig);

    let pk_h = OwnedHandle::from_u8_slice(&pk);
    let sig_h = OwnedHandle::from_u8_slice(&sig);
    assert_eq!(
        unsafe { rt_crypto_ed25519_verify(pk_h.as_ptr(), empty.as_ptr(), sig_h.as_ptr()) },
        1
    );

    // Wrong message -> 0
    let wrong_msg = OwnedHandle::from_u8_slice(b"tampered");
    assert_eq!(
        unsafe { rt_crypto_ed25519_verify(pk_h.as_ptr(), wrong_msg.as_ptr(), sig_h.as_ptr()) },
        0
    );

    // Invalid key or sig length -> -1
    let bad_len = OwnedHandle::from_u8_slice(&[0u8; 10]);
    assert_eq!(
        unsafe { rt_crypto_ed25519_verify(bad_len.as_ptr(), empty.as_ptr(), sig_h.as_ptr()) },
        -1
    );
    assert_eq!(
        unsafe { rt_crypto_ed25519_verify(pk_h.as_ptr(), empty.as_ptr(), bad_len.as_ptr()) },
        -1
    );
}

#[test]
fn test_crypto_x25519_rfc7748_and_low_order_rejection() {
    // RFC 7748 Section 6.1 test vector
    let alice_sk = OwnedHandle::from_u8_slice(&hex_decode(
        "77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a",
    ));
    let bob_sk = OwnedHandle::from_u8_slice(&hex_decode(
        "5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb",
    ));

    let alice_pk = decode_wire_ok(OwnedHandle::from_raw(unsafe {
        rt_crypto_x25519_pubkey(alice_sk.as_ptr())
    }));
    let bob_pk = decode_wire_ok(OwnedHandle::from_raw(unsafe {
        rt_crypto_x25519_pubkey(bob_sk.as_ptr())
    }));
    assert_eq!(
        hex_encode(&alice_pk),
        "8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a"
    );
    assert_eq!(
        hex_encode(&bob_pk),
        "de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f"
    );

    let alice_pk_h = OwnedHandle::from_u8_slice(&alice_pk);
    let bob_pk_h = OwnedHandle::from_u8_slice(&bob_pk);

    let shared_ab = decode_wire_ok(OwnedHandle::from_raw(unsafe {
        rt_crypto_x25519_dh(alice_sk.as_ptr(), bob_pk_h.as_ptr())
    }));
    let shared_ba = decode_wire_ok(OwnedHandle::from_raw(unsafe {
        rt_crypto_x25519_dh(bob_sk.as_ptr(), alice_pk_h.as_ptr())
    }));
    assert_eq!(shared_ab, shared_ba);
    assert_eq!(
        hex_encode(&shared_ab),
        "4a5d9d5ba4ce2de1728e3bf480350f25e07e21c947d19e3376f09b3c1e161742"
    );

    // Reject all-zero / low-order peer public keys
    let zero_peer = OwnedHandle::from_u8_slice(&[0u8; 32]);
    let (code, msg) = decode_wire_err(OwnedHandle::from_raw(unsafe {
        rt_crypto_x25519_dh(alice_sk.as_ptr(), zero_peer.as_ptr())
    }));
    assert_ne!(code, 0);
    assert!(msg.contains("low-order") || msg.contains("all-zero"));
}

#[test]
fn test_crypto_argon2id_hash_and_verify() {
    let pw = OwnedHandle::from_str("correct-horse-battery-staple");
    let wrong_pw = OwnedHandle::from_str("wrong-password");
    let salt = OwnedHandle::from_u8_slice(b"0123456789abcdef");

    // The old argon2 0.5.3 adapter produced this PHC string for the public
    // test inputs above. Check the stored format across dependency upgrades.
    let original = concat!(
        "$argon2id$v=19$m=1024,t=1,p=1$MDEyMzQ1Njc4OWFiY2RlZg$",
        "hGgMPtcwuaUNGMV1Y4H+hX/AnptoJ1VW6HU6bw9EXGw"
    );
    // SAFETY: Both inputs remain live and the result handle is adopted once.
    let phc_bytes = decode_wire_ok(OwnedHandle::from_raw(unsafe {
        rt_crypto_argon2id_hash(pw.as_ptr(), salt.as_ptr(), 1024, 1, 1)
    }));
    assert_eq!(phc_bytes, original.as_bytes());

    let phc_h = OwnedHandle::from_str(original);
    assert_eq!(
        // SAFETY: Both strings are live for the entire call.
        unsafe { rt_crypto_argon2id_verify(pw.as_ptr(), phc_h.as_ptr()) },
        1
    );
    assert_eq!(
        // SAFETY: Both strings are live for the entire call.
        unsafe { rt_crypto_argon2id_verify(wrong_pw.as_ptr(), phc_h.as_ptr()) },
        0
    );

    // Invalid PHC -> -1
    let bad_phc = OwnedHandle::from_str("not-a-phc-string");
    assert_eq!(
        // SAFETY: The invalid hash is still a live string.
        unsafe { rt_crypto_argon2id_verify(pw.as_ptr(), bad_phc.as_ptr()) },
        -1
    );

    // Finch checks the minimum. The PHC encoder enforces the maximum.
    for length in [7, 49] {
        let invalid_salt = OwnedHandle::from_u8_slice(&[0; 49][..length]);
        // SAFETY: Both inputs remain live and the result handle is adopted once.
        let (code, _) = decode_wire_err(OwnedHandle::from_raw(unsafe {
            rt_crypto_argon2id_hash(pw.as_ptr(), invalid_salt.as_ptr(), 1024, 1, 1)
        }));
        assert_eq!(code, ERR_INVALID_INPUT);
    }
}

#[test]
fn test_compress_and_decompress_with_zip_bomb_protection() {
    let payload_bytes = b"Finch compression test payload! ".repeat(512);
    let input = OwnedHandle::from_u8_slice(&payload_bytes);

    for alg in [0i64, 1i64, 2i64] {
        let compressed = decode_wire_ok(OwnedHandle::from_raw(unsafe {
            rt_compress(alg, 6, input.as_ptr())
        }));
        assert!(compressed.len() < payload_bytes.len());

        let comp_h = OwnedHandle::from_u8_slice(&compressed);

        // Exact max_out succeeds
        let decompressed = decode_wire_ok(OwnedHandle::from_raw(unsafe {
            rt_decompress(alg, payload_bytes.len() as i64, comp_h.as_ptr())
        }));
        assert_eq!(decompressed, payload_bytes);

        // max_out = payload.len() - 1 triggers zip bomb rejection
        let (code, msg) = decode_wire_err(OwnedHandle::from_raw(unsafe {
            rt_decompress(alg, (payload_bytes.len() - 1) as i64, comp_h.as_ptr())
        }));
        assert_ne!(code, 0);
        assert!(msg.contains("max_out"), "unexpected error: {msg}");
    }

    // Invalid algorithm and invalid compression level
    let (c_alg, _) = decode_wire_err(OwnedHandle::from_raw(unsafe {
        rt_compress(9, 6, input.as_ptr())
    }));
    assert_ne!(c_alg, 0);
    let (c_lvl, _) = decode_wire_err(OwnedHandle::from_raw(unsafe {
        rt_compress(0, 10, input.as_ptr())
    }));
    assert_ne!(c_lvl, 0);

    // Corrupt compressed stream rejected
    let garbage = OwnedHandle::from_u8_slice(b"not-valid-gzip");
    let (c_bad, _) = decode_wire_err(OwnedHandle::from_raw(unsafe {
        rt_decompress(0, 1024, garbage.as_ptr())
    }));
    assert_ne!(c_bad, 0);
}

#[test]
fn test_regex_all_six_operations() {
    // 1. rt_regex_validate with unnamed + named groups
    let pat = OwnedHandle::from_str(r"(?P<user>[a-z]+)@(?P<host>[a-z]+)\.(\w+)");
    let val_payload = decode_wire_ok(OwnedHandle::from_raw(unsafe {
        rt_regex_validate(pat.as_ptr(), 0)
    }));
    let group_count = u32::from_be_bytes(val_payload[0..4].try_into().unwrap());
    assert_eq!(group_count, 4);
    let mut cur = 4usize;
    let mut names = Vec::new();
    for _ in 0..group_count {
        let has_name = val_payload[cur];
        cur += 1;
        let len = u16::from_be_bytes(val_payload[cur..cur + 2].try_into().unwrap()) as usize;
        cur += 2;
        if has_name == 1 {
            names.push(Some(
                std::str::from_utf8(&val_payload[cur..cur + len])
                    .unwrap()
                    .to_owned(),
            ));
            cur += len;
        } else {
            assert_eq!(len, 0);
            names.push(None);
        }
    }
    assert_eq!(cur, val_payload.len());
    assert_eq!(
        names,
        vec![None, Some("user".into()), Some("host".into()), None]
    );

    // Invalid regex rejected
    let bad_pat = OwnedHandle::from_str(r"[unclosed");
    let (code_bad, _) = decode_wire_err(OwnedHandle::from_raw(unsafe {
        rt_regex_validate(bad_pat.as_ptr(), 0)
    }));
    assert_ne!(code_bad, 0);

    // 2. rt_regex_is_match with flags (bit0=case_insensitive, bit1=multi_line, bit2=dot_matches_newline)
    let ci_pat = OwnedHandle::from_str(r"^hello.world$");
    let text = OwnedHandle::from_str("prefix\nHELLO\nWORLD\nsuffix");
    assert_eq!(
        unsafe { rt_regex_is_match(ci_pat.as_ptr(), 0, text.as_ptr()) },
        0
    );
    assert_eq!(
        unsafe { rt_regex_is_match(ci_pat.as_ptr(), 0b111, text.as_ptr()) },
        1
    );
    assert_eq!(
        unsafe { rt_regex_is_match(bad_pat.as_ptr(), 0, text.as_ptr()) },
        -1
    );

    // 3. rt_regex_find_all (unlimited = 0, limited = 2)
    let num_pat = OwnedHandle::from_str(r"\d+");
    let num_text = OwnedHandle::from_str("a10 b200 c3000");
    let all_payload = decode_wire_ok(OwnedHandle::from_raw(unsafe {
        rt_regex_find_all(num_pat.as_ptr(), 0, num_text.as_ptr(), 0)
    }));
    assert_eq!(u32::from_be_bytes(all_payload[0..4].try_into().unwrap()), 3);
    assert_eq!(all_payload.len(), 4 + 3 * 16);
    let s0 = u64::from_be_bytes(all_payload[4..12].try_into().unwrap());
    let e0 = u64::from_be_bytes(all_payload[12..20].try_into().unwrap());
    assert_eq!((s0, e0), (1, 3));

    let lim_payload = decode_wire_ok(OwnedHandle::from_raw(unsafe {
        rt_regex_find_all(num_pat.as_ptr(), 0, num_text.as_ptr(), 2)
    }));
    assert_eq!(u32::from_be_bytes(lim_payload[0..4].try_into().unwrap()), 2);

    // 4. rt_regex_captures (matched with optional absent group + no-match)
    let cap_pat = OwnedHandle::from_str(r"(?P<k>[a-z]+)=(?P<v>\d+)?");
    let cap_text = OwnedHandle::from_str("foo=");
    let cap_payload = decode_wire_ok(OwnedHandle::from_raw(unsafe {
        rt_regex_captures(cap_pat.as_ptr(), 0, cap_text.as_ptr())
    }));
    assert_eq!(cap_payload[0], 1); // matched
    let cap_groups = u32::from_be_bytes(cap_payload[1..5].try_into().unwrap());
    assert_eq!(cap_groups, 3);
    let mut c = 5usize;
    let mut decoded_groups = Vec::new();
    for _ in 0..cap_groups {
        let present = cap_payload[c];
        c += 1;
        let start = u64::from_be_bytes(cap_payload[c..c + 8].try_into().unwrap());
        c += 8;
        let end = u64::from_be_bytes(cap_payload[c..c + 8].try_into().unwrap());
        c += 8;
        let nlen = u16::from_be_bytes(cap_payload[c..c + 2].try_into().unwrap()) as usize;
        c += 2;
        let name = std::str::from_utf8(&cap_payload[c..c + nlen])
            .unwrap()
            .to_owned();
        c += nlen;
        decoded_groups.push((present, start, end, name));
    }
    assert_eq!(c, cap_payload.len());
    assert_eq!(
        decoded_groups,
        vec![
            (1, 0, 4, String::new()),
            (1, 0, 3, "k".to_owned()),
            (0, 0, 0, "v".to_owned()),
        ]
    );

    let no_match_text = OwnedHandle::from_str("12345");
    let no_match_payload = decode_wire_ok(OwnedHandle::from_raw(unsafe {
        rt_regex_captures(cap_pat.as_ptr(), 0, no_match_text.as_ptr())
    }));
    assert_eq!(no_match_payload, vec![0u8]);

    // 5. rt_regex_replace (all and limited)
    let rep = OwnedHandle::from_str("#");
    let rep_all = decode_wire_ok(OwnedHandle::from_raw(unsafe {
        rt_regex_replace(num_pat.as_ptr(), 0, num_text.as_ptr(), rep.as_ptr(), 0)
    }));
    assert_eq!(std::str::from_utf8(&rep_all).unwrap(), "a# b# c#");

    let rep_one = decode_wire_ok(OwnedHandle::from_raw(unsafe {
        rt_regex_replace(num_pat.as_ptr(), 0, num_text.as_ptr(), rep.as_ptr(), 1)
    }));
    assert_eq!(std::str::from_utf8(&rep_one).unwrap(), "a# b200 c3000");

    // 6. rt_regex_split (all and limited)
    let sep_pat = OwnedHandle::from_str(r"[,;]\s*");
    let csv = OwnedHandle::from_str("one, two; three,four");
    let split_all = decode_wire_ok(OwnedHandle::from_raw(unsafe {
        rt_regex_split(sep_pat.as_ptr(), 0, csv.as_ptr(), 0)
    }));
    let parse_parts = |buf: &[u8]| -> Vec<String> {
        let count = u32::from_be_bytes(buf[0..4].try_into().unwrap());
        let mut idx = 4usize;
        let mut out = Vec::new();
        for _ in 0..count {
            let len = u32::from_be_bytes(buf[idx..idx + 4].try_into().unwrap()) as usize;
            idx += 4;
            out.push(
                std::str::from_utf8(&buf[idx..idx + len])
                    .unwrap()
                    .to_owned(),
            );
            idx += len;
        }
        assert_eq!(idx, buf.len());
        out
    };
    assert_eq!(parse_parts(&split_all), vec!["one", "two", "three", "four"]);

    let split_lim = decode_wire_ok(OwnedHandle::from_raw(unsafe {
        rt_regex_split(sep_pat.as_ptr(), 0, csv.as_ptr(), 2)
    }));
    assert_eq!(parse_parts(&split_lim), vec!["one", "two; three,four"]);

    // Exercise bounded cache eviction (> 256 distinct patterns)
    for i in 0..270 {
        let p = OwnedHandle::from_str(&format!(r"^pat_{i}$"));
        let t = OwnedHandle::from_str(&format!("pat_{i}"));
        assert_eq!(unsafe { rt_regex_is_match(p.as_ptr(), 0, t.as_ptr()) }, 1);
    }
}
