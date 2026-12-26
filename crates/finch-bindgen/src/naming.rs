//! Rust `snake_case` to Finch `camelCase` name mapping, external argument label
//! assignment, rename overrides, and callable collision detection
//! (`guide/src/functions-and-closures.md`, `guide/src/json-and-rust-interop.md#importing-rust-crates-via-finchtoml`).

use std::collections::BTreeMap;

use finch_syntax::lexer::token::Keyword;

use crate::error::BindgenError;
use crate::inventory::{ResolvedExports, RustFunctionItem, RustTypeItem};
use crate::manifest::{RustPackageConfig, is_valid_finch_ident};
use crate::summary::ExecutionMode;

/// Returns `true` if the Finch lexer reads `ident` as a reserved keyword, so
/// that it cannot be a bare function, type or parameter name.
pub fn is_finch_keyword(ident: &str) -> bool {
    Keyword::parse(ident).is_some()
}

/// Converts a Rust `snake_case` identifier to Finch `camelCase`.
///
/// Examples:
/// - `is_match` -> `isMatch`
/// - `first_word` -> `firstWord`
/// - `count_lines` -> `countLines`
/// - `parse_utf8_str` -> `parseUtf8Str`
/// - `fooBar` -> `fooBar` (preserves existing camelCase)
pub fn snake_to_camel(ident: &str) -> String {
    if ident.is_empty() {
        return String::new();
    }

    let leading_underscores = ident.bytes().take_while(|&b| b == b'_').count();
    let trimmed = &ident[leading_underscores..];
    if trimmed.is_empty() {
        return ident.to_string();
    }

    let mut out = String::with_capacity(ident.len());
    for _ in 0..leading_underscores {
        out.push('_');
    }

    let mut capitalize_next = false;
    let mut emitted_any = false;
    for ch in trimmed.chars() {
        if ch == '_' {
            if emitted_any {
                capitalize_next = true;
            }
            continue;
        }
        if capitalize_next {
            out.push(ch.to_ascii_uppercase());
            capitalize_next = false;
        } else {
            out.push(ch);
        }
        emitted_any = true;
    }

    out
}

/// Mapped opaque type with its Finch surface name and Rust origin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MappedType {
    /// Original Rust type item.
    pub rust: RustTypeItem,
    /// Exported Finch type name (after applying any `renames` entry).
    pub finch_name: String,
    /// Whether this opaque handle is explicitly declared `Send` in `finch.toml`.
    pub is_send: bool,
}

/// Mapped parameter with its Finch external label (`None` for `_`) and internal name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MappedParam {
    /// External argument label (`None` means `_` unlabeled, the default for Rust imports).
    pub external_label: Option<String>,
    /// Internal Finch parameter name (camelCase of Rust parameter name).
    pub internal_name: String,
}

/// Mapped function or inherent method with Finch name, labels, and Rust origin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MappedFunction {
    /// Original Rust function/method item.
    pub rust: RustFunctionItem,
    /// Exported Finch function or method name.
    pub finch_name: String,
    /// Mapped Finch owner type name if this is an inherent method or static method.
    pub owner_finch_type: Option<String>,
    /// Ordered external/internal parameter names (non-receiver parameters).
    pub params: Vec<MappedParam>,
    /// How this export is dispatched at runtime.
    pub execution: ExecutionMode,
}

impl MappedFunction {
    /// Returns the canonical Finch callable key string, e.g. `Regex.isMatch(_:)`
    /// or `firstWord(_:)` (`guide/src/functions-and-closures.md`).
    pub fn canonical_callable_key(&self) -> String {
        let labels: String = self
            .params
            .iter()
            .map(|p| match &p.external_label {
                Some(lbl) => format!("{lbl}:"),
                None => "_:".to_string(),
            })
            .collect();
        match &self.owner_finch_type {
            Some(owner) => format!("{owner}.{}({labels})", self.finch_name),
            None => format!("{}({labels})", self.finch_name),
        }
    }
}

