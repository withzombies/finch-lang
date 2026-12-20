//! Companion Rust `staticlib` C-ABI wrapper crate generator (`Cargo.toml` +
//! `src/lib.rs`) for `[rust.<pkg>]` imports (`guide/src/json-and-rust-interop.md#importing-rust-crates-via-finchtoml`, `guide/src/json-and-rust-interop.md#importing-rust-crates-via-finchtoml`).

use core::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use crate::call_abi::WrapperParams;
use crate::error::BindgenError;
use crate::inventory::{ReceiverKind, RustType};
use crate::manifest::RustPackageConfig;
use crate::naming::MappedPackage;
use crate::summary::{
    BindingPackageSummary, ExecutionMode, ExportedFunctionSummary, sanitize_symbol_segment,
};

/// Classification of an incoming C-ABI `(ptr, len)` byte/string span.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FfiSliceDecision {
    /// `len == 0`: return `&[]` immediately without inspecting or dereferencing `ptr`.
    Empty,
    /// `len > 0` and `ptr` is non-null and `len <= isize::MAX as usize`:
    /// safe to pass to `core::slice::from_raw_parts` given caller span validity.
    ValidNonEmpty,
    /// `len > 0` with `ptr.is_null()` or `len > isize::MAX as usize`: must abort.
    AbortInvalid,
}

/// Evaluates the exact `(ptr, len)` guard predicate emitted into `__finch_bytes_from_parts`.
pub const fn classify_ffi_slice_parts(ptr_is_null: bool, len: usize) -> FfiSliceDecision {
    if len == 0 {
        FfiSliceDecision::Empty
    } else if ptr_is_null || len > isize::MAX as usize {
        FfiSliceDecision::AbortInvalid
    } else {
        FfiSliceDecision::ValidNonEmpty
    }
}

/// Classification of an incoming C-ABI `(ptr, len, cap)` buffer passed to `free_buf`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FreeBufDecision {
    /// `cap == 0 || ptr.is_null()`: no allocation to release; return immediately.
    NoOp,
    /// Non-null, `cap > 0`, `len <= cap`, and `cap <= isize::MAX as usize`:
    /// satisfies `Vec::from_raw_parts` numeric/null invariants.
    FreeVec,
    /// `len > cap` or `cap > isize::MAX as usize`: violates `Vec::from_raw_parts`; must abort.
    AbortInvalid,
}

/// Evaluates the exact `(ptr, len, cap)` guard predicate emitted into `free_buf`.
pub const fn classify_free_buf_args(ptr_is_null: bool, len: usize, cap: usize) -> FreeBufDecision {
    if cap == 0 || ptr_is_null {
        FreeBufDecision::NoOp
    } else if len > cap || cap > isize::MAX as usize {
        FreeBufDecision::AbortInvalid
    } else {
        FreeBufDecision::FreeVec
    }
}

/// Options controlling companion Rust `staticlib` crate emission.
#[derive(Debug, Clone, Default)]
pub struct ShimGenOptions {
    /// Base directory used to resolve relative `path` / `adapter` entries in `finch.toml`.
    pub manifest_dir: Option<PathBuf>,
    /// Optional path to the `finch-abi` crate directory. When `Some`, the
    /// generated `Cargo.toml` depends on `finch-abi` and `src/lib.rs` emits
    /// `finch_abi::TypeDesc` statics and const builders directly.
    pub finch_abi_path: Option<PathBuf>,
    /// Optional override for the Rust dependency identifier referenced inside
    /// `src/lib.rs` (defaults to `finch_target`).
    pub target_crate_ident: Option<String>,
}

impl ShimGenOptions {
    /// Finch scans a dependency beside its manifest, but Cargo resolves
    /// paths beside the generated wrapper. Anchor both to the Finch project
    /// even when the CLI received a relative path such as `examples/demo`.
    pub(crate) fn resolve_dep_path(&self, path: &Path) -> Result<PathBuf, BindgenError> {
        let base = self.manifest_dir.as_deref().unwrap_or(Path::new("."));
        let path = base.join(path);
        std::path::absolute(&path).map_err(|err| BindgenError::Io {
            path,
            message: err.to_string(),
        })
    }
}

/// Generated companion Rust `staticlib` wrapper crate (`Cargo.toml` + `src/lib.rs`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeneratedShimCrate {
    /// Generated Cargo package name (e.g. `finch_shim_regex`).
    pub shim_crate_name: String,
    /// Full contents of `Cargo.toml`.
    pub cargo_toml: String,
    /// Full contents of `src/lib.rs`.
    pub lib_rs: String,
}

impl GeneratedShimCrate {
    /// Writes `Cargo.toml` and `src/lib.rs` into `dir` (creating directories as needed).
    pub fn write_to_dir(&self, dir: &Path) -> Result<(), BindgenError> {
        let src_dir = dir.join("src");
        fs::create_dir_all(&src_dir).map_err(|err| BindgenError::Io {
            path: src_dir.clone(),
            message: err.to_string(),
        })?;

        write_if_changed(&dir.join("Cargo.toml"), &self.cargo_toml)?;
        write_if_changed(&src_dir.join("lib.rs"), &self.lib_rs)
    }
}

