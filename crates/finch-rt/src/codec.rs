//! Native runtime `Json` (strict RFC 8259) and `Tiny` (`Name{k=v;}`) encoder,
//! parser, and `Decoder`/`RecordDecoder` arena supporting both synthesized and
//! handwritten `Encode`/`Decode` implementations (`guide/src/stdlib/codecs.md#encode-and-decode`,
//! `guide/src/stdlib/codecs.md#decoder-and-recorddecoder`, `guide/src/json-and-rust-interop.md#synthesizing-encode-decode-and-debug`).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use finch_abi::{BufferHeader, EMPTY_BUFFER_HANDLE};

use crate::collections::string::string_from_str as alloc_finch_str;
use crate::ffi::{read_finch_string, write_out_slot};

/// Returns the encoded buffer bytes of a live `RtCodecEncoder` without touching
/// global Finch `String` registries (used for Kani verification).
#[cfg(any(kani, feature = "kani-check"))]
pub(crate) fn encoder_buf_len(enc: &RtCodecEncoder) -> usize {
    enc.buf.len()
}

/// # Safety
/// A non-null slot must accept one owned string handle.
// SAFETY: The caller provides a writable slot or declines the error message.
// KANI: proof_codec_string_helpers_and_null_guards
pub(crate) unsafe fn write_err_msg(out_err_msg: *mut *mut BufferHeader, msg: &str) {
    if !out_err_msg.is_null() {
        let s = alloc_finch_str(msg);
        // SAFETY: Caller guarantees `out_err_msg` is writable when non-null.
        // KANI: proof_codec_decoder_null_guards_and_handle_ownership
        unsafe { write_out_slot(out_err_msg, s) };
    }
}

pub(crate) fn escape_json_string(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 2);
    out.push('"');
    for ch in input.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                const HEX: [u8; 16] = *b"0123456789abcdef";
                let v = c as usize;
                out.push_str("\\u00");
                out.push(HEX[(v >> 4) & 0xF] as char);
                out.push(HEX[v & 0xF] as char);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

