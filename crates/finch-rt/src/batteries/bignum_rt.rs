//! Arbitrary-precision integer operations. Magnitudes are normalized little-
//! endian bytes. Zero has an empty handle and sign 0. The other signs are
//! -1 and 1. The optional presence flag is independent of an empty handle.
//!
//! Fallible calls return 0 on success and a nonzero error code on failure.
//! The adapter initializes every out slot first. Validation precedes all
//! allocations of owned Finch results.

use crate::batteries::input::{Failed, Flag, NewBytes, NewText, Present, buffer_export};
use crate::batteries::wire::{
    ERR_INVALID_INPUT, alloc_u8_array, validate_bignum_pow_exp, validate_bignum_radix,
    validate_bignum_shift,
};
use crate::collections::string::string_from_str;
use finch_abi::ObjHeader;
use num_bigint::{BigInt, BigUint, Sign};
use num_integer::Integer;
use num_traits::{One, Signed, Zero};

type Handle = *mut ObjHeader;
type Text<'a> = Result<&'a str, core::str::Utf8Error>;

fn magnitude(value: &BigUint) -> Handle {
    if value.is_zero() {
        return core::ptr::null_mut();
    }
    alloc_u8_array(&value.to_bytes_le())
}

fn signed(sign: i64, bytes: &[u8]) -> Option<BigInt> {
    let mag = BigUint::from_bytes_le(bytes);
    match sign {
        -1 => Some(BigInt::from_biguint(Sign::Minus, mag)),
        0 if mag.is_zero() => Some(BigInt::zero()),
        1 => Some(BigInt::from_biguint(Sign::Plus, mag)),
        _ => None,
    }
}

fn write_signed(value: &BigInt, sign: &mut i64, bytes: &mut Handle) {
    *sign = match value.sign() {
        Sign::Minus => -1,
        Sign::NoSign => 0,
        Sign::Plus => 1,
    };
    *bytes = magnitude(value.magnitude());
}

buffer_export! {
    #[builtin("bignum", Allocate, labels(radix))]
    fn rt_bignum_parse_radix(text: text, radix: i64)
        out(result: NewBytes) -> Present => parse_radix, 0;
}

fn parse_radix(text: Text<'_>, radix: i64, result: &mut Handle) -> u8 {
    let (Ok(raw), Ok(radix)) = (text, validate_bignum_radix(radix)) else {
        return 0;
    };
    let mut digits = Vec::with_capacity(raw.len());
    for b in raw.bytes() {
        if b == b'_' {
            continue;
        }
        if !b.is_ascii_alphanumeric() {
            return 0;
        }
        digits.push(b);
    }
    let Some(value) = BigUint::parse_bytes(&digits, radix) else {
        return 0;
    };
    *result = magnitude(&value);
    1
}

buffer_export! {
    #[builtin("bignum", Allocate, labels(radix))]
    fn rt_bignum_format_radix(bytes: bytes, radix: i64) -> NewText => format_radix;
}

fn format_radix(bytes: &[u8], radix: i64) -> Handle {
    let Ok(radix) = validate_bignum_radix(radix) else {
        // The public wrapper validates its base and checks the non-empty
        // formatter postcondition. An invalid base never reaches num-bigint.
        return core::ptr::null_mut();
    };
    string_from_str(&BigUint::from_bytes_le(bytes).to_str_radix(radix)).cast()
}

buffer_export! {
    #[builtin("bignum", Allocate)]
    fn rt_bignum_add(a: bytes, b: bytes) -> NewBytes => add;
}

fn add(a: &[u8], b: &[u8]) -> Handle {
    magnitude(&(BigUint::from_bytes_le(a) + BigUint::from_bytes_le(b)))
}

buffer_export! {
    #[builtin("bignum", Allocate)]
    fn rt_bignum_checked_sub(a: bytes, b: bytes)
        out(diff: NewBytes) -> Present => checked_sub, 0;
}

fn checked_sub(a: &[u8], b: &[u8], diff: &mut Handle) -> u8 {
    let (lhs, rhs) = (BigUint::from_bytes_le(a), BigUint::from_bytes_le(b));
    if lhs < rhs {
        return 0;
    }
    *diff = magnitude(&(lhs - rhs));
    1
}

buffer_export! {
    #[builtin("bignum", Allocate)]
    fn rt_bignum_mul(a: bytes, b: bytes) -> NewBytes => mul;
}

fn mul(a: &[u8], b: &[u8]) -> Handle {
    magnitude(&(BigUint::from_bytes_le(a) * BigUint::from_bytes_le(b)))
}

buffer_export! {
    #[builtin("bignum", Allocate)]
    fn rt_bignum_div_rem(a: bytes, b: bytes)
        out(quotient: NewBytes, remainder: NewBytes) -> Failed => div_rem, ERR_INVALID_INPUT;
}

