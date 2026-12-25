//! `.finch-cache/` incremental `.meta` summary cache and downstream invalidation
//! tracker (`guide/src/modules-and-workspaces.md`; compiler architecture in historical design archive `book/compiler.md#separate-compilation-and-incremental-builds`).
//!
//! Stores per-module [`finch_sema::ModuleSummary`] files alongside input source
//! fingerprints, reuses valid up-to-date dependency summaries via
//! [`ModuleSummary::to_external_module_summary`], and invalidates downstream
//! modules whenever exported public signatures, enum cases, `Send`/cycle facts,
//! associated-type bindings, callback/exit summaries, or generic/trait-default
//! templates change.

use core::fmt;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use finch_abi::SupportedTarget;
use finch_sema::ids::CallableKey;
use finch_sema::{
    ExternalModuleSummary, ImportGraph, ModuleInput, ModuleSummary, SemaConfig, Ty, TypedPackage,
    check_package_for,
};
use serde::{Deserialize, Serialize};

/// Default directory name used for incremental build and Rust shim caches.
pub const DEFAULT_CACHE_DIR_NAME: &str = ".finch-cache";

/// Recorded source & dependency inputs associated with a cached `.meta` file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedModuleInputs {
    pub package_name: String,
    pub module_name: String,
    pub target: String,
    pub source_fingerprint: u64,
    pub dependency_fingerprints: BTreeMap<String, u64>,
    pub summary_fingerprint: u64,
}

/// Specific exported interface facet that caused downstream invalidation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InvalidationReason {
    IdentityChanged,
    PublicTypeChanged(String),
    PublicFunctionChanged(String),
    PublicConstantChanged(String),
    TraitChanged(String),
    ConformanceChanged,
    GenericTemplateChanged(String),
}

impl fmt::Display for InvalidationReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IdentityChanged => f.write_str("module identity or dependencies changed"),
            Self::PublicTypeChanged(name) => {
                write!(
                    f,
                    "exported type `{name}` (fields, enum cases, or Send/cycle facts) changed"
                )
            }
            Self::PublicConstantChanged(name) => {
                write!(f, "exported constant `{name}` changed")
            }
            Self::PublicFunctionChanged(name) => write!(
                f,
                "exported function `{name}` (signature, callback summary, or exit summary) changed"
            ),
            Self::TraitChanged(name) => write!(f, "exported trait `{name}` changed"),
            Self::ConformanceChanged => f.write_str(
                "exported conformances, associated-type bindings, or witness methods changed",
            ),
            Self::GenericTemplateChanged(key) => {
                write!(f, "generic or trait-default template `{key}` changed")
            }
        }
    }
}

/// Outcome of comparing a newly emitted [`ModuleSummary`] against the previously
/// cached `.meta` summary for a module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InvalidationStatus {
    /// No prior valid `.meta` existed (clean build or corrupt/mismatched cache).
    Clean,
    /// Public interface fingerprint is identical (e.g. private function body edit
    /// with unchanged effects); downstream modules do NOT need re-checking.
    Unchanged,
    /// Public interface fingerprint changed; downstream modules MUST be re-checked.
    Invalidated { reasons: Vec<InvalidationReason> },
}

impl InvalidationStatus {
    /// Returns `true` if downstream importers must be invalidated and re-checked.
    pub fn invalidates_downstream(&self) -> bool {
        matches!(self, Self::Clean | Self::Invalidated { .. })
    }
}

/// Result of querying the `.meta` cache for a module before parsing/checking.
#[derive(Debug, Clone)]
pub enum CachedLookup {
    /// Valid up-to-date `.meta` hit matching source & dependency fingerprints.
    Hit {
        summary: ModuleSummary,
        external: ExternalModuleSummary,
    },
    /// Cache miss (stale, incompatible target/ABI, or absent); carries any prior
    /// valid summary so downstream invalidation can be computed after re-checking.
    Miss { previous: Option<ModuleSummary> },
}

/// Per-module cache update entry emitted after recording a checked package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleCacheEntryReport {
    pub package_name: String,
    pub module_name: String,
    pub fingerprint: u64,
    pub status: InvalidationStatus,
}

/// Aggregate report of `.meta` cache updates for a package check.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CacheUpdateReport {
    pub modules: Vec<ModuleCacheEntryReport>,
    pub cache_hits: usize,
}

impl CacheUpdateReport {
    /// Returns `true` if any module invalidated downstream importers.
    pub fn any_invalidated(&self) -> bool {
        self.modules
            .iter()
            .any(|m| m.status.invalidates_downstream())
    }
}

/// Errors produced while reading or writing `.finch-cache/`.
#[derive(Debug)]
pub enum CacheError {
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    Serialization {
        path: PathBuf,
        message: String,
    },
}

impl fmt::Display for CacheError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => {
                write!(f, "cache I/O error at `{}`: {source}", path.display())
            }
            Self::Serialization { path, message } => {
                write!(
                    f,
                    "cache serialization error at `{}`: {message}",
                    path.display()
                )
            }
        }
    }
}

impl std::error::Error for CacheError {}

impl CacheError {
    fn io(path: &Path) -> impl FnOnce(std::io::Error) -> Self {
        move |source| Self::Io {
            path: path.to_path_buf(),
            source,
        }
    }
}

/// Incremental `.meta` summary cache rooted at a `.finch-cache/` directory.
#[derive(Debug, Clone)]
pub struct MetaCache {
    root_dir: PathBuf,
}

impl MetaCache {
    /// Creates a [`MetaCache`] backed by `root_dir` (e.g. `<project>/.finch-cache`).
    pub fn new(root_dir: impl Into<PathBuf>) -> Self {
        Self {
            root_dir: root_dir.into(),
        }
    }

