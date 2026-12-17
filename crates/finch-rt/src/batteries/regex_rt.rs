//! Rust-backed `regex` C-ABI primitives for Finch (`finch-rt`):
//! - Bounded compiled regex cache (`RegexCache`, FIFO-evicting at 256 entries)
//! - `rt_batt_regex_validate`
//! - `rt_batt_regex_is_match`
//! - `rt_batt_regex_find_all`
//! - `rt_batt_regex_captures`
//! - `rt_batt_regex_replace`
//! - `rt_batt_regex_split`

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};

use finch_abi::ObjHeader;
use regex::{Regex, RegexBuilder};

use crate::batteries::wire::{
    ERR_INVALID_INPUT, ERR_REGEX_SYNTAX, RegexFlags, encode_regex_captures_matched_payload,
    encode_regex_find_all_payload, encode_regex_split_payload, encode_regex_validate_payload,
    parse_regex_flags, read_str_obj, validate_non_negative_limit, wire_err, wire_ok,
};

/// Maximum number of compiled regular expressions retained in the process cache.
const REGEX_CACHE_CAPACITY: usize = 256;

#[derive(Default)]
struct RegexCache {
    map: HashMap<(String, u8), Arc<Regex>>,
    order: VecDeque<(String, u8)>,
}

impl RegexCache {
    fn get(&self, key: &(String, u8)) -> Option<Arc<Regex>> {
        self.map.get(key).cloned()
    }

    fn insert(&mut self, key: (String, u8), re: Arc<Regex>) {
        if self.map.contains_key(&key) {
            return;
        }
        while self.map.len() >= REGEX_CACHE_CAPACITY {
            if let Some(oldest) = self.order.pop_front() {
                self.map.remove(&oldest);
            } else {
                self.map.clear();
                break;
            }
        }
        self.order.push_back(key.clone());
        self.map.insert(key, re);
    }
}

fn regex_cache() -> &'static Mutex<RegexCache> {
    static CACHE: OnceLock<Mutex<RegexCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(RegexCache::default()))
}

fn compile_cached(pattern: &str, flags: RegexFlags) -> Result<Arc<Regex>, String> {
    let key = (pattern.to_owned(), flags.bits());
    if let Ok(guard) = regex_cache().lock()
        && let Some(cached) = guard.get(&key)
    {
        return Ok(cached);
    }

    let mut builder = RegexBuilder::new(pattern);
    builder
        .case_insensitive(flags.case_insensitive)
        .multi_line(flags.multi_line)
        .dot_matches_new_line(flags.dot_matches_newline);
    let compiled = builder.build().map_err(|e| e.to_string())?;
    let arc = Arc::new(compiled);

    if let Ok(mut guard) = regex_cache().lock() {
        guard.insert(key, Arc::clone(&arc));
    }
    Ok(arc)
}

/// Validates and compiles a regular expression pattern with `flags`
/// (`bit0=case_insensitive`, `bit1=multi_line`, `bit2=dot_matches_newline`),
/// caching the compiled automaton in the bounded runtime cache.
///
/// Wire response (`[UInt8]`):
/// `[1, group_count_u32_be, ...(has_name_u8, name_len_u16_be, name_utf8)...]`
/// or `[0, err_code, ..utf8_msg]`.
///
/// # Safety
/// `pattern` must be null or a valid live Finch `String` / `[UInt8]` `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_batteries_regex_flags_and_wire_payloads
pub unsafe extern "C" fn rt_batt_regex_validate(
    pattern: *const ObjHeader,
    flags: i64,
) -> *mut ObjHeader {
    let parsed_flags = match parse_regex_flags(flags) {
        Ok(f) => f,
        Err((code, msg)) => return wire_err(code, msg),
    };
    // SAFETY: Caller guarantees `pattern` is null or a live `BufferHeader`.
    // KANI: proof_batteries_wire_read_and_alloc_u8_array
    let pat = match unsafe { read_str_obj(pattern) } {
        Ok(s) => s,
        Err(_) => return wire_err(ERR_INVALID_INPUT, "regex pattern is not valid utf-8"),
    };
    let re = match compile_cached(pat, parsed_flags) {
        Ok(r) => r,
        Err(msg) => return wire_err(ERR_REGEX_SYNTAX, &msg),
    };
    match encode_regex_validate_payload(re.capture_names()) {
        Ok(payload) => wire_ok(&payload),
        Err((code, msg)) => wire_err(code, msg),
    }
}

