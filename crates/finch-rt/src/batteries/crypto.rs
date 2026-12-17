//! Rust-backed `crypto` and `hash` C-ABI primitives for Finch (`finch-rt`):
//! - CSPRNG random bytes (`rt_batt_crypto_random_bytes`)
//! - SHA-256, SHA-384, SHA-512, BLAKE3 (`rt_batt_hash_digest`)
//! - HMAC-SHA256, HMAC-SHA512, keyed BLAKE3 (`rt_batt_hash_hmac`)
//! - HKDF-SHA256 (`rt_batt_crypto_hkdf_sha256`)
//! - ChaCha20-Poly1305 & AES-256-GCM AEAD (`rt_batt_crypto_aead_seal`, `rt_batt_crypto_aead_open`)
//! - Ed25519 signing & verification (`rt_batt_crypto_ed25519_*`)
//! - X25519 key agreement with low-order check (`rt_batt_crypto_x25519_*`)
//! - Argon2id password hashing & PHC verification (`rt_batt_crypto_argon2id_*`)

use aes_gcm::Aes256Gcm;
use argon2::password_hash::{Error as PasswordHashError, SaltString};
use argon2::{Algorithm, Argon2, Params, PasswordHash, PasswordHasher, PasswordVerifier, Version};
use chacha20poly1305::ChaCha20Poly1305;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use finch_abi::{EMPTY_BUFFER_HANDLE, ObjHeader};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256, Sha384, Sha512};
use x25519_dalek::{PublicKey, StaticSecret};

use crate::batteries::wire::{
    ERR_AUTH_FAILED, ERR_INTERNAL, ERR_INVALID_INPUT, alloc_u8_array, is_all_zero_32,
    read_bytes_obj, read_str_obj, validate_aead_inputs, validate_argon2_params,
    validate_hkdf_out_len, validate_random_bytes_count, wire_err, wire_ok,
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
#[unsafe(no_mangle)]
// KANI: proof_batteries_crypto_param_and_bounds_guards
pub unsafe extern "C" fn rt_batt_crypto_random_bytes(count: i64) -> *mut ObjHeader {
    let len = match validate_random_bytes_count(count) {
        Ok(n) => n,
        Err((code, msg)) => return wire_err(code, msg),
    };
    if len == 0 {
        return wire_ok(&[]);
    }
    let mut buf = vec![0u8; len];
    if getrandom::fill(&mut buf).is_err() {
        return wire_err(ERR_INTERNAL, "os csprng failed");
    }
    wire_ok(&buf)
}

/// Computes a cryptographic digest over `data`:
/// - `alg == 0`: SHA-256 (32 bytes)
/// - `alg == 1`: SHA-384 (48 bytes)
/// - `alg == 2`: SHA-512 (64 bytes)
/// - `alg == 3`: BLAKE3 (32 bytes)
///
/// Returns raw digest `[UInt8]` directly, or empty `[UInt8]` (`null`) for unknown `alg`.
///
/// # Safety
/// `data` must be null or a valid live Finch `[UInt8]` / `String` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_batteries_wire_read_and_alloc_u8_array
pub unsafe extern "C" fn rt_batt_hash_digest(alg: i64, data: *const ObjHeader) -> *mut ObjHeader {
    // SAFETY: Caller guarantees `data` is null or a live `BufferHeader`.
    // KANI: proof_batteries_wire_read_and_alloc_u8_array
    let bytes = unsafe { read_bytes_obj(data) };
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
        _ => EMPTY_BUFFER_HANDLE.cast::<ObjHeader>(),
    }
}

