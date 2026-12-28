//! Native runtime `Json` (strict RFC 8259) encoder, parser, and
//! `Decoder`/`RecordDecoder` arena supporting both synthesized and
//! handwritten `Encode`/`Decode` implementations (`guide/src/stdlib/codecs.md#encode-and-decode`,
//! `guide/src/stdlib/codecs.md#decoder-and-recorddecoder`, `guide/src/json-and-rust-interop.md#synthesizing-encode-decode-and-debug`).

#[cfg(kani)]
use crate::kani_proofs::serial::Mutex;
use std::borrow::Cow;
use std::mem::MaybeUninit;
#[cfg(not(kani))]
use std::sync::Mutex;
use std::sync::{Arc, Weak};

use finch_abi::{
    BufferHeader, CHECKED_CALL_OK, CODEC_MAX_DEPTH, CODEC_PARSE_DUPLICATE_KEY, EMPTY_BUFFER_HANDLE,
};

use crate::collections::string::{string_array, string_from_str as alloc_finch_str};
use crate::ffi::{borrow_finch_string, output_slot, write_out_slot, write_out_slot_with};

/// Inspect the bytes before the encoder transfers them to a Finch string.
#[cfg(any(kani, feature = "kani-check"))]
pub(crate) fn encoder_buffer(enc: &RtCodecEncoder) -> &str {
    &enc.buf
}

/// # Safety
/// A non-null slot must accept one owned string handle.
// SAFETY: The caller provides a writable slot or declines the error message.
// KANI: proof_codec_string_output
pub(crate) unsafe fn write_err_msg(out_err_msg: *mut *mut BufferHeader, msg: &str) {
    // SAFETY: The caller supplies a writable slot or null. Allocate only
    // for a receiver that will own and release the resulting string.
    // KANI: proof_codec_string_output
    unsafe { write_out_slot_with(out_err_msg, || alloc_finch_str(msg)) };
}

pub(crate) fn escape_json_string(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 2);
    push_json_string(&mut out, input);
    out
}

// Encode field names and values directly into the encoder's existing buffer,
// copying unescaped spans in bulk rather than pushing one char at a time.
fn push_json_string(out: &mut String, input: &str) {
    out.push('"');
    let bytes = input.as_bytes();
    let mut start = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        let escaped = match b {
            b'"' => "\\\"",
            b'\\' => "\\\\",
            0x08 => "\\b",
            0x0C => "\\f",
            b'\n' => "\\n",
            b'\r' => "\\r",
            b'\t' => "\\t",
            0..0x20 => {
                if start < i
                    && let Some(chunk) = input.get(start..i)
                {
                    out.push_str(chunk);
                }
                const HEX: [u8; 16] = *b"0123456789abcdef";
                out.push_str("\\u00");
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0xF) as usize] as char);
                start = i + 1;
                continue;
            }
            _ => continue,
        };
        if start < i
            && let Some(chunk) = input.get(start..i)
        {
            out.push_str(chunk);
        }
        out.push_str(escaped);
        start = i + 1;
    }
    if start < bytes.len()
        && let Some(tail) = input.get(start..)
    {
        out.push_str(tail);
    }
    out.push('"');
}

/// Escapes `s` as a valid RFC 8259 JSON string literal (`Json.quote`).
///
/// # Safety
/// `s` must be null or a valid live Finch `String` handle.
#[unsafe(no_mangle)]
// KANI: proof_codec_quoted_string
pub unsafe extern "C" fn rt_codec_json_quote(s: *const BufferHeader) -> *mut BufferHeader {
    // SAFETY: Caller guarantees `s` is a valid Finch `String` handle.
    // KANI: proof_codec_quoted_string
    let text = unsafe { borrow_finch_string(&s) };
    let quoted = escape_json_string(text);
    alloc_finch_str(&quoted)
}

// ---------------------------------------------------------------------------
// Runtime JSON Encoder (`Json.encode`)
// ---------------------------------------------------------------------------

const ENC_OK: i32 = CHECKED_CALL_OK;
const ENC_ERR_FAILED: i32 = finch_abi::status::CODEC_ENCODE_FAILED;

/// Mutable runtime encoder backing `Json.encode`.
pub struct RtCodecEncoder {
    buf: String,
    /// Per-open-record stack of `is_first_field` flags.
    record_stack: Vec<bool>,
    /// Per-open-list stack of `is_first_elem` flags.
    list_stack: Vec<bool>,
    /// How many records and lists may be open at once.
    pub(crate) max_depth: usize,
}

/// A depth from the program. A negative one allows no container at all.
fn depth_limit(depth: i64) -> usize {
    usize::try_from(depth).unwrap_or(0)
}

fn too_deep(max_depth: usize) -> String {
    format!("more than {max_depth} arrays and objects inside each other")
}

impl RtCodecEncoder {
    pub(crate) fn with_capacity(bytes: usize) -> Self {
        Self {
            buf: String::with_capacity(bytes),
            record_stack: Vec::new(),
            list_stack: Vec::new(),
            max_depth: depth_limit(CODEC_MAX_DEPTH),
        }
    }

    /// Another container may only open while fewer than the limit are open.
    /// An encoder calls itself once for each level, like a decoder.
    fn has_room(&self) -> bool {
        self.record_stack.len() + self.list_stack.len() < self.max_depth
    }

    pub(crate) fn begin_record(&mut self) {
        self.buf.push('{');
        self.record_stack.push(true);
    }
}

/// Room for the text of an ordinary record. A buffer that starts empty grows
/// several times within the first line. On Linux each growth locks the malloc
/// arena that the block came from. Blocks of one arena end up with many
/// workers, so tasks that encode small records would wait for each other.
const FIRST_CAPACITY: usize = 256;

/// # Safety
/// A non-null slot must accept one owned string handle.
// SAFETY: The caller provides a writable slot or declines the error message.
// KANI: proof_codec_encoder_list_fields
unsafe fn refuse_depth(max_depth: usize, out_err_msg: *mut *mut BufferHeader) -> i32 {
    // SAFETY: The caller supplies a writable slot or null.
    // KANI: proof_codec_encoder_list_fields
    unsafe { write_out_slot_with(out_err_msg, || alloc_finch_str(&too_deep(max_depth))) };
    ENC_ERR_FAILED
}

