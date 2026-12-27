//! Unaligned, bounds-checked word operations. Inputs are borrowed for the
//! duration of the call. Append and replace each allocate one new array.
use super::input::{NewBytes, Present, buffer_export};
use super::wire::{alloc_u8_array_from_parts, alloc_u8_array_parts};
use finch_abi::ObjHeader;

type Handle = *mut ObjHeader;

/// Rust's finite conversions perform IEEE rounding, including subnormals.
/// Map NaNs in integer registers so a signaling bit or payload cannot be
/// changed by a platform's floating-point conversion instruction.
#[builtin("endian", Pure)]
#[unsafe(no_mangle)]
pub extern "C" fn rt_endian_widen_f32(word: u64) -> f64 {
    let bits = word as u32;
    let fraction = bits & 0x007F_FFFF;
    if bits & 0x7F80_0000 == 0x7F80_0000 && fraction != 0 {
        let sign = u64::from(bits >> 31) << 63;
        return f64::from_bits(sign | 0x7FF0_0000_0000_0000 | (u64::from(fraction) << 29));
    }
    f64::from(f32::from_bits(bits))
}

/// Retain the leading 23 payload bits. If all the set bits were discarded,
/// retain a one in the low bit so the result remains a NaN.
#[builtin("endian", Pure)]
#[unsafe(no_mangle)]
pub extern "C" fn rt_endian_narrow_f32(value: f64) -> u64 {
    let bits = value.to_bits();
    let fraction = bits & 0x000F_FFFF_FFFF_FFFF;
    if bits & 0x7FF0_0000_0000_0000 == 0x7FF0_0000_0000_0000 && fraction != 0 {
        let sign = (bits >> 63) << 31;
        return sign | 0x7F80_0000 | (fraction >> 29).max(1);
    }
    u64::from((value as f32).to_bits())
}

/// A checked slice avoids misaligned pointer loads and offset + width overflow.
pub(crate) fn word_at<const N: usize>(bytes: &[u8], offset: i64) -> Option<[u8; N]> {
    let start = usize::try_from(offset).ok()?;
    bytes.get(start..)?.first_chunk().copied()
}

/// A fixed-width replacement preserves the length of the original frame.
/// Validate the entire range before allocating or publishing a result.
pub(crate) fn replacement_parts<'a>(
    bytes: &'a [u8],
    offset: i64,
    word: &'a [u8],
) -> Option<[&'a [u8]; 3]> {
    let start = usize::try_from(offset).ok()?;
    let (prefix, rest) = bytes.split_at_checked(start)?;
    let suffix = rest.get(word.len()..)?;
    Some([prefix, word, suffix])
}

// Each width has its own typed entry points. Finch has already checked
// that the incoming UInt fits the word. Only the ABI carrier is wider.
buffer_export! {
    #[builtin("endian", Pure, labels(at, little))]
    fn rt_endian_read_u16(data: bytes, at: i64, little: flag)
        out(value: u64) -> Present => u16::read, 0;
}
buffer_export! {
    #[builtin("endian", Allocate, labels(little))]
    fn rt_endian_append_u16(data: bytes, value: u64, little: flag) -> NewBytes => u16::append;
}
buffer_export! {
    #[builtin("endian", Allocate, labels(at, little))]
    fn rt_endian_write_u16(data: bytes, at: i64, value: u64, little: flag)
        out(changed: NewBytes) -> Present => u16::write, 0;
}

buffer_export! {
    #[builtin("endian", Pure, labels(at, little))]
    fn rt_endian_read_u32(data: bytes, at: i64, little: flag)
        out(value: u64) -> Present => u32::read, 0;
}
buffer_export! {
    #[builtin("endian", Allocate, labels(little))]
    fn rt_endian_append_u32(data: bytes, value: u64, little: flag) -> NewBytes => u32::append;
}
buffer_export! {
    #[builtin("endian", Allocate, labels(at, little))]
    fn rt_endian_write_u32(data: bytes, at: i64, value: u64, little: flag)
        out(changed: NewBytes) -> Present => u32::write, 0;
}

buffer_export! {
    #[builtin("endian", Pure, labels(at, little))]
    fn rt_endian_read_u64(data: bytes, at: i64, little: flag)
        out(value: u64) -> Present => u64::read, 0;
}
buffer_export! {
    #[builtin("endian", Allocate, labels(little))]
    fn rt_endian_append_u64(data: bytes, value: u64, little: flag) -> NewBytes => u64::append;
}
buffer_export! {
    #[builtin("endian", Allocate, labels(at, little))]
    fn rt_endian_write_u64(data: bytes, at: i64, value: u64, little: flag)
        out(changed: NewBytes) -> Present => u64::write, 0;
}

macro_rules! word {
    ($ty:ident) => {
        impl Word for $ty {
            type Bytes = [u8; size_of::<Self>()];

            fn read(data: &[u8], offset: i64, little: u8, value: &mut u64) -> u8 {
                let Some(bytes) = word_at(data, offset) else {
                    return 0;
                };
                let word = if little != 0 {
                    Self::from_le_bytes(bytes)
                } else {
                    Self::from_be_bytes(bytes)
                };
                *value = u64::from(word);
                1
            }
            fn encode(value: u64, little: u8) -> Self::Bytes {
                let word = value as Self;
                if little != 0 {
                    word.to_le_bytes()
                } else {
                    word.to_be_bytes()
                }
            }
        }
    };
}

