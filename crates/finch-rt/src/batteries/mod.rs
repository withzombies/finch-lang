//! Rust-backed runtime batteries (`crypto`, `hash`, `compress`, `regex`) for `finch-rt`.
//!
//! All `unsafe` pointer/buffer reading, RC=1 `[UInt8]` allocation, wire encoding,
//! and parameter bounds kernels live in the dependency-free [`wire`] module so
//! Miri and Kani verify them directly even with `--no-default-features`.

pub mod wire;

#[cfg(feature = "batteries")]
pub mod compress_rt;
#[cfg(feature = "batteries")]
pub mod crypto;
#[cfg(feature = "batteries")]
pub mod regex_rt;

#[cfg(feature = "batteries")]
pub use compress_rt::{rt_batt_compress, rt_batt_decompress};
#[cfg(feature = "batteries")]
pub use crypto::{
    rt_batt_crypto_aead_open, rt_batt_crypto_aead_seal, rt_batt_crypto_argon2id_hash,
    rt_batt_crypto_argon2id_verify, rt_batt_crypto_ed25519_pubkey, rt_batt_crypto_ed25519_sign,
    rt_batt_crypto_ed25519_verify, rt_batt_crypto_hkdf_sha256, rt_batt_crypto_random_bytes,
    rt_batt_crypto_x25519_dh, rt_batt_crypto_x25519_pubkey, rt_batt_hash_digest, rt_batt_hash_hmac,
};
#[cfg(feature = "batteries")]
pub use regex_rt::{
    rt_batt_regex_captures, rt_batt_regex_find_all, rt_batt_regex_is_match, rt_batt_regex_replace,
    rt_batt_regex_split, rt_batt_regex_validate,
};
