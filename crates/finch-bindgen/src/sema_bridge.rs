//! Bridge between `finch-bindgen` (`BindingPackageSummary`, `shim_gen`) and
//! `finch-sema` (`ExternalModuleSummary`), plus cached `cargo build` wrapper
//! staticlib compilation (`guide/src/json-and-rust-interop.md#importing-rust-crates-via-finchtoml`, historical design archive: `book/plan.md`).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

use finch_abi::{ABI_VERSION, SupportedTarget};
use finch_sema::{
    DefId, ExternalFuncSummary, ExternalModuleSummary, ExternalParamSummary, ExternalTypeSummary,
    ExternalUnselectedHint, IntKind, Ty, TypeFacts,
};

use crate::error::BindgenError;
use crate::inventory::FinchType;
use crate::manifest::RustPackageConfig;
use crate::shim_gen::ShimGenOptions;
use crate::summary::{BindingPackageSummary, ExecutionMode, ParamOwnership};
use crate::{GeneratedPackageBinding, generate_package_binding_from_dir};

/// Converts a [`BindingPackageSummary`] produced by `finch-bindgen` into a
/// [`finch_sema::ExternalModuleSummary`] ready for direct registration in
/// [`finch_sema::PackageInput::external_modules`].
///
/// Maps:
/// - Exported opaque Rust types with their `is_send` contract and drop facts.
/// - Exported functions and methods with ordered Finch argument labels, C-ABI
///   symbol names, `ExecutionMode::{Direct, Blocking}`, parameter/return types,
///   and consuming-handle transfer flags.
/// - [`ExternalUnselectedHint`] entries so calling an unselected public Rust
///   function or method produces a compile-time **Reject** diagnostic with the
///   exact `finch.toml` export suggestion **before** linking (historical design archive: `book/plan.md` §1).
pub fn binding_summary_to_external_module(
    summary: &BindingPackageSummary,
) -> ExternalModuleSummary {
    let mut opaque_def_ids: BTreeMap<String, DefId> = BTreeMap::new();
    let mut types = Vec::with_capacity(summary.types.len());

    for ty in &summary.types {
        let synthetic_def = synthetic_opaque_def_id(ty.type_id);
        opaque_def_ids.insert(ty.finch_name.clone(), synthetic_def);

        let non_send_reason = (!ty.is_send).then(|| {
            format!(
                "opaque Rust handle `{}` is task-local by default (add `{}` to `[rust.{}].send_types` if `Send + Sync`)",
                ty.finch_name, ty.rust_path, summary.package_name
            )
        });

        types.push(ExternalTypeSummary {
            name: ty.finch_name.clone(),
            is_class: true,
            is_opaque: true,
            generic_params: Vec::new(),
            facts: TypeFacts {
                is_send: ty.is_send,
                send_conditional_params: Vec::new(),
                can_cycle: false,
                reaches_cycle: false,
                has_drop: true,
                non_send_reason,
                cycle_path: Vec::new(),
            },
            source_def_id: Some(synthetic_def),
        });
    }

    let functions = summary
        .functions
        .iter()
        .map(|func| {
            let params = func
                .params
                .iter()
                .map(|p| ExternalParamSummary {
                    external_label: p.external_label.clone(),
                    internal_name: p.internal_name.clone(),
                    ty: finch_type_to_sema_ty(&p.finch_type, &opaque_def_ids),
                    is_sending: matches!(
                        p.ownership,
                        ParamOwnership::ConsumedHandle | ParamOwnership::OptionalConsumedHandle
                    ),
                    has_default: false,
                })
                .collect();

            ExternalFuncSummary {
                name: func.finch_name.clone(),
                owner_type: func.owner_type.clone(),
                is_static: func.is_static,
                params,
                ret_ty: finch_type_to_sema_ty(&func.return_type, &opaque_def_ids),
                ret_sending: false,
                c_symbol: Some(func.c_symbol.clone()),
                is_blocking: func.execution_mode == ExecutionMode::Blocking,
                is_audited_exit_safe: false,
                callback_summaries: Vec::new(),
                exit_summary: None,
            }
        })
        .collect();

    let unselected_hints = summary
        .unselected_hints
        .iter()
        .map(|hint| ExternalUnselectedHint {
            finch_name: hint.finch_name.clone(),
            owner_type: hint.owner_type.clone(),
            rust_path: hint.rust_path.clone(),
            suggestion: hint.suggestion.clone(),
        })
        .collect();

    ExternalModuleSummary {
        package_name: summary.package_name.clone(),
        module_name: summary.package_name.clone(),
        is_rust_binding: true,
        types,
        traits: Vec::new(),
        functions,
        unselected_hints,
    }
}

