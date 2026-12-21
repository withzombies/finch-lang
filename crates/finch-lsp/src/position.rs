//! Exact UTF-8 byte offset <-> LSP UTF-16 `(line, character)` conversion and
//! `file://` URI <-> filesystem path helpers.

use std::path::{Path, PathBuf};

use finch_diagnostics::{BytePos, SourceFile, Span};

use crate::protocol::{Position, Range};

/// Converts a UTF-8 byte offset in `file` to an LSP 0-based UTF-16 [`Position`].
///
/// Out-of-bounds offsets are clamped to EOF; mid-character byte offsets clamp
/// cleanly to the enclosing character's UTF-16 start column.
pub fn byte_pos_to_utf16(file: &SourceFile, pos: BytePos) -> Position {
    let src = file.source();
    let clamped = pos.to_usize().min(src.len());
    let line_idx = file.line_index(BytePos(clamped as u32));
    let Some(line_range) = file.line_range(line_idx) else {
        return Position::new(line_idx as u32, 0);
    };
    let line_start = line_range.start;
    let line_end = line_range.end;
    let rel = clamped
        .saturating_sub(line_start)
        .min(line_end.saturating_sub(line_start));

    let Some(line_text) = src.get(line_start..line_end) else {
        return Position::new(line_idx as u32, 0);
    };

    let mut utf16_col: u32 = 0;
    for (byte_idx, ch) in line_text.char_indices() {
        if byte_idx >= rel {
            break;
        }
        // Only count characters whose full UTF-8 span fits at or before `rel`
        // (so mid-character offsets land on the enclosing character's start).
        if byte_idx + ch.len_utf8() > rel {
            break;
        }
        utf16_col = utf16_col.saturating_add(ch.len_utf16() as u32);
    }

    Position::new(line_idx as u32, utf16_col)
}

/// Converts a [`Span`] in `file` to an LSP UTF-16 [`Range`].
pub fn span_to_range(file: &SourceFile, span: Span) -> Range {
    let start = byte_pos_to_utf16(file, span.start);
    let end = byte_pos_to_utf16(file, span.end);
    if end < start {
        Range::new(start, start)
    } else {
        Range::new(start, end)
    }
}

/// Converts an LSP 0-based UTF-16 [`Position`] in `file` to a UTF-8 [`BytePos`].
///
/// Out-of-bounds lines clamp to EOF; out-of-bounds columns clamp to end-of-line;
/// positions pointing at the second half of a UTF-16 surrogate pair clamp to
/// the character start cleanly.
pub fn utf16_to_byte_pos(file: &SourceFile, pos: Position) -> BytePos {
    let line_idx = pos.line as usize;
    if line_idx >= file.line_count() {
        return BytePos::new(file.byte_len());
    }
    let Some(line_range) = file.line_range(line_idx) else {
        return BytePos::new(file.byte_len());
    };
    let Some(line_text) = file.source().get(line_range.clone()) else {
        return BytePos::new(file.byte_len());
    };

    let offset = line_byte_offset(line_text, pos.character);
    BytePos::new((line_range.start + offset) as u32)
}

/// Advance by one complete scalar, or stop at its first byte if the
/// requested UTF-16 column falls inside the scalar's encoding.
#[inline]
#[cfg_attr(kani, kani::ensures(|next: &Option<usize>| *next == remaining.checked_sub(if ch as u32 > 0xffff { 2 } else { 1 })))]
pub(crate) fn after_scalar(remaining: usize, ch: char) -> Option<usize> {
    remaining.checked_sub(ch.len_utf16())
}

/// Both incremental edits and diagnostics use the start of a split surrogate
/// pair. Subtract from the requested column to avoid overflowing a counter on
/// long lines. A column beyond the final scalar selects the end of the line.
pub(crate) fn line_byte_offset(line: &str, column: u32) -> usize {
    let mut remaining = column as usize;
    for (offset, ch) in line.char_indices() {
        let Some(next) = after_scalar(remaining, ch) else {
            return offset;
        };
        remaining = next;
    }
    line.len()
}

