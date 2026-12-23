//! Put the stack check *before* a native body allocates its frame.
//!
//! A MIR local-size estimate misses spills, outgoing arguments and saved
//! registers. Compile first and read Cranelift's final frame layout. A
//! bounded call tree can run in the caller's reserve. All other Finch entries
//! keep their declared signature and check the measured size first.

use std::collections::HashMap;

use cranelift_codegen::binemit::Reloc;
use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{
    AbiParam, InstBuilder, MemFlagsData, Signature, StackSlotData, StackSlotKind, types,
};
use cranelift_codegen::{Context, verify_function};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_module::{FuncId, Linkage, Module, ModuleReloc, ModuleRelocTarget};
use cranelift_object::ObjectModule;
use finch_abi::{status::STACK_ENTRY_RESERVE, symbols};
use finch_mir::{MirCallee, MirModule, TerminatorKind};

use crate::abi::known_runtime_signature;
use crate::error::CodegenError;
use crate::layout::PTR_CLIF_TYPE as PTR;

#[cfg(test)]
mod tests;

fn error(e: impl std::fmt::Display) -> CodegenError {
    CodegenError::Module(e.to_string())
}

/// Both supported ABIs reserve at most two extra words for linkage
/// (saved FP and LR on arm64, saved rbp and the call return PC on x64).
/// Finch uses normal calls, never Cranelift's callee-pop tail convention.
fn frame_size(ctx: &Context) -> Result<usize, CodegenError> {
    let layout = ctx
        .compiled_code()
        .and_then(|code| code.buffer.frame_layout())
        .ok_or_else(|| error("missing machine frame layout"))?;
    Ok(layout.frame_to_fp_offset as usize + 16)
}

/// Lower callees first so a caller can reuse their measured stack
/// bounds. Missing, indirect and cyclic dependencies retain a check.
/// Keep the walk iterative for long chains of forwarding functions.
pub(super) fn callee_first(mir: &MirModule) -> Vec<usize> {
    let mut seen = vec![false; mir.functions.len()];
    let mut order = Vec::with_capacity(seen.len());
    let mut pending = Vec::new();
    for root in 0..seen.len() {
        pending.push((root, false));
        while let Some((index, returning)) = pending.pop() {
            if returning {
                order.push(index);
                continue;
            }
            if std::mem::replace(&mut seen[index], true) {
                continue;
            }
            pending.push((index, true));
            for block in &mir.functions[index].blocks {
                if let Some(term) = &block.terminator
                    && let TerminatorKind::Call {
                        callee: MirCallee::Direct(target),
                        ..
                    } = &term.kind
                    && seen.get(target.index()) == Some(&false)
                {
                    pending.push((target.index(), false));
                }
            }
        }
    }
    order
}

#[derive(Default)]
pub(super) struct FrameCosts {
    bounds: HashMap<FuncId, usize>,
    /// The return addresses in each checked entry. The last one is where it
    /// resumes after its stack has grown.
    entries: HashMap<FuncId, Vec<u32>>,
}

impl FrameCosts {
    pub(super) fn entry_calls(&self, entry: FuncId) -> &[u32] {
        self.entries.get(&entry).map_or(&[], Vec::as_slice)
    }

    /// Account for every machine call, including ones introduced by the
    /// backend. On arm64 the BL relocation occupies the last four bytes
    /// before the return PC. On x64 this is the displacement of CALL rel32.
    /// Other forms, including indirect calls, need a guard.
    fn bound(&self, id: FuncId, ctx: &Context, frame: usize) -> Option<usize> {
        let code = ctx.compiled_code()?;
        let mut direct = code.buffer.relocs().iter().filter(|r| {
            matches!(
                r.kind,
                Reloc::Arm64Call | Reloc::X86CallPCRel4 | Reloc::X86CallPLTRel4
            )
        });
        let mut deepest = 0;
        for call in code.buffer.call_sites() {
            let reloc = direct.next()?;
            let displacement = if reloc.kind == Reloc::Arm64Call {
                0
            } else {
                -4
            };
            if reloc.offset.checked_add(4)? != call.ret_addr || reloc.addend != displacement {
                return None;
            }
            let target = ModuleReloc::from_mach_reloc(reloc, &ctx.func, id);
            let ModuleRelocTarget::User {
                namespace: 0,
                index,
            } = target.name
            else {
                return None;
            };
            let child = self.bounds.get(&FuncId::from_u32(index))?;
            deepest = deepest.max(*child);
        }
        if direct.next().is_some() {
            return None;
        }
        let total = frame.checked_add(deepest)?;
        (total <= STACK_ENTRY_RESERVE).then_some(total)
    }
}

/// The public id remains the call target, including in witnesses, stored
/// functions and thunks. DWARF needs the id of the actual instruction body.
pub(super) fn define(
    module: &mut ObjectModule,
    entry: FuncId,
    ctx: &mut Context,
    costs: &mut FrameCosts,
) -> Result<FuncId, CodegenError> {
    ctx.compile(module.isa(), &mut Default::default())
        .map_err(|e| error(e.inner))?;
    let bytes = frame_size(ctx)?;
    let code = ctx
        .compiled_code()
        .ok_or_else(|| error("missing compiled body"))?;
    let buffer = &code.buffer;
    let body = if let Some(total) = costs.bound(entry, ctx, bytes) {
        costs.bounds.insert(entry, total);
        entry
    } else {
        module
            .declare_anonymous_function(&ctx.func.signature)
            .map_err(error)?
    };

    // This is the object backend's relocation step. The choice of id is
    // made after register allocation, so retain the measured machine code
    // instead of compiling it again. Finch emits its DWARF separately.
    let relocs: Vec<_> = buffer
        .relocs()
        .iter()
        .map(|reloc| ModuleReloc::from_mach_reloc(reloc, &ctx.func, body))
        .collect();
    module
        .define_function_bytes(body, u64::from(buffer.alignment), buffer.data(), &relocs)
        .map_err(error)?;
    if body != entry {
        let calls = checked_entry(module, entry, body, &ctx.func.signature, bytes)?;
        costs.entries.insert(entry, calls);
    }
    Ok(body)
}

