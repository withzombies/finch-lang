//! The runtime enters native code through a single `i32(void*)` signature.
//! Store the flat C arguments in word slots, then have the thunk reload
//! each at its exact width. Output pointers already point into the caller.
//! All entry points join before this fixed stack frame can go away.

use cranelift_codegen::ir::{Block, InstBuilder, Value, condcodes::IntCC, types};
use cranelift_frontend::FunctionBuilder;
use cranelift_module::FuncId;
use finch_abi::symbols;
use finch_mir::ir::{RustExecution, RustFunctionAbi};

use super::parameter;
use crate::error::CodegenError;
use crate::isa::default_call_conv;
use crate::layout::PTR_CLIF_TYPE;
use crate::lower::ModuleCodegen;
use crate::lower::emit::{ClifOutput, build_local, call, load, load_ptr, signature, store};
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
    cancel: Option<Block>,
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
        store(fb, value, record, offset(i));
    }
    let entry_id = thunk(fl.cg, name, target, abi)?;
    let function = fl.func_addr(fb, entry_id);
    let bridge = match abi.execution {
        RustExecution::Async | RustExecution::Tokio => symbols::RT_FFI_CALL_ASYNC,
        RustExecution::Blocking => symbols::RT_FFI_CALL_JOINED,
        RustExecution::Direct => symbols::RT_FFI_CALL,
    };
    let status = fl.runtime_value(fb, bridge, &[function, record])?;
    // Cancellation has no initialized scalar, result tag or out-parameters.
    // Jump to MIR's unpin and cleanup edge before reading any of them.
    if abi.execution.is_async()
        && let Some(landing) = cancel
    {
        let interrupted = fb.ins().icmp_imm_s(
            IntCC::Equal,
            status,
            i64::from(finch_abi::future::CANCELLED),
        );
        let returned = fb.create_block();
        fb.ins().brif(interrupted, landing, &[], returned, &[]);
        fb.switch_to_block(returned);
    }
    fb.ins().trapnz(status, TRAP_INVALID_CALL_STATUS);
    Ok(abi
        .result
        .map(|slot| load(fb, parameter(slot).value_type, record, 0)))
}

fn offset(index: usize) -> usize {
    (index + 1) * WORD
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
    let conv = default_call_conv(cg.target);
    let sig = signature(conv, &[PTR_CLIF_TYPE], &[types::I32]);
    let module = &mut cg.object_module;
    let output = &mut ClifOutput::Skip;
    let id = build_local(module, &symbol, sig, output, |module, fb, args| {
        let context = args[0];
        let mut arguments = Vec::with_capacity(abi.params.len() + 1);
        let record = if abi.execution.is_async() {
            arguments.push(context);
            // FutureStep.args is the first field of the C ABI.
            load_ptr(fb, context, 0)
        } else {
            context
        };
        for (index, slot) in abi.params.iter().enumerate() {
            let ty = parameter(*slot).value_type;
            arguments.push(load(fb, ty, record, offset(index)));
        }
        let inst = call(module, fb, target, &arguments);
        let result = fb.inst_results(inst).first().copied();
        let status = match result {
            Some(status) if abi.execution.is_async() => status,
            result => {
                if let Some(value) = result {
                    store(fb, value, record, 0);
                }
                fb.ins().iconst(types::I32, 0)
            }
        };
        fb.ins().return_(&[status]);
        Ok(())
    })?;
    cg.rust_thunks.insert(name.to_owned(), id);
    Ok(id)
}
