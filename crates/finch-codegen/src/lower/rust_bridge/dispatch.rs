//! The runtime enters native code through a single `i32(void*)` signature.
//! Store the flat C arguments in word slots, then have the thunk reload
//! each at its exact width. Output pointers already point into the caller.
//! Both entry points join before this fixed stack frame can go away.

use cranelift_codegen::ir::{AbiParam, InstBuilder, MemFlagsData, Signature, Type, Value, types};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_module::{FuncId, Linkage, Module};
use finch_abi::symbols;
use finch_mir::ir::RustFunctionAbi;

use super::parameter;
use crate::error::CodegenError;
use crate::isa::default_call_conv;
use crate::layout::PTR_CLIF_TYPE;
use crate::lower::ModuleCodegen;
use crate::lower::emit::{ClifOutput, define_checked};
use crate::lower::func::FuncLowering;
use crate::lower::term::TRAP_INVALID_CALL_STATUS;

const WORD: usize = 8;

pub(super) fn invoke(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    name: &str,
    target: FuncId,
    abi: &RustFunctionAbi,
    args: &[Value],
    ret: Option<Type>,
) -> Result<Option<Value>, CodegenError> {
    // Slot zero is the scalar return, or unused for a void signature.
    let bytes = (args.len() + 1) * WORD;
    if bytes > i32::MAX as usize {
        return Err(CodegenError::Module(format!(
            "Rust call record too large for `{name}`"
        )));
    }
    let (_, record) = FuncLowering::alloc_temp_slot(fb, bytes, WORD);
    for (i, &value) in args.iter().enumerate() {
        fb.ins()
            .store(MemFlagsData::trusted(), value, record, offset(i));
    }
    let entry_id = thunk(fl.cg, name, target, abi)?;
    let entry = fl.func_ref(fb, entry_id);
    let function = fb.ins().func_addr(PTR_CLIF_TYPE, entry);
    let bridge = fl.runtime_func_ref(
        fb,
        if abi.blocking {
            symbols::RT_FFI_CALL_JOINED
        } else {
            symbols::RT_FFI_CALL
        },
    )?;
    let call = fb.ins().call(bridge, &[function, record]);
    let status = fb.inst_results(call)[0];
    // A failed dispatch has no initialized result or out-parameters.
    fb.ins().trapnz(status, TRAP_INVALID_CALL_STATUS);
    Ok(ret.map(|ty| fb.ins().load(ty, MemFlagsData::trusted(), record, 0)))
}

fn offset(index: usize) -> i32 {
    ((index + 1) * WORD) as i32
}

fn thunk(
    cg: &mut ModuleCodegen<'_>,
    name: &str,
    target: FuncId,
    abi: &RustFunctionAbi,
) -> Result<FuncId, CodegenError> {
    if let Some(&id) = cg.rust_thunks.get(name) {
        return Ok(id);
    }
    let symbol = format!("__finch_dispatch_{name}");
    let mut sig = Signature::new(default_call_conv(cg.target));
    sig.params.push(AbiParam::new(PTR_CLIF_TYPE));
    sig.returns.push(AbiParam::new(types::I32));
    let module = &mut cg.object_module;
    let id = module
        .declare_function(&symbol, Linkage::Local, &sig)
        .map_err(|e| CodegenError::Module(e.to_string()))?;
    let mut ctx = module.make_context();
    ctx.func.signature = sig;
    let mut builder = FunctionBuilderContext::new();
    {
        let mut fb = FunctionBuilder::new(&mut ctx.func, &mut builder);
        let entry = fb.create_block();
        fb.append_block_params_for_function_params(entry);
        fb.switch_to_block(entry);
        fb.seal_block(entry);
        let record = fb.block_params(entry)[0];
        let arguments: Vec<_> = abi
            .params
            .iter()
            .enumerate()
            .map(|(i, &slot)| {
                fb.ins().load(
                    parameter(slot).value_type,
                    MemFlagsData::trusted(),
                    record,
                    offset(i),
                )
            })
            .collect();
        let rust_fn = module.declare_func_in_func(target, fb.func);
        let call = fb.ins().call(rust_fn, &arguments);
        if let Some(&value) = fb.inst_results(call).first() {
            fb.ins().store(MemFlagsData::trusted(), value, record, 0);
        }
        let ok = fb.ins().iconst(types::I32, 0);
        fb.ins().return_(&[ok]);
        fb.finalize(module.target_config());
    }
    define_checked(module, id, symbol, &mut ctx, &mut ClifOutput::Skip)?;
    cg.rust_thunks.insert(name.to_owned(), id);
    Ok(id)
}
