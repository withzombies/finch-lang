//! Resolve each proof in the crate that owns the operation. Generate the
//! solver selection and tag lookup from the same annotated declarations.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use super::collect_rs_files;

/// Keep the stream proofs in a separate process to release their working set.
/// The extra mega suites run with seeded inputs, except for proofs explicitly
/// promoted to symbolic checks. A smoke-only proof cannot justify an unsafe tag.
fn batch(module: &str, name: &str) -> Option<&'static str> {
    match module {
        "tbb_engine" => Some("streams"),
        "ring_queue" | "sched" | "sched_x64" | "scope_and_sync" | "uring" => Some("scheduler"),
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

pub(super) fn schedule(
    package: &str,
    src: &Path,
    inventory: &mut String,
) -> BTreeMap<String, String> {
    // Only crates whose selections are consumed by verify-kani.sh can
    // provide proof tags. New unsafe crates must join the gate explicitly.
    if !matches!(
        package,
        "finch-rt" | "finch-abi" | "finch-runtime" | "finch-bindgen"
    ) {
        return BTreeMap::new();
    }
    let dir = src.join("kani_proofs");
    let mut files = Vec::new();
    if dir.is_dir() {
        collect_rs_files(&dir, &mut files);
    }
    let root = src.join("kani_proofs.rs");
    if root.is_file() {
        files.push(root.clone());
    }
    let mut proofs = BTreeMap::new();
    for path in files {
        let text = fs::read_to_string(&path).unwrap();
        let file = syn::parse_file(&text)
            .unwrap_or_else(|e| panic!("failed to parse {}: {e}", path.display()));
        let mut module = String::from("kani_proofs");
        if path != root {
            for part in path.strip_prefix(&dir).unwrap().with_extension("").iter() {
                let part = part.to_str().unwrap();
                if part != "mod" {
                    module.push_str("::");
                    module.push_str(part);
                }
            }
        }
        collect_annotated_proofs(&file.items, &module, &mut proofs);
    }

    let mut selected = BTreeMap::new();
    for (name, module) in &proofs {
        // Identifier parsing and full package fingerprints currently run
        // with concrete inputs only. Do not accept either as a safety proof.
        if package == "finch-bindgen"
            && matches!(
                name.as_str(),
                "proof_snake_to_camel_identifier_validity"
                    | "proof_target_abi_version_and_fingerprint_determinism"
            )
        {
            continue;
        }
        let group = if package == "finch-rt" {
            let root = module.split("::").nth(1).unwrap_or_default();
            let Some(group) = batch(root, name) else {
                continue;
            };
            group
        } else {
            package
        };
        let full = format!("{module}::{name}");
        inventory.push_str(&format!("{group}\t{full}\n"));
        selected.insert(name.to_owned(), full);
    }
    assert!(!selected.is_empty(), "{package} selected no proofs");
    eprintln!(
        "{package} selected {} harnesses for Kani, {} reserved for smoke tests",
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
    let is_proof = |meta: &Meta| {
        let path = meta.path();
        if path.segments.len() != 2 || path.segments[0].ident != "kani" {
            return false;
        }
        let name = &path.segments[1].ident;
        match meta {
            Meta::Path(_) => name == "proof",
            Meta::List(args) => name == "proof_for_contract" && !args.tokens.is_empty(),
            Meta::NameValue(_) => false,
        }
    };
    if is_proof(&attr.meta) {
        return true;
    }
    if !attr.path().is_ident("cfg_attr") {
        return false;
    }
    let Ok(args) = attr.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated) else {
        return false;
    };
    let mut args = args.iter();
    matches!(args.next(), Some(Meta::Path(path)) if path.is_ident("kani")) && args.any(is_proof)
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
        #[cfg_attr(kani, kani::proof_for_contract(crate::narrow))]
        fn proof_narrow() {}
        #[kani::proof_for_contract(crate::widen)]
        fn proof_widen() {}
        #[cfg_attr(kani, kani::requires(value != 0))]
        fn requires_only() {}
        #[cfg_attr(kani, kani::stub_verified(crate::widen))]
        fn caller_only() {}
        #[kani::proof_for_contract()]
        fn missing_target() {}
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
            ("proof_narrow".into(), "example".into()),
            ("proof_widen".into(), "example".into()),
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
