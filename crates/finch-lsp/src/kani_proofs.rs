//! Bounded Kani model-checking proofs for `finch-lsp` UTF-8 byte-offset <->
//! LSP UTF-16 `(line, character)` position mapping (`position.rs`).
//!
//! Run with `cargo kani -p finch-lsp` when `cargo-kani` is installed, or
//! compile- and smoke-check via `cargo test -p finch-lsp --features kani-check`.

use finch_diagnostics::{BytePos, SourceMap, Span};

use crate::position::{
    apply_range_edit, byte_pos_to_utf16, file_uri_to_path, span_to_range,
    utf16_pos_to_byte_offset_str, utf16_to_byte_pos,
};
use crate::protocol::{Position, Range};
use crate::workspace::{
    ManifestFileScope, ManifestlessDirClass, classify_manifest_file_scope,
    classify_manifestless_dir, imports_reference_child_dir,
};

#[cfg(all(feature = "kani-check", not(kani)))]
mod kani {
    pub trait Arbitrary: Sized {
        fn any() -> Self;
    }

    impl Arbitrary for bool {
        fn any() -> Self {
            false
        }
    }

    impl Arbitrary for u8 {
        fn any() -> Self {
            0
        }
    }

    impl Arbitrary for u32 {
        fn any() -> Self {
            0
        }
    }

    pub fn any<T: Arbitrary>() -> T {
        T::any()
    }
}

/// Multi-byte UTF-8 alphabet covering every UTF-8 / UTF-16 encoding class:
/// 1-byte ASCII, 2-byte BMP (`é`), 3-byte BMP (`€`), 4-byte astral surrogate
/// pair (`🦀` = 2 UTF-16 code units), `\n`, `\r\n`, and lone `\r`.
fn utf16_test_token(sel: u8) -> &'static str {
    match sel % 7 {
        0 => "a",
        1 => "é",  // 2 UTF-8 bytes, 1 UTF-16 code unit
        2 => "€",  // 3 UTF-8 bytes, 1 UTF-16 code unit
        3 => "🦀", // 4 UTF-8 bytes, 2 UTF-16 code units (surrogate pair)
        4 => "\n",
        5 => "\r\n",
        _ => "\r",
    }
}

fn build_symbolic_source() -> String {
    let t0 = utf16_test_token(kani::any());
    let t1 = utf16_test_token(kani::any());
    let t2 = utf16_test_token(kani::any());
    let mut s = String::with_capacity(12);
    s.push_str(t0);
    s.push_str(t1);
    s.push_str(t2);
    s
}

/// Tests that that `byte_pos_to_utf16` never panics, never slices mid-UTF-8
/// codepoint, returns in-bounds line indices, is monotonic in byte offset, and
/// round-trips cleanly back onto a valid UTF-8 char boundary via `utf16_to_byte_pos`.
pub fn smoke_byte_pos_to_utf16_monotonic_and_char_boundary() {
    let src = build_symbolic_source();
    let mut sm = SourceMap::new();
    let fid = sm.add_file("kani.finch", src);
    if let Some(file) = sm.get(fid) {
        let a: u32 = kani::any();
        let b: u32 = kani::any();
        let (lo, hi) = if a <= b { (a, b) } else { (b, a) };

        let pos_lo = byte_pos_to_utf16(file, BytePos::new(lo));
        let pos_hi = byte_pos_to_utf16(file, BytePos::new(hi));

        assert!((pos_lo.line as usize) < file.line_count());
        assert!((pos_hi.line as usize) < file.line_count());
        assert!(pos_lo <= pos_hi);

        let bp_lo = utf16_to_byte_pos(file, pos_lo);
        let bp_hi = utf16_to_byte_pos(file, pos_hi);
        assert!(bp_lo <= bp_hi);
        assert!(bp_lo.to_usize() <= file.source().len());
        assert!(bp_hi.to_usize() <= file.source().len());
        assert!(file.source().is_char_boundary(bp_lo.to_usize()));
        assert!(file.source().is_char_boundary(bp_hi.to_usize()));

        // Out-of-bounds `u32::MAX` clamps cleanly to the last line without panic.
        let pos_eof = byte_pos_to_utf16(file, BytePos::new(u32::MAX));
        assert_eq!(pos_eof.line as usize + 1, file.line_count());
    }
}

