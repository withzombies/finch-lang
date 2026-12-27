//! Crate source extraction, `#[cfg(...)]` filtering, Cargo metadata reading,
//! item collection, and `pub use` re-export promotion.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use finch_abi::SupportedTarget;

use crate::error::{BindgenError, UnsupportedItemInfo};

use super::lexer::{
    Nesting, Tok, TokKind, collect_balanced_tokens, collect_delimited_text,
    collect_type_until_body_or_where, collect_until_semicolon, find_top_level_colon, is_punct,
    join_mod_path, next_ident, render_tokens, skip_balanced, skip_item_tail,
    split_tokens_top_level_comma, split_top_level_comma, strip_call, strip_ref_prefix,
    tokenize_rust,
};
use super::types::{
    CrateInventory, OpaqueTypeKind, ReceiverKind, RustFunctionItem, RustItemSource, RustParam,
    RustType, RustTypeItem,
};

/// Active compilation configuration used when filtering `#[cfg(...)]` attributes
/// during Rust source extraction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractContext {
    /// Target platform being bound.
    pub target: SupportedTarget,
    /// Enabled Cargo feature names.
    pub features: BTreeSet<String>,
}

impl ExtractContext {
    /// Creates an extraction context for a target and Cargo feature list.
    pub fn new(target: SupportedTarget, features: impl IntoIterator<Item = String>) -> Self {
        Self {
            target,
            features: features.into_iter().collect(),
        }
    }

    /// Evaluates a simple `#[cfg(...)]` predicate string against this target & features.
    fn eval_cfg(&self, expr: &str) -> bool {
        let s = expr.trim();
        if s.is_empty() {
            return true;
        }
        if let Some(inner) = strip_call(s, "all") {
            return split_top_level_comma(inner)
                .iter()
                .all(|part| self.eval_cfg(part));
        }
        if let Some(inner) = strip_call(s, "any") {
            return split_top_level_comma(inner)
                .iter()
                .any(|part| self.eval_cfg(part));
        }
        if let Some(inner) = strip_call(s, "not") {
            return !self.eval_cfg(inner);
        }
        if s == "test" || s == "doc" || s == "windows" {
            return false;
        }
        if s == "unix" {
            return true;
        }
        if let Some((key, val)) = s.split_once('=') {
            let key = key.trim();
            let val = val.trim().trim_matches('"');
            match key {
                "feature" => return self.features.contains(val),
                "target_os" => {
                    let expected = match self.target {
                        SupportedTarget::MacOsArm64 => "macos",
                        SupportedTarget::LinuxArm64 | SupportedTarget::LinuxX64 => "linux",
                    };
                    return val == expected;
                }
                "target_arch" => {
                    let expected = match self.target {
                        SupportedTarget::MacOsArm64 | SupportedTarget::LinuxArm64 => "aarch64",
                        SupportedTarget::LinuxX64 => "x86_64",
                    };
                    return val == expected;
                }
                "target_family" => return val == "unix",
                _ => return true,
            }
        }
        true
    }
}

/// Scans a Rust crate directory (reading `Cargo.toml` if present and walking
/// `src/lib.rs` plus `mod` files and `pub use` re-exports) to build a [`CrateInventory`].
pub fn extract_crate_inventory(
    crate_dir: &Path,
    ctx: &ExtractContext,
) -> Result<CrateInventory, BindgenError> {
    let (crate_name, crate_version) = match read_cargo_package_metadata(crate_dir)? {
        Some(meta) => (
            meta.name
                .map(|s| s.replace('-', "_"))
                .unwrap_or_else(|| "rust_crate".to_string()),
            meta.version,
        ),
        None => {
            let fallback = crate_dir
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("rust_crate")
                .replace('-', "_");
            (fallback, None)
        }
    };
    let lib_rs = crate_dir.join("src").join("lib.rs");
    if !lib_rs.exists() {
        return Err(BindgenError::InventoryParse {
            path: lib_rs,
            message: "expected `src/lib.rs` in Rust library crate".to_string(),
        });
    }

    let mut parser = CrateSourceCollector::new(crate_name, crate_version, ctx.clone());
    parser.parse_file(&lib_rs, &[], true)?;
    parser.apply_reexports();
    Ok(parser.finish())
}