    /// Test summaries use a different key space even when source bytes match.
    pub fn for_graph(root_dir: impl Into<PathBuf>, graph: ImportGraph) -> Self {
        let root = root_dir.into();
        match graph {
            ImportGraph::Production => Self::new(root),
            ImportGraph::Tests => Self::new(root.join("tests")),
            ImportGraph::RootModuleTests => Self::new(root.join("module-tests")),
        }
    }

    /// Returns the cache root directory path.
    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    /// Returns the directory containing per-module `.meta` files.
    pub fn meta_dir(&self) -> PathBuf {
        self.root_dir.join("meta")
    }

    /// Computes the deterministic path for a module's `.meta.json` summary file.
    pub fn summary_path(&self, package_name: &str, module_name: &str) -> PathBuf {
        let stem = cache_stem(package_name, module_name);
        self.meta_dir().join(format!("{stem}.meta.json"))
    }

    /// Computes the deterministic path for a module's input-hash record.
    pub fn inputs_path(&self, package_name: &str, module_name: &str) -> PathBuf {
        let stem = cache_stem(package_name, module_name);
        self.meta_dir().join(format!("{stem}.inputs.json"))
    }

    /// Loads a previously cached [`ModuleSummary`] if present and compatible with `target`.
    pub fn load_summary(
        &self,
        package_name: &str,
        module_name: &str,
        target: SupportedTarget,
    ) -> Option<ModuleSummary> {
        let path = self.summary_path(package_name, module_name);
        let json = fs::read_to_string(&path).ok()?;
        let summary = ModuleSummary::from_json(&json).ok()?;
        if summary.identity.package_name != package_name
            || summary.identity.module_name != module_name
        {
            return None;
        }
        summary.verify_compatibility(target).ok()?;
        Some(summary)
    }

    /// Checks whether a module's cached `.meta` summary is completely up to date
    /// for the given `source_fingerprint` and upstream `dependency_fingerprints`.
    pub fn lookup_module(
        &self,
        package_name: &str,
        module_name: &str,
        target: SupportedTarget,
        source_fingerprint: u64,
        dependency_fingerprints: &BTreeMap<String, u64>,
    ) -> CachedLookup {
        let previous = self.load_summary(package_name, module_name, target);
        let Some(summary) = previous else {
            return CachedLookup::Miss { previous: None };
        };

        let inputs_path = self.inputs_path(package_name, module_name);
        let Ok(inputs_json) = fs::read_to_string(&inputs_path) else {
            return CachedLookup::Miss {
                previous: Some(summary),
            };
        };
        let Ok(inputs) = serde_json::from_str::<CachedModuleInputs>(&inputs_json) else {
            return CachedLookup::Miss {
                previous: Some(summary),
            };
        };

        if inputs.package_name == package_name
            && inputs.module_name == module_name
            && inputs.target == target.canonical_triple()
            && inputs.source_fingerprint == source_fingerprint
            && inputs.dependency_fingerprints == *dependency_fingerprints
            && inputs.summary_fingerprint == summary.identity.fingerprint
        {
            let external = summary.to_external_module_summary();
            CachedLookup::Hit { summary, external }
        } else {
            CachedLookup::Miss {
                previous: Some(summary),
            }
        }
    }

    /// Persists a freshly emitted [`ModuleSummary`] and its input fingerprints,
    /// returning the [`InvalidationStatus`] relative to any previous cached `.meta`.
    pub fn store_summary(
        &self,
        summary: &ModuleSummary,
        target: SupportedTarget,
        source_fingerprint: u64,
    ) -> Result<InvalidationStatus, CacheError> {
        let meta_dir = self.meta_dir();
        fs::create_dir_all(&meta_dir).map_err(CacheError::io(&meta_dir))?;

        let previous = self.load_summary(
            &summary.identity.package_name,
            &summary.identity.module_name,
            target,
        );
        let status = match &previous {
            Some(prev) => classify_invalidation(prev, summary),
            None => InvalidationStatus::Clean,
        };

        let summary_path = self.summary_path(
            &summary.identity.package_name,
            &summary.identity.module_name,
        );
        let summary_json = summary.to_json().map_err(|err| CacheError::Serialization {
            path: summary_path.clone(),
            message: err.to_string(),
        })?;
        write_cache_file_atomic(&summary_path, summary_json.as_bytes())?;

        let inputs_path = self.inputs_path(
            &summary.identity.package_name,
            &summary.identity.module_name,
        );
        let inputs = CachedModuleInputs {
            package_name: summary.identity.package_name.clone(),
            module_name: summary.identity.module_name.clone(),
            target: target.canonical_triple().to_string(),
            source_fingerprint,
            dependency_fingerprints: summary.identity.dependency_fingerprints.clone(),
            summary_fingerprint: summary.identity.fingerprint,
        };
        let inputs_json =
            serde_json::to_string_pretty(&inputs).map_err(|err| CacheError::Serialization {
                path: inputs_path.clone(),
                message: err.to_string(),
            })?;
        write_cache_file_atomic(&inputs_path, inputs_json.as_bytes())?;

        Ok(status)
    }