pub(crate) fn is_valid_tiny_ident(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Escapes `s` as a valid RFC 8259 JSON string literal (`Json.quote`).
///
/// # Safety
/// `s` must be null or a valid live Finch `String` handle.
#[unsafe(no_mangle)]
// KANI: proof_codec_string_helpers_and_null_guards
pub unsafe extern "C" fn rt_codec_json_quote(s: *const BufferHeader) -> *mut BufferHeader {
    // SAFETY: Caller guarantees `s` is a valid Finch `String` handle.
    let text = unsafe { read_finch_string(s) };
    let quoted = escape_json_string(&text);
    alloc_finch_str(&quoted)
}

// ---------------------------------------------------------------------------
// Runtime Encoder (`Json` and `Tiny`)
// ---------------------------------------------------------------------------

const ENC_OK: i32 = -1;
const ENC_ERR_UNSUPPORTED_NAME: i32 = 2;

/// Mutable runtime encoder backing `Json.encode` (`is_tiny == false`) and
/// `Tiny.encode` (`is_tiny == true`).
pub struct RtCodecEncoder {
    is_tiny: bool,
    buf: String,
    /// Per-open-record stack of `is_first_field` flags.
    record_stack: Vec<bool>,
    /// Per-open-list stack of `is_first_elem` flags.
    list_stack: Vec<bool>,
}

/// Allocates a new runtime encoder (`is_tiny == 0` for JSON, `1` for Tiny).
#[unsafe(no_mangle)]
pub extern "C" fn rt_codec_enc_new(is_tiny: u8) -> *mut RtCodecEncoder {
    Box::into_raw(Box::new(RtCodecEncoder {
        is_tiny: is_tiny != 0,
        buf: String::new(),
        record_stack: Vec::new(),
        list_stack: Vec::new(),
    }))
}

/// Begins encoding a record (`Encoder.beginRecord`).
///
/// # Safety
/// - `enc` must be a live pointer returned by `rt_codec_enc_new`.
/// - `name` must be null or a valid Finch `String` handle.
/// - `out_err_msg`, if non-null, must point to writable storage.
#[unsafe(no_mangle)]
// KANI: proof_codec_encoder_lifecycle_and_null_guards
pub unsafe extern "C" fn rt_codec_enc_begin_record(
    enc: *mut RtCodecEncoder,
    name: *const BufferHeader,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    if enc.is_null() {
        return 0;
    }
    // SAFETY: Caller guarantees `enc` is a live `RtCodecEncoder` pointer.
    // KANI: proof_codec_encoder_lifecycle_and_null_guards
    let e = unsafe { &mut *enc };
    // SAFETY: Caller guarantees `name` is a valid Finch `String` handle.
    let rec_name = unsafe { read_finch_string(name) };
    if e.is_tiny {
        if !is_valid_tiny_ident(&rec_name) {
            // SAFETY: Caller guarantees `out_err_msg` is writable when non-null.
            unsafe { write_err_msg(out_err_msg, &rec_name) };
            return ENC_ERR_UNSUPPORTED_NAME;
        }
        e.buf.push_str(&rec_name);
        e.buf.push('{');
    } else {
        e.buf.push('{');
    }
    e.record_stack.push(true);
    ENC_OK
}

/// Writes the field key prefix before encoding a field's value (`Encoder.field`).
///
/// # Safety
/// - `enc` must be a live pointer returned by `rt_codec_enc_new`.
/// - `name` must be null or a valid Finch `String` handle.
/// - `out_err_msg`, if non-null, must point to writable storage.
#[unsafe(no_mangle)]
// KANI: proof_codec_encoder_lifecycle_and_null_guards
pub unsafe extern "C" fn rt_codec_enc_field_key(
    enc: *mut RtCodecEncoder,
    name: *const BufferHeader,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    if enc.is_null() {
        return 0;
    }
    // SAFETY: Caller guarantees `enc` is a live `RtCodecEncoder` pointer.
    // KANI: proof_codec_encoder_lifecycle_and_null_guards
    let e = unsafe { &mut *enc };
    // SAFETY: Caller guarantees `name` is a valid Finch `String` handle.
    let field_name = unsafe { read_finch_string(name) };
    if e.is_tiny {
        if !is_valid_tiny_ident(&field_name) {
            // SAFETY: Caller guarantees `out_err_msg` is writable when non-null.
            unsafe { write_err_msg(out_err_msg, &field_name) };
            return ENC_ERR_UNSUPPORTED_NAME;
        }
        if let Some(first) = e.record_stack.last_mut() {
            *first = false;
        }
        e.buf.push_str(&field_name);
        e.buf.push('=');
    } else {
        if let Some(first) = e.record_stack.last_mut() {
            if !*first {
                e.buf.push(',');
            }
            *first = false;
        }
        e.buf.push_str(&escape_json_string(&field_name));
        e.buf.push(':');
    }
    ENC_OK
}

/// Writes the field terminator suffix (`;` for Tiny, nothing for JSON).
///
/// # Safety
/// `enc` must be null or a live pointer returned by `rt_codec_enc_new`.
#[unsafe(no_mangle)]
// KANI: proof_codec_encoder_lifecycle_and_null_guards
pub unsafe extern "C" fn rt_codec_enc_field_end(enc: *mut RtCodecEncoder) {
    if enc.is_null() {
        return;
    }
    // SAFETY: Caller guarantees `enc` is a live `RtCodecEncoder` pointer.
    // KANI: proof_codec_encoder_lifecycle_and_null_guards
    let e = unsafe { &mut *enc };
    if e.is_tiny {
        e.buf.push(';');
    }
}

/// Ends encoding the current record (`Encoder.endRecord`).
///
/// # Safety
/// `enc` must be null or a live pointer returned by `rt_codec_enc_new`.
#[unsafe(no_mangle)]
// KANI: proof_codec_encoder_lifecycle_and_null_guards
pub unsafe extern "C" fn rt_codec_enc_end_record(
    enc: *mut RtCodecEncoder,
    _out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    if enc.is_null() {
        return 0;
    }
    // SAFETY: Caller guarantees `enc` is a live `RtCodecEncoder` pointer.
    // KANI: proof_codec_encoder_lifecycle_and_null_guards
    let e = unsafe { &mut *enc };
    let _ = e.record_stack.pop();
    e.buf.push('}');
    ENC_OK
}

/// Encodes an integer (`Encoder.integer`).
///
/// # Safety
/// `enc` must be null or a live pointer returned by `rt_codec_enc_new`.
#[unsafe(no_mangle)]
// KANI: proof_codec_encoder_lifecycle_and_null_guards
pub unsafe extern "C" fn rt_codec_enc_integer(
    enc: *mut RtCodecEncoder,
    value: i64,
    _out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: The encoder is null or exclusively borrowed through this call.
    // KANI: proof_codec_encoder_lifecycle_and_null_guards
    unsafe { encode_integer(enc, value) }
}

/// Encode a nonnegative integer without passing its high bit through `i64`.
///
/// # Safety
/// `enc` must be null or a live, exclusively borrowed codec encoder.
#[unsafe(no_mangle)]
// KANI: proof_codec_encoder_lifecycle_and_null_guards
pub unsafe extern "C" fn rt_codec_enc_unsigned(
    enc: *mut RtCodecEncoder,
    value: u64,
    _out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: The encoder is null or exclusively borrowed through this call.
    // KANI: proof_codec_encoder_lifecycle_and_null_guards
    unsafe { encode_integer(enc, value) }
}

/// # Safety
/// `enc` must be null or a live, exclusively borrowed codec encoder.
// KANI: proof_codec_encoder_lifecycle_and_null_guards
unsafe fn encode_integer(enc: *mut RtCodecEncoder, value: impl ToString) -> i32 {
    if enc.is_null() {
        return 0;
    }
    // SAFETY: Caller guarantees `enc` is a live `RtCodecEncoder` pointer.
    // KANI: proof_codec_encoder_lifecycle_and_null_guards
    let e = unsafe { &mut *enc };
    e.buf.push_str(&value.to_string());
    ENC_OK
}

/// Encodes a string (`Encoder.string`).
///
/// # Safety
/// - `enc` must be null or a live pointer returned by `rt_codec_enc_new`.
/// - `value` must be null or a valid Finch `String` handle.
#[unsafe(no_mangle)]
// KANI: proof_codec_encoder_lifecycle_and_null_guards
pub unsafe extern "C" fn rt_codec_enc_string(
    enc: *mut RtCodecEncoder,
    value: *const BufferHeader,
    _out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    if enc.is_null() {
        return 0;
    }
    // SAFETY: Caller guarantees `enc` is a live `RtCodecEncoder` pointer.
    // KANI: proof_codec_encoder_lifecycle_and_null_guards
    let e = unsafe { &mut *enc };
    // SAFETY: Caller guarantees `value` is a valid Finch `String` handle.
    let s = unsafe { read_finch_string(value) };
    e.buf.push_str(&escape_json_string(&s));
    ENC_OK
}

/// Encodes a boolean (`Encoder.boolean`).
///
/// # Safety
/// `enc` must be null or a live pointer returned by `rt_codec_enc_new`.
#[unsafe(no_mangle)]
// KANI: proof_codec_encoder_lifecycle_and_null_guards
pub unsafe extern "C" fn rt_codec_enc_boolean(
    enc: *mut RtCodecEncoder,
    value: u8,
    _out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    if enc.is_null() {
        return 0;
    }
    // SAFETY: Caller guarantees `enc` is a live `RtCodecEncoder` pointer.
    // KANI: proof_codec_encoder_lifecycle_and_null_guards
    let e = unsafe { &mut *enc };
    e.buf.push_str(if value != 0 { "true" } else { "false" });
    ENC_OK
}

/// Encodes a null value (`Encoder.null`).
///
/// # Safety
/// `enc` must be null or a live pointer returned by `rt_codec_enc_new`.
#[unsafe(no_mangle)]
// KANI: proof_codec_encoder_lifecycle_and_null_guards
pub unsafe extern "C" fn rt_codec_enc_null(
    enc: *mut RtCodecEncoder,
    _out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    if enc.is_null() {
        return 0;
    }
    // SAFETY: Caller guarantees `enc` is a live `RtCodecEncoder` pointer.
    // KANI: proof_codec_encoder_lifecycle_and_null_guards
    let e = unsafe { &mut *enc };
    e.buf.push_str("null");
    ENC_OK
}

/// Encodes a finite `Float64` value. Rejects `NaN` and `Infinity` (invalid JSON).
///
/// # Safety
/// - `enc` must be null or a live pointer returned by `rt_codec_enc_new`.
/// - `out_err_msg`, if non-null, must point to writable storage.
#[unsafe(no_mangle)]
// KANI: proof_codec_encoder_lifecycle_and_null_guards
pub unsafe extern "C" fn rt_codec_enc_float(
    enc: *mut RtCodecEncoder,
    value: f64,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    if enc.is_null() {
        return 0;
    }
    if !value.is_finite() {
        // SAFETY: Caller guarantees `out_err_msg` is writable when non-null.
        // KANI: proof_codec_encoder_lifecycle_and_null_guards
        unsafe { write_err_msg(out_err_msg, "non-finite Float64") };
        return 0;
    }
    // SAFETY: Caller guarantees `enc` is a live `RtCodecEncoder` pointer.
    // KANI: proof_codec_encoder_lifecycle_and_null_guards
    let e = unsafe { &mut *enc };
    if value == 0.0 {
        e.buf.push_str("0.0");
    } else {
        e.buf.push_str(&value.to_string());
    }
    ENC_OK
}

/// Begins encoding a JSON/Tiny array (`[`).
///
/// # Safety
/// `enc` must be null or a live pointer returned by `rt_codec_enc_new`.
#[unsafe(no_mangle)]
// KANI: proof_codec_encoder_lifecycle_and_null_guards
pub unsafe extern "C" fn rt_codec_enc_begin_list(
    enc: *mut RtCodecEncoder,
    _out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    if enc.is_null() {
        return 0;
    }
    // SAFETY: Caller guarantees `enc` is a live `RtCodecEncoder` pointer.
    // KANI: proof_codec_encoder_lifecycle_and_null_guards
    let e = unsafe { &mut *enc };
    e.buf.push('[');
    e.list_stack.push(true);
    ENC_OK
}

/// Writes the element separator (`,` for non-first elements) before an array item.
///
/// # Safety
/// `enc` must be null or a live pointer returned by `rt_codec_enc_new`.
#[unsafe(no_mangle)]
// KANI: proof_codec_encoder_lifecycle_and_null_guards
pub unsafe extern "C" fn rt_codec_enc_list_elem(enc: *mut RtCodecEncoder) {
    if enc.is_null() {
        return;
    }
    // SAFETY: Caller guarantees `enc` is a live `RtCodecEncoder` pointer.
    // KANI: proof_codec_encoder_lifecycle_and_null_guards
    let e = unsafe { &mut *enc };
    if let Some(first) = e.list_stack.last_mut() {
        if !*first {
            e.buf.push(',');
        }
        *first = false;
    }
}

/// Ends encoding the current JSON/Tiny array (`]`).
///
/// # Safety
/// `enc` must be null or a live pointer returned by `rt_codec_enc_new`.
#[unsafe(no_mangle)]
// KANI: proof_codec_encoder_lifecycle_and_null_guards
pub unsafe extern "C" fn rt_codec_enc_end_list(
    enc: *mut RtCodecEncoder,
    _out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    if enc.is_null() {
        return 0;
    }
    // SAFETY: Caller guarantees `enc` is a live `RtCodecEncoder` pointer.
    // KANI: proof_codec_encoder_lifecycle_and_null_guards
    let e = unsafe { &mut *enc };
    let _ = e.list_stack.pop();
    e.buf.push(']');
    ENC_OK
}

/// Consumes `enc`, frees it, and returns the encoded Finch `String`.
///
/// # Safety
/// `enc` must be null or a live pointer returned by `rt_codec_enc_new` (consumed once).
#[unsafe(no_mangle)]
// KANI: proof_codec_encoder_lifecycle_and_null_guards
pub unsafe extern "C" fn rt_codec_enc_finish(enc: *mut RtCodecEncoder) -> *mut BufferHeader {
    if enc.is_null() {
        return EMPTY_BUFFER_HANDLE;
    }
    // SAFETY: Caller transfers ownership of `enc` allocated by `rt_codec_enc_new`.
    // KANI: proof_codec_encoder_lifecycle_and_null_guards
    let boxed = unsafe { Box::from_raw(enc) };
    alloc_finch_str(&boxed.buf)
}

/// Frees `enc` without producing output (used on encoding error paths).
///
/// # Safety
/// `enc` must be null or a live pointer returned by `rt_codec_enc_new` (consumed once).
#[unsafe(no_mangle)]
// KANI: proof_codec_encoder_lifecycle_and_null_guards
pub unsafe extern "C" fn rt_codec_enc_free(enc: *mut RtCodecEncoder) {
    if enc.is_null() {
        return;
    }
    // SAFETY: Caller transfers ownership of `enc` allocated by `rt_codec_enc_new`.
    // KANI: proof_codec_encoder_lifecycle_and_null_guards
    unsafe { drop(Box::from_raw(enc)) };
}

// ---------------------------------------------------------------------------
// Strict RFC 8259 JSON & Tiny Parsers + Arena-Backed Decoder/RecordDecoder
// ---------------------------------------------------------------------------

const PARSE_OK: i32 = -1;
const PARSE_ERR_SYNTAX: i32 = 0;
const PARSE_ERR_DUPLICATE_KEY: i32 = 3;

const DEC_OK: i32 = -1;
const DEC_ERR_UNKNOWN_KEY: i32 = 1;
const DEC_ERR_INVALID_VALUE: i32 = 3;

#[derive(Debug, Clone)]
enum CodecNode {
    Null,
    Bool(bool),
    // One exact representation for every signed and unsigned Finch integer.
    Int(i128),
    Float(f64),
    Str(String),
    Array(Vec<usize>),
    Object {
        /// Optional Tiny record tag name (`None` for JSON).
        type_name: Option<String>,
        /// Insertion-ordered keys for deterministic unknown-key reporting.
        keys: Vec<String>,
        /// Map from unescaped key to child node index.
        entries: HashMap<String, usize>,
    },
}

struct OpenedRecord {
    node_idx: usize,
    visited: HashSet<String>,
}

/// Owned `Send` wrapper for a heap-allocated child [`RtCodecHandle`] preserving
/// strict pointer provenance across arena storage and teardown.
struct OwnedCodecHandle(*mut RtCodecHandle);

// SAFETY: Every `OwnedCodecHandle` wraps a unique `Box::into_raw` allocation owned
// exclusively by its parent `CodecDoc` arena and freed once on root teardown.
// KANI: proof_codec_encoder_lifecycle_and_null_guards
unsafe impl Send for OwnedCodecHandle {}

struct CodecDoc {
    nodes: Vec<CodecNode>,
    opened_records: Vec<OpenedRecord>,
    /// Arena keeping child `RtCodecHandle` allocations pinned until root teardown.
    child_handles: Vec<OwnedCodecHandle>,
}

impl Drop for CodecDoc {
    fn drop(&mut self) {
        for handle in self.child_handles.drain(..) {
            // SAFETY: Every pointer in `child_handles` was allocated with `Box::into_raw`
            // exclusively by this `CodecDoc` and is freed at most once.
            // KANI: proof_codec_decoder_null_guards_and_handle_ownership
            unsafe { drop(Box::from_raw(handle.0)) };
        }
    }
}

/// Handle passed as `Decoder` or `RecordDecoder` to Finch `Decode.decode(from:)`.
pub struct RtCodecHandle {
    doc: Arc<Mutex<CodecDoc>>,
    /// For `Decoder`: index into `doc.nodes`. For `RecordDecoder`: index into `doc.opened_records`.
    index: usize,
}

enum ParseErr {
    Syntax(String),
    DuplicateKey(String),
}

// ---- Strict RFC 8259 JSON Parser ----

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
    nodes: Vec<CodecNode>,
}

