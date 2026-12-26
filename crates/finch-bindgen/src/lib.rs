//! `finch.toml` Rust crate binding configuration parser, Rust public-API
//! inventory extractor, Finch naming/label mapper, C-ABI `staticlib` shim
//! generator, and versioned `.meta` binding summary builder (`guide/src/json-and-rust-interop.md#importing-rust-crates-via-finchtoml`).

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

use std::collections::BTreeMap;
use std::path::Path;

pub use error::{BindgenError, UnsupportedItemInfo};
pub use finch_abi::{ABI_VERSION, SupportedTarget};
pub use inventory::{
    ApiDiff, ApiSnapshot, CrateInventory, ExplicitFunctionEntry, ExplicitInventory,
    ExplicitParamEntry, ExplicitTypeEntry, ExplicitUnsupportedEntry, ExtractContext, FinchType,
    OpaqueTypeKind, ReceiverKind, ResolvedExports, RustFunctionItem, RustParam, RustType,
    RustTypeItem, extract_crate_inventory, parse_rust_source, resolve_exports,
};
pub use manifest::{
    AsyncRuntime, DependencySpec, DetailedDependency, ExportPolicy, FinchManifest, PackageSection,
    RustPackageConfig, WorkspaceSection, is_valid_package_name, is_workspace_only_manifest,
    read_workspace_section_from_path, refuse_unused_dependency_keys, validate_rust_package_config,
    validate_target,
};
pub use naming::{
    MappedFunction, MappedPackage, MappedParam, MappedType, MappedUnselectedItem, is_finch_keyword,
    map_package_names, snake_to_camel,
};
pub use rust_dep::{ResolvedRustDep, RustImport};
pub use rust_lock::CargoPolicy;
pub use sema_bridge::{
    binding_summary_to_external_module, build_generated_wrapper_staticlib,
    build_rust_wrapper_staticlib, build_rust_wrapper_staticlib_with_options, finch_type_to_sema_ty,
    generate_rust_external_module,
};
pub use shim_gen::{GeneratedShimCrate, ShimGenOptions, generate_shim_crate};
pub use summary::{
    Affinity, BindingPackageSummary, ExecutionMode, ExportedFunctionSummary, ExportedParamSummary,
    ExportedTypeSummary, LeafReturnOwnership, ParamOwnership, ReceiverOwnership, ReturnOwnership,
    UnselectedItemHint, abi_version_symbol_name, drop_shim_symbol_name, fingerprint_symbol_name,
    fn_shim_symbol_name, free_buf_symbol_name, type_desc_builder_fn_name,
    type_desc_static_symbol_name,
};

/// Complete artifact bundle produced for a single `[rust.<pkg>]` import.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeneratedPackageBinding {
    /// Versioned, fingerprinted `.meta` package summary for `finch-sema` and codegen.
    pub summary: BindingPackageSummary,
    /// Companion Rust `staticlib` wrapper crate (`Cargo.toml` + `src/lib.rs`).
    pub shim_crate: GeneratedShimCrate,
    /// Serializable API snapshot for upgrade diff tracking (`guide/src/json-and-rust-interop.md#importing-rust-crates-via-finchtoml`).
    pub snapshot: ApiSnapshot,
    /// Local dependencies can try Cargo's offline mode first.
    prefer_offline: bool,
    /// The crates that the wrapper may use.
    cargo: CargoPolicy,
}

/// Runs the full bindgen pipeline for a single `[rust.<pkg>]` package using a
/// supplied [`CrateInventory`].
///
/// Validates the target and package config upfront before resolving exports,
/// mapping names, computing the fingerprinted summary, and generating the C-ABI
/// `staticlib` shim crate.
pub fn generate_package_binding_from_inventory(
    package_name: &str,
    config: &RustPackageConfig,
    inventory: &CrateInventory,
    target: SupportedTarget,
    options: &ShimGenOptions,
) -> Result<GeneratedPackageBinding, BindgenError> {
    validate_rust_package_config(package_name, config)?;
    let resolved = resolve_exports(package_name, config, inventory)?;
    let mapped = map_package_names(&resolved, config)?;
    let summary = BindingPackageSummary::build(&resolved, &mapped, target)?;
    let shim_crate = generate_shim_crate(config, &mapped, &summary, options)?;
    let snapshot = ApiSnapshot::from_resolved(&resolved);
    Ok(GeneratedPackageBinding {
        summary,
        shim_crate,
        snapshot,
        prefer_offline: config.version.is_none(),
        cargo: options.cargo.clone(),
    })
}

/// Scan an explicit path or adapter directly. For a registry dependency,
/// let Cargo locate the source and select its exact version and features.
///
/// Rejects unsupported target triples upfront before reading any Rust sources.
pub fn generate_package_binding_from_dir(
    package_name: &str,
    config: &RustPackageConfig,
    explicit_target: Option<&str>,
    options: &ShimGenOptions,
) -> Result<GeneratedPackageBinding, BindgenError> {
    let target = validate_target(explicit_target)?;
    validate_rust_package_config(package_name, config)?;

    let Some(raw_dir) = config.adapter.as_deref().or(config.path.as_deref()) else {
        let resolved = registry::resolve(package_name, config, options, target)?;
        let ctx = ExtractContext::new(target, resolved.features);
        let inventory = extract_crate_inventory(&resolved.directory, &ctx)?;
        // Do not allow a later resolution of the shim to silently upgrade
        // the library after we have generated calls against its source.
        let mut pinned = config.clone();
        pinned.version = Some(format!("={}", resolved.version));
        let mut binding = generate_package_binding_from_inventory(
            package_name,
            &pinned,
            &inventory,
            target,
            options,
        )?;
        binding.prefer_offline = true;
        return Ok(binding);
    };

    let crate_dir = options.resolve_dep_path(raw_dir)?;

    let ctx = ExtractContext::new(target, config.features.clone());
    let inventory = extract_crate_inventory(&crate_dir, &ctx)?;
    generate_package_binding_from_inventory(package_name, config, &inventory, target, options)
}

/// Parses `finch.toml` at `manifest_path`, validates the target upfront, and
/// generates bindings for every local `[rust.<pkg>]` entry.
pub fn generate_manifest_bindings(
    manifest_path: &Path,
    explicit_target: Option<&str>,
    finch_abi_path: Option<&Path>,
) -> Result<BTreeMap<String, GeneratedPackageBinding>, BindgenError> {
    let (manifest, target) = FinchManifest::from_path(manifest_path, explicit_target)?;
    let manifest_dir = manifest_path.parent().map(Path::to_path_buf);

    let options = ShimGenOptions {
        manifest_dir,
        finch_abi_path: finch_abi_path.map(Path::to_path_buf),
        target_crate_ident: None,
        cargo: CargoPolicy::default(),
    };

    let mut results = BTreeMap::new();
    for (pkg_name, cfg) in &manifest.rust {
        let binding = generate_package_binding_from_dir(
            pkg_name,
            cfg,
            Some(target.canonical_triple()),
            &options,
        )?;
        results.insert(pkg_name.clone(), binding);
    }
    Ok(results)
}