    /// Records `.meta` summaries for every checked module listed in `module_inputs`,
    /// computing source fingerprints and tracking downstream invalidation.
    pub fn record_typed_package(
        &self,
        typed_pkg: &TypedPackage,
        module_inputs: &[ModuleInput],
        dependency_fingerprints: &BTreeMap<String, u64>,
        target: SupportedTarget,
    ) -> Result<CacheUpdateReport, CacheError> {
        let mut source_hashes: BTreeMap<String, (u64, Option<&str>)> = BTreeMap::new();
        for m in module_inputs {
            source_hashes.insert(
                m.name.clone(),
                (fingerprint_module_input(m), m.package_name.as_deref()),
            );
        }

        let mut report = CacheUpdateReport::default();
        for (&mid, hmod) in &typed_pkg.modules {
            let Some(&(src_fp, override_pkg)) = source_hashes.get(&hmod.name) else {
                continue;
            };
            let Some(mut summary) = ModuleSummary::from_typed_package(
                typed_pkg,
                mid,
                target,
                dependency_fingerprints.clone(),
            ) else {
                continue;
            };
            if let Some(pkg_name) = override_pkg
                && summary.identity.package_name != pkg_name
            {
                summary.identity.package_name = pkg_name.to_string();
                summary.identity.fingerprint = summary.recompute_fingerprint();
            }
            let status = self.store_summary(&summary, target, src_fp)?;
            report.modules.push(ModuleCacheEntryReport {
                package_name: summary.identity.package_name.clone(),
                module_name: summary.identity.module_name.clone(),
                fingerprint: summary.identity.fingerprint,
                status,
            });
        }
        Ok(report)
    }

    /// Loads a cached [`ModuleSummary`] + [`ExternalModuleSummary`] for a single-module
    /// local Finch dependency if its source and upstream fingerprints are unchanged;
    /// otherwise type-checks the dependency, stores its new `.meta` atomically, and returns
    /// `(ModuleSummary, ExternalModuleSummary, cache_hit, invalidation_status)`.
    pub fn load_or_check_dependency_summary(
        &self,
        package_name: &str,
        module_input: &ModuleInput,
        upstream_externals: Vec<ExternalModuleSummary>,
        dependency_fingerprints: &BTreeMap<String, u64>,
        target: SupportedTarget,
    ) -> Result<
        (
            ModuleSummary,
            ExternalModuleSummary,
            bool,
            InvalidationStatus,
        ),
        DependencyCheckError,
    > {
        let src_fp = fingerprint_module_input(module_input);
        if let CachedLookup::Hit { summary, external } = self.lookup_module(
            package_name,
            &module_input.name,
            target,
            src_fp,
            dependency_fingerprints,
        ) {
            return Ok((summary, external, true, InvalidationStatus::Unchanged));
        }

        let pkg_input = finch_sema::PackageInput {
            package_name: package_name.to_string(),
            root_module_name: module_input.name.clone(),
            modules: vec![module_input.clone()],
            external_modules: upstream_externals,
            packed_modules: Vec::new(),
        };
        let sema_out =
            check_package_for(&pkg_input, SemaConfig { target }, ImportGraph::Production);
        if !sema_out.is_ok() {
            return Err(DependencyCheckError::Diagnostics {
                source_map: sema_out.source_map,
                diagnostics: sema_out.diagnostics,
            });
        }

        let summary = ModuleSummary::from_typed_package(
            &sema_out.package,
            sema_out.package.root_module,
            target,
            dependency_fingerprints.clone(),
        )
        .ok_or_else(|| DependencyCheckError::MissingSummary {
            module_name: module_input.name.clone(),
        })?;

        let status = self
            .store_summary(&summary, target, src_fp)
            .map_err(DependencyCheckError::Cache)?;
        let external = summary.to_external_module_summary();
        Ok((summary, external, false, status))
    }

    /// Loads a cached [`ExternalModuleSummary`] for a single-module local Finch
    /// dependency if its source and upstream fingerprints are unchanged; otherwise
    /// type-checks the dependency, stores its new `.meta`, and returns
    /// `(ExternalModuleSummary, summary_fingerprint, cache_hit, invalidation_status)`.
    pub fn load_or_check_dependency_module(
        &self,
        package_name: &str,
        module_input: &ModuleInput,
        upstream_externals: Vec<ExternalModuleSummary>,
        dependency_fingerprints: &BTreeMap<String, u64>,
        target: SupportedTarget,
    ) -> Result<(ExternalModuleSummary, u64, bool, InvalidationStatus), DependencyCheckError> {
        let (summary, external, hit, status) = self.load_or_check_dependency_summary(
            package_name,
            module_input,
            upstream_externals,
            dependency_fingerprints,
            target,
        )?;
        Ok((external, summary.identity.fingerprint, hit, status))
    }
}

/// Error returned by [`MetaCache::load_or_check_dependency_module`].
#[derive(Debug)]
pub enum DependencyCheckError {
    Diagnostics {
        source_map: finch_diagnostics::SourceMap,
        diagnostics: finch_diagnostics::DiagnosticBag,
    },
    MissingSummary {
        module_name: String,
    },
    Cache(CacheError),
}

