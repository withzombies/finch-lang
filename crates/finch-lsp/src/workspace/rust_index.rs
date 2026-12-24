//! External Rust FFI declaration locator (`finch.toml` `[rust.<pkg>]` sections
//! and exported `struct` / `enum` / `fn` items in `src/**/*.rs`).

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use finch_bindgen::{BindingPackageSummary, RustPackageConfig};

use super::canonical_or_normalized;
use super::loader::PackageLoadExtras;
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

#[derive(Default)]
struct RustDeclIndex {
    types: HashMap<String, (Location, Option<String>)>,
    free_funcs: HashMap<String, (Location, Option<String>)>,
    methods: HashMap<(String, String), (Location, Option<String>)>,
}

pub(super) fn index_rust_binding_locations(
    manifest_dir: &Path,
    rust_pkg: &str,
    rust_cfg: &RustPackageConfig,
    summary: &BindingPackageSummary,
    extras: &mut PackageLoadExtras,
) {
    let Some(raw_dir) = rust_cfg.adapter.as_deref().or(rust_cfg.path.as_deref()) else {
        return;
    };
    let crate_dir = if raw_dir.is_absolute() {
        raw_dir.to_path_buf()
    } else {
        manifest_dir.join(raw_dir)
    };
    let src_dir = if crate_dir.join("src").is_dir() {
        crate_dir.join("src")
    } else {
        crate_dir
    };

    let mut rs_files = Vec::new();
    collect_rs_files_sorted(&src_dir, &mut rs_files);

    let mut index = RustDeclIndex::default();
    for rs_path in &rs_files {
        if let Ok(content) = fs::read_to_string(rs_path) {
            let uri = path_to_file_uri(&canonical_or_normalized(rs_path));
            scan_rust_source_decls(&uri, &content, &mut index);
        }
    }

    for ty in &summary.types {
        let short_name = ty.rust_path.rsplit("::").next().unwrap_or(&ty.rust_path);
        if let Some(entry) = index.types.get(short_name) {
            extras
                .rust_type_locations
                .insert((rust_pkg.to_string(), ty.finch_name.clone()), entry.clone());
        }
    }

    for func in &summary.functions {
        let loc_opt = if let Some((owner_raw, method_name)) = func.rust_path.rsplit_once("::") {
            let owner_short = owner_raw.rsplit("::").next().unwrap_or(owner_raw);
            index
                .methods
                .get(&(owner_short.to_string(), method_name.to_string()))
                .or_else(|| index.free_funcs.get(method_name))
        } else {
            index.free_funcs.get(&func.rust_path)
        };
        if let Some(entry) = loc_opt {
            extras
                .rust_func_locations
                .insert(func.c_symbol.clone(), entry.clone());
        }
    }
}

