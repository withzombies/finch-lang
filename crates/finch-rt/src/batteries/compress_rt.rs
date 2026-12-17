//! Rust-backed `compress` C-ABI primitives for Finch (`finch-rt`):
//! - `rt_batt_compress` (`0=gzip`, `1=zlib`, `2=deflate`, `level: 0..=9`)
//! - `rt_batt_decompress` (`0=gzip`, `1=zlib`, `2=deflate`, enforcing `max_out` against zip bombs)

use std::io::{Read, Write};

use finch_abi::ObjHeader;
use flate2::Compression;
use flate2::read::{DeflateDecoder, GzDecoder, ZlibDecoder};
use flate2::write::{DeflateEncoder, GzEncoder, ZlibEncoder};

use crate::batteries::wire::{
    ERR_INTERNAL, ERR_INVALID_INPUT, ERR_LIMIT_EXCEEDED, exceeds_max_out, read_bytes_obj,
    validate_compress_alg, validate_compress_level, validate_decompress_max_out, wire_err, wire_ok,
};

/// Compresses `input` bytes using:
/// - `alg == 0`: gzip
/// - `alg == 1`: zlib
/// - `alg == 2`: raw deflate
///
/// with compression `level` in `0..=9`.
///
/// Wire response (`[UInt8]`): `[1, ..compressed]` or `[0, err_code, ..utf8_msg]`.
///
/// # Safety
/// `input` must be null or a valid live Finch `[UInt8]` / `String` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_batteries_compress_param_and_limit_guards
pub unsafe extern "C" fn rt_batt_compress(
    alg: i64,
    level: i64,
    input: *const ObjHeader,
) -> *mut ObjHeader {
    let alg_id = match validate_compress_alg(alg) {
        Ok(id) => id,
        Err((code, msg)) => return wire_err(code, msg),
    };
    let level_u32 = match validate_compress_level(level) {
        Ok(l) => l,
        Err((code, msg)) => return wire_err(code, msg),
    };
    // SAFETY: Caller guarantees `input` is null or a live `BufferHeader`.
    // KANI: proof_batteries_wire_read_and_alloc_u8_array
    let bytes = unsafe { read_bytes_obj(input) };
    let comp = Compression::new(level_u32);

    let compressed = match alg_id {
        0 => {
            let mut enc = GzEncoder::new(Vec::new(), comp);
            enc.write_all(bytes).and_then(|()| enc.finish())
        }
        1 => {
            let mut enc = ZlibEncoder::new(Vec::new(), comp);
            enc.write_all(bytes).and_then(|()| enc.finish())
        }
        _ => {
            let mut enc = DeflateEncoder::new(Vec::new(), comp);
            enc.write_all(bytes).and_then(|()| enc.finish())
        }
    };

    match compressed {
        Ok(out) => wire_ok(&out),
        Err(_) => wire_err(ERR_INTERNAL, "compression failed"),
    }
}

fn read_bounded<R: Read>(
    decoder: R,
    max_out: u64,
    take_limit: u64,
) -> Result<Vec<u8>, (u8, &'static str)> {
    let mut out = Vec::new();
    let mut limited = decoder.take(take_limit);
    limited.read_to_end(&mut out).map_err(|_| {
        (
            ERR_INVALID_INPUT,
            "decompression failed: invalid or corrupt stream",
        )
    })?;
    if exceeds_max_out(out.len(), max_out) {
        return Err((
            ERR_LIMIT_EXCEEDED,
            "decompressed output exceeds max_out limit",
        ));
    }
    Ok(out)
}

/// Decompresses `input` bytes using:
/// - `alg == 0`: gzip
/// - `alg == 1`: zlib
/// - `alg == 2`: raw deflate
///
/// Enforces `max_out` strictly via `.take(max_out + 1)` to protect against zip bombs.
///
/// Wire response (`[UInt8]`): `[1, ..decompressed]` or `[0, err_code, ..utf8_msg]`.
///
/// # Safety
/// `input` must be null or a valid live Finch `[UInt8]` / `String` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_batteries_compress_param_and_limit_guards
pub unsafe extern "C" fn rt_batt_decompress(
    alg: i64,
    max_out: i64,
    input: *const ObjHeader,
) -> *mut ObjHeader {
    let alg_id = match validate_compress_alg(alg) {
        Ok(id) => id,
        Err((code, msg)) => return wire_err(code, msg),
    };
    let (limit, take_limit) = match validate_decompress_max_out(max_out) {
        Ok(pair) => pair,
        Err((code, msg)) => return wire_err(code, msg),
    };
    // SAFETY: Caller guarantees `input` is null or a live `BufferHeader`.
    // KANI: proof_batteries_wire_read_and_alloc_u8_array
    let bytes = unsafe { read_bytes_obj(input) };

    let res = match alg_id {
        0 => read_bounded(GzDecoder::new(bytes), limit, take_limit),
        1 => read_bounded(ZlibDecoder::new(bytes), limit, take_limit),
        _ => read_bounded(DeflateDecoder::new(bytes), limit, take_limit),
    };

    match res {
        Ok(out) => wire_ok(&out),
        Err((code, msg)) => wire_err(code, msg),
    }
}
