//! External Rust FFI declaration locator (`finch.toml` `[rust.<pkg>]` sections
//! and the `struct` / `enum` / `fn` items that bindgen bound).

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use finch_bindgen::{GeneratedPackageBinding, RustItemSource};

use super::canonical_or_normalized;
use super::loader::RustLocEntry;
use crate::position::path_to_file_uri;
use crate::protocol::{Location, Position, Range};

pub(super) fn locate_manifest_rust_section(manifest_path: &Path, rust_pkg: &str) -> Location {
    let uri = path_to_file_uri(&canonical_or_normalized(manifest_path));
    let header = format!("[rust.{rust_pkg}]");
    if let Ok(content) = fs::read_to_string(manifest_path) {
        for (line_idx, line) in content.lines().enumerate() {
            if let Some(col_bytes) = line.find(&header) {
                let start_col = line
                    .get(..col_bytes)
                    .map_or(0, |s| s.encode_utf16().count()) as u32;
                let end_col = start_col.saturating_add(header.encode_utf16().count() as u32);
                return Location {
                    uri,
                    range: Range::new(
                        Position::new(line_idx as u32, start_col),
                        Position::new(line_idx as u32, end_col),
                    ),
                };
            }
        }
    }
    Location {
        uri,
        range: Range::new(Position::new(0, 0), Position::new(0, 0)),
    }
}

/// Records where bindgen found each bound type and function, under the name
/// of the wrapper. An item without a scanned declaration has no entry.
pub(super) fn index_rust_binding_locations(
    wrapper: &str,
    binding: &GeneratedPackageBinding,
    type_locations: &mut HashMap<(String, String), RustLocEntry>,
    func_locations: &mut HashMap<String, RustLocEntry>,
) {
    let mut uris = HashMap::new();
    for ty in &binding.summary.types {
        if let Some(source) = binding.sources.types.get(&ty.rust_path) {
            let key = (wrapper.to_owned(), ty.finch_name.clone());
            type_locations.insert(key, source_entry(&mut uris, source));
        }
    }
    for func in &binding.summary.functions {
        if let Some(source) = binding.sources.functions.get(&func.rust_path) {
            func_locations.insert(func.c_symbol.clone(), source_entry(&mut uris, source));
        }
    }
}

fn source_entry<'a>(
    uris: &mut HashMap<&'a Path, String>,
    source: &'a RustItemSource,
) -> RustLocEntry {
    let uri = uris
        .entry(source.file.as_path())
        .or_insert_with(|| path_to_file_uri(&canonical_or_normalized(&source.file)));
    let line = source.line.saturating_sub(1) as u32;
    let range = Range::new(
        Position::new(line, source.columns.start as u32),
        Position::new(line, source.columns.end as u32),
    );
    let location = Location {
        uri: uri.clone(),
        range,
    };
    (location, source.doc.clone())
}

pub(super) fn collect_rs_files_sorted(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();

    // `lib.rs` first, then the other files, then the folders.
    let mut subdirs = Vec::new();
    let mut other_rs = Vec::new();
    for p in paths {
        if p.is_dir() {
            if p.file_name().and_then(|s| s.to_str()) != Some("target") {
                subdirs.push(p);
            }
        } else if p.extension().and_then(|s| s.to_str()) == Some("rs") {
            if p.file_name().and_then(|s| s.to_str()) == Some("lib.rs") {
                out.push(p);
            } else {
                other_rs.push(p);
            }
        }
    }
    out.extend(other_rs);
    for sub in subdirs {
        collect_rs_files_sorted(&sub, out);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::fs;

    use finch_bindgen::{
        ExtractContext, ShimGenOptions, extract_crate_inventory,
        generate_package_binding_from_inventory,
    };
    use finch_project::FinchManifest;

    use super::index_rust_binding_locations;

    /// A registry crate has neither `path` nor `adapter` in `finch.toml`.
    /// Its items are found where Cargo keeps the crate.
    #[test]
    #[cfg_attr(miri, ignore)] // Writes a crate to a temporary folder, which Miri isolates.
    fn a_registry_crate_has_locations() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("registry/gauge-1.0.0");
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"gauge\"\nversion = \"1.0.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(
            dir.join("src/lib.rs"),
            "/// A level.\npub struct Gauge;\nimpl Gauge {\n    /// Reads it.\n    pub fn level(&self) -> i64 { 1 }\n}\n",
        )
        .unwrap();
        let manifest = "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[rust.gauge]\ncrate = \"gauge\"\nversion = \"1\"\nexports = \"*\"\n";
        let (manifest, target) = FinchManifest::parse_str(manifest, None).unwrap();
        let inventory = extract_crate_inventory(&dir, &ExtractContext::new(target, [])).unwrap();
        let binding = generate_package_binding_from_inventory(
            "gauge",
            &manifest.rust["gauge"],
            &inventory,
            target,
            &ShimGenOptions::default(),
        )
        .unwrap();

        let (mut types, mut funcs) = (HashMap::new(), HashMap::new());
        index_rust_binding_locations("gauge", &binding, &mut types, &mut funcs);

        let (at, doc) = &types[&("gauge".to_owned(), "Gauge".to_owned())];
        assert!(
            at.uri.ends_with("registry/gauge-1.0.0/src/lib.rs"),
            "{}",
            at.uri
        );
        assert_eq!((at.range.start.line, at.range.start.character), (1, 11));
        assert_eq!(at.range.end.character, 16);
        assert_eq!(doc.as_deref(), Some("A level."));
        let symbol = &binding.summary.functions[0].c_symbol;
        let (at, doc) = &funcs[symbol];
        assert_eq!((at.range.start.line, at.range.start.character), (4, 11));
        assert_eq!(doc.as_deref(), Some("Reads it."));
    }
}