/// Compares `previous` and `current` `.meta` summaries and classifies whether
/// and why downstream modules must be invalidated.
pub fn classify_invalidation(
    previous: &ModuleSummary,
    current: &ModuleSummary,
) -> InvalidationStatus {
    if !current.invalidates_downstream(previous) {
        return InvalidationStatus::Unchanged;
    }

    let mut reasons = Vec::new();

    if previous.identity.format_version != current.identity.format_version
        || previous.identity.compiler_version != current.identity.compiler_version
        || previous.identity.abi_version != current.identity.abi_version
        || previous.identity.target != current.identity.target
        || previous.identity.dependency_fingerprints != current.identity.dependency_fingerprints
        || previous.identity.consulted_prelude_names != current.identity.consulted_prelude_names
    {
        reasons.push(InvalidationReason::IdentityChanged);
    }

    // Fields, defaults, enum cases, synthesized init/copy, Send/cycle facts.
    let types = changed(&previous.types, &current.types, |t| &t.name);
    reasons.extend(types.map(|name| InvalidationReason::PublicTypeChanged(name.clone())));
    let traits = changed(&previous.traits, &current.traits, |t| &t.name);
    reasons.extend(traits.map(|name| InvalidationReason::TraitChanged(name.clone())));

    let callable = |owner: &Option<String>, key: &CallableKey| match owner {
        Some(owner) => format!("{owner}.{key}"),
        None => key.to_string(),
    };
    // Signatures, labels, callback summaries, exit summaries.
    let functions = changed(&previous.functions, &current.functions, |f| {
        (&f.owner_type, &f.callable_key)
    });
    reasons.extend(
        functions
            .map(|(owner, key)| InvalidationReason::PublicFunctionChanged(callable(owner, key))),
    );

    let constants = changed(&previous.constants, &current.constants, |c| {
        (&c.owner_type, &c.name)
    });
    reasons.extend(constants.map(|(owner, name)| {
        InvalidationReason::PublicConstantChanged(match owner {
            Some(owner) => format!("{owner}.{name}"),
            None => name.clone(),
        })
    }));

    // Associated-type bindings, witness methods, synthesized flags.
    if previous.conformances != current.conformances {
        reasons.push(InvalidationReason::ConformanceChanged);
    }

    // Generic and trait-default body templates.
    let templates = changed(&previous.templates, &current.templates, |t| {
        (&t.owner_type, &t.callable_key, t.is_trait_default)
    });
    reasons.extend(
        templates.map(|(owner, key, _)| {
            InvalidationReason::GenericTemplateChanged(callable(owner, key))
        }),
    );

    InvalidationStatus::Invalidated { reasons }
}

/// Keys of the entries that are new or different, then of those that are gone.
fn changed<'a, T: PartialEq, K: Ord + 'a>(
    previous: &'a [T],
    current: &'a [T],
    key: impl Fn(&'a T) -> K,
) -> impl Iterator<Item = K> {
    let index = |entries: &'a [T]| -> BTreeMap<K, &'a T> {
        entries.iter().map(|entry| (key(entry), entry)).collect()
    };
    let (mut old, new) = (index(previous), index(current));
    let mut keys = Vec::new();
    for (name, entry) in new {
        if old.remove(&name) != Some(entry) {
            keys.push(name);
        }
    }
    keys.into_iter().chain(old.into_keys())
}

/// Computes a deterministic 64-bit FNV-1a fingerprint over all files in `module_input`.
pub fn fingerprint_module_input(module_input: &ModuleInput) -> u64 {
    let mut files: Vec<(&str, &str)> = module_input
        .files
        .iter()
        .map(|(name, src)| (name.as_str(), src.as_str()))
        .collect();
    files.sort_unstable_by_key(|(name, _)| *name);

    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    fnv1a_update(&mut hash, module_input.name.as_bytes());
    fnv1a_update(&mut hash, &[0xff]);
    for (name, src) in files {
        fnv1a_update(&mut hash, name.as_bytes());
        fnv1a_update(&mut hash, &[0]);
        fnv1a_update(&mut hash, src.as_bytes());
        fnv1a_update(&mut hash, &[0xff]);
    }
    hash
}

fn fnv1a_update(hash: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *hash ^= u64::from(b);
        *hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
}

/// Atomically writes `contents` to `path` via a unique temporary sibling file
/// and `fs::rename`, preventing concurrent compiler runs from observing partial
/// or truncated `.meta.json` / `.inputs.json` files.
fn write_cache_file_atomic(path: &Path, contents: &[u8]) -> Result<(), CacheError> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(CacheError::io(parent))?;

    let tmp_path = parent.join(crate::driver::unique_name(".finch-meta-tmp"));
    fs::write(&tmp_path, contents).map_err(CacheError::io(&tmp_path))?;
    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(CacheError::Io {
            path: path.to_path_buf(),
            source: err,
        });
    }
    Ok(())
}

/// Returns `true` when `summary.to_external_module_summary()` preserves 100% of
/// the module's exported semantic surface for `finchc check` without requiring
/// HIR body templates, struct/enum layout tables, or trait conformances.
pub fn summary_supports_external_import(summary: &ModuleSummary) -> bool {
    summary.types.is_empty()
        && summary.traits.is_empty()
        && summary.conformances.is_empty()
        && summary.templates.is_empty()
        && summary.functions.iter().all(|f| {
            f.owner_type.is_none()
                && f.generics.is_empty()
                && f.where_predicates.is_empty()
                && f.params
                    .iter()
                    .all(|p| !p.has_default && !p.is_variadic && ty_has_no_nominal_defs(&p.ty))
                && ty_has_no_nominal_defs(&f.ret_ty)
        })
}

fn ty_has_no_nominal_defs(ty: &Ty) -> bool {
    match ty {
        Ty::Void | Ty::Never | Ty::Bool | Ty::Int(_) | Ty::Float64 | Ty::String => true,
        Ty::Array(inner) | Ty::Set(inner) | Ty::Optional(inner) => ty_has_no_nominal_defs(inner),
        Ty::Dict(k, v) => ty_has_no_nominal_defs(k) && ty_has_no_nominal_defs(v),
        Ty::Result { ok, err } => ty_has_no_nominal_defs(ok) && ty_has_no_nominal_defs(err),
        Ty::Tuple(fields) => fields.iter().all(|f| ty_has_no_nominal_defs(&f.ty)),
        Ty::Fn { params, ret, .. } => {
            params.iter().all(ty_has_no_nominal_defs) && ty_has_no_nominal_defs(ret)
        }
        _ => false,
    }
}

