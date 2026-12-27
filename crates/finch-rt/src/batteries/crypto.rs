//! Rust-backed `crypto` and `hash` C-ABI primitives for Finch (`finch-rt`):
//! - CSPRNG random bytes (`rt_crypto_random_bytes`)
//! - SHA-1, SHA-2, SHA-3, BLAKE3 (`rt_hash_digest`)
//! - HMAC-SHA256, HMAC-SHA512, keyed BLAKE3 (`rt_hash_hmac`)
//! - HKDF-SHA256 (`rt_crypto_hkdf_sha256`)
//! - ChaCha20-Poly1305 & AES-256-GCM AEAD (`rt_crypto_aead_seal`, `rt_crypto_aead_open`)
//! - Ed25519 signing & verification (`rt_crypto_ed25519_*`)
//! - X25519 key agreement with low-order check (`rt_crypto_x25519_*`)
//! - Argon2id password hashing & PHC verification (`rt_crypto_argon2id_*`)

use crate::batteries::input::{NewBytes, buffer_export};
use aes_gcm::Aes256Gcm;
use argon2::password_hash::Error as PasswordHashError;
use argon2::{Algorithm, Argon2, Params, PasswordHash, PasswordHasher, PasswordVerifier, Version};
use chacha20poly1305::ChaCha20Poly1305;
use chacha20poly1305::aead::{AeadInOut, KeyInit};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use finch_abi::{EMPTY_BUFFER_HANDLE, ObjHeader};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256, Sha384, Sha512};
use sha3::{Sha3_256, Sha3_384, Sha3_512};
use x25519_dalek::{PublicKey, StaticSecret};

use crate::batteries::wire::{
    ERR_AUTH_FAILED, ERR_INTERNAL, ERR_INVALID_INPUT, ERR_LIMIT_EXCEEDED, Fault, alloc_u8_array,
    is_all_zero_32, validate_aead_inputs, validate_argon2_params, validate_hkdf_out_len,
    validate_random_bytes_count, volatile_zero_bytes, wire_err, wire_ok, wire_ok_try_with,
    wire_reply,
};

type HmacSha256 = Hmac<Sha256>;
type HmacSha512 = Hmac<Sha512>;

/// Generates `count` cryptographically secure random bytes using the OS CSPRNG.
///
/// Wire response (`[UInt8]`): `[1, ..random_bytes]` or `[0, err_code, ..utf8_msg]`.
/// Rejects `count < 0 || count > 64 * 1024 * 1024`.
///
/// # Safety
/// Pure scalar C-ABI entry point; returns a freshly owned RC=1 `[UInt8]` handle.
#[builtin("crypto", Blocking)]
#[unsafe(no_mangle)]
// KANI: proof_batteries_crypto_param_and_bounds_guards
pub unsafe extern "C" fn rt_crypto_random_bytes(count: i64) -> NewBytes {
    let len = match validate_random_bytes_count(count) {
        Ok(n) => n,
        Err((code, msg)) => return wire_err(code, msg),
    };
    if len == 0 {
        return wire_ok(&[]);
    }
    match wire_ok_try_with(len, getrandom::fill) {
        Ok(handle) => handle,
        Err(_) => wire_err(ERR_INTERNAL, "os csprng failed"),
    }
}

// The dependency's stack use varies by target, build and input length.
// For example, the arm64 debug BLAKE3 four-chunk path needs over 80 KiB.
// These kernels finish synchronously and never invoke Finch callbacks.
buffer_export! {
    /// Computes a cryptographic digest over `data`:
    /// - `alg == 0`: SHA-256 (32 bytes)
    /// - `alg == 1`: SHA-384 (48 bytes)
    /// - `alg == 2`: SHA-512 (64 bytes)
    /// - `alg == 3`: BLAKE3 (32 bytes)
    /// - `alg == 4`: SHA-1 (20 bytes), for protocols that require it
    /// - `alg == 5`: SHA3-256 (32 bytes)
    /// - `alg == 6`: SHA3-384 (48 bytes)
    /// - `alg == 7`: SHA3-512 (64 bytes)
    ///
    /// Returns raw digest `[UInt8]` directly, or empty `[UInt8]` (`null`) for unknown `alg`.
    #[builtin("hash", Allocate)]
    fn rt_hash_digest(alg: i64, data: bytes) -> NewBytes => hash_digest, worker;
}

