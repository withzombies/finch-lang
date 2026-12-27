//! Rust-backed runtime batteries (`crypto`, `hash`, `compress`, `regex`, `math`,
//! `mem`, `bignum`, `tls`) for `finch-rt`.
//!
//! All `unsafe` pointer/buffer reading, RC=1 `[UInt8]` allocation, wire encoding,
//! constant-time / volatile memory kernels, and parameter bounds kernels live in
//! the dependency-free [`input`], [`wire`], [`math_rt`], and [`mem_rt`] modules so Miri and
//! Kani verify them directly even with `--no-default-features`.

pub(crate) mod bytes_rt;
pub use bytes_rt::rt_bytes_find;
pub mod endian_rt;
pub use endian_rt::*;
pub mod format_rt;
pub mod hex_rt;
pub use hex_rt::*;
pub mod term_rt;
pub use term_rt::*;
pub mod text_rt;
pub use text_rt::*;
#[cfg(any(feature = "batteries", feature = "kani-check", test, kani))]
pub(crate) mod codec_input;
#[cfg(feature = "batteries")]
pub mod codec_stream;
pub(crate) mod input;
pub mod math_rt;
pub mod mem_rt;
pub(crate) mod registry;
pub mod wire;
#[cfg(any(feature = "batteries", feature = "kani-check", test, kani))]
pub(crate) mod zip_step;
#[cfg(feature = "batteries")]
pub mod zip_stream;

#[cfg(feature = "batteries")]
pub mod bignum_rt;
#[cfg(feature = "batteries")]
pub mod compress_rt;
#[cfg(feature = "batteries")]
pub mod crypto;
#[cfg(feature = "batteries")]
pub mod regex_rt;
#[cfg(feature = "batteries")]
mod server_end_point;
#[cfg(feature = "batteries")]
pub mod tls_rt;

#[cfg(feature = "batteries")]
pub use bignum_rt::*;
#[cfg(feature = "batteries")]
pub use codec_stream::*;
#[cfg(feature = "batteries")]
pub use compress_rt::{rt_compress, rt_decompress};
#[cfg(feature = "batteries")]
pub use crypto::{
    rt_crypto_aead_open, rt_crypto_aead_seal, rt_crypto_argon2id_hash, rt_crypto_argon2id_verify,
    rt_crypto_ed25519_pubkey, rt_crypto_ed25519_sign, rt_crypto_ed25519_verify,
    rt_crypto_hkdf_sha256, rt_crypto_random_bytes, rt_crypto_x25519_dh, rt_crypto_x25519_pubkey,
    rt_hash_digest, rt_hash_hmac,
};
pub use format_rt::{rt_format_float, rt_format_int, rt_format_text};
pub use math_rt::*;
pub use mem_rt::{rt_mem_ct_eq, rt_mem_secret_bytes, rt_mem_wipe_handle};
#[cfg(feature = "batteries")]
pub use regex_rt::{
    rt_regex_captures, rt_regex_find_all, rt_regex_is_match, rt_regex_replace, rt_regex_split,
    rt_regex_validate,
};
#[cfg(feature = "batteries")]
pub use tls_rt::*;
#[cfg(feature = "batteries")]
pub use zip_stream::*;