fn div_rem(a: &[u8], b: &[u8], quotient: &mut Handle, remainder: &mut Handle) -> u8 {
    let rhs = BigUint::from_bytes_le(b);
    if rhs.is_zero() {
        return ERR_INVALID_INPUT;
    }
    let (q, r) = BigUint::from_bytes_le(a).div_rem(&rhs);
    *quotient = magnitude(&q);
    *remainder = magnitude(&r);
    0
}

buffer_export! {
    #[builtin("bignum", Allocate)]
    fn rt_bignum_pow(a: bytes, exp: i64)
        out(result: NewBytes) -> Failed => pow, ERR_INVALID_INPUT;
}

fn pow(a: &[u8], exp: i64, result: &mut Handle) -> u8 {
    let exp = match validate_bignum_pow_exp(exp) {
        Ok(n) => n,
        Err((code, _)) => return code,
    };
    *result = magnitude(&BigUint::from_bytes_le(a).pow(exp));
    0
}

buffer_export! {
    #[builtin("bignum", Allocate)]
    fn rt_bignum_mod_pow(a: bytes, exp: bytes, modulus: bytes)
        out(result: NewBytes) -> Failed => mod_pow, ERR_INVALID_INPUT;
}

fn mod_pow(a: &[u8], exp: &[u8], modulus: &[u8], result: &mut Handle) -> u8 {
    let modulus = BigUint::from_bytes_le(modulus);
    if modulus.is_zero() {
        return ERR_INVALID_INPUT;
    }
    *result = magnitude(&BigUint::from_bytes_le(a).modpow(&BigUint::from_bytes_le(exp), &modulus));
    0
}

buffer_export! {
    #[builtin("bignum", Allocate)]
    fn rt_bignum_gcd(a: bytes, b: bytes) -> NewBytes => gcd;
}

fn gcd(a: &[u8], b: &[u8]) -> Handle {
    magnitude(&BigUint::from_bytes_le(a).gcd(&BigUint::from_bytes_le(b)))
}

buffer_export! {
    #[builtin("bignum", Allocate)]
    fn rt_bignum_lcm(a: bytes, b: bytes) -> NewBytes => lcm;
}

fn lcm(a: &[u8], b: &[u8]) -> Handle {
    let (lhs, rhs) = (BigUint::from_bytes_le(a), BigUint::from_bytes_le(b));
    if lhs.is_zero() || rhs.is_zero() {
        return core::ptr::null_mut();
    }
    magnitude(&lhs.lcm(&rhs))
}

buffer_export! {
    #[builtin("bignum", Allocate)]
    fn rt_bignum_shl(a: bytes, bits: i64)
        out(result: NewBytes) -> Failed => shl, ERR_INVALID_INPUT;
}

fn shl(a: &[u8], bits: i64, result: &mut Handle) -> u8 {
    let bits = match validate_bignum_shift(bits) {
        Ok(n) => n,
        Err((code, _)) => return code,
    };
    *result = magnitude(&(BigUint::from_bytes_le(a) << bits));
    0
}

buffer_export! {
    #[builtin("bignum", Allocate)]
    fn rt_bignum_shr(a: bytes, bits: i64)
        out(result: NewBytes) -> Failed => shr, ERR_INVALID_INPUT;
}

fn shr(a: &[u8], bits: i64, result: &mut Handle) -> u8 {
    let bits = match validate_bignum_shift(bits) {
        Ok(n) => n,
        Err((code, _)) => return code,
    };
    *result = magnitude(&(BigUint::from_bytes_le(a) >> bits));
    0
}

buffer_export! {
    #[builtin("bignum", Allocate)]
    fn rt_bignum_cmp(a: bytes, b: bytes) -> i64 => cmp;
}

fn cmp(a: &[u8], b: &[u8]) -> i64 {
    BigUint::from_bytes_le(a).cmp(&BigUint::from_bytes_le(b)) as i64
}

buffer_export! {
    #[builtin("bignum", Allocate)]
    fn rt_bignum_bit_len(a: bytes) -> i64 => bit_len;
}

fn bit_len(a: &[u8]) -> i64 {
    BigUint::from_bytes_le(a).bits() as i64
}

buffer_export! {
    #[builtin("bignum", Allocate)]
    fn rt_bignum_test_bit(a: bytes, index: i64) -> Flag => test_bit;
}

fn test_bit(a: &[u8], index: i64) -> u8 {
    u8::from(index >= 0 && BigUint::from_bytes_le(a).bit(index as u64))
}

buffer_export! {
    #[builtin("bignum", Allocate)]
    fn rt_bignum_signed_extended_gcd(a_sign: i64, a: bytes, b_sign: i64, b: bytes)
        out(gs: i64, g: NewBytes; xs: i64, x: NewBytes; ys: i64, y: NewBytes)
        -> () => extended_gcd, Default::default();
}