impl<'a> JsonParser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
            nodes: Vec::new(),
        }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b' ' | b'\t' | b'\r' | b'\n' => self.pos += 1,
                _ => break,
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn push_node(&mut self, node: CodecNode) -> usize {
        let idx = self.nodes.len();
        self.nodes.push(node);
        idx
    }

    fn parse_root(mut self) -> Result<(Vec<CodecNode>, usize), ParseErr> {
        self.skip_ws();
        if self.pos >= self.bytes.len() {
            return Err(ParseErr::Syntax("empty JSON input".to_owned()));
        }
        let root = self.parse_value()?;
        self.skip_ws();
        if self.pos < self.bytes.len() {
            return Err(ParseErr::Syntax(format!(
                "trailing bytes at byte offset {}",
                self.pos
            )));
        }
        Ok((self.nodes, root))
    }

    fn parse_value(&mut self) -> Result<usize, ParseErr> {
        self.skip_ws();
        let Some(b) = self.peek() else {
            return Err(ParseErr::Syntax("unexpected end of JSON input".to_owned()));
        };
        match b {
            b'{' => self.parse_object(),
            b'[' => self.parse_array(),
            b'"' => {
                let s = self.parse_string()?;
                Ok(self.push_node(CodecNode::Str(s)))
            }
            b't' => self.parse_literal(b"true", CodecNode::Bool(true)),
            b'f' => self.parse_literal(b"false", CodecNode::Bool(false)),
            b'n' => self.parse_literal(b"null", CodecNode::Null),
            b'-' | b'0'..=b'9' => self.parse_number(),
            other => Err(ParseErr::Syntax(format!(
                "unexpected character '{}' at offset {}",
                other as char, self.pos
            ))),
        }
    }

    fn parse_literal(&mut self, lit: &[u8], node: CodecNode) -> Result<usize, ParseErr> {
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(self.push_node(node))
        } else {
            Err(ParseErr::Syntax(format!(
                "invalid literal at offset {}",
                self.pos
            )))
        }
    }

    fn parse_string(&mut self) -> Result<String, ParseErr> {
        if self.peek() != Some(b'"') {
            return Err(ParseErr::Syntax(format!(
                "expected '\"' at offset {}",
                self.pos
            )));
        }
        self.pos += 1;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            match b {
                b'"' => {
                    self.pos += 1;
                    return Ok(out);
                }
                b'\\' => {
                    self.pos += 1;
                    let Some(&esc) = self.bytes.get(self.pos) else {
                        return Err(ParseErr::Syntax("unterminated escape sequence".to_owned()));
                    };
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{08}'),
                        b'f' => out.push('\u{0C}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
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
                                out.push(ch);
                            } else if (0xDC00..=0xDFFF).contains(&code) {
                                return Err(ParseErr::Syntax(
                                    "unexpected UTF-16 low surrogate".to_owned(),
                                ));
                            } else {
                                let ch = char::from_u32(u32::from(code)).ok_or_else(|| {
                                    ParseErr::Syntax("invalid unicode scalar".to_owned())
                                })?;
                                out.push(ch);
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
                    let rest = std::str::from_utf8(&self.bytes[self.pos..])
                        .map_err(|_| ParseErr::Syntax("invalid UTF-8 in JSON string".to_owned()))?;
                    let ch = rest.chars().next().ok_or_else(|| {
                        ParseErr::Syntax("unexpected end of JSON string".to_owned())
                    })?;
                    out.push(ch);
                    self.pos += ch.len_utf8();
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
        let v = u16::from_str_radix(s, 16)
            .map_err(|_| ParseErr::Syntax(format!("invalid hex in \\u{s}")))?;
        self.pos += 4;
        Ok(v)
    }

    fn parse_number(&mut self) -> Result<usize, ParseErr> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => {
                self.pos += 1;
                if matches!(self.peek(), Some(b'0'..=b'9')) {
                    return Err(ParseErr::Syntax("leading zero in JSON number".to_owned()));
                }
            }
            Some(b'1'..=b'9') => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => {
                return Err(ParseErr::Syntax(format!(
                    "invalid number at offset {start}"
                )));
            }
        }
        let mut is_float = false;
        if self.peek() == Some(b'.') {
            is_float = true;
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(ParseErr::Syntax(
                    "expected digit after decimal point".to_owned(),
                ));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_float = true;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(ParseErr::Syntax("expected digit in exponent".to_owned()));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        let text = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| ParseErr::Syntax("invalid number bytes".to_owned()))?;
        if !is_float && let Ok(i) = text.parse::<i128>() {
            return Ok(self.push_node(CodecNode::Int(i)));
        }
        // Decimal overflow parses as infinity in Rust. Reject it here so
        // a decoded JSON number can also pass through the finite encoder.
        let f = text
            .parse::<f64>()
            .ok()
            .filter(|f| f.is_finite())
            .ok_or_else(|| ParseErr::Syntax(format!("number out of range: {text}")))?;
        Ok(self.push_node(CodecNode::Float(f)))
    }

    fn parse_array(&mut self) -> Result<usize, ParseErr> {
        self.pos += 1; // '['
        self.skip_ws();
        let mut elems = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(self.push_node(CodecNode::Array(elems)));
        }
        loop {
            let v = self.parse_value()?;
            elems.push(v);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b']') => {
                    self.pos += 1;
                    return Ok(self.push_node(CodecNode::Array(elems)));
                }
                _ => {
                    return Err(ParseErr::Syntax(format!(
                        "expected ',' or ']' in array at offset {}",
                        self.pos
                    )));
                }
            }
        }
    }

    fn parse_object(&mut self) -> Result<usize, ParseErr> {
        self.pos += 1; // '{'
        self.skip_ws();
        let mut keys = Vec::new();
        let mut entries = HashMap::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(self.push_node(CodecNode::Object {
                type_name: None,
                keys,
                entries,
            }));
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(ParseErr::Syntax(format!(
                    "expected ':' after key \"{key}\" at offset {}",
                    self.pos
                )));
            }
            self.pos += 1;
            let val = self.parse_value()?;
            if entries.contains_key(&key) {
                return Err(ParseErr::DuplicateKey(key));
            }
            keys.push(key.clone());
            entries.insert(key, val);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(self.push_node(CodecNode::Object {
                        type_name: None,
                        keys,
                        entries,
                    }));
                }
                _ => {
                    return Err(ParseErr::Syntax(format!(
                        "expected ',' or '}}' in object at offset {}",
                        self.pos
                    )));
                }
            }
        }
    }
}