pub(super) fn write_if_changed(path: &Path, contents: &str) -> Result<(), BindgenError> {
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

/// Generates a complete companion Rust `staticlib` wrapper crate matching `summary`.
pub fn generate_shim_crate(
    config: &RustPackageConfig,
    mapped: &MappedPackage,
    summary: &BindingPackageSummary,
    options: &ShimGenOptions,
) -> Result<GeneratedShimCrate, BindgenError> {
    let shim_crate_name = format!(
        "finch_shim_{}",
        sanitize_symbol_segment(&summary.package_name)
    );
    let target_ident = options
        .target_crate_ident
        .as_deref()
        .unwrap_or("finch_target");

    let cargo_toml = emit_cargo_toml(&shim_crate_name, target_ident, config, summary, options)?;
    let lib_rs = emit_lib_rs(
        target_ident,
        mapped,
        summary,
        options.finch_abi_path.is_some(),
    )?;

    Ok(GeneratedShimCrate {
        shim_crate_name,
        cargo_toml,
        lib_rs,
    })
}

/// Cargo must discover the same package and features we eventually link.
pub(crate) fn dependency_fields(
    package_name: &str,
    config: &RustPackageConfig,
    options: &ShimGenOptions,
) -> Result<String, BindgenError> {
    let dep_pkg_name = config.effective_crate_name(package_name);
    let mut dep_fields: Vec<String> = Vec::new();
    if let Some(adapter_path) = &config.adapter {
        let resolved = options.resolve_dep_path(adapter_path)?;
        let adapter_pkg = read_package_name_from_dir(&resolved);
        if let Some(pkg) = adapter_pkg {
            dep_fields.push(format!("package = \"{}\"", toml_escape(&pkg)));
        }
        dep_fields.push(format!(
            "path = \"{}\"",
            toml_escape(&resolved.display().to_string())
        ));
    } else {
        dep_fields.push(format!("package = \"{}\"", toml_escape(dep_pkg_name)));
        if let Some(path) = &config.path {
            let resolved = options.resolve_dep_path(path)?;
            dep_fields.push(format!(
                "path = \"{}\"",
                toml_escape(&resolved.display().to_string())
            ));
        }
        if let Some(version) = &config.version {
            dep_fields.push(format!("version = \"{}\"", toml_escape(version)));
        }
        if !config.default_features_enabled() {
            dep_fields.push("default-features = false".to_string());
        }
        if !config.features.is_empty() {
            let feats: Vec<String> = config
                .features
                .iter()
                .map(|f| format!("\"{}\"", toml_escape(f)))
                .collect();
            dep_fields.push(format!("features = [{}]", feats.join(", ")));
        }
    }
    Ok(dep_fields.join(", "))
}

fn emit_cargo_toml(
    shim_crate_name: &str,
    target_ident: &str,
    config: &RustPackageConfig,
    summary: &BindingPackageSummary,
    options: &ShimGenOptions,
) -> Result<String, BindgenError> {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "# Auto-generated by finch-bindgen. Do not edit by hand."
    );
    let _ = writeln!(out, "[package]");
    let _ = writeln!(out, "name = \"{}\"", toml_escape(shim_crate_name));
    let _ = writeln!(out, "version = \"0.1.0\"");
    let _ = writeln!(out, "edition = \"2024\"");
    let _ = writeln!(out);
    let _ = writeln!(out, "[lib]");
    let _ = writeln!(out, "crate-type = [\"staticlib\"]");
    let _ = writeln!(out);
    let _ = writeln!(out, "[dependencies]");

    // Emit the bound crate (or adapter crate if configured) as `target_ident`.
    let dependency = dependency_fields(&summary.package_name, config, options)?;
    let _ = writeln!(out, "{target_ident} = {{ {dependency} }}");

    if summary
        .functions
        .iter()
        .any(|f| f.execution_mode == ExecutionMode::Tokio)
    {
        let _ = writeln!(
            out,
            "tokio = {{ version = \"1\", default-features = false, features = [\"rt-multi-thread\", \"time\", \"net\"] }}"
        );
    }

    if let Some(abi_path) = &options.finch_abi_path {
        let resolved = options.resolve_dep_path(abi_path)?;
        let _ = writeln!(
            out,
            "finch-abi = {{ path = \"{}\" }}",
            toml_escape(&resolved.display().to_string())
        );
    }

    // Isolate the generated crate from any outer Cargo workspace so `cargo check`
    // and `cargo build` operate deterministically inside temporary/cache directories.
    let _ = writeln!(out);
    let _ = writeln!(out, "[workspace]");

    Ok(out)
}