/// Allocates a new runtime JSON encoder.
/// It refuses to open more than `max_depth` records and lists at once.
#[unsafe(no_mangle)]
pub extern "C" fn rt_codec_enc_new(max_depth: i64) -> *mut RtCodecEncoder {
    let mut encoder = RtCodecEncoder::with_capacity(FIRST_CAPACITY);
    encoder.max_depth = depth_limit(max_depth);
    Box::into_raw(Box::new(encoder))
}

/// Begins encoding a record (`Encoder.beginRecord`).
///
/// # Safety
/// - `enc` must be null or a live, exclusively borrowed codec encoder.
/// - `out_err_msg`, if non-null, must point to writable storage.
#[runtime(fails(Tag))]
#[unsafe(no_mangle)]
// KANI: proof_codec_json_record
pub unsafe extern "C" fn rt_codec_enc_begin_record(
    enc: *mut RtCodecEncoder,
    _name: *const BufferHeader,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    if enc.is_null() {
        return 0;
    }
    // SAFETY: Caller guarantees `enc` is a live `RtCodecEncoder` pointer.
    // KANI: proof_codec_json_record
    let e = unsafe { &mut *enc };
    if !e.has_room() {
        // SAFETY: Caller guarantees `out_err_msg` is writable when non-null.
        // KANI: proof_codec_encoder_list_fields
        return unsafe { refuse_depth(e.max_depth, out_err_msg) };
    }
    e.begin_record();
    ENC_OK
}

/// Writes the field key prefix before encoding a field's value (`Encoder.field`).
///
/// # Safety
/// - `enc` must be null or a live, exclusively borrowed codec encoder.
/// - `name` must be null or a valid Finch `String` handle.
#[runtime(fails(Tag))]
#[unsafe(no_mangle)]
// KANI: proof_codec_json_key
pub unsafe extern "C" fn rt_codec_enc_field_key(
    enc: *mut RtCodecEncoder,
    name: *const BufferHeader,
    _out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    if enc.is_null() {
        return 0;
    }
    // SAFETY: Caller guarantees `enc` is a live `RtCodecEncoder` pointer.
    // KANI: proof_codec_json_key
    let e = unsafe { &mut *enc };
    // SAFETY: Caller guarantees `name` is a valid Finch `String` handle.
    // KANI: proof_codec_json_key
    let field_name = unsafe { borrow_finch_string(&name) };
    if let Some(first) = e.record_stack.last_mut() {
        if !*first {
            e.buf.push(',');
        }
        *first = false;
    }
    push_json_string(&mut e.buf, field_name);
    e.buf.push(':');
    ENC_OK
}

/// No-op field terminator hook preserved for the `Encoder` C ABI.
///
/// # Safety
/// `enc` must be null or a live, exclusively borrowed codec encoder.
#[unsafe(no_mangle)]
// KANI: proof_codec_encoder_lifecycle_and_null_guards
pub unsafe extern "C" fn rt_codec_enc_field_end(_enc: *mut RtCodecEncoder) {}

/// Ends encoding the current record (`Encoder.endRecord`).
///
/// # Safety
/// `enc` must be null or a live, exclusively borrowed codec encoder.
#[runtime(fails(Tag))]
#[unsafe(no_mangle)]
// KANI: proof_codec_json_record
pub unsafe extern "C" fn rt_codec_enc_end_record(
    enc: *mut RtCodecEncoder,
    _out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    if enc.is_null() {
        return 0;
    }
    // SAFETY: Caller guarantees `enc` is a live `RtCodecEncoder` pointer.
    // KANI: proof_codec_json_record
    let e = unsafe { &mut *enc };
    let _ = e.record_stack.pop();
    e.buf.push('}');
    ENC_OK
}

/// Encodes an integer (`Encoder.integer`).
///
/// # Safety
/// `enc` must be null or a live, exclusively borrowed codec encoder.
#[runtime(fails(Tag))]
#[unsafe(no_mangle)]
// KANI: proof_codec_integer_text
pub unsafe extern "C" fn rt_codec_enc_integer(
    enc: *mut RtCodecEncoder,
    value: i64,
    _out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    let mut buf = [0u8; 20];
    // SAFETY: The encoder is null or exclusively borrowed through this call.
    // KANI: proof_codec_integer_text
    unsafe { encode_integer_text(enc, crate::core_io::format_i64_stack(value, &mut buf)) }
}

/// Encode a nonnegative integer without passing its high bit through `i64`.
///
/// # Safety
/// `enc` must be null or a live, exclusively borrowed codec encoder.
#[runtime(fails(Tag))]
#[unsafe(no_mangle)]
// KANI: proof_codec_integer_text
pub unsafe extern "C" fn rt_codec_enc_unsigned(
    enc: *mut RtCodecEncoder,
    value: u64,
    _out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    let mut buf = [0u8; 20];
    // SAFETY: The encoder is null or exclusively borrowed through this call.
    // KANI: proof_codec_integer_text
    unsafe { encode_integer_text(enc, crate::core_io::format_u64_stack(value, &mut buf)) }
}

/// # Safety
/// `enc` must be null or a live, exclusively borrowed codec encoder.
// KANI: proof_codec_integer_text
unsafe fn encode_integer_text(enc: *mut RtCodecEncoder, text: &str) -> i32 {
    if enc.is_null() {
        return 0;
    }
    // SAFETY: Caller guarantees `enc` is a live `RtCodecEncoder` pointer.
    // KANI: proof_codec_integer_text
    let e = unsafe { &mut *enc };
    e.buf.push_str(text);
    ENC_OK
}

/// Encodes a string (`Encoder.string`).
///
/// # Safety
/// - `enc` must be null or a live, exclusively borrowed codec encoder.
/// - `value` must be null or a valid Finch `String` handle.
#[runtime(fails(Tag))]
#[unsafe(no_mangle)]
// KANI: proof_codec_encoder_finish
pub unsafe extern "C" fn rt_codec_enc_string(
    enc: *mut RtCodecEncoder,
    value: *const BufferHeader,
    _out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    if enc.is_null() {
        return 0;
    }
    // SAFETY: Caller guarantees `enc` is a live `RtCodecEncoder` pointer.
    // KANI: proof_codec_encoder_finish
    let e = unsafe { &mut *enc };
    // SAFETY: Caller guarantees `value` is a valid Finch `String` handle.
    // KANI: proof_codec_encoder_finish
    let s = unsafe { borrow_finch_string(&value) };
    push_json_string(&mut e.buf, s);
    ENC_OK
}

