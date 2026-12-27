//! The entry that checks the stack, and the code that calls a body on a new one.

use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{
    AbiParam, ExtFuncData, ExternalName, FuncRef, Function, InstBuilder, MemFlagsData, Signature,
    SourceLoc, StackSlotData, StackSlotKind, UserExternalName, types,
};
use cranelift_codegen::isa::{CallConv, TargetIsa};
use cranelift_codegen::{Context, verify_function};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_module::ModuleError;
use finch_abi::{status::STACK_ENTRY_RESERVE, symbols};

use super::{Checked, Compiled, EntryCalls, FUNCTIONS, Part, Stop, code_of, error, frame_size};
use crate::abi::known_runtime_signature;
use crate::error::CodegenError;
use crate::layout::PTR_CLIF_TYPE as PTR;

/// Marks the call that grows the stack, whose address a trap report needs.
fn growth_site() -> SourceLoc {
    SourceLoc::new(1)
}

/// The name and signature of a runtime function that an entry calls.
pub(in crate::lower) fn runtime_function(
    part: Part,
    conv: CallConv,
) -> Result<(&'static str, Signature), CodegenError> {
    let name = match part {
        Part::Room => symbols::RT_STACK_REMAINING,
        Part::Grow => symbols::RT_STACK_CALL,
        Part::Stops => symbols::RT_STACK_STOPS,
        Part::Entry | Part::Body | Part::Adapter => {
            return Err(error(format!("{part:?} is not a runtime function")));
        }
    };
    let signature = known_runtime_signature(name, conv)
        .ok_or_else(|| error(format!("missing runtime signature for {name}")))?;
    Ok((name, signature))
}

fn import(
    func: &mut Function,
    namespace: u32,
    index: u32,
    signature: Signature,
    colocated: bool,
) -> FuncRef {
    let signature = func.import_signature(signature);
    let name = func.declare_imported_user_function(UserExternalName { namespace, index });
    func.import_function(ExtFuncData {
        name: ExternalName::user(name),
        signature,
        colocated,
        patchable: false,
    })
}

fn import_part(func: &mut Function, part: Part, signature: &Signature) -> FuncRef {
    let signature = signature.clone();
    import(func, Part::NAMESPACE, part as u32, signature, true)
}

fn import_runtime(func: &mut Function, part: Part) -> Result<FuncRef, CodegenError> {
    let (_, signature) = runtime_function(part, func.signature.call_conv)?;
    Ok(import(func, Part::NAMESPACE, part as u32, signature, false))
}

/// The gate itself has to fit before it can check anything. The resume
/// adapter starts on a new segment, so its exact size goes in the request.
fn finish(isa: &dyn TargetIsa, ctx: &mut Context) -> Result<usize, CodegenError> {
    verify_function(&ctx.func, isa).map_err(|e| error(e.to_string()))?;
    ctx.compile(isa, &mut Default::default())
        .map_err(|e| error(ModuleError::from(e)))?;
    frame_size(ctx)
}

// Finch passes scalars and pointers. A slot holds one of either, aligned
// for every possible scalar. On the cold path the adapter reads all the
// argument slots and then reuses slot zero for the direct return value.
fn slot(index: usize) -> i32 {
    (index * 8) as i32
}