fn emit_lib_rs(
    target_ident: &str,
    mapped: &MappedPackage,
    summary: &BindingPackageSummary,
    use_finch_abi: bool,
) -> Result<String, BindgenError> {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "//! Auto-generated C-ABI shim crate for Finch Rust import `{}`.",
        summary.package_name
    );
    let _ = writeln!(
        out,
        "//! Target: `{}` | ABI version: {}",
        summary.target, summary.abi_version
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "#![deny(unsafe_op_in_unsafe_fn)]");
    let _ = writeln!(out);

    if summary
        .functions
        .iter()
        .any(|f| f.execution_mode.is_async())
    {
        // Embed the same ABI definition and kernels exercised by Kani and
        // Miri. Installed toolchains need no path back to a compiler checkout.
        for (name, source) in [
            (
                "__finch_future_abi",
                include_str!("../../finch-abi/src/future.rs"),
            ),
            ("__finch_future_slot", include_str!("future_slot.rs")),
            ("__finch_future", include_str!("future_poll.rs")),
        ] {
            let _ = writeln!(out, "mod {name} {{\n{source}\n}}");
        }
    }
    if summary
        .functions
        .iter()
        .any(|f| f.execution_mode == ExecutionMode::Tokio)
    {
        let _ = writeln!(
            out,
            "mod __finch_tokio {{\n{}\n}}",
            include_str!("future_tokio.rs")
        );
    }

    // Export ABI version and fingerprint statics for link-time / load-time checks.
    let _ = writeln!(out, "#[unsafe(no_mangle)]");
    let _ = writeln!(
        out,
        "pub static {}: u32 = {};",
        summary.abi_version_symbol, summary.abi_version
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "#[unsafe(no_mangle)]");
    let _ = writeln!(
        out,
        "pub static {}: u64 = {:#018x};",
        summary.fingerprint_symbol, summary.fingerprint
    );
    let _ = writeln!(out);

    // Determine which marshaling helpers are needed so emitted code has zero warnings.
    let needs_bytes_helper = mapped
        .functions
        .iter()
        .any(|f| f.rust.params.iter().any(|p| param_uses_bytes_or_str(&p.ty)));
    let needs_str_helper = mapped
        .functions
        .iter()
        .any(|f| f.rust.params.iter().any(|p| param_uses_str(&p.ty)));
    if needs_bytes_helper {
        emit_bytes_helper(&mut out);
    }
    if needs_str_helper {
        emit_str_helper(&mut out);
    }
    if let Some(free_sym) = summary.free_buf_symbol.as_deref() {
        emit_owned_buf_helpers(&mut out, free_sym);
    }

    // Emit fallback ABI-identical TypeDesc struct if `finch-abi` crate is not linked.
    if !use_finch_abi && !summary.types.is_empty() {
        emit_standalone_type_desc_def(&mut out);
    }

    // Emit Send + Sync compile-time assertions (ONLY for `send_types`), drop shims,
    // and static `TypeDesc` builders for every exported opaque Rust type.
    for ty in &summary.types {
        let rust_full_ty = format!("::{target_ident}::{}", ty.rust_path);
        if ty.is_send {
            let _ = writeln!(
                out,
                "// Compile-time `Send + Sync` proof for `[rust.{}].send_types` entry `{}`.",
                summary.package_name, ty.rust_path
            );
            let _ = writeln!(out, "const _: () = {{");
            let _ = writeln!(
                out,
                "    fn __finch_assert_send_sync<T: ::core::marker::Send + ::core::marker::Sync>() {{}}"
            );
            let _ = writeln!(
                out,
                "    let _ = __finch_assert_send_sync::<{rust_full_ty}>;"
            );
            let _ = writeln!(out, "}};");
            let _ = writeln!(out);
        }

        // Final-release destructor shim:
        // `#[unsafe(no_mangle)] pub unsafe extern "C" fn __finch_rust_<pkg>_<Type>_drop(ptr: *mut u8)`
        let _ = writeln!(
            out,
            "/// Final-release C-ABI destructor for opaque `{}`.",
            ty.rust_path
        );
        let _ = writeln!(out, "///");
        let _ = writeln!(out, "/// # Safety");
        let _ = writeln!(
            out,
            "/// `ptr` must be null or a pointer returned by a matching constructor shim, freed at most once."
        );
        let _ = writeln!(out, "#[unsafe(no_mangle)]");
        let _ = writeln!(
            out,
            "pub unsafe extern \"C\" fn {}(ptr: *mut u8) {{",
            ty.drop_symbol
        );
        let _ = writeln!(
            out,
            "    match ::std::panic::catch_unwind(::std::panic::AssertUnwindSafe(|| {{"
        );
        let _ = writeln!(out, "        if ptr.is_null() {{");
        let _ = writeln!(out, "            return;");
        let _ = writeln!(out, "        }}");
        let _ = writeln!(
            out,
            "        if !ptr.cast::<{rust_full_ty}>().is_aligned() {{"
        );
        let _ = writeln!(out, "            ::std::process::abort();");
        let _ = writeln!(out, "        }}");
        let _ = writeln!(
            out,
            "        // SAFETY: Caller guarantees `ptr` came from `Box::into_raw` for `{rust_full_ty}` and is dropped once; non-null and aligned checked above."
        );
        let _ = writeln!(
            out,
            "        let boxed = unsafe {{ ::std::boxed::Box::from_raw(ptr.cast::<{rust_full_ty}>()) }};"
        );
        let _ = writeln!(out, "        ::core::mem::drop(boxed);");
        let _ = writeln!(out, "    }})) {{");
        let _ = writeln!(out, "        ::core::result::Result::Ok(()) => {{}}");
        let _ = writeln!(
            out,
            "        ::core::result::Result::Err(_) => ::std::process::abort(),"
        );
        let _ = writeln!(out, "    }}");
        let _ = writeln!(out, "}}");
        let _ = writeln!(out);

        // `TypeDesc` drop hook bridge matching `finch_abi::DropHookFn` (`extern "C" fn(*mut u8)`).
        let hook_fn = format!("{}_hook", ty.drop_symbol);
        let _ = writeln!(out, "#[allow(non_snake_case)]");
        let _ = writeln!(out, "extern \"C\" fn {hook_fn}(payload: *mut u8) {{");
        let _ = writeln!(out, "    if payload.is_null() {{");
        let _ = writeln!(out, "        return;");
        let _ = writeln!(out, "    }}");
        let _ = writeln!(out, "    if !payload.cast::<*mut u8>().is_aligned() {{");
        let _ = writeln!(out, "        ::std::process::abort();");
        let _ = writeln!(out, "    }}");
        let _ = writeln!(
            out,
            "    // SAFETY: Finch ARC opaque-handle payload is non-null, aligned, and stores one `*mut u8` raw handle pointer."
        );
        let _ = writeln!(
            out,
            "    let raw = unsafe {{ *(payload.cast::<*mut u8>()) }};"
        );
        let _ = writeln!(
            out,
            "    // SAFETY: Final ARC release guarantees `raw` is released exactly once."
        );
        let _ = writeln!(out, "    unsafe {{ {}(raw) }};", ty.drop_symbol);
        let _ = writeln!(out, "}}");
        let _ = writeln!(out);

        // Static `finch_abi::TypeDesc` builder and exported static descriptor.
        if use_finch_abi {
            let flags_expr = if ty.is_send {
                "::finch_abi::TypeFlags::IS_CLASS.union(::finch_abi::TypeFlags::HAS_DROP).union(::finch_abi::TypeFlags::SHAREABLE)"
            } else {
                "::finch_abi::TypeFlags::IS_CLASS.union(::finch_abi::TypeFlags::HAS_DROP)"
            };
            let _ = writeln!(out, "#[allow(non_snake_case)]");
            let _ = writeln!(
                out,
                "pub const fn {}() -> ::finch_abi::TypeDesc {{",
                ty.type_desc_builder_fn
            );
            let _ = writeln!(out, "    ::finch_abi::TypeDesc {{");
            let _ = writeln!(out, "        type_id: {:#018x},", ty.type_id);
            let _ = writeln!(
                out,
                "        size: ::finch_abi::OBJ_HEADER_SIZE + ::core::mem::size_of::<*mut u8>(),"
            );
            let _ = writeln!(out, "        align: ::finch_abi::OBJ_HEADER_ALIGN,");
            let _ = writeln!(out, "        payload_offset: ::finch_abi::OBJ_HEADER_SIZE,");
            let _ = writeln!(out, "        flags: {flags_expr},");
            let _ = writeln!(
                out,
                "        drop_hook: ::core::option::Option::Some({hook_fn}),"
            );
            let _ = writeln!(out, "        destroy_fields: ::core::option::Option::None,");
            let _ = writeln!(out, "        visit_strong: ::core::option::Option::None,");
            let _ = writeln!(
                out,
                "        promote_children: ::core::option::Option::None,"
            );
            let _ = writeln!(out, "    }}");
            let _ = writeln!(out, "}}");
            let _ = writeln!(out);
            let _ = writeln!(out, "#[unsafe(no_mangle)]");
            let _ = writeln!(
                out,
                "pub static {}: ::finch_abi::TypeDesc = {}();",
                ty.type_desc_symbol, ty.type_desc_builder_fn
            );
            let _ = writeln!(out);
        } else {
            let flags_bits: u32 = if ty.is_send {
                (1 << 4) | (1 << 5) | (1 << 0)
            } else {
                (1 << 4) | (1 << 5)
            };
            let _ = writeln!(out, "#[allow(non_snake_case)]");
            let _ = writeln!(
                out,
                "pub const fn {}() -> FinchTypeDesc {{",
                ty.type_desc_builder_fn
            );
            let _ = writeln!(out, "    FinchTypeDesc {{");
            let _ = writeln!(out, "        type_id: {:#018x},", ty.type_id);
            let _ = writeln!(out, "        size: 16 + ::core::mem::size_of::<*mut u8>(),");
            let _ = writeln!(out, "        align: 8,");
            let _ = writeln!(out, "        payload_offset: 16,");
            let _ = writeln!(out, "        flags: {flags_bits},");
            let _ = writeln!(
                out,
                "        drop_hook: ::core::option::Option::Some({hook_fn}),"
            );
            let _ = writeln!(out, "        destroy_fields: ::core::option::Option::None,");
            let _ = writeln!(out, "        visit_strong: ::core::option::Option::None,");
            let _ = writeln!(
                out,
                "        promote_children: ::core::option::Option::None,"
            );
            let _ = writeln!(out, "    }}");
            let _ = writeln!(out, "}}");
            let _ = writeln!(out);
            let _ = writeln!(out, "#[unsafe(no_mangle)]");
            let _ = writeln!(
                out,
                "pub static {}: FinchTypeDesc = {}();",
                ty.type_desc_symbol, ty.type_desc_builder_fn
            );
            let _ = writeln!(out);
        }
    }

    // Emit C-ABI function/method shims.
    if mapped.functions.len() != summary.functions.len() {
        return Err(BindgenError::InvalidContract {
            package: summary.package_name.clone(),
            message: "Rust wrapper and Finch binding have different export counts".into(),
        });
    }
    for (mapped_fn, summary_fn) in mapped.functions.iter().zip(summary.functions.iter()) {
        if mapped_fn.rust.rust_path != summary_fn.rust_path {
            return Err(BindgenError::InvalidContract {
                package: summary.package_name.clone(),
                message: format!(
                    "Rust export `{}` does not match its binding",
                    mapped_fn.rust.rust_path
                ),
            });
        }
        emit_function_shim(
            &mut out,
            &summary.package_name,
            target_ident,
            mapped_fn,
            summary_fn,
        )?;
    }

    Ok(out)
}

