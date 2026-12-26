//! Render a validated Finch f-string field using borrowed UTF-8 and
//! primitive values. Neither the native ABI nor the interpreter heap enters
//! the rendering code.

#![forbid(unsafe_code)]

mod comparison;
#[cfg(any(kani, test))]
mod contracts;

pub use comparison::comparison;

use core::fmt::Write as _;
use finch_abi::formatting::FormatFlags;
use unicode_segmentation::UnicodeSegmentation;

/// One evaluated field, including the caller's output budget in bytes.
pub struct Field<'a> {
    flags: FormatFlags,
    fill: &'a str,
    width: usize,
    precision: Option<usize>,
    limit: usize,
}

impl<'a> Field<'a> {
    /// Decode the stable flag word. A precision of -1 means unspecified.
    pub fn new(flags: i64, fill: &'a str, width: i64, precision: i64) -> Option<Self> {
        if fill.is_empty() && width > 0 {
            return None;
        }
        Some(Self {
            limit: usize::MAX,
            flags: FormatFlags::decode(flags),
            fill,
            width: usize::try_from(width).ok()?,
            precision: if precision == -1 {
                None
            } else {
                Some(usize::try_from(precision).ok()?)
            },
        })
    }

    /// Bound formatting before allocating padding or a long fractional part.
    /// Text width counts graphemes, so the final byte size is checked too.
    pub fn with_byte_limit(mut self, limit: usize) -> Self {
        self.limit = limit;
        self
    }

    fn reserve(&self, size: usize) -> Option<String> {
        if size > self.limit {
            return None;
        }
        reserved(size)
    }

    fn pad(&self, prefix: &str, value: &str, len: usize, numeric: bool) -> Option<String> {
        let pad = self.width.saturating_sub(len.checked_add(prefix.len())?);
        let size = self
            .fill
            .len()
            .checked_mul(pad)?
            .checked_add(value.len())?
            .checked_add(prefix.len())?;
        let mut out = self.reserve(size)?;
        let alignment = match self.flags.align {
            0 if numeric && self.flags.zero => b'=',
            0 if numeric => b'>',
            0 => b'<',
            other => other,
        };
        let left = match alignment {
            b'>' => pad,
            b'^' => pad / 2,
            _ => 0,
        };
        let middle = if alignment == b'=' { pad } else { 0 };
        for _ in 0..left {
            out.push_str(self.fill);
        }
        out.push_str(prefix);
        for _ in 0..middle {
            out.push_str(self.fill);
        }
        out.push_str(value);
        for _ in 0..(pad - left - middle) {
            out.push_str(self.fill);
        }
        Some(out)
    }

    /// Quote when requested, trim to the requested grapheme count and align.
    pub fn text(&self, source: &str) -> Option<String> {
        // Bound bytes even if one grapheme contains thousands of combining marks.
        const LIMIT: usize = 256;
        if self.flags.diagnostic && source.len() > LIMIT {
            let mut out = self.reserve(LIMIT)?;
            let mut end = LIMIT - '…'.len_utf8();
            while !source.is_char_boundary(end) {
                end = end.checked_sub(1)?;
            }
            out.push_str(source.get(..end)?);
            out.push('…');
            return Some(out);
        }
        let quoted;
        let text = if self.flags.quote {
            quoted = debug_string(source, self.limit)?;
            quoted.as_str()
        } else {
            source
        };
        let mut end = 0;
        let mut count = 0;
        for grapheme in text
            .graphemes(true)
            .take(self.precision.unwrap_or(usize::MAX))
        {
            end += grapheme.len();
            count += 1;
        }
        self.pad("", text.get(..end)?, count, false)
    }

    /// The unsigned flag interprets all 64 bits of the signed ABI word.
    pub fn integer(&self, value: i64) -> Option<String> {
        let n = magnitude(value, self.flags.unsigned);
        let (prefix, digits) = match self.flags.kind {
            b'x' => ("0x", format!("{n:x}")),
            b'X' => ("0X", format!("{n:X}")),
            b'b' => ("0b", format!("{n:b}")),
            b'o' => ("0o", format!("{n:o}")),
            _ => {
                let (bytes, start) = unsigned_decimal(n);
                let digits = core::str::from_utf8(bytes.get(start..)?).ok()?;
                return self.number(value < 0 && !self.flags.unsigned, "", digits);
            }
        };
        self.number(value < 0 && !self.flags.unsigned, prefix, &digits)
    }

