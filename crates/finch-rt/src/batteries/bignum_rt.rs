//! Rust `num-bigint`-backed arbitrary-precision integer C-ABI intrinsics for
//! Finch (`stdlib/bignum/bignum.finch`).
//!
//! Canonical unsigned magnitude representation is normalized little-endian bytes
//! (`0` is `&[]`; non-zero values have `last() != Some(&0)`).
//! Signed values encode `[sign_u8, ..mag_le]` where `0 = zero`, `1 = +`, `2 = -`.

use finch_abi::ObjHeader;
use num_bigint::{BigInt, BigUint, Sign};
use num_integer::Integer;
use num_traits::{One, Signed, Zero};

use crate::batteries::wire::{
    ERR_INVALID_INPUT, encode_len_prefixed_pair, encode_signed_bignum_pair,
    encode_signed_bignum_triple, read_bytes_obj, read_str_obj, validate_bignum_pow_exp,
    validate_bignum_radix, validate_bignum_shift, wire_err, wire_ok,
};

// Unsigned & signed bignum numeric opcodes (`rt_batt_bignum_op`).
const OP_ADD: i64 = 1;
const OP_SUB: i64 = 2;
const OP_MUL: i64 = 3;
const OP_DIV_REM: i64 = 4;
const OP_POW: i64 = 5;
const OP_MOD_POW: i64 = 6;
const OP_GCD: i64 = 7;
const OP_LCM: i64 = 8;
const OP_SHL: i64 = 9;
const OP_SHR: i64 = 10;
const OP_CMP: i64 = 11;
const OP_BIT_LEN: i64 = 12;
const OP_TEST_BIT: i64 = 13;
const OP_SIGNED_EXTENDED_GCD: i64 = 14;
const OP_SIGNED_MOD_INVERSE: i64 = 15;
const OP_SIGNED_DIV_REM_EUCLID: i64 = 16;
const OP_SIGNED_DIV_REM_TRUNC: i64 = 17;
const OP_STRIP_TRAILING_TENS: i64 = 18;

// String / radix opcodes (`rt_batt_bignum_str_op`).
const STR_OP_PARSE_RADIX: i64 = 1;
const STR_OP_FORMAT_RADIX: i64 = 2;

#[inline]
fn biguint_to_canon_le(v: &BigUint) -> Vec<u8> {
    if v.is_zero() {
        Vec::new()
    } else {
        v.to_bytes_le()
    }
}

#[inline]
fn decode_signed(bytes: &[u8]) -> Result<BigInt, (u8, &'static str)> {
    let Some((&sign_tag, mag_bytes)) = bytes.split_first() else {
        return Ok(BigInt::zero());
    };
    let sign = match sign_tag {
        0 => return Ok(BigInt::zero()),
        1 => Sign::Plus,
        2 => Sign::Minus,
        _ => return Err((ERR_INVALID_INPUT, "invalid bignum sign tag")),
    };
    let mag = BigUint::from_bytes_le(mag_bytes);
    if mag.is_zero() {
        Ok(BigInt::zero())
    } else {
        Ok(BigInt::from_biguint(sign, mag))
    }
}

#[inline]
fn encode_sign_tag(v: &BigInt) -> u8 {
    match v.sign() {
        Sign::NoSign => 0,
        Sign::Plus => 1,
        Sign::Minus => 2,
    }
}

