//! Per-function lowering state (`FuncLowering`), local storage allocation,
//! place addressing, memory copy helpers, and Cranelift verification.

use std::collections::HashMap;

use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{
    AbiParam, Block as ClifBlock, ExtFuncData, ExternalName, Inst, InstBuilder, LibCall,
    MemFlagsData, Signature, StackSlot, StackSlotData, StackSlotKind, Value, types,
};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Variable};
use cranelift_module::{DataId, FuncId as ClifFuncId, Module};
use finch_abi::symbols;
use finch_diagnostics::Span;
use finch_mir::{BlockId, MirFunction, MirType, Operand, Place, Projection};

use crate::abi::{FuncAbi, FuncAbiMode};
use crate::descriptors::emit_walk_arc_value;
use crate::error::CodegenError;
use crate::layout::{
    FieldLayout, PTR_ALIGN, PTR_CLIF_TYPE, PTR_SIZE, StorageRepr, TypeLayout, align_up,
};
use crate::lower::emit::{
    ClifOutput, data_addr, define_body, field_addr, load, load_ptr, store, store_const,
};
use crate::lower::{ModuleCodegen, ModuleSlot, rvalue, stmt, term};

/// Storage backing one MIR local slot (`_N`) inside a Cranelift function.
#[derive(Debug, Clone, Copy)]
pub enum LocalStorage {
    /// Zero-sized value (`Void`, `Never`, empty struct/tuple).
    ZeroSized,
    /// Scalar SSA variable managed by Cranelift's `FunctionBuilder` (`def_var`/`use_var`).
    Var { var: Variable, clif_ty: types::Type },
    /// Aggregate stored in an aligned stack slot.
    Slot {
        slot: StackSlot,
        size: usize,
        align: usize,
    },
}

/// Storage location holding the array handle for an [`ResolvedPlace::ArrayElem`] write-back.
#[derive(Debug, Clone, Copy)]
pub enum ArrayOwner {
    /// Array handle is a direct scalar SSA variable (`arr[i] = v`).
    Var(Variable),
    /// Array handle lives in memory at `addr` (e.g. `obj->items[i] = v` or `s.items[i] = v`).
    Addr(Value),
}

/// Resolved target of a MIR [`Place`].
#[derive(Debug, Clone, Copy)]
pub enum ResolvedPlace {
    /// Zero-sized place.
    ZeroSized,
    /// Direct scalar SSA variable (no heap/memory indirection).
    Var { var: Variable, clif_ty: types::Type },
    /// Addressable memory location (stack slot, struct/enum field, class field, or boxed slot).
    Addr {
        addr: Value,
        size: usize,
        align: usize,
        scalar_ty: Option<types::Type>,
        is_weak: bool,
    },
    /// Bounds-checked `Array<T>` element access (`arr_handle`, `index_val`, `elem_layout`, `owner`).
    ArrayElem {
        arr_handle: Value,
        index_val: Value,
        elem_size: usize,
        elem_align: usize,
        owner: ArrayOwner,
    },
}

/// Evaluated MIR value (either zero-sized, a scalar SSA `Value`, or a memory pointer).
#[derive(Debug, Clone, Copy)]
pub enum LoweredValue {
    ZeroSized,
    Scalar(Value),
    Addr {
        addr: Value,
        size: usize,
        align: usize,
    },
}

impl LoweredValue {
    /// The value of the given layout at `addr`, loaded if it is a scalar.
    pub fn at(fb: &mut FunctionBuilder<'_>, addr: Value, layout: &TypeLayout) -> Self {
        match layout.repr {
            StorageRepr::ZeroSized => Self::ZeroSized,
            StorageRepr::Scalar(ty) => Self::Scalar(load(fb, ty, addr, 0)),
            StorageRepr::Memory { size, align } => Self::Addr { addr, size, align },
        }
    }

    /// The machine word that passes this value to a function, if it needs one.
    pub const fn word(self) -> Option<Value> {
        match self {
            Self::ZeroSized => None,
            Self::Scalar(value) | Self::Addr { addr: value, .. } => Some(value),
        }
    }
}

