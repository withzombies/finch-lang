//! Rust-backed `regex` C-ABI primitives for Finch (`finch-rt`):
//! - Bounded compiled regex cache (`RegexCache`, FIFO-evicting at 256 entries)
//! - `rt_regex_validate`
//! - `rt_regex_is_match`
//! - `rt_regex_find_all`
//! - `rt_regex_captures`
//! - `rt_regex_replace`
//! - `rt_regex_split`

use crate::batteries::input::{Input, NewBytes, buffer_export};
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::{Arc, Mutex, OnceLock};

use finch_abi::ObjHeader;
use regex::{Regex, RegexBuilder};

use crate::batteries::wire::{
    ERR_INVALID_INPUT, ERR_REGEX_SYNTAX, Fault, RegexFlags, encode_regex_captures_matched_payload,
    encode_regex_find_all_payload, encode_regex_split_payload, encode_regex_validate_payload,
    parse_regex_flags, validate_non_negative_limit, wire_ok, wire_reply,
};

/// Compiled expressions that one thread keeps for itself. A clone shares the
/// program and has its own memory for matching, so that threads which use the
/// same expression do not wait for each other.
const OWN_CAPACITY: usize = 16;

struct Own {
    pattern: String,
    flags: u8,
    regex: Rc<Regex>,
}

thread_local! {
    /// The last expressions this thread used, the most recent one first.
    static OWN: RefCell<Vec<Own>> = const { RefCell::new(Vec::new()) };
}

fn compiled(pattern: &str, flags: RegexFlags) -> Result<Rc<Regex>, Fault> {
    let bits = flags.bits();
    OWN.with_borrow_mut(|own| {
        let known = |entry: &Own| entry.flags == bits && entry.pattern == pattern;
        if let Some(at) = own.iter().position(known) {
            own[..=at].rotate_right(1);
        } else {
            let regex = Rc::new(Regex::clone(&*compile_cached(pattern, flags)?));
            own.truncate(OWN_CAPACITY - 1);
            let entry = Own {
                pattern: pattern.to_owned(),
                flags: bits,
                regex,
            };
            own.insert(0, entry);
        }
        Ok(Rc::clone(&own[0].regex))
    })
}

/// Maximum number of compiled regular expressions retained in the process cache.
const REGEX_CACHE_CAPACITY: usize = 256;

#[derive(Default)]
struct RegexCache {
    /// One map per `RegexFlags::bits()` value (`0..=7`) so lookups take `&str`
    /// with zero allocation and `Arc<str>` is shared with `order`.
    maps: [HashMap<Arc<str>, Arc<Regex>>; 8],
    order: VecDeque<(Arc<str>, u8)>,
    len: usize,
}

impl RegexCache {
    fn get(&self, pattern: &str, flags: u8) -> Option<Arc<Regex>> {
        self.maps[usize::from(flags) & 7].get(pattern).cloned()
    }

    fn insert(&mut self, pattern: &str, flags: u8, re: Arc<Regex>) {
        let bucket = usize::from(flags) & 7;
        if self.maps[bucket].contains_key(pattern) {
            return;
        }
        while self.len >= REGEX_CACHE_CAPACITY {
            if let Some((old_pat, old_flags)) = self.order.pop_front() {
                if self.maps[usize::from(old_flags) & 7]
                    .remove(old_pat.as_ref())
                    .is_some()
                {
                    self.len = self.len.saturating_sub(1);
                }
            } else {
                for m in &mut self.maps {
                    m.clear();
                }
                self.len = 0;
                break;
            }
        }
        let shared: Arc<str> = Arc::from(pattern);
        self.order.push_back((Arc::clone(&shared), flags));
        self.maps[bucket].insert(shared, re);
        self.len = self.len.saturating_add(1);
    }
}

fn regex_cache() -> &'static Mutex<RegexCache> {
    static CACHE: OnceLock<Mutex<RegexCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(RegexCache::default()))
}

/// An array of bytes is accepted as well, so the text has to be checked.
fn utf8<'a>(input: &'a Input<'_>, message: &'static str) -> Result<&'a str, Fault> {
    Ok(input.text().map_err(|_| (ERR_INVALID_INPUT, message))?)
}