fn emit_bytes_helper(out: &mut String) {
    let _ = writeln!(
        out,
        "/// Safely reconstructs a byte slice from a `(ptr, len)` FFI span."
    );
    let _ = writeln!(
        out,
        "/// Handles `len == 0` explicitly without dereferencing a null `ptr`."
    );
    let _ = writeln!(out, "///");
    let _ = writeln!(out, "/// # Safety");
    let _ = writeln!(
        out,
        "/// When `len > 0`, `ptr` must be non-null and valid for reading `len` bytes for `'a`."
    );
    let _ = writeln!(
        out,
        "unsafe fn __finch_bytes_from_parts<'a>(ptr: *const u8, len: usize) -> &'a [u8] {{"
    );
    let _ = writeln!(out, "    if len == 0 {{");
    let _ = writeln!(out, "        return &[];");
    let _ = writeln!(out, "    }}");
    let _ = writeln!(out, "    if ptr.is_null() || len > isize::MAX as usize {{");
    let _ = writeln!(out, "        ::std::process::abort();");
    let _ = writeln!(out, "    }}");
    let _ = writeln!(
        out,
        "    // SAFETY: `0 < len <= isize::MAX`, `ptr` was checked non-null, and caller guarantees valid span for `'a`."
    );
    let _ = writeln!(
        out,
        "    unsafe {{ ::core::slice::from_raw_parts(ptr, len) }}"
    );
    let _ = writeln!(out, "}}");
    let _ = writeln!(out);
}

fn emit_str_helper(out: &mut String) {
    let _ = writeln!(
        out,
        "/// Safely reconstructs and UTF-8 validates a `&str` from a `(ptr, len)` FFI span."
    );
    let _ = writeln!(out, "///");
    let _ = writeln!(out, "/// # Safety");
    let _ = writeln!(
        out,
        "/// When `len > 0`, `ptr` must be non-null and valid for reading `len` bytes for `'a`."
    );
    let _ = writeln!(
        out,
        "unsafe fn __finch_str_from_parts<'a>(ptr: *const u8, len: usize) -> &'a str {{"
    );
    let _ = writeln!(
        out,
        "    // SAFETY: Caller upholds the same span contract required by `__finch_bytes_from_parts`."
    );
    let _ = writeln!(
        out,
        "    let bytes = unsafe {{ __finch_bytes_from_parts(ptr, len) }};"
    );
    let _ = writeln!(out, "    match ::core::str::from_utf8(bytes) {{");
    let _ = writeln!(out, "        ::core::result::Result::Ok(s) => s,");
    let _ = writeln!(
        out,
        "        ::core::result::Result::Err(_) => ::std::process::abort(),"
    );
    let _ = writeln!(out, "    }}");
    let _ = writeln!(out, "}}");
    let _ = writeln!(out);
}

fn emit_owned_buf_helpers(out: &mut String, free_sym: &str) {
    let _ = writeln!(
        out,
        "/// C-ABI transfer record for an owned Rust `String` or `Vec<u8>` buffer."
    );
    let _ = writeln!(out, "#[repr(C)]");
    let _ = writeln!(out, "#[derive(Debug, Clone, Copy)]");
    let _ = writeln!(out, "pub struct FinchOwnedBuf {{");
    let _ = writeln!(out, "    pub ptr: *mut u8,");
    let _ = writeln!(out, "    pub len: usize,");
    let _ = writeln!(out, "    pub cap: usize,");
    let _ = writeln!(out, "}}");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "fn __finch_into_owned_buf(bytes: ::std::vec::Vec<u8>) -> FinchOwnedBuf {{"
    );
    let _ = writeln!(
        out,
        "    let mut md = ::core::mem::ManuallyDrop::new(bytes);"
    );
    let _ = writeln!(out, "    let len = md.len();");
    let _ = writeln!(out, "    let cap = md.capacity();");
    let _ = writeln!(out, "    let ptr = md.as_mut_ptr();");
    let _ = writeln!(out, "    FinchOwnedBuf {{ ptr, len, cap }}");
    let _ = writeln!(out, "}}");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "/// Releases an owned `String` or `Vec<u8>` buffer returned across the C ABI."
    );
    let _ = writeln!(out, "///");
    let _ = writeln!(out, "/// # Safety");
    let _ = writeln!(
        out,
        "/// `(ptr, len, cap)` must have originated from `__finch_into_owned_buf` and be freed once."
    );
    let _ = writeln!(out, "#[unsafe(no_mangle)]");
    let _ = writeln!(
        out,
        "pub unsafe extern \"C\" fn {free_sym}(ptr: *mut u8, len: usize, cap: usize) {{"
    );
    let _ = writeln!(
        out,
        "    match ::std::panic::catch_unwind(::std::panic::AssertUnwindSafe(|| {{"
    );
    let _ = writeln!(out, "        if cap == 0 || ptr.is_null() {{");
    let _ = writeln!(out, "            return;");
    let _ = writeln!(out, "        }}");
    let _ = writeln!(out, "        if len > cap || cap > isize::MAX as usize {{");
    let _ = writeln!(out, "            ::std::process::abort();");
    let _ = writeln!(out, "        }}");
    let _ = writeln!(
        out,
        "        // SAFETY: `ptr` is non-null, `0 < cap <= isize::MAX`, `len <= cap`, and caller guarantees `(ptr, len, cap)` came from `Vec<u8>` and is freed once."
    );
    let _ = writeln!(
        out,
        "        let buf = unsafe {{ ::std::vec::Vec::from_raw_parts(ptr, len, cap) }};"
    );
    let _ = writeln!(out, "        ::core::mem::drop(buf);");
    let _ = writeln!(out, "    }})) {{");
    let _ = writeln!(out, "        ::core::result::Result::Ok(()) => {{}}");
    let _ = writeln!(
        out,
        "        ::core::result::Result::Err(_) => ::std::process::abort(),"
    );
    let _ = writeln!(out, "    }}");
    let _ = writeln!(out, "}}");
    let _ = writeln!(out);
}

fn emit_standalone_type_desc_def(out: &mut String) {
    let _ = writeln!(
        out,
        "/// ABI-compatible layout matching `finch_abi::TypeDesc`."
    );
    let _ = writeln!(out, "#[repr(C, align(8))]");
    let _ = writeln!(out, "#[derive(Debug, Clone, Copy)]");
    let _ = writeln!(out, "pub struct FinchTypeDesc {{");
    let _ = writeln!(out, "    pub type_id: u64,");
    let _ = writeln!(out, "    pub size: usize,");
    let _ = writeln!(out, "    pub align: usize,");
    let _ = writeln!(out, "    pub payload_offset: usize,");
    let _ = writeln!(out, "    pub flags: u32,");
    let _ = writeln!(
        out,
        "    pub drop_hook: ::core::option::Option<extern \"C\" fn(*mut u8)>,"
    );
    let _ = writeln!(
        out,
        "    pub destroy_fields: ::core::option::Option<extern \"C\" fn(*mut u8)>,"
    );
    let _ = writeln!(
        out,
        "    pub visit_strong: ::core::option::Option<extern \"C\" fn(*mut u8, extern \"C\" fn(*mut u8, *mut u8), *mut u8)>,"
    );
    let _ = writeln!(
        out,
        "    pub promote_children: ::core::option::Option<extern \"C\" fn(*mut u8)>,"
    );
    let _ = writeln!(out, "}}");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "// SAFETY: `FinchTypeDesc` holds only immutable static metadata."
    );
    let _ = writeln!(
        out,
        "unsafe impl ::core::marker::Sync for FinchTypeDesc {{}}"
    );
    let _ = writeln!(out);
}