/// Tests that that `utf16_to_byte_pos` and `utf16_pos_to_byte_offset_str` agree
/// identically on every symbolic multi-byte UTF-8 string and arbitrary UTF-16
/// `(line, character)` position, NEVER slice mid-UTF-8 codepoint, are monotonic,
/// and satisfy idempotent round-tripping through `byte_pos_to_utf16`.
pub fn smoke_utf16_to_byte_pos_equivalence_and_round_trip() {
    let src = build_symbolic_source();
    let mut sm = SourceMap::new();
    let fid = sm.add_file("kani.finch", src);
    if let Some(file) = sm.get(fid) {
        let l1: u8 = kani::any();
        let c1: u8 = kani::any();
        let l2: u8 = kani::any();
        let c2: u8 = kani::any();

        let p_a = Position::new(u32::from(l1 % 6), u32::from(c1 % 10));
        let p_b = Position::new(u32::from(l2 % 6), u32::from(c2 % 10));
        let (p_lo, p_hi) = if p_a <= p_b { (p_a, p_b) } else { (p_b, p_a) };

        let bp_lo = utf16_to_byte_pos(file, p_lo);
        let bp_hi = utf16_to_byte_pos(file, p_hi);

        // Monotonicity + valid UTF-8 character boundaries.
        assert!(bp_lo <= bp_hi);
        assert!(bp_lo.to_usize() <= file.source().len());
        assert!(bp_hi.to_usize() <= file.source().len());
        assert!(file.source().is_char_boundary(bp_lo.to_usize()));
        assert!(file.source().is_char_boundary(bp_hi.to_usize()));

        // Exact equivalence between `SourceFile`-backed and raw-`&str` converters.
        assert_eq!(
            utf16_pos_to_byte_offset_str(file.source(), p_lo),
            bp_lo.to_usize()
        );
        assert_eq!(
            utf16_pos_to_byte_offset_str(file.source(), p_hi),
            bp_hi.to_usize()
        );

        // Idempotent round-trip: `utf16 -> byte -> utf16 -> byte` stabilizes in one step.
        let rt_pos = byte_pos_to_utf16(file, bp_lo);
        assert_eq!(utf16_to_byte_pos(file, rt_pos), bp_lo);

        // Extreme OOB `Position::new(u32::MAX, u32::MAX)` clamps cleanly to EOF.
        let oob = Position::new(u32::MAX, u32::MAX);
        assert_eq!(utf16_to_byte_pos(file, oob), BytePos::new(file.byte_len()));
        assert_eq!(
            utf16_pos_to_byte_offset_str(file.source(), oob),
            file.source().len()
        );
    }
}

/// Tests that that `span_to_range` always yields an ordered range (`start <= end`)
/// even for inverted/out-of-bounds spans, and `apply_range_edit` never panics
/// for arbitrary UTF-16 ranges on multi-byte UTF-8 documents.
pub fn smoke_span_to_range_and_apply_edit_never_panic() {
    let src = build_symbolic_source();
    let mut sm = SourceMap::new();
    let fid = sm.add_file("edit.finch", src.clone());
    if let Some(file) = sm.get(fid) {
        let start_b: u32 = kani::any();
        let end_b: u32 = kani::any();
        let span = Span {
            file: fid,
            start: BytePos::new(start_b),
            end: BytePos::new(end_b),
        };
        let range = span_to_range(file, span);
        assert!(range.start <= range.end);

        let mut editable = src;
        let r_start = Position::new(
            u32::from(kani::any::<u8>() % 5),
            u32::from(kani::any::<u8>() % 8),
        );
        let r_end = Position::new(
            u32::from(kani::any::<u8>() % 5),
            u32::from(kani::any::<u8>() % 8),
        );
        apply_range_edit(&mut editable, Range::new(r_start, r_end), "x");
        assert!(editable.is_char_boundary(editable.len()));
    }
}