    /// Format the stored binary64 value, rounding ties to even.
    pub fn float(&self, value: f64) -> Option<String> {
        let kind = self.flags.kind;
        let precision = self.precision.unwrap_or(6);
        // General format strips trailing zeros. Its precision can exceed
        // the byte limit while the result still fits.
        if value.is_finite()
            && matches!(kind, b'f' | b'F' | b'e' | b'E' | b'%')
            && precision > self.limit
        {
            return None;
        }
        let magnitude = value.abs();
        let mut digits = if value.is_nan() {
            "nan".to_owned()
        } else if value.is_infinite() {
            "inf".to_owned()
        } else {
            match kind {
                b'f' | b'F' => fixed(magnitude, precision, false)?,
                b'e' | b'E' => scientific(magnitude, precision, false)?,
                b'g' | b'G' => scientific(magnitude, precision.saturating_sub(1), true)?,
                b'%' => fixed(magnitude, precision, true)?,
                _ => magnitude.to_string(),
            }
        };
        if kind.is_ascii_uppercase() {
            digits.make_ascii_uppercase();
        }
        if kind == b'%' {
            digits.try_reserve(1).ok()?;
            digits.push('%');
        }
        self.number(value.is_sign_negative() && !value.is_nan(), "", &digits)
    }

    fn number(&self, negative: bool, radix: &str, digits: &str) -> Option<String> {
        let mut prefix = String::new();
        if negative {
            prefix.push('-');
        } else if matches!(self.flags.sign, b'+' | b' ') {
            prefix.push(char::from(self.flags.sign));
        }
        if self.flags.alternate {
            prefix.push_str(radix);
        }
        if self.flags.group == 0
            || (radix.is_empty() && !digits.as_bytes().first().is_some_and(u8::is_ascii_digit))
        {
            return self.pad(&prefix, digits, digits.len(), true);
        }
        // Integer bases group the full magnitude. In a float, leave the
        // fraction, exponent and percent suffix outside the groups.
        let len = if radix.is_empty() {
            digits.bytes().take_while(u8::is_ascii_digit).count()
        } else {
            digits.len()
        };
        let group = if radix.is_empty() { 3 } else { 4 };
        let (integer, rest) = digits.split_at_checked(len)?;
        let minimum = if self.fill == "0"
            && (self.flags.align == b'=' || self.flags.zero && self.flags.align == 0)
        {
            self.width
                .saturating_sub(prefix.len())
                .saturating_sub(rest.len())
        } else {
            0
        };
        let (digit_count, bytes) = grouped_layout(len, minimum, group, rest.len())?;
        let mut grouped = self.reserve(bytes)?;
        let leading = digit_count - integer.len();
        let chars = core::iter::repeat_n('0', leading).chain(integer.chars());
        for (index, ch) in chars.enumerate() {
            if index > 0 && (digit_count - index).is_multiple_of(group) {
                grouped.push(char::from(self.flags.group));
            }
            grouped.push(ch);
        }
        grouped.push_str(rest);
        self.pad(&prefix, &grouped, grouped.len(), true)
    }
}

/// Absolute magnitude for an integer with the given ABI signedness.
pub const fn magnitude(value: i64, unsigned: bool) -> u64 {
    if unsigned {
        value as u64
    } else {
        value.unsigned_abs()
    }
}

/// All decimal magnitudes, including the 20 digits of UInt64.max, fit here.
pub fn unsigned_decimal(mut value: u64) -> ([u8; 20], usize) {
    let mut digits = [0; 20];
    let mut first = digits.len();
    for digit in digits.iter_mut().rev() {
        *digit = b'0' + (value % 10) as u8;
        first -= 1;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    (digits, first)
}

/// Count digits and separators, rejecting a zero group size or overflow.
#[cfg_attr(kani, kani::ensures(|out: &Option<usize>| contracts::exact_grouping(digits, group, *out)))]
pub fn grouped_len(digits: usize, group: usize) -> Option<usize> {
    digits.checked_add(digits.saturating_sub(1).checked_div(group)?)
}

// Grouped lengths jump over some widths. Find the fewest digits that
// reach the requested minimum, then budget for the ungrouped suffix.
fn grouped_layout(
    digits: usize,
    minimum: usize,
    group: usize,
    suffix: usize,
) -> Option<(usize, usize)> {
    let mut count = digits;
    if minimum > 0 {
        count = count.max(minimum - minimum / group.checked_add(1)?);
        if grouped_len(count, group)? < minimum {
            count = count.checked_add(1)?;
        }
    }
    let bytes = grouped_len(count, group)?.checked_add(suffix)?;
    Some((count, bytes))
}

fn reserved(size: usize) -> Option<String> {
    let mut out = String::new();
    out.try_reserve_exact(size).ok()?;
    Some(out)
}

fn debug_string(text: &str, limit: usize) -> Option<String> {
    let minimum = text.len().checked_add(2)?;
    if minimum > limit {
        return None;
    }
    let mut out = reserved(minimum)?;
    out.push('"');
    for ch in text.chars() {
        if out.len() >= limit {
            return None;
        }
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\0' => out.push_str("\\0"),
            c if c.is_control() => write!(&mut out, "\\u{{{:x}}}", u32::from(c)).ok()?,
            c => out.push(c),
        }
    }
    out.push('"');
    (out.len() <= limit).then_some(out)
}