/// Encodes a boolean (`Encoder.boolean`).
///
/// # Safety
/// `enc` must be null or a live, exclusively borrowed codec encoder.
#[runtime(fails(Tag))]
#[unsafe(no_mangle)]
// KANI: proof_codec_encoder_lifecycle_and_null_guards
pub unsafe extern "C" fn rt_codec_enc_boolean(
    enc: *mut RtCodecEncoder,
    value: bool,
    _out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    if enc.is_null() {
        return 0;
    }
    // SAFETY: Caller guarantees `enc` is a live `RtCodecEncoder` pointer.
    // KANI: proof_codec_encoder_lifecycle_and_null_guards
    let e = unsafe { &mut *enc };
    e.buf.push_str(if value { "true" } else { "false" });
    ENC_OK
}

/// Encodes a null value (`Encoder.null`).
///
/// # Safety
/// `enc` must be null or a live, exclusively borrowed codec encoder.
#[runtime(fails(Tag))]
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
/// - `enc` must be null or a live, exclusively borrowed codec encoder.
/// - `out_err_msg`, if non-null, must point to writable storage.
#[runtime(fails(Tag))]
#[unsafe(no_mangle)]
// KANI: proof_codec_encoder_float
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
        // KANI: proof_codec_encoder_float
        unsafe { write_err_msg(out_err_msg, "non-finite Float64") };
        return ENC_ERR_FAILED;
    }
    // SAFETY: Caller guarantees `enc` is a live `RtCodecEncoder` pointer.
    // KANI: proof_codec_encoder_float
    let e = unsafe { &mut *enc };
    if value == 0.0 {
        e.buf.push_str("0.0");
    } else {
        use core::fmt::Write as _;
        let _ = write!(&mut e.buf, "{value}");
    }
    ENC_OK
}

/// Begins encoding a JSON/Tiny array (`[`).
///
/// # Safety
/// - `enc` must be null or a live, exclusively borrowed codec encoder.
/// - `out_err_msg`, if non-null, must point to writable storage.
#[runtime(fails(Tag))]
#[unsafe(no_mangle)]
// KANI: proof_codec_encoder_list_fields
pub unsafe extern "C" fn rt_codec_enc_begin_list(
    enc: *mut RtCodecEncoder,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    if enc.is_null() {
        return 0;
    }
    // SAFETY: Caller guarantees `enc` is a live `RtCodecEncoder` pointer.
    // KANI: proof_codec_encoder_list_fields
    let e = unsafe { &mut *enc };
    if !e.has_room() {
        // SAFETY: Caller guarantees `out_err_msg` is writable when non-null.
        // KANI: proof_codec_encoder_list_fields
        return unsafe { refuse_depth(e.max_depth, out_err_msg) };
    }
    e.buf.push('[');
    e.list_stack.push(true);
    ENC_OK
}

