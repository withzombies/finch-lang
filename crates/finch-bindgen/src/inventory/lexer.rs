//! Lightweight pure-Rust lexer, balanced-delimiter scanners, and path/type string helpers.

use std::collections::BTreeMap;

use super::types::RustTypeItem;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum TokKind {
    Ident(String),
    Lifetime(String),
    Punct(char),
    DoubleColon,
    Arrow,
    Literal(String),
}

#[derive(Debug, Clone)]
pub(super) struct Tok {
    pub(super) kind: TokKind,
    pub(super) line: usize,
}

pub(super) fn next_ident(tokens: &[Tok], idx: &mut usize) -> Option<String> {
    if let Some(Tok {
        kind: TokKind::Ident(s),
        ..
    }) = tokens.get(*idx)
    {
        *idx += 1;
        Some(s.clone())
    } else {
        None
    }
}

pub(super) fn is_punct(tok: &Tok, ch: char) -> bool {
    matches!(tok.kind, TokKind::Punct(c) if c == ch)
}

fn scan_balanced(
    tokens: &[Tok],
    idx: &mut usize,
    open: char,
    close: char,
    mut out: Option<&mut Vec<Tok>>,
) {
    if *idx >= tokens.len() || !is_punct(&tokens[*idx], open) {
        return;
    }
    *idx += 1;
    let mut depth = 1usize;
    while *idx < tokens.len() && depth > 0 {
        if is_punct(&tokens[*idx], open) {
            depth += 1;
            if let Some(buf) = out.as_deref_mut() {
                buf.push(tokens[*idx].clone());
            }
        } else if is_punct(&tokens[*idx], close) {
            depth -= 1;
            if depth > 0
                && let Some(buf) = out.as_deref_mut()
            {
                buf.push(tokens[*idx].clone());
            }
        } else if let Some(buf) = out.as_deref_mut() {
            buf.push(tokens[*idx].clone());
        }
        *idx += 1;
    }
}

pub(super) fn skip_balanced(tokens: &[Tok], idx: &mut usize, open: char, close: char) {
    scan_balanced(tokens, idx, open, close, None);
}

pub(super) fn collect_balanced_tokens(
    tokens: &[Tok],
    idx: &mut usize,
    open: char,
    close: char,
) -> Vec<Tok> {
    let mut out = Vec::new();
    scan_balanced(tokens, idx, open, close, Some(&mut out));
    out
}

pub(super) fn collect_delimited_text(
    tokens: &[Tok],
    idx: &mut usize,
    open: char,
    close: char,
) -> String {
    let inner = collect_balanced_tokens(tokens, idx, open, close);
    render_tokens(&inner)
}

pub(super) fn collect_until_semicolon(tokens: &[Tok], idx: &mut usize) -> Vec<Tok> {
    let mut out = Vec::new();
    let mut nesting = Nesting::default();
    while let Some(tok) = tokens.get(*idx) {
        if nesting.is_top_level() && is_punct(tok, ';') {
            *idx += 1;
            break;
        }
        nesting.step(tok);
        out.push(tok.clone());
        *idx += 1;
    }
    out
}

/// How many brackets of each kind are open. A closing bracket without an
/// opening one, such as the `>` of a comparison, is ignored.
#[derive(Default)]
pub(super) struct Nesting {
    angle: usize,
    paren: usize,
    bracket: usize,
    brace: usize,
}

impl Nesting {
    pub(super) fn is_top_level(&self) -> bool {
        self.angle == 0 && self.in_angles_only()
    }

    /// Nothing but `<` is open. An item can compare values with `<`.
    pub(super) fn in_angles_only(&self) -> bool {
        self.paren == 0 && self.bracket == 0 && self.brace == 0
    }

    pub(super) fn step_char(&mut self, punct: char) {
        let (depth, opens) = match punct {
            '<' => (&mut self.angle, true),
            '>' => (&mut self.angle, false),
            '(' => (&mut self.paren, true),
            ')' => (&mut self.paren, false),
            '[' => (&mut self.bracket, true),
            ']' => (&mut self.bracket, false),
            '{' => (&mut self.brace, true),
            '}' => (&mut self.brace, false),
            _ => return,
        };
        *depth = if opens {
            *depth + 1
        } else {
            depth.saturating_sub(1)
        };
    }