fn compile_cached(pattern: &str, flags: RegexFlags) -> Result<Arc<Regex>, Fault> {
    let bits = flags.bits();
    if let Ok(guard) = regex_cache().lock()
        && let Some(cached) = guard.get(pattern, bits)
    {
        return Ok(cached);
    }

    let mut builder = RegexBuilder::new(pattern);
    builder
        .case_insensitive(flags.case_insensitive)
        .multi_line(flags.multi_line)
        .dot_matches_new_line(flags.dot_matches_newline);
    let compiled = builder
        .build()
        .map_err(|e| (ERR_REGEX_SYNTAX, e.to_string()))?;
    let arc = Arc::new(compiled);

    if let Ok(mut guard) = regex_cache().lock() {
        guard.insert(pattern, bits, Arc::clone(&arc));
    }
    Ok(arc)
}

buffer_export! {
    /// Validates and compiles a regular expression pattern with `flags`
    /// (`bit0=case_insensitive`, `bit1=multi_line`, `bit2=dot_matches_newline`),
    /// caching the compiled automaton in the bounded runtime cache.
    ///
    /// Wire response (`[UInt8]`):
    /// `[1, group_count_u32_be, ...(has_name_u8, name_len_u16_be, name_utf8)...]`
    /// or `[0, err_code, ..utf8_msg]`.
    #[builtin("regex", Allocate)]
    fn rt_regex_validate(pattern: raw_text, flags: i64) -> NewBytes => regex_validate, worker;
}

fn regex_validate(pattern: Input<'_>, flags: i64) -> *mut ObjHeader {
    wire_reply(|| {
        let parsed_flags = parse_regex_flags(flags)?;
        let pat = utf8(&pattern, "regex pattern is not valid utf-8")?;
        let re = compiled(pat, parsed_flags)?;
        Ok(wire_ok(&encode_regex_validate_payload(re.capture_names())?))
    })
}

buffer_export! {
    /// Tests whether `pattern` (with `flags`) matches anywhere in `text`.
    ///
    /// Returns `1` on match, `0` on non-match, or `-1` on invalid flags/UTF-8/pattern.
    #[builtin("regex", Allocate)]
    fn rt_regex_is_match(
        pattern: raw_text,
        flags: i64,
        text: raw_text,
    ) -> i64 => regex_is_match, worker;
}

fn regex_is_match(pattern: Input<'_>, flags: i64, text: Input<'_>) -> i64 {
    let Ok(parsed_flags) = parse_regex_flags(flags) else {
        return -1;
    };
    let (Ok(pat), Ok(haystack)) = (pattern.text(), text.text()) else {
        return -1;
    };
    let Ok(re) = compiled(pat, parsed_flags) else {
        return -1;
    };
    if re.is_match(haystack) { 1 } else { 0 }
}

buffer_export! {
    /// Finds non-overlapping matches of `pattern` in `text` (at most `max_matches` when `> 0`;
    /// all matches when `max_matches == 0`).
    ///
    /// Wire response (`[UInt8]`):
    /// `[1, count_u32_be, ...(start_u64_be, end_u64_be)...]`
    /// or `[0, err_code, ..utf8_msg]`.
    #[builtin("regex", Allocate)]
    fn rt_regex_find_all(
        pattern: raw_text,
        flags: i64,
        text: raw_text,
        max_matches: i64,
    ) -> NewBytes => regex_find_all, worker;
}

fn regex_find_all(
    pattern: Input<'_>,
    flags: i64,
    text: Input<'_>,
    max_matches: i64,
) -> *mut ObjHeader {
    wire_reply(|| {
        let parsed_flags = parse_regex_flags(flags)?;
        let limit = validate_non_negative_limit(max_matches)?;
        let pat = utf8(&pattern, "regex pattern is not valid utf-8")?;
        let haystack = utf8(&text, "regex text is not valid utf-8")?;
        let re = compiled(pat, parsed_flags)?;
        let payload_res = if limit == 0 {
            encode_regex_find_all_payload(re.find_iter(haystack).map(|m| (m.start(), m.end())))
        } else {
            encode_regex_find_all_payload(
                re.find_iter(haystack)
                    .take(limit)
                    .map(|m| (m.start(), m.end())),
            )
        };
        Ok(wire_ok(&payload_res?))
    })
}

buffer_export! {
    /// Finds the first match of `pattern` in `text` and returns all capture groups.
    ///
    /// Wire response (`[UInt8]`):
    /// - No match: `[1, 0]`
    /// - Matched: `[1, 1, group_count_u32_be, ...(present_u8, start_u64_be, end_u64_be, name_len_u16_be, name_utf8)...]`
    /// - Error: `[0, err_code, ..utf8_msg]`
    #[builtin("regex", Allocate)]
    fn rt_regex_captures(
        pattern: raw_text,
        flags: i64,
        text: raw_text,
    ) -> NewBytes => regex_captures, worker;
}