/// Writes the element separator (`,` for non-first elements) before an array item.
///
/// # Safety
/// `enc` must be null or a live, exclusively borrowed codec encoder.
#[unsafe(no_mangle)]
// KANI: proof_codec_encoder_list_fields
pub unsafe extern "C" fn rt_codec_enc_list_elem(enc: *mut RtCodecEncoder) {
    if enc.is_null() {
        return;
    }
    // SAFETY: Caller guarantees `enc` is a live `RtCodecEncoder` pointer.
    // KANI: proof_codec_encoder_list_fields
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
/// `enc` must be null or a live, exclusively borrowed codec encoder.
#[runtime(fails(Tag))]
#[unsafe(no_mangle)]
// KANI: proof_codec_encoder_list_fields
pub unsafe extern "C" fn rt_codec_enc_end_list(
    enc: *mut RtCodecEncoder,
    _out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    if enc.is_null() {
        return 0;
    }
    // SAFETY: Caller guarantees `enc` is a live `RtCodecEncoder` pointer.
    // KANI: proof_codec_encoder_list_fields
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
// KANI: proof_codec_encoder_finish
pub unsafe extern "C" fn rt_codec_enc_finish(enc: *mut RtCodecEncoder) -> *mut BufferHeader {
    if enc.is_null() {
        return EMPTY_BUFFER_HANDLE;
    }
    // SAFETY: Caller transfers ownership of `enc` allocated by `rt_codec_enc_new`.
    // KANI: proof_codec_encoder_finish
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
// Strict RFC 8259 JSON Parser + Arena-Backed Decoder/RecordDecoder
// ---------------------------------------------------------------------------

const PARSE_OK: i32 = CHECKED_CALL_OK;
const PARSE_ERR_SYNTAX: i32 = finch_abi::status::CODEC_PARSE_SYNTAX;
const PARSE_ERR_DUPLICATE_KEY: i32 = CODEC_PARSE_DUPLICATE_KEY;

const DEC_OK: i32 = CHECKED_CALL_OK;
const DEC_ERR_UNKNOWN_KEY: i32 = finch_abi::status::CODEC_DECODE_UNKNOWN_KEY;
const DEC_ERR_INVALID_VALUE: i32 = finch_abi::status::CODEC_DECODE_INVALID_VALUE;

// The standard hash tables and equality checks stay intact. In bounded
// proofs, seed the hasher deterministically instead of asking the OS.
#[cfg(kani)]
type HashSeed = std::hash::BuildHasherDefault<std::hash::DefaultHasher>;
#[cfg(not(kani))]
type HashSeed = std::hash::RandomState;
pub(crate) mod tree;

pub(crate) use tree::{CodecNode, Tree};

struct OpenedRecord {
    node_idx: usize,
    // Opening the same object again starts an independent visit set.
    visited: tree::Visited,
    _handle: Arc<RtCodecHandle>,
}

/// A list that a handwritten `Decode` takes item by item.
struct OpenedList {
    node_idx: usize,
    // How many items were taken.
    taken: usize,
    _handle: Arc<RtCodecHandle>,
}

pub(crate) struct CodecDoc {
    tree: Tree,
    arena: Mutex<DecoderArena>,
}

pub(crate) struct DecoderArena {
    // Parser indices are dense and stable. A field and a map entry that
    // name the same node share its handle. Neighbors get their handles in one
    // allocation, because a decoder mostly visits them too.
    values: Vec<Option<Arc<[RtCodecHandle]>>>,
    opened_records: Vec<OpenedRecord>,
    opened_lists: Vec<OpenedList>,
}

pub(crate) enum Document<T> {
    Root(Arc<T>),
    Child(Weak<T>),
}

impl<T> Document<T> {
    pub(crate) fn child(doc: &Arc<T>) -> Self {
        Self::Child(Arc::downgrade(doc))
    }

    // A live root already owns its document. Only a child, which stores a
    // weak back edge, needs to acquire a temporary strong claim for a read.
    pub(crate) fn get(&self) -> Option<Cow<'_, Arc<T>>> {
        match self {
            Self::Root(doc) => Some(Cow::Borrowed(doc)),
            Self::Child(doc) => doc.upgrade().map(Cow::Owned),
        }
    }
}

/// The caller owns only the root. Its document keeps every child alive
/// through the last call. No child can keep the document alive in return.
pub struct RtCodecHandle {
    doc: Document<CodecDoc>,
    /// Index in the tree for a value, in `opened_records` for a record or in
    /// `opened_lists` for a list.
    index: usize,
}

/// How many values share one allocation of handles.
const NEIGHBORS: usize = 16;

impl RtCodecHandle {
    pub(crate) fn root(tree: Tree, index: usize) -> Self {
        let doc = CodecDoc {
            arena: Mutex::new(DecoderArena {
                values: vec![None; tree.nodes.len().div_ceil(NEIGHBORS)],
                opened_records: Vec::new(),
                opened_lists: Vec::new(),
            }),
            tree,
        };
        Self {
            doc: Document::Root(Arc::new(doc)),
            index,
        }
    }

    fn child(doc: &Arc<CodecDoc>, index: usize) -> Self {
        Self {
            doc: Document::child(doc),
            index,
        }
    }
}

// Retain the allocation behind each published pointer until the entire
// arena goes away. Moving an Arc does not move or reborrow its pointee.
// The ABI takes mutable pointers but every published handle is read-only.
pub(crate) fn cached_value<T>(
    slots: &mut [Option<Arc<[T]>>],
    index: usize,
    create: impl FnOnce(usize) -> Arc<[T]>,
) -> *mut T {
    let Some(slot) = slots.get_mut(index / NEIGHBORS) else {
        return std::ptr::null_mut();
    };
    let handles = slot.get_or_insert_with(|| create(index - index % NEIGHBORS));
    let handle = handles.get(index % NEIGHBORS);
    handle.map_or(std::ptr::null_mut(), |handle| {
        std::ptr::from_ref(handle).cast_mut()
    })
}

impl DecoderArena {
    pub(crate) fn value(&mut self, doc: &Arc<CodecDoc>, index: usize) -> *mut RtCodecHandle {
        cached_value(&mut self.values, index, |first| {
            let end = doc.tree.nodes.len().min(first + NEIGHBORS);
            (first..end).map(|i| RtCodecHandle::child(doc, i)).collect()
        })
    }

    pub(crate) fn open(&mut self, doc: &Arc<CodecDoc>, node_idx: usize) -> *mut RtCodecHandle {
        let handle = Arc::new(RtCodecHandle::child(doc, self.opened_records.len()));
        let borrowed = Arc::as_ptr(&handle).cast_mut();
        self.opened_records.push(OpenedRecord {
            node_idx,
            visited: tree::Visited::default(),
            _handle: handle,
        });
        borrowed
    }

    pub(crate) fn open_list(&mut self, doc: &Arc<CodecDoc>, node_idx: usize) -> *mut RtCodecHandle {
        let handle = Arc::new(RtCodecHandle::child(doc, self.opened_lists.len()));
        let borrowed = Arc::as_ptr(&handle).cast_mut();
        self.opened_lists.push(OpenedList {
            node_idx,
            taken: 0,
            _handle: handle,
        });
        borrowed
    }
}

impl CodecDoc {
    fn child(self: &Arc<Self>, index: Option<usize>) -> *mut RtCodecHandle {
        let Some(index) = index else {
            return std::ptr::null_mut();
        };
        self.with_arena(|arena| arena.value(self, index))
    }

    // Keys belong to the immutable document. Only the visit sets need
    // the lock, so copy the diagnostic into Finch storage after release.
    // Return the node of the record too, for the path to it.
    fn unknown_key(&self) -> Option<(usize, &str)> {
        self.with_arena(|arena| {
            for opened in &arena.opened_records {
                let Some(fields) = self.tree.object(opened.node_idx) else {
                    continue;
                };
                if opened.visited.count() == fields.len() {
                    continue;
                }
                let mut each = fields.iter().enumerate();
                if let Some((_, field)) = each.find(|(at, _)| !opened.visited.contains(*at)) {
                    return Some((opened.node_idx, self.tree.text(field.key)));
                }
            }
            None
        })
    }

    fn with_arena<R>(&self, f: impl FnOnce(&mut DecoderArena) -> R) -> R {
        let mut arena = self.arena.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut arena)
    }
}

/// # Safety
/// The caller keeps the decoder root alive for the borrow of this local
/// argument slot. A non-null handle belongs to that root and is read-only.
// SAFETY: The root owns all published child handles until teardown.
// KANI: proof_codec_integer_root
#[cfg_attr(kani, kani::requires((*slot).is_null() || ((*slot).is_aligned() && kani::mem::is_inbounds(*slot))))]
unsafe fn decoder(slot: &*mut RtCodecHandle) -> Option<(Cow<'_, Arc<CodecDoc>>, usize)> {
    // SAFETY: The enclosing ABI call borrows a live root or child. The
    // returned view cannot outlive the call's local argument slot.
    // KANI: proof_codec_integer_root
    let handle = unsafe { (*slot).as_ref()? };
    Some((handle.doc.get()?, handle.index))
}

/// Borrow the two inputs shared by record and field lookups. A missing
/// decoder declines the operation before reading the supplied name.
///
/// # Safety
/// The decoder root and optional Finch name remain live for these borrows.
// SAFETY: Each returned view is bounded by the ABI argument slots.
// KANI: proof_codec_non_record
unsafe fn named_decoder<'a>(
    slot: &'a *mut RtCodecHandle,
    name: &'a *const BufferHeader,
) -> Option<(Cow<'a, Arc<CodecDoc>>, usize, &'a str)> {
    // SAFETY: The caller lends a live handle and name, or null for either.
    // KANI: proof_codec_non_record
    unsafe {
        let (doc, index) = decoder(slot)?;
        Some((doc, index, borrow_finch_string(name)))
    }
}

#[derive(Debug)]
enum ParseErr {
    Syntax(String),
    DuplicateKey(String),
}