// ---- Tiny Format Parser (`Name{k=v;}`) ----

struct TinyParser<'a> {
    bytes: &'a [u8],
    pos: usize,
    nodes: Vec<CodecNode>,
}

impl<'a> TinyParser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
            nodes: Vec::new(),
        }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn push_node(&mut self, node: CodecNode) -> usize {
        let idx = self.nodes.len();
        self.nodes.push(node);
        idx
    }

    fn parse_root(mut self) -> Result<(Vec<CodecNode>, usize), ParseErr> {
        self.skip_ws();
        if self.pos >= self.bytes.len() {
            return Err(ParseErr::Syntax("empty Tiny input".to_owned()));
        }
        let root = self.parse_value()?;
        self.skip_ws();
        if self.pos < self.bytes.len() {
            return Err(ParseErr::Syntax(format!(
                "trailing bytes in Tiny input at offset {}",
                self.pos
            )));
        }
        Ok((self.nodes, root))
    }

    fn parse_ident(&mut self) -> Result<String, ParseErr> {
        let start = self.pos;
        let Some(&first) = self.bytes.get(self.pos) else {
            return Err(ParseErr::Syntax("expected identifier".to_owned()));
        };
        if !(first.is_ascii_alphabetic() || first == b'_') {
            return Err(ParseErr::Syntax(format!(
                "invalid Tiny identifier at offset {start}"
            )));
        }
        self.pos += 1;
        while let Some(&b) = self.bytes.get(self.pos) {
            if b.is_ascii_alphanumeric() || b == b'_' {
                self.pos += 1;
            } else {
                break;
            }
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| ParseErr::Syntax("invalid UTF-8 identifier".to_owned()))?;
        Ok(s.to_owned())
    }

    fn parse_value(&mut self) -> Result<usize, ParseErr> {
        self.skip_ws();
        let Some(b) = self.peek() else {
            return Err(ParseErr::Syntax("unexpected end of Tiny input".to_owned()));
        };
        match b {
            b'"' => {
                // Reuse strict JSON string parser on remaining slice.
                let mut jp = JsonParser {
                    bytes: self.bytes,
                    pos: self.pos,
                    nodes: Vec::new(),
                };
                let s = jp.parse_string()?;
                self.pos = jp.pos;
                Ok(self.push_node(CodecNode::Str(s)))
            }
            b'-' | b'0'..=b'9' => {
                let start = self.pos;
                if self.peek() == Some(b'-') {
                    self.pos += 1;
                }
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
                let text = std::str::from_utf8(&self.bytes[start..self.pos])
                    .map_err(|_| ParseErr::Syntax("invalid Tiny integer".to_owned()))?;
                let n = text
                    .parse::<i128>()
                    .map_err(|_| ParseErr::Syntax(format!("invalid Tiny integer: {text}")))?;
                Ok(self.push_node(CodecNode::Int(n)))
            }
            b'A'..=b'Z' | b'a'..=b'z' | b'_' => {
                let ident = self.parse_ident()?;
                self.skip_ws();
                if self.peek() == Some(b'{') {
                    self.parse_record(ident)
                } else {
                    match ident.as_str() {
                        "true" => Ok(self.push_node(CodecNode::Bool(true))),
                        "false" => Ok(self.push_node(CodecNode::Bool(false))),
                        "null" => Ok(self.push_node(CodecNode::Null)),
                        _ => Err(ParseErr::Syntax(format!(
                            "unexpected Tiny identifier `{ident}`"
                        ))),
                    }
                }
            }
            other => Err(ParseErr::Syntax(format!(
                "unexpected character '{}' in Tiny input",
                other as char
            ))),
        }
    }

    fn parse_record(&mut self, type_name: String) -> Result<usize, ParseErr> {
        self.pos += 1; // '{'
        let mut keys = Vec::new();
        let mut entries = HashMap::new();
        loop {
            self.skip_ws();
            if self.peek() == Some(b'}') {
                self.pos += 1;
                return Ok(self.push_node(CodecNode::Object {
                    type_name: Some(type_name),
                    keys,
                    entries,
                }));
            }
            let key = self.parse_ident()?;
            self.skip_ws();
            if self.peek() != Some(b'=') {
                return Err(ParseErr::Syntax(format!(
                    "expected '=' after Tiny field `{key}`"
                )));
            }
            self.pos += 1;
            let val = self.parse_value()?;
            self.skip_ws();
            if self.peek() != Some(b';') {
                return Err(ParseErr::Syntax(format!(
                    "expected ';' after Tiny field `{key}`"
                )));
            }
            self.pos += 1;
            if entries.contains_key(&key) {
                return Err(ParseErr::DuplicateKey(key));
            }
            keys.push(key.clone());
            entries.insert(key, val);
        }
    }
}

fn finish_parse(
    parsed: Result<(Vec<CodecNode>, usize), ParseErr>,
    out_dec: *mut *mut RtCodecHandle,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    match parsed {
        Ok((nodes, root_idx)) => {
            if !out_dec.is_null() {
                let doc = Arc::new(Mutex::new(CodecDoc {
                    nodes,
                    opened_records: Vec::new(),
                    child_handles: Vec::new(),
                }));
                let handle = Box::into_raw(Box::new(RtCodecHandle {
                    doc,
                    index: root_idx,
                }));
                // SAFETY: Caller guarantees `out_dec` is writable when non-null.
                // KANI: proof_codec_decoder_null_guards_and_handle_ownership
                unsafe { *out_dec = handle };
            }
            PARSE_OK
        }
        Err(ParseErr::Syntax(msg)) => {
            // SAFETY: Caller guarantees `out_err_msg` is writable when non-null.
            // KANI: proof_codec_decoder_null_guards_and_handle_ownership
            unsafe { write_err_msg(out_err_msg, &msg) };
            PARSE_ERR_SYNTAX
        }
        Err(ParseErr::DuplicateKey(key)) => {
            // SAFETY: Caller guarantees `out_err_msg` is writable when non-null.
            // KANI: proof_codec_decoder_null_guards_and_handle_ownership
            unsafe { write_err_msg(out_err_msg, &key) };
            PARSE_ERR_DUPLICATE_KEY
        }
    }
}

/// Strictly parses an RFC 8259 JSON string into a runtime decoder handle.
///
/// # Safety
/// - `input` must be null or a valid live Finch `String` handle.
/// - `out_dec` and `out_err_msg`, if non-null, must point to writable storage.
#[unsafe(no_mangle)]
// KANI: proof_codec_decoder_null_guards_and_handle_ownership
pub unsafe extern "C" fn rt_codec_parse_json(
    input: *const BufferHeader,
    out_dec: *mut *mut RtCodecHandle,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: Caller guarantees `input` is a valid Finch `String` handle.
    let s = unsafe { read_finch_string(input) };
    let parsed = JsonParser::new(&s).parse_root();
    finish_parse(parsed, out_dec, out_err_msg)
}