fn hash_digest(alg: i64, bytes: &[u8]) -> *mut ObjHeader {
    match alg {
        0 => {
            let digest = Sha256::digest(bytes);
            alloc_u8_array(&digest)
        }
        1 => {
            let digest = Sha384::digest(bytes);
            alloc_u8_array(&digest)
        }
        2 => {
            let digest = Sha512::digest(bytes);
            alloc_u8_array(&digest)
        }
        3 => {
            let digest = blake3::hash(bytes);
            alloc_u8_array(digest.as_bytes())
        }
        4 => {
            let digest = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, bytes);
            alloc_u8_array(digest.as_ref())
        }
        5 => alloc_u8_array(&Sha3_256::digest(bytes)),
        6 => alloc_u8_array(&Sha3_384::digest(bytes)),
        7 => alloc_u8_array(&Sha3_512::digest(bytes)),
        _ => EMPTY_BUFFER_HANDLE.cast::<ObjHeader>(),
    }
}

buffer_export! {
    /// Computes a keyed MAC over `data`:
    /// - `alg == 0`: HMAC-SHA256 (32 bytes)
    /// - `alg == 1`: HMAC-SHA512 (64 bytes)
    /// - `alg == 2`: keyed BLAKE3 (requires 32-byte key; outputs 32 bytes)
    ///
    /// Wire response (`[UInt8]`): `[1, ..mac]` or `[0, err_code, ..utf8_msg]`.
    #[builtin("hash", Allocate)]
    fn rt_hash_hmac(alg: i64, key: bytes, data: bytes) -> NewBytes => hash_hmac, worker;
}

fn hash_hmac(alg: i64, key_bytes: &[u8], data_bytes: &[u8]) -> *mut ObjHeader {
    match alg {
        0 => {
            let Ok(mut mac) = HmacSha256::new_from_slice(key_bytes) else {
                return wire_err(ERR_INVALID_INPUT, "invalid hmac-sha256 key");
            };
            mac.update(data_bytes);
            let out = mac.finalize().into_bytes();
            wire_ok(&out)
        }
        1 => {
            let Ok(mut mac) = HmacSha512::new_from_slice(key_bytes) else {
                return wire_err(ERR_INVALID_INPUT, "invalid hmac-sha512 key");
            };
            mac.update(data_bytes);
            let out = mac.finalize().into_bytes();
            wire_ok(&out)
        }
        2 => {
            let Ok(key_arr): Result<[u8; 32], _> = key_bytes.try_into() else {
                return wire_err(ERR_INVALID_INPUT, "blake3 keyed mac requires a 32-byte key");
            };
            let out = blake3::keyed_hash(&key_arr, data_bytes);
            wire_ok(out.as_bytes())
        }
        _ => wire_err(ERR_INVALID_INPUT, "unknown hmac algorithm"),
    }
}

buffer_export! {
    /// Derives `out_len` bytes using RFC 5869 HKDF-SHA256 (`1 <= out_len <= 255 * 32`).
    ///
    /// Wire response (`[UInt8]`): `[1, ..okm]` or `[0, err_code, ..utf8_msg]`.
    #[builtin("crypto", Allocate)]
    fn rt_crypto_hkdf_sha256(
        ikm: bytes,
        salt: bytes,
        info: bytes,
        out_len: i64,
    ) -> NewBytes => crypto_hkdf_sha256, worker;
}

fn crypto_hkdf_sha256(
    ikm_bytes: &[u8],
    salt_bytes: &[u8],
    info_bytes: &[u8],
    out_len: i64,
) -> *mut ObjHeader {
    let len = match validate_hkdf_out_len(out_len) {
        Ok(n) => n,
        Err((code, msg)) => return wire_err(code, msg),
    };
    let salt_opt = if salt_bytes.is_empty() {
        None
    } else {
        Some(salt_bytes)
    };
    let hk = Hkdf::<Sha256>::new(salt_opt, ikm_bytes);
    match wire_ok_try_with(len, |okm| hk.expand(info_bytes, okm)) {
        Ok(handle) => handle,
        Err(_) => wire_err(ERR_INVALID_INPUT, "hkdf expand failed"),
    }
}