fn cache_stem(package_name: &str, module_name: &str) -> String {
    // Reserve '~' for the boundary. Escape uppercase bytes too so names
    // remain distinct on case-insensitive filesystems.
    use core::fmt::Write;
    fn append(stem: &mut String, name: &str) {
        for byte in name.bytes() {
            match byte {
                b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-' | b'.' => stem.push(char::from(byte)),
                _ => {
                    let _ = write!(stem, "%{byte:02x}");
                }
            }
        }
    }
    let mut stem = String::with_capacity(package_name.len() + module_name.len() + 1);
    append(&mut stem, package_name);
    stem.push('~');
    append(&mut stem, module_name);
    // Escaping can push an otherwise valid name beyond the filesystem's
    // component limit. Lookup still verifies the full identity in both files.
    if stem.len() + ".inputs.json".len() > 255 {
        let mut hash = 0xcbf2_9ce4_8422_2325;
        fnv1a_update(&mut hash, stem.as_bytes());
        return format!("long-{hash:016x}");
    }
    stem
}

#[cfg(test)]
mod tests {
    use super::*;
    use finch_sema::{PackageInput, check_source};
    use tempfile::TempDir;

    fn make_mod(name: &str, src: &str) -> ModuleInput {
        ModuleInput {
            name: name.to_string(),
            package_name: Some(name.to_string()),
            files: vec![(format!("{name}.finch"), src.to_string())],
        }
    }

    #[test]
    fn cache_names_separate_packages_paths_and_case() {
        for ((a, b), (c, d)) in [
            (("a__b", "c"), ("a", "b__c")),
            (("a~b", "c"), ("a", "b~c")),
            (("a", "b.c"), ("a", "b_c")),
            (("a", "B"), ("a", "b")),
            (("a", "B"), ("a", "%42")),
        ] {
            assert!(!cache_stem(a, b).eq_ignore_ascii_case(&cache_stem(c, d)));
        }
        assert!(!cache_stem("../pkg", "/mod").contains('/'));
        let long = "A".repeat(200);
        assert!(cache_stem("lib", &long).len() + ".inputs.json".len() <= 255);
        assert_ne!(cache_stem("lib", &long), cache_stem(&long, "lib"));
    }

    #[test]
    fn mismatched_identity_in_either_cache_file_is_a_miss() {
        let tmp = TempDir::new().expect("tempdir");
        let cache = MetaCache::new(tmp.path());
        let target = SupportedTarget::MacOsArm64;
        let deps = BTreeMap::new();
        let module = make_mod("lib", "pub func value() -> Int { 42 }");
        cache
            .load_or_check_dependency_module("lib", &module, Vec::new(), &deps, target)
            .expect("check dependency");
        let summary = cache.summary_path("lib", "lib");
        fs::copy(&summary, cache.summary_path("other", "lib")).expect("misplaced summary");
        assert!(cache.load_summary("other", "lib", target).is_none());
        let path = cache.inputs_path("lib", "lib");
        let mut inputs: CachedModuleInputs =
            serde_json::from_slice(&fs::read(&path).expect("read inputs")).expect("stored inputs");
        inputs.module_name = "other".to_string();
        fs::write(&path, serde_json::to_vec(&inputs).expect("encode inputs"))
            .expect("replace inputs");
        assert!(matches!(
            cache.lookup_module(
                "lib",
                "lib",
                target,
                fingerprint_module_input(&module),
                &deps
            ),
            CachedLookup::Miss { previous: Some(_) }
        ));
    }

    #[test]
    fn production_and_test_graphs_do_not_reuse_each_others_cache_entries() {
        let tmp = TempDir::new().expect("tempdir");
        let target = SupportedTarget::MacOsArm64;
        let deps = BTreeMap::new();
        let production = MetaCache::for_graph(tmp.path(), ImportGraph::Production);
        let tests = MetaCache::for_graph(tmp.path(), ImportGraph::Tests);
        let module = make_mod(
            "lib",
            "@Test import unavailable\n@Test func privateTest() { unavailable.check() }\npub func value() -> Int { 42 }",
        );
        let load = |cache: &MetaCache| {
            cache
                .load_or_check_dependency_module("lib", &module, Vec::new(), &deps, target)
                .expect("check dependency")
                .2
        };
        assert!(!load(&production));
        assert!(load(&production));
        assert!(!load(&tests));
        assert!(load(&tests));
        assert!(load(&production));
    }

    #[test]
    fn reuses_cache_on_unchanged_source_and_skips_invalidation_on_private_body_edit() {
        let tmp = TempDir::new().expect("tempdir");
        let cache = MetaCache::new(tmp.path().join(".finch-cache"));
        let target = SupportedTarget::MacOsArm64;
        let deps = BTreeMap::new();

        let v1_src = r#"
pub struct Point {
    pub let x: Int
    pub let y: Int
}

func helper(_ a: Int) -> Int {
    return a + 1
}

pub func compute(_ p: Point) -> Int {
    return helper(p.x + p.y)
}
"#;
        let m1 = make_mod("geom", v1_src);

        // 1. Clean build -> cache miss, status Clean.
        let (ext1, fp1, hit1, status1) = cache
            .load_or_check_dependency_module("geom", &m1, vec![], &deps, target)
            .expect("v1 check");
        assert!(!hit1);
        assert_eq!(status1, InvalidationStatus::Clean);
        assert_eq!(ext1.module_name, "geom");

        // 2. Warm build with no edits -> cache hit!
        let (ext2, fp2, hit2, status2) = cache
            .load_or_check_dependency_module("geom", &m1, vec![], &deps, target)
            .expect("v1 warm hit");
        assert!(hit2);
        assert_eq!(fp1, fp2);
        assert_eq!(ext1, ext2);
        assert_eq!(status2, InvalidationStatus::Unchanged);

        // 3. Edit private body without changing public interface or effects -> re-checked,
        //    but downstream is NOT invalidated!
        let v2_src = r#"
pub struct Point {
    pub let x: Int
    pub let y: Int
}

func helper(_ a: Int) -> Int {
    let doubled = a + a
    return doubled
}

pub func compute(_ p: Point) -> Int {
    return helper(p.x + p.y)
}
"#;
        let m2 = make_mod("geom", v2_src);
        let (_, fp3, hit3, status3) = cache
            .load_or_check_dependency_module("geom", &m2, vec![], &deps, target)
            .expect("v2 check");
        assert!(!hit3, "source changed so module itself is re-checked");
        assert_eq!(fp1, fp3, "summary fingerprint must stay identical");
        assert_eq!(status3, InvalidationStatus::Unchanged);
        assert!(!status3.invalidates_downstream());
    }