fn emit_function_shim(
    out: &mut String,
    package_name: &str,
    target_ident: &str,
    mapped_fn: &crate::naming::MappedFunction,
    summary: &ExportedFunctionSummary,
) -> Result<(), BindgenError> {
    let c_symbol = &summary.c_symbol;
    let func = &mapped_fn.rust;
    let mut c_params = WrapperParams::default();
    let mut prelude_stmts: Vec<String> = Vec::new();
    let mut call_args: Vec<String> = Vec::new();

    let require_owner = || {
        func.owner_type
            .as_deref()
            .ok_or_else(|| BindgenError::InvalidContract {
                package: package_name.to_string(),
                message: format!(
                    "method `{}` has a receiver ({:?}) but no owner type",
                    func.rust_path, func.receiver
                ),
            })
    };

    // 1. Receiver parameter (if instance method).
    match func.receiver {
        ReceiverKind::None => {}
        ReceiverKind::SharedRef => {
            let owner = require_owner()?;
            c_params.push("self_ptr", "*const u8");
            prelude_stmts.push(format!(
                "if self_ptr.is_null() || !self_ptr.cast::<::{target_ident}::{owner}>().is_aligned() {{ ::std::process::abort(); }}"
            ));
            prelude_stmts.push(format!(
                "// SAFETY: Caller guarantees `self_ptr` points to a valid live `::{target_ident}::{owner}` for this call; non-null and aligned checked above."
            ));
            prelude_stmts.push(format!(
                "let __finch_self = unsafe {{ &*self_ptr.cast::<::{target_ident}::{owner}>() }};"
            ));
        }
        ReceiverKind::MutRef => {
            let owner = require_owner()?;
            c_params.push("self_ptr", "*mut u8");
            prelude_stmts.push(format!(
                "if self_ptr.is_null() || !self_ptr.cast::<::{target_ident}::{owner}>().is_aligned() {{ ::std::process::abort(); }}"
            ));
            prelude_stmts.push(format!(
                "// SAFETY: Caller guarantees exclusive mutable access to `self_ptr` (`::{target_ident}::{owner}`); non-null and aligned checked above."
            ));
            prelude_stmts.push(format!(
                "let __finch_self = unsafe {{ &mut *self_ptr.cast::<::{target_ident}::{owner}>() }};"
            ));
        }
        ReceiverKind::ByValue => {
            let owner = require_owner()?;
            c_params.push("self_ptr", "*mut u8");
            prelude_stmts.push(format!(
                "if self_ptr.is_null() || !self_ptr.cast::<::{target_ident}::{owner}>().is_aligned() {{ ::std::process::abort(); }}"
            ));
            prelude_stmts.push(
                "// SAFETY: Consuming receiver transfers ownership of `Box::into_raw` handle once; non-null and aligned checked above."
                    .to_string(),
            );
            prelude_stmts.push(format!(
                "let __finch_self = unsafe {{ *::std::boxed::Box::from_raw(self_ptr.cast::<::{target_ident}::{owner}>()) }};"
            ));
        }
    }

    // 2. Non-receiver parameters.
    for (idx, param) in func.params.iter().enumerate() {
        let cname = format!("arg_{idx}");
        emit_param_marshaling(
            target_ident,
            &cname,
            &param.ty,
            &mut c_params,
            &mut prelude_stmts,
            &mut call_args,
        );
    }

    // 3. Return out-parameters and C return type.
    let (c_ret_ty, ret_body) = emit_return_marshaling(&func.return_type, &mut c_params);

    // 4. Construct target Rust call expression.
    let call_expr = match (&func.owner_type, func.receiver) {
        (Some(_), ReceiverKind::SharedRef | ReceiverKind::MutRef | ReceiverKind::ByValue) => {
            format!("__finch_self.{}({})", func.item_name, call_args.join(", "))
        }
        (Some(owner), ReceiverKind::None) => {
            format!(
                "::{target_ident}::{owner}::{}({})",
                func.item_name,
                call_args.join(", ")
            )
        }
        (None, _) => {
            format!(
                "::{target_ident}::{}({})",
                func.rust_path,
                call_args.join(", ")
            )
        }
    };

    // 5. Emit the shim function.
    let _ = writeln!(out, "/// C-ABI shim for `{}`.", func.rust_path);
    let _ = writeln!(out, "///");
    let _ = writeln!(out, "/// # Safety");
    let _ = writeln!(
        out,
        "/// Caller must uphold pointer validity, span bounds, and ownership contracts in the package summary."
    );
    let _ = writeln!(out, "#[unsafe(no_mangle)]");
    let mut params = c_params.checked_declaration(package_name, summary, &c_ret_ty)?;
    let is_async = summary.execution_mode.is_async();
    let ret_sig = if is_async {
        let frame = "__finch_frame: *mut __finch_future_abi::FutureStep";
        params = if params.is_empty() {
            frame.to_string()
        } else {
            format!("{frame}, {params}")
        };
        " -> i32".to_string()
    } else if c_ret_ty == "()" {
        String::new()
    } else {
        format!(" -> {c_ret_ty}")
    };
    let _ = writeln!(
        out,
        "pub unsafe extern \"C\" fn {c_symbol}({params}){ret_sig} {{"
    );
    let _ = writeln!(
        out,
        "    match ::std::panic::catch_unwind(::std::panic::AssertUnwindSafe(|| {{"
    );
    if is_async {
        if summary.execution_mode == ExecutionMode::Tokio {
            // The thread-local guard ends before the task parks, even
            // on the cancellation path where a future destructor can run.
            let _ = writeln!(out, "        let _driver = __finch_tokio::enter();");
        }
        let _ = writeln!(
            out,
            "        // SAFETY: The runtime lends one live poll frame to this invocation."
        );
        let _ = writeln!(out, "        let frame = unsafe {{ &mut *__finch_frame }};");
        if c_ret_ty != "()" {
            let _ = writeln!(
                out,
                "        let out_scalar = frame.args.cast::<{c_ret_ty}>();"
            );
        }
        let _ = writeln!(out, "        let create = move || {{");
    }
    // Borrow/copy/consume arguments just once, before the async block.
    // Even a never-polled future must own and release transferred boxes.
    for stmt in prelude_stmts {
        let _ = writeln!(out, "        {stmt}");
    }
    if is_async {
        let _ = writeln!(out, "        async move {{");
        let _ = writeln!(out, "            let __finch_res = {call_expr}.await;");
        let _ = writeln!(out, "            let value: {c_ret_ty} = {{");
    } else {
        let _ = writeln!(out, "        let __finch_res = {call_expr};");
    }
    for line in ret_body {
        let _ = writeln!(out, "        {line}");
    }
    if is_async {
        let _ = writeln!(out, "            }};");
        if c_ret_ty != "()" {
            let _ = writeln!(
                out,
                "            // SAFETY: Record slot zero is aligned, writable and exclusive until Ready."
            );
            let _ = writeln!(out, "            unsafe {{ out_scalar.write(value) }};");
        } else {
            let _ = writeln!(out, "            let () = value;");
        }
        let _ = writeln!(out, "        }} }};");
        let _ = writeln!(
            out,
            "        // SAFETY: The call owns the inputs until this future is dropped on the same worker."
        );
        let _ = writeln!(
            out,
            "        unsafe {{ __finch_future::poll(frame, create) }}"
        );
    }
    let _ = writeln!(out, "    }})) {{");
    let _ = writeln!(out, "        ::core::result::Result::Ok(val) => val,");
    let _ = writeln!(
        out,
        "        ::core::result::Result::Err(_) => ::std::process::abort(),"
    );
    let _ = writeln!(out, "    }}");
    let _ = writeln!(out, "}}");
    let _ = writeln!(out);
    Ok(())
}

