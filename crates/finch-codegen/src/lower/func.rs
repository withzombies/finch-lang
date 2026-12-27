//! Per-function lowering state (`FuncLowering`), the driver that lowers one
//! function and what a function asks of its module. `places` resolves, reads
//! and writes MIR places. `scratch` hands out the reusable stack slots.

mod places;
mod scratch;

pub use places::{LocalStorage, LoweredValue, ResolvedPlace, zero_const};
pub use scratch::ScratchSlots;

use std::collections::HashMap;

use cranelift_codegen::ir::{Block as ClifBlock, Inst, InstBuilder, MemFlagsData, Value};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_module::{DataId, FuncId as ClifFuncId, Module};
use finch_abi::symbols;
use finch_diagnostics::Span;
use finch_mir::{BlockId, MirFunction, MirType};

use crate::abi::{FuncAbi, FuncAbiMode};
use crate::descriptors::emit_walk_arc_value;
use crate::error::CodegenError;
use crate::layout::{PTR_ALIGN, PTR_CLIF_TYPE, PTR_SIZE, StorageRepr, TypeLayout};
use crate::lower::emit::{
    ClifOutput, data_addr, emit_memcpy, stack_slot, store_const,
};
use crate::lower::report::{Report, Written};
use crate::lower::stack::Body;
use crate::lower::{ModuleCodegen, ModuleSlot, stmt, term};

/// Active lowering context for a single [`MirFunction`].
pub struct FuncLowering<'a, 'b, 'c> {
    pub cg: &'a mut ModuleCodegen<'b>,
    pub mir_fn: &'c MirFunction,
    pub abi: FuncAbi,
    pub blocks: Vec<ClifBlock>,
    pub locals: Vec<LocalStorage>,
    /// Implicit `sret` pointer (`Direct` mode with composite return).
    pub sret_ptr: Option<Value>,
    /// Implicit `outcome_ptr: *mut OutcomeHeader` (`ThreeExit` mode).
    pub outcome_ptr: Option<Value>,
    /// The word that the loops of this function test, if it has any.
    pub poll_word: Option<Value>,
    /// Cached `FuncRef`s imported into the current Cranelift function.
    pub imported_funcs: HashMap<ClifFuncId, cranelift_codegen::ir::FuncRef>,
    /// `true` when lowering a class `Drop.drop(self)` hook (`cg.drop_fns`).
    pub is_drop_fn: bool,
    /// Reusable non-overlapping scratch stack slots.
    pub scratch: ScratchSlots,
}

/// Does the block end with the check of a loop?
fn polls(block: &finch_mir::BasicBlock) -> bool {
    matches!(
        block.terminator.as_ref().map(|end| &end.kind),
        Some(finch_mir::TerminatorKind::Call {
            callee: finch_mir::MirCallee::Runtime(name),
            ..
        }) if *name == symbols::RT_POLL_CHECK
    )
}