    #[test]
    fn invalidates_downstream_on_signature_enum_exit_callback_assoc_and_template_changes() {
        let tmp = TempDir::new().expect("tempdir");
        let cache = MetaCache::new(tmp.path().join(".finch-cache"));
        let target = SupportedTarget::MacOsArm64;
        let deps = BTreeMap::new();

        // Base module
        let base_src = r#"
pub enum Status {
    case ok
    case pending
}

pub struct Boxed {
    pub let value: Int
}

func privateStep(_ n: Int) -> Int {
    return n + 1
}

pub func run(_ b: Boxed) -> Int {
    return privateStep(b.value)
}

pub func apply(_ n: Int, _ f: (Int) -> Int) -> Int {
    return f(n)
}

pub func identity<T>(_ value: T) -> T {
    return value
}
"#;
        let (_, _, _, s0) = cache
            .load_or_check_dependency_module("m", &make_mod("m", base_src), vec![], &deps, target)
            .expect("base check");
        assert_eq!(s0, InvalidationStatus::Clean);

        // A. Enum gains a case -> PublicTypeChanged("Status")
        let enum_added = base_src.replace("case pending", "case pending\n    case failed");
        let (_, _, _, s_enum) = cache
            .load_or_check_dependency_module(
                "m",
                &make_mod("m", &enum_added),
                vec![],
                &deps,
                target,
            )
            .expect("enum check");
        assert!(s_enum.invalidates_downstream());
        assert!(
            matches!(&s_enum, InvalidationStatus::Invalidated { reasons } if reasons.contains(&InvalidationReason::PublicTypeChanged("Status".to_string()))),
            "expected PublicTypeChanged(Status), got {s_enum:?}"
        );

        // Restore baseline
        let _ = cache
            .load_or_check_dependency_module("m", &make_mod("m", base_src), vec![], &deps, target)
            .unwrap();

        // A constant changes its value, but not its type.
        let with_constant = |value: i32| {
            format!(
                "{base_src}\npub let limit = {value}\nimpl Boxed {{ pub static let most = {value} }}\n"
            )
        };
        for (value, expected) in [(1, 2), (1, 0), (2, 2)] {
            let source = with_constant(value);
            let (_, _, _, status) = cache
                .load_or_check_dependency_module(
                    "m",
                    &make_mod("m", &source),
                    vec![],
                    &deps,
                    target,
                )
                .expect("constant check");
            let reasons = match status {
                InvalidationStatus::Invalidated { reasons } => reasons,
                _ => Vec::new(),
            };
            let changed = |name: &str| {
                reasons.contains(&InvalidationReason::PublicConstantChanged(name.into()))
            };
            let count = usize::from(changed("limit")) + usize::from(changed("Boxed.most"));
            assert_eq!(count, expected, "{reasons:?}");
        }

        // B. Private helper starts parking (`print`) -> changes `run`'s ExitEffectSummary -> PublicFunctionChanged!
        let exit_changed = base_src.replace(
            "func privateStep(_ n: Int) -> Int {\n    return n + 1\n}",
            "func privateStep(_ n: Int) -> Int {\n    print(n)\n    return n + 1\n}",
        );
        let (_, _, _, s_exit) = cache
            .load_or_check_dependency_module(
                "m",
                &make_mod("m", &exit_changed),
                vec![],
                &deps,
                target,
            )
            .expect("exit check");
        assert!(s_exit.invalidates_downstream());
        assert!(
            matches!(&s_exit, InvalidationStatus::Invalidated { reasons } if reasons.iter().any(|r| matches!(r, InvalidationReason::PublicFunctionChanged(n) if n.contains("run")))),
            "expected PublicFunctionChanged(run), got {s_exit:?}"
        );

        // Restore baseline
        let _ = cache
            .load_or_check_dependency_module("m", &make_mod("m", base_src), vec![], &deps, target)
            .unwrap();

        // C. Callback helper invokes `f` twice instead of once -> changes ParamSummary -> PublicFunctionChanged!
        let cb_changed = base_src.replace("return f(n)", "let a = f(n)\n    return f(a)");
        let (_, _, _, s_cb) = cache
            .load_or_check_dependency_module(
                "m",
                &make_mod("m", &cb_changed),
                vec![],
                &deps,
                target,
            )
            .expect("callback check");
        assert!(s_cb.invalidates_downstream());
        assert!(
            matches!(&s_cb, InvalidationStatus::Invalidated { reasons } if reasons.iter().any(|r| matches!(r, InvalidationReason::PublicFunctionChanged(n) if n.contains("apply")))),
            "expected PublicFunctionChanged(apply), got {s_cb:?}"
        );

        // Restore baseline
        let _ = cache
            .load_or_check_dependency_module("m", &make_mod("m", base_src), vec![], &deps, target)
            .unwrap();

        // D. Generic template body changes -> GenericTemplateChanged!
        let tpl_changed = base_src.replace(
            "pub func identity<T>(_ value: T) -> T {\n    return value\n}",
            "pub func identity<T>(_ value: T) -> T {\n    let copy = value\n    return copy\n}",
        );
        let (_, _, _, s_tpl) = cache
            .load_or_check_dependency_module(
                "m",
                &make_mod("m", &tpl_changed),
                vec![],
                &deps,
                target,
            )
            .expect("template check");
        assert!(s_tpl.invalidates_downstream());
        assert!(
            matches!(&s_tpl, InvalidationStatus::Invalidated { reasons } if reasons.iter().any(|r| matches!(r, InvalidationReason::GenericTemplateChanged(n) if n.contains("identity")))),
            "expected GenericTemplateChanged(identity), got {s_tpl:?}"
        );
    }

