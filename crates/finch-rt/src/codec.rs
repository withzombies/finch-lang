//! Native runtime `Json` (strict RFC 8259) and `Tiny` (`Name{k=v;}`) encoder,
//! parser, and `Decoder`/`RecordDecoder` arena supporting both synthesized and
//! handwritten `Encode`/`Decode` implementations (`guide/src/stdlib/codecs.md#encode-and-decode`,
//! `guide/src/stdlib/codecs.md#decoder-and-recorddecoder`, `guide/src/json-and-rust-interop.md#synthesizing-encode-decode-and-debug`).

#[cfg(kani)]
use crate::kani_proofs::codec_handles::ArenaLock as Mutex;
use std::collections::{HashMap, HashSet};
use std::mem::MaybeUninit;
#[cfg(not(kani))]
use std::sync::Mutex;
use std::sync::{Arc, Weak};

use finch_abi::{BufferHeader, EMPTY_BUFFER_HANDLE};

use crate::collections::string::string_from_str as alloc_finch_str;
use crate::ffi::{borrow_finch_string, write_out_slot};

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
    push_json_string(&mut out, input);
    out
}

// Encode field names and values directly into the encoder's existing buffer.
fn push_json_string(out: &mut String, input: &str) {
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
    // KANI: proof_codec_string_helpers_and_null_guards
    let text = unsafe { borrow_finch_string(&s) };
    let quoted = escape_json_string(text);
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
    // KANI: proof_codec_string_helpers_and_null_guards
    let rec_name = unsafe { borrow_finch_string(&name) };
    if e.is_tiny {
        if !is_valid_tiny_ident(rec_name) {
            // SAFETY: Caller guarantees `out_err_msg` is writable when non-null.
            // KANI: proof_codec_string_helpers_and_null_guards
            unsafe { write_err_msg(out_err_msg, rec_name) };
            return ENC_ERR_UNSUPPORTED_NAME;
        }
        e.buf.push_str(rec_name);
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
    // KANI: proof_codec_string_helpers_and_null_guards
    let field_name = unsafe { borrow_finch_string(&name) };
    if e.is_tiny {
        if !is_valid_tiny_ident(field_name) {
            // SAFETY: Caller guarantees `out_err_msg` is writable when non-null.
            // KANI: proof_codec_string_helpers_and_null_guards
            unsafe { write_err_msg(out_err_msg, field_name) };
            return ENC_ERR_UNSUPPORTED_NAME;
        }
        if let Some(first) = e.record_stack.last_mut() {
            *first = false;
        }
        e.buf.push_str(field_name);
        e.buf.push('=');
    } else {
        if let Some(first) = e.record_stack.last_mut() {
            if !*first {
                e.buf.push(',');
            }
            *first = false;
        }
        push_json_string(&mut e.buf, field_name);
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
    // KANI: proof_codec_string_helpers_and_null_guards
    let s = unsafe { borrow_finch_string(&value) };
    push_json_string(&mut e.buf, s);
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
    // Opening the same object again starts an independent visit set.
    visited: HashSet<usize>,
    _handle: Arc<RtCodecHandle>,
}

struct CodecDoc {
    nodes: Vec<CodecNode>,
    arena: Mutex<DecoderArena>,
}

struct DecoderArena {
    // Parser indices are dense and stable. A field and a map entry that
    // name the same node share its handle. Unvisited nodes need no handle.
    values: Vec<Option<Arc<RtCodecHandle>>>,
    opened_records: Vec<OpenedRecord>,
}

pub(crate) enum Document<T> {
    Root(Arc<T>),
    Child(Weak<T>),
}

impl<T> Document<T> {
    pub(crate) fn child(doc: &Arc<T>) -> Self {
        Self::Child(Arc::downgrade(doc))
    }

    pub(crate) fn get(&self) -> Option<Arc<T>> {
        match self {
            Self::Root(doc) => Some(Arc::clone(doc)),
            Self::Child(doc) => doc.upgrade(),
        }
    }
}

/// The caller owns only the root. Its document keeps every child alive
/// through the last call. No child can keep the document alive in return.
pub struct RtCodecHandle {
    doc: Document<CodecDoc>,
    /// Index in `nodes` for a value or in `opened_records` for a record.
    index: usize,
}

impl RtCodecHandle {
    fn root(nodes: Vec<CodecNode>, index: usize) -> Self {
        let doc = CodecDoc {
            arena: Mutex::new(DecoderArena {
                values: vec![None; nodes.len()],
                opened_records: Vec::new(),
            }),
            nodes,
        };
        Self {
            doc: Document::Root(Arc::new(doc)),
            index,
        }
    }

    fn child(doc: &Arc<CodecDoc>, index: usize) -> Arc<Self> {
        Arc::new(Self {
            doc: Document::child(doc),
            index,
        })
    }
}

// Retain the allocation behind each published pointer until the entire
// arena goes away. Moving an Arc does not move or reborrow its pointee.
// The ABI takes mutable pointers but every published handle is read-only.
pub(crate) fn cached_value<T>(
    slots: &mut [Option<Arc<T>>],
    index: usize,
    create: impl FnOnce(usize) -> Arc<T>,
) -> *mut T {
    let Some(slot) = slots.get_mut(index) else {
        return std::ptr::null_mut();
    };
    let handle = slot.get_or_insert_with(|| create(index));
    Arc::as_ptr(handle).cast_mut()
}

impl DecoderArena {
    fn value(&mut self, doc: &Arc<CodecDoc>, index: usize) -> *mut RtCodecHandle {
        cached_value(&mut self.values, index, |i| RtCodecHandle::child(doc, i))
    }

    fn open(&mut self, doc: &Arc<CodecDoc>, node_idx: usize) -> *mut RtCodecHandle {
        let handle = RtCodecHandle::child(doc, self.opened_records.len());
        let borrowed = Arc::as_ptr(&handle).cast_mut();
        self.opened_records.push(OpenedRecord {
            node_idx,
            visited: HashSet::new(),
            _handle: handle,
        });
        borrowed
    }
}

impl CodecDoc {
    fn with_arena<R>(&self, f: impl FnOnce(&mut DecoderArena) -> R) -> R {
        let mut arena = self.arena.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut arena)
    }
}

/// # Safety
/// The caller keeps the decoder root alive throughout this call. A non-null
/// handle must come from that root and is only read through the ABI.
// SAFETY: The root owns all published child handles until teardown.
// KANI: proof_codec_integer_root
#[cfg_attr(kani, kani::requires(handle.is_null() || (handle.is_aligned() && kani::mem::is_inbounds(handle))))]
unsafe fn decoder(handle: *const RtCodecHandle) -> Option<(Arc<CodecDoc>, usize)> {
    // SAFETY: The enclosing call borrows a live root or child.
    // KANI: proof_codec_integer_root
    let handle = unsafe { handle.as_ref()? };
    Some((handle.doc.get()?, handle.index))
}

#[derive(Debug)]
enum ParseErr {
    Syntax(String),
    DuplicateKey(String),
}

pub(crate) mod parser;

type Parsed = Result<(Vec<CodecNode>, usize), ParseErr>;

fn finish_parse(
    parsed: Parsed,
    decoder: Option<&mut MaybeUninit<*mut RtCodecHandle>>,
    error: Option<&mut MaybeUninit<*mut BufferHeader>>,
) -> i32 {
    match parsed {
        Ok((nodes, root_idx)) => {
            if let Some(slot) = decoder {
                let root = RtCodecHandle::root(nodes, root_idx);
                slot.write(Box::into_raw(Box::new(root)));
            }
            PARSE_OK
        }
        Err(err) => {
            let (status, msg) = match err {
                ParseErr::Syntax(msg) => (PARSE_ERR_SYNTAX, msg),
                ParseErr::DuplicateKey(key) => (PARSE_ERR_DUPLICATE_KEY, key),
            };
            if let Some(slot) = error {
                slot.write(alloc_finch_str(&msg));
            }
            status
        }
    }
}

/// # Safety
/// Non-null result slots must be writable for a pointer. They need not be
/// initialized or disjoint because only the chosen result is borrowed.
// SAFETY: The ABI caller provides the selected output slot.
// KANI: proof_codec_integer_root
#[cfg_attr(kani, kani::requires(parsed.is_err() || out_dec.is_null() || kani::mem::can_write(out_dec)))]
#[cfg_attr(kani, kani::requires(parsed.is_ok() || out_err_msg.is_null() || kani::mem::can_write(out_err_msg)))]
unsafe fn publish_parse(
    parsed: Parsed,
    out_dec: *mut *mut RtCodecHandle,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    let (decoder, error) = if parsed.is_ok() {
        // SAFETY: On success a non-null decoder slot accepts one pointer.
        // KANI: proof_codec_integer_root
        (unsafe { out_dec.cast::<MaybeUninit<_>>().as_mut() }, None)
    } else {
        // SAFETY: On failure a non-null error slot accepts one pointer.
        // KANI: proof_codec_empty_input
        (None, unsafe {
            out_err_msg.cast::<MaybeUninit<_>>().as_mut()
        })
    };
    finish_parse(parsed, decoder, error)
}

/// Strictly parses an RFC 8259 JSON string into a runtime decoder handle.
///
/// # Safety
/// - `input` must be null or a valid live Finch `String` handle.
/// - `out_dec` and `out_err_msg`, if non-null, must point to writable storage.
#[unsafe(no_mangle)]
// KANI: proof_codec_empty_input
pub unsafe extern "C" fn rt_codec_parse_json(
    input: *const BufferHeader,
    out_dec: *mut *mut RtCodecHandle,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: The optional string is live until the parse is complete.
    // KANI: proof_codec_empty_input
    let parsed = parser::json(unsafe { borrow_finch_string(&input) });
    // SAFETY: The ABI provides writable optional output slots.
    // KANI: proof_codec_empty_input
    unsafe { publish_parse(parsed, out_dec, out_err_msg) }
}

/// Strictly parses a `Tiny` (`Name{k=v;}`) string into a runtime decoder handle.
///
/// # Safety
/// - `input` must be null or a valid live Finch `String` handle.
/// - `out_dec` and `out_err_msg`, if non-null, must point to writable storage.
#[unsafe(no_mangle)]
// KANI: proof_codec_empty_input
pub unsafe extern "C" fn rt_codec_parse_tiny(
    input: *const BufferHeader,
    out_dec: *mut *mut RtCodecHandle,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: The optional string is live until the parse is complete.
    // KANI: proof_codec_empty_input
    let parsed = parser::tiny(unsafe { borrow_finch_string(&input) });
    // SAFETY: The ABI provides writable optional output slots.
    // KANI: proof_codec_empty_input
    unsafe { publish_parse(parsed, out_dec, out_err_msg) }
}

/// Opens a record decoder on `dec` (`Decoder.record`).
///
/// # Safety
/// - `dec` must be null or a live decoder borrowed from a parsed document.
/// - `name` must be null or a valid Finch `String` handle.
/// - `out_rec` and `out_err_msg`, if non-null, must point to writable storage.
#[unsafe(no_mangle)]
// KANI: proof_codec_null_outputs
pub unsafe extern "C" fn rt_codec_dec_record(
    dec: *mut RtCodecHandle,
    name: *const BufferHeader,
    out_rec: *mut *mut RtCodecHandle,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: The caller keeps this handle's root live for the read.
    // KANI: proof_codec_null_outputs
    let Some((doc, node)) = (unsafe { decoder(dec) }) else {
        // SAFETY: Caller guarantees `out_err_msg` is writable when non-null.
        // KANI: proof_codec_null_outputs
        unsafe { write_err_msg(out_err_msg, "null decoder") };
        return DEC_ERR_INVALID_VALUE;
    };
    // SAFETY: Caller guarantees `name` is a valid Finch `String` handle.
    // KANI: proof_codec_string_helpers_and_null_guards
    let expected_name = unsafe { borrow_finch_string(&name) };
    let is_valid_obj = match doc.nodes.get(node) {
        Some(CodecNode::Object { type_name, .. }) => {
            !matches!(type_name, Some(actual) if !expected_name.is_empty() && actual != expected_name)
        }
        _ => false,
    };
    if !is_valid_obj {
        // SAFETY: Caller guarantees `out_err_msg` is writable when non-null.
        // KANI: proof_codec_decoder_null_guards_and_handle_ownership
        unsafe { write_err_msg(out_err_msg, expected_name) };
        return DEC_ERR_INVALID_VALUE;
    }
    let rec_ptr = doc.with_arena(|arena| arena.open(&doc, node));
    // SAFETY: The optional record slot accepts one borrowed handle.
    // KANI: proof_codec_decoder_null_guards_and_handle_ownership
    unsafe { write_out_slot(out_rec, rec_ptr) };
    DEC_OK
}

/// Decodes an integer from `dec` (`Decoder.integer`).
///
/// # Safety
/// - `dec` must be null or a live `RtCodecHandle`.
/// - `out_val` and `out_err_msg`, if non-null, must point to writable storage.
#[unsafe(no_mangle)]
// KANI: proof_codec_integer_root
pub unsafe extern "C" fn rt_codec_dec_integer(
    dec: *mut RtCodecHandle,
    out_val: *mut i64,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: The caller keeps the handle live and provides valid optional output slots.
    // KANI: proof_codec_integer_root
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
    let handle = unsafe { decoder(dec) };
    let number = handle.and_then(|(doc, node)| match doc.nodes.get(node) {
        Some(CodecNode::Int(n)) => Some(*n),
        _ => None,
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
/// - `dec` must be null or a live `RtCodecHandle`.
/// - `out_val` and `out_err_msg`, if non-null, must point to writable storage.
#[unsafe(no_mangle)]
// KANI: proof_codec_null_outputs
pub unsafe extern "C" fn rt_codec_dec_string(
    dec: *mut RtCodecHandle,
    out_val: *mut *mut BufferHeader,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: The caller keeps this handle's root live for the read.
    // KANI: proof_codec_null_outputs
    let Some((doc, node)) = (unsafe { decoder(dec) }) else {
        // SAFETY: Caller guarantees `out_err_msg` is writable when non-null.
        // KANI: proof_codec_null_outputs
        unsafe { write_err_msg(out_err_msg, "String") };
        return DEC_ERR_INVALID_VALUE;
    };
    match doc.nodes.get(node) {
        Some(CodecNode::Str(s)) => {
            if !out_val.is_null() {
                let out = alloc_finch_str(s);
                // SAFETY: Caller guarantees `out_val` is writable when non-null.
                // KANI: proof_codec_decoder_null_guards_and_handle_ownership
                unsafe { write_out_slot(out_val, out) };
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
/// - `dec` must be null or a live `RtCodecHandle`.
/// - `out_val` and `out_err_msg`, if non-null, must point to writable storage.
#[unsafe(no_mangle)]
// KANI: proof_codec_null_outputs
pub unsafe extern "C" fn rt_codec_dec_boolean(
    dec: *mut RtCodecHandle,
    out_val: *mut u8,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: The caller keeps this handle's root live for the read.
    // KANI: proof_codec_null_outputs
    let Some((doc, node)) = (unsafe { decoder(dec) }) else {
        // SAFETY: Caller guarantees `out_err_msg` is writable when non-null.
        // KANI: proof_codec_null_outputs
        unsafe { write_err_msg(out_err_msg, "Bool") };
        return DEC_ERR_INVALID_VALUE;
    };
    match doc.nodes.get(node) {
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
/// - `dec` must be null or a live `RtCodecHandle`.
/// - `out_val` and `out_err_msg`, if non-null, must point to writable storage.
#[unsafe(no_mangle)]
// KANI: proof_codec_decoder_null_guards_and_handle_ownership
pub unsafe extern "C" fn rt_codec_dec_float(
    dec: *mut RtCodecHandle,
    out_val: *mut f64,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: The caller keeps this handle's root live for the read.
    // KANI: proof_codec_decoder_null_guards_and_handle_ownership
    let Some((doc, node)) = (unsafe { decoder(dec) }) else {
        // SAFETY: Caller guarantees `out_err_msg` is writable when non-null.
        // KANI: proof_codec_decoder_null_guards_and_handle_ownership
        unsafe { write_err_msg(out_err_msg, "Float64") };
        return DEC_ERR_INVALID_VALUE;
    };
    match doc.nodes.get(node) {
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
/// - `dec` must be null or a live `RtCodecHandle`.
/// - `out_len` and `out_err_msg`, if non-null, must point to writable storage.
#[unsafe(no_mangle)]
// KANI: proof_codec_decoder_null_guards_and_handle_ownership
pub unsafe extern "C" fn rt_codec_dec_list_len(
    dec: *mut RtCodecHandle,
    out_len: *mut i64,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: The caller keeps this handle's root live for the read.
    // KANI: proof_codec_decoder_null_guards_and_handle_ownership
    let Some((doc, node)) = (unsafe { decoder(dec) }) else {
        // SAFETY: Caller guarantees `out_err_msg` is writable when non-null.
        // KANI: proof_codec_decoder_null_guards_and_handle_ownership
        unsafe { write_err_msg(out_err_msg, "Array") };
        return DEC_ERR_INVALID_VALUE;
    };
    match doc.nodes.get(node) {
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

/// Finch indexes are signed. A negative index is never a collection offset.
pub(crate) fn indexed<T>(items: &[T], index: i64) -> Option<&T> {
    items.get(usize::try_from(index).ok()?)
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
    // SAFETY: The caller keeps this handle's root live for the read.
    // KANI: proof_codec_decoder_null_guards_and_handle_ownership
    let Some((doc, node)) = (unsafe { decoder(dec) }) else {
        return std::ptr::null_mut();
    };
    let child_idx = match doc.nodes.get(node) {
        Some(CodecNode::Array(elems)) => indexed(elems, index).copied(),
        _ => None,
    };
    let Some(cidx) = child_idx else {
        return std::ptr::null_mut();
    };
    doc.with_arena(|arena| arena.value(&doc, cidx))
}

/// Returns the number of entries in a JSON/Tiny object node when decoding `[String: V]`,
/// without registering an `OpenedRecord` (so arbitrary map keys are permitted).
///
/// # Safety
/// - `dec` must be null or a live `RtCodecHandle`.
/// - `out_len` and `out_err_msg`, if non-null, must point to writable storage.
#[unsafe(no_mangle)]
// KANI: proof_codec_decoder_null_guards_and_handle_ownership
pub unsafe extern "C" fn rt_codec_dec_map_len(
    dec: *mut RtCodecHandle,
    out_len: *mut i64,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: The caller keeps this handle's root live for the read.
    // KANI: proof_codec_decoder_null_guards_and_handle_ownership
    let Some((doc, node)) = (unsafe { decoder(dec) }) else {
        // SAFETY: Caller guarantees `out_err_msg` is writable when non-null.
        // KANI: proof_codec_decoder_null_guards_and_handle_ownership
        unsafe { write_err_msg(out_err_msg, "Dictionary") };
        return DEC_ERR_INVALID_VALUE;
    };
    match doc.nodes.get(node) {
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
    // SAFETY: The caller keeps this handle's root live for the read.
    // KANI: proof_codec_decoder_null_guards_and_handle_ownership
    let Some((doc, node)) = (unsafe { decoder(dec) }) else {
        return EMPTY_BUFFER_HANDLE;
    };
    match doc.nodes.get(node) {
        Some(CodecNode::Object { keys, .. }) => {
            indexed(keys, index).map_or(EMPTY_BUFFER_HANDLE, |k| alloc_finch_str(k))
        }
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
    // SAFETY: The caller keeps this handle's root live for the read.
    // KANI: proof_codec_decoder_null_guards_and_handle_ownership
    let Some((doc, node)) = (unsafe { decoder(dec) }) else {
        return std::ptr::null_mut();
    };
    let child_idx = match doc.nodes.get(node) {
        Some(CodecNode::Object { keys, entries, .. }) => {
            indexed(keys, index).and_then(|k| entries.get(k).copied())
        }
        _ => None,
    };
    let Some(cidx) = child_idx else {
        return std::ptr::null_mut();
    };
    doc.with_arena(|arena| arena.value(&doc, cidx))
}

/// Returns `1` if `dec` currently points at JSON/Tiny `null`, `0` otherwise.
///
/// # Safety
/// `dec` must be null or a live `RtCodecHandle`.
#[unsafe(no_mangle)]
// KANI: proof_codec_null_outputs
pub unsafe extern "C" fn rt_codec_dec_is_null(dec: *mut RtCodecHandle) -> u8 {
    // SAFETY: The caller keeps this handle's root live for the read.
    // KANI: proof_codec_null_outputs
    let Some((doc, node)) = (unsafe { decoder(dec) }) else {
        return 0;
    };
    u8::from(matches!(doc.nodes.get(node), Some(CodecNode::Null)))
}

/// Looks up `name` in `rec`, marks `name` as visited, and returns a child `Decoder` handle
/// (or null if `name` is absent).
///
/// # Safety
/// - `rec` must be null or a live record decoder returned by `rt_codec_dec_record`.
/// - `name` must be null or a valid Finch `String` handle.
#[unsafe(no_mangle)]
// KANI: proof_codec_null_outputs
pub unsafe extern "C" fn rt_codec_rec_field_decoder(
    rec: *mut RtCodecHandle,
    name: *const BufferHeader,
) -> *mut RtCodecHandle {
    // SAFETY: The caller keeps this handle's root live for the read.
    // KANI: proof_codec_null_outputs
    let Some((doc, record)) = (unsafe { decoder(rec) }) else {
        return std::ptr::null_mut();
    };
    // SAFETY: Caller guarantees `name` is a valid Finch `String` handle.
    // KANI: proof_codec_string_helpers_and_null_guards
    let key = unsafe { borrow_finch_string(&name) };
    doc.with_arena(|arena| {
        let Some(opened) = arena.opened_records.get_mut(record) else {
            return std::ptr::null_mut();
        };
        let Some(CodecNode::Object { entries, .. }) = doc.nodes.get(opened.node_idx) else {
            return std::ptr::null_mut();
        };
        let Some(&child) = entries.get(key) else {
            return std::ptr::null_mut();
        };
        opened.visited.insert(child);
        arena.value(&doc, child)
    })
}

/// Verifies that every key in every opened record under `root_dec` was visited.
/// Returns `-1` if clean, or `1` (`unknownKey`) writing the first unvisited key to `*out_err_msg`.
///
/// # Safety
/// - `root_dec` must be null or a live root handle returned by `rt_codec_parse_*`.
/// - `out_err_msg`, if non-null, must point to writable storage.
#[unsafe(no_mangle)]
// KANI: proof_codec_null_outputs
pub unsafe extern "C" fn rt_codec_dec_check_unknown(
    root_dec: *mut RtCodecHandle,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: The caller keeps this handle's root live for the read.
    // KANI: proof_codec_null_outputs
    let Some((doc, _)) = (unsafe { decoder(root_dec) }) else {
        return DEC_OK;
    };
    doc.with_arena(|arena| {
        for opened in &arena.opened_records {
            if let Some(CodecNode::Object { keys, entries, .. }) = doc.nodes.get(opened.node_idx) {
                if opened.visited.len() == keys.len() {
                    continue;
                }
                for k in keys {
                    if !entries.get(k).is_some_and(|id| opened.visited.contains(id)) {
                        // SAFETY: Caller guarantees `out_err_msg` is writable when non-null.
                        // KANI: proof_codec_decoder_null_guards_and_handle_ownership
                        unsafe { write_err_msg(out_err_msg, k) };
                        return DEC_ERR_UNKNOWN_KEY;
                    }
                }
            }
        }
        DEC_OK
    })
}

// A live child is readable but cannot transfer ownership of the document.
// The ABI caller still owes a unique, final handoff with no users in flight.
#[cfg(kani)]
fn root_or_null(handle: *const RtCodecHandle) -> bool {
    if handle.is_null() {
        return true;
    }
    if !handle.is_aligned() || !kani::mem::is_inbounds(handle) {
        return false;
    }
    // SAFETY: The caller still supplies an initialized handle. Kani can
    // check alignment and extent but cannot validate a Document enum.
    // KANI: proof_codec_integer_root
    matches!(unsafe { &(*handle).doc }, Document::Root(_))
}

/// Frees the root decoder handle and all arena-allocated child handles.
///
/// # Safety
/// `root_dec` must be null or the original root returned by `rt_codec_parse_*`,
/// consumed once after all uses of the root and its borrowed children end.
#[unsafe(no_mangle)]
// KANI: proof_codec_integer_root
#[cfg_attr(kani, kani::requires(root_or_null(root_dec)))]
pub unsafe extern "C" fn rt_codec_dec_free(root_dec: *mut RtCodecHandle) {
    if root_dec.is_null() {
        return;
    }
    // SAFETY: Caller transfers ownership of `root_dec` allocated by `rt_codec_parse_*`.
    // KANI: proof_codec_integer_root
    unsafe { drop(Box::from_raw(root_dec)) };
}

#[cfg(any(kani, feature = "kani-check"))]
impl RtCodecHandle {
    pub(crate) fn parsed_fixture(value: i64) -> *mut Self {
        let mut out = std::ptr::null_mut();
        let nodes = vec![CodecNode::Int(i128::from(value))];
        // SAFETY: The selected decoder slot is writable and the caller
        // of this fixture frees the published root exactly once.
        // KANI: proof_codec_integer_root
        let status = unsafe { publish_parse(Ok((nodes, 0)), &raw mut out, std::ptr::null_mut()) };
        assert_eq!(status, PARSE_OK);
        out
    }

    pub(crate) fn observe_release(&self) -> impl FnOnce() -> bool + use<> {
        let observer = match &self.doc {
            Document::Root(doc) => Arc::downgrade(doc),
            Document::Child(doc) => Weak::clone(doc),
        };
        move || observer.strong_count() == 0
    }
}

#[cfg(test)]
mod handle_tests;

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
        let doc_arc = unsafe { (*root_dec).doc.get().unwrap() };
        let observer = Arc::downgrade(&doc_arc);
        let _ = std::thread::spawn(move || {
            let _guard = doc_arc.arena.lock().unwrap();
            panic!("intentional poison for codec recovery test");
        })
        .join();
        // SAFETY: `root_dec` is still live.
        assert!(unsafe { (*root_dec).doc.get().unwrap().arena.is_poisoned() });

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
            assert!(observer.upgrade().is_none());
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