pub(crate) trait Word {
    type Bytes: AsRef<[u8]>;
    fn read(data: &[u8], offset: i64, little: u8, value: &mut u64) -> u8;
    fn encode(value: u64, little: u8) -> Self::Bytes;

    fn append(data: &[u8], value: u64, little: u8) -> Handle {
        alloc_u8_array_from_parts(data, Self::encode(value, little).as_ref())
    }
    fn write(data: &[u8], offset: i64, value: u64, little: u8, out: &mut Handle) -> u8 {
        let encoded = Self::encode(value, little);
        let Some(parts) = replacement_parts(data, offset, encoded.as_ref()) else {
            return 0;
        };
        *out = alloc_u8_array_parts(parts);
        1
    }
}

word!(u16);
word!(u32);
word!(u64);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arc::header::rt_rc_dec;
    use crate::batteries::input::Input;
    use crate::batteries::wire::alloc_u8_array;
    use std::ptr;

    #[test]
    fn miri_odd_word_offsets_and_shared_frames() {
        let frame = [9, 1, 2, 3, 4, 5, 6, 7, 8, 10];
        let data = alloc_u8_array(&frame).cast_const();
        let mut word = 0;
        let mut out = ptr::null_mut();
        // SAFETY: All input handles stay live and immutable through their last
        // borrow. Output slots do not overlap. Every owned handle is released once.
        unsafe {
            assert_eq!(rt_endian_read_u16(data, 1, 1, &mut word), 1);
            assert_eq!(word, 0x0201);
            assert_eq!(rt_endian_read_u32(data, 1, 0, &mut word), 1);
            assert_eq!(word, 0x0102_0304);
            assert_eq!(rt_endian_read_u64(data, 1, 1, &mut word), 1);
            assert_eq!(word, 0x0807_0605_0403_0201);
            for at in [i64::MIN, -1, 3, i64::MAX] {
                assert_eq!(rt_endian_read_u64(data, at, 0, &mut word), 0);
                assert_eq!(word, 0);
                assert_eq!(rt_endian_write_u64(data, at, u64::MAX, 0, &mut out), 0);
                assert!(out.is_null());
            }
            assert_eq!(rt_endian_write_u64(data, 1, 0, 0, ptr::null_mut()), 0);
            assert_eq!(rt_endian_write_u64(data, 1, u64::MAX, 0, &mut out), 1);
            assert_eq!(
                Input::from_slot(&out.cast_const()).bytes(),
                &[9, 255, 255, 255, 255, 255, 255, 255, 255, 10]
            );
            rt_rc_dec(out);
            assert_eq!(rt_endian_write_u32(data, 6, 0x0102_0304, 1, &mut out), 1);
            assert_eq!(
                &Input::from_slot(&out.cast_const()).bytes()[6..],
                &[4, 3, 2, 1]
            );
            rt_rc_dec(out);
            assert_eq!(rt_endian_write_u16(data, 0, 0x8000, 0, &mut out), 1);
            assert_eq!(&Input::from_slot(&out.cast_const()).bytes()[..2], &[128, 0]);
            rt_rc_dec(out);
            for appended in [
                rt_endian_append_u16(ptr::null(), 0x1234, 0),
                rt_endian_append_u32(ptr::null(), 0x3412, 1),
                rt_endian_append_u64(ptr::null(), 0x1234_0000_0000_0000, 0),
            ] {
                assert_eq!(
                    &Input::from_slot(&appended.cast_const()).bytes()[..2],
                    &[0x12, 0x34]
                );
                rt_rc_dec(appended);
            }
            assert_eq!(Input::from_slot(&data).bytes(), frame);
            rt_rc_dec(data.cast_mut());
        }
    }

    #[test]
    fn rounding_at_subnormal_overflow_and_nan_boundaries() {
        for (word, expected) in [
            (0, 0),
            (1 << 63, 0x8000_0000),
            (0x3690_0000_0000_0000, 0), // Halfway to the smallest subnormal.
            (0x3690_0000_0000_0001, 1),
            (0x47EF_FFFF_EFFF_FFFF, 0x7F7F_FFFF),
            (0x47EF_FFFF_F000_0000, 0x7F80_0000),
            (0x7FF0_0000_0000_0001, 0x7F80_0001),
            (0xFFF8_0000_0000_0000, 0xFFC0_0000),
        ] {
            assert_eq!(
                rt_endian_narrow_f32(f64::from_bits(word)),
                expected,
                "{word:X}"
            );
        }
    }

    #[test]
    #[cfg(not(miri))]
    fn every_binary32_exponent_round_trips_with_signed_payloads() {
        for sign in [0, 1 << 31] {
            for exponent in 0..=255 {
                for mantissa in [0, 1, 2, 0x003F_FFFF, 0x0040_0000, 0x007F_FFFF] {
                    let bits = sign | (exponent << 23) | mantissa;
                    let value = rt_endian_widen_f32(bits);
                    assert_eq!(rt_endian_narrow_f32(value), bits);
                    if exponent == 255 && mantissa != 0 {
                        assert_eq!(value.to_bits() & 0x000F_FFFF_FFFF_FFFF, mantissa << 29);
                    } else {
                        assert_eq!(
                            value.to_bits(),
                            f64::from(f32::from_bits(bits as u32)).to_bits()
                        );
                    }
                }
            }
        }
    }
}
