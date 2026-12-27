//! Hexadecimal text, for `stdlib/encoding/hex.finch`.

use super::input::{NewBytes, NewText, buffer_export};
use super::wire::alloc_u8_array;
use crate::collections::string::string_from_str;
use finch_abi::ObjHeader;

type Handle = *mut ObjHeader;

/// The value of each digit, or a number above 15 for any other byte.
const VALUES: [u8; 256] = {
    let mut table = [0xff; 256];
    let mut value = 0;
    while value < 16 {
        table[LOWER[value] as usize] = value as u8;
        table[UPPER[value] as usize] = value as u8;
        value += 1;
    }
    table
};
const LOWER: &[u8; 16] = b"0123456789abcdef";
const UPPER: &[u8; 16] = b"0123456789ABCDEF";

fn encode(raw: &[u8], upper: bool) -> String {
    let digits = if upper { UPPER } else { LOWER };
    raw.iter()
        .flat_map(|byte| [byte >> 4, byte & 15])
        .map(|digit| char::from(digits[usize::from(digit)]))
        .collect()
}

/// The bytes, or the offset of the first byte that is no digit. A last digit
/// without a partner is left out.
fn decode(text: &[u8]) -> Result<Vec<u8>, usize> {
    let mut wrong = 0;
    let pairs = text.as_chunks::<2>().0;
    let bytes = pairs
        .iter()
        .map(|&[high, low]| {
            let (high, low) = (VALUES[usize::from(high)], VALUES[usize::from(low)]);
            wrong |= high | low;
            high << 4 | low & 15
        })
        .collect();
    if wrong < 16 {
        return Ok(bytes);
    }
    let is_wrong = |byte: &u8| VALUES[usize::from(*byte)] > 15;
    Err(text.iter().position(is_wrong).unwrap_or_default())
}

fn hex_encode(raw: &[u8], upper: u8) -> Handle {
    string_from_str(&encode(raw, upper != 0)).cast()
}

fn hex_decode(text: &[u8], bytes: &mut Handle, wrong: &mut i64) {
    *wrong = -1;
    match decode(text) {
        Ok(decoded) => *bytes = alloc_u8_array(&decoded),
        Err(offset) => *wrong = offset as i64,
    }
}

buffer_export! {
    #[builtin("encoding", Allocate)]
    fn rt_hex_encode(raw: bytes, upper: flag) -> NewText => hex_encode;
}
buffer_export! {
    #[builtin("encoding", Allocate)]
    fn rt_hex_decode(text: text_bytes)
        out(bytes: NewBytes, wrong: i64) -> () => hex_decode, Default::default();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_byte_survives_and_the_first_wrong_digit_is_found() {
        let all: Vec<u8> = (0..=255).collect();
        for upper in [false, true] {
            let text = encode(&all, upper);
            assert_eq!(text.len(), 512);
            assert_eq!(decode(text.as_bytes()), Ok(all.clone()));
        }
        assert_eq!(encode(&[0x0f, 0xa0], true), "0FA0");
        for byte in 0..=255_u8 {
            for at in 0..4 {
                let mut text = *b"00aF";
                text[at] = byte;
                let is_digit = byte.is_ascii_hexdigit();
                assert_eq!(
                    decode(&text).err(),
                    (!is_digit).then_some(at),
                    "{byte} at {at}"
                );
            }
        }
        assert_eq!(decode(b"z0y0"), Err(0));
        assert_eq!(decode(b""), Ok(vec![]));
    }
}