/// Per-function reusable scratch stack slots with strictly non-overlapping lifetimes.
#[derive(Default)]
pub struct ScratchSlots {
    /// Call result / `OutcomeHeader` / `sret` / optional-or-checked assembly buffer.
    /// Live only within a single MIR `Call` terminator after operand evaluation until
    /// copied/loaded into `dest` (or forwarded to `fl.outcome_ptr`) before jumping out.
    call_result: Option<StackSlot>,
    /// Runtime `Arg::Out` (`Target::slot`), distinct from `call_result` so `write_optional`
    /// and `write_checked` can read `out` while assembling `call_result`.
    runtime_out: Option<StackSlot>,
    /// Runtime `Arg::Found` word slot, distinct from `runtime_out`, `runtime_message`, and `call_result`.
    runtime_found: Option<StackSlot>,
    /// Runtime `Arg::Message` word slot, distinct from `runtime_out`, `runtime_found`, and `call_result`.
    runtime_message: Option<StackSlot>,
    /// Single-word out-slot for task runtime terminators (`drain`, `spawn_par`, `join`).
    task_word: Option<StackSlot>,
    /// Per-call by-address argument copy slots (`push_marshaled_args` and `runtime::spill`),
    /// reset to index `0` at the start of each `lower_call`.
    call_args: Vec<StackSlot>,
    call_arg_cursor: usize,
    /// Per-statement/terminator temporary expression slots (`read_element`, `spill`, `write_place`),
    /// reset to index `0` before lowering each MIR statement and terminator.
    expr_slots: Vec<StackSlot>,
    expr_cursor: usize,
}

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