/// Strictly parses a `Tiny` (`Name{k=v;}`) string into a runtime decoder handle.
///
/// # Safety
/// - `input` must be null or a valid live Finch `String` handle.
/// - `out_dec` and `out_err_msg`, if non-null, must point to writable storage.
#[unsafe(no_mangle)]
// KANI: proof_codec_decoder_null_guards_and_handle_ownership
pub unsafe extern "C" fn rt_codec_parse_tiny(
    input: *const BufferHeader,
    out_dec: *mut *mut RtCodecHandle,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: Caller guarantees `input` is a valid Finch `String` handle.
    let s = unsafe { read_finch_string(input) };
    let parsed = TinyParser::new(&s).parse_root();
    finish_parse(parsed, out_dec, out_err_msg)
}

/// Opens a record decoder on `dec` (`Decoder.record`).
///
/// # Safety
/// - `dec` must be a live handle returned by `rt_codec_parse_*` or `rt_codec_rec_field_decoder`.
/// - `name` must be null or a valid Finch `String` handle.
/// - `out_rec` and `out_err_msg`, if non-null, must point to writable storage.
#[unsafe(no_mangle)]
// KANI: proof_codec_decoder_null_guards_and_handle_ownership
pub unsafe extern "C" fn rt_codec_dec_record(
    dec: *mut RtCodecHandle,
    name: *const BufferHeader,
    out_rec: *mut *mut RtCodecHandle,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    if dec.is_null() {
        // SAFETY: Caller guarantees `out_err_msg` is writable when non-null.
        unsafe { write_err_msg(out_err_msg, "null decoder") };
        return DEC_ERR_INVALID_VALUE;
    }
    // SAFETY: Caller guarantees `dec` is a live `RtCodecHandle` pointer.
    // KANI: proof_codec_decoder_null_guards_and_handle_ownership
    let h = unsafe { &*dec };
    // SAFETY: Caller guarantees `name` is a valid Finch `String` handle.
    let expected_name = unsafe { read_finch_string(name) };
    let mut doc = h.doc.lock().unwrap_or_else(|e| e.into_inner());
    let is_valid_obj = match doc.nodes.get(h.index) {
        Some(CodecNode::Object { type_name, .. }) => {
            !matches!(type_name, Some(actual) if !expected_name.is_empty() && actual != &expected_name)
        }
        _ => false,
    };
    if !is_valid_obj {
        // SAFETY: Caller guarantees `out_err_msg` is writable when non-null.
        // KANI: proof_codec_decoder_null_guards_and_handle_ownership
        unsafe { write_err_msg(out_err_msg, &expected_name) };
        return DEC_ERR_INVALID_VALUE;
    }
    let rec_idx = doc.opened_records.len();
    doc.opened_records.push(OpenedRecord {
        node_idx: h.index,
        visited: HashSet::new(),
    });
    let rec_ptr = Box::into_raw(Box::new(RtCodecHandle {
        doc: Arc::clone(&h.doc),
        index: rec_idx,
    }));
    doc.child_handles.push(OwnedCodecHandle(rec_ptr));
    if !out_rec.is_null() {
        // SAFETY: Caller guarantees `out_rec` is writable when non-null.
        // KANI: proof_codec_decoder_null_guards_and_handle_ownership
        unsafe { *out_rec = rec_ptr };
    }
    DEC_OK
}

/// Decodes an integer from `dec` (`Decoder.integer`).
///
/// # Safety
/// - `dec` must be a live `RtCodecHandle`.
/// - `out_val` and `out_err_msg`, if non-null, must point to writable storage.
#[unsafe(no_mangle)]
// KANI: proof_codec_decoder_null_guards_and_handle_ownership
pub unsafe extern "C" fn rt_codec_dec_integer(
    dec: *mut RtCodecHandle,
    out_val: *mut i64,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: The caller keeps the handle live and provides valid optional output slots.
    // KANI: proof_codec_decoder_null_guards_and_handle_ownership
    unsafe { decode_integer(dec, out_val, out_err_msg, "Int") }
}

/// Decode an unsigned word. The compiler checks narrower target widths.
///
/// # Safety
/// `dec` must be null or a live decoder. Non-null output slots must be
/// writable, correctly aligned and disjoint from the decoder.
#[unsafe(no_mangle)]
// KANI: proof_codec_decoder_null_guards_and_handle_ownership
pub unsafe extern "C" fn rt_codec_dec_unsigned(
    dec: *mut RtCodecHandle,
    out_val: *mut u64,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: The caller keeps the handle live and provides valid optional output slots.
    // KANI: proof_codec_decoder_null_guards_and_handle_ownership
    unsafe { decode_integer(dec, out_val, out_err_msg, "UInt") }
}

/// # Safety
/// Same handle and slot contract as `rt_codec_dec_unsigned`.
// KANI: proof_codec_decoder_null_guards_and_handle_ownership
unsafe fn decode_integer<T: Copy + TryFrom<i128>>(
    dec: *mut RtCodecHandle,
    out_val: *mut T,
    out_err_msg: *mut *mut BufferHeader,
    name: &str,
) -> i32 {
    // SAFETY: The caller keeps a non-null handle alive throughout this read.
    // KANI: proof_codec_decoder_null_guards_and_handle_ownership
    let handle = unsafe { dec.as_ref() };
    let number = handle.and_then(|h| {
        let doc = h.doc.lock().unwrap_or_else(|e| e.into_inner());
        match doc.nodes.get(h.index) {
            Some(CodecNode::Int(n)) => Some(*n),
            _ => None,
        }
    });
    // SAFETY: The output is null or a valid writable slot.
    // KANI: proof_codec_integer_slot_preserves_range
    if unsafe { write_integer(number, out_val) } {
        return DEC_OK;
    }
    // SAFETY: The optional error slot is writable when present.
    // KANI: proof_codec_decoder_null_guards_and_handle_ownership
    unsafe { write_err_msg(out_err_msg, name) };
    DEC_ERR_INVALID_VALUE
}

/// # Safety
/// `out` is null or a valid aligned writable slot. Failure leaves it intact.
// KANI: proof_codec_integer_slot_preserves_range
pub(crate) unsafe fn write_integer<T: Copy + TryFrom<i128>>(n: Option<i128>, out: *mut T) -> bool {
    let Some(value) = n.and_then(|n| T::try_from(n).ok()) else {
        return false;
    };
    // SAFETY: Non-null output slots are writable and aligned by contract.
    // KANI: proof_codec_integer_slot_preserves_range
    unsafe { write_out_slot(out, value) };
    true
}

/// Decodes a string from `dec` (`Decoder.string`).
///
/// # Safety
/// - `dec` must be a live `RtCodecHandle`.
/// - `out_val` and `out_err_msg`, if non-null, must point to writable storage.
#[unsafe(no_mangle)]
// KANI: proof_codec_decoder_null_guards_and_handle_ownership
pub unsafe extern "C" fn rt_codec_dec_string(
    dec: *mut RtCodecHandle,
    out_val: *mut *mut BufferHeader,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    if dec.is_null() {
        // SAFETY: Caller guarantees `out_err_msg` is writable when non-null.
        unsafe { write_err_msg(out_err_msg, "String") };
        return DEC_ERR_INVALID_VALUE;
    }
    // SAFETY: Caller guarantees `dec` is a live `RtCodecHandle`.
    // KANI: proof_codec_decoder_null_guards_and_handle_ownership
    let h = unsafe { &*dec };
    let doc = h.doc.lock().unwrap_or_else(|e| e.into_inner());
    match doc.nodes.get(h.index) {
        Some(CodecNode::Str(s)) => {
            if !out_val.is_null() {
                let out = alloc_finch_str(s);
                // SAFETY: Caller guarantees `out_val` is writable when non-null.
                // KANI: proof_codec_decoder_null_guards_and_handle_ownership
                unsafe { *out_val = out };
            }
            DEC_OK
        }
        _ => {
            // SAFETY: Caller guarantees `out_err_msg` is writable when non-null.
            // KANI: proof_codec_decoder_null_guards_and_handle_ownership
            unsafe { write_err_msg(out_err_msg, "String") };
            DEC_ERR_INVALID_VALUE
        }
    }
}

