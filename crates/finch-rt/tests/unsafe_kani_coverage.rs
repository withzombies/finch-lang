//! Mechanical verification gate enforcing **100% Kani proof coverage** for
//! every non-test `unsafe` block, `unsafe fn`, and `unsafe impl` in `finch-rt`.
//!
//! For every non-test `unsafe` site in `crates/finch-rt/src/**` (excluding
//! `kani_proofs/**` and `#[cfg(test)]` blocks), this test asserts:
//! 1. A nearby `// KANI: proof_<name>` traceability tag exists alongside its
//!    `// SAFETY:` invariant.
//! 2. Every tagged `proof_<name>` resolves to a real `#[cfg_attr(kani, kani::proof)]`
//!    (or `#[kani::proof]`) function in `crates/finch-rt/src/kani_proofs/**`.
//!
//! While Slice A (`verify/miri-kani-rt`) and Slice B (`verify/kani-rt-sched-sync`)
//! are developed on disjoint branches, this test checks all Slice A files and
//! automatically expands to 100% of `crates/finch-rt/src/**` as soon as
//! `crates/finch-rt/src/kani_proofs/ffi_and_io.rs` is present on `main`.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries =
        fs::read_dir(dir).unwrap_or_else(|e| panic!("failed to read {}: {e}", dir.display()));
    for entry in entries {
        let path = entry.unwrap().path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|s| s.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

/// Collects all defined Kani proof harness names (`proof_*`) from `kani_proofs/**`
/// that are annotated with `#[cfg_attr(kani, kani::proof)]` or `#[kani::proof]`.
fn collect_kani_proof_names(kani_dir: &Path) -> BTreeSet<String> {
    let mut files = Vec::new();
    collect_rs_files(kani_dir, &mut files);
    let mut names = BTreeSet::new();

    for path in files {
        let src = fs::read_to_string(&path).unwrap();
        let file = syn::parse_file(&src)
            .unwrap_or_else(|e| panic!("failed to parse {}: {e}", path.display()));
        collect_annotated_proofs(&file.items, &mut names);
    }
    names
}

/// Inspect the declaration's own attributes. A fixed lookback window
/// misses multiline stubs and can accidentally accept a preceding proof.
fn collect_annotated_proofs(items: &[syn::Item], names: &mut BTreeSet<String>) {
    for item in items {
        match item {
            syn::Item::Fn(f) => {
                let name = f.sig.ident.to_string();
                if name.starts_with("proof_") && f.attrs.iter().any(is_proof_attribute) {
                    names.insert(name);
                }
            }
            syn::Item::Mod(m) => {
                if let Some((_, items)) = &m.content {
                    collect_annotated_proofs(items, names);
                }
            }
            _ => {}
        }
    }
}

fn is_proof_attribute(attr: &syn::Attribute) -> bool {
    use syn::{Meta, Token, punctuated::Punctuated};
    let is_proof = |path: &syn::Path| {
        path.segments.len() == 2
            && path.segments[0].ident == "kani"
            && path.segments[1].ident == "proof"
    };
    if let Meta::Path(path) = &attr.meta {
        return is_proof(path);
    }
    if !attr.path().is_ident("cfg_attr") {
        return false;
    }
    let Ok(args) = attr.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated) else {
        return false;
    };
    let mut args = args.iter();
    matches!(args.next(), Some(Meta::Path(path)) if path.is_ident("kani"))
        && args.any(|arg| matches!(arg, Meta::Path(path) if is_proof(path)))
}

#[test]
fn proof_recognition_follows_attributes_across_stubs_but_never_between_items() {
    let file = syn::parse_file(
        r#"
        #[cfg_attr(kani, kani::proof)]
        #[cfg_attr(kani, kani::unwind(4))]
        #[cfg_attr(
            kani,
            kani::stub(crate::one, first)
        )]
        #[cfg_attr(
            kani,
            kani::stub(crate::two, second)
        )]
        pub(super) fn proof_wrapped() {}
        fn proof_unannotated() {}
        // #[kani::proof]
        fn proof_commented() {}
        #[cfg_attr(not(kani), kani::proof)]
        fn proof_wrong_condition() {}
        #[cfg_attr(kani, kani::proof_like)]
        fn proof_wrong_name() {}
        #[kani::proof]
        fn proof_previous() {}
        fn proof_neighbor() {}
        mod inner {
            #[kani::proof]
            fn proof_nested() {}
        }
    "#,
    )
    .unwrap();
    let mut names = BTreeSet::new();
    collect_annotated_proofs(&file.items, &mut names);
    assert_eq!(
        names,
        BTreeSet::from([
            "proof_nested".to_owned(),
            "proof_previous".to_owned(),
            "proof_wrapped".to_owned(),
        ])
    );
}