fn emit_param_marshaling(
    target_ident: &str,
    cname: &str,
    ty: &RustType,
    c_params: &mut WrapperParams,
    prelude_stmts: &mut Vec<String>,
    call_args: &mut Vec<String>,
) {
    match ty {
        RustType::I8
        | RustType::I16
        | RustType::I32
        | RustType::I64
        | RustType::U8
        | RustType::U16
        | RustType::U32
        | RustType::U64
        | RustType::Isize
        | RustType::Usize
        | RustType::F64
        | RustType::Bool => {
            c_params.push(cname, ty);
            call_args.push(cname.to_string());
        }
        RustType::StrRef => {
            c_params.push(format!("{cname}_ptr"), "*const u8");
            c_params.push(format!("{cname}_len"), "usize");
            prelude_stmts.push(
                "// SAFETY: Caller guarantees `(ptr, len)` is valid for the duration of this call."
                    .to_string(),
            );
            prelude_stmts.push(format!(
                "let {cname} = unsafe {{ __finch_str_from_parts({cname}_ptr, {cname}_len) }};"
            ));
            call_args.push(cname.to_string());
        }
        RustType::StringOwned => {
            c_params.push(format!("{cname}_ptr"), "*const u8");
            c_params.push(format!("{cname}_len"), "usize");
            prelude_stmts.push(
                "// SAFETY: Caller guarantees `(ptr, len)` is valid for copying into an owned `String`."
                    .to_string(),
            );
            prelude_stmts.push(format!(
                "let {cname} = ::std::string::String::from(unsafe {{ __finch_str_from_parts({cname}_ptr, {cname}_len) }});"
            ));
            call_args.push(cname.to_string());
        }
        RustType::ByteSliceRef => {
            c_params.push(format!("{cname}_ptr"), "*const u8");
            c_params.push(format!("{cname}_len"), "usize");
            prelude_stmts.push(
                "// SAFETY: Caller guarantees `(ptr, len)` is valid for the duration of this call."
                    .to_string(),
            );
            prelude_stmts.push(format!(
                "let {cname} = unsafe {{ __finch_bytes_from_parts({cname}_ptr, {cname}_len) }};"
            ));
            call_args.push(cname.to_string());
        }
        RustType::VecU8 => {
            c_params.push(format!("{cname}_ptr"), "*const u8");
            c_params.push(format!("{cname}_len"), "usize");
            prelude_stmts.push(
                "// SAFETY: Caller guarantees `(ptr, len)` is valid for copying into an owned `Vec<u8>`."
                    .to_string(),
            );
            prelude_stmts.push(format!(
                "let {cname} = unsafe {{ __finch_bytes_from_parts({cname}_ptr, {cname}_len) }}.to_vec();"
            ));
            call_args.push(cname.to_string());
        }
        RustType::OpaqueRef(name) => {
            c_params.push(cname, "*const u8");
            prelude_stmts.push(format!(
                "if {cname}.is_null() || !{cname}.cast::<::{target_ident}::{name}>().is_aligned() {{ ::std::process::abort(); }}"
            ));
            prelude_stmts.push(format!(
                "// SAFETY: Caller guarantees `{cname}` points to a live `::{target_ident}::{name}`; non-null and aligned checked above."
            ));
            prelude_stmts.push(format!(
                "let {cname} = unsafe {{ &*{cname}.cast::<::{target_ident}::{name}>() }};"
            ));
            call_args.push(cname.to_string());
        }
        RustType::OpaqueMutRef(name) => {
            c_params.push(cname, "*mut u8");
            prelude_stmts.push(format!(
                "if {cname}.is_null() || !{cname}.cast::<::{target_ident}::{name}>().is_aligned() {{ ::std::process::abort(); }}"
            ));
            prelude_stmts.push(format!(
                "// SAFETY: Caller guarantees exclusive mutable access to `{cname}` (`::{target_ident}::{name}`); non-null and aligned checked above."
            ));
            prelude_stmts.push(format!(
                "let {cname} = unsafe {{ &mut *{cname}.cast::<::{target_ident}::{name}>() }};"
            ));
            call_args.push(cname.to_string());
        }
        RustType::Opaque(name) => {
            c_params.push(cname, "*mut u8");
            prelude_stmts.push(format!(
                "if {cname}.is_null() || !{cname}.cast::<::{target_ident}::{name}>().is_aligned() {{ ::std::process::abort(); }}"
            ));
            prelude_stmts.push(
                "// SAFETY: Consuming handle parameter transfers ownership of `Box::into_raw` once; non-null and aligned checked above."
                    .to_string(),
            );
            prelude_stmts.push(format!(
                "let {cname} = unsafe {{ *::std::boxed::Box::from_raw({cname}.cast::<::{target_ident}::{name}>()) }};"
            ));
            call_args.push(cname.to_string());
        }
        RustType::Option(inner) => {
            c_params.push(format!("{cname}_has"), "u8");
            let mut inner_prelude = Vec::new();
            let mut inner_args = Vec::new();
            let inner_name = format!("{cname}_val");
            emit_param_marshaling(
                target_ident,
                &inner_name,
                inner,
                c_params,
                &mut inner_prelude,
                &mut inner_args,
            );
            let inner_arg = inner_args.pop().unwrap_or_else(|| inner_name.clone());
            prelude_stmts.push(format!("let {cname} = if {cname}_has == 0 {{"));
            prelude_stmts.push("    ::core::option::Option::None".to_string());
            prelude_stmts.push("} else {".to_string());
            for s in inner_prelude {
                prelude_stmts.push(format!("    {s}"));
            }
            prelude_stmts.push(format!("    ::core::option::Option::Some({inner_arg})"));
            prelude_stmts.push("};".to_string());
            call_args.push(cname.to_string());
        }
        _ => {
            // Unreachable after `inventory::resolve_exports` validation.
            c_params.push(cname, "*mut u8");
            call_args.push(cname.to_string());
        }
    }
}