/// Converts a `finch-bindgen` [`FinchType`] into a `finch-sema` [`Ty`].
pub fn finch_type_to_sema_ty(ty: &FinchType, opaque_def_ids: &BTreeMap<String, DefId>) -> Ty {
    match ty {
        FinchType::Int => Ty::Int(IntKind::Int),
        FinchType::Int8 => Ty::Int(IntKind::Int8),
        FinchType::Int16 => Ty::Int(IntKind::Int16),
        FinchType::Int32 => Ty::Int(IntKind::Int32),
        FinchType::UInt => Ty::Int(IntKind::UInt),
        FinchType::UInt8 => Ty::Int(IntKind::UInt8),
        FinchType::UInt16 => Ty::Int(IntKind::UInt16),
        FinchType::UInt32 => Ty::Int(IntKind::UInt32),
        FinchType::Float64 => Ty::Float64,
        FinchType::Bool => Ty::Bool,
        FinchType::Void => Ty::Void,
        FinchType::String => Ty::String,
        FinchType::Bytes => Ty::array(Ty::u8()),
        FinchType::Optional(inner) => Ty::optional(finch_type_to_sema_ty(inner, opaque_def_ids)),
        FinchType::Result { ok, err } => Ty::result(
            finch_type_to_sema_ty(ok, opaque_def_ids),
            finch_type_to_sema_ty(err, opaque_def_ids),
        ),
        FinchType::Opaque(name) => {
            let def = opaque_def_ids
                .get(name)
                .copied()
                .unwrap_or_else(|| synthetic_opaque_def_id(fnv1a64_str(name)));
            Ty::Opaque {
                def,
                args: Vec::new(),
            }
        }
    }
}

/// Generates a `[rust.<pkg>]` binding and its [`ExternalModuleSummary`] without
/// invoking `cargo build` (ideal for `finchc check` and pre-link validation).
pub fn generate_rust_external_module(
    manifest_dir: &Path,
    package_name: &str,
    rust_dep: &RustPackageConfig,
    target: SupportedTarget,
) -> Result<(GeneratedPackageBinding, ExternalModuleSummary), BindgenError> {
    let options = ShimGenOptions {
        manifest_dir: Some(manifest_dir.to_path_buf()),
        finch_abi_path: None,
        target_crate_ident: None,
    };
    let binding = generate_package_binding_from_dir(
        package_name,
        rust_dep,
        Some(target.canonical_triple()),
        &options,
    )?;
    let external = binding_summary_to_external_module(&binding.summary);
    Ok((binding, external))
}

/// Generates the companion Rust `staticlib` wrapper crate via `shim_gen`, runs
/// `cargo build` (offline/cached where possible) inside `cache_dir` to produce
/// `lib<wrapper>.a`, and returns `(ExternalModuleSummary, archive_path)`.
pub fn build_rust_wrapper_staticlib(
    manifest_dir: &Path,
    package_name: &str,
    rust_dep: &RustPackageConfig,
    target: SupportedTarget,
    cache_dir: &Path,
) -> Result<(ExternalModuleSummary, PathBuf), BindgenError> {
    build_rust_wrapper_staticlib_with_options(
        manifest_dir,
        package_name,
        rust_dep,
        target,
        cache_dir,
        false,
        None,
    )
}

/// Variant of [`build_rust_wrapper_staticlib`] accepting explicit `release` and
/// optional `finch_abi_path` settings.
pub fn build_rust_wrapper_staticlib_with_options(
    manifest_dir: &Path,
    package_name: &str,
    rust_dep: &RustPackageConfig,
    target: SupportedTarget,
    cache_dir: &Path,
    release: bool,
    finch_abi_path: Option<&Path>,
) -> Result<(ExternalModuleSummary, PathBuf), BindgenError> {
    let options = ShimGenOptions {
        manifest_dir: Some(manifest_dir.to_path_buf()),
        finch_abi_path: finch_abi_path.map(Path::to_path_buf),
        target_crate_ident: None,
    };
    let binding = generate_package_binding_from_dir(
        package_name,
        rust_dep,
        Some(target.canonical_triple()),
        &options,
    )?;
    let external = binding_summary_to_external_module(&binding.summary);
    let archive_path = build_generated_wrapper_staticlib(
        &binding,
        manifest_dir,
        rust_dep,
        target,
        cache_dir,
        release,
    )?;
    Ok((external, archive_path))
}

