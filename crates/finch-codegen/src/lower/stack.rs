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
    AbiParam, ExternalName, InstBuilder, InstructionData, MemFlagsData, Signature, SourceLoc,
    StackSlotData, StackSlotKind, types,
};
use cranelift_codegen::{Context, FinalizedMachReloc as MachReloc, verify_function};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_module::{FuncId, Linkage, Module, ModuleReloc, ModuleRelocTarget};
use cranelift_object::ObjectModule;
use finch_abi::{status::STACK_ENTRY_RESERVE, symbols};
use finch_mir::{MirCallee, MirModule, TerminatorKind};

use crate::abi::known_runtime_signature;
use crate::error::CodegenError;
use crate::layout::PTR_CLIF_TYPE as PTR;

/// Marks the call that grows the stack, whose address a trap report needs.
fn growth_site() -> SourceLoc {
    SourceLoc::new(1)
}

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

/// The return addresses in a checked entry.
#[derive(Default)]
pub(super) struct EntryCalls {
    pub(super) all: Vec<u32>,
    /// Where it resumes after its stack has grown.
    pub(super) growth: Option<u32>,
    /// The code that calls the body on a new stack, and where that returns to.
    pub(super) new_stack: Option<(FuncId, u32)>,
}

#[derive(Default)]
pub(super) struct FrameCosts {
    bounds: HashMap<FuncId, usize>,
    entries: HashMap<FuncId, EntryCalls>,
    /// What to run instead of a body whose task has to stop.
    stops: HashMap<FuncId, FuncId>,
}

impl FrameCosts {
    pub(super) fn entry_calls(&self, entry: FuncId) -> Option<&EntryCalls> {
        self.entries.get(&entry)
    }

    pub(super) fn set_stop(&mut self, entry: FuncId, stop: FuncId) {
        self.stops.insert(entry, stop);
    }

    /// Account for every machine call, including ones introduced by the
    /// backend. On arm64 the BL relocation occupies the last four bytes
    /// before the return PC. On x64 this is the displacement of CALL rel32.
    /// Runtime routines are called through a register. All other forms,
    /// including indirect calls, need a guard.
    fn bound(
        &self,
        module: &ObjectModule,
        id: FuncId,
        ctx: &Context,
        frame: usize,
    ) -> Option<usize> {
        let code = ctx.compiled_code()?;
        let mut direct = code.buffer.relocs().iter().filter(|r| {
            matches!(
                r.kind,
                Reloc::Arm64Call | Reloc::X86CallPCRel4 | Reloc::X86CallPLTRel4
            )
        });
        let mut direct = direct.by_ref().peekable();
        let (mut deepest, mut other) = (0, false);
        for call in code.buffer.call_sites() {
            let here = |reloc: &&MachReloc| reloc.offset.checked_add(4) == Some(call.ret_addr);
            let Some(reloc) = direct.next_if(here) else {
                other = true;
                continue;
            };
            let displacement = if reloc.kind == Reloc::Arm64Call {
                0
            } else {
                -4
            };
            if reloc.addend != displacement {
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
        if direct.next().is_some() || (other && !calls_only_leaves(module, id, ctx)) {
            return None;
        }
        let total = frame.checked_add(deepest)?;
        (total <= STACK_ENTRY_RESERVE).then_some(total)
    }
}

/// Routines that never run Finch code, neither a callback nor a `Drop`. A
/// bounded function can call them without a check: the runtime keeps 32 KiB
/// for its own frames below the space for a bounded call tree. With a routine
/// that calls back, two such functions could call each other without end.
const LEAVES: [&str; 3] = [
    symbols::RT_ARRAY_GET,
    symbols::RT_STRING_BYTE_AT,
    symbols::RT_RC_INC,
];

/// Whether each call through a register is to one of the [`LEAVES`]. The
/// machine code no longer shows the target, so look at all of the calls that
/// the function makes and at those that the backend added.
fn calls_only_leaves(module: &ObjectModule, id: FuncId, ctx: &Context) -> bool {
    let Some(code) = ctx.compiled_code() else {
        return false;
    };
    let func = &ctx.func;
    let added = code.buffer.relocs().iter().any(|reloc| {
        let target = ModuleReloc::from_mach_reloc(reloc, func, id).name;
        matches!(target, ModuleRelocTarget::LibCall(_))
    });
    let mut insts = func
        .layout
        .blocks()
        .flat_map(|b| func.layout.block_insts(b));
    !added
        && insts.all(|inst| match func.dfg.insts[inst] {
            InstructionData::Call { func_ref, .. } => {
                let callee = &func.dfg.ext_funcs[func_ref];
                let ExternalName::User(name) = callee.name else {
                    return false;
                };
                let target = FuncId::from_u32(func.params.user_named_funcs()[name].index);
                let target = module.declarations().get_function_decl(target);
                // The loop above has measured the calls inside the module.
                callee.colocated
                    || target
                        .name
                        .as_deref()
                        .is_some_and(|name| LEAVES.contains(&name))
            }
            data => !data.opcode().is_call(),
        })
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
    let body = if let Some(total) = costs.bound(module, entry, ctx, bytes) {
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
        let stop = costs.stops.get(&entry).copied();
        let calls = checked_entry(module, entry, body, stop, &ctx.func.signature, bytes)?;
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
    stop: Option<FuncId>,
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
    let room = runtime_import(module, sig, symbols::RT_STACK_REMAINING)?;
    let grow = runtime_import(module, sig, symbols::RT_STACK_CALL)?;
    let (adapter, adapter_size, resumes) = resume_adapter(module, body, sig)?;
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
        if let Some(stop) = stop {
            // No room can also mean that the task has to stop. Only a
            // function that can call itself asks. It is on a cold path.
            let asks = runtime_import(module, sig, symbols::RT_STACK_STOPS)?;
            let asks = module.declare_func_in_func(asks, fb.func);
            let call = fb.ins().call(asks, &[]);
            let stops = fb.inst_results(call)[0];
            let leave = fb.create_block();
            let grow = fb.create_block();
            fb.set_cold_block(leave);
            fb.set_cold_block(grow);
            fb.ins().brif(stops, leave, &[], grow, &[]);

            fb.switch_to_block(leave);
            let target = module.declare_func_in_func(stop, fb.func);
            // An actor method's body also takes its call site.
            let taken = fb.func.dfg.signatures[fb.func.dfg.ext_funcs[target].signature]
                .params
                .len();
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
        let resume = module.declare_func_in_func(adapter, fb.func);
        let thunk = fb.ins().func_addr(PTR, resume);
        let size = fb.ins().iconst(PTR, (bytes + adapter_size) as i64);
        let grow_ref = module.declare_func_in_func(grow, fb.func);
        fb.set_srcloc(growth_site());
        // Only a program that keeps its frames can be walked across stacks.
        let frame = if module.isa().flags().preserve_frame_pointers() {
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
        fb.finalize(module.target_config());
    }
    if finish(module, entry, &mut ctx)? > STACK_ENTRY_RESERVE {
        return Err(error(
            "machine stack entry exceeds the caller's reserved space",
        ));
    }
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
        new_stack: resumes.map(|at| (adapter, at)),
        all,
    })
}

fn resume_adapter(
    module: &mut ObjectModule,
    body: FuncId,
    sig: &Signature,
) -> Result<(FuncId, usize, Option<u32>), CodegenError> {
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
    let size = finish(module, id, &mut ctx)?;
    let code = ctx.compiled_code();
    let call = code.and_then(|code| code.buffer.call_sites().next());
    Ok((id, size, call.map(|call| call.ret_addr)))
}