// Every finite binary64 is a multiple of 2^-1074. Beyond 1074 fractional
// places the exact expansion only needs trailing zeros. Bound Rust's dynamic
// precision, and size-check any extra zeros separately.
const EXACT_DIGITS: usize = 1074;

fn zeros(out: &mut String, count: usize) -> Option<()> {
    out.try_reserve(count).ok()?;
    out.extend(core::iter::repeat_n('0', count));
    Some(())
}

fn fixed(value: f64, precision: usize, percent: bool) -> Option<String> {
    // Round the original binary value at p + 2 places, then shift the decimal
    // point exactly. Multiplying by 100 first would round a second time.
    let places = precision.checked_add(if percent { 2 } else { 0 })?;
    let p = places.min(EXACT_DIGITS);
    let mut text = format!("{value:.p$}");
    zeros(&mut text, places - p)?;
    if !percent {
        return Some(text);
    }
    let (whole, fraction) = text.split_once('.')?;
    let (shifted, remaining) = fraction.split_at_checked(2)?;
    let mut result = reserved(text.len())?;
    result.push_str(whole);
    result.push_str(shifted);
    let trim = result
        .bytes()
        .take_while(|b| *b == b'0')
        .count()
        .min(result.len().saturating_sub(1));
    result.drain(..trim);
    if !remaining.is_empty() {
        result.push('.');
        result.push_str(remaining);
    }
    Some(result)
}

fn scientific(value: f64, precision: usize, general: bool) -> Option<String> {
    let p = precision.min(EXACT_DIGITS);
    let text = format!("{value:.p$e}");
    let (mantissa, exponent) = text.split_once('e')?;
    let exp = exponent.parse::<i32>().ok()?;
    // Select the notation from the rounded exponent, including a carry
    // from the mantissa which changes a power of ten.
    if general && exp >= -4 && (exp < 0 || exp as usize <= precision) {
        let (lead, frac) = mantissa.split_once('.').unwrap_or((mantissa, ""));
        let digit_len = lead.len() + frac.len();
        let point = exp + 1;
        let mut value = if point <= 0 {
            let leading_zeros = point.unsigned_abs() as usize;
            let mut value = reserved(2 + leading_zeros + digit_len)?;
            value.push_str("0.");
            zeros(&mut value, leading_zeros)?;
            value.push_str(lead);
            value.push_str(frac);
            value
        } else {
            let split = point as usize;
            let mut value = reserved(digit_len + 1)?;
            if split <= lead.len() {
                let (whole, rest) = lead.split_at_checked(split)?;
                value.push_str(whole);
                if !rest.is_empty() || !frac.is_empty() {
                    value.push('.');
                    value.push_str(rest);
                    value.push_str(frac);
                }
            } else {
                let (whole_frac, rest) = frac.split_at_checked(split - lead.len())?;
                value.push_str(lead);
                value.push_str(whole_frac);
                if !rest.is_empty() {
                    value.push('.');
                    value.push_str(rest);
                }
            }
            value
        };
        trim_fraction(&mut value);
        return Some(value);
    }
    let mut out = mantissa.to_owned();
    if general {
        trim_fraction(&mut out);
    } else {
        zeros(&mut out, precision - p)?;
    }
    out.try_reserve(6).ok()?;
    write!(&mut out, "e{exp:+03}").ok()?;
    Some(out)
}