    pub(super) fn step(&mut self, tok: &Tok) {
        if let TokKind::Punct(punct) = tok.kind {
            self.step_char(punct);
        }
    }
}

pub(super) fn collect_type_until_body_or_where(tokens: &[Tok], idx: &mut usize) -> String {
    let start = *idx;
    let mut nesting = Nesting::default();
    while let Some(tok) = tokens.get(*idx) {
        let ends = is_punct(tok, '{')
            || is_punct(tok, ';')
            || matches!(&tok.kind, TokKind::Ident(kw) if kw == "where");
        if ends && nesting.is_top_level() {
            break;
        }
        nesting.step(tok);
        *idx += 1;
    }
    render_tokens(&tokens[start..*idx])
}

pub(super) fn skip_item_tail(tokens: &[Tok], idx: &mut usize) {
    let mut nesting = Nesting::default();
    while let Some(tok) = tokens.get(*idx) {
        if nesting.in_angles_only() {
            if is_punct(tok, ';') {
                *idx += 1;
                return;
            }
            if is_punct(tok, '{') {
                skip_balanced(tokens, idx, '{', '}');
                return;
            }
        }
        nesting.step(tok);
        *idx += 1;
    }
}

pub(super) fn split_tokens_top_level_comma(tokens: &[Tok]) -> Vec<Vec<Tok>> {
    let mut res = Vec::new();
    let mut cur = Vec::new();
    let mut nesting = Nesting::default();
    for tok in tokens {
        if is_punct(tok, ',') && nesting.is_top_level() {
            res.push(std::mem::take(&mut cur));
            continue;
        }
        nesting.step(tok);
        cur.push(tok.clone());
    }
    if !cur.is_empty() {
        res.push(cur);
    }
    res
}

pub(super) fn find_top_level_colon(tokens: &[Tok]) -> Option<usize> {
    let mut nesting = Nesting::default();
    tokens.iter().position(|tok| {
        let found = is_punct(tok, ':') && nesting.is_top_level();
        nesting.step(tok);
        found
    })
}

pub(super) fn render_tokens(tokens: &[Tok]) -> String {
    let mut out = String::new();
    for (i, tok) in tokens.iter().enumerate() {
        if i > 0 {
            let prev = &tokens[i - 1].kind;
            let need_space = matches!(
                (prev, &tok.kind),
                (TokKind::Ident(_), TokKind::Ident(_))
                    | (TokKind::Lifetime(_), TokKind::Ident(_))
                    | (TokKind::Lifetime(_), TokKind::Punct('['))
                    | (TokKind::Punct(','), _)
                    | (TokKind::Punct('='), _)
                    | (_, TokKind::Punct('='))
                    | (TokKind::Arrow, _)
                    | (_, TokKind::Arrow)
            );
            if need_space {
                out.push(' ');
            }
        }
        match &tok.kind {
            TokKind::Ident(s) | TokKind::Lifetime(s) | TokKind::Literal(s) => out.push_str(s),
            TokKind::Punct(c) => out.push(*c),
            TokKind::DoubleColon => out.push_str("::"),
            TokKind::Arrow => out.push_str("->"),
        }
    }
    out
}