/// The checked algorithm, key and nonce of an AEAD call.
fn aead_inputs(alg: i64, key: &[u8], nonce: &[u8]) -> Result<(u8, [u8; 32], [u8; 12]), Fault> {
    let alg = validate_aead_inputs(alg, key.len(), nonce.len())?;
    let key = key
        .try_into()
        .map_err(|_| (ERR_INVALID_INPUT, "aead key must be 32 bytes"))?;
    let nonce = nonce
        .try_into()
        .map_err(|_| (ERR_INVALID_INPUT, "aead nonce must be 12 bytes"))?;
    Ok((alg, key, nonce))
}

buffer_export! {
    /// Authenticates and encrypts `plaintext` with `aad`:
    /// - `alg == 0`: ChaCha20-Poly1305 (32-byte key, 12-byte nonce)
    /// - `alg == 1`: AES-256-GCM (32-byte key, 12-byte nonce)
    ///
    /// Wire response (`[UInt8]`): `[1, ..ciphertext_with_16b_tag]` or `[0, err_code, ..utf8_msg]`.
    #[builtin("crypto", Allocate)]
    fn rt_crypto_aead_seal(
        alg: i64,
        key: bytes,
        nonce: bytes,
        aad: bytes,
        plaintext: bytes,
    ) -> NewBytes => crypto_aead_seal, worker;
}

fn crypto_aead_seal(
    alg: i64,
    key_bytes: &[u8],
    nonce_bytes: &[u8],
    aad_bytes: &[u8],
    pt_bytes: &[u8],
) -> *mut ObjHeader {
    wire_reply(|| {
        let (alg_id, key_arr, nonce_arr) = aead_inputs(alg, key_bytes, nonce_bytes)?;
        let out_len = pt_bytes
            .len()
            .checked_add(16)
            .ok_or((ERR_LIMIT_EXCEEDED, "aead output length overflow"))?;
        wire_ok_try_with(out_len, |out| {
            let (body, tag_slot) = out.split_at_mut(pt_bytes.len());
            body.copy_from_slice(pt_bytes);
            let tag = match alg_id {
                0 => {
                    let cipher = ChaCha20Poly1305::new((&key_arr).into());
                    cipher.encrypt_inout_detached((&nonce_arr).into(), aad_bytes, body.into())
                }
                _ => {
                    let cipher = Aes256Gcm::new((&key_arr).into());
                    cipher.encrypt_inout_detached((&nonce_arr).into(), aad_bytes, body.into())
                }
            }
            .map_err(|_| Fault::from((ERR_INTERNAL, "aead encryption failed")))?;
            tag_slot.copy_from_slice(tag.as_slice());
            Ok(())
        })
    })
}

buffer_export! {
    /// Verifies tag and decrypts `ciphertext` (including 16-byte tag) with `aad`:
    /// - `alg == 0`: ChaCha20-Poly1305 (32-byte key, 12-byte nonce)
    /// - `alg == 1`: AES-256-GCM (32-byte key, 12-byte nonce)
    ///
    /// Wire response (`[UInt8]`): `[1, ..plaintext]` or `[0, 1, .."authentication failed"]`.
    #[builtin("crypto", Allocate)]
    fn rt_crypto_aead_open(
        alg: i64,
        key: bytes,
        nonce: bytes,
        aad: bytes,
        ciphertext: bytes,
    ) -> NewBytes => crypto_aead_open, worker;
}

fn crypto_aead_open(
    alg: i64,
    key_bytes: &[u8],
    nonce_bytes: &[u8],
    aad_bytes: &[u8],
    ct_bytes: &[u8],
) -> *mut ObjHeader {
    wire_reply(|| {
        let (alg_id, key_arr, nonce_arr) = aead_inputs(alg, key_bytes, nonce_bytes)?;
        let Some(split) = ct_bytes.len().checked_sub(16) else {
            return Err((ERR_AUTH_FAILED, "authentication failed").into());
        };
        let (ct_body, tag_bytes) = ct_bytes.split_at(split);
        let tag_arr: [u8; 16] = tag_bytes
            .try_into()
            .map_err(|_| Fault::from((ERR_AUTH_FAILED, "authentication failed")))?;
        wire_ok_try_with(ct_body.len(), |out| {
            out.copy_from_slice(ct_body);
            let decrypted = match alg_id {
                0 => {
                    let cipher = ChaCha20Poly1305::new((&key_arr).into());
                    cipher.decrypt_inout_detached(
                        (&nonce_arr).into(),
                        aad_bytes,
                        out.into(),
                        (&tag_arr).into(),
                    )
                }
                _ => {
                    let cipher = Aes256Gcm::new((&key_arr).into());
                    cipher.decrypt_inout_detached(
                        (&nonce_arr).into(),
                        aad_bytes,
                        out.into(),
                        (&tag_arr).into(),
                    )
                }
            };
            if decrypted.is_err() {
                // SAFETY: `out` is a valid, exclusively borrowed mutable slice.
                // KANI: proof_batteries_mem_ct_eq_and_volatile_wipe
                unsafe { volatile_zero_bytes(out.as_mut_ptr(), out.len()) };
                return Err((ERR_AUTH_FAILED, "authentication failed").into());
            }
            Ok(())
        })
    })
}