fn trim_fraction(text: &mut String) {
    if text.contains('.') {
        let end = text.trim_end_matches('0').trim_end_matches('.').len();
        text.truncate(end);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(kind: u8, precision: Option<usize>) -> Field<'static> {
        Field {
            flags: FormatFlags {
                kind,
                ..FormatFlags::default()
            },
            fill: " ",
            width: 0,
            limit: usize::MAX,
            precision,
        }
    }

    #[test]
    fn numeric_flags_preserve_magnitude_prefix_and_grouping() {
        let mut f = field(b'x', None);
        f.flags.alternate = true;
        f.flags.zero = true;
        f.fill = "0";
        f.width = 8;
        assert_eq!(f.integer(-42).as_deref(), Some("-0x0002a"));
        assert_eq!(f.integer(i64::MIN).as_deref(), Some("-0x8000000000000000"));
        f.flags.group = b'_';
        assert_eq!(f.integer(0xabcdef).as_deref(), Some("0xab_cdef"));
        f.flags.kind = b'd';
        f.flags.group = b',';
        f.flags.alternate = false;
        assert_eq!(f.integer(42).as_deref(), Some("0,000,042"));
        f.flags.unsigned = true;
        assert_eq!(f.integer(-1).as_deref(), Some("18,446,744,073,709,551,615"));
        for width in 0..40 {
            f.width = width;
            let text = f.integer(1).unwrap_or_default();
            assert!(
                text.len() >= width && text.len() <= width + 1,
                "{width} -> {text}"
            );
        }
    }

    #[test]
    fn float_rounding_and_exponent_boundaries() {
        for (v, kind, p, expected) in [
            (0.125, b'f', 2, "0.12"),
            (2.5, b'f', 0, "2"),
            (3.5, b'f', 0, "4"),
            (-0.0, b'f', 2, "-0.00"),
            (12.5, b'e', 2, "1.25e+01"),
            (1234.5, b'g', 3, "1.23e+03"),
            (999.9, b'G', 3, "1E+03"),
            (0.0001, b'g', 2, "0.0001"),
            (0.00001, b'g', 2, "1e-05"),
            (0.000099999, b'g', 2, "0.0001"),
            (0.875, b'%', 1, "87.5%"),
            (0.005, b'%', 0, "1%"),
            (0.0, b'%', 0, "0%"),
            (f64::INFINITY, b'f', 0, "inf"),
            (f64::NEG_INFINITY, b'G', 1, "-INF"),
            (f64::NAN, b'E', 2, "NAN"),
        ] {
            assert_eq!(
                field(kind, Some(p)).float(v).as_deref(),
                Some(expected),
                "{v}"
            );
        }
        let f = field(b'f', Some(1100));
        assert_eq!(f.float(0.25).map(|s| s.len()), Some(1102));
        let mut f = field(b'f', Some(2));
        f.width = 12;
        f.flags.group = b',';
        assert_eq!(f.float(1234.5).as_deref(), Some("    1,234.50"));
    }

    #[test]
    fn text_uses_graphemes_and_checked_sizes() {
        let mut f = field(b's', Some(2));
        f.width = 4;
        f.flags.align = b'>';
        assert_eq!(f.text("e\u{301}👩🏽‍💻!").as_deref(), Some("  e\u{301}👩🏽‍💻"));
        f.flags.align = b'^';
        f.fill = "👩🏽‍💻";
        assert_eq!(f.text("A").as_deref(), Some("👩🏽‍💻A👩🏽‍💻👩🏽‍💻"));
        f.width = usize::MAX;
        assert!(f.text("☃").is_none());
        assert!(Field::new(0, " ", -1, -1).is_none());
        assert!(Field::new(0, " ", 0, -2).is_none());
        assert_eq!(
            debug_string("\"\\\t\n\r\0\u{7f}", usize::MAX).as_deref(),
            Some("\"\\\"\\\\\\t\\n\\r\\0\\u{7f}\"")
        );
    }

    #[test]
    fn checked_limits_apply_to_bytes_and_expanded_escapes() {
        let mut f = field(b's', None).with_byte_limit(5);
        f.width = 2;
        f.fill = "🐦";
        assert_eq!(f.text("a").as_deref(), Some("a🐦"));
        assert!(f.text("é").is_none());
        f.flags.quote = true;
        assert!(f.text("\t\n").is_none());
        f.precision = Some(1);
        assert!(f.text("\t\n").is_none());
        assert!(Field::new(0, "", i64::MAX, -1).is_none());

        let mut f = field(b'd', None).with_byte_limit(12);
        f.width = usize::MAX;
        assert!(f.integer(42).is_none());
        f.flags.group = b',';
        f.flags.zero = true;
        f.fill = "0";
        assert!(f.integer(-42).is_none());

        for kind in [b'e', b'f', b'%'] {
            let f = field(kind, Some(usize::MAX)).with_byte_limit(1024);
            assert!(f.float(1.0).is_none());
            assert!(f.float(f64::INFINITY).is_some());
        }
        let general = field(b'g', Some(usize::MAX)).with_byte_limit(12);
        assert_eq!(general.float(1.5).as_deref(), Some("1.5"));
    }

    #[test]
    fn diagnostic_output_is_byte_bounded_and_keeps_valid_utf8() {
        let mut f = field(b's', None);
        f.flags.diagnostic = true;
        assert_eq!(f.text("unchanged").as_deref(), Some("unchanged"));
        assert_eq!(
            f.text(&"🐦".repeat(65)),
            Some(format!("{}…", "🐦".repeat(63)))
        );
    }
}
