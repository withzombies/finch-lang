//! Check runtime unsafe-site traceability and supply the symbolic proof list.
//!
//! A tag links an unsafe operation to a scheduled proof. It cannot tell us
//! whether the proof exercises this operation or states the right invariant.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::{BTreeMap, BTreeSet};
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

/// Keep the stream proofs in a separate process to release their working set.
/// The extra mega suites run with seeded inputs, except for proofs explicitly
/// promoted to symbolic checks. A smoke-only proof cannot justify an unsafe tag.
fn batch(module: &str, name: &str) -> Option<&'static str> {
    match module {
        "tbb_engine" => Some("streams"),
        "sched" | "sched_x64" | "scope_and_sync" | "uring" => Some("scheduler"),
        // Keep historical deque and scope sketches out of the release gate.
        "mega_sched_arm64"
            if name.starts_with("proof_arm64_")
                || name == "proof_scope_cancel_mask_depth_nesting" =>
        {
            Some("scheduler")
        }
        "mega_sync_protocols"
            if name == "proof_mutex_committed_grant_mutual_exclusion_and_once_unlock" =>
        {
            Some("scheduler")
        }
        other if other.starts_with("mega_") => None,
        _ => Some("runtime"),
    }
}

fn collect_kani_proof_names(kani_dir: &Path) -> BTreeSet<String> {
    let mut files = Vec::new();
    collect_rs_files(kani_dir, &mut files);
    let mut proofs = BTreeMap::new();
    for path in files {
        let src = fs::read_to_string(&path).unwrap();
        let file = syn::parse_file(&src)
            .unwrap_or_else(|e| panic!("failed to parse {}: {e}", path.display()));
        let module = path.file_stem().unwrap().to_str().unwrap();
        collect_annotated_proofs(&file.items, module, &mut proofs);
    }

    let mut inventory = String::new();
    let mut selected = BTreeSet::new();
    for (name, module) in &proofs {
        let root = module.split("::").next().unwrap();
        if let Some(group) = batch(root, name) {
            inventory.push_str(&format!("{group}\tkani_proofs::{module}::{name}\n"));
            selected.insert(name.clone());
        }
    }
    if let Some(path) = std::env::var_os("FINCH_KANI_INVENTORY") {
        fs::write(path, inventory).unwrap();
    }
    eprintln!(
        "{} runtime harnesses selected for Kani, {} reserved for smoke tests",
        selected.len(),
        proofs.len() - selected.len()
    );
    selected
}

/// Inspect the declaration's own attributes. A fixed lookback window
/// misses multiline stubs and can accidentally accept a preceding proof.
fn collect_annotated_proofs(
    items: &[syn::Item],
    module: &str,
    proofs: &mut BTreeMap<String, String>,
) {
    for item in items {
        match item {
            syn::Item::Fn(f) => {
                let name = f.sig.ident.to_string();
                if !f.attrs.iter().any(is_proof_attribute) {
                    assert!(
                        !name.starts_with("proof_"),
                        "missing Kani annotation on {module}::{name}"
                    );
                    continue;
                }
                assert!(
                    name.starts_with("proof_"),
                    "unexpected Kani harness name {name}"
                );
                let previous = proofs.insert(name.clone(), module.to_owned());
                assert!(
                    previous.is_none(),
                    "ambiguous Kani tag {name} in {previous:?} and {module}"
                );
            }
            syn::Item::Mod(m) => {
                if let Some((_, items)) = &m.content {
                    collect_annotated_proofs(items, &format!("{module}::{}", m.ident), proofs);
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
        fn unannotated() {}
        // #[kani::proof]
        fn commented() {}
        #[cfg_attr(not(kani), kani::proof)]
        fn wrong_condition() {}
        #[cfg_attr(kani, kani::proof_like)]
        fn wrong_name() {}
        #[kani::proof]
        fn proof_previous() {}
        fn neighbor() {}
        mod inner {
            #[kani::proof]
            fn proof_nested() {}
        }
    "#,
    )
    .unwrap();
    let mut names = BTreeMap::new();
    collect_annotated_proofs(&file.items, "example", &mut names);
    assert_eq!(
        names,
        BTreeMap::from([
            ("proof_nested".into(), "example::inner".into()),
            ("proof_previous".into(), "example".into()),
            ("proof_wrapped".into(), "example".into()),
        ])
    );
}

#[test]
#[should_panic(expected = "missing Kani annotation")]
fn removing_an_annotation_cannot_silently_shrink_the_gate() {
    let file = syn::parse_file("fn proof_unmarked() {}").unwrap();
    collect_annotated_proofs(&file.items, "example", &mut BTreeMap::new());
}

#[test]
#[should_panic(expected = "ambiguous Kani tag")]
fn distinct_modules_cannot_justify_the_same_tag() {
    let file = syn::parse_file(
        "#[kani::proof] fn proof_one() {} mod nested { #[kani::proof] fn proof_one() {} }",
    )
    .unwrap();
    collect_annotated_proofs(&file.items, "example", &mut BTreeMap::new());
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

    let mut files_to_scan = Vec::new();
    collect_rs_files(&src_dir, &mut files_to_scan);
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
                            "{}:{}: references an unknown or unscheduled Kani proof `{tag}`",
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

    eprintln!("Scanned {total_unsafe_sites} runtime unsafe sites");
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