pub(crate) mod parser;
pub(crate) mod place;
pub use place::{
    rt_codec_dec_path, rt_codec_dec_place, rt_codec_dec_unknown_path, rt_codec_json_duplicate_path,
};

type Parsed = Result<(Tree, usize), ParseErr>;

fn finish_parse(
    parsed: Parsed,
    decoder: Option<&mut MaybeUninit<*mut RtCodecHandle>>,
    error: Option<&mut MaybeUninit<*mut BufferHeader>>,
) -> i32 {
    match parsed {
        Ok((tree, root_idx)) => {
            if let Some(slot) = decoder {
                let root = RtCodecHandle::root(tree, root_idx);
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
    mut out_dec: *mut *mut RtCodecHandle,
    mut out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    let (decoder, error) = if parsed.is_ok() {
        // SAFETY: On success a non-null decoder slot accepts one pointer.
        // KANI: proof_codec_integer_root
        (unsafe { output_slot(&mut out_dec) }, None)
    } else {
        // SAFETY: On failure a non-null error slot accepts one pointer.
        // KANI: proof_codec_empty_input
        (None, unsafe { output_slot(&mut out_err_msg) })
    };
    finish_parse(parsed, decoder, error)
}

/// Strictly parses an RFC 8259 JSON string into a runtime decoder handle.
/// More than `max_depth` arrays and records inside each other are an error.
///
/// # Safety
/// - `input` must be null or a valid live Finch `String` handle.
/// - `out_dec` and `out_err_msg`, if non-null, must point to writable storage.
#[runtime(fails(Syntax))]
#[unsafe(no_mangle)]
// KANI: proof_codec_empty_input
pub unsafe extern "C" fn rt_codec_parse_json(
    input: *const BufferHeader,
    max_depth: i64,
    out_dec: *mut *mut RtCodecHandle,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: The optional string is live until the parse is complete.
    // KANI: proof_codec_empty_input
    let input = unsafe { borrow_finch_string(&input) };
    let parsed = parser::json(input, depth_limit(max_depth));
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
#[runtime(fails(Tag))]
#[unsafe(no_mangle)]
// KANI: proof_codec_null_outputs
pub unsafe extern "C" fn rt_codec_dec_record(
    dec: *mut RtCodecHandle,
    name: *const BufferHeader,
    out_rec: *mut *mut RtCodecHandle,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: The caller lends the decoder and name for this operation.
    // KANI: proof_codec_null_outputs
    let Some((doc, node, expected_name)) = (unsafe { named_decoder(&dec, &name) }) else {
        // SAFETY: Caller guarantees `out_err_msg` is writable when non-null.
        // KANI: proof_codec_null_outputs
        unsafe { write_err_msg(out_err_msg, "null decoder") };
        return DEC_ERR_INVALID_VALUE;
    };
    // SAFETY: The selected slot accepts a borrowed record or an owned
    // diagnostic. The arena retains the opened record until root teardown.
    // KANI: proof_codec_non_record
    unsafe {
        publish_opened(
            doc.tree.object(node).is_some(),
            expected_name,
            out_rec,
            out_err_msg,
            || doc.with_arena(|arena| arena.open(&doc, node)),
        )
    }
}

/// Validate the kind of the value before opening the arena. Only a JSON object
/// may create a new record and only an array a new list.
///
/// # Safety
/// Each supplied output is writable for one pointer. The opener returns
/// a borrowed handle whose owner survives all uses of the result.
// SAFETY: The caller supplies the opener and writable result slots.
// KANI: proof_codec_record_output
pub(crate) unsafe fn publish_opened<T>(
    is_expected: bool,
    expected_name: &str,
    out_opened: *mut *mut T,
    out_err_msg: *mut *mut BufferHeader,
    open: impl FnOnce() -> *mut T,
) -> i32 {
    if !is_expected {
        // SAFETY: Caller guarantees `out_err_msg` is writable when non-null.
        // KANI: proof_codec_non_record
        unsafe { write_err_msg(out_err_msg, expected_name) };
        return DEC_ERR_INVALID_VALUE;
    }
    let opened = open();
    // SAFETY: The optional result slot accepts one borrowed handle.
    // KANI: proof_codec_record_output
    unsafe { write_out_slot(out_opened, opened) };
    DEC_OK
}

/// Decodes an integer from `dec` (`Decoder.integer`).
///
/// # Safety
/// - `dec` must be null or a live `RtCodecHandle`.
/// - `out_val` and `out_err_msg`, if non-null, must point to writable storage.
#[runtime(fails(Tag))]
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
#[runtime(fails(Tag))]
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
    let handle = unsafe { decoder(&dec) };
    let number = handle.and_then(|(doc, node)| match doc.tree.nodes.get(node) {
        Some(CodecNode::Int(n)) => Some(i128::from(*n)),
        Some(CodecNode::Unsigned(n)) => Some(i128::from(*n)),
        _ => None,
    });
    // SAFETY: The output is null or a valid writable slot.
    // KANI: proof_codec_integer_root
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
#[runtime(fails(Tag))]
#[unsafe(no_mangle)]
// KANI: proof_codec_string_output
pub unsafe extern "C" fn rt_codec_dec_string(
    dec: *mut RtCodecHandle,
    out_val: *mut *mut BufferHeader,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: This handle's root remains live during the string copy.
    // KANI: proof_codec_string_output
    let handle = unsafe { decoder(&dec) };
    let text = handle
        .as_ref()
        .and_then(|(doc, i)| match doc.tree.nodes.get(*i)? {
            CodecNode::Str(span) => Some(doc.tree.text(*span)),
            _ => None,
        });
    let Some(text) = text else {
        // SAFETY: The error slot accepts one owned string or is null.
        // KANI: proof_codec_string_output
        unsafe { write_err_msg(out_err_msg, "String") };
        return DEC_ERR_INVALID_VALUE;
    };
    // SAFETY: The result slot accepts one owned string or is null.
    // KANI: proof_codec_string_output
    unsafe { write_out_slot_with(out_val, || alloc_finch_str(text)) };
    DEC_OK
}

/// Project one scalar from a borrowed node. Missing handles and rejected
/// types have the same diagnostic. Only the selected output is touched.
///
/// # Safety
/// The root remains live for the read. Each non-null result slot accepts
/// one aligned write of its declared type and does not overlap the root.
// SAFETY: The ABI callers provide the borrowed handle and optional outputs.
// KANI: proof_codec_boolean_output
unsafe fn decode_scalar<T: Copy>(
    dec: *mut RtCodecHandle,
    out: *mut T,
    error: *mut *mut BufferHeader,
    expected: &str,
    project: impl FnOnce(&CodecNode) -> Option<T>,
) -> i32 {
    // SAFETY: The caller keeps this handle's root live for the read.
    // KANI: proof_codec_boolean_output
    let handle = unsafe { decoder(&dec) };
    let node = handle.as_ref().and_then(|(doc, i)| doc.tree.nodes.get(*i));
    if let Some(value) = node.and_then(project) {
        // SAFETY: The result slot is writable or null.
        // KANI: proof_codec_boolean_output
        unsafe { write_out_slot(out, value) };
        DEC_OK
    } else {
        // SAFETY: The error slot accepts one owned string or is null.
        // KANI: proof_codec_boolean_output
        unsafe { write_err_msg(error, expected) };
        DEC_ERR_INVALID_VALUE
    }
}

/// Decodes a boolean from `dec` (`Decoder.boolean`).
///
/// # Safety
/// - `dec` must be null or a live `RtCodecHandle`.
/// - `out_val` and `out_err_msg`, if non-null, must point to writable storage.
#[runtime(fails(Tag))]
#[unsafe(no_mangle)]
// KANI: proof_codec_boolean_output
pub unsafe extern "C" fn rt_codec_dec_boolean(
    dec: *mut RtCodecHandle,
    out_val: *mut bool,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: The caller lends a live decoder or null and optional writable slots.
    // KANI: proof_codec_boolean_output
    unsafe {
        decode_scalar(dec, out_val, out_err_msg, "Bool", |node| match node {
            CodecNode::Bool(value) => Some(*value),
            _ => None,
        })
    }
}

/// Decodes a `Float64` from `dec` (accepting JSON floating-point or integer numbers).
///
/// # Safety
/// - `dec` must be null or a live `RtCodecHandle`.
/// - `out_val` and `out_err_msg`, if non-null, must point to writable storage.
#[runtime(fails(Tag))]
#[unsafe(no_mangle)]
// KANI: proof_codec_float_output
pub unsafe extern "C" fn rt_codec_dec_float(
    dec: *mut RtCodecHandle,
    out_val: *mut f64,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: The caller lends a live decoder or null and optional writable slots.
    // KANI: proof_codec_float_output
    unsafe {
        decode_scalar(dec, out_val, out_err_msg, "Float64", |node| match node {
            CodecNode::Float(value) => Some(*value),
            CodecNode::Int(n) => Some(*n as f64),
            CodecNode::Unsigned(n) => Some(*n as f64),
            _ => None,
        })
    }
}

/// Returns the length of a JSON/Tiny array node in `*out_len`, or `DEC_ERR_INVALID_VALUE`.
///
/// # Safety
/// - `dec` must be null or a live `RtCodecHandle`.
/// - `out_len` and `out_err_msg`, if non-null, must point to writable storage.
#[runtime(fails(Tag))]
#[unsafe(no_mangle)]
// KANI: proof_codec_list_output
pub unsafe extern "C" fn rt_codec_dec_list_len(
    dec: *mut RtCodecHandle,
    out_len: *mut i64,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: The caller lends a live decoder or null and optional writable slots.
    // KANI: proof_codec_list_output
    unsafe {
        decode_scalar(dec, out_len, out_err_msg, "Array", |node| match node {
            CodecNode::Array(items) => Some(items.len as i64),
            _ => None,
        })
    }
}

/// Finch indexes are signed. A negative index is never a collection offset.
#[cfg_attr(kani, kani::ensures(|result| crate::kani_proofs::codec_handles::exact_index(items, index, result)))]
pub(crate) fn indexed<T>(items: &[T], index: i64) -> Option<&T> {
    items.get(usize::try_from(index).ok()?)
}

/// Returns an arena-owned child `Decoder` handle for element `index` of a JSON/Tiny array,
/// or null if out of bounds or not an array.
///
/// # Safety
/// `dec` must be null or a live `RtCodecHandle`.
#[unsafe(no_mangle)]
// KANI: proof_codec_list_child
pub unsafe extern "C" fn rt_codec_dec_list_elem(
    dec: *mut RtCodecHandle,
    index: i64,
) -> *mut RtCodecHandle {
    // SAFETY: The caller keeps this handle's root live for the read.
    // KANI: proof_codec_list_child
    let Some((doc, node)) = (unsafe { decoder(&dec) }) else {
        return std::ptr::null_mut();
    };
    let items = doc.tree.items(node).unwrap_or_default();
    doc.child(indexed(items, index).copied())
}

/// Opens a list decoder on `dec` (`Decoder.list`). Each one starts at the
/// first item.
///
/// # Safety
/// - `dec` must be null or a live decoder borrowed from a parsed document.
/// - `out_list` and `out_err_msg`, if non-null, must point to writable storage.
#[runtime(fails(Tag))]
#[unsafe(no_mangle)]
// KANI: proof_codec_opened_list
pub unsafe extern "C" fn rt_codec_dec_list(
    dec: *mut RtCodecHandle,
    out_list: *mut *mut RtCodecHandle,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: The caller lends the decoder for this operation.
    // KANI: proof_codec_opened_list
    let Some((doc, node)) = (unsafe { decoder(&dec) }) else {
        // SAFETY: Caller guarantees `out_err_msg` is writable when non-null.
        // KANI: proof_codec_null_outputs
        unsafe { write_err_msg(out_err_msg, "Array") };
        return DEC_ERR_INVALID_VALUE;
    };
    // SAFETY: The selected slot accepts a borrowed list or an owned
    // diagnostic. The arena retains the opened list until root teardown.
    // KANI: proof_codec_opened_list
    unsafe {
        publish_opened(
            doc.tree.items(node).is_some(),
            "Array",
            out_list,
            out_err_msg,
            || doc.with_arena(|arena| arena.open_list(&doc, node)),
        )
    }
}

/// The item after the first `taken`, which then counts as taken too.
pub(crate) fn take_next(items: &[usize], taken: &mut usize) -> Option<usize> {
    let item = *items.get(*taken)?;
    *taken += 1;
    Some(item)
}

/// Takes the next item of `list` (`ListDecoder.next`), or returns null after
/// the last one.
///
/// # Safety
/// `list` must be null or a live list decoder returned by `rt_codec_dec_list`.
#[unsafe(no_mangle)]
// KANI: proof_codec_opened_list
pub unsafe extern "C" fn rt_codec_list_next(list: *mut RtCodecHandle) -> *mut RtCodecHandle {
    // SAFETY: The caller keeps this list's root live for the read.
    // KANI: proof_codec_opened_list
    let Some((doc, list)) = (unsafe { decoder(&list) }) else {
        return std::ptr::null_mut();
    };
    doc.with_arena(|arena| {
        let Some(opened) = arena.opened_lists.get_mut(list) else {
            return std::ptr::null_mut();
        };
        let items = doc.tree.items(opened.node_idx).unwrap_or_default();
        match take_next(items, &mut opened.taken) {
            Some(item) => arena.value(&doc, item),
            None => std::ptr::null_mut(),
        }
    })
}

/// Returns the number of entries in a JSON/Tiny object node when decoding `[String: V]`,
/// without registering an `OpenedRecord` (so arbitrary map keys are permitted).
///
/// # Safety
/// - `dec` must be null or a live `RtCodecHandle`.
/// - `out_len` and `out_err_msg`, if non-null, must point to writable storage.
#[runtime(fails(Tag))]
#[unsafe(no_mangle)]
// KANI: proof_codec_map_output
pub unsafe extern "C" fn rt_codec_dec_map_len(
    dec: *mut RtCodecHandle,
    out_len: *mut i64,
    out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: The caller lends a live decoder or null and optional writable slots.
    // KANI: proof_codec_map_output
    unsafe {
        decode_scalar(dec, out_len, out_err_msg, "Dictionary", |node| match node {
            CodecNode::Object(fields) => Some(fields.len as i64),
            _ => None,
        })
    }
}

/// Returns the `index`-th key of a JSON/Tiny object node as a newly allocated Finch `String`.
///
/// # Safety
/// `dec` must be null or a live `RtCodecHandle`.
#[unsafe(no_mangle)]
// KANI: proof_codec_map_key
pub unsafe extern "C" fn rt_codec_dec_map_key(
    dec: *mut RtCodecHandle,
    index: i64,
) -> *mut BufferHeader {
    // SAFETY: The caller keeps this handle's root live for the read.
    // KANI: proof_codec_map_key
    let Some((doc, node)) = (unsafe { decoder(&dec) }) else {
        return EMPTY_BUFFER_HANDLE;
    };
    let fields = doc.tree.object(node).unwrap_or_default();
    indexed(fields, index).map_or(EMPTY_BUFFER_HANDLE, |field| {
        alloc_finch_str(doc.tree.text(field.key))
    })
}

/// Returns an arena-owned child `Decoder` handle for the `index`-th entry's value in a
/// JSON/Tiny object node, or null if out of bounds or not an object.
///
/// # Safety
/// `dec` must be null or a live `RtCodecHandle`.
#[unsafe(no_mangle)]
// KANI: proof_codec_map_child
pub unsafe extern "C" fn rt_codec_dec_map_val(
    dec: *mut RtCodecHandle,
    index: i64,
) -> *mut RtCodecHandle {
    // SAFETY: The caller keeps this handle's root live for the read.
    // KANI: proof_codec_map_child
    let Some((doc, node)) = (unsafe { decoder(&dec) }) else {
        return std::ptr::null_mut();
    };
    let fields = doc.tree.object(node).unwrap_or_default();
    doc.child(indexed(fields, index).map(|field| field.value))
}

/// Whether `dec` currently points at JSON/Tiny `null`.
///
/// # Safety
/// `dec` must be null or a live `RtCodecHandle`.
#[unsafe(no_mangle)]
// KANI: proof_codec_null_outputs
pub unsafe extern "C" fn rt_codec_dec_is_null(dec: *mut RtCodecHandle) -> bool {
    // SAFETY: The caller keeps this handle's root live for the read.
    // KANI: proof_codec_null_outputs
    let Some((doc, node)) = (unsafe { decoder(&dec) }) else {
        return false;
    };
    matches!(doc.tree.nodes.get(node), Some(CodecNode::Null))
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
    // SAFETY: The caller lends the record and field name for this operation.
    // KANI: proof_codec_null_outputs
    let Some((doc, record, key)) = (unsafe { named_decoder(&rec, &name) }) else {
        return std::ptr::null_mut();
    };
    doc.with_arena(|arena| {
        let Some(opened) = arena.opened_records.get_mut(record) else {
            return std::ptr::null_mut();
        };
        let Some(fields) = doc.tree.object(opened.node_idx) else {
            return std::ptr::null_mut();
        };
        let Some(child) = tree::visit_field(&doc.tree.text, fields, &mut opened.visited, key)
        else {
            return std::ptr::null_mut();
        };
        arena.value(&doc, child)
    })
}

/// Returns the keys of `rec` as a new Finch `[String]`, in the order of the
/// text. This does not mark them as visited.
///
/// # Safety
/// `rec` must be null or a live record decoder returned by `rt_codec_dec_record`.
#[unsafe(no_mangle)]
// KANI: proof_codec_null_outputs
pub unsafe extern "C" fn rt_codec_rec_keys(rec: *mut RtCodecHandle) -> *mut BufferHeader {
    // SAFETY: The caller keeps this record's root live for the read.
    // KANI: proof_codec_null_outputs
    let Some((doc, record)) = (unsafe { decoder(&rec) }) else {
        return EMPTY_BUFFER_HANDLE;
    };
    let node = doc.with_arena(|arena| arena.opened_records.get(record).map(|open| open.node_idx));
    let fields = node.and_then(|node| doc.tree.object(node));
    let fields = fields.unwrap_or_default().iter();
    string_array(fields.map(|field| doc.tree.text(field.key)))
}

/// Verifies that every key in every opened record under `root_dec` was visited.
/// Returns `-1` if clean, or `1` (`unknownKey`) writing the first unvisited key to `*out_err_msg`.
///
/// # Safety
/// - `root_dec` must be null or a live root handle for a parsed document.
/// - `out_err_msg`, if non-null, must point to writable storage.
#[runtime(fails(UnknownKey))]
#[unsafe(no_mangle)]
// KANI: proof_codec_null_outputs
pub unsafe extern "C" fn rt_codec_dec_check_unknown(
    root_dec: *mut RtCodecHandle,
    mut out_err_msg: *mut *mut BufferHeader,
) -> i32 {
    // SAFETY: The caller keeps the root live until the key is copied.
    // KANI: proof_codec_null_outputs
    let handle = unsafe { decoder(&root_dec) };
    let unknown = handle
        .as_ref()
        .and_then(|(doc, _)| doc.unknown_key())
        .map(|(_, key)| key);
    // SAFETY: A supplied diagnostic slot accepts one owned string.
    // KANI: proof_codec_null_outputs
    let error = unsafe { output_slot(&mut out_err_msg) };
    report_unknown(unknown, error)
}

pub(crate) fn report_unknown(
    unknown: Option<&str>,
    error: Option<&mut MaybeUninit<*mut BufferHeader>>,
) -> i32 {
    let Some(key) = unknown else {
        return DEC_OK;
    };
    if let Some(slot) = error {
        slot.write(alloc_finch_str(key));
    }
    DEC_ERR_UNKNOWN_KEY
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
    pub(crate) fn parsed_fixture(tree: Tree, root: usize) -> *mut Self {
        let mut out = std::ptr::null_mut();
        // SAFETY: The selected decoder slot is writable and the caller
        // of this fixture frees the published root exactly once.
        // KANI: proof_codec_integer_root
        let status = unsafe { publish_parse(Ok((tree, root)), &raw mut out, std::ptr::null_mut()) };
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

    #[test]
    fn json_strings_escape_every_ascii_byte() {
        for byte in 0..0x80_u8 {
            let c = char::from(byte);
            let escaped = match c {
                '"' => "\\\"".to_owned(),
                '\\' => "\\\\".to_owned(),
                '\u{8}' => "\\b".to_owned(),
                '\u{c}' => "\\f".to_owned(),
                '\n' => "\\n".to_owned(),
                '\r' => "\\r".to_owned(),
                '\t' => "\\t".to_owned(),
                c if byte < 0x20 => format!("\\u{:04x}", u32::from(c)),
                c => c.to_string(),
            };
            // Alone, at both ends of a plain span, and next to another escape.
            for (before, after) in [("", ""), ("é", "z"), ("a\n", "\n雀")] {
                let text = format!("{before}{c}{after}");
                let plain = |s: &str| s.replace('\n', "\\n");
                let expected = format!("\"{}{escaped}{}\"", plain(before), plain(after));
                assert_eq!(escape_json_string(&text), expected, "{text:?}");
            }
        }
    }
    use finch_abi::EMPTY_BUFFER_HANDLE;

    /// Growth would make small encodings of different tasks wait for each
    /// other. The stress script test-scaling.py measures the effect.
    #[test]
    fn a_small_record_fits_the_first_buffer() {
        // SAFETY: The encoder is new, used by one thread and freed once.
        unsafe {
            let enc = rt_codec_enc_new(CODEC_MAX_DEPTH);
            let name = alloc_finch_str("name");
            let no_error = std::ptr::null_mut();
            rt_codec_enc_begin_record(enc, name, no_error);
            for n in 0..10 {
                rt_codec_enc_field_key(enc, name, no_error);
                rt_codec_enc_integer(enc, 1_000_000 + n, no_error);
                rt_codec_enc_field_end(enc);
            }
            rt_codec_enc_end_record(enc, no_error);
            let text = &(&*enc).buf;
            assert_eq!(text.capacity(), FIRST_CAPACITY);
            assert!(text.len() > 100);
            rt_codec_enc_free(enc);
            crate::arc::rt_rc_dec(name.cast());
        }
    }

    #[test]
    fn codec_handles_null_and_empty_inputs_without_panicking() {
        let mut out_rec: *mut RtCodecHandle = std::ptr::null_mut();
        let mut out_err: *mut BufferHeader = EMPTY_BUFFER_HANDLE;
        let mut out_int: i64 = 0;
        let mut out_str: *mut BufferHeader = EMPTY_BUFFER_HANDLE;
        let mut out_bool = false;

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
            assert!(!rt_codec_dec_is_null(std::ptr::null_mut()));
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
        let status =
            unsafe { rt_codec_parse_json(input, CODEC_MAX_DEPTH, &mut root_dec, &mut err_msg) };
        assert_eq!(status, DEC_OK);
        assert!(!root_dec.is_null());

        // Poison the document's internal Mutex on a separate thread.
        // SAFETY: `root_dec` is a valid live handle returned by `rt_codec_parse_json`.
        let doc_arc = unsafe { (*root_dec).doc.get().unwrap().into_owned() };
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
            assert!(rt_codec_rec_field_decoder(rec, EMPTY_BUFFER_HANDLE).is_null());
            let key_x = string_from_str("x");
            let x_dec = rt_codec_rec_field_decoder(rec, key_x);
            assert!(!x_dec.is_null());
            assert!(!rt_codec_dec_is_null(x_dec));
            assert_eq!(
                rt_codec_dec_integer(x_dec, &mut int_val, &mut err_msg),
                DEC_OK
            );
            assert_eq!(int_val, 42);
            assert_eq!(
                rt_codec_dec_check_unknown(root_dec, &mut err_msg),
                DEC_ERR_UNKNOWN_KEY
            );
            rt_codec_dec_free(root_dec);
            assert!(observer.upgrade().is_none());
            assert_eq!(string_as_str(err_msg), "ok");
            crate::arc::header::rt_rc_dec(err_msg.cast());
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
            let enc = rt_codec_enc_new(CODEC_MAX_DEPTH);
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
            assert_eq!(
                rt_codec_parse_json(json, CODEC_MAX_DEPTH, &mut root, &mut err_msg),
                DEC_OK
            );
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
                rt_codec_parse_json(map_json, CODEC_MAX_DEPTH, &mut mroot, &mut err_msg),
                DEC_OK
            );
            let mut mlen: i64 = -1;
            assert_eq!(rt_codec_dec_map_len(mroot, &mut mlen, &mut err_msg), DEC_OK);
            assert_eq!(mlen, 2);
            let k0 = rt_codec_dec_map_key(mroot, 0);
            let k1 = rt_codec_dec_map_key(mroot, 1);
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
            assert_eq!(string_as_str(k0), "a");
            assert_eq!(string_as_str(k1), "b");
            crate::arc::header::rt_rc_dec(k0.cast());
            crate::arc::header::rt_rc_dec(k1.cast());
            crate::arc::header::rt_rc_dec(map_json.cast());
        }
    }
}