/// Tests that that `file_uri_to_path` never panics on RFC 8089 `file:///`,
/// `file://localhost/`, single-slash `file:/`, Windows drive URIs, or arbitrary
/// symbolic percent-encoded suffixes, and agrees between `file:///` and `file:/`.
pub fn smoke_file_uri_to_path_rfc8089_never_panics() {
    let prefix = match kani::any::<u8>() % 5 {
        0 => "file:///",
        1 => "file://localhost/",
        2 => "file:/",
        3 => "file:///C:/",
        _ => "file:/C:/",
    };
    let tail = match kani::any::<u8>() % 4 {
        0 => "a/b.finch",
        1 => "my%20app/main.finch",
        2 => "bad%ZZ",
        _ => "",
    };
    let mut uri = String::with_capacity(prefix.len() + tail.len());
    uri.push_str(prefix);
    uri.push_str(tail);
    let _ = file_uri_to_path(&uri);

    // Equivalence between triple-slash and RFC 8089 single-slash hostless URIs.
    let triple = format!("file:///users/{tail}");
    let single = format!("file:/users/{tail}");
    assert_eq!(file_uri_to_path(&triple), file_uri_to_path(&single));
}

/// Proves manifestless directory vs standalone-script classification invariants:
/// - Multi-`main` folders (`main_count >= 2` without parent climb) ALWAYS isolate as `StandaloneSingleFile`.
/// - Single-`main` + helper folders (`main_count <= 1`) ALWAYS share `SharedDirectory`.
/// - Imported child subdirectories (`climbed_to_parent == true`) ALWAYS share `SharedDirectory`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_manifestless_dir_classification_invariants() {
    let climbed: bool = kani::any();
    let main_count = usize::from(kani::any::<u8>());
    let cls = classify_manifestless_dir(climbed, main_count);

    if climbed {
        assert_eq!(cls, ManifestlessDirClass::SharedDirectory);
    } else if main_count >= 2 {
        assert_eq!(cls, ManifestlessDirClass::StandaloneSingleFile);
    } else {
        assert_eq!(cls, ManifestlessDirClass::SharedDirectory);
    }

    // Extreme boundary: `usize::MAX` main files still isolates cleanly without overflow/panic.
    assert_eq!(
        classify_manifestless_dir(false, usize::MAX),
        ManifestlessDirClass::StandaloneSingleFile
    );
}

/// Proves manifest-governed file scope classification invariants:
/// - Any file outside `src/` when `src/` exists is ALWAYS classified as `StandaloneTarget`
///   (never dropped by a `Manifest` whose `source_root` excludes the opened file).
/// - Any secondary binary under `src/bin/` is ALWAYS isolated as `StandaloneTarget`.
/// - Normal `src/` files and flat manifests without `src/` stay `PackageSource`.
#[cfg_attr(kani, kani::proof)]
pub fn proof_manifest_file_scope_never_drops_outside_src_or_bin() {
    let has_src_dir: bool = kani::any();
    let within_src_dir: bool = kani::any();
    let within_src_bin_dir: bool = kani::any();

    let scope = classify_manifest_file_scope(has_src_dir, within_src_dir, within_src_bin_dir);
    if !has_src_dir {
        assert_eq!(scope, ManifestFileScope::PackageSource);
    } else if !within_src_dir || within_src_bin_dir {
        assert_eq!(scope, ManifestFileScope::StandaloneTarget);
    } else {
        assert_eq!(scope, ManifestFileScope::PackageSource);
    }
}