/// Executes an arbitrary-precision numeric operation using Rust `num-bigint`.
///
/// Wire response (`[UInt8]`): `[1, ..payload]` on success or
/// `[0, err_code, ..utf8_msg]` on error.
///
/// # Safety
/// `a`, `b`, and `c` must each be null or a valid live Finch `[UInt8]` / `String` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_batteries_wire_read_and_alloc_u8_array
pub unsafe extern "C" fn rt_batt_bignum_op(
    op: i64,
    a: *const ObjHeader,
    b: *const ObjHeader,
    c: *const ObjHeader,
    param: i64,
) -> *mut ObjHeader {
    // SAFETY: Caller guarantees `a`, `b`, and `c` are null or live `BufferHeader`s.
    // KANI: proof_batteries_wire_read_and_alloc_u8_array
    let (a_bytes, b_bytes, c_bytes) =
        unsafe { (read_bytes_obj(a), read_bytes_obj(b), read_bytes_obj(c)) };

    match op {
        OP_ADD => {
            let lhs = BigUint::from_bytes_le(a_bytes);
            let rhs = BigUint::from_bytes_le(b_bytes);
            wire_ok(&biguint_to_canon_le(&(lhs + rhs)))
        }
        OP_SUB => {
            let lhs = BigUint::from_bytes_le(a_bytes);
            let rhs = BigUint::from_bytes_le(b_bytes);
            if lhs < rhs {
                wire_ok(&[0u8])
            } else {
                let diff = biguint_to_canon_le(&(lhs - rhs));
                let mut payload = Vec::with_capacity(1 + diff.len());
                payload.push(1u8);
                payload.extend_from_slice(&diff);
                wire_ok(&payload)
            }
        }
        OP_MUL => {
            let lhs = BigUint::from_bytes_le(a_bytes);
            let rhs = BigUint::from_bytes_le(b_bytes);
            wire_ok(&biguint_to_canon_le(&(lhs * rhs)))
        }
        OP_DIV_REM => {
            let lhs = BigUint::from_bytes_le(a_bytes);
            let rhs = BigUint::from_bytes_le(b_bytes);
            if rhs.is_zero() {
                return wire_err(ERR_INVALID_INPUT, "division by zero");
            }
            let (q, r) = lhs.div_rem(&rhs);
            let q_le = biguint_to_canon_le(&q);
            let r_le = biguint_to_canon_le(&r);
            match encode_len_prefixed_pair(&q_le, &r_le) {
                Ok(payload) => wire_ok(&payload),
                Err((code, msg)) => wire_err(code, msg),
            }
        }
        OP_POW => {
            let exp = match validate_bignum_pow_exp(param) {
                Ok(e) => e,
                Err((code, msg)) => return wire_err(code, msg),
            };
            let base = BigUint::from_bytes_le(a_bytes);
            wire_ok(&biguint_to_canon_le(&base.pow(exp)))
        }
        OP_MOD_POW => {
            let base = BigUint::from_bytes_le(a_bytes);
            let exp = BigUint::from_bytes_le(b_bytes);
            let modulus = BigUint::from_bytes_le(c_bytes);
            if modulus.is_zero() {
                return wire_err(ERR_INVALID_INPUT, "modulus is zero");
            }
            wire_ok(&biguint_to_canon_le(&base.modpow(&exp, &modulus)))
        }
        OP_GCD => {
            let lhs = BigUint::from_bytes_le(a_bytes);
            let rhs = BigUint::from_bytes_le(b_bytes);
            wire_ok(&biguint_to_canon_le(&lhs.gcd(&rhs)))
        }
        OP_LCM => {
            let lhs = BigUint::from_bytes_le(a_bytes);
            let rhs = BigUint::from_bytes_le(b_bytes);
            wire_ok(&biguint_to_canon_le(&lhs.lcm(&rhs)))
        }
        OP_SHL => {
            if param <= 0 {
                let lhs = BigUint::from_bytes_le(a_bytes);
                return wire_ok(&biguint_to_canon_le(&lhs));
            }
            let shift = match validate_bignum_shift(param) {
                Ok(s) => s,
                Err((code, msg)) => return wire_err(code, msg),
            };
            let lhs = BigUint::from_bytes_le(a_bytes);
            wire_ok(&biguint_to_canon_le(&(lhs << shift)))
        }
        OP_SHR => {
            if param <= 0 {
                let lhs = BigUint::from_bytes_le(a_bytes);
                return wire_ok(&biguint_to_canon_le(&lhs));
            }
            let shift = match validate_bignum_shift(param) {
                Ok(s) => s,
                Err((code, msg)) => return wire_err(code, msg),
            };
            let lhs = BigUint::from_bytes_le(a_bytes);
            wire_ok(&biguint_to_canon_le(&(lhs >> shift)))
        }
        OP_CMP => {
            let lhs = BigUint::from_bytes_le(a_bytes);
            let rhs = BigUint::from_bytes_le(b_bytes);
            let tag = match lhs.cmp(&rhs) {
                core::cmp::Ordering::Less => 0u8,
                core::cmp::Ordering::Equal => 1u8,
                core::cmp::Ordering::Greater => 2u8,
            };
            wire_ok(&[tag])
        }
        OP_BIT_LEN => {
            let lhs = BigUint::from_bytes_le(a_bytes);
            wire_ok(&lhs.bits().to_be_bytes())
        }
        OP_TEST_BIT => {
            if param < 0 {
                return wire_ok(&[0u8]);
            }
            let lhs = BigUint::from_bytes_le(a_bytes);
            wire_ok(&[u8::from(lhs.bit(param as u64))])
        }
        OP_SIGNED_EXTENDED_GCD => {
            let lhs = match decode_signed(a_bytes) {
                Ok(v) => v,
                Err((code, msg)) => return wire_err(code, msg),
            };
            let rhs = match decode_signed(b_bytes) {
                Ok(v) => v,
                Err((code, msg)) => return wire_err(code, msg),
            };
            let egcd = lhs.extended_gcd(&rhs);
            let (g, x, y) = if egcd.gcd.is_negative() {
                (-egcd.gcd, -egcd.x, -egcd.y)
            } else {
                (egcd.gcd, egcd.x, egcd.y)
            };
            let g_le = biguint_to_canon_le(g.magnitude());
            let x_le = biguint_to_canon_le(x.magnitude());
            let y_le = biguint_to_canon_le(y.magnitude());
            match encode_signed_bignum_triple(
                encode_sign_tag(&g),
                &g_le,
                encode_sign_tag(&x),
                &x_le,
                encode_sign_tag(&y),
                &y_le,
            ) {
                Ok(payload) => wire_ok(&payload),
                Err((code, msg)) => wire_err(code, msg),
            }
        }
        OP_SIGNED_MOD_INVERSE => {
            let lhs = match decode_signed(a_bytes) {
                Ok(v) => v,
                Err((code, msg)) => return wire_err(code, msg),
            };
            let modulus = match decode_signed(b_bytes) {
                Ok(v) => v,
                Err((code, msg)) => return wire_err(code, msg),
            };
            if modulus <= BigInt::one() {
                return wire_ok(&[0u8]);
            }
            let egcd = lhs.extended_gcd(&modulus);
            let (g, x) = if egcd.gcd.is_negative() {
                (-egcd.gcd, -egcd.x)
            } else {
                (egcd.gcd, egcd.x)
            };
            if g != BigInt::one() {
                return wire_ok(&[0u8]);
            }
            let mut inv = x % &modulus;
            if inv.is_negative() {
                inv += &modulus;
            }
            let inv_le = biguint_to_canon_le(inv.magnitude());
            let mut payload = Vec::with_capacity(1 + inv_le.len());
            payload.push(1u8);
            payload.extend_from_slice(&inv_le);
            wire_ok(&payload)
        }
        OP_SIGNED_DIV_REM_EUCLID => {
            let lhs = match decode_signed(a_bytes) {
                Ok(v) => v,
                Err((code, msg)) => return wire_err(code, msg),
            };
            let rhs = match decode_signed(b_bytes) {
                Ok(v) => v,
                Err((code, msg)) => return wire_err(code, msg),
            };
            if rhs.is_zero() {
                return wire_err(ERR_INVALID_INPUT, "division by zero");
            }
            let (mut q, mut r) = lhs.div_rem(&rhs);
            if r.is_negative() {
                if rhs.is_positive() {
                    q -= BigInt::one();
                    r += &rhs;
                } else {
                    q += BigInt::one();
                    r -= &rhs;
                }
            }
            let q_le = biguint_to_canon_le(q.magnitude());
            let r_le = biguint_to_canon_le(r.magnitude());
            match encode_signed_bignum_pair(encode_sign_tag(&q), &q_le, encode_sign_tag(&r), &r_le)
            {
                Ok(payload) => wire_ok(&payload),
                Err((code, msg)) => wire_err(code, msg),
            }
        }
        OP_SIGNED_DIV_REM_TRUNC => {
            let lhs = match decode_signed(a_bytes) {
                Ok(v) => v,
                Err((code, msg)) => return wire_err(code, msg),
            };
            let rhs = match decode_signed(b_bytes) {
                Ok(v) => v,
                Err((code, msg)) => return wire_err(code, msg),
            };
            if rhs.is_zero() {
                return wire_err(ERR_INVALID_INPUT, "division by zero");
            }
            let (q, r) = lhs.div_rem(&rhs);
            let q_le = biguint_to_canon_le(q.magnitude());
            let r_le = biguint_to_canon_le(r.magnitude());
            match encode_signed_bignum_pair(encode_sign_tag(&q), &q_le, encode_sign_tag(&r), &r_le)
            {
                Ok(payload) => wire_ok(&payload),
                Err((code, msg)) => wire_err(code, msg),
            }
        }
        OP_STRIP_TRAILING_TENS => {
            let mut val = BigUint::from_bytes_le(a_bytes);
            let mut stripped = 0u64;
            if !val.is_zero() {
                let ten = BigUint::from(10u32);
                let max_strip = if param < 0 { u64::MAX } else { param as u64 };
                while stripped < max_strip {
                    let (q, r) = val.div_rem(&ten);
                    if !r.is_zero() {
                        break;
                    }
                    val = q;
                    stripped += 1;
                }
            }
            let le = biguint_to_canon_le(&val);
            let mut payload = Vec::with_capacity(8 + le.len());
            payload.extend_from_slice(&stripped.to_be_bytes());
            payload.extend_from_slice(&le);
            wire_ok(&payload)
        }
        _ => wire_err(ERR_INVALID_INPUT, "unknown bignum operation"),
    }
}