/// Decodes a boolean from `dec` (`Decoder.boolean`).
///
/// # Safety
/// - `dec` must be a live `RtCodecHandle`.
/// - `out_val` and `out_err_msg`, if non-null, must point to writable storage.
#[unsafe(no_mangle)]
// KANI: proof_codec_decoder_null_guards_and_handle_ownership
pub unsafe extern "C" fn rt_codec_dec_boolean(
    dec: *mut RtCodecHandle,
    out_val: *mut u8,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    if dec.is_null() {
        // SAFETY: Caller guarantees `out_err_msg` is writable when non-null.
        unsafe { write_err_msg(out_err_msg, "Bool") };
        return DEC_ERR_INVALID_VALUE;
    }
    // SAFETY: Caller guarantees `dec` is a live `RtCodecHandle`.
    // KANI: proof_codec_decoder_null_guards_and_handle_ownership
    let h = unsafe { &*dec };
    let doc = h.doc.lock().unwrap_or_else(|e| e.into_inner());
    match doc.nodes.get(h.index) {
        Some(CodecNode::Bool(b)) => {
            // SAFETY: Caller guarantees `out_val` is writable when non-null.
            // KANI: proof_codec_decoder_null_guards_and_handle_ownership
            unsafe { write_out_slot(out_val, u8::from(*b)) };
            DEC_OK
        }
        _ => {
            // SAFETY: Caller guarantees `out_err_msg` is writable when non-null.
            // KANI: proof_codec_decoder_null_guards_and_handle_ownership
            unsafe { write_err_msg(out_err_msg, "Bool") };
            DEC_ERR_INVALID_VALUE
        }
    }
}

/// Decodes a `Float64` from `dec` (accepting JSON floating-point or integer numbers).
///
/// # Safety
/// - `dec` must be a live `RtCodecHandle`.
/// - `out_val` and `out_err_msg`, if non-null, must point to writable storage.
#[unsafe(no_mangle)]
// KANI: proof_codec_decoder_null_guards_and_handle_ownership
pub unsafe extern "C" fn rt_codec_dec_float(
    dec: *mut RtCodecHandle,
    out_val: *mut f64,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    if dec.is_null() {
        // SAFETY: Caller guarantees `out_err_msg` is writable when non-null.
        // KANI: proof_codec_decoder_null_guards_and_handle_ownership
        unsafe { write_err_msg(out_err_msg, "Float64") };
        return DEC_ERR_INVALID_VALUE;
    }
    // SAFETY: Caller guarantees `dec` is a live `RtCodecHandle`.
    // KANI: proof_codec_decoder_null_guards_and_handle_ownership
    let h = unsafe { &*dec };
    let doc = h.doc.lock().unwrap_or_else(|e| e.into_inner());
    match doc.nodes.get(h.index) {
        Some(CodecNode::Float(f)) => {
            // SAFETY: Caller guarantees `out_val` is writable when non-null.
            // KANI: proof_codec_decoder_null_guards_and_handle_ownership
            unsafe { write_out_slot(out_val, *f) };
            DEC_OK
        }
        Some(CodecNode::Int(n)) => {
            // SAFETY: Caller guarantees `out_val` is writable when non-null.
            // KANI: proof_codec_decoder_null_guards_and_handle_ownership
            unsafe { write_out_slot(out_val, *n as f64) };
            DEC_OK
        }
        _ => {
            // SAFETY: Caller guarantees `out_err_msg` is writable when non-null.
            // KANI: proof_codec_decoder_null_guards_and_handle_ownership
            unsafe { write_err_msg(out_err_msg, "Float64") };
            DEC_ERR_INVALID_VALUE
        }
    }
}

/// Returns the length of a JSON/Tiny array node in `*out_len`, or `DEC_ERR_INVALID_VALUE`.
///
/// # Safety
/// - `dec` must be a live `RtCodecHandle`.
/// - `out_len` and `out_err_msg`, if non-null, must point to writable storage.
#[unsafe(no_mangle)]
// KANI: proof_codec_decoder_null_guards_and_handle_ownership
pub unsafe extern "C" fn rt_codec_dec_list_len(
    dec: *mut RtCodecHandle,
    out_len: *mut i64,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    if dec.is_null() {
        // SAFETY: Caller guarantees `out_err_msg` is writable when non-null.
        // KANI: proof_codec_decoder_null_guards_and_handle_ownership
        unsafe { write_err_msg(out_err_msg, "Array") };
        return DEC_ERR_INVALID_VALUE;
    }
    // SAFETY: Caller guarantees `dec` is a live `RtCodecHandle`.
    // KANI: proof_codec_decoder_null_guards_and_handle_ownership
    let h = unsafe { &*dec };
    let doc = h.doc.lock().unwrap_or_else(|e| e.into_inner());
    match doc.nodes.get(h.index) {
        Some(CodecNode::Array(elems)) => {
            // SAFETY: Caller guarantees `out_len` is writable when non-null.
            // KANI: proof_codec_decoder_null_guards_and_handle_ownership
            unsafe { write_out_slot(out_len, elems.len() as i64) };
            DEC_OK
        }
        _ => {
            // SAFETY: Caller guarantees `out_err_msg` is writable when non-null.
            // KANI: proof_codec_decoder_null_guards_and_handle_ownership
            unsafe { write_err_msg(out_err_msg, "Array") };
            DEC_ERR_INVALID_VALUE
        }
    }
}

/// Returns an arena-owned child `Decoder` handle for element `index` of a JSON/Tiny array,
/// or null if out of bounds or not an array.
///
/// # Safety
/// `dec` must be null or a live `RtCodecHandle`.
#[unsafe(no_mangle)]
// KANI: proof_codec_decoder_null_guards_and_handle_ownership
pub unsafe extern "C" fn rt_codec_dec_list_elem(
    dec: *mut RtCodecHandle,
    index: i64,
) -> *mut RtCodecHandle {
    if dec.is_null() || index < 0 {
        return std::ptr::null_mut();
    }
    let idx = index as usize;
    // SAFETY: Caller guarantees `dec` is a live `RtCodecHandle`.
    // KANI: proof_codec_decoder_null_guards_and_handle_ownership
    let h = unsafe { &*dec };
    let mut doc = h.doc.lock().unwrap_or_else(|e| e.into_inner());
    let child_idx = match doc.nodes.get(h.index) {
        Some(CodecNode::Array(elems)) => elems.get(idx).copied(),
        _ => None,
    };
    let Some(cidx) = child_idx else {
        return std::ptr::null_mut();
    };
    let child_ptr = Box::into_raw(Box::new(RtCodecHandle {
        doc: Arc::clone(&h.doc),
        index: cidx,
    }));
    doc.child_handles.push(OwnedCodecHandle(child_ptr));
    child_ptr
}

/// Returns the number of entries in a JSON/Tiny object node when decoding `[String: V]`,
/// without registering an `OpenedRecord` (so arbitrary map keys are permitted).
///
/// # Safety
/// - `dec` must be a live `RtCodecHandle`.
/// - `out_len` and `out_err_msg`, if non-null, must point to writable storage.
#[unsafe(no_mangle)]
// KANI: proof_codec_decoder_null_guards_and_handle_ownership
pub unsafe extern "C" fn rt_codec_dec_map_len(
    dec: *mut RtCodecHandle,
    out_len: *mut i64,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    if dec.is_null() {
        // SAFETY: Caller guarantees `out_err_msg` is writable when non-null.
        // KANI: proof_codec_decoder_null_guards_and_handle_ownership
        unsafe { write_err_msg(out_err_msg, "Dictionary") };
        return DEC_ERR_INVALID_VALUE;
    }
    // SAFETY: Caller guarantees `dec` is a live `RtCodecHandle`.
    // KANI: proof_codec_decoder_null_guards_and_handle_ownership
    let h = unsafe { &*dec };
    let doc = h.doc.lock().unwrap_or_else(|e| e.into_inner());
    match doc.nodes.get(h.index) {
        Some(CodecNode::Object { keys, .. }) => {
            // SAFETY: Caller guarantees `out_len` is writable when non-null.
            // KANI: proof_codec_decoder_null_guards_and_handle_ownership
            unsafe { write_out_slot(out_len, keys.len() as i64) };
            DEC_OK
        }
        _ => {
            // SAFETY: Caller guarantees `out_err_msg` is writable when non-null.
            // KANI: proof_codec_decoder_null_guards_and_handle_ownership
            unsafe { write_err_msg(out_err_msg, "Dictionary") };
            DEC_ERR_INVALID_VALUE
        }
    }
}

