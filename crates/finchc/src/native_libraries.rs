//! The native half of a link: the Finch runtime and the Rust companions of
//! `[rust.*]`. `finchc build` and the sessions of `finch` ask here, so that
//! both find the runtime and build the wrapper archives the same way.

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::path::{Path, PathBuf};

use finch_abi::SupportedTarget;
use finch_bindgen::{ResolvedRustDep, build_generated_wrapper_staticlib};
use finch_codegen::LinkOptions;

use crate::driver::DriverError;
use crate::runtime_locator::{RuntimeSearchConfig, locate_runtime_lib};

/// Resolve the same runtime and companions for every binary of one command.
/// Cache entries live for that command. The next invocation asks Cargo to
/// check the whole Rust dependency graph, even on a Finch cache hit.
#[derive(Default)]
pub struct NativeLibraries {
    runtime: Option<PathBuf>,
    /// By package name, summary fingerprint and the wrapper's `Cargo.toml`.
    wrappers: BTreeMap<(String, u64, String), PathBuf>,
}

impl NativeLibraries {
    /// Link options for `output` with the runtime first and one wrapper
    /// archive for each of `bindings`, in their order. The target, profile,
    /// runtime path and cache directory stay the same within one command.
    pub fn link_options(
        &mut self,
        target: SupportedTarget,
        release: bool,
        runtime_lib: Option<&Path>,
        cache_dir: &Path,
        output: &Path,
        bindings: &[ResolvedRustDep],
    ) -> Result<LinkOptions, DriverError> {
        let runtime = match &self.runtime {
            Some(path) => path,
            None => self
                .runtime
                .insert(locate_runtime_lib(&RuntimeSearchConfig::for_build(
                    target,
                    runtime_lib,
                    release,
                ))?),
        };
        let mut options = LinkOptions::new(target, output).with_runtime_lib(runtime);
        for dep in bindings {
            let archive = match self.wrappers.entry((
                dep.package_name.clone(),
                dep.binding.summary.fingerprint,
                dep.binding.shim_crate.cargo_toml.clone(),
            )) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => entry.insert(build_generated_wrapper_staticlib(
                    &dep.binding,
                    target,
                    cache_dir,
                    release,
                )?),
            };
            options.extra_libs.push(archive.clone());
        }
        Ok(options)
    }
}