/// Hint for an unselected public Rust item so `finch-sema` can point callers
/// directly to the missing `[rust.<pkg>].exports` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MappedUnselectedItem {
    /// Expected Finch method/function name.
    pub finch_name: String,
    /// Expected Finch owner type name, if this is a method on an opaque type.
    pub owner_finch_type: Option<String>,
    /// Canonical Rust path to add to `exports`.
    pub rust_path: String,
}

/// Complete name-mapped surface for a single `[rust.<pkg>]` package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MappedPackage {
    /// Finch package name.
    pub package_name: String,
    /// Rust-path-to-Finch-name map for all exported opaque types.
    pub type_renames: BTreeMap<String, String>,
    /// Mapped exported opaque types.
    pub types: Vec<MappedType>,
    /// Mapped exported functions and methods.
    pub functions: Vec<MappedFunction>,
    /// Mapped unselected public functions for actionable `finch-sema` diagnostics.
    pub unselected: Vec<MappedUnselectedItem>,
}

/// Maps Rust names in `resolved` to Finch `camelCase` names and ordered external
/// labels, rejecting invalid identifiers, Finch keywords, and naming collisions.
pub fn map_package_names(
    resolved: &ResolvedExports,
    config: &RustPackageConfig,
) -> Result<MappedPackage, BindgenError> {
    let pkg = &resolved.package_name;

    // 1. Map opaque types and detect type name collisions.
    let mut type_renames: BTreeMap<String, String> = BTreeMap::new();
    let mut type_collisions: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut mapped_types = Vec::with_capacity(resolved.exported_types.len());

    for ty in &resolved.exported_types {
        let finch_name = config
            .renames
            .get(&ty.rust_path)
            .cloned()
            .unwrap_or_else(|| ty.name.clone());

        validate_finch_name(pkg, &ty.rust_path, &finch_name)?;
        type_collisions
            .entry(finch_name.clone())
            .or_default()
            .push(ty.rust_path.clone());
        type_renames.insert(ty.rust_path.clone(), finch_name.clone());

        let is_send = config.send_types.contains(&ty.rust_path);
        mapped_types.push(MappedType {
            rust: ty.clone(),
            finch_name,
            is_send,
        });
    }

    for (finch_name, rust_paths) in type_collisions {
        if rust_paths.len() > 1 {
            return Err(BindgenError::NamingCollision {
                package: pkg.clone(),
                finch_name,
                rust_paths,
            });
        }
    }

    // 2. Map exported functions/methods, assign ordered external labels (default `_`),
    //    and reject callable collisions (same owner + base name + ordered external labels).
    type CallableKey = (Option<String>, String, Vec<Option<String>>);
    let mut callable_collisions: BTreeMap<CallableKey, (String, Vec<String>)> = BTreeMap::new();
    let mut mapped_functions = Vec::with_capacity(resolved.exported_functions.len());

    for func in &resolved.exported_functions {
        let finch_name = config
            .renames
            .get(&func.rust_path)
            .cloned()
            .unwrap_or_else(|| snake_to_camel(&func.item_name));

        validate_finch_name(pkg, &func.rust_path, &finch_name)?;

        let owner_finch_type = func.owner_type.as_ref().map(|owner| {
            type_renames
                .get(owner)
                .cloned()
                .unwrap_or_else(|| owner.rsplit("::").next().unwrap_or(owner).to_string())
        });

        let external_labels: Vec<Option<String>> = if let Some(custom_labels) =
            config.labels.get(&func.rust_path)
        {
            if custom_labels.len() != func.params.len() {
                return Err(BindgenError::InvalidContract {
                    package: pkg.clone(),
                    message: format!(
                        "`labels` override for `{}` provides {} label(s), but the function has {} parameter(s)",
                        func.rust_path,
                        custom_labels.len(),
                        func.params.len()
                    ),
                });
            }
            custom_labels
                .iter()
                .map(|l| if l == "_" { None } else { Some(l.clone()) })
                .collect()
        } else {
            // Default per `guide/src/json-and-rust-interop.md#importing-rust-crates-via-finchtoml`: unlabeled `_` for all parameters.
            vec![None; func.params.len()]
        };

        let params: Vec<MappedParam> = func
            .params
            .iter()
            .zip(external_labels.iter())
            .map(|(p, ext)| {
                let mut internal = snake_to_camel(&p.name);
                if is_finch_keyword(&internal) || !is_valid_finch_ident(&internal) {
                    internal = format!("arg_{}", p.name);
                }
                MappedParam {
                    external_label: ext.clone(),
                    internal_name: internal,
                }
            })
            .collect();

        let execution = if func.is_async {
            match config.runtime {
                crate::manifest::AsyncRuntime::Finch => ExecutionMode::Async,
                crate::manifest::AsyncRuntime::Tokio => ExecutionMode::Tokio,
            }
        } else if config.blocking.contains(&func.rust_path) {
            ExecutionMode::Blocking
        } else {
            ExecutionMode::Direct
        };
        let mapped = MappedFunction {
            rust: func.clone(),
            finch_name: finch_name.clone(),
            owner_finch_type: owner_finch_type.clone(),
            params,
            execution,
        };

        let key = (owner_finch_type, finch_name, external_labels);
        let pretty_key = mapped.canonical_callable_key();
        callable_collisions
            .entry(key)
            .or_insert_with(|| (pretty_key, Vec::new()))
            .1
            .push(func.rust_path.clone());

        mapped_functions.push(mapped);
    }

    for (_, (pretty_key, rust_paths)) in callable_collisions {
        if rust_paths.len() > 1 {
            return Err(BindgenError::NamingCollision {
                package: pkg.clone(),
                finch_name: pretty_key,
                rust_paths,
            });
        }
    }

    // 3. Map unselected public functions so `finch-sema` can emit helpful suggestions.
    let unselected = resolved
        .unselected_public_functions
        .iter()
        .map(|func| {
            let finch_name = snake_to_camel(&func.item_name);
            let owner_finch_type = func.owner_type.as_ref().map(|owner| {
                type_renames
                    .get(owner)
                    .cloned()
                    .unwrap_or_else(|| owner.rsplit("::").next().unwrap_or(owner).to_string())
            });
            MappedUnselectedItem {
                finch_name,
                owner_finch_type,
                rust_path: func.rust_path.clone(),
            }
        })
        .collect();

    Ok(MappedPackage {
        package_name: pkg.clone(),
        type_renames,
        types: mapped_types,
        functions: mapped_functions,
        unselected,
    })
}