pub(super) fn checked_entry(
    isa: &dyn TargetIsa,
    compiled: &mut Compiled,
    stop: Option<Stop>,
    sig: &Signature,
    bytes: usize,
) -> Result<EntryCalls, CodegenError> {
    let words = sig.params.len().max(1);
    if words > STACK_ENTRY_RESERVE / 8
        || sig.returns.len() > 1
        || sig
            .params
            .iter()
            .chain(&sig.returns)
            .any(|param| param.value_type.bytes() > 8)
    {
        return Err(error("unsupported Finch stack handoff signature"));
    }
    let adapter = resume_adapter(isa, sig)?;
    let adapter_size = frame_size(&adapter)?;
    let adapter_code = code_of(&adapter)?;
    compiled.code.push((Part::Adapter, adapter_code));
    compiled.checked = Some(Checked {
        body: sig.clone(),
        adapter: adapter.func.signature.clone(),
        stops: stop.is_some(),
    });
    let mut ctx = Context::new();
    ctx.func.signature = sig.clone();
    let mut builder = FunctionBuilderContext::new();
    {
        let mut fb = FunctionBuilder::new(&mut ctx.func, &mut builder);
        let start = fb.create_block();
        let direct = fb.create_block();
        let extend = fb.create_block();
        fb.set_cold_block(extend);
        fb.append_block_params_for_function_params(start);
        fb.switch_to_block(start);
        let args = fb.block_params(start).to_vec();
        let room_ref = import_runtime(fb.func, Part::Room)?;
        let call = fb.ins().call(room_ref, &[]);
        let available = fb.inst_results(call)[0];
        let fits = fb
            .ins()
            .icmp_imm_s(IntCC::UnsignedGreaterThanOrEqual, available, bytes as i64);
        fb.ins().brif(fits, direct, &[], extend, &[]);

        fb.switch_to_block(direct);
        let target = import_part(fb.func, Part::Body, sig);
        let result = fb.ins().call(target, &args);
        let values = fb.inst_results(result).to_vec();
        fb.ins().return_(&values);

        fb.switch_to_block(extend);
        if let Some(stop) = stop {
            // No room can also mean that the task has to stop. Only a
            // function that can call itself asks. It is on a cold path.
            let asks = import_runtime(fb.func, Part::Stops)?;
            let call = fb.ins().call(asks, &[]);
            let stops = fb.inst_results(call)[0];
            let leave = fb.create_block();
            let grow = fb.create_block();
            fb.set_cold_block(leave);
            fb.set_cold_block(grow);
            fb.ins().brif(stops, leave, &[], grow, &[]);

            fb.switch_to_block(leave);
            // An actor method's body also takes its call site.
            let taken = stop.signature.params.len();
            let target = import(
                fb.func,
                FUNCTIONS,
                stop.index,
                stop.signature,
                stop.colocated,
            );
            let result = fb.ins().call(target, &args[..taken]);
            let values = fb.inst_results(result).to_vec();
            fb.ins().return_(&values);
            fb.switch_to_block(grow);
        }
        let packet = fb.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot,
            (words * 8) as u32,
            3,
        ));
        for (index, arg) in args.into_iter().enumerate() {
            fb.ins().stack_store(PTR, arg, packet, slot(index));
        }
        let data = fb.ins().stack_addr(PTR, packet, 0);
        let resume = import_part(fb.func, Part::Adapter, &adapter.func.signature);
        let thunk = fb.ins().func_addr(PTR, resume);
        let size = fb.ins().iconst(PTR, (bytes + adapter_size) as i64);
        let grow_ref = import_runtime(fb.func, Part::Grow)?;
        fb.set_srcloc(growth_site());
        // Only a program that keeps its frames can be walked across stacks.
        let frame = if isa.flags().preserve_frame_pointers() {
            fb.ins().get_frame_pointer(PTR)
        } else {
            fb.ins().iconst(PTR, 0)
        };
        fb.ins().call(grow_ref, &[size, thunk, data, frame]);
        fb.set_srcloc(SourceLoc::default());
        if let Some(ret) = sig.returns.first() {
            let value = fb.ins().stack_load(PTR, ret.value_type, packet, 0);
            fb.ins().return_(&[value]);
        } else {
            fb.ins().return_(&[]);
        }
        fb.seal_all_blocks();
        fb.finalize(isa.frontend_config());
    }
    if finish(isa, &mut ctx)? > STACK_ENTRY_RESERVE {
        return Err(error(
            "machine stack entry exceeds the caller's reserved space",
        ));
    }
    compiled.code.push((Part::Entry, code_of(&ctx)?));
    let Some(code) = ctx.compiled_code() else {
        return Ok(EntryCalls::default());
    };
    let mut all: Vec<_> = code.buffer.call_sites().map(|c| c.ret_addr).collect();
    all.sort_unstable();
    let grows = code.buffer.get_srclocs_sorted().iter();
    let grows: Vec<_> = grows.filter(|range| !range.loc.is_default()).collect();
    let grows_at = |at: &u32| grows.iter().any(|r| r.start < *at && *at <= r.end);
    Ok(EntryCalls {
        growth: all.iter().copied().rfind(grows_at),
        new_stack: adapter
            .compiled_code()
            .and_then(|code| code.buffer.call_sites().next())
            .map(|call| call.ret_addr),
        all,
    })
}

fn resume_adapter(isa: &dyn TargetIsa, sig: &Signature) -> Result<Context, CodegenError> {
    let mut ctx = Context::new();
    ctx.func.signature = Signature::new(sig.call_conv);
    ctx.func.signature.params.push(AbiParam::new(PTR));
    ctx.func.signature.returns.push(AbiParam::new(types::I32));
    let mut builder = FunctionBuilderContext::new();
    {
        let mut fb = FunctionBuilder::new(&mut ctx.func, &mut builder);
        let start = fb.create_block();
        fb.append_block_params_for_function_params(start);
        fb.switch_to_block(start);
        let data = fb.block_params(start)[0];
        let args: Vec<_> = sig
            .params
            .iter()
            .enumerate()
            .map(|(index, param)| {
                fb.ins()
                    .load(param.value_type, MemFlagsData::trusted(), data, slot(index))
            })
            .collect();
        let target = import_part(fb.func, Part::Body, sig);
        let call = fb.ins().call(target, &args);
        if let Some(&result) = fb.inst_results(call).first() {
            fb.ins().store(MemFlagsData::trusted(), result, data, 0);
        }
        let ok = fb.ins().iconst(types::I32, 0);
        fb.ins().return_(&[ok]);
        fb.seal_all_blocks();
        fb.finalize(isa.frontend_config());
    }
    finish(isa, &mut ctx)?;
    Ok(ctx)
}
