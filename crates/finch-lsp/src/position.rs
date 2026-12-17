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

    let target_utf16 = pos.character;
    let mut utf16_acc: u32 = 0;
    for (byte_idx, ch) in line_text.char_indices() {
        if utf16_acc >= target_utf16 {
            return BytePos::new((line_range.start + byte_idx) as u32);
        }
        let next_utf16 = utf16_acc.saturating_add(ch.len_utf16() as u32);
        if next_utf16 > target_utf16 {
            // Mid-surrogate-pair position clamps to the start of this scalar.
            return BytePos::new((line_range.start + byte_idx) as u32);
        }
        utf16_acc = next_utf16;
    }

    BytePos::new(line_range.end as u32)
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
    let raw_line_len = rest.find('\n').unwrap_or(rest.len());
    let mut line_len = raw_line_len;
    if line_len > 0 && rest.as_bytes().get(line_len - 1) == Some(&b'\r') {
        line_len -= 1;
    }
    let line_str = rest.get(..line_len).unwrap_or("");

    let target_utf16 = pos.character;
    let mut utf16_acc: u32 = 0;
    for (byte_idx, ch) in line_str.char_indices() {
        if utf16_acc >= target_utf16 {
            return line_start + byte_idx;
        }
        let next_utf16 = utf16_acc.saturating_add(ch.len_utf16() as u32);
        if next_utf16 > target_utf16 {
            return line_start + byte_idx;
        }
        utf16_acc = next_utf16;
    }

    line_start + line_len
}

/// Applies an incremental LSP [`Range`] text replacement to `buf` without panicking.
pub fn apply_range_edit(buf: &mut String, range: Range, replacement: &str) {
    let start = utf16_pos_to_byte_offset_str(buf, range.start);
    let end = utf16_pos_to_byte_offset_str(buf, range.end).max(start);
    if buf.is_char_boundary(start) && buf.is_char_boundary(end) && end <= buf.len() {
        buf.replace_range(start..end, replacement);
    }
}

/// Converts a `file://` URI into a local [`PathBuf`], percent-decoding UTF-8 bytes.
pub fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let path_part = if let Some(after_localhost) = rest.strip_prefix("localhost/") {
        format!("/{after_localhost}")
    } else if rest.starts_with('/') {
        rest.to_string()
    } else {
        return None;
    };

    let decoded = percent_decode(&path_part)?;
    Some(PathBuf::from(decoded))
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
