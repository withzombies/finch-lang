//! Declare, build and complete generated functions and constants in one
//! place. CLIF text is a debug output. The verifier runs even when the
//! caller requests only native code.

use std::fmt::Display;
use std::mem::offset_of;

use cranelift_codegen::ir::{
    AbiParam, ExternalName, InstBuilder, MemFlagsData, Signature, Type, Value,
};
use cranelift_codegen::isa::CallConv;
use cranelift_codegen::{Context, verify_function};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_module::{DataDescription, DataId, FuncId, Linkage, Module};
use cranelift_object::ObjectModule;
use finch_abi::{BufferHeader, ObjHeader, UNCOUNTED};

use crate::error::CodegenError;
use crate::layout::PTR_CLIF_TYPE;

/// A direct call to `lower_function` requests one body. A module dump also
/// records names for the descriptor hooks, Finch functions and entry points.
pub(crate) enum ClifOutput<'a> {
    Skip,
    Body(&'a mut String),
    Named(&'a mut Vec<(String, String)>),
}

pub(crate) fn signature(conv: CallConv, params: &[Type], results: &[Type]) -> Signature {
    let slots = |types: &[Type]| types.iter().copied().map(AbiParam::new).collect();
    Signature {
        params: slots(params),
        returns: slots(results),
        call_conv: conv,
    }
}

/// Build and define the function `id`. The body starts in the entry block,
/// gets the parameters and must end every block it opens.
pub(crate) fn build(
    module: &mut ObjectModule,
    id: FuncId,
    symbol: impl Display,
    sig: Signature,
    output: &mut ClifOutput<'_>,
    body: impl FnOnce(&mut ObjectModule, &mut FunctionBuilder<'_>, &[Value]) -> Result<(), CodegenError>,
) -> Result<FuncId, CodegenError> {
    let mut ctx = body_of(module, sig, body)?;
    define_checked(module, id, symbol, &mut ctx, output)
}

/// [`build`] a function of the compiler that Finch code calls and that calls
/// Finch code. `passed` gets its calls.
pub(crate) fn build_passage(
    module: &mut ObjectModule,
    id: FuncId,
    symbol: impl Display,
    sig: Signature,
    output: &mut ClifOutput<'_>,
    passed: &mut Vec<CallSites>,
    body: impl FnOnce(&mut ObjectModule, &mut FunctionBuilder<'_>, &[Value]) -> Result<(), CodegenError>,
) -> Result<FuncId, CodegenError> {
    let mut ctx = body_of(module, sig, body)?;
    let mut costs = super::stack::FrameCosts::default();
    let inner = define_body(module, id, symbol, &mut ctx, output, &mut costs)?;
    let calls = ctx.compiled_code().map(|code| code.buffer.call_sites());
    let returns = calls.into_iter().flatten().map(|call| call.ret_addr);
    let entry = costs.entry_calls(id);
    passed.push(CallSites {
        function: inner,
        returns: returns.collect(),
        on_new_stack: false,
    });
    passed.extend(entry.map(|entry| CallSites {
        function: id,
        returns: entry.all.clone(),
        on_new_stack: false,
    }));
    passed.extend(
        entry
            .and_then(|entry| entry.new_stack)
            .map(|(function, at)| CallSites {
                function,
                returns: vec![at],
                on_new_stack: true,
            }),
    );
    Ok(id)
}

/// The return addresses in a function that nobody wrote.
#[derive(Debug)]
pub(crate) struct CallSites {
    pub(crate) function: FuncId,
    pub(crate) returns: Vec<u32>,
    /// It starts a function on a new stack.
    pub(crate) on_new_stack: bool,
}

fn body_of(
    module: &mut ObjectModule,
    sig: Signature,
    body: impl FnOnce(&mut ObjectModule, &mut FunctionBuilder<'_>, &[Value]) -> Result<(), CodegenError>,
) -> Result<Context, CodegenError> {
    let mut ctx = module.make_context();
    ctx.func.signature = sig;
    let mut builder = FunctionBuilderContext::new();
    let mut fb = FunctionBuilder::new(&mut ctx.func, &mut builder);
    let entry = fb.create_block();
    fb.append_block_params_for_function_params(entry);
    fb.switch_to_block(entry);
    let params = fb.block_params(entry).to_vec();
    body(module, &mut fb, &params)?;
    fb.seal_all_blocks();
    fb.finalize(module.target_config());
    Ok(ctx)
}

/// [`build`] a function that only this object file calls.
pub(crate) fn build_local(
    module: &mut ObjectModule,
    symbol: &str,
    sig: Signature,
    output: &mut ClifOutput<'_>,
    body: impl FnOnce(&mut ObjectModule, &mut FunctionBuilder<'_>, &[Value]) -> Result<(), CodegenError>,
) -> Result<FuncId, CodegenError> {
    let id = module.declare_function(symbol, Linkage::Local, &sig)?;
    build(module, id, symbol, sig, output, body)
}

/// Call `id` from a function under construction. All calls to `id` in a
/// function share one import.
pub(crate) fn call(
    module: &mut ObjectModule,
    fb: &mut FunctionBuilder<'_>,
    id: FuncId,
    args: &[Value],
) -> cranelift_codegen::ir::Inst {
    let names = fb.func.params.user_named_funcs();
    let mut imports = fb.func.dfg.ext_funcs.iter();
    let known = imports.find(|(_, import)| {
        matches!(import.name, ExternalName::User(name)
            if names.get(name).is_some_and(|name| name.index == id.as_u32()))
    });
    let reference = match known {
        Some((reference, _)) => reference,
        None => module.declare_func_in_func(id, fb.func),
    };
    fb.ins().call(reference, args)
}

/// Define a read-only constant. Without a symbol it is anonymous. The word
/// at each given offset holds the address of a function or other constant.
pub(crate) fn constant(
    module: &mut ObjectModule,
    symbol: Option<&str>,
    align: usize,
    bytes: Vec<u8>,
    functions: &[(usize, FuncId)],
    constants: &[(usize, DataId)],
) -> Result<DataId, CodegenError> {
    let id = match symbol {
        Some(symbol) => module.declare_data(symbol, Linkage::Local, false, false)?,
        None => module.declare_anonymous_data(false, false)?,
    };
    define_data(module, id, align, bytes, functions, constants)?;
    Ok(id)
}

/// A read-only buffer that lasts as long as the program and that no task owns.
///
/// Its count is `UNCOUNTED`, so retaining and releasing it write nothing and an
/// edit copies it. It can be in read-only `.data.rel.ro` / `__DATA_CONST`.
pub(crate) fn static_buffer(
    module: &mut ObjectModule,
    symbol: &str,
    descriptor: DataId,
    [length, align]: [usize; 2],
    contents: &[u8],
) -> Result<DataId, CodegenError> {
    let align = align.max(align_of::<BufferHeader>());
    let start = BufferHeader::data_offset(align);
    let mut bytes = vec![0; start];
    let mut word = |offset: usize, value: usize| {
        bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    };
    word(offset_of!(ObjHeader, count), UNCOUNTED as usize);
    word(offset_of!(BufferHeader, len), length);
    word(offset_of!(BufferHeader, cap), length);
    bytes.extend_from_slice(contents);
    let id = module.declare_data(symbol, Linkage::Local, false, false)?;
    let descriptor = [(offset_of!(ObjHeader, tagged_desc), descriptor)];
    define_data(module, id, align, bytes, &[], &descriptor)?;
    Ok(id)
}

fn define_data(
    module: &mut ObjectModule,
    id: DataId,
    align: usize,
    bytes: Vec<u8>,
    functions: &[(usize, FuncId)],
    constants: &[(usize, DataId)],
) -> Result<(), CodegenError> {
    let mut data = DataDescription::new();
    data.set_align(align as u64);
    // Zeroed bytes need this too. A Mach-O zero-fill section has no relocations.
    data.define(bytes.into_boxed_slice());
    for &(offset, function) in functions {
        let reference = module.declare_func_in_data(function, &mut data);
        data.write_function_addr(offset as u32, reference);
    }
    for &(offset, constant) in constants {
        let reference = module.declare_data_in_data(constant, &mut data);
        data.write_data_addr(offset as u32, reference, 0);
    }
    module.define_data(id, &data)?;
    Ok(())
}

/// The address of static data as a value.
pub(crate) fn data_addr(
    module: &mut ObjectModule,
    fb: &mut FunctionBuilder<'_>,
    id: DataId,
) -> Value {
    let reference = module.declare_data_in_func(id, fb.func);
    fb.ins().symbol_value(PTR_CLIF_TYPE, reference)
}

/// Load from memory that Finch owns, which is always aligned and mapped.
pub(crate) fn load(fb: &mut FunctionBuilder<'_>, ty: Type, addr: Value, offset: usize) -> Value {
    fb.ins()
        .load(ty, MemFlagsData::trusted(), addr, offset as i32)
}

pub(crate) fn load_ptr(fb: &mut FunctionBuilder<'_>, addr: Value, offset: usize) -> Value {
    load(fb, PTR_CLIF_TYPE, addr, offset)
}

pub(crate) fn store(fb: &mut FunctionBuilder<'_>, value: Value, addr: Value, offset: usize) {
    fb.ins()
        .store(MemFlagsData::trusted(), value, addr, offset as i32);
}

/// Store a constant of the given type.
pub(crate) fn store_const(
    fb: &mut FunctionBuilder<'_>,
    ty: Type,
    value: i64,
    addr: Value,
    offset: usize,
) {
    let value = fb.ins().iconst(ty, value);
    store(fb, value, addr, offset);
}

/// The address of a field, which for the first is the address of the whole.
pub(crate) fn field_addr(fb: &mut FunctionBuilder<'_>, base: Value, offset: usize) -> Value {
    if offset == 0 {
        base
    } else {
        fb.ins().iadd_imm_s(base, offset as i64)
    }
}

pub(crate) fn define_checked(
    module: &mut ObjectModule,
    id: FuncId,
    symbol: impl Display,
    ctx: &mut Context,
    output: &mut ClifOutput<'_>,
) -> Result<FuncId, CodegenError> {
    define_body(
        module,
        id,
        symbol,
        ctx,
        output,
        &mut super::stack::FrameCosts::default(),
    )?;
    Ok(id)
}

pub(super) fn define_body(
    module: &mut ObjectModule,
    id: FuncId,
    symbol: impl Display,
    ctx: &mut Context,
    output: &mut ClifOutput<'_>,
    costs: &mut super::stack::FrameCosts,
) -> Result<FuncId, CodegenError> {
    verify_function(&ctx.func, module.isa()).map_err(|err| CodegenError::ClifVerify {
        symbol: symbol.to_string(),
        details: err.to_string(),
        clif: ctx.func.display().to_string(),
    })?;

    // Capture before define_function runs Cranelift's optimization passes.
    match output {
        ClifOutput::Skip => {}
        ClifOutput::Body(text) => **text = ctx.func.display().to_string(),
        ClifOutput::Named(dumps) => {
            dumps.push((symbol.to_string(), ctx.func.display().to_string()))
        }
    }
    super::stack::define(module, id, ctx, costs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{OptLevel, build_object_module, host_target};
    use cranelift_codegen::ir::{AbiParam, InstBuilder, types};
    use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
    use cranelift_module::Linkage;

    #[test]
    fn verification_failure_keeps_the_body_when_dumps_are_off() {
        let mut module =
            build_object_module("verify", host_target().unwrap(), OptLevel::None, false)
                .expect("host object module");
        let mut ctx = module.make_context();
        let mut builder_ctx = FunctionBuilderContext::new();
        let mut fb = FunctionBuilder::new(&mut ctx.func, &mut builder_ctx);
        let bb = fb.create_block();
        fb.switch_to_block(bb);
        fb.seal_block(bb);
        fb.ins().return_(&[]);
        fb.finalize(module.target_config());
        // Give a void body a non-void signature after construction so that
        // only the verifier, independent of builder debug checks, rejects it.
        ctx.func.signature.returns.push(AbiParam::new(types::I32));
        let id = module
            .declare_function("broken", Linkage::Local, &ctx.func.signature)
            .unwrap();
        let original = ctx.func.display().to_string();

        let error = define_checked(&mut module, id, "broken", &mut ctx, &mut ClifOutput::Skip)
            .expect_err("missing return value");
        let CodegenError::ClifVerify {
            symbol,
            details,
            clif,
        } = error
        else {
            panic!("expected a CLIF verification diagnostic, got {error}");
        };
        assert_eq!(symbol, "broken");
        assert!(!details.is_empty());
        assert_eq!(clif, original);
    }
}