/// Lowers a single [`MirFunction`] and hands it on to be verified and compiled.
pub(super) fn emit_function<'a>(
    cg: &mut ModuleCodegen<'a>,
    mir_fn: &'a MirFunction,
    output: &mut ClifOutput<'_>,
) -> Result<(), CodegenError> {
    let mut abi = cg.func_abis[&mir_fn.id].clone();
    let clif_id = if let Some(&body) = cg.actor_bodies.get(&mir_fn.id) {
        cg.actor_bridge(mir_fn, body)?;
        abi.signature = super::actor::with_site(abi.signature);
        body
    } else {
        cg.func_ids[&mir_fn.id]
    };

    let mut ctx = cg.object_module.make_context();
    ctx.func.signature = abi.signature.clone();
    let mut locations = super::debug::Locations::default();
    if cg.has_debug_info {
        ctx.func.collect_debug_info();
    }

    let mut fb_ctx = FunctionBuilderContext::new();
    {
        let mut fb = FunctionBuilder::new(&mut ctx.func, &mut fb_ctx);

        // 1. Pre-create one Cranelift block per MIR basic block.
        let mut blocks = Vec::with_capacity(mir_fn.blocks.len());
        for _ in &mir_fn.blocks {
            blocks.push(fb.create_block());
        }

        // 2. Allocate storage for every MIR local slot (`_0..`).
        let mut locals = Vec::with_capacity(mir_fn.locals.len());
        for local_decl in &mir_fn.locals {
            let storage = if local_decl.is_weak {
                LocalStorage::Slot {
                    slot: stack_slot(&mut fb, PTR_SIZE, PTR_ALIGN),
                    size: PTR_SIZE,
                    align: PTR_ALIGN,
                }
            } else {
                let layout = cg.layouts.type_layout(cg.mir, &local_decl.ty);
                match layout.repr {
                    StorageRepr::ZeroSized => LocalStorage::ZeroSized,
                    StorageRepr::Scalar(clif_ty) => {
                        let var = fb.declare_var(clif_ty);
                        LocalStorage::Var { var, clif_ty }
                    }
                    StorageRepr::Memory { size, align } => {
                        let slot = stack_slot(&mut fb, size, align);
                        LocalStorage::Slot { slot, size, align }
                    }
                }
            };
            locals.push(storage);
        }

        // 3. Set up entry block (`bb0`), bind incoming parameters & hidden ABI pointers.
        let entry_block = blocks[0];
        fb.append_block_params_for_function_params(entry_block);
        fb.switch_to_block(entry_block);

        let entry_params: Vec<Value> = fb.block_params(entry_block).to_vec();
        let mut sret_ptr = None;
        let mut outcome_ptr = None;
        match abi.mode {
            FuncAbiMode::Direct => {
                if abi.has_sret {
                    sret_ptr = Some(entry_params[0]);
                }
            }
            FuncAbiMode::ThreeExit => {
                outcome_ptr = Some(entry_params[0]);
            }
        }

        // Default-initialize scalar local variables to zero in the entry block so
        // Cranelift's SSA builder never observes an uninitialized `Variable` on dead
        // or conditionally-initialized drop-flag/cleanup paths.
        let mut is_param = vec![false; locals.len()];
        for &p in &mir_fn.params {
            if let Some(slot) = is_param.get_mut(p.index()) {
                *slot = true;
            }
        }
        for (idx, &storage) in locals.iter().enumerate() {
            match storage {
                // Skip incoming parameter locals; they will be bound immediately below.
                LocalStorage::Var { var, clif_ty } if !is_param[idx] => {
                    let zero = zero_const(&mut fb, clif_ty);
                    fb.def_var(var, zero);
                }
                LocalStorage::Slot { slot, .. } if mir_fn.locals[idx].is_weak => {
                    let addr = fb.ins().stack_addr(PTR_CLIF_TYPE, slot, 0);
                    store_const(&mut fb, PTR_CLIF_TYPE, 0, addr, 0);
                }
                _ => {}
            }
        }

        // Bind MIR parameter locals (`_1..=N`).
        for (param_idx, &param_local) in mir_fn.params.iter().enumerate() {
            let Some((clif_param_idx, is_indirect)) = abi.param_map[param_idx] else {
                continue;
            };
            let incoming = entry_params[clif_param_idx];
            match locals[param_local.index()] {
                LocalStorage::ZeroSized => {}
                LocalStorage::Var { var, .. } => {
                    debug_assert!(!is_indirect);
                    fb.def_var(var, incoming);
                    super::debug::label(&mut fb, mir_fn, param_local, incoming);
                }
                LocalStorage::Slot { slot, size, align } => {
                    debug_assert!(is_indirect);
                    let dst_addr = fb.ins().stack_addr(PTR_CLIF_TYPE, slot, 0);
                    emit_memcpy(&mut fb, dst_addr, incoming, size, align);
                }
            }
        }

        let is_drop_fn = cg.drop_fns.contains(&mir_fn.id);
        let mut fl = FuncLowering {
            cg,
            mir_fn,
            abi,
            blocks,
            locals,
            sret_ptr,
            outcome_ptr,
            poll_word: None,
            imported_funcs: HashMap::new(),
            is_drop_fn,
            scratch: ScratchSlots::default(),
        };
        if mir_fn.blocks.iter().any(polls) {
            fl.poll_word = Some(fl.runtime_value(&mut fb, symbols::RT_POLL_WORD, &[])?);
        }

        // 4. Lower every MIR basic block in order.
        for (bb_idx, mir_block) in mir_fn.blocks.iter().enumerate() {
            let clif_bb = fl.blocks[bb_idx];
            if bb_idx != 0 {
                fb.switch_to_block(clif_bb);
            }

            for s in &mir_block.statements {
                if fl.cg.source_map.is_some() {
                    locations.mark(&mut fb, s.span);
                }
                fl.reset_expr_scratch();
                stmt::lower_statement(&mut fl, &mut fb, s)?;
            }

            let mir_term =
                mir_block
                    .terminator
                    .as_ref()
                    .ok_or_else(|| CodegenError::InvalidMir {
                        function: mir_fn.symbol.clone(),
                        message: format!("basic block bb{bb_idx} is missing a terminator"),
                        span: mir_fn.span,
                    })?;
            if fl.cg.source_map.is_some() {
                locations.mark(&mut fb, mir_term.span);
            }
            fl.reset_expr_scratch();
            term::lower_terminator(&mut fl, &mut fb, mir_term)?;
        }

        // 5. Seal all blocks (handles loops, back-edges, and diamonds cleanly) and finalize.
        fb.seal_all_blocks();
        let target_cfg = fl.cg.object_module.target_config();
        fb.finalize(target_cfg);
    }

    let stop = mir_fn
        .stop
        .map(|stop| cg.object_module.stop(cg.func_ids[&stop]));
    output.keep(&mir_fn.symbol, &ctx);
    cg.object_module.define(Body {
        id: clif_id,
        symbol: mir_fn.symbol.clone(),
        ctx,
        stop,
        measured: true,
        report: Report::Finch(Box::new(Written {
            mir: cg.mir,
            function: mir_fn,
            sources: cg.source_map,
            locations,
            has_debug_info: cg.has_debug_info,
            checked: cg.checked_trap_funcs.clone(),
        })),
    })
}