/// Tests whether `pattern` (with `flags`) matches anywhere in `text`.
///
/// Returns `1` on match, `0` on non-match, or `-1` on invalid flags/UTF-8/pattern.
///
/// # Safety
/// `pattern` and `text` must be null or valid live Finch `String` / `[UInt8]` `BufferHeader`s.
#[unsafe(no_mangle)]
// KANI: proof_batteries_regex_flags_and_wire_payloads
pub unsafe extern "C" fn rt_batt_regex_is_match(
    pattern: *const ObjHeader,
    flags: i64,
    text: *const ObjHeader,
) -> i64 {
    let Ok(parsed_flags) = parse_regex_flags(flags) else {
        return -1;
    };
    // SAFETY: Caller guarantees `pattern` and `text` are null or live `BufferHeader`s.
    // KANI: proof_batteries_wire_read_and_alloc_u8_array
    let (Ok(pat), Ok(haystack)) = (unsafe { read_str_obj(pattern) }, unsafe {
        read_str_obj(text)
    }) else {
        return -1;
    };
    let Ok(re) = compile_cached(pat, parsed_flags) else {
        return -1;
    };
    if re.is_match(haystack) { 1 } else { 0 }
}

/// Finds non-overlapping matches of `pattern` in `text` (at most `max_matches` when `> 0`;
/// all matches when `max_matches == 0`).
///
/// Wire response (`[UInt8]`):
/// `[1, count_u32_be, ...(start_u64_be, end_u64_be)...]`
/// or `[0, err_code, ..utf8_msg]`.
///
/// # Safety
/// `pattern` and `text` must be null or valid live Finch `String` / `[UInt8]` `BufferHeader`s.
#[unsafe(no_mangle)]
// KANI: proof_batteries_regex_flags_and_wire_payloads
pub unsafe extern "C" fn rt_batt_regex_find_all(
    pattern: *const ObjHeader,
    flags: i64,
    text: *const ObjHeader,
    max_matches: i64,
) -> *mut ObjHeader {
    let parsed_flags = match parse_regex_flags(flags) {
        Ok(f) => f,
        Err((code, msg)) => return wire_err(code, msg),
    };
    let limit = match validate_non_negative_limit(max_matches) {
        Ok(l) => l,
        Err((code, msg)) => return wire_err(code, msg),
    };
    // SAFETY: Caller guarantees `pattern` and `text` are null or live `BufferHeader`s.
    // KANI: proof_batteries_wire_read_and_alloc_u8_array
    let (pat_res, text_res) = (unsafe { read_str_obj(pattern) }, unsafe {
        read_str_obj(text)
    });
    let pat = match pat_res {
        Ok(s) => s,
        Err(_) => return wire_err(ERR_INVALID_INPUT, "regex pattern is not valid utf-8"),
    };
    let haystack = match text_res {
        Ok(s) => s,
        Err(_) => return wire_err(ERR_INVALID_INPUT, "regex text is not valid utf-8"),
    };
    let re = match compile_cached(pat, parsed_flags) {
        Ok(r) => r,
        Err(msg) => return wire_err(ERR_REGEX_SYNTAX, &msg),
    };
    let payload_res = if limit == 0 {
        encode_regex_find_all_payload(re.find_iter(haystack).map(|m| (m.start(), m.end())))
    } else {
        encode_regex_find_all_payload(
            re.find_iter(haystack)
                .take(limit)
                .map(|m| (m.start(), m.end())),
        )
    };
    match payload_res {
        Ok(payload) => wire_ok(&payload),
        Err((code, msg)) => wire_err(code, msg),
    }
}

/// Finds the first match of `pattern` in `text` and returns all capture groups.
///
/// Wire response (`[UInt8]`):
/// - No match: `[1, 0]`
/// - Matched: `[1, 1, group_count_u32_be, ...(present_u8, start_u64_be, end_u64_be, name_len_u16_be, name_utf8)...]`
/// - Error: `[0, err_code, ..utf8_msg]`
///
/// # Safety
/// `pattern` and `text` must be null or valid live Finch `String` / `[UInt8]` `BufferHeader`s.
#[unsafe(no_mangle)]
// KANI: proof_batteries_regex_flags_and_wire_payloads
pub unsafe extern "C" fn rt_batt_regex_captures(
    pattern: *const ObjHeader,
    flags: i64,
    text: *const ObjHeader,
) -> *mut ObjHeader {
    let parsed_flags = match parse_regex_flags(flags) {
        Ok(f) => f,
        Err((code, msg)) => return wire_err(code, msg),
    };
    // SAFETY: Caller guarantees `pattern` and `text` are null or live `BufferHeader`s.
    // KANI: proof_batteries_wire_read_and_alloc_u8_array
    let (pat_res, text_res) = (unsafe { read_str_obj(pattern) }, unsafe {
        read_str_obj(text)
    });
    let pat = match pat_res {
        Ok(s) => s,
        Err(_) => return wire_err(ERR_INVALID_INPUT, "regex pattern is not valid utf-8"),
    };
    let haystack = match text_res {
        Ok(s) => s,
        Err(_) => return wire_err(ERR_INVALID_INPUT, "regex text is not valid utf-8"),
    };
    let re = match compile_cached(pat, parsed_flags) {
        Ok(r) => r,
        Err(msg) => return wire_err(ERR_REGEX_SYNTAX, &msg),
    };
    let Some(caps) = re.captures(haystack) else {
        return wire_ok(&[0u8]);
    };
    let iter = re.capture_names().enumerate().map(|(idx, opt_name)| {
        let span = caps.get(idx).map(|m| (m.start(), m.end()));
        (span, opt_name)
    });
    match encode_regex_captures_matched_payload(iter) {
        Ok(payload) => wire_ok(&payload),
        Err((code, msg)) => wire_err(code, msg),
    }
}