/// Compiles an already-generated [`GeneratedPackageBinding`] into a cached
/// `lib<wrapper>.a` static archive inside `cache_dir`, reusing an up-to-date
/// cached archive when the summary fingerprint and Rust dependency sources are
/// unchanged.
pub fn build_generated_wrapper_staticlib(
    binding: &GeneratedPackageBinding,
    manifest_dir: &Path,
    rust_dep: &RustPackageConfig,
    target: SupportedTarget,
    cache_dir: &Path,
    release: bool,
) -> Result<PathBuf, BindgenError> {
    let rust_cache_root = cache_dir.join("rust");
    let shim_dir = rust_cache_root.join(&binding.shim_crate.shim_crate_name);
    let target_dir = rust_cache_root.join("target");
    let meta_path = shim_dir.join("binding.meta.toml");

    let profile_dir = if release { "release" } else { "debug" };
    let is_host_target = SupportedTarget::host().is_ok_and(|host| host == target);
    let archive_name = format!("lib{}.a", binding.shim_crate.shim_crate_name);
    let archive_path = if is_host_target {
        target_dir.join(profile_dir).join(&archive_name)
    } else {
        target_dir
            .join(target.canonical_triple())
            .join(profile_dir)
            .join(&archive_name)
    };

    // Fast path: check whether the cached `.meta.toml`, generated shim files,
    // and `.a` archive already match this binding fingerprint and are newer
    // than all dependency source files.
    if is_cached_archive_fresh(
        binding,
        &shim_dir,
        &meta_path,
        &archive_path,
        manifest_dir,
        rust_dep,
        target,
    ) {
        return Ok(archive_path);
    }

    // Write shim crate files only when missing or modified so Cargo preserves
    // incremental compilation artifacts when possible.
    write_shim_if_changed(&binding.shim_crate, &shim_dir)?;

    let summary_toml = binding.summary.to_toml_string()?;
    write_if_changed(&meta_path, &summary_toml)?;

    let cargo_manifest = shim_dir.join("Cargo.toml");
    let prefer_offline = rust_dep.version.is_none();

    let output = run_cargo_build(
        &cargo_manifest,
        &target_dir,
        target,
        is_host_target,
        release,
        prefer_offline,
        &binding.summary.package_name,
    )?;

    // If `--offline` failed solely due to an uncached registry dependency, retry online.
    let output = if !output.status.success() && prefer_offline {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.contains("offline") || stderr.contains("no matching package named") {
            run_cargo_build(
                &cargo_manifest,
                &target_dir,
                target,
                is_host_target,
                release,
                false,
                &binding.summary.package_name,
            )?
        } else {
            output
        }
    } else {
        output
    };

    if !output.status.success() {
        return Err(BindgenError::WrapperBuildFailed {
            package: binding.summary.package_name.clone(),
            manifest_path: cargo_manifest,
            status_code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        });
    }

    if !archive_path.is_file() {
        return Err(BindgenError::Io {
            path: archive_path,
            message: "cargo build succeeded but expected staticlib archive was not produced"
                .to_string(),
        });
    }

    Ok(archive_path)
}

fn run_cargo_build(
    manifest_path: &Path,
    target_dir: &Path,
    target: SupportedTarget,
    is_host_target: bool,
    release: bool,
    offline: bool,
    package_name: &str,
) -> Result<std::process::Output, BindgenError> {
    let mut cmd = Command::new("cargo");
    cmd.arg("build")
        .arg("--manifest-path")
        .arg(manifest_path)
        .arg("--target-dir")
        .arg(target_dir);
    if release {
        cmd.arg("--release");
    }
    if !is_host_target {
        cmd.arg("--target").arg(target.canonical_triple());
    }
    if offline {
        cmd.arg("--offline");
    }
    cmd.output()
        .map_err(|err| BindgenError::WrapperBuildFailed {
            package: package_name.to_string(),
            manifest_path: manifest_path.to_path_buf(),
            status_code: None,
            stdout: String::new(),
            stderr: format!("failed to spawn `cargo`: {err}"),
        })
}