fn runtime_import(
    module: &mut ObjectModule,
    sig: &Signature,
    name: &str,
) -> Result<FuncId, CodegenError> {
    let signature = known_runtime_signature(name, sig.call_conv)
        .ok_or_else(|| error(format!("missing runtime signature for {name}")))?;
    module
        .declare_function(name, Linkage::Import, &signature)
        .map_err(error)
}

/// The gate itself has to fit before it can check anything. The resume
/// adapter starts on a new segment, so its exact size goes in the request.
fn finish(module: &mut ObjectModule, id: FuncId, ctx: &mut Context) -> Result<usize, CodegenError> {
    verify_function(&ctx.func, module.isa()).map_err(|e| error(e.to_string()))?;
    module.define_function(id, ctx).map_err(error)?;
    frame_size(ctx)
}

// Finch passes scalars and pointers. A slot holds one of either, aligned
// for every possible scalar. On the cold path the adapter reads all the
// argument slots and then reuses slot zero for the direct return value.
fn slot(index: usize) -> i32 {
    (index * 8) as i32
}

fn checked_entry(
    module: &mut ObjectModule,
    entry: FuncId,
    body: FuncId,
    sig: &Signature,
    bytes: usize,
) -> Result<Vec<u32>, CodegenError> {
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
    let room = runtime_import(module, sig, symbols::RT_STACK_REMAINING)?;
    let grow = runtime_import(module, sig, symbols::RT_STACK_CALL)?;
    let (adapter, adapter_size) = resume_adapter(module, body, sig)?;
    let mut ctx = module.make_context();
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
        let room_ref = module.declare_func_in_func(room, fb.func);
        let call = fb.ins().call(room_ref, &[]);
        let available = fb.inst_results(call)[0];
        let fits = fb
            .ins()
            .icmp_imm_s(IntCC::UnsignedGreaterThanOrEqual, available, bytes as i64);
        fb.ins().brif(fits, direct, &[], extend, &[]);

        fb.switch_to_block(direct);
        let target = module.declare_func_in_func(body, fb.func);
        let result = fb.ins().call(target, &args);
        let values = fb.inst_results(result).to_vec();
        fb.ins().return_(&values);

        fb.switch_to_block(extend);
        let packet = fb.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot,
            (words * 8) as u32,
            3,
        ));
        for (index, arg) in args.into_iter().enumerate() {
            fb.ins().stack_store(PTR, arg, packet, slot(index));
        }
        let data = fb.ins().stack_addr(PTR, packet, 0);
        let resume = module.declare_func_in_func(adapter, fb.func);
        let thunk = fb.ins().func_addr(PTR, resume);
        let size = fb.ins().iconst(PTR, (bytes + adapter_size) as i64);
        let grow_ref = module.declare_func_in_func(grow, fb.func);
        fb.ins().call(grow_ref, &[size, thunk, data]);
        if let Some(ret) = sig.returns.first() {
            let value = fb.ins().stack_load(PTR, ret.value_type, packet, 0);
            fb.ins().return_(&[value]);
        } else {
            fb.ins().return_(&[]);
        }
        fb.seal_all_blocks();
        fb.finalize(module.target_config());
    }
    if finish(module, entry, &mut ctx)? > STACK_ENTRY_RESERVE {
        return Err(error(
            "machine stack entry exceeds the caller's reserved space",
        ));
    }
    // The cold block with the growth call comes last in the machine code.
    let mut calls: Vec<_> = ctx.compiled_code().map_or_else(Vec::new, |code| {
        code.buffer.call_sites().map(|call| call.ret_addr).collect()
    });
    calls.sort_unstable();
    Ok(calls)
}

fn resume_adapter(
    module: &mut ObjectModule,
    body: FuncId,
    sig: &Signature,
) -> Result<(FuncId, usize), CodegenError> {
    let mut ctx = module.make_context();
    ctx.func.signature = Signature::new(sig.call_conv);
    ctx.func.signature.params.push(AbiParam::new(PTR));
    ctx.func.signature.returns.push(AbiParam::new(types::I32));
    let id = module
        .declare_anonymous_function(&ctx.func.signature)
        .map_err(error)?;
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
        let target = module.declare_func_in_func(body, fb.func);
        let call = fb.ins().call(target, &args);
        if let Some(&result) = fb.inst_results(call).first() {
            fb.ins().store(MemFlagsData::trusted(), result, data, 0);
        }
        let ok = fb.ins().iconst(types::I32, 0);
        fb.ins().return_(&[ok]);
        fb.seal_all_blocks();
        fb.finalize(module.target_config());
    }
    Ok((id, finish(module, id, &mut ctx)?))
}