impl<'a, 'b, 'c> FuncLowering<'a, 'b, 'c> {
    /// Returns the Cranelift block corresponding to `bb`.
    pub fn block(&self, bb: BlockId) -> Result<ClifBlock, CodegenError> {
        self.blocks
            .get(bb.index())
            .copied()
            .ok_or_else(|| self.invalid(format!("out-of-bounds block {bb}"), self.mir_fn.span))
    }

    /// Imports (or retrieves cached) `FuncRef` for a module `ClifFuncId` inside `fb`.
    pub fn func_ref(
        &mut self,
        fb: &mut FunctionBuilder<'_>,
        id: ClifFuncId,
    ) -> cranelift_codegen::ir::FuncRef {
        *self
            .imported_funcs
            .entry(id)
            .or_insert_with(|| self.cg.object_module.declare_func_in_func(id, fb.func))
    }

    /// Ensures a known runtime symbol is declared at module level and imported into `fb`.
    pub fn runtime_func_ref(
        &mut self,
        fb: &mut FunctionBuilder<'_>,
        name: &str,
    ) -> Result<cranelift_codegen::ir::FuncRef, CodegenError> {
        let id = self.cg.ensure_known_runtime_import(name)?;
        Ok(self.func_ref(fb, id))
    }

    /// Calls a runtime function.
    pub fn call_runtime(
        &mut self,
        fb: &mut FunctionBuilder<'_>,
        name: &str,
        args: &[Value],
    ) -> Result<Inst, CodegenError> {
        let reference = self.runtime_func_ref(fb, name)?;
        Ok(fb.ins().call(reference, args))
    }

    /// Calls a runtime function for its result.
    pub fn runtime_value(
        &mut self,
        fb: &mut FunctionBuilder<'_>,
        name: &str,
        args: &[Value],
    ) -> Result<Value, CodegenError> {
        let call = self.call_runtime(fb, name, args)?;
        Ok(fb.inst_results(call)[0])
    }

    /// Imports the address of static data.
    pub fn data_addr(&mut self, fb: &mut FunctionBuilder<'_>, id: DataId) -> Value {
        data_addr(&mut self.cg.object_module, fb, id)
    }

    /// Reads the constant that `maker` makes, or null before that. Acquire goes
    /// with the release in `rt_constant_keep`.
    fn made_constant(
        &mut self,
        fb: &mut FunctionBuilder<'_>,
        maker: finch_mir::FuncId,
    ) -> Result<Value, CodegenError> {
        let slot = self.cg.module_slot(ModuleSlot::Constant(maker))?;
        let slot = self.data_addr(fb, slot);
        let flags = MemFlagsData::trusted();
        Ok(fb.ins().atomic_load(PTR_CLIF_TYPE, flags, slot))
    }

    /// Imports the address of a compiled function.
    pub fn func_addr(&mut self, fb: &mut FunctionBuilder<'_>, id: ClifFuncId) -> Value {
        let reference = self.func_ref(fb, id);
        fb.ins().func_addr(PTR_CLIF_TYPE, reference)
    }

    /// The runtime's table for storing values of type `ty` in slots.
    pub fn elem_ops(
        &mut self,
        fb: &mut FunctionBuilder<'_>,
        ty: &MirType,
    ) -> Result<Value, CodegenError> {
        let id = self.cg.elem_ops(ty)?;
        Ok(self.data_addr(fb, id))
    }

    /// Reports MIR that the verifier should have rejected.
    pub fn invalid(&self, message: impl Into<String>, span: Span) -> CodegenError {
        CodegenError::InvalidMir {
            function: self.mir_fn.symbol.clone(),
            message: message.into(),
            span,
        }
    }

    /// Calls a runtime function on every counted reference in the value of
    /// type `ty` at `addr`. The one for references that can form a cycle
    /// comes second.
    pub fn for_each_reference(
        &mut self,
        fb: &mut FunctionBuilder<'_>,
        addr: Value,
        ty: &MirType,
        [acyclic, cyclic]: [&str; 2],
    ) -> Result<(), CodegenError> {
        if !ty.needs_arc(self.cg.mir) {
            return Ok(());
        }
        let acyclic = self.runtime_func_ref(fb, acyclic)?;
        let cyclic = self.runtime_func_ref(fb, cyclic)?;
        let layouts = &mut self.cg.layouts;
        emit_walk_arc_value(
            fb,
            self.cg.mir,
            layouts,
            addr,
            ty,
            &mut |fb, value, cycle| {
                fb.ins()
                    .call(if cycle { cyclic } else { acyclic }, &[value]);
            },
        );
        Ok(())
    }

    /// Computes layout for `ty`.
    pub fn type_layout(&mut self, ty: &MirType) -> TypeLayout {
        self.cg.layouts.type_layout(self.cg.mir, ty)
    }
}