fn write_shim_if_changed(
    shim: &crate::GeneratedShimCrate,
    shim_dir: &Path,
) -> Result<(), BindgenError> {
    let src_dir = shim_dir.join("src");
    fs::create_dir_all(&src_dir).map_err(|err| BindgenError::Io {
        path: src_dir.clone(),
        message: err.to_string(),
    })?;
    write_if_changed(&shim_dir.join("Cargo.toml"), &shim.cargo_toml)?;
    write_if_changed(&src_dir.join("lib.rs"), &shim.lib_rs)?;
    Ok(())
}

fn write_if_changed(path: &Path, contents: &str) -> Result<(), BindgenError> {
    if let Ok(existing) = fs::read_to_string(path)
        && existing == contents
    {
        return Ok(());
    }
    fs::write(path, contents).map_err(|err| BindgenError::Io {
        path: path.to_path_buf(),
        message: err.to_string(),
    })
}

fn is_cached_archive_fresh(
    binding: &GeneratedPackageBinding,
    shim_dir: &Path,
    meta_path: &Path,
    archive_path: &Path,
    manifest_dir: &Path,
    rust_dep: &RustPackageConfig,
    target: SupportedTarget,
) -> bool {
    let Ok(archive_meta) = fs::metadata(archive_path) else {
        return false;
    };
    let Ok(archive_mtime) = archive_meta.modified() else {
        return false;
    };
    let Ok(meta_src) = fs::read_to_string(meta_path) else {
        return false;
    };
    let Ok(cached_summary) = BindingPackageSummary::from_toml_str(&meta_src) else {
        return false;
    };
    if cached_summary
        .verify_compatibility(target, ABI_VERSION, Some(binding.summary.fingerprint))
        .is_err()
    {
        return false;
    }

    // Confirm shim source matches generated crate.
    let Ok(existing_toml) = fs::read_to_string(shim_dir.join("Cargo.toml")) else {
        return false;
    };
    let Ok(existing_lib) = fs::read_to_string(shim_dir.join("src/lib.rs")) else {
        return false;
    };
    if existing_toml != binding.shim_crate.cargo_toml || existing_lib != binding.shim_crate.lib_rs {
        return false;
    }

    // Check that all local Rust dependency source files are older than or equal to archive_mtime.
    for rel_dir in [rust_dep.path.as_deref(), rust_dep.adapter.as_deref()]
        .into_iter()
        .flatten()
    {
        let dep_dir = if rel_dir.is_absolute() {
            rel_dir.to_path_buf()
        } else {
            manifest_dir.join(rel_dir)
        };
        if let Some(latest_src) = newest_rust_source_mtime(&dep_dir)
            && latest_src > archive_mtime
        {
            return false;
        }
    }

    true
}

fn newest_rust_source_mtime(dir: &Path) -> Option<SystemTime> {
    let mut newest: Option<SystemTime> = None;
    let entries = fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if let Some(name) = path.file_name().and_then(|s| s.to_str())
            && (name == "target" || name.starts_with('.'))
        {
            continue;
        }
        if path.is_dir() {
            if let Some(sub) = newest_rust_source_mtime(&path) {
                newest = Some(newest.map_or(sub, |cur| cur.max(sub)));
            }
        } else if is_relevant_rust_input(&path)
            && let Ok(meta) = fs::metadata(&path)
            && let Ok(mtime) = meta.modified()
        {
            newest = Some(newest.map_or(mtime, |cur| cur.max(mtime)));
        }
    }
    newest
}

fn is_relevant_rust_input(path: &Path) -> bool {
    if path.file_name().and_then(|s| s.to_str()) == Some("Cargo.toml")
        || path.file_name().and_then(|s| s.to_str()) == Some("finch-bindgen.toml")
    {
        return true;
    }
    path.extension().and_then(|s| s.to_str()) == Some("rs")
}

/// Allocates a deterministic high-range synthetic [`DefId`] for an opaque Rust
/// type so it never collides with `WellKnown` or low user `DefId`s.
fn synthetic_opaque_def_id(type_id: u64) -> DefId {
    let folded = ((type_id >> 32) ^ type_id) as u32;
    DefId::new(folded | 0x8000_0000)
}