/// Parses a single Rust source string into a [`CrateInventory`] (useful for unit
/// tests and single-file crates).
pub fn parse_rust_source(
    crate_name: impl Into<String>,
    source: &str,
    ctx: &ExtractContext,
) -> Result<CrateInventory, BindgenError> {
    let mut collector = CrateSourceCollector::new(crate_name.into(), None, ctx.clone());
    collector.parse_str(source, Path::new("src/lib.rs"), &[], true)?;
    collector.apply_reexports();
    Ok(collector.finish())
}

/// Raw `[package]` metadata read from a crate's `Cargo.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CargoPackageMetadata {
    /// Raw package name (preserving hyphens).
    pub(crate) name: Option<String>,
    /// Package version string, if present.
    pub(crate) version: Option<String>,
}

/// Reads `[package]` raw `name` (preserving hyphens) and `version` from `Cargo.toml`.
/// Returns `Ok(None)` when `Cargo.toml` does not exist.
pub(crate) fn read_cargo_package_metadata(
    crate_dir: &Path,
) -> Result<Option<CargoPackageMetadata>, BindgenError> {
    let cargo_toml = crate_dir.join("Cargo.toml");
    if !cargo_toml.exists() {
        return Ok(None);
    }
    let content = fs::read_to_string(&cargo_toml).map_err(|err| BindgenError::Io {
        path: cargo_toml.clone(),
        message: err.to_string(),
    })?;
    let value: toml::Value =
        toml::from_str(&content).map_err(|err| BindgenError::InventoryParse {
            path: cargo_toml,
            message: err.to_string(),
        })?;
    let pkg = value.get("package").and_then(toml::Value::as_table);
    let name = pkg
        .and_then(|p| p.get("name"))
        .and_then(toml::Value::as_str)
        .map(ToString::to_string);
    let version = pkg
        .and_then(|p| p.get("version"))
        .and_then(toml::Value::as_str)
        .map(ToString::to_string);
    Ok(Some(CargoPackageMetadata { name, version }))
}

#[derive(Debug, Clone)]
struct ReexportSpec {
    target_mod: Vec<String>,
    source_path: String,
    alias: Option<String>,
    is_glob: bool,
}

struct CrateSourceCollector {
    inventory: CrateInventory,
    ctx: ExtractContext,
    reexports: Vec<ReexportSpec>,
    /// Items declared with bare `pub` in their defining scope (even if their
    /// enclosing module is private and the item is re-exported via `pub use`).
    declared_pub_types: BTreeSet<String>,
    declared_pub_fns: BTreeSet<String>,
}

impl CrateSourceCollector {
    fn new(crate_name: String, crate_version: Option<String>, ctx: ExtractContext) -> Self {
        Self {
            inventory: CrateInventory {
                crate_name,
                crate_version,
                types: BTreeMap::new(),
                functions: BTreeMap::new(),
                unsupported_public_items: Vec::new(),
            },
            ctx,
            reexports: Vec::new(),
            declared_pub_types: BTreeSet::new(),
            declared_pub_fns: BTreeSet::new(),
        }
    }

    fn parse_file(
        &mut self,
        file_path: &Path,
        mod_path: &[String],
        mod_is_pub: bool,
    ) -> Result<(), BindgenError> {
        let src = fs::read_to_string(file_path).map_err(|err| BindgenError::Io {
            path: file_path.to_path_buf(),
            message: err.to_string(),
        })?;
        self.parse_str(&src, file_path, mod_path, mod_is_pub)
    }

    fn parse_str(
        &mut self,
        src: &str,
        file_path: &Path,
        mod_path: &[String],
        mod_is_pub: bool,
    ) -> Result<(), BindgenError> {
        let tokens = tokenize_rust(src);
        let mut idx = 0;
        self.parse_items_in_scope(&tokens, &mut idx, None, file_path, mod_path, mod_is_pub)
    }