buffer_export! {
    /// Derives the 32-byte Ed25519 verifying (public) key from a 32-byte secret seed.
    ///
    /// Wire response (`[UInt8]`): `[1, ..32b_verifying_key]` or `[0, err_code, ..utf8_msg]`.
    #[builtin("crypto", Allocate)]
    fn rt_crypto_ed25519_pubkey(seed32: bytes) -> NewBytes => crypto_ed25519_pubkey, worker;
}

fn crypto_ed25519_pubkey(seed_bytes: &[u8]) -> *mut ObjHeader {
    let Ok(seed_arr): Result<[u8; 32], _> = seed_bytes.try_into() else {
        return wire_err(ERR_INVALID_INPUT, "ed25519 seed must be 32 bytes");
    };
    let sk = SigningKey::from_bytes(&seed_arr);
    wire_ok(&sk.verifying_key().to_bytes())
}

buffer_export! {
    /// Signs `msg` with a 32-byte Ed25519 secret seed, returning a 64-byte signature.
    ///
    /// Wire response (`[UInt8]`): `[1, ..64b_signature]` or `[0, err_code, ..utf8_msg]`.
    #[builtin("crypto", Allocate)]
    fn rt_crypto_ed25519_sign(seed32: bytes, msg: bytes) -> NewBytes => crypto_ed25519_sign, worker;
}

fn crypto_ed25519_sign(seed_bytes: &[u8], msg_bytes: &[u8]) -> *mut ObjHeader {
    let Ok(seed_arr): Result<[u8; 32], _> = seed_bytes.try_into() else {
        return wire_err(ERR_INVALID_INPUT, "ed25519 seed must be 32 bytes");
    };
    let sk = SigningKey::from_bytes(&seed_arr);
    let sig = sk.sign(msg_bytes);
    wire_ok(&sig.to_bytes())
}

buffer_export! {
    /// Verifies a 64-byte Ed25519 signature over `msg` against a 32-byte public key.
    ///
    /// Returns `1` if valid, `0` if signature is invalid, or `-1` if key/signature length
    /// or public key point encoding is invalid.
    #[builtin("crypto", Allocate)]
    fn rt_crypto_ed25519_verify(
        pubkey32: bytes,
        msg: bytes,
        sig64: bytes,
    ) -> i64 => crypto_ed25519_verify, worker;
}

fn crypto_ed25519_verify(pk_bytes: &[u8], msg_bytes: &[u8], sig_bytes: &[u8]) -> i64 {
    let Ok(pk_arr): Result<[u8; 32], _> = pk_bytes.try_into() else {
        return -1;
    };
    let Ok(sig_arr): Result<[u8; 64], _> = sig_bytes.try_into() else {
        return -1;
    };
    let Ok(vk) = VerifyingKey::from_bytes(&pk_arr) else {
        return -1;
    };
    let sig = Signature::from_bytes(&sig_arr);
    if vk.verify_strict(msg_bytes, &sig).is_ok() {
        1
    } else {
        0
    }
}

buffer_export! {
    /// Derives the 32-byte X25519 public key from a 32-byte static secret key.
    ///
    /// Wire response (`[UInt8]`): `[1, ..32b_public]` or `[0, err_code, ..utf8_msg]`.
    #[builtin("crypto", Allocate)]
    fn rt_crypto_x25519_pubkey(secret32: bytes) -> NewBytes => crypto_x25519_pubkey, worker;
}

fn crypto_x25519_pubkey(secret_bytes: &[u8]) -> *mut ObjHeader {
    let Ok(secret_arr): Result<[u8; 32], _> = secret_bytes.try_into() else {
        return wire_err(ERR_INVALID_INPUT, "x25519 secret must be 32 bytes");
    };
    let secret = StaticSecret::from(secret_arr);
    let public = PublicKey::from(&secret);
    wire_ok(public.as_bytes())
}

