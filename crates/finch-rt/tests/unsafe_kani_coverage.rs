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
        "mega_sync_protocols" => match name {
            "proof_mutex_committed_grant_mutual_exclusion_and_once_unlock"
            | "proof_real_semaphore_try_acquire_release_conservation" => Some("scheduler"),
            _ => None,
        },
        "mega_arc_weak" => match name {
            "proof_arc_real_local_shared_lifecycle_zero_leak"
            | "proof_arc_real_alloc_shared_starts_negative_one" => Some("runtime"),
            _ => None,
        },
        "mega_utf8_codec" => match name {
            "proof_utf8_real_rt_string_slice_utf8_soundness"
            | "proof_utf8_exact_byte_equality_non_normalizing"
            | "proof_utf8_real_string_from_utf8_roundtrip_zero_leak" => Some("runtime"),
            _ => None,
        },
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

#[path = "unsafe_kani_coverage/sites.rs"]
mod sites;

use sites::tagged_sites;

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

        let sites =
            tagged_sites(&src).unwrap_or_else(|e| panic!("failed to parse {}: {e}", rel.display()));
        for (idx, found_tags) in sites {
            let trimmed = lines[idx].trim();
            total_unsafe_sites += 1;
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