    fn parse_items_in_scope(
        &mut self,
        tokens: &[Tok],
        idx: &mut usize,
        stop_at_rbrace: Option<()>,
        file_path: &Path,
        mod_path: &[String],
        mod_is_pub: bool,
    ) -> Result<(), BindgenError> {
        let mut active_cfg = true;
        let mut doc_above = None;

        while *idx < tokens.len() {
            if stop_at_rbrace.is_some() && is_punct(&tokens[*idx], '}') {
                *idx += 1;
                return Ok(());
            }
            gather_doc(&mut doc_above, &tokens[*idx]);

            // An inner `#![cfg(..)]` describes the enclosing scope, not the next item.
            if self.take_attribute(tokens, idx, &mut active_cfg, false) {
                continue;
            }

            // Visibility modifier (`pub`, `pub(crate)`, etc.).
            let item_is_pub = parse_visibility(tokens, idx);
            let effectively_pub = mod_is_pub && item_is_pub;
            let cfg_enabled = active_cfg;
            active_cfg = true;
            let doc = doc_above.take();

            if *idx >= tokens.len() {
                break;
            }

            // Skip optional qualifiers (`const`, `async`, `unsafe`, `extern "..."`, `default`).
            let qualifiers = parse_qualifiers(tokens, idx);
            // A foreign block is a complete item.
            if qualifiers.is_extern && tokens.get(*idx).is_some_and(|tok| is_punct(tok, '{')) {
                skip_balanced(tokens, idx, '{', '}');
                continue;
            }

            if *idx >= tokens.len() {
                break;
            }

            match &tokens[*idx].kind {
                TokKind::Ident(kw) if kw == "fn" => {
                    *idx += 1;
                    if let Some(func) = parse_fn_item(
                        tokens,
                        idx,
                        None,
                        &[],
                        mod_path,
                        effectively_pub,
                        &qualifiers,
                        file_path,
                        doc,
                    ) && cfg_enabled
                    {
                        self.record_fn(func, item_is_pub);
                    }
                }
                TokKind::Ident(kw) if kw == "struct" || kw == "enum" => {
                    let kind = if kw == "struct" {
                        OpaqueTypeKind::Struct
                    } else {
                        OpaqueTypeKind::Enum
                    };
                    *idx += 1;
                    let source = item_source(file_path, tokens.get(*idx), doc);
                    if let Some(name) = next_ident(tokens, idx) {
                        let generics = parse_generic_params(tokens, idx);
                        skip_item_tail(tokens, idx);
                        if cfg_enabled {
                            let rust_path = join_mod_path(mod_path, &name);
                            if item_is_pub {
                                self.declared_pub_types.insert(rust_path.clone());
                            }
                            self.inventory.types.insert(
                                rust_path.clone(),
                                RustTypeItem {
                                    rust_path,
                                    name,
                                    kind,
                                    is_pub: effectively_pub,
                                    generics,
                                    source,
                                },
                            );
                        }
                    } else {
                        skip_item_tail(tokens, idx);
                    }
                }
                TokKind::Ident(kw) if kw == "impl" => {
                    *idx += 1;
                    self.parse_impl_block(
                        tokens,
                        idx,
                        file_path,
                        mod_path,
                        mod_is_pub,
                        cfg_enabled,
                    );
                }
                TokKind::Ident(kw) if kw == "mod" => {
                    *idx += 1;
                    if let Some(mod_name) = next_ident(tokens, idx) {
                        let mut sub_path = mod_path.to_vec();
                        sub_path.push(mod_name.clone());
                        if *idx < tokens.len() && is_punct(&tokens[*idx], '{') {
                            if cfg_enabled {
                                *idx += 1;
                                self.parse_items_in_scope(
                                    tokens,
                                    idx,
                                    Some(()),
                                    file_path,
                                    &sub_path,
                                    effectively_pub,
                                )?;
                            } else {
                                skip_balanced(tokens, idx, '{', '}');
                            }
                        } else if *idx < tokens.len() && is_punct(&tokens[*idx], ';') {
                            *idx += 1;
                            if cfg_enabled
                                && let Some(sub_file) = resolve_mod_file(file_path, &mod_name)
                            {
                                self.parse_file(&sub_file, &sub_path, effectively_pub)?;
                            }
                        } else {
                            skip_item_tail(tokens, idx);
                        }
                    } else {
                        skip_item_tail(tokens, idx);
                    }
                }
                TokKind::Ident(kw) if kw == "use" => {
                    *idx += 1;
                    let use_tokens = collect_until_semicolon(tokens, idx);
                    if cfg_enabled && effectively_pub {
                        let specs = parse_use_tree(&use_tokens, mod_path);
                        self.reexports.extend(specs);
                    }
                }
                TokKind::Ident(kw) if kw == "trait" => {
                    *idx += 1;
                    let name = next_ident(tokens, idx).unwrap_or_else(|| "<trait>".to_string());
                    skip_item_tail(tokens, idx);
                    if cfg_enabled && effectively_pub {
                        let rust_path = join_mod_path(mod_path, &name);
                        self.inventory
                            .unsupported_public_items
                            .push(UnsupportedItemInfo {
                                rust_path,
                                reason: "Rust traits cannot be exported directly across the C ABI"
                                    .to_string(),
                                suggestion:
                                    "use a selected export list in `finch.toml` or expose concrete wrapper functions"
                                        .to_string(),
                            });
                    }
                }
                TokKind::Ident(kw) if kw == "static" || kw == "const" || kw == "type" => {
                    let kind_label = kw.clone();
                    *idx += 1;
                    let name = next_ident(tokens, idx).unwrap_or_else(|| "<item>".to_string());
                    skip_item_tail(tokens, idx);
                    if cfg_enabled && effectively_pub && kind_label == "static" {
                        let rust_path = join_mod_path(mod_path, &name);
                        self.inventory
                            .unsupported_public_items
                            .push(UnsupportedItemInfo {
                            rust_path,
                            reason:
                                "mutable or global `pub static` items cannot be exported directly"
                                    .to_string(),
                            suggestion: "expose an accessor function or use selected exports"
                                .to_string(),
                        });
                    }
                }
                _ => {
                    *idx += 1;
                }
            }
        }
        Ok(())
    }