fn validate_finch_name(pkg: &str, rust_path: &str, finch_name: &str) -> Result<(), BindgenError> {
    if !is_valid_finch_ident(finch_name) {
        return Err(BindgenError::InvalidRename {
            package: pkg.to_string(),
            rust_path: rust_path.to_string(),
            target_name: finch_name.to_string(),
            reason: "mapped name is not a valid Finch identifier".to_string(),
        });
    }
    if is_finch_keyword(finch_name) {
        return Err(BindgenError::InvalidRename {
            package: pkg.to_string(),
            rust_path: rust_path.to_string(),
            target_name: finch_name.to_string(),
            reason: format!(
                "`{finch_name}` is a reserved Finch keyword; add an entry in `[rust.{pkg}].renames`"
            ),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use finch_abi::SupportedTarget;

    use super::*;
    use crate::inventory::{ExtractContext, parse_rust_source, resolve_exports};
    use crate::manifest::FinchManifest;

    #[test]
    fn snake_to_camel_conversions() {
        assert_eq!(snake_to_camel("is_match"), "isMatch");
        assert_eq!(snake_to_camel("first_word"), "firstWord");
        assert_eq!(snake_to_camel("count_lines"), "countLines");
        assert_eq!(snake_to_camel("parse_utf8_str"), "parseUtf8Str");
        assert_eq!(snake_to_camel("new"), "new");
        assert_eq!(snake_to_camel("alreadyCamel"), "alreadyCamel");
        assert_eq!(snake_to_camel("double__bar"), "doubleBar");
        assert_eq!(snake_to_camel("_leading_bar"), "_leadingBar");
    }

    #[test]
    fn maps_renames_defaults_to_unlabeled_and_detects_collisions() {
        let src = r#"
pub struct Regex;
impl Regex {
    pub fn new(pattern: &str) -> Regex { let _ = pattern; Regex }
    pub fn is_match(&self, text: &str) -> bool { let _ = text; true }
}
"#;
        let toml = r#"
[package]
name = "app"
version = "0.1.0"

[rust.regex]
path = "../regex"
exports = ["Regex::new", "Regex::is_match"]
renames = { "Regex::new" = "compile" }
"#;
        let (m, target) = FinchManifest::parse_str(toml, Some("aarch64-apple-darwin")).unwrap();
        let inv = parse_rust_source("regex", src, &ExtractContext::new(target, [])).unwrap();
        let resolved = resolve_exports("regex", &m.rust["regex"], &inv).unwrap();
        let mapped = map_package_names(&resolved, &m.rust["regex"]).unwrap();

        let compile = mapped
            .functions
            .iter()
            .find(|f| f.rust.rust_path == "Regex::new")
            .unwrap();
        assert_eq!(compile.finch_name, "compile");
        assert_eq!(compile.owner_finch_type.as_deref(), Some("Regex"));
        assert_eq!(compile.canonical_callable_key(), "Regex.compile(_:)");

        let is_match = mapped
            .functions
            .iter()
            .find(|f| f.rust.rust_path == "Regex::is_match")
            .unwrap();
        assert_eq!(is_match.finch_name, "isMatch");
        assert_eq!(is_match.canonical_callable_key(), "Regex.isMatch(_:)");
    }

    #[test]
    fn rejects_ambiguous_camel_case_collision() {
        let src = r#"
pub fn foo_bar(x: i64) -> i64 { x }
pub fn fooBar(x: i64) -> i64 { x + 1 }
"#;
        let toml = r#"
[package]
name = "app"
version = "0.1.0"

[rust.collide]
path = "../collide"
exports = "*"
"#;
        let (m, target) = FinchManifest::parse_str(toml, Some("aarch64-apple-darwin")).unwrap();
        let inv = parse_rust_source("collide", src, &ExtractContext::new(target, [])).unwrap();
        let resolved = resolve_exports("collide", &m.rust["collide"], &inv).unwrap();

        let err = map_package_names(&resolved, &m.rust["collide"])
            .expect_err("camelCase collision must be rejected");
        match err {
            BindgenError::NamingCollision {
                finch_name,
                rust_paths,
                ..
            } => {
                assert_eq!(finch_name, "fooBar(_:)");
                assert_eq!(
                    rust_paths,
                    vec!["fooBar".to_string(), "foo_bar".to_string()]
                );
            }
            other => panic!("expected NamingCollision, got {other:?}"),
        }
    }

    #[test]
    fn explicit_rename_resolves_camel_case_collision() {
        let src = r#"
pub fn foo_bar(x: i64) -> i64 { x }
pub fn fooBar(x: i64) -> i64 { x + 1 }
"#;
        let toml = r#"
[package]
name = "app"
version = "0.1.0"

[rust.collide]
path = "../collide"
exports = "*"
renames = { "foo_bar" = "fooBarSnake" }
"#;
        let (m, target) = FinchManifest::parse_str(toml, Some("aarch64-apple-darwin")).unwrap();
        let inv = parse_rust_source("collide", src, &ExtractContext::new(target, [])).unwrap();
        let resolved = resolve_exports("collide", &m.rust["collide"], &inv).unwrap();
        let mapped = map_package_names(&resolved, &m.rust["collide"]).unwrap();

        assert_eq!(mapped.functions.len(), 2);
    }

    #[test]
    fn rejects_rust_function_mapping_to_finch_keyword() {
        let src = r#"
pub fn match_item(x: i64) -> i64 { x }
pub fn guard(x: i64) -> i64 { x }
"#;
        let toml = r#"
[package]
name = "app"
version = "0.1.0"

[rust.kw]
path = "../kw"
exports = "*"
"#;
        let (m, target) = FinchManifest::parse_str(toml, Some("aarch64-apple-darwin")).unwrap();
        let inv = parse_rust_source("kw", src, &ExtractContext::new(target, [])).unwrap();
        let resolved = resolve_exports("kw", &m.rust["kw"], &inv).unwrap();
        let err = map_package_names(&resolved, &m.rust["kw"])
            .expect_err("`guard` is a Finch keyword and must require a rename");
        assert!(matches!(err, BindgenError::InvalidRename { .. }));
    }

    /// `init` lexes as a keyword, so a binding with that name could not parse.
    #[test]
    fn rejects_rust_function_named_init_until_renamed() {
        let src = r#"
pub fn init(init: i64) -> i64 { init }
"#;
        let manifest = |renames: &str| {
            format!(
                r#"
[package]
name = "app"
version = "0.1.0"

[rust.kw]
path = "../kw"
exports = "*"
{renames}"#
            )
        };
        let map = |toml: &str| {
            let (m, target) = FinchManifest::parse_str(toml, Some("aarch64-apple-darwin")).unwrap();
            let inv = parse_rust_source("kw", src, &ExtractContext::new(target, [])).unwrap();
            let resolved = resolve_exports("kw", &m.rust["kw"], &inv).unwrap();
            map_package_names(&resolved, &m.rust["kw"])
        };

        let err = map(&manifest("")).expect_err("`init` is a Finch keyword");
        let BindgenError::InvalidRename {
            target_name,
            reason,
            ..
        } = err
        else {
            panic!("expected an invalid rename, got {err:?}");
        };
        assert_eq!(target_name, "init");
        assert_eq!(
            reason,
            "`init` is a reserved Finch keyword; add an entry in `[rust.kw].renames`"
        );

        let mapped = map(&manifest(r#"renames = { "init" = "setUp" }"#)).unwrap();
        let [func] = mapped.functions.as_slice() else {
            panic!("expected one function");
        };
        assert_eq!(func.canonical_callable_key(), "setUp(_:)");
        let [param] = func.params.as_slice() else {
            panic!("expected one parameter");
        };
        assert_eq!(param.internal_name, "arg_init");
    }

    #[test]
    fn custom_labels_disambiguate_same_base_name() {
        let src = r#"
pub fn find_by_id(id: i64) -> i64 { id }
pub fn find_by_name(name: &str) -> i64 { name.len() as i64 }
"#;
        let toml = r#"
[package]
name = "app"
version = "0.1.0"

[rust.lookup]
path = "../lookup"
exports = "*"
renames = { "find_by_id" = "find", "find_by_name" = "find" }
labels = { "find_by_id" = ["byID"], "find_by_name" = ["byName"] }
"#;
        let (m, target) = FinchManifest::parse_str(toml, Some("aarch64-apple-darwin")).unwrap();
        let inv = parse_rust_source("lookup", src, &ExtractContext::new(target, [])).unwrap();
        let resolved = resolve_exports("lookup", &m.rust["lookup"], &inv).unwrap();
        let mapped = map_package_names(&resolved, &m.rust["lookup"]).unwrap();

        let keys: Vec<String> = mapped
            .functions
            .iter()
            .map(MappedFunction::canonical_callable_key)
            .collect();
        assert_eq!(keys, vec!["find(byID:)", "find(byName:)"]);
    }

    #[test]
    fn non_keyword_finch_identifiers_allowed() {
        // Per Finch rules, `type`, `newtype`, `scoped` are NOT keywords.
        assert!(!is_finch_keyword("type"));
        assert!(!is_finch_keyword("newtype"));
        assert!(!is_finch_keyword("scoped"));
        assert!(is_finch_keyword("guard"));
        assert!(is_finch_keyword("match"));
        assert!(is_finch_keyword("init"));
        assert!(!is_finch_keyword("sending"));
        let _ = SupportedTarget::MacOsArm64;
    }
}