/// Converts an LSP UTF-16 [`Position`] directly against a raw `&str` buffer
/// (used when applying incremental `didChange` edits before building a `SourceFile`).
pub fn utf16_pos_to_byte_offset_str(text: &str, pos: Position) -> usize {
    let target_line = pos.line as usize;
    let mut current_line = 0usize;
    let mut line_start = 0usize;

    if target_line > 0 {
        for (idx, b) in text.bytes().enumerate() {
            if b == b'\n' {
                current_line += 1;
                line_start = idx + 1;
                if current_line == target_line {
                    break;
                }
            }
        }
        if current_line < target_line {
            return text.len();
        }
    }

    let rest = text.get(line_start..).unwrap_or("");
    let line_len = match rest.find('\n') {
        Some(nl_idx) => {
            if nl_idx > 0 && rest.as_bytes().get(nl_idx - 1) == Some(&b'\r') {
                nl_idx - 1
            } else {
                nl_idx
            }
        }
        None => rest.len(),
    };
    let line_str = rest.get(..line_len).unwrap_or("");

    line_start + line_byte_offset(line_str, pos.character)
}

/// Applies an incremental LSP [`Range`] text replacement to `buf` without panicking.
pub fn apply_range_edit(buf: &mut String, range: Range, replacement: &str) {
    let start = utf16_pos_to_byte_offset_str(buf, range.start);
    let end = utf16_pos_to_byte_offset_str(buf, range.end).max(start);
    if buf.is_char_boundary(start) && buf.is_char_boundary(end) && end <= buf.len() {
        buf.replace_range(start..end, replacement);
    }
}

/// Converts a `file:` URI into a local [`PathBuf`], percent-decoding UTF-8 bytes.
///
/// Supports RFC 8089 `file:///path`, `file://localhost/path`, and single-slash
/// hostless `file:/path` (as emitted by Java `File.toURI()` / JetBrains VFS),
/// plus Windows drive-letter paths (`file:///C:/...`, `file:/C:/...`).
pub fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    let after_scheme = uri
        .get(..5)
        .filter(|prefix| prefix.eq_ignore_ascii_case("file:"))
        .and_then(|_| uri.get(5..))?;

    let path_part = if let Some(after_slashes) = after_scheme.strip_prefix("//") {
        if let Some(after_localhost) = after_slashes.strip_prefix("localhost/") {
            format!("/{after_localhost}")
        } else if let Some(after_localhost) = after_slashes.strip_prefix("LOCALHOST/") {
            format!("/{after_localhost}")
        } else if after_slashes.starts_with('/') {
            after_slashes.to_string()
        } else {
            return None;
        }
    } else if after_scheme.starts_with('/') {
        after_scheme.to_string()
    } else {
        return None;
    };

    let decoded = percent_decode(&path_part)?;
    let normalized = normalize_decoded_uri_path(&decoded);
    Some(PathBuf::from(normalized))
}

/// Strips the RFC 8089 leading slash before a Windows drive letter (`/C:/...` -> `C:/...`).
fn normalize_decoded_uri_path(decoded: &str) -> &str {
    let bytes = decoded.as_bytes();
    if bytes.len() >= 3 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b':' {
        decoded.get(1..).unwrap_or(decoded)
    } else {
        decoded
    }
}