    fn parse_impl_block(
        &mut self,
        tokens: &[Tok],
        idx: &mut usize,
        file_path: &Path,
        mod_path: &[String],
        mod_is_pub: bool,
        cfg_enabled: bool,
    ) {
        let impl_generics = parse_generic_params(tokens, idx);

        // Scan header tokens up to `{` to distinguish `impl Trait for Type` from `impl Type`.
        let header_start = *idx;
        let mut nesting = Nesting::default();
        let mut is_trait_impl = false;
        while let Some(tok) = tokens.get(*idx) {
            if is_punct(tok, '{') {
                break;
            }
            if nesting.is_top_level() && matches!(&tok.kind, TokKind::Ident(kw) if kw == "for") {
                is_trait_impl = true;
            }
            nesting.step(tok);
            *idx += 1;
        }
        let header_end = *idx;

        if *idx >= tokens.len() || !is_punct(&tokens[*idx], '{') {
            return;
        }

        if is_trait_impl || !cfg_enabled {
            skip_balanced(tokens, idx, '{', '}');
            return;
        }

        // Extract target type path from header (before any `<...>` or `where`).
        let mut target_segments = Vec::new();
        let mut h = header_start;
        while h < header_end {
            match &tokens[h].kind {
                TokKind::Ident(kw) if kw == "where" => break,
                TokKind::Ident(ident) => {
                    target_segments.push(ident.clone());
                    h += 1;
                    if h < header_end && matches!(tokens[h].kind, TokKind::DoubleColon) {
                        h += 1;
                    } else {
                        break;
                    }
                }
                _ => break,
            }
        }
        let raw_owner = target_segments.join("::");
        if raw_owner.is_empty() {
            skip_balanced(tokens, idx, '{', '}');
            return;
        }
        let owner_path = join_mod_path(mod_path, &raw_owner);

        // Enter `{ ... }` of inherent `impl`.
        *idx += 1;
        let mut item_cfg = true;
        let mut doc_above = None;
        while *idx < tokens.len() {
            if is_punct(&tokens[*idx], '}') {
                *idx += 1;
                break;
            }
            gather_doc(&mut doc_above, &tokens[*idx]);
            // Inside an impl block an inner `#![cfg(..)]` filters the next method.
            if self.take_attribute(tokens, idx, &mut item_cfg, true) {
                continue;
            }

            let method_is_pub = parse_visibility(tokens, idx);
            let cfg_ok = item_cfg;
            item_cfg = true;
            let doc = doc_above.take();

            let qualifiers = parse_qualifiers(tokens, idx);
            if *idx >= tokens.len() {
                break;
            }
            if matches!(&tokens[*idx].kind, TokKind::Ident(kw) if kw == "fn") {
                *idx += 1;
                if let Some(func) = parse_fn_item(
                    tokens,
                    idx,
                    Some(&owner_path),
                    &impl_generics,
                    mod_path,
                    mod_is_pub && method_is_pub,
                    &qualifiers,
                    file_path,
                    doc,
                ) && cfg_ok
                {
                    self.record_fn(func, method_is_pub);
                }
            } else {
                skip_item_tail(tokens, idx);
            }
        }
    }