pub(super) fn tokenize_rust(src: &str) -> Vec<Tok> {
    let bytes = src.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0usize;
    let mut line = 1usize;

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\n' {
            line += 1;
            i += 1;
            continue;
        }
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // Line comment `//...`
        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Nested block comment `/* ... */`
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            let mut depth = 1usize;
            while i < bytes.len() && depth > 0 {
                if bytes[i] == b'\n' {
                    line += 1;
                    i += 1;
                } else if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        // Raw string literal `r"..."`, `r#"..."#`, `br#"..."#`
        if (b == b'r' || (b == b'b' && bytes.get(i + 1) == Some(&b'r')))
            && let Some((lit, new_i, added_lines)) = try_scan_raw_string(src, i)
        {
            tokens.push(Tok {
                kind: TokKind::Literal(lit),
                line,
            });
            line += added_lines;
            i = new_i;
            continue;
        }
        // Standard string literal `"..."` or byte string `b"..."`
        if b == b'"' || (b == b'b' && bytes.get(i + 1) == Some(&b'"')) {
            let start = i;
            if b == b'b' {
                i += 1;
            }
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());
                    continue;
                }
                if bytes[i] == b'\n' {
                    line += 1;
                }
                if bytes[i] == b'"' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            tokens.push(Tok {
                kind: TokKind::Literal(src[start..i].to_string()),
                line,
            });
            continue;
        }
        // Lifetime `'a` or char literal `'x'` / `'\n'`
        if b == b'\'' {
            let start = i;
            i += 1;
            if i < bytes.len() && bytes[i] == b'\\' {
                // Escaped char literal.
                i += 1;
                while i < bytes.len() && bytes[i] != b'\'' {
                    if bytes[i] == b'\n' {
                        line += 1;
                    }
                    i += 1;
                }
                if i < bytes.len() {
                    i += 1;
                }
                tokens.push(Tok {
                    kind: TokKind::Literal(src[start..i].to_string()),
                    line,
                });
                continue;
            }
            if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                // Single-char literal `'a'`.
                i += 2;
                tokens.push(Tok {
                    kind: TokKind::Literal(src[start..i].to_string()),
                    line,
                });
                continue;
            }
            // Lifetime `'ident`
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            tokens.push(Tok {
                kind: TokKind::Lifetime(src[start..i].to_string()),
                line,
            });
            continue;
        }
        // Identifier or raw identifier `r#ident`
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            if b == b'r' && bytes.get(i + 1) == Some(&b'#') {
                i += 2;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                tokens.push(Tok {
                    kind: TokKind::Ident(src[start + 2..i].to_string()),
                    line,
                });
                continue;
            }
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            tokens.push(Tok {
                kind: TokKind::Ident(src[start..i].to_string()),
                line,
            });
            continue;
        }
        // Number literal
        if b.is_ascii_digit() {
            let start = i;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'.')
            {
                i += 1;
            }
            tokens.push(Tok {
                kind: TokKind::Literal(src[start..i].to_string()),
                line,
            });
            continue;
        }
        // Two-char punctuation `::` and `->`
        if b == b':' && bytes.get(i + 1) == Some(&b':') {
            tokens.push(Tok {
                kind: TokKind::DoubleColon,
                line,
            });
            i += 2;
            continue;
        }
        if b == b'-' && bytes.get(i + 1) == Some(&b'>') {
            tokens.push(Tok {
                kind: TokKind::Arrow,
                line,
            });
            i += 2;
            continue;
        }
        // Single-char punctuation
        tokens.push(Tok {
            kind: TokKind::Punct(b as char),
            line,
        });
        i += 1;
    }

    tokens
}

fn try_scan_raw_string(src: &str, start: usize) -> Option<(String, usize, usize)> {
    let bytes = src.as_bytes();
    let mut i = start;
    if bytes.get(i) == Some(&b'b') {
        i += 1;
    }
    if bytes.get(i) != Some(&b'r') {
        return None;
    }
    i += 1;
    let mut hashes = 0usize;
    while bytes.get(i) == Some(&b'#') {
        hashes += 1;
        i += 1;
    }
    if bytes.get(i) != Some(&b'"') {
        return None;
    }
    i += 1;
    let mut added_lines = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            added_lines += 1;
        }
        if bytes[i] == b'"' {
            let mut matched = 0usize;
            while matched < hashes && bytes.get(i + 1 + matched) == Some(&b'#') {
                matched += 1;
            }
            if matched == hashes {
                let end = i + 1 + hashes;
                return Some((src[start..end].to_string(), end, added_lines));
            }
        }
        i += 1;
    }
    Some((src[start..].to_string(), bytes.len(), added_lines))
}

// ============================================================================
// String & Path Helpers
// ============================================================================