/// Replaces matches of `pattern` in `text` with `replacement` (`limit == 0` replaces all;
/// `limit > 0` replaces at most `limit` occurrences).
///
/// Wire response (`[UInt8]`): `[1, ..replaced_utf8]` or `[0, err_code, ..utf8_msg]`.
///
/// # Safety
/// `pattern`, `text`, and `replacement` must be null or valid live Finch `BufferHeader`s.
#[unsafe(no_mangle)]
// KANI: proof_batteries_regex_flags_and_wire_payloads
pub unsafe extern "C" fn rt_batt_regex_replace(
    pattern: *const ObjHeader,
    flags: i64,
    text: *const ObjHeader,
    replacement: *const ObjHeader,
    limit: i64,
) -> *mut ObjHeader {
    let parsed_flags = match parse_regex_flags(flags) {
        Ok(f) => f,
        Err((code, msg)) => return wire_err(code, msg),
    };
    let max_repl = match validate_non_negative_limit(limit) {
        Ok(l) => l,
        Err((code, msg)) => return wire_err(code, msg),
    };
    // SAFETY: Caller guarantees all object handles are null or live `BufferHeader`s.
    // KANI: proof_batteries_wire_read_and_alloc_u8_array
    let (pat_res, text_res, rep_res) = (
        unsafe { read_str_obj(pattern) },
        unsafe { read_str_obj(text) },
        unsafe { read_str_obj(replacement) },
    );
    let pat = match pat_res {
        Ok(s) => s,
        Err(_) => return wire_err(ERR_INVALID_INPUT, "regex pattern is not valid utf-8"),
    };
    let haystack = match text_res {
        Ok(s) => s,
        Err(_) => return wire_err(ERR_INVALID_INPUT, "regex text is not valid utf-8"),
    };
    let rep = match rep_res {
        Ok(s) => s,
        Err(_) => return wire_err(ERR_INVALID_INPUT, "regex replacement is not valid utf-8"),
    };
    let re = match compile_cached(pat, parsed_flags) {
        Ok(r) => r,
        Err(msg) => return wire_err(ERR_REGEX_SYNTAX, &msg),
    };
    let replaced = re.replacen(haystack, max_repl, rep);
    wire_ok(replaced.as_bytes())
}

/// Splits `text` by matches of `pattern` (`limit == 0` returns all parts;
/// `limit > 0` returns at most `limit` parts).
///
/// Wire response (`[UInt8]`):
/// `[1, count_u32_be, ...(len_u32_be, part_utf8)...]`
/// or `[0, err_code, ..utf8_msg]`.
///
/// # Safety
/// `pattern` and `text` must be null or valid live Finch `String` / `[UInt8]` `BufferHeader`s.
#[unsafe(no_mangle)]
// KANI: proof_batteries_regex_flags_and_wire_payloads
pub unsafe extern "C" fn rt_batt_regex_split(
    pattern: *const ObjHeader,
    flags: i64,
    text: *const ObjHeader,
    limit: i64,
) -> *mut ObjHeader {
    let parsed_flags = match parse_regex_flags(flags) {
        Ok(f) => f,
        Err((code, msg)) => return wire_err(code, msg),
    };
    let max_parts = match validate_non_negative_limit(limit) {
        Ok(l) => l,
        Err((code, msg)) => return wire_err(code, msg),
    };
    // SAFETY: Caller guarantees `pattern` and `text` are null or live `BufferHeader`s.
    // KANI: proof_batteries_wire_read_and_alloc_u8_array
    let (pat_res, text_res) = (unsafe { read_str_obj(pattern) }, unsafe {
        read_str_obj(text)
    });
    let pat = match pat_res {
        Ok(s) => s,
        Err(_) => return wire_err(ERR_INVALID_INPUT, "regex pattern is not valid utf-8"),
    };
    let haystack = match text_res {
        Ok(s) => s,
        Err(_) => return wire_err(ERR_INVALID_INPUT, "regex text is not valid utf-8"),
    };
    let re = match compile_cached(pat, parsed_flags) {
        Ok(r) => r,
        Err(msg) => return wire_err(ERR_REGEX_SYNTAX, &msg),
    };
    let payload_res = if max_parts == 0 {
        encode_regex_split_payload(re.split(haystack))
    } else {
        encode_regex_split_payload(re.splitn(haystack, max_parts))
    };
    match payload_res {
        Ok(payload) => wire_ok(&payload),
        Err((code, msg)) => wire_err(code, msg),
    }
}