fn leaf_c_type(ty: &RustType) -> Option<String> {
    match ty {
        RustType::Unit => None,
        RustType::I8
        | RustType::I16
        | RustType::I32
        | RustType::I64
        | RustType::U8
        | RustType::U16
        | RustType::U32
        | RustType::U64
        | RustType::Isize
        | RustType::Usize
        | RustType::F64
        | RustType::Bool => Some(ty.to_string()),
        RustType::StrRef | RustType::ByteSliceRef | RustType::StringOwned | RustType::VecU8 => {
            Some("FinchOwnedBuf".to_string())
        }
        RustType::Opaque(_) => Some("*mut u8".to_string()),
        _ => Some("*mut u8".to_string()),
    }
}

fn marshal_leaf_expr(ty: &RustType, val_expr: &str) -> String {
    match ty {
        RustType::StrRef => format!("__finch_into_owned_buf(({val_expr}).as_bytes().to_vec())"),
        RustType::ByteSliceRef => format!("__finch_into_owned_buf(({val_expr}).to_vec())"),
        RustType::StringOwned => format!("__finch_into_owned_buf(({val_expr}).into_bytes())"),
        RustType::VecU8 => format!("__finch_into_owned_buf({val_expr})"),
        RustType::Opaque(_) => {
            format!("::std::boxed::Box::into_raw(::std::boxed::Box::new({val_expr})).cast::<u8>()")
        }
        _ => val_expr.to_string(),
    }
}

fn emit_out_write(out_ptr: &str, ty: &RustType, val_expr: &str) -> Vec<String> {
    if matches!(ty, RustType::Unit) {
        return vec![format!("let () = {val_expr};")];
    }
    let converted = marshal_leaf_expr(ty, val_expr);
    vec![
        format!("if {out_ptr}.is_null() || !{out_ptr}.is_aligned() {{ ::std::process::abort(); }}"),
        format!(
            "// SAFETY: `{out_ptr}` was checked non-null and aligned; caller guarantees writable out-pointer."
        ),
        format!("unsafe {{ {out_ptr}.write({converted}) }};"),
    ]
}

fn emit_return_marshaling(
    ret_ty: &RustType,
    c_params: &mut WrapperParams,
) -> (String, Vec<String>) {
    match ret_ty {
        RustType::Unit => ("()".to_string(), vec!["__finch_res".to_string()]),
        RustType::I8
        | RustType::I16
        | RustType::I32
        | RustType::I64
        | RustType::U8
        | RustType::U16
        | RustType::U32
        | RustType::U64
        | RustType::Isize
        | RustType::Usize
        | RustType::F64
        | RustType::Bool => (ret_ty.to_string(), vec!["__finch_res".to_string()]),
        RustType::StrRef | RustType::ByteSliceRef | RustType::StringOwned | RustType::VecU8 => {
            c_params.push("out_ret", "*mut FinchOwnedBuf");
            let body = emit_out_write("out_ret", ret_ty, "__finch_res");
            ("()".to_string(), body)
        }
        RustType::Opaque(_) => (
            "*mut u8".to_string(),
            vec![marshal_leaf_expr(ret_ty, "__finch_res")],
        ),
        RustType::Option(inner) => {
            if let Some(c_ty) = leaf_c_type(inner) {
                c_params.push("out_some", format!("*mut {c_ty}"));
            }
            let mut body = vec!["match __finch_res {".to_string()];
            body.push("    ::core::option::Option::Some(v) => {".to_string());
            for line in emit_out_write("out_some", inner, "v") {
                body.push(format!("        {line}"));
            }
            body.push("        1u8".to_string());
            body.push("    }".to_string());
            body.push("    ::core::option::Option::None => 0u8,".to_string());
            body.push("}".to_string());
            ("u8".to_string(), body)
        }
        RustType::Result { ok, err } => match ok.as_ref() {
            RustType::Option(ok_inner) => {
                c_params.push("out_ok_has", "*mut u8");
                if let Some(c_ty) = leaf_c_type(ok_inner) {
                    c_params.push("out_ok", format!("*mut {c_ty}"));
                }
                if let Some(e_ty) = leaf_c_type(err) {
                    c_params.push("out_err", format!("*mut {e_ty}"));
                }
                let mut body = vec!["match __finch_res {".to_string()];
                body.push("    ::core::result::Result::Ok(opt_v) => {".to_string());
                body.push(
                    "        if out_ok_has.is_null() { ::std::process::abort(); }".to_string(),
                );
                body.push("        match opt_v {".to_string());
                body.push("            ::core::option::Option::Some(v) => {".to_string());
                for line in emit_out_write("out_ok", ok_inner, "v") {
                    body.push(format!("                {line}"));
                }
                body.push(
                    "                // SAFETY: Caller guarantees `out_ok_has` is a valid writable pointer."
                        .to_string(),
                );
                body.push("                unsafe { out_ok_has.write(1u8) };".to_string());
                body.push("            }".to_string());
                body.push("            ::core::option::Option::None => {".to_string());
                body.push(
                    "                // SAFETY: Caller guarantees `out_ok_has` is a valid writable pointer."
                        .to_string(),
                );
                body.push("                unsafe { out_ok_has.write(0u8) };".to_string());
                body.push("            }".to_string());
                body.push("        }".to_string());
                body.push("        0u8".to_string());
                body.push("    }".to_string());
                body.push("    ::core::result::Result::Err(e) => {".to_string());
                for line in emit_out_write("out_err", err, "e") {
                    body.push(format!("        {line}"));
                }
                body.push("        1u8".to_string());
                body.push("    }".to_string());
                body.push("}".to_string());
                ("u8".to_string(), body)
            }
            _ => {
                if let Some(ok_ty) = leaf_c_type(ok) {
                    c_params.push("out_ok", format!("*mut {ok_ty}"));
                }
                if let Some(err_ty) = leaf_c_type(err) {
                    c_params.push("out_err", format!("*mut {err_ty}"));
                }
                let mut body = vec!["match __finch_res {".to_string()];
                body.push("    ::core::result::Result::Ok(v) => {".to_string());
                for line in emit_out_write("out_ok", ok, "v") {
                    body.push(format!("        {line}"));
                }
                body.push("        0u8".to_string());
                body.push("    }".to_string());
                body.push("    ::core::result::Result::Err(e) => {".to_string());
                for line in emit_out_write("out_err", err, "e") {
                    body.push(format!("        {line}"));
                }
                body.push("        1u8".to_string());
                body.push("    }".to_string());
                body.push("}".to_string());
                ("u8".to_string(), body)
            }
        },
        _ => ("()".to_string(), vec!["let _ = __finch_res;".to_string()]),
    }
}