/// Strips line comments (`//...`) and double-quoted string literals from a single
/// source line so keyword scanning only inspects actual Rust tokens.
fn strip_comments_and_strings(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let bytes = line.as_bytes();
    let mut i = 0;
    let mut in_str = false;
    while i < bytes.len() {
        if !in_str && i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            break;
        }
        if bytes[i] == b'"' && (i == 0 || bytes[i - 1] != b'\\') {
            in_str = !in_str;
            out.push(' ');
            i += 1;
            continue;
        }
        if in_str {
            out.push(' ');
        } else {
            out.push(bytes[i] as char);
        }
        i += 1;
    }
    out
}

/// Returns `true` if `code` (already stripped of comments & strings) contains an
/// `unsafe` block, `unsafe fn`, `unsafe extern "C" fn`, or `unsafe impl` site
/// (ignoring `#[unsafe(no_mangle)]` attributes and `type Foo = unsafe extern ... fn`
/// function-pointer type aliases).
fn is_unsafe_site(code: &str) -> bool {
    let trimmed = code.trim();
    if trimmed.is_empty()
        || trimmed.starts_with("#[unsafe(")
        || trimmed.starts_with("pub type ")
        || trimmed.starts_with("pub(crate) type ")
        || trimmed.starts_with("type ")
    {
        return false;
    }
    // Tokenize into identifier/punctuation chunks to find standalone `unsafe`.
    let mut tokens = Vec::new();
    let mut cur = String::new();
    for ch in trimmed.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            cur.push(ch);
        } else {
            if !cur.is_empty() {
                tokens.push(std::mem::take(&mut cur));
            }
            if !ch.is_ascii_whitespace() {
                tokens.push(ch.to_string());
            }
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }

    for (idx, tok) in tokens.iter().enumerate() {
        if tok == "unsafe" {
            // Skip `#[unsafe(...)]` anywhere on the line.
            if idx >= 2 && tokens[idx - 1] == "[" && tokens[idx - 2] == "#" {
                continue;
            }
            // Skip function-pointer type annotations like `Option<unsafe extern "C" fn(...)>`
            // or parameter types `thunk: unsafe extern "C" fn(...)` (not definitions).
            if idx > 0
                && matches!(tokens[idx - 1].as_str(), ":" | "<" | "(" | ",")
                && tokens.get(idx + 1).map(String::as_str) == Some("extern")
            {
                continue;
            }
            return true;
        }
    }
    false
}

/// Extracts all `proof_<name>` identifiers from a `// KANI:` comment line.
fn extract_kani_tags(line: &str) -> Vec<String> {
    let Some((_, after)) = line.split_once("// KANI:") else {
        return Vec::new();
    };
    let mut tags = Vec::new();
    for part in after.split(|c: char| !c.is_ascii_alphanumeric() && c != '_') {
        if part.starts_with("proof_") {
            tags.push(part.to_owned());
        }
    }
    tags
}