/// Lowers, verifies, and defines a single [`MirFunction`] in `cg.object_module`.
/// Returns the verified CLIF IR text of the function.
pub fn lower_function(
    cg: &mut ModuleCodegen<'_>,
    mir_fn: &MirFunction,
) -> Result<String, CodegenError> {
    let mut text = String::new();
    emit_function(cg, mir_fn, &mut ClifOutput::Body(&mut text))?;
    Ok(text)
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

pub(super) fn emit_function(
    cg: &mut ModuleCodegen<'_>,
    mir_fn: &MirFunction,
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
    if cg.debug.is_some() {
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
                let align_shift = PTR_ALIGN.trailing_zeros() as u8;
                let slot = fb.create_sized_stack_slot(StackSlotData::new(
                    StackSlotKind::ExplicitSlot,
                    PTR_SIZE as u32,
                    align_shift,
                ));
                LocalStorage::Slot {
                    slot,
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
                        let align_shift = align.trailing_zeros() as u8;
                        let slot = fb.create_sized_stack_slot(StackSlotData::new(
                            StackSlotKind::ExplicitSlot,
                            size as u32,
                            align_shift,
                        ));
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

    if let Some(stop) = mir_fn.stop {
        let stop = cg.func_ids[&stop];
        cg.frame_costs.set_stop(clif_id, stop);
    }
    let body = define_body(
        &mut cg.object_module,
        clif_id,
        &mir_fn.symbol,
        &mut ctx,
        output,
        &mut cg.frame_costs,
    )?;
    if let Some(debug) = &mut cg.debug {
        debug.record(mir_fn, body, &ctx, &locations, cg.object_module.isa());
    }
    if let Some(sources) = cg.source_map {
        let is_named = |function: &finch_mir::MirFunction| {
            sources.get(function.span.file).is_some_and(|source| {
                let files = finch_abi::traps::NAMES_PROGRAM;
                files.iter().any(|file| source.name().starts_with(file))
            })
        };
        let calls_named = mir_fn.blocks.iter().any(|block| {
            let Some(finch_mir::TerminatorKind::Call {
                callee: finch_mir::MirCallee::Direct(callee),
                ..
            }) = block.terminator.as_ref().map(|end| &end.kind)
            else {
                return false;
            };
            cg.mir.functions.get(callee.index()).is_some_and(is_named)
        });
        let declared = &cg.mir.declared;
        let named = super::traps::NamedCalls {
            checked: &cg.checked_trap_funcs,
            all: calls_named || is_named(mir_fn) || !declared.is_empty(),
            name: declared.around(mir_fn.span).unwrap_or_default(),
        };
        cg.traps
            .record(sources, mir_fn, body, &ctx, &locations, &named);
        if body != clif_id
            && let Some(calls) = cg.frame_costs.entry_calls(clif_id)
        {
            // A walk from the library to the program also passes these entries.
            let new_stack = calls.new_stack;
            let calls = if named.all {
                &calls.all
            } else {
                calls.growth.as_slice()
            };
            cg.traps.record_entry(sources, mir_fn, clif_id, calls);
            if named.all
                && let Some((function, call)) = new_stack
            {
                cg.traps.record_passage(&super::emit::CallSites {
                    function,
                    returns: vec![call],
                    on_new_stack: true,
                });
            }
        }
    }
    Ok(())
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
        span: Span,
    ) -> Result<Value, CodegenError> {
        let id = self.cg.descriptors.array_elem_ops.get(ty).copied();
        self.descriptor(fb, id, "ElemOps", ty, span)
    }

    /// The runtime's table for a set whose members have type `ty`.
    pub fn set_ops(
        &mut self,
        fb: &mut FunctionBuilder<'_>,
        ty: &MirType,
        span: Span,
    ) -> Result<Value, CodegenError> {
        let id = self.cg.descriptors.set_ops.get(ty).copied();
        self.descriptor(fb, id, "SetOps", ty, span)
    }

    fn descriptor(
        &mut self,
        fb: &mut FunctionBuilder<'_>,
        id: Option<DataId>,
        kind: &str,
        ty: &MirType,
        span: Span,
    ) -> Result<Value, CodegenError> {
        match id {
            Some(id) => Ok(self.data_addr(fb, id)),
            None => Err(self.invalid(format!("missing {kind} descriptor for {ty:?}"), span)),
        }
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

    /// Allocates an aligned temporary stack slot for `size` bytes / `align` alignment.
    pub fn alloc_temp_slot(
        fb: &mut FunctionBuilder<'_>,
        size: usize,
        align: usize,
    ) -> (StackSlot, Value) {
        let sz = size.max(1);
        let al = align.max(1);
        let align_shift = al.trailing_zeros() as u8;
        let slot = fb.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot,
            sz as u32,
            align_shift,
        ));
        let addr = fb.ins().stack_addr(PTR_CLIF_TYPE, slot, 0);
        (slot, addr)
    }

    /// Reserves a stack slot for a value that the runtime may also write as
    /// whole words.
    pub fn word_slot(fb: &mut FunctionBuilder<'_>, layout: &TypeLayout) -> Value {
        Self::alloc_temp_slot(fb, layout.size.max(PTR_SIZE), layout.align.max(PTR_ALIGN)).1
    }

    /// Reserves a zeroed stack slot, so that padding and the unused part of
    /// an enum are the same in every run.
    pub fn zeroed_slot(fb: &mut FunctionBuilder<'_>, size: usize) -> Value {
        let size = align_up(size.max(PTR_SIZE), PTR_SIZE);
        let (_, addr) = Self::alloc_temp_slot(fb, size, PTR_ALIGN);
        zero_words(fb, addr, size);
        addr
    }

    /// Resets per-call marshaled argument scratch cursor at the beginning of a `Call` terminator.
    pub fn reset_call_scratch(&mut self) {
        self.scratch.call_arg_cursor = 0;
    }

    /// Resets per-statement/terminator temporary expression scratch cursor.
    pub fn reset_expr_scratch(&mut self) {
        self.scratch.expr_cursor = 0;
    }

    /// Acquires the next distinct temporary expression stack slot for the active statement/terminator.
    pub fn next_expr_slot(
        &mut self,
        fb: &mut FunctionBuilder<'_>,
        size: usize,
        align: usize,
    ) -> Value {
        let idx = self.scratch.expr_cursor;
        self.scratch.expr_cursor += 1;
        if let Some(&slot) = self.scratch.expr_slots.get(idx) {
            grow_stack_slot(fb, slot, size, align);
            fb.ins().stack_addr(PTR_CLIF_TYPE, slot, 0)
        } else {
            let (slot, addr) = Self::alloc_temp_slot(fb, size, align);
            self.scratch.expr_slots.push(slot);
            addr
        }
    }

    /// Reusable call return / `OutcomeHeader` buffer slot, grown to the maximum size/alignment needed.
    pub fn call_result_slot(
        &mut self,
        fb: &mut FunctionBuilder<'_>,
        size: usize,
        align: usize,
    ) -> Value {
        reuse_or_alloc_slot(&mut self.scratch.call_result, fb, size, align)
    }

    /// Reusable word-aligned call return buffer for `layout`.
    pub fn call_result_word_slot(
        &mut self,
        fb: &mut FunctionBuilder<'_>,
        layout: &TypeLayout,
    ) -> Value {
        self.call_result_slot(fb, layout.size.max(PTR_SIZE), layout.align.max(PTR_ALIGN))
    }

    /// Reusable zeroed call return buffer for checked `Result` assembly.
    pub fn call_result_zeroed_slot(&mut self, fb: &mut FunctionBuilder<'_>, size: usize) -> Value {
        let size = align_up(size.max(PTR_SIZE), PTR_SIZE);
        let addr = self.call_result_slot(fb, size, PTR_ALIGN);
        zero_words(fb, addr, size);
        addr
    }

    /// Reusable runtime `Arg::Out` slot (distinct from `call_result_slot`).
    pub fn runtime_out_slot(
        &mut self,
        fb: &mut FunctionBuilder<'_>,
        size: usize,
        align: usize,
    ) -> Value {
        reuse_or_alloc_slot(&mut self.scratch.runtime_out, fb, size, align)
    }

    /// Reusable zeroed single-word slot for runtime `Arg::Found`.
    pub fn runtime_found_slot(&mut self, fb: &mut FunctionBuilder<'_>) -> Value {
        let addr = reuse_or_alloc_slot(&mut self.scratch.runtime_found, fb, PTR_SIZE, PTR_ALIGN);
        store_const(fb, types::I64, 0, addr, 0);
        addr
    }

    /// Reusable zeroed single-word slot for runtime `Arg::Message`.
    pub fn runtime_message_slot(&mut self, fb: &mut FunctionBuilder<'_>) -> Value {
        let addr = reuse_or_alloc_slot(&mut self.scratch.runtime_message, fb, PTR_SIZE, PTR_ALIGN);
        store_const(fb, types::I64, 0, addr, 0);
        addr
    }

    /// Reusable zeroed single-word slot for task runtime terminators (`drain`, `spawn_par`, `join`).
    pub fn task_word_slot(&mut self, fb: &mut FunctionBuilder<'_>) -> Value {
        let addr = reuse_or_alloc_slot(&mut self.scratch.task_word, fb, PTR_SIZE, PTR_ALIGN);
        store_const(fb, types::I64, 0, addr, 0);
        addr
    }

    /// Acquires the next distinct by-address argument copy slot for the active `Call` terminator.
    pub fn next_call_arg_slot(
        &mut self,
        fb: &mut FunctionBuilder<'_>,
        size: usize,
        align: usize,
    ) -> Value {
        let idx = self.scratch.call_arg_cursor;
        self.scratch.call_arg_cursor += 1;
        if let Some(&slot) = self.scratch.call_args.get(idx) {
            grow_stack_slot(fb, slot, size, align);
            fb.ins().stack_addr(PTR_CLIF_TYPE, slot, 0)
        } else {
            let (slot, addr) = Self::alloc_temp_slot(fb, size, align);
            self.scratch.call_args.push(slot);
            addr
        }
    }

    /// Resolves a MIR [`Place`] into a [`ResolvedPlace`] (variable, memory address, or array element).
    pub fn resolve_place(
        &mut self,
        fb: &mut FunctionBuilder<'_>,
        place: &Place,
        span: Span,
    ) -> Result<(ResolvedPlace, MirType), CodegenError> {
        let Some(base) = self.mir_fn.local_decl(place.local) else {
            return Err(self.invalid(format!("out-of-bounds local {}", place.local), span));
        };
        let storage = self.locals[place.local.index()];
        let mut ty = base.ty.clone();
        let mut is_weak = base.is_weak;

        if place.projections.is_empty() {
            let resolved = match storage {
                LocalStorage::ZeroSized => ResolvedPlace::ZeroSized,
                LocalStorage::Var { var, clif_ty } => ResolvedPlace::Var { var, clif_ty },
                LocalStorage::Slot { slot, size, align } => ResolvedPlace::Addr {
                    addr: fb.ins().stack_addr(PTR_CLIF_TYPE, slot, 0),
                    size,
                    align,
                    scalar_ty: None,
                    is_weak,
                },
            };
            return Ok((resolved, ty));
        }

        // Walk projections left-to-right. The base may still be a register.
        let mut register = None;
        let mut addr = None;
        match storage {
            LocalStorage::Slot { slot, .. } => {
                addr = Some(fb.ins().stack_addr(PTR_CLIF_TYPE, slot, 0));
            }
            LocalStorage::Var { var, .. } => register = Some(fb.use_var(var)),
            LocalStorage::ZeroSized => {}
        }
        for (position, projection) in place.projections.iter().enumerate() {
            let missing = |ty: &MirType| format!("no place for {projection:?} in {ty:?}");
            // An aggregate has an address. A handle is in a register or in memory.
            let (base, field) = match (projection, &ty) {
                (Projection::Field(index), MirType::Struct(id)) => {
                    let layout = self.cg.layouts.struct_layout(self.cg.mir, *id);
                    (addr, layout.fields.get(*index).cloned())
                }
                (Projection::Field(index), MirType::Tuple(elems)) => {
                    let layout = self.cg.layouts.tuple_layout(self.cg.mir, elems);
                    (addr, layout.fields.get(*index).cloned())
                }
                (Projection::VariantPayload { tag, field }, MirType::Enum(id)) => {
                    let layout = self.cg.layouts.enum_layout(self.cg.mir, *id);
                    let variant = layout.variant_by_tag(*tag);
                    let field = variant.and_then(|v| v.fields.get(*field).cloned());
                    (
                        addr,
                        field.map(|field| FieldLayout {
                            is_weak: false,
                            ..field
                        }),
                    )
                }
                (Projection::ClassField(index), MirType::Class(id)) => {
                    let layout = self.cg.layouts.class_layout(self.cg.mir, *id);
                    let field = layout.fields.get(*index).cloned().map(|field| FieldLayout {
                        offset: layout.payload_offset + field.offset,
                        ..field
                    });
                    (
                        register.or_else(|| addr.map(|addr| load_ptr(fb, addr, 0))),
                        field,
                    )
                }
                (Projection::Index(index), MirType::Array(elem_ty)) => {
                    let (arr_handle, owner) = match (addr, register, storage) {
                        (Some(addr), ..) => (load_ptr(fb, addr, 0), ArrayOwner::Addr(addr)),
                        (_, Some(value), LocalStorage::Var { var, .. }) => {
                            (value, ArrayOwner::Var(var))
                        }
                        _ => return Err(self.invalid(missing(&ty), span)),
                    };
                    let LocalStorage::Var { var, clif_ty } = self.locals[index.index()] else {
                        return Err(self.invalid(missing(&ty), span));
                    };
                    let mut index_val = fb.use_var(var);
                    if clif_ty != types::I64 {
                        index_val = fb.ins().uextend(types::I64, index_val);
                    }
                    let elem_ty = (**elem_ty).clone();
                    let layout = self.type_layout(&elem_ty);
                    if position + 1 == place.projections.len() {
                        let element = ResolvedPlace::ArrayElem {
                            arr_handle,
                            index_val,
                            elem_size: layout.size,
                            elem_align: layout.align,
                            owner,
                        };
                        return Ok((element, elem_ty));
                    }
                    // The next projection needs an address. Copy the element.
                    let read = [arr_handle, index_val];
                    let copy = self.read_element(fb, read, &layout, &elem_ty)?;
                    addr = Some(self.spill(fb, copy, &layout));
                    register = None;
                    ty = elem_ty;
                    is_weak = false;
                    continue;
                }
                _ => (None, None),
            };
            // A value without a size has no address, and neither have its parts.
            if let (LocalStorage::ZeroSized, Projection::Field(_), Some(field)) =
                (storage, projection, &field)
                && field.size == 0
                && !field.is_weak
            {
                ty = field.ty.clone();
                is_weak = false;
                continue;
            }
            let (Some(base), Some(field)) = (base, field) else {
                return Err(self.invalid(missing(&ty), span));
            };
            addr = Some(field_addr(fb, base, field.offset));
            register = None;
            ty = field.ty;
            is_weak = field.is_weak;
        }

        let layout = self.type_layout(&ty);
        if layout.is_zero_sized() && !is_weak {
            return Ok((ResolvedPlace::ZeroSized, ty));
        }
        let Some(addr) = addr else {
            return Err(self.invalid("projected place did not resolve to an address", span));
        };
        let (size, align, scalar_ty) = if is_weak {
            (PTR_SIZE, PTR_ALIGN, Some(PTR_CLIF_TYPE))
        } else {
            (layout.size, layout.align, layout.scalar())
        };
        let resolved = ResolvedPlace::Addr {
            addr,
            size,
            align,
            scalar_ty,
            is_weak,
        };
        Ok((resolved, ty))
    }

    /// Resolves a place that must live in memory, such as a closure pair.
    pub fn place_addr(
        &mut self,
        fb: &mut FunctionBuilder<'_>,
        place: &Place,
        span: Span,
    ) -> Result<Value, CodegenError> {
        match self.resolve_place(fb, place, span)?.0 {
            ResolvedPlace::Addr { addr, .. } => Ok(addr),
            _ => Err(self.invalid(format!("{place:?} must be addressable"), span)),
        }
    }

    /// Reads a [`Place`] into a [`LoweredValue`].
    pub fn read_place(
        &mut self,
        fb: &mut FunctionBuilder<'_>,
        place: &Place,
        span: Span,
    ) -> Result<(LoweredValue, MirType), CodegenError> {
        let (resolved, ty) = self.resolve_place(fb, place, span)?;
        let (addr, size, align, scalar) = match resolved {
            ResolvedPlace::ZeroSized | ResolvedPlace::ArrayElem { elem_size: 0, .. } => {
                return Ok((LoweredValue::ZeroSized, ty));
            }
            ResolvedPlace::Var { var, .. } => {
                return Ok((LoweredValue::Scalar(fb.use_var(var)), ty));
            }
            ResolvedPlace::Addr {
                addr,
                size,
                align,
                scalar_ty,
                ..
            } => (addr, size, align, scalar_ty),
            ResolvedPlace::ArrayElem {
                arr_handle,
                index_val,
                ..
            } => {
                let layout = self.type_layout(&ty);
                let value = self.read_element(fb, [arr_handle, index_val], &layout, &ty)?;
                return Ok((value, ty));
            }
        };
        let value = match scalar {
            Some(ty) => LoweredValue::Scalar(load(fb, ty, addr, 0)),
            None => LoweredValue::Addr { addr, size, align },
        };
        Ok((value, ty))
    }

    /// Reads an array element that the caller stores at once, with a claim of
    /// its own if the new place owns one.
    pub(super) fn read_to_store(
        &mut self,
        fb: &mut FunctionBuilder<'_>,
        place: &Place,
        owned: bool,
        span: Span,
    ) -> Result<LoweredValue, CodegenError> {
        match self.resolve_place(fb, place, span)? {
            (ResolvedPlace::ArrayElem { elem_size: 0, .. }, _) => Ok(LoweredValue::ZeroSized),
            (
                ResolvedPlace::ArrayElem {
                    arr_handle,
                    index_val,
                    ..
                },
                ty,
            ) => {
                let layout = self.type_layout(&ty);
                let value = self.element_in_place(fb, [arr_handle, index_val], &layout)?;
                if owned {
                    self.retain(fb, value, &ty)?;
                }
                Ok(value)
            }
            _ => Ok(self.read_place(fb, place, span)?.0),
        }
    }

    /// Clear a part of a local, so that a release of it finds nothing.
    pub fn empty_place(
        &mut self,
        fb: &mut FunctionBuilder<'_>,
        place: &Place,
        span: Span,
    ) -> Result<(), CodegenError> {
        match self.resolve_place(fb, place, span)?.0 {
            ResolvedPlace::ZeroSized => Ok(()),
            ResolvedPlace::Addr { addr, size, .. } => {
                zero_bytes(fb, addr, 0..size);
                Ok(())
            }
            ResolvedPlace::Var { .. } | ResolvedPlace::ArrayElem { .. } => {
                Err(self.invalid(format!("cannot empty {place:?}"), span))
            }
        }
    }

    /// Writes a [`LoweredValue`] into a [`Place`].
    pub fn write_place(
        &mut self,
        fb: &mut FunctionBuilder<'_>,
        place: &Place,
        val: LoweredValue,
        span: Span,
    ) -> Result<(), CodegenError> {
        let (resolved, ty) = self.resolve_place(fb, place, span)?;
        match resolved {
            ResolvedPlace::ZeroSized => {}
            ResolvedPlace::Var { var, clif_ty } => {
                let value = match val {
                    LoweredValue::ZeroSized => return Ok(()),
                    LoweredValue::Scalar(value) => value,
                    LoweredValue::Addr { addr, .. } => load(fb, clif_ty, addr, 0),
                };
                fb.def_var(var, value);
                super::debug::label(fb, self.mir_fn, place.local, value);
            }
            ResolvedPlace::Addr {
                addr, size, align, ..
            } => {
                rvalue::store_value_at(fb, addr, val, size, align);
                // A scalar default such as `NullPtr` can initialize a larger
                // composite. Clear the rest, so that no nested discriminant or
                // reference holds old stack data.
                if matches!(val, LoweredValue::Scalar(_)) && size > 8 {
                    zero_bytes(fb, addr, 8..size);
                }
            }
            ResolvedPlace::ArrayElem {
                arr_handle,
                index_val,
                elem_size,
                elem_align,
                owner,
            } => {
                let layout = self.type_layout(&ty);
                let done = fb.create_block();
                if self.is_plain(&ty, &layout, val) && !layout.is_zero_sized() {
                    let at = [arr_handle, index_val];
                    let runtime = Self::set_in_place(fb, at, &layout, val);
                    fb.ins().jump(done, &[]);
                    fb.switch_to_block(runtime);
                }
                let source = match val {
                    LoweredValue::ZeroSized => return Ok(()),
                    LoweredValue::Addr { addr, .. } => addr,
                    LoweredValue::Scalar(value) => {
                        let copy = self.next_expr_slot(fb, elem_size, elem_align);
                        store(fb, value, copy, 0);
                        copy
                    }
                };
                let array = [arr_handle, index_val, source];
                let array = self.runtime_value(fb, symbols::RT_ARRAY_SET, &array)?;
                match owner {
                    ArrayOwner::Var(var) => fb.def_var(var, array),
                    ArrayOwner::Addr(addr) => store(fb, array, addr, 0),
                }
                fb.ins().jump(done, &[]);
                fb.switch_to_block(done);
            }
        }
        Ok(())
    }

    /// Evaluates a flat [`Operand`] into a [`LoweredValue`].
    pub fn eval_operand(
        &mut self,
        fb: &mut FunctionBuilder<'_>,
        op: &Operand,
        span: Span,
    ) -> Result<(LoweredValue, MirType), CodegenError> {
        match op {
            Operand::Const(c) => self.eval_const(fb, c, span),
            Operand::Copy(p) | Operand::Move(p) => self.read_place(fb, p, span),
        }
    }

    /// Evaluates a [`MirConst`](finch_mir::MirConst) into a [`LoweredValue`].
    pub fn eval_const(
        &mut self,
        fb: &mut FunctionBuilder<'_>,
        c: &finch_mir::MirConst,
        _span: Span,
    ) -> Result<(LoweredValue, MirType), CodegenError> {
        let ty = c.ty();
        let val = match c {
            finch_mir::MirConst::Void => LoweredValue::ZeroSized,
            finch_mir::MirConst::Bool(b) => {
                LoweredValue::Scalar(fb.ins().iconst(types::I8, i64::from(*b)))
            }
            // The passes answer this for a whole module. Nobody asked them.
            finch_mir::MirConst::IsQuiet(_) => LoweredValue::Scalar(fb.ins().iconst(types::I8, 0)),
            finch_mir::MirConst::Int { value, bits, .. } => {
                let clif_ty = match bits {
                    8 => types::I8,
                    16 => types::I16,
                    32 => types::I32,
                    _ => types::I64,
                };
                LoweredValue::Scalar(fb.ins().iconst(clif_ty, *value as i64))
            }
            finch_mir::MirConst::Float64(bits) => {
                LoweredValue::Scalar(fb.ins().f64const(f64::from_bits(*bits)))
            }
            finch_mir::MirConst::NullPtr | finch_mir::MirConst::EmptyBuffer(_) => {
                LoweredValue::Scalar(fb.ins().iconst(PTR_CLIF_TYPE, 0))
            }
            finch_mir::MirConst::FnPtr(fid) => {
                let clif_id = self.cg.func_ids[fid];
                LoweredValue::Scalar(self.func_addr(fb, clif_id))
            }
            finch_mir::MirConst::Made(maker, _) => {
                LoweredValue::Scalar(self.made_constant(fb, *maker)?)
            }
            finch_mir::MirConst::IsMade(maker) => {
                let made = self.made_constant(fb, *maker)?;
                LoweredValue::Scalar(fb.ins().icmp_imm_s(IntCC::NotEqual, made, 0))
            }
            finch_mir::MirConst::PackedFiles(symbol) => {
                let id = self.cg.object_module.declare_data(
                    symbol,
                    cranelift_module::Linkage::Import,
                    false,
                    false,
                )?;
                LoweredValue::Scalar(self.data_addr(fb, id))
            }
            finch_mir::MirConst::String(s) => {
                if s.is_empty() {
                    LoweredValue::Scalar(fb.ins().iconst(PTR_CLIF_TYPE, 0))
                } else {
                    LoweredValue::Scalar(self.data_addr(fb, self.cg.string_literals[s]))
                }
            }
        };
        Ok((val, ty))
    }

    /// Materializes a [`LoweredValue`] as a scalar SSA `Value` (errors if zero-sized/memory).
    pub fn expect_scalar(
        &self,
        val: LoweredValue,
        context: &str,
        span: Span,
    ) -> Result<Value, CodegenError> {
        match val {
            LoweredValue::Scalar(v) => Ok(v),
            _ => Err(self.invalid(format!("expected scalar value for {context}"), span)),
        }
    }
}

/// Emits a zero constant of `clif_ty`.
pub fn zero_const(fb: &mut FunctionBuilder<'_>, clif_ty: types::Type) -> Value {
    if clif_ty.is_float() {
        fb.ins().f64const(0.0)
    } else {
        fb.ins().iconst(clif_ty, 0)
    }
}

fn zero_words(fb: &mut FunctionBuilder<'_>, addr: Value, size: usize) {
    let zero = fb.ins().iconst(types::I64, 0);
    for offset in (0..size).step_by(PTR_SIZE) {
        store(fb, zero, addr, offset);
    }
}

/// Clears these bytes. The range starts at a whole word.
fn zero_bytes(fb: &mut FunctionBuilder<'_>, addr: Value, bytes: std::ops::Range<usize>) {
    let words = bytes.end & !(PTR_SIZE - 1);
    let zero = fb.ins().iconst(types::I64, 0);
    for offset in (bytes.start..words).step_by(PTR_SIZE) {
        store(fb, zero, addr, offset);
    }
    for offset in words..bytes.end {
        store_const(fb, types::I8, 0, addr, offset);
    }
}

fn grow_stack_slot(fb: &mut FunctionBuilder<'_>, slot: StackSlot, size: usize, align: usize) {
    let sz = size.max(1) as u32;
    let align_shift = align.max(1).trailing_zeros() as u8;
    if let Some(data) = fb.func.sized_stack_slots.get_mut(slot) {
        if sz > data.size {
            data.size = sz;
        }
        if align_shift > data.align_shift {
            data.align_shift = align_shift;
        }
    }
}

fn reuse_or_alloc_slot(
    cached: &mut Option<StackSlot>,
    fb: &mut FunctionBuilder<'_>,
    size: usize,
    align: usize,
) -> Value {
    match *cached {
        Some(slot) => {
            grow_stack_slot(fb, slot, size, align);
            fb.ins().stack_addr(PTR_CLIF_TYPE, slot, 0)
        }
        None => {
            let (slot, addr) = FuncLowering::alloc_temp_slot(fb, size, align);
            *cached = Some(slot);
            addr
        }
    }
}

/// Maximum byte count copied inline via unrolled load/store pairs before delegating to `memmove`.
const INLINE_MEMCPY_LIMIT: usize = 128;

/// Copies `size` bytes from `src` to `dst` using aligned 8/4/2/1-byte loads and stores
/// up to [`INLINE_MEMCPY_LIMIT`], and a `LibCall::Memmove` call for larger payloads.
pub fn emit_memcpy(
    fb: &mut FunctionBuilder<'_>,
    dst: Value,
    src: Value,
    size: usize,
    align: usize,
) {
    if size == 0 {
        return;
    }
    if size > INLINE_MEMCPY_LIMIT {
        let mut sig = Signature::new(fb.func.signature.call_conv);
        sig.params.push(AbiParam::new(PTR_CLIF_TYPE));
        sig.params.push(AbiParam::new(PTR_CLIF_TYPE));
        sig.params.push(AbiParam::new(PTR_CLIF_TYPE));
        sig.returns.push(AbiParam::new(PTR_CLIF_TYPE));
        let sig = fb.import_signature(sig);
        let memmove = fb.import_function(ExtFuncData {
            name: ExternalName::LibCall(LibCall::Memmove),
            signature: sig,
            colocated: false,
            patchable: false,
        });
        let len = fb.ins().iconst(PTR_CLIF_TYPE, size as i64);
        fb.ins().call(memmove, &[dst, src, len]);
        return;
    }
    let flags = MemFlagsData::trusted();
    let mut offset = 0usize;
    let step_max = align.clamp(1, 8);
    while offset < size {
        let rem = size - offset;
        let (ty, step) = if rem >= 8 && step_max >= 8 {
            (types::I64, 8)
        } else if rem >= 4 && step_max >= 4 {
            (types::I32, 4)
        } else if rem >= 2 && step_max >= 2 {
            (types::I16, 2)
        } else {
            (types::I8, 1)
        };
        let v = fb.ins().load(ty, flags, src, offset as i32);
        fb.ins().store(flags, v, dst, offset as i32);
        offset += step;
    }
}