    /// Consumes an attribute `#[...]` or `#![...]` at `idx` and reports whether
    /// there was one. A `cfg` narrows `active` for the next item. An inner
    /// attribute does so only with `apply_inner`.
    fn take_attribute(
        &self,
        tokens: &[Tok],
        idx: &mut usize,
        active: &mut bool,
        apply_inner: bool,
    ) -> bool {
        if !tokens.get(*idx).is_some_and(|tok| is_punct(tok, '#')) {
            return false;
        }
        *idx += 1;
        let is_inner = tokens.get(*idx).is_some_and(|tok| is_punct(tok, '!'));
        if is_inner {
            *idx += 1;
        }
        if tokens.get(*idx).is_some_and(|tok| is_punct(tok, '[')) {
            let attr = collect_delimited_text(tokens, idx, '[', ']');
            if (apply_inner || !is_inner)
                && let Some(cfg_body) = strip_call(attr.trim(), "cfg")
            {
                *active = *active && self.ctx.eval_cfg(cfg_body);
            }
        }
        true
    }

    /// Adds a function or method whose `cfg` holds. `declared_pub` is its own
    /// `pub`, whatever the visibility of the module around it.
    fn record_fn(&mut self, func: RustFunctionItem, declared_pub: bool) {
        if declared_pub {
            self.declared_pub_fns.insert(func.rust_path.clone());
        }
        self.inventory
            .functions
            .insert(func.rust_path.clone(), func);
    }

    /// Promotes items re-exported through `pub use` into the crate's public surface.
    fn apply_reexports(&mut self) {
        let reexports = std::mem::take(&mut self.reexports);
        for spec in reexports {
            let clean_src = spec
                .source_path
                .trim_start_matches("crate::")
                .trim_start_matches("self::");

            if spec.is_glob {
                let prefix = format!("{clean_src}::");
                let matching_types: Vec<RustTypeItem> = self
                    .inventory
                    .types
                    .values()
                    .filter(|t| {
                        t.rust_path.starts_with(&prefix)
                            && self.declared_pub_types.contains(&t.rust_path)
                    })
                    .cloned()
                    .collect();
                for ty in matching_types {
                    let leaf = ty.rust_path.trim_start_matches(&prefix);
                    if !leaf.contains("::") {
                        self.promote_type(&ty, &spec.target_mod, leaf);
                    }
                }

                let matching_funcs: Vec<RustFunctionItem> = self
                    .inventory
                    .functions
                    .values()
                    .filter(|f| {
                        f.owner_type.is_none()
                            && f.rust_path.starts_with(&prefix)
                            && self.declared_pub_fns.contains(&f.rust_path)
                    })
                    .cloned()
                    .collect();
                for func in matching_funcs {
                    let leaf = func.rust_path.trim_start_matches(&prefix);
                    if !leaf.contains("::") {
                        let new_path = join_mod_path(&spec.target_mod, leaf);
                        let mut promoted = func.clone();
                        promoted.rust_path = new_path.clone();
                        promoted.is_pub = true;
                        self.declared_pub_fns.insert(new_path.clone());
                        self.inventory.functions.insert(new_path, promoted);
                    }
                }
            } else {
                let exported_leaf = spec
                    .alias
                    .as_deref()
                    .unwrap_or_else(|| clean_src.rsplit("::").next().unwrap_or(clean_src));

                if let Some(ty) = self.inventory.types.get(clean_src).cloned()
                    && self.declared_pub_types.contains(&ty.rust_path)
                {
                    self.promote_type(&ty, &spec.target_mod, exported_leaf);
                }
                if let Some(func) = self.inventory.functions.get(clean_src).cloned()
                    && self.declared_pub_fns.contains(&func.rust_path)
                {
                    let new_path = join_mod_path(&spec.target_mod, exported_leaf);
                    let mut promoted = func;
                    promoted.rust_path = new_path.clone();
                    promoted.item_name = exported_leaf.to_string();
                    promoted.is_pub = true;
                    self.declared_pub_fns.insert(new_path.clone());
                    self.inventory.functions.insert(new_path, promoted);
                }
            }
        }
    }

