//! Adapt ordinary Finch MIR values to the flat C ABI emitted by finch-bindgen.
//! Only imports identified by the binding summary enter this path. Other
//! foreign declarations retain their declared calling convention.

mod arguments;
mod dispatch;
mod results;

use cranelift_codegen::ir::{AbiParam, Block, InstBuilder, Signature, Type, Value, types};
use cranelift_frontend::FunctionBuilder;
use finch_diagnostics::Span;
use finch_mir::{
    MirType,
    ir::{RustFunctionAbi, RustSlot},
};

use super::ModuleCodegen;
use super::func::{FuncLowering, LoweredValue};
use crate::error::CodegenError;
use crate::isa::default_call_conv;
use crate::layout::{EnumLayout, StorageRepr};

#[allow(clippy::too_many_arguments)]
pub(super) fn lower(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    name: &str,
    abi: &RustFunctionAbi,
    args: &[(LoweredValue, MirType)],
    result: &MirType,
    cancel: Option<Block>,
    span: Span,
) -> Result<LoweredValue, CodegenError> {
    let mut argv = arguments::marshal(fl, fb, abi, args, span)?;
    let output = results::Output::prepare(fl, fb, result, &mut argv)?;
    let returned = call(fl, fb, name, &argv, output.return_type(), cancel)?;
    output.finish(fl, fb, returned, abi.free_buffer.as_deref())
}

/// Use the exact signature supplied by the generated binding. On Apple
/// AArch64 the caller is responsible for extending narrow integers.
pub(super) fn declare(
    cg: &mut ModuleCodegen<'_>,
    name: &str,
    abi: &RustFunctionAbi,
) -> Result<(), CodegenError> {
    let conv = default_call_conv(cg.target);
    let mut sig = Signature::new(conv);
    // An async export takes an extra poll frame. The status replaces
    // the scalar C return, which the wrapper writes to call-record slot 0.
    if abi.execution.is_async() {
        sig.params.push(parameter(RustSlot::Pointer));
        sig.returns.push(parameter(RustSlot::I32));
    } else {
        sig.returns.extend(abi.result.map(parameter));
    }
    sig.params.extend(abi.params.iter().copied().map(parameter));
    cg.declare_import(name, &sig)?;
    if let Some(free) = &abi.free_buffer {
        let mut release = Signature::new(conv);
        release
            .params
            .extend([RustSlot::Pointer, RustSlot::U64, RustSlot::U64].map(parameter));
        cg.declare_import(free, &release)?;
    }
    Ok(())
}

fn parameter(slot: RustSlot) -> AbiParam {
    use RustSlot::*;
    match slot {
        I8 => AbiParam::new(types::I8).sext(),
        I16 => AbiParam::new(types::I16).sext(),
        U8 | Bool => AbiParam::new(types::I8).uext(),
        U16 => AbiParam::new(types::I16).uext(),
        I32 | U32 => AbiParam::new(types::I32),
        I64 | U64 => AbiParam::new(types::I64),
        F64 => AbiParam::new(types::F64),
        Pointer => AbiParam::new(crate::layout::PTR_CLIF_TYPE),
    }
}

fn call(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    name: &str,
    args: &[Value],
    ret: Option<Type>,
    cancel: Option<Block>,
) -> Result<Option<Value>, CodegenError> {
    let invalid =
        || CodegenError::Module(format!("generated Rust signature mismatch for `{name}`"));
    let id = fl.cg.extern_funcs.get(name).copied().ok_or_else(invalid)?;
    if let Some(abi) = fl.cg.mir.rust_functions.get(name) {
        if abi
            .params
            .iter()
            .map(|&slot| parameter(slot).value_type)
            .ne(args.iter().map(|&v| fb.func.dfg.value_type(v)))
            || abi.result.map(|slot| parameter(slot).value_type) != ret
        {
            return Err(invalid());
        }
        return dispatch::invoke(fl, fb, name, id, abi, args, cancel);
    }
    let fref = fl.func_ref(fb, id);
    let sig = &fb.func.dfg.signatures[fb.func.dfg.ext_funcs[fref].signature];
    if sig
        .params
        .iter()
        .map(|p| p.value_type)
        .ne(args.iter().map(|&v| fb.func.dfg.value_type(v)))
        || sig.returns.iter().map(|p| p.value_type).ne(ret)
    {
        return Err(invalid());
    }
    // The only remaining call is the generated, bounded buffer deallocator.
    let inst = fb.ins().call(fref, args);
    Ok(fb.inst_results(inst).first().copied())
}

fn invalid(ty: &MirType) -> CodegenError {
    CodegenError::Module(format!("unsupported Rust wrapper layout for {ty:?}"))
}

/// The wrapper ABI has a finite set of leaf values. No arbitrary array may
/// cross as a byte slice and no Finch object layout may masquerade as Rust.
fn leaf_type(fl: &mut FuncLowering<'_, '_, '_>, ty: &MirType) -> Result<Type, CodegenError> {
    let valid = match ty {
        MirType::Int { .. } | MirType::Float64 | MirType::Bool | MirType::String => true,
        MirType::Array(elem) => **elem == MirType::u8(),
        MirType::OpaqueHandle(id) => fl
            .cg
            .mir
            .opaque_def(*id)
            .is_some_and(|d| d.rust_descriptor.is_some()),
        _ => false,
    };
    if valid && let StorageRepr::Scalar(repr) = fl.type_layout(ty).repr {
        return Ok(repr);
    }
    Err(invalid(ty))
}

/// Return the layout and whether the enum represents Optional (as opposed
/// to Result). The only empty variant is Optional.none.
fn tagged_layout(
    fl: &mut FuncLowering<'_, '_, '_>,
    ty: &MirType,
) -> Result<(EnumLayout, bool), CodegenError> {
    let MirType::Enum(id) = ty else {
        return Err(invalid(ty));
    };
    let def = fl.cg.mir.enum_def(*id).ok_or_else(|| invalid(ty))?;
    let [first, second] = def.variants.as_slice() else {
        return Err(invalid(ty));
    };
    let optional = match (first.name.as_str(), second.name.as_str()) {
        ("none", "some") if first.fields.is_empty() => true,
        ("ok", "err") if first.fields.len() == 1 => false,
        _ => return Err(invalid(ty)),
    };
    if (first.tag, second.tag) != (0, 1) || second.fields.len() != 1 {
        return Err(invalid(ty));
    }
    Ok((fl.cg.layouts.enum_layout(fl.cg.mir, *id).clone(), optional))
}
