//! JSON and Tiny use the same quoted strings and Unicode escapes.

use super::{ParseErr, Parser, Span};

/// An escape has exactly four digits. `from_str_radix` alone also accepts
/// a leading plus sign, which is outside both string grammars.
pub(crate) fn hex_quad(s: &str) -> Option<u16> {
    if s.len() != 4 || s.starts_with('+') {
        return None;
    }
    u16::from_str_radix(s, 16).ok()
}

impl Parser<'_> {
    pub(super) fn parse_string(&mut self) -> Result<Span, ParseErr> {
        if self.peek() != Some(b'"') {
            return Err(ParseErr::Syntax(format!(
                "expected '\"' at offset {}",
                self.pos
            )));
        }
        self.pos += 1;
        let start = self.tree.text.len();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            match b {
                b'"' => {
                    self.pos += 1;
                    let len = self.tree.text.len() - start;
                    return Ok(Span { start, len });
                }
                b'\\' => {
                    self.pos += 1;
                    let Some(&esc) = self.bytes.get(self.pos) else {
                        return Err(ParseErr::Syntax("unterminated escape sequence".to_owned()));
                    };
                    self.pos += 1;
                    match esc {
                        b'"' => self.tree.text.push('"'),
                        b'\\' => self.tree.text.push('\\'),
                        b'/' => self.tree.text.push('/'),
                        b'b' => self.tree.text.push('\u{08}'),
                        b'f' => self.tree.text.push('\u{0C}'),
                        b'n' => self.tree.text.push('\n'),
                        b'r' => self.tree.text.push('\r'),
                        b't' => self.tree.text.push('\t'),
                        b'u' => {
                            let code = self.parse_hex4()?;
                            if (0xD800..=0xDBFF).contains(&code) {
                                // High surrogate must be followed by \uXXXX low surrogate.
                                if self.bytes.get(self.pos..self.pos + 2) != Some(b"\\u") {
                                    return Err(ParseErr::Syntax(
                                        "unpaired UTF-16 high surrogate".to_owned(),
                                    ));
                                }
                                self.pos += 2;
                                let low = self.parse_hex4()?;
                                if !(0xDC00..=0xDFFF).contains(&low) {
                                    return Err(ParseErr::Syntax(
                                        "invalid UTF-16 low surrogate".to_owned(),
                                    ));
                                }
                                let combined = 0x10000
                                    + ((u32::from(code) - 0xD800) << 10)
                                    + (u32::from(low) - 0xDC00);
                                let ch = char::from_u32(combined).ok_or_else(|| {
                                    ParseErr::Syntax("invalid unicode scalar".to_owned())
                                })?;
                                self.tree.text.push(ch);
                            } else if (0xDC00..=0xDFFF).contains(&code) {
                                return Err(ParseErr::Syntax(
                                    "unexpected UTF-16 low surrogate".to_owned(),
                                ));
                            } else {
                                let ch = char::from_u32(u32::from(code)).ok_or_else(|| {
                                    ParseErr::Syntax("invalid unicode scalar".to_owned())
                                })?;
                                self.tree.text.push(ch);
                            }
                        }
                        _ => {
                            return Err(ParseErr::Syntax(format!(
                                "invalid string escape '\\{}'",
                                esc as char
                            )));
                        }
                    }
                }
                0x00..=0x1F => {
                    return Err(ParseErr::Syntax(
                        "unescaped control character in JSON string".to_owned(),
                    ));
                }
                _ => {
                    // Copy one ordinary run. Validating the entire remaining
                    // document for each scalar makes long strings quadratic.
                    let from = self.pos;
                    while let Some(b) = self.peek() {
                        if matches!(b, b'"' | b'\\' | 0..=0x1f) {
                            break;
                        }
                        self.pos += 1;
                    }
                    let chunk = std::str::from_utf8(&self.bytes[from..self.pos])
                        .map_err(|_| ParseErr::Syntax("invalid UTF-8 in JSON string".to_owned()))?;
                    self.tree.text.push_str(chunk);
                }
            }
        }
        Err(ParseErr::Syntax("unterminated JSON string".to_owned()))
    }

    fn parse_hex4(&mut self) -> Result<u16, ParseErr> {
        let Some(slice) = self.bytes.get(self.pos..self.pos + 4) else {
            return Err(ParseErr::Syntax("truncated \\uXXXX escape".to_owned()));
        };
        let s = std::str::from_utf8(slice)
            .map_err(|_| ParseErr::Syntax("invalid \\uXXXX escape".to_owned()))?;
        let v = hex_quad(s).ok_or_else(|| ParseErr::Syntax(format!("invalid hex in \\u{s}")))?;
        self.pos += 4;
        Ok(v)
    }
}