/// Parses or formats an unsigned `BigUint` in an arbitrary radix (`2..=36`)
/// using Rust `num-bigint`.
///
/// - `op == 1` (`parse_radix`): parses `text` (ignoring `_` digit separators) in
///   radix `param` (`2..=36`), returning `[1, ..canon_le_bytes]`.
/// - `op == 2` (`format_radix`): formats `bytes` (LE `BigUint`) in radix `param`
///   (`2..=36`), returning `[1, ..ascii_utf8]`.
///
/// # Safety
/// `text` and `bytes` must each be null or a valid live Finch `String` / `[UInt8]` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_batteries_wire_read_and_alloc_u8_array
pub unsafe extern "C" fn rt_batt_bignum_str_op(
    op: i64,
    text: *const ObjHeader,
    bytes: *const ObjHeader,
    param: i64,
) -> *mut ObjHeader {
    let radix = match validate_bignum_radix(param) {
        Ok(r) => r,
        Err((code, msg)) => return wire_err(code, msg),
    };
    match op {
        STR_OP_PARSE_RADIX => {
            // SAFETY: Caller guarantees `text` is null or a live `BufferHeader`.
            // KANI: proof_batteries_wire_read_and_alloc_u8_array
            let raw = match unsafe { read_str_obj(text) } {
                Ok(s) => s,
                Err(_) => return wire_err(ERR_INVALID_INPUT, "invalid utf-8 in bignum string"),
            };
            let mut cleaned = Vec::with_capacity(raw.len());
            for &b in raw.as_bytes() {
                if b == b'_' {
                    continue;
                }
                if !b.is_ascii_alphanumeric() {
                    return wire_err(ERR_INVALID_INPUT, "invalid digit in bignum string");
                }
                cleaned.push(b);
            }
            if cleaned.is_empty() {
                return wire_err(ERR_INVALID_INPUT, "empty bignum digit sequence");
            }
            let Some(val) = BigUint::parse_bytes(&cleaned, radix) else {
                return wire_err(ERR_INVALID_INPUT, "digit out of range for radix");
            };
            wire_ok(&biguint_to_canon_le(&val))
        }
        STR_OP_FORMAT_RADIX => {
            // SAFETY: Caller guarantees `bytes` is null or a live `BufferHeader`.
            // KANI: proof_batteries_wire_read_and_alloc_u8_array
            let mag_bytes = unsafe { read_bytes_obj(bytes) };
            let val = BigUint::from_bytes_le(mag_bytes);
            let formatted = val.to_str_radix(radix);
            wire_ok(formatted.as_bytes())
        }
        _ => wire_err(ERR_INVALID_INPUT, "unknown bignum string operation"),
    }
}