fn regex_captures(pattern: Input<'_>, flags: i64, text: Input<'_>) -> *mut ObjHeader {
    wire_reply(|| {
        let parsed_flags = parse_regex_flags(flags)?;
        let pat = utf8(&pattern, "regex pattern is not valid utf-8")?;
        let haystack = utf8(&text, "regex text is not valid utf-8")?;
        let re = compiled(pat, parsed_flags)?;
        let Some(caps) = re.captures(haystack) else {
            return Ok(wire_ok(&[0u8]));
        };
        let iter = re.capture_names().enumerate().map(|(idx, opt_name)| {
            let span = caps.get(idx).map(|m| (m.start(), m.end()));
            (span, opt_name)
        });
        Ok(wire_ok(&encode_regex_captures_matched_payload(iter)?))
    })
}

buffer_export! {
    /// Replaces matches of `pattern` in `text` with `replacement` (`limit == 0` replaces all;
    /// `limit > 0` replaces at most `limit` occurrences).
    ///
    /// Wire response (`[UInt8]`): `[1, ..replaced_utf8]` or `[0, err_code, ..utf8_msg]`.
    #[builtin("regex", Allocate)]
    fn rt_regex_replace(
        pattern: raw_text,
        flags: i64,
        text: raw_text,
        replacement: raw_text,
        limit: i64,
    ) -> NewBytes => regex_replace, worker;
}

fn regex_replace(
    pattern: Input<'_>,
    flags: i64,
    text: Input<'_>,
    replacement: Input<'_>,
    limit: i64,
) -> *mut ObjHeader {
    wire_reply(|| {
        let parsed_flags = parse_regex_flags(flags)?;
        let max_repl = validate_non_negative_limit(limit)?;
        let pat = utf8(&pattern, "regex pattern is not valid utf-8")?;
        let haystack = utf8(&text, "regex text is not valid utf-8")?;
        let rep = utf8(&replacement, "regex replacement is not valid utf-8")?;
        let re = compiled(pat, parsed_flags)?;
        let replaced = re.replacen(haystack, max_repl, rep);
        Ok(wire_ok(replaced.as_bytes()))
    })
}

buffer_export! {
    /// Splits `text` by matches of `pattern` (`limit == 0` returns all parts;
    /// `limit > 0` returns at most `limit` parts).
    ///
    /// Wire response (`[UInt8]`):
    /// `[1, count_u32_be, ...(len_u32_be, part_utf8)...]`
    /// or `[0, err_code, ..utf8_msg]`.
    #[builtin("regex", Allocate)]
    fn rt_regex_split(
        pattern: raw_text,
        flags: i64,
        text: raw_text,
        limit: i64,
    ) -> NewBytes => regex_split, worker;
}

fn regex_split(pattern: Input<'_>, flags: i64, text: Input<'_>, limit: i64) -> *mut ObjHeader {
    wire_reply(|| {
        let parsed_flags = parse_regex_flags(flags)?;
        let max_parts = validate_non_negative_limit(limit)?;
        let pat = utf8(&pattern, "regex pattern is not valid utf-8")?;
        let haystack = utf8(&text, "regex text is not valid utf-8")?;
        let re = compiled(pat, parsed_flags)?;
        let payload_res = if max_parts == 0 {
            encode_regex_split_payload(re.split(haystack))
        } else {
            encode_regex_split_payload(re.splitn(haystack, max_parts))
        };
        Ok(wire_ok(&payload_res?))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_thread_keeps_its_last_expressions_and_forgets_the_oldest() {
        let flags = parse_regex_flags(0).ok().unwrap();
        let any_case = parse_regex_flags(1).ok().unwrap();
        let get = |n: usize| compiled(&format!("^own{n}$"), flags).ok().unwrap();
        let first = get(0);
        assert!(!compiled("^own0$", flags).ok().unwrap().is_match("OWN0"));
        assert!(compiled("^own0$", any_case).ok().unwrap().is_match("OWN0"));
        for n in 1..OWN_CAPACITY - 1 {
            assert!(get(n).is_match(&format!("own{n}")));
        }
        assert!(Rc::ptr_eq(&first, &get(0)), "used again, so it stays");
        get(OWN_CAPACITY);
        get(OWN_CAPACITY + 1);
        assert!(Rc::ptr_eq(&first, &get(0)));
        for n in 0..OWN_CAPACITY {
            get(100 + n);
        }
        assert_eq!(OWN.with_borrow(Vec::len), OWN_CAPACITY);
        assert!(!Rc::ptr_eq(&first, &get(0)));
        assert!(compiled("(", flags).is_err());
    }
}