buffer_export! {
    /// Computes an X25519 Diffie-Hellman 32-byte shared secret, rejecting all-zero
    /// low-order shared secrets.
    ///
    /// Wire response (`[UInt8]`): `[1, ..32b_shared_secret]` or `[0, err_code, ..utf8_msg]`.
    #[builtin("crypto", Allocate)]
    fn rt_crypto_x25519_dh(
        secret32: bytes,
        peer_pub32: bytes,
    ) -> NewBytes => crypto_x25519_dh, worker;
}

fn crypto_x25519_dh(secret_bytes: &[u8], peer_bytes: &[u8]) -> *mut ObjHeader {
    let Ok(secret_arr): Result<[u8; 32], _> = secret_bytes.try_into() else {
        return wire_err(ERR_INVALID_INPUT, "x25519 secret must be 32 bytes");
    };
    let Ok(peer_arr): Result<[u8; 32], _> = peer_bytes.try_into() else {
        return wire_err(ERR_INVALID_INPUT, "x25519 peer public key must be 32 bytes");
    };
    let secret = StaticSecret::from(secret_arr);
    let peer = PublicKey::from(peer_arr);
    let shared = secret.diffie_hellman(&peer);
    if !shared.was_contributory() || is_all_zero_32(shared.as_bytes()) {
        return wire_err(
            ERR_INVALID_INPUT,
            "x25519 low-order peer public key produced all-zero shared secret",
        );
    }
    wire_ok(shared.as_bytes())
}

buffer_export! {
    /// Hashes `password` with Argon2id (`v=19`) and raw `salt` (`salt.len() >= 8`),
    /// returning the standard PHC string encoded as UTF-8 bytes.
    ///
    /// Wire response (`[UInt8]`): `[1, ..phc_string_utf8]` or `[0, err_code, ..utf8_msg]`.
    #[builtin("crypto", Allocate)]
    fn rt_crypto_argon2id_hash(
        password: bytes,
        salt: bytes,
        m_cost_kib: i64,
        t_cost: i64,
        p_cost: i64,
    ) -> NewBytes => crypto_argon2id_hash, worker;
}

fn crypto_argon2id_hash(
    pw_bytes: &[u8],
    salt_bytes: &[u8],
    m_cost_kib: i64,
    t_cost: i64,
    p_cost: i64,
) -> *mut ObjHeader {
    let (m_cost, t_cost, p_cost) =
        match validate_argon2_params(salt_bytes.len(), m_cost_kib, t_cost, p_cost) {
            Ok(params) => params,
            Err((code, msg)) => return wire_err(code, msg),
        };
    let Ok(params) = Params::new(m_cost, t_cost, p_cost, None) else {
        return wire_err(ERR_INVALID_INPUT, "invalid argon2id parameters");
    };
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    match argon2.hash_password_with_salt(pw_bytes, salt_bytes) {
        Ok(phc) => wire_ok(phc.to_string().as_bytes()),
        Err(PasswordHashError::SaltInvalid) => {
            wire_err(ERR_INVALID_INPUT, "invalid argon2id salt length")
        }
        Err(_) => wire_err(ERR_INTERNAL, "argon2id hashing failed"),
    }
}

buffer_export! {
    /// Verifies `password` against an Argon2id PHC string `phc_str`.
    ///
    /// Returns `1` if valid, `0` if password mismatch, or `-1` if `phc_str` is invalid UTF-8,
    /// not a valid PHC string, or not an Argon2id hash.
    #[builtin("crypto", Allocate)]
    fn rt_crypto_argon2id_verify(
        password: bytes,
        phc_str: text,
    ) -> i64 => crypto_argon2id_verify, worker;
}

fn crypto_argon2id_verify(pw_bytes: &[u8], phc_res: Result<&str, core::str::Utf8Error>) -> i64 {
    let Ok(phc_text) = phc_res else {
        return -1;
    };
    let Ok(parsed) = PasswordHash::new(phc_text) else {
        return -1;
    };
    if parsed.algorithm != Algorithm::Argon2id.ident() {
        return -1;
    }
    match Argon2::default().verify_password(pw_bytes, &parsed) {
        Ok(()) => 1,
        Err(PasswordHashError::PasswordInvalid) => 0,
        Err(_) => -1,
    }
}