    #[test]
    fn invalidates_on_send_cycle_facts_and_associated_type_binding_changes() {
        let tmp = TempDir::new().expect("tempdir");
        let cache = MetaCache::new(tmp.path().join(".finch-cache"));
        let target = SupportedTarget::MacOsArm64;
        let deps = BTreeMap::new();

        // Send/cycle facts change: acyclic struct gains a class field (becomes non-Send).
        let send_v1 = r#"
pub class Node {
    pub var next: Node? = nil
}

pub struct Packet {
    pub let id: Int
}
"#;
        let send_v2 = r#"
pub class Node {
    pub var next: Node? = nil
}

pub struct Packet {
    pub let id: Int
    let owner: Node
}
"#;
        let _ = cache
            .load_or_check_dependency_module(
                "net",
                &make_mod("net", send_v1),
                vec![],
                &deps,
                target,
            )
            .expect("send v1");
        let (_, _, _, s_send) = cache
            .load_or_check_dependency_module(
                "net",
                &make_mod("net", send_v2),
                vec![],
                &deps,
                target,
            )
            .expect("send v2");
        assert!(s_send.invalidates_downstream());
        assert!(
            matches!(&s_send, InvalidationStatus::Invalidated { reasons } if reasons.contains(&InvalidationReason::PublicTypeChanged("Packet".to_string()))),
            "expected PublicTypeChanged(Packet), got {s_send:?}"
        );

        // Associated-type binding change (`ScoreCursor.Item`: Int -> String).
        let assoc_v1 = r#"
pub trait Feed {
    associatedtype Item
    func peek() -> Item?
}

pub struct NumFeed {}

impl Feed for NumFeed {
    func peek() -> Int? {
        return .some(1)
    }
}
"#;
        let assoc_v2 = r#"
pub trait Feed {
    associatedtype Item
    func peek() -> Item?
}

pub struct NumFeed {}

impl Feed for NumFeed {
    func peek() -> String? {
        return .some("one")
    }
}
"#;
        let _ = cache
            .load_or_check_dependency_module(
                "feed",
                &make_mod("feed", assoc_v1),
                vec![],
                &deps,
                target,
            )
            .expect("assoc v1");
        let (_, _, _, s_assoc) = cache
            .load_or_check_dependency_module(
                "feed",
                &make_mod("feed", assoc_v2),
                vec![],
                &deps,
                target,
            )
            .expect("assoc v2");
        assert!(s_assoc.invalidates_downstream());
        assert!(
            matches!(&s_assoc, InvalidationStatus::Invalidated { reasons } if reasons.contains(&InvalidationReason::ConformanceChanged)),
            "expected ConformanceChanged, got {s_assoc:?}"
        );
    }

    #[test]
    fn target_mismatch_and_corrupted_meta_force_clean_rebuild() {
        let tmp = TempDir::new().expect("tempdir");
        let cache = MetaCache::new(tmp.path().join(".finch-cache"));
        let deps = BTreeMap::new();
        let m = make_mod("util", "pub func one() -> Int { 1 }\n");

        let _ = cache
            .load_or_check_dependency_module("util", &m, vec![], &deps, SupportedTarget::MacOsArm64)
            .unwrap();

        // Different target must miss cache!
        assert!(matches!(
            cache.lookup_module(
                "util",
                "util",
                SupportedTarget::LinuxArm64,
                fingerprint_module_input(&m),
                &deps
            ),
            CachedLookup::Miss { previous: None }
        ));

        // Corrupt the stored `.meta.json` fingerprint -> must be rejected cleanly and rebuilt.
        let path = cache.summary_path("util", "util");
        let raw = fs::read_to_string(&path).unwrap();
        let tampered = raw.replace("\"one\"", "\"two\"");
        fs::write(&path, tampered).unwrap();

        assert!(
            cache
                .load_summary("util", "util", SupportedTarget::MacOsArm64)
                .is_none(),
            "tampered .meta must fail integrity fingerprint verification"
        );

        let (_, _, hit, status) = cache
            .load_or_check_dependency_module("util", &m, vec![], &deps, SupportedTarget::MacOsArm64)
            .expect("corrupted cache should rebuild cleanly");
        assert!(!hit);
        assert_eq!(status, InvalidationStatus::Clean);
    }

    #[test]
    fn separate_compilation_downstream_uses_cached_meta_external_summary() {
        let tmp = TempDir::new().expect("tempdir");
        let cache = MetaCache::new(tmp.path().join(".finch-cache"));
        let target = SupportedTarget::MacOsArm64;
        let deps = BTreeMap::new();

        let lib_src = "pub func double(_ x: Int) -> Int { return x + x }\n";
        let (ext, _, _, _) = cache
            .load_or_check_dependency_module(
                "mathlib",
                &make_mod("mathlib", lib_src),
                vec![],
                &deps,
                target,
            )
            .expect("compile mathlib");

        let client_pkg = PackageInput {
            package_name: "client".to_string(),
            root_module_name: "main".to_string(),
            modules: vec![ModuleInput {
                name: "main".to_string(),
                package_name: None,
                files: vec![(
                    "main.finch".to_string(),
                    "import mathlib\nfunc main() { print(mathlib.double(21)) }\n".to_string(),
                )],
            }],
            external_modules: vec![ext],
            packed_modules: Vec::new(),
        };
        let out = finch_sema::check_package(&client_pkg, SemaConfig { target });
        assert!(
            out.is_ok(),
            "client importing cached `.meta` summary should pass: {:#?}",
            out.diagnostics.diagnostics()
        );

        // Sanity check `record_typed_package`.
        let simple = check_source("simple.finch", "func main() { print(42) }\n");
        let report = cache
            .record_typed_package(
                &simple.package,
                &[ModuleInput {
                    name: "main".to_string(),
                    package_name: None,
                    files: vec![(
                        "simple.finch".to_string(),
                        "func main() { print(42) }\n".to_string(),
                    )],
                }],
                &deps,
                target,
            )
            .expect("record typed package");
        assert_eq!(report.modules.len(), 1);
        assert_eq!(report.modules[0].status, InvalidationStatus::Clean);
    }