/// Computes a keyed MAC over `data`:
/// - `alg == 0`: HMAC-SHA256 (32 bytes)
/// - `alg == 1`: HMAC-SHA512 (64 bytes)
/// - `alg == 2`: keyed BLAKE3 (requires 32-byte key; outputs 32 bytes)
///
/// Wire response (`[UInt8]`): `[1, ..mac]` or `[0, err_code, ..utf8_msg]`.
///
/// # Safety
/// `key` and `data` must be null or valid live Finch `[UInt8]` / `String` `BufferHeader`s.
#[unsafe(no_mangle)]
// KANI: proof_batteries_wire_read_and_alloc_u8_array
pub unsafe extern "C" fn rt_batt_hash_hmac(
    alg: i64,
    key: *const ObjHeader,
    data: *const ObjHeader,
) -> *mut ObjHeader {
    // SAFETY: Caller guarantees `key` and `data` are null or live `BufferHeader`s.
    // KANI: proof_batteries_wire_read_and_alloc_u8_array
    let (key_bytes, data_bytes) = unsafe { (read_bytes_obj(key), read_bytes_obj(data)) };
    match alg {
        0 => {
            let Ok(mut mac) = <HmacSha256 as Mac>::new_from_slice(key_bytes) else {
                return wire_err(ERR_INVALID_INPUT, "invalid hmac-sha256 key");
            };
            mac.update(data_bytes);
            let out = mac.finalize().into_bytes();
            wire_ok(&out)
        }
        1 => {
            let Ok(mut mac) = <HmacSha512 as Mac>::new_from_slice(key_bytes) else {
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

/// Derives `out_len` bytes using RFC 5869 HKDF-SHA256 (`1 <= out_len <= 255 * 32`).
///
/// Wire response (`[UInt8]`): `[1, ..okm]` or `[0, err_code, ..utf8_msg]`.
///
/// # Safety
/// `ikm`, `salt`, and `info` must be null or valid live Finch `[UInt8]` / `String` handles.
#[unsafe(no_mangle)]
// KANI: proof_batteries_crypto_param_and_bounds_guards
pub unsafe extern "C" fn rt_batt_crypto_hkdf_sha256(
    ikm: *const ObjHeader,
    salt: *const ObjHeader,
    info: *const ObjHeader,
    out_len: i64,
) -> *mut ObjHeader {
    let len = match validate_hkdf_out_len(out_len) {
        Ok(n) => n,
        Err((code, msg)) => return wire_err(code, msg),
    };
    // SAFETY: Caller guarantees `ikm`, `salt`, and `info` are null or live `BufferHeader`s.
    // KANI: proof_batteries_wire_read_and_alloc_u8_array
    let (ikm_bytes, salt_bytes, info_bytes) = unsafe {
        (
            read_bytes_obj(ikm),
            read_bytes_obj(salt),
            read_bytes_obj(info),
        )
    };
    let salt_opt = if salt_bytes.is_empty() {
        None
    } else {
        Some(salt_bytes)
    };
    let hk = Hkdf::<Sha256>::new(salt_opt, ikm_bytes);
    let mut okm = vec![0u8; len];
    if hk.expand(info_bytes, &mut okm).is_err() {
        return wire_err(ERR_INVALID_INPUT, "hkdf expand failed");
    }
    wire_ok(&okm)
}

/// Authenticates and encrypts `plaintext` with `aad`:
/// - `alg == 0`: ChaCha20-Poly1305 (32-byte key, 12-byte nonce)
/// - `alg == 1`: AES-256-GCM (32-byte key, 12-byte nonce)
///
/// Wire response (`[UInt8]`): `[1, ..ciphertext_with_16b_tag]` or `[0, err_code, ..utf8_msg]`.
///
/// # Safety
/// `key`, `nonce`, `aad`, and `plaintext` must be null or valid live Finch `BufferHeader`s.
#[unsafe(no_mangle)]
// KANI: proof_batteries_crypto_param_and_bounds_guards
pub unsafe extern "C" fn rt_batt_crypto_aead_seal(
    alg: i64,
    key: *const ObjHeader,
    nonce: *const ObjHeader,
    aad: *const ObjHeader,
    plaintext: *const ObjHeader,
) -> *mut ObjHeader {
    // SAFETY: Caller guarantees all object handles are null or live `BufferHeader`s.
    // KANI: proof_batteries_wire_read_and_alloc_u8_array
    let (key_bytes, nonce_bytes, aad_bytes, pt_bytes) = unsafe {
        (
            read_bytes_obj(key),
            read_bytes_obj(nonce),
            read_bytes_obj(aad),
            read_bytes_obj(plaintext),
        )
    };
    let alg_id = match validate_aead_inputs(alg, key_bytes.len(), nonce_bytes.len()) {
        Ok(id) => id,
        Err((code, msg)) => return wire_err(code, msg),
    };
    let Ok(key_arr): Result<[u8; 32], _> = key_bytes.try_into() else {
        return wire_err(ERR_INVALID_INPUT, "aead key must be 32 bytes");
    };
    let Ok(nonce_arr): Result<[u8; 12], _> = nonce_bytes.try_into() else {
        return wire_err(ERR_INVALID_INPUT, "aead nonce must be 12 bytes");
    };
    let payload = Payload {
        msg: pt_bytes,
        aad: aad_bytes,
    };
    let encrypted = match alg_id {
        0 => {
            let cipher = ChaCha20Poly1305::new((&key_arr).into());
            cipher.encrypt((&nonce_arr).into(), payload)
        }
        _ => {
            let cipher = Aes256Gcm::new((&key_arr).into());
            cipher.encrypt((&nonce_arr).into(), payload)
        }
    };
    match encrypted {
        Ok(ct) => wire_ok(&ct),
        Err(_) => wire_err(ERR_INTERNAL, "aead encryption failed"),
    }
}

/// Verifies tag and decrypts `ciphertext` (including 16-byte tag) with `aad`:
/// - `alg == 0`: ChaCha20-Poly1305 (32-byte key, 12-byte nonce)
/// - `alg == 1`: AES-256-GCM (32-byte key, 12-byte nonce)
///
/// Wire response (`[UInt8]`): `[1, ..plaintext]` or `[0, 1, .."authentication failed"]`.
///
/// # Safety
/// `key`, `nonce`, `aad`, and `ciphertext` must be null or valid live Finch `BufferHeader`s.
#[unsafe(no_mangle)]
// KANI: proof_batteries_crypto_param_and_bounds_guards
pub unsafe extern "C" fn rt_batt_crypto_aead_open(
    alg: i64,
    key: *const ObjHeader,
    nonce: *const ObjHeader,
    aad: *const ObjHeader,
    ciphertext: *const ObjHeader,
) -> *mut ObjHeader {
    // SAFETY: Caller guarantees all object handles are null or live `BufferHeader`s.
    // KANI: proof_batteries_wire_read_and_alloc_u8_array
    let (key_bytes, nonce_bytes, aad_bytes, ct_bytes) = unsafe {
        (
            read_bytes_obj(key),
            read_bytes_obj(nonce),
            read_bytes_obj(aad),
            read_bytes_obj(ciphertext),
        )
    };
    let alg_id = match validate_aead_inputs(alg, key_bytes.len(), nonce_bytes.len()) {
        Ok(id) => id,
        Err((code, msg)) => return wire_err(code, msg),
    };
    let Ok(key_arr): Result<[u8; 32], _> = key_bytes.try_into() else {
        return wire_err(ERR_INVALID_INPUT, "aead key must be 32 bytes");
    };
    let Ok(nonce_arr): Result<[u8; 12], _> = nonce_bytes.try_into() else {
        return wire_err(ERR_INVALID_INPUT, "aead nonce must be 12 bytes");
    };
    let payload = Payload {
        msg: ct_bytes,
        aad: aad_bytes,
    };
    let decrypted = match alg_id {
        0 => {
            let cipher = ChaCha20Poly1305::new((&key_arr).into());
            cipher.decrypt((&nonce_arr).into(), payload)
        }
        _ => {
            let cipher = Aes256Gcm::new((&key_arr).into());
            cipher.decrypt((&nonce_arr).into(), payload)
        }
    };
    match decrypted {
        Ok(pt) => wire_ok(&pt),
        Err(_) => wire_err(ERR_AUTH_FAILED, "authentication failed"),
    }
}

/// Derives the 32-byte Ed25519 verifying (public) key from a 32-byte secret seed.
///
/// Wire response (`[UInt8]`): `[1, ..32b_verifying_key]` or `[0, err_code, ..utf8_msg]`.
///
/// # Safety
/// `seed32` must be null or a valid live Finch `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_batteries_wire_read_and_alloc_u8_array
pub unsafe extern "C" fn rt_batt_crypto_ed25519_pubkey(seed32: *const ObjHeader) -> *mut ObjHeader {
    // SAFETY: Caller guarantees `seed32` is null or a live `BufferHeader`.
    // KANI: proof_batteries_wire_read_and_alloc_u8_array
    let seed_bytes = unsafe { read_bytes_obj(seed32) };
    let Ok(seed_arr): Result<[u8; 32], _> = seed_bytes.try_into() else {
        return wire_err(ERR_INVALID_INPUT, "ed25519 seed must be 32 bytes");
    };
    let sk = SigningKey::from_bytes(&seed_arr);
    wire_ok(&sk.verifying_key().to_bytes())
}

/// Signs `msg` with a 32-byte Ed25519 secret seed, returning a 64-byte signature.
///
/// Wire response (`[UInt8]`): `[1, ..64b_signature]` or `[0, err_code, ..utf8_msg]`.
///
/// # Safety
/// `seed32` and `msg` must be null or valid live Finch `BufferHeader`s.
#[unsafe(no_mangle)]
// KANI: proof_batteries_wire_read_and_alloc_u8_array
pub unsafe extern "C" fn rt_batt_crypto_ed25519_sign(
    seed32: *const ObjHeader,
    msg: *const ObjHeader,
) -> *mut ObjHeader {
    // SAFETY: Caller guarantees `seed32` and `msg` are null or live `BufferHeader`s.
    // KANI: proof_batteries_wire_read_and_alloc_u8_array
    let (seed_bytes, msg_bytes) = unsafe { (read_bytes_obj(seed32), read_bytes_obj(msg)) };
    let Ok(seed_arr): Result<[u8; 32], _> = seed_bytes.try_into() else {
        return wire_err(ERR_INVALID_INPUT, "ed25519 seed must be 32 bytes");
    };
    let sk = SigningKey::from_bytes(&seed_arr);
    let sig = sk.sign(msg_bytes);
    wire_ok(&sig.to_bytes())
}

/// Verifies a 64-byte Ed25519 signature over `msg` against a 32-byte public key.
///
/// Returns `1` if valid, `0` if signature is invalid, or `-1` if key/signature length
/// or public key point encoding is invalid.
///
/// # Safety
/// `pubkey32`, `msg`, and `sig64` must be null or valid live Finch `BufferHeader`s.
#[unsafe(no_mangle)]
// KANI: proof_batteries_wire_read_and_alloc_u8_array
pub unsafe extern "C" fn rt_batt_crypto_ed25519_verify(
    pubkey32: *const ObjHeader,
    msg: *const ObjHeader,
    sig64: *const ObjHeader,
) -> i64 {
    // SAFETY: Caller guarantees all object handles are null or live `BufferHeader`s.
    // KANI: proof_batteries_wire_read_and_alloc_u8_array
    let (pk_bytes, msg_bytes, sig_bytes) = unsafe {
        (
            read_bytes_obj(pubkey32),
            read_bytes_obj(msg),
            read_bytes_obj(sig64),
        )
    };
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

/// Derives the 32-byte X25519 public key from a 32-byte static secret key.
///
/// Wire response (`[UInt8]`): `[1, ..32b_public]` or `[0, err_code, ..utf8_msg]`.
///
/// # Safety
/// `secret32` must be null or a valid live Finch `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_batteries_wire_read_and_alloc_u8_array
pub unsafe extern "C" fn rt_batt_crypto_x25519_pubkey(
    secret32: *const ObjHeader,
) -> *mut ObjHeader {
    // SAFETY: Caller guarantees `secret32` is null or a live `BufferHeader`.
    // KANI: proof_batteries_wire_read_and_alloc_u8_array
    let secret_bytes = unsafe { read_bytes_obj(secret32) };
    let Ok(secret_arr): Result<[u8; 32], _> = secret_bytes.try_into() else {
        return wire_err(ERR_INVALID_INPUT, "x25519 secret must be 32 bytes");
    };
    let secret = StaticSecret::from(secret_arr);
    let public = PublicKey::from(&secret);
    wire_ok(public.as_bytes())
}

/// Computes an X25519 Diffie-Hellman 32-byte shared secret, rejecting all-zero
/// low-order shared secrets.
///
/// Wire response (`[UInt8]`): `[1, ..32b_shared_secret]` or `[0, err_code, ..utf8_msg]`.
///
/// # Safety
/// `secret32` and `peer_pub32` must be null or valid live Finch `BufferHeader`s.
#[unsafe(no_mangle)]
// KANI: proof_batteries_crypto_param_and_bounds_guards
pub unsafe extern "C" fn rt_batt_crypto_x25519_dh(
    secret32: *const ObjHeader,
    peer_pub32: *const ObjHeader,
) -> *mut ObjHeader {
    // SAFETY: Caller guarantees `secret32` and `peer_pub32` are null or live `BufferHeader`s.
    // KANI: proof_batteries_wire_read_and_alloc_u8_array
    let (secret_bytes, peer_bytes) =
        unsafe { (read_bytes_obj(secret32), read_bytes_obj(peer_pub32)) };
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

/// Hashes `password` with Argon2id (`v=19`) and raw `salt` (`salt.len() >= 8`),
/// returning the standard PHC string encoded as UTF-8 bytes.
///
/// Wire response (`[UInt8]`): `[1, ..phc_string_utf8]` or `[0, err_code, ..utf8_msg]`.
///
/// # Safety
/// `password` and `salt` must be null or valid live Finch `BufferHeader`s.
#[unsafe(no_mangle)]
// KANI: proof_batteries_crypto_param_and_bounds_guards
pub unsafe extern "C" fn rt_batt_crypto_argon2id_hash(
    password: *const ObjHeader,
    salt: *const ObjHeader,
    m_cost_kib: i64,
    t_cost: i64,
    p_cost: i64,
) -> *mut ObjHeader {
    // SAFETY: Caller guarantees `password` and `salt` are null or live `BufferHeader`s.
    // KANI: proof_batteries_wire_read_and_alloc_u8_array
    let (pw_bytes, salt_bytes) = unsafe { (read_bytes_obj(password), read_bytes_obj(salt)) };
    let (m_cost, t_cost, p_cost) =
        match validate_argon2_params(salt_bytes.len(), m_cost_kib, t_cost, p_cost) {
            Ok(params) => params,
            Err((code, msg)) => return wire_err(code, msg),
        };
    let Ok(salt_str) = SaltString::encode_b64(salt_bytes) else {
        return wire_err(ERR_INVALID_INPUT, "invalid argon2id salt length");
    };
    let Ok(params) = Params::new(m_cost, t_cost, p_cost, None) else {
        return wire_err(ERR_INVALID_INPUT, "invalid argon2id parameters");
    };
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    match argon2.hash_password(pw_bytes, &salt_str) {
        Ok(phc) => wire_ok(phc.to_string().as_bytes()),
        Err(_) => wire_err(ERR_INTERNAL, "argon2id hashing failed"),
    }
}

/// Verifies `password` against an Argon2id PHC string `phc_str`.
///
/// Returns `1` if valid, `0` if password mismatch, or `-1` if `phc_str` is invalid UTF-8,
/// not a valid PHC string, or not an Argon2id hash.
///
/// # Safety
/// `password` and `phc_str` must be null or valid live Finch `BufferHeader`s.
#[unsafe(no_mangle)]
// KANI: proof_batteries_wire_read_and_alloc_u8_array
pub unsafe extern "C" fn rt_batt_crypto_argon2id_verify(
    password: *const ObjHeader,
    phc_str: *const ObjHeader,
) -> i64 {
    // SAFETY: Caller guarantees `password` and `phc_str` are null or live `BufferHeader`s.
    // KANI: proof_batteries_wire_read_and_alloc_u8_array
    let (pw_bytes, phc_res) = unsafe { (read_bytes_obj(password), read_str_obj(phc_str)) };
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
        Err(PasswordHashError::Password) => 0,
        Err(_) => -1,
    }
}