pub(super) fn collect_rs_files_sorted(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();

    // Visit `lib.rs` first so primary re-exports/declarations take priority.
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

fn scan_rust_source_decls(uri: &str, content: &str, index: &mut RustDeclIndex) {
    let mut pending_docs: Vec<String> = Vec::new();
    let mut brace_depth: usize = 0;
    let mut current_impl: Option<(String, usize)> = None;

    for (line_idx, raw_line) in content.lines().enumerate() {
        let trimmed = raw_line.trim();
        if let Some(doc) = trimmed.strip_prefix("///") {
            pending_docs.push(doc.strip_prefix(' ').unwrap_or(doc).to_string());
            continue;
        }
        if trimmed.starts_with("#[") {
            continue;
        }

        let doc_opt = if pending_docs.is_empty() {
            None
        } else {
            Some(pending_docs.join("\n"))
        };

        // Detect `impl <Type>` blocks (inherent impls without `for`).
        if current_impl.is_none()
            && let Some(impl_ty) = parse_rust_inherent_impl_owner(trimmed)
        {
            let opens = raw_line.bytes().filter(|&b| b == b'{').count();
            let closes = raw_line.bytes().filter(|&b| b == b'}').count();
            if opens > closes {
                current_impl = Some((impl_ty, brace_depth));
            }
            brace_depth = brace_depth.saturating_add(opens).saturating_sub(closes);
            pending_docs.clear();
            continue;
        }

        // Detect `struct <Name>` / `enum <Name>` at top/module scope.
        if current_impl.is_none()
            && let Some((name, col_bytes)) = find_rust_decl_name(raw_line, "struct ")
                .or_else(|| find_rust_decl_name(raw_line, "enum "))
        {
            let loc = make_ident_location(uri, raw_line, line_idx, col_bytes, &name);
            index.types.entry(name).or_insert((loc, doc_opt));
            pending_docs.clear();
        } else if let Some((name, col_bytes)) = find_rust_decl_name(raw_line, "fn ") {
            let loc = make_ident_location(uri, raw_line, line_idx, col_bytes, &name);
            if let Some((owner, _)) = &current_impl {
                index
                    .methods
                    .entry((owner.clone(), name))
                    .or_insert((loc, doc_opt));
            } else {
                index.free_funcs.entry(name).or_insert((loc, doc_opt));
            }
            pending_docs.clear();
        } else if !trimmed.is_empty() && !trimmed.starts_with("//") {
            pending_docs.clear();
        }

        let opens = raw_line.bytes().filter(|&b| b == b'{').count();
        let closes = raw_line.bytes().filter(|&b| b == b'}').count();
        brace_depth = brace_depth.saturating_add(opens).saturating_sub(closes);
        if let Some((_, enter_depth)) = &current_impl
            && brace_depth <= *enter_depth
        {
            current_impl = None;
        }
    }
}

fn parse_rust_inherent_impl_owner(trimmed: &str) -> Option<String> {
    let after = trimmed.strip_prefix("impl")?.trim_start();
    // Skip optional generic parameter list `impl<...>`
    let rest = if let Some(after_lt) = after.strip_prefix('<') {
        let close = after_lt.find('>')?;
        after_lt.get(close + 1..)?.trim_start()
    } else {
        after
    };
    // Trait impls (`impl Trait for Type`) are not inherent method blocks.
    if rest.contains(" for ") {
        return None;
    }
    let head = rest.split(['{', '<', ' ', '\t']).next()?;
    let short = head.rsplit("::").next().unwrap_or(head);
    if !short.is_empty()
        && short
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        Some(short.to_string())
    } else {
        None
    }
}

fn find_rust_decl_name(raw_line: &str, keyword_with_space: &str) -> Option<(String, usize)> {
    let trimmed = raw_line.trim_start();
    if trimmed.starts_with("//") || trimmed.starts_with("/*") || trimmed.starts_with('*') {
        return None;
    }
    let kw_pos = raw_line.find(keyword_with_space)?;
    // Ensure keyword is at word boundary (start of line or preceded by whitespace).
    if kw_pos > 0
        && !raw_line
            .as_bytes()
            .get(kw_pos - 1)
            .is_some_and(|b| b.is_ascii_whitespace())
    {
        return None;
    }
    let after_kw_start = kw_pos + keyword_with_space.len();
    let after_kw = raw_line.get(after_kw_start..)?;
    let ws_len = after_kw.len() - after_kw.trim_start().len();
    let ident_start = after_kw_start + ws_len;
    let ident_slice = raw_line.get(ident_start..)?;
    let ident_len = ident_slice
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
        .count();
    if ident_len == 0 {
        return None;
    }
    let name = ident_slice.get(..ident_len)?.to_string();
    Some((name, ident_start))
}

fn make_ident_location(
    uri: &str,
    raw_line: &str,
    line_idx: usize,
    col_bytes: usize,
    ident: &str,
) -> Location {
    let start_col = raw_line
        .get(..col_bytes)
        .map_or(0, |s| s.encode_utf16().count()) as u32;
    let end_col = start_col.saturating_add(ident.encode_utf16().count() as u32);
    Location {
        uri: uri.to_string(),
        range: Range::new(
            Position::new(line_idx as u32, start_col),
            Position::new(line_idx as u32, end_col),
        ),
    }
}