/// Strips a leading `&`, optional lifetime (`'a` / `'static`), and optional `mut`
/// qualifier from a Rust reference type or receiver parameter.
pub(super) fn strip_ref_prefix(s: &str) -> Option<(bool, &str)> {
    let mut rest = s.strip_prefix('&')?.trim_start();
    if let Some(after_tick) = rest.strip_prefix('\'') {
        let end = after_tick
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(after_tick.len());
        rest = after_tick[end..].trim_start();
    }
    let is_mut = if let Some(after_mut) = rest.strip_prefix("mut")
        && after_mut
            .chars()
            .next()
            .is_some_and(|c| c.is_whitespace() || c == '[' || c == '(')
    {
        rest = after_mut.trim_start();
        true
    } else {
        false
    };
    Some((is_mut, rest))
}

pub(super) fn join_mod_path(mod_path: &[String], leaf: &str) -> String {
    if mod_path.is_empty() {
        leaf.to_string()
    } else {
        format!("{}::{leaf}", mod_path.join("::"))
    }
}

pub(super) fn split_owner_and_item(
    path: &str,
    known_types: &BTreeMap<String, RustTypeItem>,
) -> (Option<String>, String) {
    if let Some((prefix, leaf)) = path.rsplit_once("::") {
        // Treat `Type::method` as owned if `prefix` is a known type or its last segment
        // starts with an uppercase ASCII letter (standard Rust type convention).
        let last_seg = prefix.rsplit("::").next().unwrap_or(prefix);
        let looks_like_type = known_types.contains_key(prefix)
            || last_seg
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_uppercase());
        if looks_like_type {
            return (Some(prefix.to_string()), leaf.to_string());
        }
        return (None, leaf.to_string());
    }
    (None, path.to_string())
}

pub(super) fn strip_call<'a>(s: &'a str, name: &str) -> Option<&'a str> {
    let rest = s.strip_prefix(name)?.trim_start();
    let inner = rest.strip_prefix('(')?.strip_suffix(')')?;
    Some(inner)
}

pub(super) fn normalize_whitespace(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

pub(super) fn strip_std_prefix(s: &str) -> &str {
    let trimmed = s.trim();
    for prefix in [
        "::std::string::",
        "std::string::",
        "::alloc::string::",
        "alloc::string::",
        "::std::vec::",
        "std::vec::",
        "::alloc::vec::",
        "alloc::vec::",
        "::std::option::",
        "std::option::",
        "::core::option::",
        "core::option::",
        "::std::result::",
        "std::result::",
        "::core::result::",
        "core::result::",
    ] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            return rest;
        }
    }
    trimmed
}

pub(super) fn strip_module_prefixes(s: &str) -> &str {
    s.trim()
        .trim_start_matches("::")
        .trim_start_matches("crate::")
        .trim_start_matches("self::")
}

pub(super) fn is_builtin_scalar_name(s: &str) -> bool {
    matches!(
        s,
        "i8" | "i16"
            | "i32"
            | "i64"
            | "u8"
            | "u16"
            | "u32"
            | "u64"
            | "isize"
            | "usize"
            | "f32"
            | "f64"
            | "bool"
            | "char"
    )
}

pub(super) fn is_simple_nominal_path(s: &str) -> bool {
    let trimmed = s.trim().trim_start_matches("::");
    if trimmed.is_empty() {
        return false;
    }
    trimmed.split("::").all(|seg| {
        let mut chars = seg.chars();
        let Some(first) = chars.next() else {
            return false;
        };
        (first.is_ascii_alphabetic() || first == '_')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

pub(super) fn split_generic_type(s: &str) -> Option<(&str, &str)> {
    let open = s.find('<')?;
    if !s.ends_with('>') {
        return None;
    }
    let head = s[..open].trim();
    let args = &s[open + 1..s.len() - 1];
    Some((head, args))
}

pub(super) fn split_top_level_comma(s: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut nesting = Nesting::default();

    for ch in s.chars() {
        if ch == ',' && nesting.is_top_level() {
            parts.push(cur.trim().to_string());
            cur.clear();
            continue;
        }
        nesting.step_char(ch);
        cur.push(ch);
    }
    if !cur.trim().is_empty() {
        parts.push(cur.trim().to_string());
    }
    parts
}
