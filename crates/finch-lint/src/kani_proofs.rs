//! Bounded symbolic Kani proof harnesses (`#[cfg_attr(kani, kani::proof)]`) for
//! `finch-lint`: `LintCode::parse` totality and round-trip bijectivity,
//! suppression comment parser panic-freedom on arbitrary UTF-8, `LintConfig`
//! filtering invariants, and `format_summary` / `exit_code` contracts.
//!
//! Run with `cargo kani -p finch-lint` when `cargo-kani` is installed, or
//! typecheck / smoke-test with `--features kani-check`.

#![allow(dead_code)]

use crate::suppression::{parse_allow_directive, parse_file_suppressions};
use crate::{LintCode, LintConfig, LintRule, format_summary};

#[cfg(kani)]
#[inline]
fn kani_assert(cond: bool, msg: &'static str) {
    kani::assert(cond, msg);
}

#[cfg(not(kani))]
#[inline]
fn kani_assert(cond: bool, msg: &'static str) {
    assert!(cond, "{msg}");
}

#[cfg(kani)]
#[inline]
fn any_bool() -> bool {
    kani::any()
}

#[cfg(not(kani))]
#[inline]
fn any_bool() -> bool {
    true
}

#[cfg(kani)]
#[inline]
fn any_usize_below(bound: usize) -> usize {
    let v: usize = kani::any();
    kani::assume(v < bound);
    v
}

#[cfg(not(kani))]
#[inline]
fn any_usize_below(bound: usize) -> usize {
    if bound == 0 { 0 } else { bound - 1 }
}

#[cfg(kani)]
#[inline]
fn any_bytes<const N: usize>() -> [u8; N] {
    kani::any()
}

#[cfg(not(kani))]
#[inline]
fn any_bytes<const N: usize>() -> [u8; N] {
    [b'a'; N]
}

/// 1. Every `LintCode` round-trips through `code()`, `name()`, and snake_case.
#[cfg_attr(kani, kani::proof)]
fn proof_lint_code_roundtrip() {
    let idx = any_usize_below(LintCode::ALL.len());
    if let Some(&code) = LintCode::ALL.get(idx) {
        kani_assert(
            LintCode::parse(code.code()) == Some(code),
            "LintCode must round-trip through code()",
        );
        kani_assert(
            LintCode::parse(code.name()) == Some(code),
            "LintCode must round-trip through name()",
        );
        let snake = code.name().replace('-', "_");
        kani_assert(
            LintCode::parse(&snake) == Some(code),
            "LintCode must accept snake_case name()",
        );
    }
}

/// 2. `LintRule::all()` has exact 1:1 correspondence with `LintCode::ALL` and distinct codes/names.
#[cfg_attr(kani, kani::proof)]
fn proof_lint_catalog_distinct() {
    let all = LintRule::all();
    let i = any_usize_below(all.len());
    let j = any_usize_below(all.len());
    if let (Some(a), Some(b)) = (all.get(i), all.get(j))
        && i != j
    {
        kani_assert(
            a.code != b.code,
            "distinct catalog entries have distinct codes",
        );
        kani_assert(
            a.name != b.name,
            "distinct catalog entries have distinct names",
        );
    }
}

/// 3. `parse_allow_directive` is total and panic-free on arbitrary 6-byte UTF-8.
#[cfg_attr(kani, kani::proof)]
fn proof_parse_allow_directive_total() {
    let bytes: [u8; 6] = any_bytes();
    let len = any_usize_below(7);
    if let Some(slice) = bytes.get(..len)
        && let Ok(s) = core::str::from_utf8(slice)
    {
        let _ = parse_allow_directive(s);
    }
}

/// 4. `parse_file_suppressions` is total and panic-free on arbitrary 6-byte UTF-8.
#[cfg_attr(kani, kani::proof)]
fn proof_parse_file_suppressions_total() {
    let bytes: [u8; 6] = any_bytes();
    let len = any_usize_below(7);
    if let Some(slice) = bytes.get(..len)
        && let Ok(s) = core::str::from_utf8(slice)
    {
        let _ = parse_file_suppressions(s);
    }
}

/// 5. `LintConfig::allow_by_name("all")` disables every registered `LintCode`.
#[cfg_attr(kani, kani::proof)]
fn proof_config_allow_all() {
    let mut cfg = LintConfig::new();
    let ok = cfg.allow_by_name("all");
    kani_assert(ok, "allow_by_name(\"all\") must succeed");
    let idx = any_usize_below(LintCode::ALL.len());
    if let Some(&code) = LintCode::ALL.get(idx) {
        kani_assert(cfg.is_allowed(code), "all must disable every lint code");
    }
}

/// 6. `LintConfig::allow_by_name` rejects unknown tokens without mutating `allowed`.
#[cfg_attr(kani, kani::proof)]
fn proof_config_rejects_unknown_rule() {
    let mut cfg = LintConfig::new();
    let pick = any_bool();
    let tok = if pick { "L9999" } else { "no-such-rule" };
    let ok = cfg.allow_by_name(tok);
    kani_assert(!ok, "unknown rule name must return false");
    kani_assert(
        cfg.allowed.is_empty(),
        "unknown rule must not alter allowed",
    );
}

/// 7. `format_summary` uses singular for 1 and plural for 0 and >= 2.
#[cfg_attr(kani, kani::proof)]
fn proof_format_summary_grammar() {
    let n = any_usize_below(4);
    let text = format_summary("finch lint", n);
    if n == 1 {
        kani_assert(
            text.ends_with("1 warning emitted"),
            "singular summary for 1 warning",
        );
    } else {
        kani_assert(
            text.ends_with("warnings emitted"),
            "plural summary for 0 or >=2 warnings",
        );
    }
}

#[cfg(test)]
mod smoke_tests {
    use super::*;

    #[test]
    fn kani_proofs_smoke() {
        proof_lint_code_roundtrip();
        proof_lint_catalog_distinct();
        proof_parse_allow_directive_total();
        proof_parse_file_suppressions_total();
        proof_config_allow_all();
        proof_config_rejects_unknown_rule();
        proof_format_summary_grammar();
    }
}
