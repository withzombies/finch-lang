//! Cranelift native object code generation, runtime descriptor emission, and
//! host platform linker driver for Finch (`aarch64-apple-darwin` primary,
//! `aarch64-unknown-linux-gnu`, `x86_64-unknown-linux-gnu`).
//!
//! See `guide/src/getting-started.md#running-single-file-scripts-with-finchc`, historical design archive: `book/cranelift.md`, historical design archive: `book/mir.md`, `guide/src/stdlib/intro.md#value-vs-reference-semantics`,
//! and `guide/src/json-and-rust-interop.md#importing-rust-crates-via-finchtoml` for design specifications.

pub mod abi;
pub mod descriptors;
pub mod error;
pub mod isa;
#[cfg(any(kani, feature = "kani-check"))]
pub mod kani_proofs;
pub mod layout;
pub mod link;
pub mod lower;
pub mod packed;

pub use abi::{EntryMode, FuncAbi, FuncAbiMode, OutcomeAllocation, compute_func_abi};
pub use descriptors::DescriptorTable;
pub use error::{CodegenError, LinkError};
pub use finch_abi::SupportedTarget;
pub use isa::{
    OptLevel, build_isa, build_object_module, default_call_conv, host_target, target_triple,
    validate_os_arch, validate_target_triple,
};
pub use layout::{
    ClassLayout, EnumLayout, EnumVariantLayout, FieldLayout, LayoutCache, StorageRepr,
    StructLayout, TypeLayout,
};
pub use link::{LinkOptions, LinkedExecutable, link_executable, link_objects};
pub use lower::{CodegenOptions, CompiledObject, ModuleCodegen};
pub use packed::{packed_object, packed_symbols, packed_table};

use finch_mir::{MirModule, VerifiedModule};

/// Compiles the immutable result of HIR lowering. Verification already ran
/// after the final MIR pass, so lowering can start immediately.
pub fn compile_verified(
    module: &VerifiedModule,
    options: &CodegenOptions,
) -> Result<CompiledObject, CodegenError> {
    ModuleCodegen::compile(module.as_module(), options)
}

/// Checks handwritten or modified MIR before generating native code.
pub fn compile_module(
    module: &MirModule,
    options: &CodegenOptions,
) -> Result<CompiledObject, CodegenError> {
    finch_mir::verify_module(module).map_err(|errors| {
        CodegenError::MirVerification(
            errors
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
    })?;
    ModuleCodegen::compile(module, options)
}

/// Lowers `module` to verified Cranelift IR and returns a deterministic CLIF text dump
/// suitable for snapshot testing and `finchc dump-clif`.
pub fn dump_clif(module: &MirModule) -> Result<String, CodegenError> {
    let options = CodegenOptions::host()?.with_capture_clif(true);
    dump_clif_with_options(module, &options)
}

/// Lowers `module` with explicit [`CodegenOptions`] and returns its verified CLIF text dump.
pub fn dump_clif_with_options(
    module: &MirModule,
    options: &CodegenOptions,
) -> Result<String, CodegenError> {
    let mut opts = options.clone();
    opts.capture_clif = true;
    let compiled = compile_module(module, &opts)?;
    Ok(compiled.clif_ir.unwrap_or_default())
}