    fn promote_type(&mut self, orig: &RustTypeItem, target_mod: &[String], exported_leaf: &str) {
        let new_type_path = join_mod_path(target_mod, exported_leaf);
        let mut promoted_ty = orig.clone();
        promoted_ty.rust_path = new_type_path.clone();
        promoted_ty.name = exported_leaf.to_string();
        promoted_ty.is_pub = true;
        self.declared_pub_types.insert(new_type_path.clone());
        self.inventory
            .types
            .insert(new_type_path.clone(), promoted_ty);

        // Lift inherent methods defined on `orig.rust_path` to `new_type_path`,
        // preserving private method visibility so private methods stay rejected!
        let methods: Vec<RustFunctionItem> = self
            .inventory
            .functions
            .values()
            .filter(|f| f.owner_type.as_deref() == Some(orig.rust_path.as_str()))
            .cloned()
            .collect();
        for mut m in methods {
            let method_was_declared_pub = self.declared_pub_fns.contains(&m.rust_path);
            let new_method_path = format!("{new_type_path}::{}", m.item_name);
            m.rust_path = new_method_path.clone();
            m.owner_type = Some(new_type_path.clone());
            // Rewrite references to the original internal type path inside signatures.
            for p in &mut m.params {
                p.ty = rewrite_opaque_name(&p.ty, &orig.rust_path, &new_type_path);
            }
            m.return_type = rewrite_opaque_name(&m.return_type, &orig.rust_path, &new_type_path);
            m.is_pub = method_was_declared_pub;
            if method_was_declared_pub {
                self.declared_pub_fns.insert(new_method_path.clone());
            }
            self.inventory.functions.insert(new_method_path, m);
        }
    }

    fn finish(self) -> CrateInventory {
        self.inventory
    }
}

fn rewrite_opaque_name(ty: &RustType, from: &str, to: &str) -> RustType {
    match ty {
        RustType::Opaque(n) if n == from => RustType::Opaque(to.to_string()),
        RustType::OpaqueRef(n) if n == from => RustType::OpaqueRef(to.to_string()),
        RustType::OpaqueMutRef(n) if n == from => RustType::OpaqueMutRef(to.to_string()),
        RustType::Option(inner) => RustType::Option(Box::new(rewrite_opaque_name(inner, from, to))),
        RustType::Result { ok, err } => RustType::Result {
            ok: Box::new(rewrite_opaque_name(ok, from, to)),
            err: Box::new(rewrite_opaque_name(err, from, to)),
        },
        other => other.clone(),
    }
}

#[allow(clippy::too_many_arguments)]
fn parse_fn_item(
    tokens: &[Tok],
    idx: &mut usize,
    owner_type: Option<&str>,
    impl_generics: &[String],
    mod_path: &[String],
    is_pub: bool,
    qualifiers: &Qualifiers,
    file_path: &Path,
    doc: Option<String>,
) -> Option<RustFunctionItem> {
    let source = item_source(file_path, tokens.get(*idx), doc);
    let item_name = next_ident(tokens, idx)?;
    let inputs_start = *idx;
    let mut generics = impl_generics.to_vec();
    generics.extend(parse_generic_params(tokens, idx));

    // Parse parameter list `(...)`.
    if *idx >= tokens.len() || !is_punct(&tokens[*idx], '(') {
        skip_item_tail(tokens, idx);
        return None;
    }
    let param_tokens = collect_balanced_tokens(tokens, idx, '(', ')');
    let (receiver, params) = parse_fn_params(&param_tokens, owner_type, &generics);
    let static_bound =
        |tok: &Tok| matches!(&tok.kind, TokKind::Lifetime(name) if name == "'static");
    let static_input = tokens[inputs_start..*idx].iter().any(static_bound);

    // Parse optional return type `-> RetType`.
    let return_type = if *idx < tokens.len() && matches!(tokens[*idx].kind, TokKind::Arrow) {
        *idx += 1;
        let ret_str = collect_type_until_body_or_where(tokens, idx);
        RustType::parse(&ret_str, owner_type, &generics).resolve_self(owner_type)
    } else {
        RustType::Unit
    };

    // A where bound can extend an otherwise ordinary input borrow to
    // 'static. The body and the return type impose no such requirement.
    let requires_static_input = static_input
        || tokens[*idx..]
            .iter()
            .take_while(|t| !is_punct(t, '{') && !is_punct(t, ';'))
            .any(static_bound);
    skip_item_tail(tokens, idx);

    let rust_path = match owner_type {
        Some(owner) => format!("{owner}::{item_name}"),
        None => join_mod_path(mod_path, &item_name),
    };

    Some(RustFunctionItem {
        rust_path,
        owner_type: owner_type.map(ToString::to_string),
        item_name,
        is_pub,
        receiver,
        generics,
        is_async: qualifiers.is_async,
        requires_static_input,
        is_unsafe: qualifiers.is_unsafe,
        params,
        return_type,
        source,
    })
}