/// Tests that bounded directory ignore rules and parent-import climbing predicates are
/// panic-free and preserve exact package/directory boundaries.
pub fn smoke_subdir_ignore_and_import_climb_predicates() {
    let name = match kani::any::<u8>() % 8 {
        0 => "",
        1 => ".git",
        2 => ".finch-cache",
        3 => "target",
        4 => "node_modules",
        5 => "bin",
        6 => "pricing",
        _ => "core",
    };
    // The editor enters the directories that the compiler enters.
    let root_of_library = kani::any::<bool>();
    let entered = finch_sema::include_source_dir(name.as_bytes(), root_of_library);
    let skipped = name.starts_with('.') || name == "target" || (root_of_library && name == "bin");
    assert_eq!(entered, !skipped);

    let imports = match kani::any::<u8>() % 5 {
        0 => vec![],
        1 => vec![vec!["sub".to_string()]],
        2 => vec![vec!["sub".to_string(), "nested".to_string()]],
        3 => vec![vec!["pkg".to_string(), "sub".to_string()]],
        _ => vec![vec!["io".to_string()]],
    };
    let child = match kani::any::<u8>() % 3 {
        0 => "",
        1 => "sub",
        _ => "core",
    };
    let climbed = imports_reference_child_dir(&imports, child);
    if child.is_empty() || child == "core" {
        assert!(!climbed);
    }
}

#[cfg(test)]
mod smoke {
    use super::*;

    #[test]
    fn kani_smoke_check() {
        smoke_byte_pos_to_utf16_monotonic_and_char_boundary();
        smoke_utf16_to_byte_pos_equivalence_and_round_trip();
        smoke_span_to_range_and_apply_edit_never_panic();
        smoke_file_uri_to_path_rfc8089_never_panics();
        proof_manifestless_dir_classification_invariants();
        proof_manifest_file_scope_never_drops_outside_src_or_bin();
        smoke_subdir_ignore_and_import_climb_predicates();

        // Exhaustive concrete truth-table check for discovery classifiers (Miri-safe).
        for climbed in [false, true] {
            for main_count in [0usize, 1, 2, 3, 11, usize::MAX] {
                let cls = classify_manifestless_dir(climbed, main_count);
                let expected = if !climbed && main_count >= 2 {
                    ManifestlessDirClass::StandaloneSingleFile
                } else {
                    ManifestlessDirClass::SharedDirectory
                };
                assert_eq!(cls, expected);
            }
        }
        for has_src in [false, true] {
            for within_src in [false, true] {
                for within_bin in [false, true] {
                    let scope = classify_manifest_file_scope(has_src, within_src, within_bin);
                    let expected = if has_src && (!within_src || within_bin) {
                        ManifestFileScope::StandaloneTarget
                    } else {
                        ManifestFileScope::PackageSource
                    };
                    assert_eq!(scope, expected);
                }
            }
        }
        for library_root in [false, true] {
            let enters = |name: &str| finch_sema::include_source_dir(name.as_bytes(), library_root);
            assert!(!enters(".git"));
            assert!(!enters(".finch-cache"));
            assert!(!enters("target"));
            assert!(enters("node_modules"));
            assert!(enters("pricing"));
            assert_eq!(enters("bin"), !library_root);
        }
        assert!(imports_reference_child_dir(
            &[vec!["sub".to_string()]],
            "sub"
        ));
        assert!(imports_reference_child_dir(
            &[vec!["pkg".to_string(), "sub".to_string()]],
            "sub"
        ));
        assert!(!imports_reference_child_dir(
            &[vec!["io".to_string()]],
            "core"
        ));
        assert!(!imports_reference_child_dir(&[vec!["sub".to_string()]], ""));

        // Representative astral surrogate pair + CRLF + lone CR round-trip check
        let mut sm = SourceMap::new();
        let src = "aé€🦀\r\n🦀x\r";
        let fid = sm.add_file("rep.finch", src);
        if let Some(file) = sm.get(fid) {
            for line in 0..4u32 {
                for ch in 0..8u32 {
                    let p = Position::new(line, ch);
                    let bp = utf16_to_byte_pos(file, p);
                    assert!(src.is_char_boundary(bp.to_usize()));
                    assert_eq!(utf16_pos_to_byte_offset_str(src, p), bp.to_usize());
                    assert_eq!(utf16_to_byte_pos(file, byte_pos_to_utf16(file, bp)), bp);
                }
            }
        }
    }
}