/// Converts a local filesystem path into a canonical `file://` URI.
pub fn path_to_file_uri(path: &Path) -> String {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let raw = abs.to_string_lossy();
    let encoded = percent_encode_path(&raw);
    if encoded.starts_with('/') {
        format!("file://{encoded}")
    } else {
        format!("file:///{encoded}")
    }
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hi = *bytes.get(i + 1)?;
            let lo = *bytes.get(i + 2)?;
            let hi_val = hex_nibble(hi)?;
            let lo_val = hex_nibble(lo)?;
            out.push((hi_val << 4) | lo_val);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_encode_path(path: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(path.len());
    for &b in path.as_bytes() {
        let keep =
            b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~' | b':');
        if keep {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0F) as usize] as char);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use finch_diagnostics::{BytePos, SourceMap, Span};

    use super::*;
    use crate::protocol::{Position, Range};

    #[test]
    fn utf16_position_round_trip_and_lone_cr_consistency() {
        let mut sm = SourceMap::new();
        let src = "aé€🦀\r\nline2\nlast\r";
        let fid = sm.add_file("pos.finch", src);
        let Some(file) = sm.get(fid) else {
            return;
        };

        // Check every byte offset (including mid-UTF-8 interior bytes and OOB).
        let mut prev = Position::new(0, 0);
        for offset in 0..=(src.len() as u32 + 2) {
            let pos = byte_pos_to_utf16(file, BytePos::new(offset));
            assert!(pos >= prev);
            prev = pos;

            let bp = utf16_to_byte_pos(file, pos);
            assert!(src.is_char_boundary(bp.to_usize()));
            assert_eq!(utf16_pos_to_byte_offset_str(src, pos), bp.to_usize());
        }

        // Astral '🦀' takes 2 UTF-16 code units: col 3 -> '🦀' start, col 4 (mid-surrogate) clamps to '🦀', col 5 -> after '🦀'.
        let crab_start = 1 + 'é'.len_utf8() + '€'.len_utf8();
        assert_eq!(
            byte_pos_to_utf16(file, BytePos::new(crab_start as u32)),
            Position::new(0, 3)
        );
        assert_eq!(
            utf16_to_byte_pos(file, Position::new(0, 4)),
            BytePos::new(crab_start as u32)
        );
        assert_eq!(
            utf16_to_byte_pos(file, Position::new(0, 5)),
            BytePos::new((crab_start + '🦀'.len_utf8()) as u32)
        );

        // Lone `\r` at EOF (line 2: "last\r") must match `SourceFile::line_range(2)` in both helpers!
        let eol_last = Position::new(2, 99);
        assert_eq!(
            utf16_pos_to_byte_offset_str(src, eol_last),
            utf16_to_byte_pos(file, eol_last).to_usize()
        );
        assert_eq!(utf16_to_byte_pos(file, eol_last).to_usize(), src.len());

        // Inverted span clamps cleanly to zero-width range.
        let inv = Span {
            file: fid,
            start: BytePos::new(10),
            end: BytePos::new(2),
        };
        let r = span_to_range(file, inv);
        assert!(r.start <= r.end);
    }

    #[test]
    fn incremental_edit_and_uri_percent_decoding_miri_safe() {
        let mut text = String::from("let x = \"🦀€é\"\r\nlet y = 1\n");
        apply_range_edit(
            &mut text,
            Range::new(Position::new(0, 9), Position::new(0, 11)),
            "🚀",
        );
        assert_eq!(text, "let x = \"🚀€é\"\r\nlet y = 1\n");

        // Inverted range and OOB positions must never panic.
        apply_range_edit(
            &mut text,
            Range::new(Position::new(99, 99), Position::new(0, 0)),
            "!",
        );
        assert!(text.ends_with('!'));

        assert_eq!(
            file_uri_to_path("file:///tmp/caf%C3%A9%20dir/main.finch").as_deref(),
            Some(Path::new("/tmp/café dir/main.finch"))
        );
        // RFC 8089 single-slash hostless `file:/...` URI (Java `File.toURI()` / JetBrains VFS).
        assert_eq!(
            file_uri_to_path("file:/Users/ryan/project/src/main.finch").as_deref(),
            Some(Path::new("/Users/ryan/project/src/main.finch"))
        );
        assert_eq!(
            file_uri_to_path("file:/Users/ryan/my%20app/src/main.finch").as_deref(),
            Some(Path::new("/Users/ryan/my app/src/main.finch"))
        );
        assert_eq!(
            file_uri_to_path("file://localhost/Users/ryan/main.finch").as_deref(),
            Some(Path::new("/Users/ryan/main.finch"))
        );
        assert_eq!(
            file_uri_to_path("file:///C:/Users/demo/main.finch").as_deref(),
            Some(Path::new("C:/Users/demo/main.finch"))
        );
        assert_eq!(
            file_uri_to_path("file:/C:/Users/demo/main.finch").as_deref(),
            Some(Path::new("C:/Users/demo/main.finch"))
        );
        assert_eq!(file_uri_to_path("file://remotehost/share/a.finch"), None);
        assert_eq!(file_uri_to_path("file:relative/a.finch"), None);
        assert_eq!(file_uri_to_path("file:///bad%ZZ"), None);
        assert_eq!(file_uri_to_path("http://example.com"), None);
    }
}
