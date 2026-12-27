//! The Rust parts of all packages in one program.
//!
//! An alias such as `native` in `[rust.native]` belongs to the package that
//! declares it. Two packages can use the same one for different crates. The
//! generated wrapper needs a name of its own then, because its symbols and its
//! folder contain that name.

use std::path::Path;

use finch_abi::SupportedTarget;
use finch_sema::ExternalModuleSummary;

use crate::error::BindgenError;
use crate::{CargoPolicy, GeneratedPackageBinding, generate_rust_external_module};
use finch_project::RustPackageConfig;

/// One `[rust.<alias>]` section and the folder of its manifest.
#[derive(Clone, Copy)]
pub struct RustImport<'a> {
    pub manifest_dir: &'a Path,
    pub alias: &'a str,
    pub config: &'a RustPackageConfig,
    pub target: SupportedTarget,
    /// The crates of the project being built, not of the package.
    pub cargo: &'a CargoPolicy,
}

/// A resolved `[rust.<alias>]` dependency, ready for semantic checking and for
/// building its archive after that.
#[derive(Debug, Clone)]
pub struct ResolvedRustDep {
    /// Names the wrapper crate and its symbols. It is the alias unless another
    /// package of the program uses that for a different binding.
    pub package_name: String,
    pub binding: GeneratedPackageBinding,
    pub external_module: ExternalModuleSummary,
    /// The binding under its alias if the wrapper has another name.
    declared: Option<GeneratedPackageBinding>,
}

impl ResolvedRustDep {
    /// Resolve once for both semantic analysis and the eventual native link.
    pub fn resolve(import: RustImport<'_>) -> Result<Self, BindgenError> {
        let (binding, external_module) = generate_rust_external_module(
            import.manifest_dir,
            import.alias,
            import.config,
            import.target,
            import.cargo,
        )?;
        Ok(Self {
            package_name: import.alias.to_owned(),
            binding,
            external_module,
            declared: None,
        })
    }

    /// The same binding with `name` for the wrapper. Programs still import the
    /// alias.
    fn renamed(self, import: RustImport<'_>, name: String) -> Result<Self, BindgenError> {
        let mut config = import.config.clone();
        // Without this key the alias names the crate.
        config.crate_name = Some(config.effective_crate_name(import.alias).to_owned());
        let mut renamed = Self::resolve(RustImport {
            alias: &name,
            config: &config,
            ..import
        })?;
        import
            .alias
            .clone_into(&mut renamed.external_module.module_name);
        renamed.declared = Some(self.binding);
        Ok(renamed)
    }

    /// Link a wrapper once per program. Visibility follows the declaring
    /// manifests, independently of which package was visited first. Returns
    /// the name of the wrapper that `importer` uses.
    pub fn register(
        self,
        importer: &str,
        import: RustImport<'_>,
        bindings: &mut Vec<Self>,
        modules: &mut Vec<ExternalModuleSummary>,
    ) -> Result<String, BindgenError> {
        let is_same = |other: &&Self| {
            other.external_module.module_name == import.alias
                && *other.declared.as_ref().unwrap_or(&other.binding) == self.binding
        };
        if let Some(name) = bindings.iter().find(is_same).map(|d| &d.package_name)
            && let Some(module) = modules.iter_mut().find(|m| {
                matches!(m.origin, finch_sema::ExternalOrigin::Rust(_)) && m.package_name == *name
            })
        {
            module.declare_rust_import(importer);
            return Ok(name.clone());
        }
        let is_taken = |name: &str| bindings.iter().any(|d| d.package_name == name);
        let dep = if is_taken(import.alias) {
            let mut name = format!("{}_of_{importer}", import.alias);
            while is_taken(&name) {
                name.push('_');
            }
            self.renamed(import, name)?
        } else {
            self
        };
        let mut module = dep.external_module.clone();
        module.declare_rust_import(importer);
        modules.push(module);
        let name = dep.package_name.clone();
        bindings.push(dep);
        Ok(name)
    }
}
