//! Export policy resolution (`exports = [...]` vs `exports = "*"`) and contract validation.

use std::collections::{BTreeMap, BTreeSet};

use crate::error::{BindgenError, UnsupportedItemInfo};
use crate::manifest::{AsyncRuntime, ExportPolicy, RustPackageConfig};

use super::explicit::CrateInventory;
use super::types::{OpaqueTypeKind, RustFunctionItem, RustTypeItem};

/// Resolved binding surface after applying [`ExportPolicy`] to a [`CrateInventory`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedExports {
    /// Finch package name (`[rust.<pkg>]`).
    pub package_name: String,
    /// Rust crate name.
    pub crate_name: String,
    /// Optional crate version.
    pub crate_version: Option<String>,
    /// Applied export policy.
    pub policy: ExportPolicy,
    /// Opaque Rust types required by the exported surface (deterministic order).
    pub exported_types: Vec<RustTypeItem>,
    /// Exported functions and inherent methods (deterministic order).
    pub exported_functions: Vec<RustFunctionItem>,
    /// Public functions/methods present in the crate but excluded by a selected
    /// export list, used to emit actionable `finch-sema` hints.
    pub unselected_public_functions: Vec<RustFunctionItem>,
}

/// Applies the declared [`ExportPolicy`] (`Selected` vs `All` / `"*"`) to `inventory`.
pub fn resolve_exports(
    package_name: &str,
    config: &RustPackageConfig,
    inventory: &CrateInventory,
) -> Result<ResolvedExports, BindgenError> {
    let mut exported_func_map: BTreeMap<String, RustFunctionItem> = BTreeMap::new();
    let mut required_type_names: BTreeSet<String> = BTreeSet::new();

    match &config.exports {
        ExportPolicy::Selected(paths) => {
            for path in paths {
                if let Some(func) = inventory.functions.get(path) {
                    if !func.is_pub {
                        return Err(BindgenError::PrivateExport {
                            package: package_name.to_string(),
                            rust_path: path.clone(),
                        });
                    }
                    if let Err(item) = func.validate_bridgeable(package_name) {
                        return Err(BindgenError::UnsupportedItem {
                            package: package_name.to_string(),
                            item,
                        });
                    }
                    // Pulling in a method or signature type pulls in the opaque type
                    // itself, WITHOUT pulling in unselected methods on that type.
                    func.collect_opaque_types(&mut required_type_names);
                    exported_func_map.insert(func.rust_path.clone(), func.clone());
                } else if let Some(ty) = inventory.types.get(path) {
                    if !ty.is_pub {
                        return Err(BindgenError::PrivateExport {
                            package: package_name.to_string(),
                            rust_path: path.clone(),
                        });
                    }
                    if !ty.generics.is_empty() {
                        return Err(BindgenError::UnsupportedItem {
                            package: package_name.to_string(),
                            item: UnsupportedItemInfo {
                                rust_path: ty.rust_path.clone(),
                                reason: format!(
                                    "generic type `<{}>` cannot be exported across a concrete C ABI",
                                    ty.generics.join(", ")
                                ),
                                suggestion: format!(
                                    "wrap a concrete instantiation in a companion Rust adapter for `[rust.{package_name}]`"
                                ),
                            },
                        });
                    }
                    required_type_names.insert(ty.rust_path.clone());
                } else {
                    return Err(BindgenError::MissingExport {
                        package: package_name.to_string(),
                        rust_path: path.clone(),
                    });
                }
            }
        }
        ExportPolicy::All => {
            let mut unsupported: Vec<UnsupportedItemInfo> = Vec::new();

            // Check non-function/non-struct public items (e.g. `pub trait`).
            for item in &inventory.unsupported_public_items {
                unsupported.push(item.clone());
            }

            // Check every public struct/enum.
            for ty in inventory.types.values().filter(|t| t.is_pub) {
                if !ty.generics.is_empty() {
                    unsupported.push(UnsupportedItemInfo {
                        rust_path: ty.rust_path.clone(),
                        reason: format!(
                            "generic type `<{}>` cannot be exported across a concrete C ABI",
                            ty.generics.join(", ")
                        ),
                        suggestion: format!(
                            "use a selected export list in `[rust.{package_name}].exports` or provide a concrete adapter"
                        ),
                    });
                } else {
                    required_type_names.insert(ty.rust_path.clone());
                }
            }

            // Check every public function and inherent method.
            for func in inventory.functions.values().filter(|f| f.is_pub) {
                match func.validate_bridgeable(package_name) {
                    Ok(()) => {
                        func.collect_opaque_types(&mut required_type_names);
                        exported_func_map.insert(func.rust_path.clone(), func.clone());
                    }
                    Err(info) => {
                        unsupported.push(info);
                    }
                }
            }

            if !unsupported.is_empty() {
                unsupported.sort_by(|a, b| a.rust_path.cmp(&b.rust_path));
                return Err(BindgenError::UnsupportedWholeCrateItems {
                    package: package_name.to_string(),
                    items: unsupported,
                });
            }
        }
    }

    // Resolve all required opaque types; synthesize opaque stubs if a signature
    // references an external public type (e.g. `Error` from a subcrate) that was
    // not defined in the scanned file, while rejecting known-private or generic ones.
    let mut exported_types = Vec::new();
    for ty_name in &required_type_names {
        if let Some(ty) = inventory.types.get(ty_name) {
            if !ty.is_pub {
                return Err(BindgenError::PrivateExport {
                    package: package_name.to_string(),
                    rust_path: ty.rust_path.clone(),
                });
            }
            if !ty.generics.is_empty() {
                return Err(BindgenError::UnsupportedItem {
                    package: package_name.to_string(),
                    item: UnsupportedItemInfo {
                        rust_path: ty.rust_path.clone(),
                        reason: format!(
                            "referenced generic type `<{}>` cannot cross the C ABI",
                            ty.generics.join(", ")
                        ),
                        suggestion: "wrap a concrete specialization in an adapter crate"
                            .to_string(),
                    },
                });
            }
            exported_types.push(ty.clone());
        } else {
            let leaf = ty_name.rsplit("::").next().unwrap_or(ty_name).to_string();
            exported_types.push(RustTypeItem {
                rust_path: ty_name.clone(),
                name: leaf,
                kind: OpaqueTypeKind::Struct,
                is_pub: true,
                generics: Vec::new(),
                source_file: None,
                line: None,
            });
        }
    }

    // Validate `blocking`, `send_types`, `renames`, and `labels` contracts against
    // the resolved surface so typos fail upfront before linking.
    if config.runtime == AsyncRuntime::Tokio && !exported_func_map.values().any(|f| f.is_async) {
        return Err(BindgenError::InvalidContract {
            package: package_name.to_owned(),
            message: "`runtime = \"tokio\"` requires at least one selected `async fn`".into(),
        });
    }
    for blocking_path in &config.blocking {
        if exported_func_map
            .get(blocking_path)
            .is_some_and(|f| f.is_async)
        {
            return Err(BindgenError::InvalidContract {
                package: package_name.to_owned(),
                message: format!(
                    "`{blocking_path}` is an `async fn`. Remove it from `blocking` so Finch can park between polls"
                ),
            });
        }
        if !exported_func_map.contains_key(blocking_path) {
            return Err(BindgenError::InvalidContract {
                package: package_name.to_string(),
                message: format!(
                    "`blocking` entry `{blocking_path}` does not match any exported function"
                ),
            });
        }
    }
    for send_ty in &config.send_types {
        if !required_type_names.contains(send_ty) {
            return Err(BindgenError::InvalidContract {
                package: package_name.to_string(),
                message: format!(
                    "`send_types` entry `{send_ty}` does not match any exported opaque type"
                ),
            });
        }
    }
    for rename_key in config.renames.keys() {
        if !exported_func_map.contains_key(rename_key) && !required_type_names.contains(rename_key)
        {
            return Err(BindgenError::InvalidContract {
                package: package_name.to_string(),
                message: format!(
                    "`renames` key `{rename_key}` does not match any exported function or type"
                ),
            });
        }
    }
    for label_key in config.labels.keys() {
        if !exported_func_map.contains_key(label_key) {
            return Err(BindgenError::InvalidContract {
                package: package_name.to_string(),
                message: format!("`labels` key `{label_key}` does not match any exported function"),
            });
        }
    }

    let unselected_public_functions: Vec<RustFunctionItem> = inventory
        .functions
        .values()
        .filter(|f| f.is_pub && !exported_func_map.contains_key(&f.rust_path))
        .cloned()
        .collect();

    Ok(ResolvedExports {
        package_name: package_name.to_string(),
        crate_name: inventory.crate_name.clone(),
        crate_version: inventory.crate_version.clone(),
        policy: config.exports.clone(),
        exported_types,
        exported_functions: exported_func_map.into_values().collect(),
        unselected_public_functions,
    })
}
