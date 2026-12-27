//! `finch.toml` Rust crate binding configuration parser, Rust public-API
//! inventory extractor, Finch naming/label mapper, C-ABI `staticlib` shim
//! generator, and fingerprinted binding summary builder (`guide/src/json-and-rust-interop.md#importing-rust-crates-via-finchtoml`).

use std::collections::BTreeMap;

mod call_abi;
pub mod error;
pub mod files;
pub mod inventory;
#[cfg(any(kani, feature = "kani-check"))]
pub mod kani_proofs;
pub mod manifest;
pub mod naming;
mod registry;
mod rust_dep;
pub mod rust_lock;
pub mod sema_bridge;
pub mod shim_gen;
pub mod sources;
pub mod summary;
pub mod version;

pub use error::{BindgenError, UnsupportedItemInfo};
pub use finch_abi::{ABI_VERSION, SupportedTarget};
pub use inventory::{
    CrateInventory, ExtractContext, FinchType, OpaqueTypeKind, ReceiverKind, ResolvedExports,
    RustFunctionItem, RustItemSource, RustParam, RustType, RustTypeItem, extract_crate_inventory,
    parse_rust_source, resolve_exports,
};
pub use manifest::{
    AsyncRuntime, CACHE_DIR_NAME, DependencySpec, DetailedDependency, ExportPolicy, FinchManifest,
    MANIFEST_FILE_NAME, Manifest, ManifestFault, PackageSection, RustPackageConfig,
    WorkspaceSection, is_valid_package_name, is_workspace_only_manifest,
    read_workspace_section_from_path, validate_rust_package_config, validate_target,
};
pub use naming::{
    MappedFunction, MappedPackage, MappedParam, MappedType, MappedUnselectedItem, is_finch_keyword,
    map_package_names, snake_to_camel,
};
pub use rust_dep::{ResolvedRustDep, RustImport};
pub use rust_lock::{CargoPolicy, build_generated_wrapper_staticlib};
pub use sema_bridge::{
    binding_summary_to_external_module, finch_type_to_sema_ty, generate_rust_external_module,
};
pub use shim_gen::{GeneratedShimCrate, ShimGenOptions, generate_shim_crate};
pub use summary::{
    BindingPackageSummary, ExecutionMode, ExportedFunctionSummary, ExportedParamSummary,
    ExportedTypeSummary, ParamOwnership, ReceiverOwnership, UnselectedItemHint,
    abi_version_symbol_name, drop_shim_symbol_name, fingerprint_symbol_name, fn_shim_symbol_name,
    free_buf_symbol_name, type_desc_builder_fn_name, type_desc_static_symbol_name,
};

/// Complete artifact bundle produced for a single `[rust.<pkg>]` import.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeneratedPackageBinding {
    /// Fingerprinted package summary for `finch-sema` and codegen.
    pub summary: BindingPackageSummary,
    /// Companion Rust `staticlib` wrapper crate (`Cargo.toml` + `src/lib.rs`).
    pub shim_crate: GeneratedShimCrate,
    /// Where an editor finds the bound items. No part of the fingerprint.
    /// It takes part in the equality that shares one wrapper between imports,
    /// and separates none that `shim_crate` leaves equal: the files lie under
    /// the folder that the wrapper's manifest names.
    pub sources: BindingSources,
    /// Local dependencies can try Cargo's offline mode first.
    prefer_offline: bool,
    /// The crates that the wrapper may use.
    cargo: CargoPolicy,
}

/// The declarations of the scanned types and functions, by `rust_path`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BindingSources {
    pub types: BTreeMap<String, RustItemSource>,
    pub functions: BTreeMap<String, RustItemSource>,
}

impl BindingSources {
    fn of(resolved: &ResolvedExports) -> Self {
        let types = resolved.exported_types.iter();
        let functions = resolved.exported_functions.iter();
        Self {
            types: types
                .filter_map(|ty| Some((ty.rust_path.clone(), ty.source.clone()?)))
                .collect(),
            functions: functions
                .filter_map(|func| Some((func.rust_path.clone(), func.source.clone()?)))
                .collect(),
        }
    }
}

/// Runs the full bindgen pipeline for a single `[rust.<pkg>]` package using a
/// supplied [`CrateInventory`].
///
/// Validates the package config upfront before resolving exports, mapping
/// names, computing the fingerprinted summary, and generating the C-ABI
/// `staticlib` shim crate.
pub fn generate_package_binding_from_inventory(
    package_name: &str,
    config: &RustPackageConfig,
    inventory: &CrateInventory,
    target: SupportedTarget,
    options: &ShimGenOptions,
) -> Result<GeneratedPackageBinding, BindgenError> {
    validate_rust_package_config(package_name, config)?;
    bind_inventory(package_name, config, inventory, target, options)
}

/// The pipeline for a config that the caller has validated.
fn bind_inventory(
    package_name: &str,
    config: &RustPackageConfig,
    inventory: &CrateInventory,
    target: SupportedTarget,
    options: &ShimGenOptions,
) -> Result<GeneratedPackageBinding, BindgenError> {
    let resolved = resolve_exports(package_name, config, inventory)?;
    let mapped = map_package_names(&resolved, config)?;
    let summary = BindingPackageSummary::build(&resolved, &mapped, target)?;
    let shim_crate = generate_shim_crate(config, &mapped, &summary, options)?;
    Ok(GeneratedPackageBinding {
        summary,
        shim_crate,
        sources: BindingSources::of(&resolved),
        prefer_offline: config.version.is_none(),
        cargo: options.cargo.clone(),
    })
}

/// Scan an explicit path or adapter directly. For a registry dependency,
/// let Cargo locate the source and select its exact version and features.
///
/// Validates the package config once, before reading any Rust sources.
pub fn generate_package_binding_from_dir(
    package_name: &str,
    config: &RustPackageConfig,
    target: SupportedTarget,
    options: &ShimGenOptions,
) -> Result<GeneratedPackageBinding, BindgenError> {
    validate_rust_package_config(package_name, config)?;

    let Some(raw_dir) = config.adapter.as_deref().or(config.path.as_deref()) else {
        let resolved = registry::resolve(package_name, config, options, target)?;
        let ctx = ExtractContext::new(target, resolved.features);
        let inventory = extract_crate_inventory(&resolved.directory, &ctx)?;
        // Do not allow a later resolution of the shim to silently upgrade
        // the library after we have generated calls against its source.
        // The exact version leaves the config as valid as it was.
        let mut pinned = config.clone();
        pinned.version = Some(format!("={}", resolved.version));
        let mut binding = bind_inventory(package_name, &pinned, &inventory, target, options)?;
        binding.prefer_offline = true;
        return Ok(binding);
    };

    let crate_dir = options.resolve_dep_path(raw_dir)?;

    let ctx = ExtractContext::new(target, config.features.clone());
    let inventory = extract_crate_inventory(&crate_dir, &ctx)?;
    bind_inventory(package_name, config, &inventory, target, options)
}