    #[test]
    fn downstream_cache_hit_survives_upstream_private_edit_and_misses_on_public_change() {
        let tmp = TempDir::new().expect("tempdir");
        let cache = MetaCache::new(tmp.path().join(".finch-cache"));
        let target = SupportedTarget::MacOsArm64;
        let no_deps = BTreeMap::new();

        let dep_v1 = make_mod(
            "dep",
            "func secret(_ n: Int) -> Int { return n + 1 }\npub func compute(_ n: Int) -> Int { return secret(n) }\n",
        );
        let app_mod = make_mod(
            "app",
            "import dep\npub func run() -> Int { return dep.compute(41) }\n",
        );

        // 1. Clean build of `dep` then `app`.
        let (dep_ext1, dep_fp1, _, _) = cache
            .load_or_check_dependency_module("dep", &dep_v1, vec![], &no_deps, target)
            .expect("dep v1");
        let mut app_deps1 = BTreeMap::new();
        app_deps1.insert("dep".to_string(), dep_fp1);
        let (_, _, app_hit1, _) = cache
            .load_or_check_dependency_module("app", &app_mod, vec![dep_ext1], &app_deps1, target)
            .expect("app v1");
        assert!(!app_hit1);

        // 2. Private edit in `dep`: `dep` re-checks, fingerprint stays equal -> `app` is a CACHE HIT!
        let dep_v2 = make_mod(
            "dep",
            "func secret(_ n: Int) -> Int { let tmp = n + 1\n return tmp }\npub func compute(_ n: Int) -> Int { return secret(n) }\n",
        );
        let (dep_ext2, dep_fp2, dep_hit2, dep_status2) = cache
            .load_or_check_dependency_module("dep", &dep_v2, vec![], &no_deps, target)
            .expect("dep v2");
        assert!(!dep_hit2);
        assert_eq!(dep_status2, InvalidationStatus::Unchanged);
        assert_eq!(dep_fp1, dep_fp2);

        let mut app_deps2 = BTreeMap::new();
        app_deps2.insert("dep".to_string(), dep_fp2);
        let (_, _, app_hit2, _) = cache
            .load_or_check_dependency_module("app", &app_mod, vec![dep_ext2], &app_deps2, target)
            .expect("app v2 hit");
        assert!(
            app_hit2,
            "downstream app should hit cache when upstream private body changed"
        );

        // 3. Public signature change in `dep`: `dep` fingerprint changes -> `app` MUST cache-miss!
        let dep_v3 = make_mod(
            "dep",
            "pub func compute(value n: Int) -> Int { return n + 1 }\n",
        );
        let (_, dep_fp3, _, dep_status3) = cache
            .load_or_check_dependency_module("dep", &dep_v3, vec![], &no_deps, target)
            .expect("dep v3");
        assert!(dep_status3.invalidates_downstream());
        assert_ne!(dep_fp1, dep_fp3);

        let mut app_deps3 = BTreeMap::new();
        app_deps3.insert("dep".to_string(), dep_fp3);
        assert!(
            matches!(
                cache.lookup_module(
                    "app",
                    "app",
                    target,
                    fingerprint_module_input(&app_mod),
                    &app_deps3
                ),
                CachedLookup::Miss { previous: Some(_) }
            ),
            "downstream app must miss cache after upstream public label change"
        );
    }

    #[test]
    fn atomic_store_leaves_no_temp_files_and_classifies_lossless_external_imports() {
        let tmp = TempDir::new().expect("tempdir");
        let cache = MetaCache::new(tmp.path().join(".finch-cache"));
        let target = SupportedTarget::MacOsArm64;
        let deps = BTreeMap::new();

        let fn_only = make_mod(
            "math",
            "pub func clamp(_ v: Int, min lo: Int, max hi: Int) -> Int {\n    if v < lo { return lo }\n    if v > hi { return hi }\n    return v\n}\n",
        );
        let (sum_fn, _, hit, _) = cache
            .load_or_check_dependency_summary("math", &fn_only, vec![], &deps, target)
            .expect("fn_only summary");
        assert!(!hit);
        assert!(summary_supports_external_import(&sum_fn));

        let with_struct = make_mod(
            "geom",
            "pub struct Point { pub let x: Int }\npub func id<T>(_ v: T) -> T { return v }\n",
        );
        let (sum_struct, _, _, _) = cache
            .load_or_check_dependency_summary("geom", &with_struct, vec![], &deps, target)
            .expect("with_struct summary");
        assert!(!summary_supports_external_import(&sum_struct));

        // Overwrite existing entry and confirm zero `.finch-meta-tmp*` files remain.
        let (_, _, hit2, _) = cache
            .load_or_check_dependency_summary("math", &fn_only, vec![], &deps, target)
            .expect("warm hit");
        assert!(hit2);
        for entry in fs::read_dir(cache.meta_dir()).expect("read meta_dir") {
            let name = entry.expect("dir entry").file_name();
            let name_str = name.to_string_lossy();
            assert!(
                !name_str.contains(".finch-meta-tmp"),
                "unexpected leftover temp file `{name_str}`"
            );
        }
    }
}