/// The doc comment of an item can stand above its attributes or between them.
fn gather_doc(doc: &mut Option<String>, tok: &Tok) {
    let Some(more) = &tok.doc else {
        return;
    };
    match doc {
        Some(text) => {
            text.push('\n');
            text.push_str(more);
        }
        None => *doc = Some(more.clone()),
    }
}

fn item_source(file: &Path, name: Option<&Tok>, doc: Option<String>) -> Option<RustItemSource> {
    let name = name?;
    let TokKind::Ident(text) = &name.kind else {
        return None;
    };
    Some(RustItemSource {
        file: file.to_path_buf(),
        line: name.line,
        columns: name.column..name.column + text.encode_utf16().count(),
        doc,
    })
}

fn parse_fn_params(
    tokens: &[Tok],
    owner_type: Option<&str>,
    generics: &[String],
) -> (ReceiverKind, Vec<RustParam>) {
    let mut receiver = ReceiverKind::None;
    let mut params = Vec::new();
    let chunks = split_tokens_top_level_comma(tokens);

    for (i, chunk) in chunks.iter().enumerate() {
        if chunk.is_empty() {
            continue;
        }
        let text = render_tokens(chunk);
        let trimmed = text.trim();

        // Check for `self`, `mut self`, `&self`, `&'a self`, `&mut self`, `&'a mut self`.
        if i == 0
            && owner_type.is_some()
            && let Some(kind) = classify_receiver_param(trimmed)
        {
            receiver = kind;
            continue;
        }

        // Split `name: Type` at the first top-level `:`.
        if let Some(colon_pos) = find_top_level_colon(chunk) {
            let name_tokens = &chunk[..colon_pos];
            let ty_tokens = &chunk[colon_pos + 1..];
            let name = name_tokens
                .iter()
                .rev()
                .find_map(|t| match &t.kind {
                    TokKind::Ident(id) if id != "mut" && id != "ref" => Some(id.clone()),
                    _ => None,
                })
                .unwrap_or_else(|| format!("arg{i}"));
            let ty_str = render_tokens(ty_tokens);
            let ty = RustType::parse(&ty_str, owner_type, generics).resolve_self(owner_type);
            params.push(RustParam { name, ty });
        }
    }

    (receiver, params)
}

fn classify_receiver_param(trimmed: &str) -> Option<ReceiverKind> {
    if trimmed == "self" || trimmed == "mut self" {
        return Some(ReceiverKind::ByValue);
    }
    let (is_mut, rest) = strip_ref_prefix(trimmed)?;
    if rest == "self" {
        Some(if is_mut {
            ReceiverKind::MutRef
        } else {
            ReceiverKind::SharedRef
        })
    } else {
        None
    }
}

fn parse_use_tree(tokens: &[Tok], target_mod: &[String]) -> Vec<ReexportSpec> {
    let mut out = Vec::new();
    let mut idx = 0;
    parse_use_tree_rec(tokens, &mut idx, "", target_mod, &mut out);
    out
}

fn parse_use_tree_rec(
    tokens: &[Tok],
    idx: &mut usize,
    prefix: &str,
    target_mod: &[String],
    out: &mut Vec<ReexportSpec>,
) {
    let mut segs = Vec::new();
    while *idx < tokens.len() {
        match &tokens[*idx].kind {
            TokKind::Ident(id) if id == "as" => {
                *idx += 1;
                let alias = next_ident(tokens, idx);
                let full = concat_rust_path(prefix, &segs.join("::"));
                out.push(ReexportSpec {
                    target_mod: target_mod.to_vec(),
                    source_path: full,
                    alias,
                    is_glob: false,
                });
                return;
            }
            TokKind::Ident(id) => {
                segs.push(id.clone());
                *idx += 1;
            }
            TokKind::DoubleColon => {
                *idx += 1;
            }
            TokKind::Punct('*') => {
                *idx += 1;
                let full = concat_rust_path(prefix, &segs.join("::"));
                out.push(ReexportSpec {
                    target_mod: target_mod.to_vec(),
                    source_path: full,
                    alias: None,
                    is_glob: true,
                });
                return;
            }
            TokKind::Punct('{') => {
                let inner = collect_balanced_tokens(tokens, idx, '{', '}');
                let sub_prefix = concat_rust_path(prefix, &segs.join("::"));
                for chunk in split_tokens_top_level_comma(&inner) {
                    if !chunk.is_empty() {
                        let mut sub_idx = 0;
                        parse_use_tree_rec(&chunk, &mut sub_idx, &sub_prefix, target_mod, out);
                    }
                }
                return;
            }
            TokKind::Punct(',') => {
                *idx += 1;
                break;
            }
            _ => {
                *idx += 1;
            }
        }
    }

    if !segs.is_empty() {
        let full = concat_rust_path(prefix, &segs.join("::"));
        out.push(ReexportSpec {
            target_mod: target_mod.to_vec(),
            source_path: full,
            alias: None,
            is_glob: false,
        });
    }
}