#[allow(clippy::too_many_arguments)]
fn extended_gcd(
    a_sign: i64,
    a: &[u8],
    b_sign: i64,
    b: &[u8],
    gs: &mut i64,
    g: &mut Handle,
    xs: &mut i64,
    x: &mut Handle,
    ys: &mut i64,
    y: &mut Handle,
) {
    let (Some(a), Some(b)) = (signed(a_sign, a), signed(b_sign, b)) else {
        return;
    };
    let egcd = a.extended_gcd(&b);
    let (divisor, u, v) = if egcd.gcd.is_negative() {
        (-egcd.gcd, -egcd.x, -egcd.y)
    } else {
        (egcd.gcd, egcd.x, egcd.y)
    };
    write_signed(&divisor, gs, g);
    write_signed(&u, xs, x);
    write_signed(&v, ys, y);
}

buffer_export! {
    #[builtin("bignum", Allocate)]
    fn rt_bignum_signed_mod_inverse(a_sign: i64, a: bytes, m_sign: i64, m: bytes)
        out(present: Present, sign: i64, result: NewBytes) -> Failed => mod_inverse, ERR_INVALID_INPUT;
}

fn mod_inverse(
    a_sign: i64,
    a: &[u8],
    m_sign: i64,
    m: &[u8],
    present: &mut u8,
    sign: &mut i64,
    result: &mut Handle,
) -> u8 {
    let (Some(a), Some(modulus)) = (signed(a_sign, a), signed(m_sign, m)) else {
        return ERR_INVALID_INPUT;
    };
    if modulus <= BigInt::one() {
        return ERR_INVALID_INPUT;
    }
    if let Some(inverse) = a.modinv(&modulus) {
        *present = 1;
        write_signed(&inverse, sign, result);
    }
    0
}

fn division_inputs(a_sign: i64, a: &[u8], b_sign: i64, b: &[u8]) -> Option<(BigInt, BigInt)> {
    let rhs = signed(b_sign, b)?;
    if rhs.is_zero() {
        return None;
    }
    Some((signed(a_sign, a)?, rhs))
}

buffer_export! {
    #[builtin("bignum", Allocate)]
    fn rt_bignum_signed_div_rem_euclid(a_sign: i64, a: bytes, b_sign: i64, b: bytes)
        out(qs: i64, q: NewBytes; rs: i64, r: NewBytes) -> Failed => div_rem_euclid, ERR_INVALID_INPUT;
}

#[allow(clippy::too_many_arguments)]
fn div_rem_euclid(
    a_sign: i64,
    a: &[u8],
    b_sign: i64,
    b: &[u8],
    qs: &mut i64,
    q: &mut Handle,
    rs: &mut i64,
    r: &mut Handle,
) -> u8 {
    let Some((lhs, rhs)) = division_inputs(a_sign, a, b_sign, b) else {
        return ERR_INVALID_INPUT;
    };
    let (mut quotient, mut remainder) = lhs.div_rem(&rhs);
    if remainder.is_negative() {
        quotient -= rhs.signum();
        remainder += rhs.abs();
    }
    write_signed(&quotient, qs, q);
    write_signed(&remainder, rs, r);
    0
}

buffer_export! {
    #[builtin("bignum", Allocate)]
    fn rt_bignum_signed_div_rem_trunc(a_sign: i64, a: bytes, b_sign: i64, b: bytes)
        out(qs: i64, q: NewBytes; rs: i64, r: NewBytes) -> Failed => div_rem_trunc, ERR_INVALID_INPUT;
}

#[allow(clippy::too_many_arguments)]
fn div_rem_trunc(
    a_sign: i64,
    a: &[u8],
    b_sign: i64,
    b: &[u8],
    qs: &mut i64,
    q: &mut Handle,
    rs: &mut i64,
    r: &mut Handle,
) -> u8 {
    let Some((lhs, rhs)) = division_inputs(a_sign, a, b_sign, b) else {
        return ERR_INVALID_INPUT;
    };
    let (quotient, remainder) = lhs.div_rem(&rhs);
    write_signed(&quotient, qs, q);
    write_signed(&remainder, rs, r);
    0
}

buffer_export! {
    #[builtin("bignum", Allocate, labels(limit))]
    fn rt_bignum_strip_trailing_tens(a: bytes, limited: present, limit: i64)
        out(result: NewBytes, count: i64) -> () => strip_trailing_tens, Default::default();
}

fn strip_trailing_tens(a: &[u8], limited: u8, limit: i64, result: &mut Handle, count: &mut i64) {
    let mut value = BigUint::from_bytes_le(a);
    let ten = BigUint::from(10u8);
    while !value.is_zero() && (limited == 0 || *count < limit) {
        let (q, remainder) = value.div_rem(&ten);
        if !remainder.is_zero() {
            break;
        }
        value = q;
        *count += 1;
    }
    *result = magnitude(&value);
}