/// Returns the `index`-th key of a JSON/Tiny object node as a newly allocated Finch `String`.
///
/// # Safety
/// `dec` must be null or a live `RtCodecHandle`.
#[unsafe(no_mangle)]
// KANI: proof_codec_decoder_null_guards_and_handle_ownership
pub unsafe extern "C" fn rt_codec_dec_map_key(
    dec: *mut RtCodecHandle,
    index: i64,
) -> *mut BufferHeader {
    if dec.is_null() || index < 0 {
        return EMPTY_BUFFER_HANDLE;
    }
    let idx = index as usize;
    // SAFETY: Caller guarantees `dec` is a live `RtCodecHandle`.
    // KANI: proof_codec_decoder_null_guards_and_handle_ownership
    let h = unsafe { &*dec };
    let doc = h.doc.lock().unwrap_or_else(|e| e.into_inner());
    match doc.nodes.get(h.index) {
        Some(CodecNode::Object { keys, .. }) => keys
            .get(idx)
            .map_or(EMPTY_BUFFER_HANDLE, |k| alloc_finch_str(k)),
        _ => EMPTY_BUFFER_HANDLE,
    }
}

/// Returns an arena-owned child `Decoder` handle for the `index`-th entry's value in a
/// JSON/Tiny object node, or null if out of bounds or not an object.
///
/// # Safety
/// `dec` must be null or a live `RtCodecHandle`.
#[unsafe(no_mangle)]
// KANI: proof_codec_decoder_null_guards_and_handle_ownership
pub unsafe extern "C" fn rt_codec_dec_map_val(
    dec: *mut RtCodecHandle,
    index: i64,
) -> *mut RtCodecHandle {
    if dec.is_null() || index < 0 {
        return std::ptr::null_mut();
    }
    let idx = index as usize;
    // SAFETY: Caller guarantees `dec` is a live `RtCodecHandle`.
    // KANI: proof_codec_decoder_null_guards_and_handle_ownership
    let h = unsafe { &*dec };
    let mut doc = h.doc.lock().unwrap_or_else(|e| e.into_inner());
    let child_idx = match doc.nodes.get(h.index) {
        Some(CodecNode::Object { keys, entries, .. }) => {
            keys.get(idx).and_then(|k| entries.get(k).copied())
        }
        _ => None,
    };
    let Some(cidx) = child_idx else {
        return std::ptr::null_mut();
    };
    let child_ptr = Box::into_raw(Box::new(RtCodecHandle {
        doc: Arc::clone(&h.doc),
        index: cidx,
    }));
    doc.child_handles.push(OwnedCodecHandle(child_ptr));
    child_ptr
}

/// Returns `1` if `dec` currently points at JSON/Tiny `null`, `0` otherwise.
///
/// # Safety
/// `dec` must be null or a live `RtCodecHandle`.
#[unsafe(no_mangle)]
// KANI: proof_codec_decoder_null_guards_and_handle_ownership
pub unsafe extern "C" fn rt_codec_dec_is_null(dec: *mut RtCodecHandle) -> u8 {
    if dec.is_null() {
        return 0;
    }
    // SAFETY: Caller guarantees `dec` is a live `RtCodecHandle`.
    // KANI: proof_codec_decoder_null_guards_and_handle_ownership
    let h = unsafe { &*dec };
    let doc = h.doc.lock().unwrap_or_else(|e| e.into_inner());
    u8::from(matches!(doc.nodes.get(h.index), Some(CodecNode::Null)))
}

/// Looks up `name` in `rec`, marks `name` as visited, and returns a child `Decoder` handle
/// (or null if `name` is absent).
///
/// # Safety
/// - `rec` must be a live record decoder handle returned by `rt_codec_dec_record`.
/// - `name` must be null or a valid Finch `String` handle.
#[unsafe(no_mangle)]
// KANI: proof_codec_decoder_null_guards_and_handle_ownership
pub unsafe extern "C" fn rt_codec_rec_field_decoder(
    rec: *mut RtCodecHandle,
    name: *const BufferHeader,
) -> *mut RtCodecHandle {
    if rec.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: Caller guarantees `rec` is a live `RtCodecHandle`.
    // KANI: proof_codec_decoder_null_guards_and_handle_ownership
    let h = unsafe { &*rec };
    // SAFETY: Caller guarantees `name` is a valid Finch `String` handle.
    let key = unsafe { read_finch_string(name) };
    let mut doc = h.doc.lock().unwrap_or_else(|e| e.into_inner());
    let Some(opened) = doc.opened_records.get_mut(h.index) else {
        return std::ptr::null_mut();
    };
    let node_idx = opened.node_idx;
    opened.visited.insert(key.clone());

    let child_idx = match doc.nodes.get(node_idx) {
        Some(CodecNode::Object { entries, .. }) => entries.get(&key).copied(),
        _ => None,
    };
    let Some(cidx) = child_idx else {
        return std::ptr::null_mut();
    };
    let child_ptr = Box::into_raw(Box::new(RtCodecHandle {
        doc: Arc::clone(&h.doc),
        index: cidx,
    }));
    doc.child_handles.push(OwnedCodecHandle(child_ptr));
    child_ptr
}

/// Verifies that every key in every opened record under `root_dec` was visited.
/// Returns `-1` if clean, or `1` (`unknownKey`) writing the first unvisited key to `*out_err_msg`.
///
/// # Safety
/// - `root_dec` must be null or a live root handle returned by `rt_codec_parse_*`.
/// - `out_err_msg`, if non-null, must point to writable storage.
#[unsafe(no_mangle)]
// KANI: proof_codec_decoder_null_guards_and_handle_ownership
pub unsafe extern "C" fn rt_codec_dec_check_unknown(
    root_dec: *mut RtCodecHandle,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    if root_dec.is_null() {
        return DEC_OK;
    }
    // SAFETY: Caller guarantees `root_dec` is a live `RtCodecHandle`.
    // KANI: proof_codec_decoder_null_guards_and_handle_ownership
    let h = unsafe { &*root_dec };
    let doc = h.doc.lock().unwrap_or_else(|e| e.into_inner());
    for opened in &doc.opened_records {
        if let Some(CodecNode::Object { keys, .. }) = doc.nodes.get(opened.node_idx) {
            for k in keys {
                if !opened.visited.contains(k) {
                    // SAFETY: Caller guarantees `out_err_msg` is writable when non-null.
                    unsafe { write_err_msg(out_err_msg, k) };
                    return DEC_ERR_UNKNOWN_KEY;
                }
            }
        }
    }
    DEC_OK
}