fn concat_rust_path(prefix: &str, suffix: &str) -> String {
    if prefix.is_empty() {
        suffix.to_string()
    } else if suffix.is_empty() || suffix == "self" {
        prefix.to_string()
    } else {
        format!("{prefix}::{suffix}")
    }
}

fn resolve_mod_file(current_file: &Path, mod_name: &str) -> Option<PathBuf> {
    let parent = current_file.parent()?;
    let stem = current_file.file_stem()?.to_str()?;
    let base_dir = if stem == "lib" || stem == "mod" || stem == "main" {
        parent.to_path_buf()
    } else {
        parent.join(stem)
    };
    let direct = base_dir.join(format!("{mod_name}.rs"));
    if direct.exists() {
        return Some(direct);
    }
    let nested = base_dir.join(mod_name).join("mod.rs");
    if nested.exists() {
        return Some(nested);
    }
    None
}

fn parse_visibility(tokens: &[Tok], idx: &mut usize) -> bool {
    if *idx < tokens.len() && matches!(&tokens[*idx].kind, TokKind::Ident(kw) if kw == "pub") {
        *idx += 1;
        if *idx < tokens.len() && is_punct(&tokens[*idx], '(') {
            // `pub(crate)`, `pub(super)`, `pub(in ...)` are NOT crate-public.
            skip_balanced(tokens, idx, '(', ')');
            return false;
        }
        true
    } else {
        false
    }
}

/// The words that may stand between the visibility and `fn`.
#[derive(Default)]
struct Qualifiers {
    is_async: bool,
    is_unsafe: bool,
    is_extern: bool,
}

fn parse_qualifiers(tokens: &[Tok], idx: &mut usize) -> Qualifiers {
    let mut found = Qualifiers::default();
    while let Some(TokKind::Ident(word)) = tokens.get(*idx).map(|tok| &tok.kind) {
        match word.as_str() {
            "async" => found.is_async = true,
            "unsafe" => found.is_unsafe = true,
            "extern" => {
                found.is_extern = true;
                if matches!(
                    tokens.get(*idx + 1).map(|tok| &tok.kind),
                    Some(TokKind::Literal(_))
                ) {
                    *idx += 1;
                }
            }
            // `const FOO: T = ...;` is an item of its own.
            "const"
                if matches!(
                    tokens.get(*idx + 1).map(|tok| &tok.kind),
                    Some(TokKind::Ident(next)) if matches!(next.as_str(), "fn" | "unsafe" | "extern")
                ) => {}
            _ => break,
        }
        *idx += 1;
    }
    found
}

fn parse_generic_params(tokens: &[Tok], idx: &mut usize) -> Vec<String> {
    if *idx >= tokens.len() || !is_punct(&tokens[*idx], '<') {
        return Vec::new();
    }
    let inner = collect_balanced_tokens(tokens, idx, '<', '>');
    let mut params = Vec::new();
    for chunk in split_tokens_top_level_comma(&inner) {
        if let Some(first) = chunk.first() {
            match &first.kind {
                TokKind::Ident(kw) if kw == "const" => {
                    if let Some(Tok {
                        kind: TokKind::Ident(name),
                        ..
                    }) = chunk.get(1)
                    {
                        params.push(format!("const {name}"));
                    }
                }
                TokKind::Ident(name) => params.push(name.clone()),
                // Lifetimes like `'a` do not prevent concrete C-ABI bindings on their own
                // when they only annotate `&'a str` / `&'a [u8]` inputs.
                TokKind::Lifetime(_) => {}
                _ => {}
            }
        }
    }
    params
}