fn param_uses_bytes_or_str(ty: &RustType) -> bool {
    match ty {
        RustType::StrRef | RustType::StringOwned | RustType::ByteSliceRef | RustType::VecU8 => true,
        RustType::Option(inner) => param_uses_bytes_or_str(inner),
        _ => false,
    }
}

fn param_uses_str(ty: &RustType) -> bool {
    match ty {
        RustType::StrRef | RustType::StringOwned => true,
        RustType::Option(inner) => param_uses_str(inner),
        _ => false,
    }
}

fn read_package_name_from_dir(dir: &Path) -> Option<String> {
    let content = fs::read_to_string(dir.join("Cargo.toml")).ok()?;
    let val: toml::Value = toml::from_str(&content).ok()?;
    val.get("package")?
        .get("name")?
        .as_str()
        .map(ToString::to_string)
}

fn toml_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

#[cfg(test)]
mod tests {
    use finch_abi::SupportedTarget;

    use super::*;
    use crate::inventory::{ExtractContext, parse_rust_source, resolve_exports};
    use crate::manifest::FinchManifest;
    use crate::naming::map_package_names;

    #[test]
    fn emits_catch_unwind_empty_span_drop_typedesc_and_conditional_send_sync() {
        let src = r#"
pub struct Handle {
    data: i64,
}

pub struct LocalOnly {
    ptr: *const u8,
}

pub enum MyErr {
    Bad,
}

impl Handle {
    pub fn new(input: &str) -> Result<Self, MyErr> {
        if input.is_empty() {
            Err(MyErr::Bad)
        } else {
            Ok(Self { data: input.len() as i64 })
        }
    }

    pub fn score(&self, bytes: &[u8]) -> i64 {
        self.data + bytes.len() as i64
    }
}

impl LocalOnly {
    pub fn make() -> Self {
        Self { ptr: core::ptr::null() }
    }
}

pub fn first_word(input: &str) -> Option<String> {
    input.split_whitespace().next().map(str::to_owned)
}
"#;
        let toml = r#"
[package]
name = "app"
version = "0.1.0"

[rust.demo]
path = "../demo"
exports = ["Handle::new", "Handle::score", "LocalOnly::make", "first_word"]
send_types = ["Handle"]
"#;
        let (m, target) = FinchManifest::parse_str(toml, Some("aarch64-apple-darwin")).unwrap();
        let inv = parse_rust_source("demo", src, &ExtractContext::new(target, [])).unwrap();
        let resolved = resolve_exports("demo", &m.rust["demo"], &inv).unwrap();
        let mapped = map_package_names(&resolved, &m.rust["demo"]).unwrap();
        let summary = BindingPackageSummary::build(&resolved, &mapped, target).unwrap();

        let mut wrong = summary.clone();
        // One scalar in place of a string's pointer and length must fail
        // before the wrapper crate is written, even when the name matches.
        let first_word = wrong
            .functions
            .iter_mut()
            .find(|f| f.rust_path == "first_word")
            .unwrap();
        first_word.params[0].finch_type = crate::inventory::FinchType::Int;
        let mismatch =
            generate_shim_crate(&m.rust["demo"], &mapped, &wrong, &ShimGenOptions::default());
        assert!(matches!(
            mismatch,
            Err(crate::BindgenError::InvalidContract { .. })
        ));

        let generated = generate_shim_crate(
            &m.rust["demo"],
            &mapped,
            &summary,
            &ShimGenOptions {
                finch_abi_path: Some(PathBuf::from("/path/to/finch-abi")),
                ..Default::default()
            },
        )
        .unwrap();

        assert!(
            generated
                .cargo_toml
                .contains("crate-type = [\"staticlib\"]")
        );
        assert!(generated.cargo_toml.contains("finch-abi"));

        // Panic abort guard & empty span check.
        assert!(generated.lib_rs.contains("std::panic::catch_unwind"));
        assert!(generated.lib_rs.contains("std::process::abort()"));
        assert!(generated.lib_rs.contains("if len == 0 {"));
        assert!(generated.lib_rs.contains("core::str::from_utf8"));

        // Destructor & TypeDesc statics.
        assert!(
            generated
                .lib_rs
                .contains("pub unsafe extern \"C\" fn __finch_rust_demo_Handle_drop(ptr: *mut u8)")
        );
        assert!(
            generated
                .lib_rs
                .contains("pub static __FINCH_TYPEDESC_DEMO_HANDLE: ::finch_abi::TypeDesc")
        );
        assert!(
            generated
                .lib_rs
                .contains("pub unsafe extern \"C\" fn __finch_rust_demo_free_buf")
        );

        // Send + Sync assertion ONLY for `Handle`, NOT for `LocalOnly` or `MyErr`.
        assert!(
            generated
                .lib_rs
                .contains("__finch_assert_send_sync::<::finch_target::Handle>")
        );
        assert!(
            !generated
                .lib_rs
                .contains("__finch_assert_send_sync::<::finch_target::LocalOnly>")
        );
        assert!(
            !generated
                .lib_rs
                .contains("__finch_assert_send_sync::<::finch_target::MyErr>")
        );

        // Hardened UB guards: slice length bound, Vec::from_raw_parts invariant,
        // pointer alignment checks, and Stacked/Tree-Borrows-clean ManuallyDrop order.
        assert!(
            generated
                .lib_rs
                .contains("if ptr.is_null() || len > isize::MAX as usize {")
        );
        assert!(
            generated
                .lib_rs
                .contains("if len > cap || cap > isize::MAX as usize {")
        );
        assert!(generated.lib_rs.contains(".is_aligned()"));
        assert!(generated.lib_rs.contains(
            "let len = md.len();\n    let cap = md.capacity();\n    let ptr = md.as_mut_ptr();"
        ));
        let _ = SupportedTarget::MacOsArm64;
    }

    #[test]
    fn ffi_guard_classifiers_enforce_slice_and_vec_invariants() {
        assert_eq!(classify_ffi_slice_parts(true, 0), FfiSliceDecision::Empty);
        assert_eq!(classify_ffi_slice_parts(false, 0), FfiSliceDecision::Empty);
        assert_eq!(
            classify_ffi_slice_parts(true, 1),
            FfiSliceDecision::AbortInvalid
        );
        assert_eq!(
            classify_ffi_slice_parts(false, (isize::MAX as usize) + 1),
            FfiSliceDecision::AbortInvalid
        );
        assert_eq!(
            classify_ffi_slice_parts(false, 16),
            FfiSliceDecision::ValidNonEmpty
        );

        assert_eq!(classify_free_buf_args(true, 0, 0), FreeBufDecision::NoOp);
        assert_eq!(classify_free_buf_args(true, 10, 10), FreeBufDecision::NoOp);
        assert_eq!(classify_free_buf_args(false, 0, 0), FreeBufDecision::NoOp);
        assert_eq!(
            classify_free_buf_args(false, 8, 4),
            FreeBufDecision::AbortInvalid
        );
        assert_eq!(
            classify_free_buf_args(false, 0, (isize::MAX as usize) + 1),
            FreeBufDecision::AbortInvalid
        );
        assert_eq!(
            classify_free_buf_args(false, 5, 8),
            FreeBufDecision::FreeVec
        );
    }
}