/// Frees the root decoder handle and all arena-allocated child handles.
///
/// # Safety
/// `root_dec` must be null or a live root handle returned by `rt_codec_parse_*` (consumed once).
#[unsafe(no_mangle)]
// KANI: proof_codec_decoder_null_guards_and_handle_ownership
pub unsafe extern "C" fn rt_codec_dec_free(root_dec: *mut RtCodecHandle) {
    if root_dec.is_null() {
        return;
    }
    // SAFETY: Caller transfers ownership of `root_dec` allocated by `rt_codec_parse_*`.
    // KANI: proof_codec_decoder_null_guards_and_handle_ownership
    let root = unsafe { Box::from_raw(root_dec) };
    // Break the `CodecDoc -> child RtCodecHandle -> Arc<Mutex<CodecDoc>>` reference
    // cycle deterministically before dropping `root` so zero arena memory leaks.
    let children = {
        let mut doc = root.doc.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut doc.child_handles)
    };
    for child in children {
        // SAFETY: Every pointer in `child_handles` was created by `Box::into_raw`
        // for this document arena and is reclaimed exactly once here.
        unsafe { drop(Box::from_raw(child.0)) };
    }
    drop(root);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collections::string::{string_as_str, string_from_str};
    use finch_abi::EMPTY_BUFFER_HANDLE;

    #[test]
    fn codec_handles_null_and_empty_inputs_without_panicking() {
        let mut out_rec: *mut RtCodecHandle = std::ptr::null_mut();
        let mut out_err: *mut BufferHeader = EMPTY_BUFFER_HANDLE;
        let mut out_int: i64 = 0;
        let mut out_str: *mut BufferHeader = EMPTY_BUFFER_HANDLE;
        let mut out_bool: u8 = 0;

        // SAFETY: Null decoder handles and valid out pointers are explicitly supported.
        unsafe {
            assert_eq!(
                rt_codec_dec_record(
                    std::ptr::null_mut(),
                    EMPTY_BUFFER_HANDLE,
                    &mut out_rec,
                    &mut out_err,
                ),
                DEC_ERR_INVALID_VALUE
            );
            crate::arc::header::rt_rc_dec(out_err.cast());
            out_err = EMPTY_BUFFER_HANDLE;
            assert_eq!(
                rt_codec_dec_integer(std::ptr::null_mut(), &mut out_int, &mut out_err),
                DEC_ERR_INVALID_VALUE
            );
            crate::arc::header::rt_rc_dec(out_err.cast());
            out_err = EMPTY_BUFFER_HANDLE;
            assert_eq!(
                rt_codec_dec_string(std::ptr::null_mut(), &mut out_str, &mut out_err),
                DEC_ERR_INVALID_VALUE
            );
            crate::arc::header::rt_rc_dec(out_err.cast());
            out_err = EMPTY_BUFFER_HANDLE;
            assert_eq!(
                rt_codec_dec_boolean(std::ptr::null_mut(), &mut out_bool, &mut out_err),
                DEC_ERR_INVALID_VALUE
            );
            crate::arc::header::rt_rc_dec(out_err.cast());
            out_err = EMPTY_BUFFER_HANDLE;
            assert_eq!(rt_codec_dec_is_null(std::ptr::null_mut()), 0);
            assert!(
                rt_codec_rec_field_decoder(std::ptr::null_mut(), EMPTY_BUFFER_HANDLE).is_null()
            );
            assert_eq!(
                rt_codec_dec_check_unknown(std::ptr::null_mut(), &mut out_err),
                DEC_OK
            );
            rt_codec_dec_free(std::ptr::null_mut());
        }
    }

    #[test]
    fn codec_recovers_from_poisoned_document_mutex() {
        let input = string_from_str(r#"{"x": 42, "ok": true, "s": "hi"}"#);
        let mut root_dec: *mut RtCodecHandle = std::ptr::null_mut();
        let mut err_msg: *mut BufferHeader = EMPTY_BUFFER_HANDLE;

        // SAFETY: `input` is a live Finch String handle and out pointers are valid.
        let status = unsafe { rt_codec_parse_json(input, &mut root_dec, &mut err_msg) };
        assert_eq!(status, DEC_OK);
        assert!(!root_dec.is_null());

        // Poison the document's internal Mutex on a separate thread.
        // SAFETY: `root_dec` is a valid live handle returned by `rt_codec_parse_json`.
        let doc_arc = unsafe { Arc::clone(&(*root_dec).doc) };
        let _ = std::thread::spawn(move || {
            let _guard = doc_arc.lock().unwrap();
            panic!("intentional poison for codec recovery test");
        })
        .join();
        // SAFETY: `root_dec` is still live.
        assert!(unsafe { (*root_dec).doc.is_poisoned() });

        let rec_name = string_from_str("Payload");
        let mut rec: *mut RtCodecHandle = std::ptr::null_mut();
        let mut int_val: i64 = 0;
        // SAFETY: All handles are live and out pointers are valid.
        unsafe {
            assert_eq!(
                rt_codec_dec_record(root_dec, rec_name, &mut rec, &mut err_msg),
                DEC_OK
            );
            assert!(!rec.is_null());
            let key_x = string_from_str("x");
            let x_dec = rt_codec_rec_field_decoder(rec, key_x);
            assert!(!x_dec.is_null());
            assert_eq!(rt_codec_dec_is_null(x_dec), 0);
            assert_eq!(
                rt_codec_dec_integer(x_dec, &mut int_val, &mut err_msg),
                DEC_OK
            );
            assert_eq!(int_val, 42);
            rt_codec_dec_free(root_dec);
            crate::arc::header::rt_rc_dec(key_x.cast());
            crate::arc::header::rt_rc_dec(rec_name.cast());
            crate::arc::header::rt_rc_dec(input.cast());
        }
    }

    #[test]
    fn codec_float_list_and_map_round_trip() {
        let mut err_msg: *mut BufferHeader = EMPTY_BUFFER_HANDLE;
        // SAFETY: All codec encoder/decoder handles and output slots are valid and freed once.
        unsafe {
            let enc = rt_codec_enc_new(0);
            assert_eq!(rt_codec_enc_begin_list(enc, &mut err_msg), ENC_OK);
            rt_codec_enc_list_elem(enc);
            assert_eq!(rt_codec_enc_float(enc, 1.5, &mut err_msg), ENC_OK);
            rt_codec_enc_list_elem(enc);
            assert_eq!(rt_codec_enc_float(enc, -0.0, &mut err_msg), ENC_OK);
            rt_codec_enc_list_elem(enc);
            assert_eq!(rt_codec_enc_integer(enc, 7, &mut err_msg), ENC_OK);
            assert_eq!(rt_codec_enc_end_list(enc, &mut err_msg), ENC_OK);
            assert_eq!(rt_codec_enc_float(enc, f64::INFINITY, &mut err_msg), 0);
            assert_ne!(err_msg, EMPTY_BUFFER_HANDLE);
            crate::arc::header::rt_rc_dec(err_msg.cast());
            err_msg = EMPTY_BUFFER_HANDLE;

            let json = rt_codec_enc_finish(enc);
            assert_eq!(string_as_str(json), "[1.5,0.0,7]");

            let mut root: *mut RtCodecHandle = std::ptr::null_mut();
            assert_eq!(rt_codec_parse_json(json, &mut root, &mut err_msg), DEC_OK);
            let mut len: i64 = -1;
            assert_eq!(rt_codec_dec_list_len(root, &mut len, &mut err_msg), DEC_OK);
            assert_eq!(len, 3);
            assert!(rt_codec_dec_list_elem(root, -1).is_null());
            assert!(rt_codec_dec_list_elem(root, 3).is_null());

            let mut f0 = 0.0f64;
            let mut f2 = 0.0f64;
            assert_eq!(
                rt_codec_dec_float(rt_codec_dec_list_elem(root, 0), &mut f0, &mut err_msg),
                DEC_OK
            );
            assert_eq!(
                rt_codec_dec_float(rt_codec_dec_list_elem(root, 2), &mut f2, &mut err_msg),
                DEC_OK
            );
            assert_eq!(f0, 1.5);
            assert_eq!(f2, 7.0);
            rt_codec_dec_free(root);
            crate::arc::header::rt_rc_dec(json.cast());

            let map_json = string_from_str(r#"{"a":2,"b":3.25}"#);
            let mut mroot: *mut RtCodecHandle = std::ptr::null_mut();
            assert_eq!(
                rt_codec_parse_json(map_json, &mut mroot, &mut err_msg),
                DEC_OK
            );
            let mut mlen: i64 = -1;
            assert_eq!(rt_codec_dec_map_len(mroot, &mut mlen, &mut err_msg), DEC_OK);
            assert_eq!(mlen, 2);
            let k0 = rt_codec_dec_map_key(mroot, 0);
            let k1 = rt_codec_dec_map_key(mroot, 1);
            assert_eq!(string_as_str(k0), "a");
            assert_eq!(string_as_str(k1), "b");
            let mut mv1 = 0.0f64;
            assert_eq!(
                rt_codec_dec_float(rt_codec_dec_map_val(mroot, 1), &mut mv1, &mut err_msg),
                DEC_OK
            );
            assert_eq!(mv1, 3.25);
            assert_eq!(rt_codec_dec_map_key(mroot, 99), EMPTY_BUFFER_HANDLE);
            assert!(rt_codec_dec_map_val(mroot, -1).is_null());
            assert_eq!(rt_codec_dec_check_unknown(mroot, &mut err_msg), DEC_OK);
            rt_codec_dec_free(mroot);
            crate::arc::header::rt_rc_dec(k0.cast());
            crate::arc::header::rt_rc_dec(k1.cast());
            crate::arc::header::rt_rc_dec(map_json.cast());
        }
    }
}
