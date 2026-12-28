//! Rust-backed `compress` C-ABI primitives for Finch (`finch-rt`):
//! - `rt_compress` (`0=gzip`, `1=zlib`, `2=deflate`, `level: 0..=9`)
//! - `rt_decompress` (`0=gzip`, `1=zlib`, `2=deflate`, enforcing `max_out` against zip bombs)

use crate::batteries::input::{NewBytes, buffer_export};
use std::io::{Read, Write};

use finch_abi::ObjHeader;
use flate2::Compression;
use flate2::bufread::{DeflateDecoder, MultiGzDecoder, ZlibDecoder};
use flate2::write::{DeflateEncoder, GzEncoder, ZlibEncoder};

use crate::batteries::wire::{
    ERR_INTERNAL, ERR_INVALID_INPUT, ERR_LIMIT_EXCEEDED, U8ArrayBuilder, WIRE_OK, exceeds_max_out,
    validate_compress_alg, validate_compress_level, validate_decompress_max_out, wire_err,
};

buffer_export! {
    /// Compresses `input` bytes using:
    /// - `alg == 0`: gzip
    /// - `alg == 1`: zlib
    /// - `alg == 2`: raw deflate
    ///
    /// with compression `level` in `0..=9`.
    ///
    /// Wire response (`[UInt8]`): `[1, ..compressed]` or `[0, err_code, ..utf8_msg]`.
    #[builtin("compress", Allocate)]
    fn rt_compress(alg: i64, level: i64, input: bytes) -> NewBytes => compress, worker;
}

fn compress(alg: i64, level: i64, bytes: &[u8]) -> *mut ObjHeader {
    let alg_id = match validate_compress_alg(alg) {
        Ok(id) => id,
        Err((code, msg)) => return wire_err(code, msg),
    };
    let level_u32 = match validate_compress_level(level) {
        Ok(l) => l,
        Err((code, msg)) => return wire_err(code, msg),
    };
    let comp = Compression::new(level_u32);

    let mut out = U8ArrayBuilder::with_capacity(bytes.len().min(64 * 1024).saturating_add(1));
    out.extend_from_slice(&[WIRE_OK]);
    let compressed = match alg_id {
        0 => {
            let mut enc = GzEncoder::new(&mut out, comp);
            enc.write_all(bytes).and_then(|()| enc.finish()).map(|_| ())
        }
        1 => {
            let mut enc = ZlibEncoder::new(&mut out, comp);
            enc.write_all(bytes).and_then(|()| enc.finish()).map(|_| ())
        }
        _ => {
            let mut enc = DeflateEncoder::new(&mut out, comp);
            enc.write_all(bytes).and_then(|()| enc.finish()).map(|_| ())
        }
    };

    match compressed {
        Ok(()) => out.finish(),
        Err(_) => wire_err(ERR_INTERNAL, "compression failed"),
    }
}

fn read_bounded<R: Read>(
    decoder: R,
    max_out: u64,
    take_limit: u64,
) -> Result<U8ArrayBuilder, (u8, &'static str)> {
    let mut out = U8ArrayBuilder::with_capacity(64);
    out.extend_from_slice(&[WIRE_OK]);
    let mut limited = decoder.take(take_limit);
    std::io::copy(&mut limited, &mut out).map_err(|_| {
        (
            ERR_INVALID_INPUT,
            "decompression failed: invalid or corrupt stream",
        )
    })?;
    if exceeds_max_out(out.len().saturating_sub(1), max_out) {
        return Err((
            ERR_LIMIT_EXCEEDED,
            "decompressed output exceeds max_out limit",
        ));
    }
    Ok(out)
}

buffer_export! {
    /// Decompresses `input` bytes using:
    /// - `alg == 0`: gzip
    /// - `alg == 1`: zlib
    /// - `alg == 2`: raw deflate
    ///
    /// Enforces `max_out` strictly via `.take(max_out + 1)` to protect against zip bombs.
    ///
    /// Wire response (`[UInt8]`): `[1, ..decompressed]` or `[0, err_code, ..utf8_msg]`.
    #[builtin("compress", Allocate)]
    fn rt_decompress(alg: i64, max_out: i64, input: bytes) -> NewBytes => decompress, worker;
}

fn decompress(alg: i64, max_out: i64, bytes: &[u8]) -> *mut ObjHeader {
    let alg_id = match validate_compress_alg(alg) {
        Ok(id) => id,
        Err((code, msg)) => return wire_err(code, msg),
    };
    let (limit, take_limit) = match validate_decompress_max_out(max_out) {
        Ok(pair) => pair,
        Err((code, msg)) => return wire_err(code, msg),
    };

    // What the decoder did not need.
    let mut rest = bytes;
    let res = match alg_id {
        // RFC 1952 permits multiple consecutive members. Keep the byte
        // budget outside the decoder so it covers the complete file.
        0 => read_bounded(MultiGzDecoder::new(&mut rest), limit, take_limit),
        1 => read_bounded(ZlibDecoder::new(&mut rest), limit, take_limit),
        _ => read_bounded(DeflateDecoder::new(&mut rest), limit, take_limit),
    };

    match res {
        Ok(_) if !rest.is_empty() => wire_err(
            ERR_INVALID_INPUT,
            "decompression failed: bytes follow the end of the data",
        ),
        Ok(out) => out.finish(),
        Err((code, msg)) => wire_err(code, msg),
    }
}