fn fnv1a64_str(s: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in s.as_bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;
    use finch_sema::{ModuleInput, PackageInput, SemaConfig, check_package};
    use tempfile::TempDir;

    use crate::manifest::ExportPolicy;

    fn write_two_fn_rust_crate(dir: &Path) {
        fs::create_dir_all(dir.join("src")).expect("create src");
        fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"math_rs\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace]\n",
        )
        .expect("write Cargo.toml");
        fs::write(
            dir.join("src/lib.rs"),
            r#"
pub fn add_ints(a: i64, b: i64) -> i64 {
    a + b
}

pub fn multiply_ints(a: i64, b: i64) -> i64 {
    a * b
}
"#,
        )
        .expect("write lib.rs");
    }

    #[test]
    fn converts_selected_rust_summary_and_rejects_unselected_function_in_sema() {
        let tmp = TempDir::new().expect("tempdir");
        let math_dir = tmp.path().join("math_rs");
        write_two_fn_rust_crate(&math_dir);

        let cfg = RustPackageConfig {
            crate_name: Some("math_rs".to_string()),
            version: None,
            path: Some(PathBuf::from("math_rs")),
            features: Vec::new(),
            default_features: None,
            exports: ExportPolicy::Selected(vec!["add_ints".to_string()]),
            adapter: None,
            renames: BTreeMap::new(),
            blocking: Default::default(),
            send_types: Default::default(),
            labels: BTreeMap::new(),
        };

        let (_, ext) =
            generate_rust_external_module(tmp.path(), "math", &cfg, SupportedTarget::MacOsArm64)
                .expect("should generate external module summary");

        assert!(ext.is_rust_binding);
        assert_eq!(ext.package_name, "math");
        assert_eq!(ext.module_name, "math");
        assert_eq!(ext.functions.len(), 1);
        assert_eq!(ext.functions[0].name, "addInts");
        assert_eq!(
            ext.functions[0].c_symbol.as_deref(),
            Some("__finch_rust_math_add_ints")
        );
        assert!(!ext.functions[0].is_blocking);
        assert_eq!(ext.unselected_hints.len(), 1);
        assert_eq!(ext.unselected_hints[0].finch_name, "multiplyInts");
        assert_eq!(
            ext.unselected_hints[0].suggestion,
            "add 'multiply_ints' to [rust.math].exports in finch.toml"
        );

        // Positive case: calling selected `math.addInts(19, 23)` passes sema!
        let ok_pkg = PackageInput {
            package_name: "app".to_string(),
            root_module_name: "main".to_string(),
            modules: vec![ModuleInput {
                name: "main".to_string(),
                package_name: None,
                files: vec![(
                    "main.finch".to_string(),
                    "import math\nfunc main() {\n    let answer = math.addInts(19, 23)\n    print(answer)\n}\n".to_string(),
                )],
            }],
            external_modules: vec![ext.clone()],
        };
        let ok_out = check_package(&ok_pkg, SemaConfig::default());
        assert!(
            ok_out.is_ok(),
            "selected Rust function should pass sema: {:#?}",
            ok_out.diagnostics.diagnostics()
        );

        // Reject case (historical design archive: `book/plan.md` line 43): calling unselected `math.multiplyInts(6, 7)`
        // fails type-checking BEFORE linking with the exact `finch.toml` hint!
        let bad_pkg = PackageInput {
            package_name: "app".to_string(),
            root_module_name: "main".to_string(),
            modules: vec![ModuleInput {
                name: "main".to_string(),
                package_name: None,
                files: vec![(
                    "main.finch".to_string(),
                    "import math\nfunc main() {\n    let answer = math.multiplyInts(6, 7)\n    print(answer)\n}\n".to_string(),
                )],
            }],
            external_modules: vec![ext],
        };
        let bad_out = check_package(&bad_pkg, SemaConfig::default());
        assert!(
            !bad_out.is_ok(),
            "calling unselected Rust function must be rejected before linking"
        );
        let diags = bad_out.diagnostics.diagnostics();
        assert!(
            diags
                .iter()
                .any(|d| d.message.contains("multiplyInts") && d.message.contains("not exported")),
            "expected unselected export error, got: {diags:#?}"
        );
        assert!(
            diags.iter().any(|d| {
                d.suggestions.iter().any(|s| {
                    s.message.contains("multiply_ints") && s.message.contains("finch.toml")
                })
            }),
            "expected finch.toml suggestion in suggestions, got: {diags:#?}"
        );
    }

    #[test]
    fn maps_opaque_send_blocking_and_ordered_labels_to_external_summary() {
        let tmp = TempDir::new().expect("tempdir");
        let crate_dir = tmp.path().join("regex_demo");
        fs::create_dir_all(crate_dir.join("src")).expect("create src");
        fs::write(
            crate_dir.join("Cargo.toml"),
            "[package]\nname = \"regex_demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace]\n",
        )
        .expect("write Cargo.toml");
        fs::write(
            crate_dir.join("src/lib.rs"),
            r#"
pub struct Compiled {
    pattern: String,
}

pub enum CompileErr {
    Empty,
}

impl Compiled {
    pub fn new(pattern: &str) -> Result<Self, CompileErr> {
        if pattern.is_empty() {
            Err(CompileErr::Empty)
        } else {
            Ok(Self { pattern: pattern.to_owned() })
        }
    }

    pub fn is_match(&self, text: &str) -> bool {
        text.contains(&self.pattern)
    }

    pub fn slow_scan(&self, text: &str) -> bool {
        text.contains(&self.pattern)
    }

    pub fn debug_pattern(&self) -> String {
        self.pattern.clone()
    }
}
"#,
        )
        .expect("write lib.rs");

        let mut renames = BTreeMap::new();
        renames.insert("Compiled::new".to_string(), "compile".to_string());
        let mut labels = BTreeMap::new();
        labels.insert("Compiled::is_match".to_string(), vec!["in".to_string()]);
        let mut blocking = std::collections::BTreeSet::new();
        blocking.insert("Compiled::slow_scan".to_string());
        let mut send_types = std::collections::BTreeSet::new();
        send_types.insert("Compiled".to_string());

        let cfg = RustPackageConfig {
            crate_name: Some("regex_demo".to_string()),
            version: None,
            path: Some(PathBuf::from("regex_demo")),
            features: Vec::new(),
            default_features: None,
            exports: ExportPolicy::Selected(vec![
                "Compiled::new".to_string(),
                "Compiled::is_match".to_string(),
                "Compiled::slow_scan".to_string(),
            ]),
            adapter: None,
            renames,
            blocking,
            send_types,
            labels,
        };

        let (_, ext) =
            generate_rust_external_module(tmp.path(), "re", &cfg, SupportedTarget::MacOsArm64)
                .expect("generate external module");

        let compiled_ty = ext
            .types
            .iter()
            .find(|t| t.name == "Compiled")
            .expect("Compiled type exported");
        assert!(compiled_ty.is_opaque);
        assert!(compiled_ty.is_class);
        assert!(compiled_ty.facts.is_send);
        assert!(compiled_ty.facts.has_drop);

        let err_ty = ext
            .types
            .iter()
            .find(|t| t.name == "CompileErr")
            .expect("CompileErr type exported");
        assert!(!err_ty.facts.is_send);
        assert!(err_ty.facts.non_send_reason.is_some());

        let is_match = ext
            .functions
            .iter()
            .find(|f| f.name == "isMatch")
            .expect("isMatch exported");
        assert_eq!(is_match.owner_type.as_deref(), Some("Compiled"));
        assert!(!is_match.is_static);
        assert!(!is_match.is_blocking);
        assert_eq!(is_match.params[0].external_label.as_deref(), Some("in"));
        assert_eq!(is_match.params[0].ty, Ty::String);
        assert_eq!(is_match.ret_ty, Ty::Bool);

        let slow_scan = ext
            .functions
            .iter()
            .find(|f| f.name == "slowScan")
            .expect("slowScan exported");
        assert!(slow_scan.is_blocking);

        assert!(
            ext.unselected_hints
                .iter()
                .any(|h| h.owner_type.as_deref() == Some("Compiled")
                    && h.finch_name == "debugPattern")
        );
    }

    #[test]
    fn build_rust_wrapper_staticlib_produces_and_caches_archive() {
        let tmp = TempDir::new().expect("tempdir");
        let math_dir = tmp.path().join("math_rs");
        let cache_dir = tmp.path().join(".finch-cache");
        write_two_fn_rust_crate(&math_dir);

        let cfg = RustPackageConfig {
            crate_name: Some("math_rs".to_string()),
            version: None,
            path: Some(PathBuf::from("math_rs")),
            features: Vec::new(),
            default_features: None,
            exports: ExportPolicy::Selected(vec!["add_ints".to_string()]),
            adapter: None,
            renames: BTreeMap::new(),
            blocking: Default::default(),
            send_types: Default::default(),
            labels: BTreeMap::new(),
        };

        let host = SupportedTarget::host().expect("supported host");
        let (ext1, archive1) =
            build_rust_wrapper_staticlib(tmp.path(), "math", &cfg, host, &cache_dir)
                .expect("first staticlib build should succeed");

        assert!(
            archive1.is_file(),
            "expected archive at {}",
            archive1.display()
        );
        assert!(
            archive1
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|n| n == "libfinch_shim_math.a"),
            "unexpected archive name: {}",
            archive1.display()
        );
        assert_eq!(ext1.functions.len(), 1);
        assert_eq!(ext1.unselected_hints.len(), 1);

        let mtime1 = fs::metadata(&archive1)
            .expect("archive metadata")
            .modified()
            .expect("archive mtime");

        // Second invocation with unchanged sources must hit the cache cleanly!
        let (ext2, archive2) =
            build_rust_wrapper_staticlib(tmp.path(), "math", &cfg, host, &cache_dir)
                .expect("cached staticlib build should succeed");
        assert_eq!(archive1, archive2);
        assert_eq!(ext1, ext2);
        let mtime2 = fs::metadata(&archive2)
            .expect("archive metadata")
            .modified()
            .expect("archive mtime");
        assert_eq!(
            mtime1, mtime2,
            "warm build should reuse cached .a without rebuilding"
        );

        // Verify the compiled `.a` archive actually exports the selected C-ABI symbol
        // and does NOT export the unselected function!
        let archive_bytes = fs::read(&archive1).expect("read archive bytes");
        let has_selected = archive_bytes
            .windows(b"__finch_rust_math_add_ints".len())
            .any(|w| w == b"__finch_rust_math_add_ints");
        let has_unselected = archive_bytes
            .windows(b"__finch_rust_math_multiply_ints".len())
            .any(|w| w == b"__finch_rust_math_multiply_ints");
        assert!(
            has_selected,
            "expected selected symbol `__finch_rust_math_add_ints` in staticlib archive"
        );
        assert!(
            !has_unselected,
            "unselected function must not be exported in staticlib archive"
        );
    }

    #[test]
    fn opaque_handle_def_id_remaps_for_methods_in_sema() {
        let tmp = TempDir::new().expect("tempdir");
        let crate_dir = tmp.path().join("counters_rs");
        fs::create_dir_all(crate_dir.join("src")).expect("create src");
        fs::write(
            crate_dir.join("Cargo.toml"),
            "[package]\nname = \"counters_rs\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace]\n",
        )
        .expect("write Cargo.toml");
        fs::write(
            crate_dir.join("src/lib.rs"),
            r#"
pub struct Counter {
    val: i64,
}
impl Counter {
    pub fn create(init: i64) -> Self {
        Self { val: init }
    }
    pub fn current(&self) -> i64 {
        self.val
    }
}
pub fn bump(c: &Counter, delta: i64) -> i64 {
    c.val + delta
}
"#,
        )
        .expect("write lib.rs");

        let cfg = RustPackageConfig {
            crate_name: Some("counters_rs".to_string()),
            version: None,
            path: Some(PathBuf::from("counters_rs")),
            features: Vec::new(),
            default_features: None,
            exports: ExportPolicy::All,
            adapter: None,
            renames: BTreeMap::new(),
            blocking: Default::default(),
            send_types: Default::default(),
            labels: BTreeMap::new(),
        };

        let (_, ext) = generate_rust_external_module(
            tmp.path(),
            "counters",
            &cfg,
            SupportedTarget::MacOsArm64,
        )
        .expect("generate external module");

        assert_eq!(ext.types.len(), 1);
        assert!(ext.types[0].source_def_id.is_some());

        let finch_src = r#"
import counters

func main() {
    let c = counters.Counter.create(40)
    let cur: Int = c.current()
    let total: Int = counters.bump(c, 2)
    print(cur + total)
}
"#;
        let mut pkg = PackageInput::single_file("main.finch", finch_src);
        pkg.external_modules.push(ext);
        let sema = check_package(&pkg, SemaConfig::default());
        assert!(
            sema.is_ok(),
            "opaque handle methods & function calls must resolve after DefId remap: {:?}",
            sema.diagnostics.diagnostics()
        );
    }
}
