//! Typed formatting operations pass their compile-time flags as one scalar.
//! The fill grapheme, width and precision use separate arguments. No native
//! Rust structure or runtime format string crosses the ABI.

/// A zero code means that no explicit spelling was present in the field.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct FormatFlags {
    pub kind: u8,
    pub align: u8,
    pub sign: u8,
    pub group: u8,
    pub alternate: bool,
    pub zero: bool,
    pub unsigned: bool,
    pub quote: bool,
    /// Limit an already rendered diagnostic operand before printing.
    pub diagnostic: bool,
}

impl FormatFlags {
    /// Pack ASCII flags explicitly so the integer has the same meaning on
    /// every target, independent of structure layout and endianness.
    pub const fn encode(self) -> i64 {
        i64::from_le_bytes([
            self.kind,
            self.align,
            self.sign,
            self.group,
            self.alternate as u8,
            self.zero as u8,
            self.unsigned as u8,
            (self.quote as u8) | ((self.diagnostic as u8) << 1),
        ])
    }

    pub const fn decode(word: i64) -> Self {
        let [kind, align, sign, group, alternate, zero, unsigned, quote] = word.to_le_bytes();
        Self {
            kind,
            align,
            sign,
            group,
            alternate: alternate != 0,
            zero: zero != 0,
            unsigned: unsigned != 0,
            quote: quote & 1 != 0,
            diagnostic: quote & 2 != 0,
        }
    }
}
