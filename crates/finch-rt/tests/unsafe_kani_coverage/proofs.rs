//! Resolve each proof in the crate that owns the operation. Generate the
//! solver selection and tag lookup from the same annotated declarations.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use super::collect_rs_files;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProofKind {
    Ordinary,
    Contract,
}

/// Every harness runs under Kani. This only says in which process: the
/// stream proofs run apart to release their working set, and the scheduler
/// job takes the scheduler's own.
fn batch(module: &str, kind: ProofKind) -> &'static str {
    // The runtime job checks every finch-rt contract against the compiled
    // metadata and the solver receipts from that same job. This includes
    // contracts next to ordinary scheduler and stream proofs.
    if kind == ProofKind::Contract {
        return "runtime";
    }
    match module {
        "tbb_engine" => "streams",
        "ring_queue"
        | "sched"
        | "sched_x64"
        | "scope_and_sync"
        | "uring"
        | "mega_sched_arm64"
        | "mega_sync_protocols" => "scheduler",
        _ => "runtime",
    }
}

/// The crates whose unsafe sites name proofs with `// KANI:`.
fn has_proof_tags(package: &str) -> bool {
    matches!(
        package,
        "finch-rt" | "finch-abi" | "finch-runtime" | "finch-bindgen" | "finchc"
    )
}

/// The module that a source file of a library defines.
fn module_of(src: &Path, path: &Path) -> Vec<String> {
    let mut parts = Vec::new();
    for part in path.strip_prefix(src).unwrap().with_extension("").iter() {
        let part = part.to_str().unwrap();
        if part != "mod" && !(parts.is_empty() && part == "lib") {
            parts.push(part.to_owned());
        }
    }
    parts
}

/// Lists every harness of the crate for the gate, and returns the proofs
/// that an unsafe site of the crate may name.
pub(super) fn schedule(
    package: &str,
    src: &Path,
    inventory: &mut String,
) -> BTreeMap<String, String> {
    let mut files = Vec::new();
    if src.is_dir() {
        collect_rs_files(src, &mut files);
    }
    files.sort();
    let mut selected = BTreeMap::new();
    let mut count = 0;
    for path in files {
        let text = fs::read_to_string(&path).unwrap();
        if !text.contains("kani") {
            continue;
        }
        let file = syn::parse_file(&text)
            .unwrap_or_else(|e| panic!("failed to parse {}: {e}", path.display()));
        let parts = module_of(src, &path);
        let mut proofs = BTreeMap::new();
        collect_annotated_proofs(&file.items, &parts.join("::"), &mut proofs);
        if proofs.is_empty() {
            continue;
        }
        // The gate runs the library. A harness elsewhere would never run.
        let first = parts.first().map(String::as_str);
        assert!(
            !matches!(first, Some("main" | "bin")),
            "{}: move this Kani harness into the library, the gate runs only that",
            path.display()
        );
        let tags = has_proof_tags(package) && first == Some("kani_proofs");
        for (name, (module, kind)) in proofs {
            let group = if package == "finch-rt" {
                let root = if tags {
                    parts.get(1).map_or("", String::as_str)
                } else {
                    ""
                };
                batch(root, kind)
            } else {
                package
            };
            let full = format!("{module}::{name}");
            inventory.push_str(&format!("{group}\t{full}\n"));
            count += 1;
            if tags {
                let previous = selected.insert(name.clone(), full);
                assert!(previous.is_none(), "ambiguous Kani tag {name} in {package}");
            }
        }
    }
    assert!(
        !has_proof_tags(package) || !selected.is_empty(),
        "{package} selected no proofs"
    );
    if count > 0 {
        eprintln!("{package} schedules {count} harnesses for Kani");
    }
    selected
}

/// Inspect the declaration's own attributes. A fixed lookback window
/// misses multiline stubs and can accidentally accept a preceding proof.
fn collect_annotated_proofs(
    items: &[syn::Item],
    module: &str,
    proofs: &mut BTreeMap<String, (String, ProofKind)>,
) {
    for item in items {
        match item {
            syn::Item::Fn(f) => {
                let name = f.sig.ident.to_string();
                let Some(kind) = f.attrs.iter().find_map(proof_kind) else {
                    assert!(
                        !name.starts_with("proof_"),
                        "missing Kani annotation on {module}::{name}"
                    );
                    continue;
                };
                assert!(
                    name.starts_with("proof_"),
                    "unexpected Kani harness name {name}"
                );
                let previous = proofs.insert(name.clone(), (module.to_owned(), kind));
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

fn proof_kind(attr: &syn::Attribute) -> Option<ProofKind> {
    use syn::{Meta, Token, punctuated::Punctuated};
    let classify = |meta: &Meta| {
        let path = meta.path();
        if path.segments.len() != 2 || path.segments[0].ident != "kani" {
            return None;
        }
        let name = &path.segments[1].ident;
        match meta {
            Meta::Path(_) if name == "proof" => Some(ProofKind::Ordinary),
            Meta::List(args) if name == "proof_for_contract" && !args.tokens.is_empty() => {
                Some(ProofKind::Contract)
            }
            _ => None,
        }
    };
    if !attr.path().is_ident("cfg_attr") {
        return classify(&attr.meta);
    }
    let args = attr
        .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
        .ok()?;
    let mut args = args.iter();
    if !matches!(args.next(), Some(Meta::Path(path)) if path.is_ident("kani")) {
        return None;
    }
    args.find_map(classify)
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
            (
                "proof_nested".into(),
                ("example::inner".into(), ProofKind::Ordinary)
            ),
            (
                "proof_previous".into(),
                ("example".into(), ProofKind::Ordinary)
            ),
            (
                "proof_narrow".into(),
                ("example".into(), ProofKind::Contract)
            ),
            (
                "proof_widen".into(),
                ("example".into(), ProofKind::Contract)
            ),
            (
                "proof_wrapped".into(),
                ("example".into(), ProofKind::Ordinary)
            ),
        ])
    );
}

#[test]
fn runtime_contracts_stay_with_their_metadata_audit() {
    for (module, ordinary) in [("uring", "scheduler"), ("tbb_engine", "streams")] {
        assert_eq!(batch(module, ProofKind::Ordinary), ordinary);
        assert_eq!(batch(module, ProofKind::Contract), "runtime");
    }
}

#[test]
fn no_harness_is_left_out_of_the_gate() {
    for module in ["mega_arc_weak", "mega_collections_cow", "array", ""] {
        assert_eq!(batch(module, ProofKind::Ordinary), "runtime");
    }
    assert_eq!(
        batch("mega_sync_protocols", ProofKind::Ordinary),
        "scheduler"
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