#[test]
fn every_non_test_unsafe_in_finch_rt_has_valid_kani_proof_tag() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let src_dir = manifest_dir.join("src");
    let kani_dir = src_dir.join("kani_proofs");

    assert!(
        kani_dir.is_dir(),
        "expected Kani proofs directory at {}",
        kani_dir.display()
    );

    let known_proofs = collect_kani_proof_names(&kani_dir);
    assert!(
        !known_proofs.is_empty(),
        "no #[cfg_attr(kani, kani::proof)] proof_* harnesses found in {}",
        kani_dir.display()
    );

    let full_rt_mode = kani_dir.join("ffi_and_io.rs").exists();
    let mut files_to_scan = Vec::new();
    if full_rt_mode {
        collect_rs_files(&src_dir, &mut files_to_scan);
    } else {
        // Slice A scope before Slice B (`kani_proofs/ffi_and_io.rs`) merges onto `main`.
        for sub in ["arc", "collections"] {
            collect_rs_files(&src_dir.join(sub), &mut files_to_scan);
        }
        for file in ["codec.rs", "core_io.rs", "trap.rs"] {
            files_to_scan.push(src_dir.join(file));
        }
    }
    files_to_scan.sort();

    let mut total_unsafe_sites = 0usize;
    let mut missing_tags = Vec::new();
    let mut unknown_proofs = Vec::new();

    for path in files_to_scan {
        if path.starts_with(&kani_dir) {
            continue;
        }
        let rel = path.strip_prefix(&manifest_dir).unwrap_or(&path);
        let src = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = src.lines().collect();

        // Stop scanning at the start of a trailing `#[cfg(test)]` or `#[cfg(all(test, ...))]` module.
        let mut in_test_mod = false;
        let mut test_brace_depth = 0isize;
        let mut pending_test_attr = false;

        for (idx, line) in lines.iter().enumerate() {
            let trimmed = line.trim();
            if !in_test_mod {
                if trimmed.starts_with("#[cfg(test)]") || trimmed.starts_with("#[cfg(all(test,") {
                    pending_test_attr = true;
                    continue;
                }
                if pending_test_attr {
                    if trimmed.contains("mod ") && trimmed.contains('{') {
                        in_test_mod = true;
                        test_brace_depth = trimmed.matches('{').count() as isize
                            - trimmed.matches('}').count() as isize;
                        pending_test_attr = false;
                        continue;
                    } else if !trimmed.starts_with('#')
                        && !trimmed.starts_with("//")
                        && !trimmed.is_empty()
                    {
                        pending_test_attr = false;
                    }
                }
            } else {
                test_brace_depth +=
                    trimmed.matches('{').count() as isize - trimmed.matches('}').count() as isize;
                if test_brace_depth <= 0 {
                    in_test_mod = false;
                }
                continue;
            }

            let code = strip_comments_and_strings(line);
            if !is_unsafe_site(&code) {
                continue;
            }
            total_unsafe_sites += 1;

            // Search up to 14 lines above (covering multi-line `# Safety` doc blocks and attributes)
            // plus the current line for a `// KANI: proof_<name>` tag.
            let win_start = idx.saturating_sub(14);
            let mut found_tags = Vec::new();
            for j in (win_start..=idx).rev() {
                let tags = extract_kani_tags(lines[j]);
                if !tags.is_empty() {
                    found_tags.extend(tags);
                    break;
                }
                // Stop walking upward past a previous function body closing brace `}` if not in a doc block.
                if j < idx {
                    let prev_trim = lines[j].trim();
                    if prev_trim == "}" {
                        break;
                    }
                }
            }

            if found_tags.is_empty() {
                missing_tags.push(format!("{}:{}: {}", rel.display(), idx + 1, trimmed));
            } else {
                for tag in found_tags {
                    if !known_proofs.contains(&tag) {
                        unknown_proofs.push(format!(
                            "{}:{}: references unknown Kani proof `{tag}`",
                            rel.display(),
                            idx + 1
                        ));
                    }
                }
            }
        }
    }

    assert!(
        total_unsafe_sites > 0,
        "expected to find unsafe sites in finch-rt"
    );

    if !missing_tags.is_empty() || !unknown_proofs.is_empty() {
        let mut msg = String::new();
        if !missing_tags.is_empty() {
            msg.push_str(&format!(
                "\nMissing `// KANI: proof_<name>` tags ({} sites):\n",
                missing_tags.len()
            ));
            for item in missing_tags.iter().take(40) {
                msg.push_str(&format!("  - {item}\n"));
            }
        }
        if !unknown_proofs.is_empty() {
            msg.push_str(&format!(
                "\nDangling `// KANI:` proof references ({} sites):\n",
                unknown_proofs.len()
            ));
            for item in unknown_proofs.iter().take(40) {
                msg.push_str(&format!("  - {item}\n"));
            }
        }
        panic!("{msg}");
    }
}
