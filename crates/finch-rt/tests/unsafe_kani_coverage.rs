//! Pair every production unsafe operation with a safety contract and at
//! least one scheduled proof in its own crate. A reference establishes
//! traceability. Measuring reach and checking the property are separate.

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

#[path = "unsafe_kani_coverage/proofs.rs"]
mod proofs;
#[path = "unsafe_kani_coverage/sites.rs"]
mod sites;

#[derive(Default)]
struct Audit {
    errors: Vec<String>,
    rows: Vec<String>,
}

impl Audit {
    fn check(&mut self, label: &str, src: &str, selected: &BTreeMap<String, String>) -> usize {
        if !src.contains("unsafe") {
            return 0;
        }
        let sites =
            sites::tagged_sites(src).unwrap_or_else(|e| panic!("failed to parse {label}: {e}"));
        for site in &sites {
            let location = format!("{label}:{}:{}", site.line, site.column);
            if !site.safety {
                self.errors.push(format!(
                    "{location}: explain this unsafe {} with // SAFETY: or /// # Safety",
                    site.kind
                ));
            }
            if site.proofs.is_empty() {
                self.errors
                    .push(format!("{location}: missing // KANI: proof_<name>"));
            }
            let mut proofs = BTreeSet::new();
            for tag in &site.proofs {
                if let Some(name) = selected.get(tag) {
                    proofs.insert(name.as_str());
                } else {
                    self.errors
                        .push(format!("{location}: unknown or unscheduled proof `{tag}`"));
                }
            }
            let names = proofs.into_iter().collect::<Vec<_>>().join(",");
            let entry = site
                .entry
                .map(|offset| offset.to_string())
                .unwrap_or_default();
            self.rows.push(format!(
                "{label}\t{}\t{}\t{}\t{entry}\t{names}\n",
                site.line, site.column, site.kind
            ));
        }
        sites.len()
    }

    fn emitted(&mut self, dir: &Path, selected: &BTreeMap<String, String>) {
        for name in ["standalone.rs", "linked.rs", "tokio.rs"] {
            let src = fs::read_to_string(dir.join(name))
                .unwrap_or_else(|e| panic!("missing generated fixture {name}: {e}"));
            let count = self.check(&format!("generated/{name}"), &src, selected);
            assert!(count > 0, "empty shim audit for {name}");
            eprintln!("Scanned {count} unsafe sites in generated/{name}");
        }
    }
}

#[test]
fn every_production_unsafe_site_has_a_contract_and_a_scheduled_proof() {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let crates = manifest.parent().unwrap();
    let mut packages = fs::read_dir(crates)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|dir| dir.join("Cargo.toml").is_file())
        .collect::<Vec<_>>();
    packages.sort();
    let mut audit = Audit::default();
    let mut inventory = String::new();
    let mut scheduled = BTreeSet::new();
    for dir in packages {
        let package = dir.file_name().unwrap().to_str().unwrap();
        let src = dir.join("src");
        let selected = proofs::schedule(package, &src, &mut inventory);
        let mut files = Vec::new();
        if src.is_dir() {
            collect_rs_files(&src, &mut files);
        }
        if dir.join("build.rs").is_file() {
            files.push(dir.join("build.rs"));
        }
        files.sort();
        let mut total = 0;
        for path in files {
            if path.starts_with(src.join("kani_proofs")) || path == src.join("kani_proofs.rs") {
                continue;
            }
            let rel = path
                .strip_prefix(crates.parent().unwrap())
                .unwrap()
                .to_str()
                .unwrap();
            let text = fs::read_to_string(&path).unwrap();
            total += audit.check(rel, &text, &selected);
        }
        if !selected.is_empty() {
            scheduled.insert(package.to_owned());
            assert!(total > 0, "no unsafe sites found in {package}");
            eprintln!("Scanned {total} production unsafe sites in {package}");
        }
        if package == "finch-bindgen"
            && let Some(dir) = std::env::var_os("FINCH_BINDGEN_AUDIT_DIR")
        {
            audit.emitted(Path::new(&dir), &selected);
        }
    }
    for package in ["finch-rt", "finch-abi", "finch-runtime", "finch-bindgen"] {
        assert!(scheduled.contains(package), "missing proof crate {package}");
    }
    assert!(audit.errors.is_empty(), "{}", audit.errors.join("\n"));
    if let Some(path) = std::env::var_os("FINCH_KANI_INVENTORY") {
        fs::write(path, inventory).unwrap();
    }
    if let Some(path) = std::env::var_os("FINCH_KANI_SITES") {
        let header = "file\tline\tcolumn\tkind\tentry_byte\tproofs\n";
        fs::write(path, format!("{header}{}", audit.rows.concat())).unwrap();
    }
}

#[test]
fn an_unrelated_or_smoke_only_proof_cannot_justify_a_site() {
    let mut audit = Audit::default();
    let selected = BTreeMap::from([("proof_live".into(), "kani_proofs::proof_live".into())]);
    audit.check(
        "bridge.rs",
        r#"
// SAFETY: Caller owns a valid pointer.
// KANI: proof_live proof_smoke
unsafe fn write() {
    // SAFETY: The pointer is writable once.
    unsafe { store() }
}"#,
        &selected,
    );
    assert_eq!(audit.errors.len(), 2);
    assert!(audit.errors[0].contains("proof_smoke"));
    assert!(audit.errors[1].contains("missing // KANI:"));
}
