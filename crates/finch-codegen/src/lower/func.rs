//! Per-function lowering state (`FuncLowering`), local storage allocation,
//! place addressing, memory copy helpers, and Cranelift verification.

use std::collections::HashMap;

use cranelift_codegen::ir::{
    Block as ClifBlock, InstBuilder, MemFlagsData, StackSlot, StackSlotData, StackSlotKind, Value,
    types,
};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Variable};
use cranelift_module::{FuncId as ClifFuncId, Module};
use finch_abi::{OBJ_HEADER_SIZE, symbols};
use finch_diagnostics::Span;
use finch_mir::{BlockId, MirFunction, MirType, Operand, Place, Projection};

use crate::abi::{FuncAbi, FuncAbiMode};
use crate::error::CodegenError;
use crate::layout::{PTR_CLIF_TYPE, StorageRepr, TypeLayout};
use crate::lower::emit::{ClifOutput, define_body};
use crate::lower::{ModuleCodegen, stmt, term};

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
        elem_scalar: Option<types::Type>,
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
    /// Cached `FuncRef`s imported into the current Cranelift function.
    pub imported_funcs: HashMap<ClifFuncId, cranelift_codegen::ir::FuncRef>,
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
            let layout = cg.layouts.type_layout(cg.mir, &local_decl.ty);
            let storage = match layout.repr {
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
        for (idx, &storage) in locals.iter().enumerate() {
            if let LocalStorage::Var { var, clif_ty } = storage {
                // Skip incoming parameter locals; they will be bound immediately below.
                let is_param = mir_fn.params.iter().any(|p| p.index() == idx);
                if !is_param {
                    let zero = zero_const(&mut fb, clif_ty);
                    fb.def_var(var, zero);
                }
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

        let mut fl = FuncLowering {
            cg,
            mir_fn,
            abi,
            blocks,
            locals,
            sret_ptr,
            outcome_ptr,
            imported_funcs: HashMap::new(),
        };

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
            term::lower_terminator(&mut fl, &mut fb, mir_term)?;
        }

        // 5. Seal all blocks (handles loops, back-edges, and diamonds cleanly) and finalize.
        fb.seal_all_blocks();
        let target_cfg = fl.cg.object_module.target_config();
        fb.finalize(target_cfg);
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
        let checked: Vec<_> = finch_abi::traps::CALLS
            .iter()
            .filter_map(|name| cg.extern_funcs.get(*name).copied())
            .collect();
        cg.traps
            .record(sources, mir_fn, body, &ctx, &locations, &checked);
        if body != clif_id
            && let Some(offset) = cg.frame_costs.growth(clif_id)
        {
            cg.traps.record_growth(sources, mir_fn, clif_id, offset);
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
            .ok_or_else(|| CodegenError::InvalidMir {
                function: self.mir_fn.symbol.clone(),
                message: format!("out-of-bounds block {bb}"),
                span: self.mir_fn.span,
            })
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

    /// Resolves a MIR [`Place`] into a [`ResolvedPlace`] (variable, memory address, or array element).
    pub fn resolve_place(
        &mut self,
        fb: &mut FunctionBuilder<'_>,
        place: &Place,
        span: Span,
    ) -> Result<(ResolvedPlace, MirType), CodegenError> {
        let base_decl =
            self.mir_fn
                .local_decl(place.local)
                .ok_or_else(|| CodegenError::InvalidMir {
                    function: self.mir_fn.symbol.clone(),
                    message: format!("out-of-bounds local {}", place.local),
                    span,
                })?;
        let mut cur_ty = base_decl.ty.clone();
        let base_storage = self.locals[place.local.index()];

        if place.projections.is_empty() {
            let resolved = match base_storage {
                LocalStorage::ZeroSized => ResolvedPlace::ZeroSized,
                LocalStorage::Var { var, clif_ty } => ResolvedPlace::Var { var, clif_ty },
                LocalStorage::Slot { slot, size, align } => {
                    let addr = fb.ins().stack_addr(PTR_CLIF_TYPE, slot, 0);
                    ResolvedPlace::Addr {
                        addr,
                        size,
                        align,
                        scalar_ty: None,
                        is_weak: base_decl.is_weak,
                    }
                }
            };
            return Ok((resolved, cur_ty));
        }

        // Walk projections left-to-right.
        let mut cur_addr: Option<Value> = match base_storage {
            LocalStorage::Slot { slot, .. } => Some(fb.ins().stack_addr(PTR_CLIF_TYPE, slot, 0)),
            LocalStorage::Var { .. } | LocalStorage::ZeroSized => None,
        };
        let mut cur_scalar_val: Option<Value> = match base_storage {
            LocalStorage::Var { var, .. } => Some(fb.use_var(var)),
            LocalStorage::Slot { .. } | LocalStorage::ZeroSized => None,
        };
        let mut is_weak = base_decl.is_weak;

        for (proj_idx, proj) in place.projections.iter().enumerate() {
            let is_last = proj_idx + 1 == place.projections.len();
            match proj {
                Projection::Field(idx) => {
                    let base = cur_addr.ok_or_else(|| CodegenError::InvalidMir {
                        function: self.mir_fn.symbol.clone(),
                        message: format!("Field({idx}) projection requires addressable composite"),
                        span,
                    })?;
                    let field_layout = match &cur_ty {
                        MirType::Struct(sid) => {
                            let sl = self.cg.layouts.struct_layout(self.cg.mir, *sid).clone();
                            sl.fields.get(*idx).cloned().ok_or_else(|| {
                                CodegenError::InvalidMir {
                                    function: self.mir_fn.symbol.clone(),
                                    message: format!("struct {sid} field {idx} out of bounds"),
                                    span,
                                }
                            })?
                        }
                        MirType::Tuple(elems) => {
                            let tl = self.cg.layouts.tuple_layout(self.cg.mir, elems);
                            tl.fields.get(*idx).cloned().ok_or_else(|| {
                                CodegenError::InvalidMir {
                                    function: self.mir_fn.symbol.clone(),
                                    message: format!("tuple field {idx} out of bounds"),
                                    span,
                                }
                            })?
                        }
                        other => {
                            return Err(CodegenError::InvalidMir {
                                function: self.mir_fn.symbol.clone(),
                                message: format!(
                                    "Field({idx}) applied to non-struct/tuple {other:?}"
                                ),
                                span,
                            });
                        }
                    };
                    let next_addr = if field_layout.offset == 0 {
                        base
                    } else {
                        fb.ins().iadd_imm_s(base, field_layout.offset as i64)
                    };
                    cur_addr = Some(next_addr);
                    cur_scalar_val = None;
                    cur_ty = field_layout.ty;
                    is_weak = field_layout.is_weak;
                }

                Projection::ClassField(idx) => {
                    let obj_ptr = if let Some(val) = cur_scalar_val {
                        val
                    } else if let Some(addr) = cur_addr {
                        fb.ins()
                            .load(PTR_CLIF_TYPE, MemFlagsData::trusted(), addr, 0)
                    } else {
                        return Err(CodegenError::InvalidMir {
                            function: self.mir_fn.symbol.clone(),
                            message: "ClassField applied to zero-sized base".to_owned(),
                            span,
                        });
                    };
                    let MirType::Class(cid) = cur_ty else {
                        return Err(CodegenError::InvalidMir {
                            function: self.mir_fn.symbol.clone(),
                            message: format!("ClassField({idx}) applied to non-class {cur_ty:?}"),
                            span,
                        });
                    };
                    let cl = self.cg.layouts.class_layout(self.cg.mir, cid).clone();
                    let field_layout =
                        cl.fields
                            .get(*idx)
                            .cloned()
                            .ok_or_else(|| CodegenError::InvalidMir {
                                function: self.mir_fn.symbol.clone(),
                                message: format!("class {cid} field {idx} out of bounds"),
                                span,
                            })?;
                    let total_offset = cl.payload_offset + field_layout.offset;
                    let next_addr = fb.ins().iadd_imm_s(obj_ptr, total_offset as i64);
                    cur_addr = Some(next_addr);
                    cur_scalar_val = None;
                    cur_ty = field_layout.ty;
                    is_weak = field_layout.is_weak;
                }

                Projection::VariantPayload { tag, field } => {
                    let base = cur_addr.ok_or_else(|| CodegenError::InvalidMir {
                        function: self.mir_fn.symbol.clone(),
                        message: "VariantPayload requires addressable enum".to_owned(),
                        span,
                    })?;
                    let MirType::Enum(eid) = cur_ty else {
                        return Err(CodegenError::InvalidMir {
                            function: self.mir_fn.symbol.clone(),
                            message: format!("VariantPayload applied to non-enum {cur_ty:?}"),
                            span,
                        });
                    };
                    let el = self.cg.layouts.enum_layout(self.cg.mir, eid).clone();
                    let v = el
                        .variant_by_tag(*tag)
                        .ok_or_else(|| CodegenError::InvalidMir {
                            function: self.mir_fn.symbol.clone(),
                            message: format!("enum {eid} has no variant tag {tag}"),
                            span,
                        })?;
                    let fl =
                        v.fields
                            .get(*field)
                            .cloned()
                            .ok_or_else(|| CodegenError::InvalidMir {
                                function: self.mir_fn.symbol.clone(),
                                message: format!(
                                    "enum {eid} variant {tag} field {field} out of bounds"
                                ),
                                span,
                            })?;
                    let next_addr = fb.ins().iadd_imm_s(base, fl.offset as i64);
                    cur_addr = Some(next_addr);
                    cur_scalar_val = None;
                    cur_ty = fl.ty;
                    is_weak = false;
                }

                Projection::DerefBox => {
                    let obj_ptr = if let Some(val) = cur_scalar_val {
                        val
                    } else if let Some(addr) = cur_addr {
                        fb.ins()
                            .load(PTR_CLIF_TYPE, MemFlagsData::trusted(), addr, 0)
                    } else {
                        return Err(CodegenError::InvalidMir {
                            function: self.mir_fn.symbol.clone(),
                            message: "DerefBox applied to zero-sized base".to_owned(),
                            span,
                        });
                    };
                    match cur_ty {
                        MirType::Class(cid) => {
                            let cl = self.cg.layouts.class_layout(self.cg.mir, cid).clone();
                            let first = cl.fields.first().cloned().ok_or_else(|| {
                                CodegenError::InvalidMir {
                                    function: self.mir_fn.symbol.clone(),
                                    message: format!("DerefBox on empty class {cid}"),
                                    span,
                                }
                            })?;
                            let next_addr = fb
                                .ins()
                                .iadd_imm_s(obj_ptr, (cl.payload_offset + first.offset) as i64);
                            cur_addr = Some(next_addr);
                            cur_scalar_val = None;
                            cur_ty = first.ty;
                            is_weak = first.is_weak;
                        }
                        MirType::OpaqueHandle(_) | MirType::RawPtr => {
                            let next_addr = fb.ins().iadd_imm_s(obj_ptr, OBJ_HEADER_SIZE as i64);
                            cur_addr = Some(next_addr);
                            cur_scalar_val = None;
                            is_weak = false;
                        }
                        other => {
                            return Err(CodegenError::InvalidMir {
                                function: self.mir_fn.symbol.clone(),
                                message: format!("DerefBox applied to unsupported type {other:?}"),
                                span,
                            });
                        }
                    }
                }

                Projection::Index(idx_local) => {
                    let (arr_handle, owner) = if let Some(addr) = cur_addr {
                        let h = fb
                            .ins()
                            .load(PTR_CLIF_TYPE, MemFlagsData::trusted(), addr, 0);
                        (h, ArrayOwner::Addr(addr))
                    } else if let (Some(val), LocalStorage::Var { var, .. }) =
                        (cur_scalar_val, base_storage)
                    {
                        (val, ArrayOwner::Var(var))
                    } else {
                        return Err(CodegenError::InvalidMir {
                            function: self.mir_fn.symbol.clone(),
                            message: "Index applied to zero-sized base".to_owned(),
                            span,
                        });
                    };
                    let MirType::Array(elem_ty) = cur_ty else {
                        return Err(CodegenError::InvalidMir {
                            function: self.mir_fn.symbol.clone(),
                            message: format!("Index applied to non-array {cur_ty:?}"),
                            span,
                        });
                    };
                    let idx_val = match self.locals[idx_local.index()] {
                        LocalStorage::Var { var, clif_ty } => {
                            let raw = fb.use_var(var);
                            if clif_ty == types::I64 {
                                raw
                            } else {
                                fb.ins().uextend(types::I64, raw)
                            }
                        }
                        _ => {
                            return Err(CodegenError::InvalidMir {
                                function: self.mir_fn.symbol.clone(),
                                message: format!("array index local {idx_local} is not scalar"),
                                span,
                            });
                        }
                    };
                    let elem_layout = self.type_layout(&elem_ty);
                    let elem_scalar = match elem_layout.repr {
                        StorageRepr::Scalar(t) => Some(t),
                        _ => None,
                    };
                    if is_last {
                        return Ok((
                            ResolvedPlace::ArrayElem {
                                arr_handle,
                                index_val: idx_val,
                                elem_size: elem_layout.size,
                                elem_align: elem_layout.align,
                                elem_scalar,
                                owner,
                            },
                            *elem_ty,
                        ));
                    }
                    // Intermediate indexing into nested aggregate: copy element via `rt_array_get`
                    // into a temporary stack slot so subsequent field projections work.
                    let (_, tmp_addr) =
                        Self::alloc_temp_slot(fb, elem_layout.size, elem_layout.align);
                    let get_ref = self.runtime_func_ref(fb, symbols::RT_ARRAY_GET)?;
                    fb.ins().call(get_ref, &[arr_handle, idx_val, tmp_addr]);
                    cur_addr = Some(tmp_addr);
                    cur_scalar_val = None;
                    cur_ty = *elem_ty;
                    is_weak = false;
                }
            }
        }

        let final_layout = self.type_layout(&cur_ty);
        if final_layout.is_zero_sized() && !is_weak {
            return Ok((ResolvedPlace::ZeroSized, cur_ty));
        }

        let addr = cur_addr.ok_or_else(|| CodegenError::InvalidMir {
            function: self.mir_fn.symbol.clone(),
            message: "projected place did not resolve to an address".to_owned(),
            span,
        })?;
        let (size, align, scalar_ty) = if is_weak {
            (8, 8, Some(PTR_CLIF_TYPE))
        } else {
            let st = match final_layout.repr {
                StorageRepr::Scalar(t) => Some(t),
                _ => None,
            };
            (final_layout.size, final_layout.align, st)
        };
        Ok((
            ResolvedPlace::Addr {
                addr,
                size,
                align,
                scalar_ty,
                is_weak,
            },
            cur_ty,
        ))
    }

    /// Loads a [`Place`] as a [`LoweredValue`].
    pub fn read_place(
        &mut self,
        fb: &mut FunctionBuilder<'_>,
        place: &Place,
        span: Span,
    ) -> Result<(LoweredValue, MirType), CodegenError> {
        let (resolved, ty) = self.resolve_place(fb, place, span)?;
        let val = match resolved {
            ResolvedPlace::ZeroSized => LoweredValue::ZeroSized,
            ResolvedPlace::Var { var, .. } => LoweredValue::Scalar(fb.use_var(var)),
            ResolvedPlace::Addr {
                addr,
                size,
                align,
                scalar_ty,
                ..
            } => {
                if let Some(clif_ty) = scalar_ty {
                    LoweredValue::Scalar(fb.ins().load(clif_ty, MemFlagsData::trusted(), addr, 0))
                } else {
                    LoweredValue::Addr { addr, size, align }
                }
            }
            ResolvedPlace::ArrayElem {
                arr_handle,
                index_val,
                elem_size,
                elem_align,
                elem_scalar,
                ..
            } => {
                if elem_size == 0 {
                    LoweredValue::ZeroSized
                } else {
                    let (_, tmp_addr) = Self::alloc_temp_slot(fb, elem_size, elem_align);
                    let get_ref = self.runtime_func_ref(fb, symbols::RT_ARRAY_GET)?;
                    fb.ins().call(get_ref, &[arr_handle, index_val, tmp_addr]);
                    if let Some(clif_ty) = elem_scalar {
                        LoweredValue::Scalar(fb.ins().load(
                            clif_ty,
                            MemFlagsData::trusted(),
                            tmp_addr,
                            0,
                        ))
                    } else {
                        LoweredValue::Addr {
                            addr: tmp_addr,
                            size: elem_size,
                            align: elem_align,
                        }
                    }
                }
            }
        };
        Ok((val, ty))
    }

    /// Writes a [`LoweredValue`] into a [`Place`].
    pub fn write_place(
        &mut self,
        fb: &mut FunctionBuilder<'_>,
        place: &Place,
        val: LoweredValue,
        span: Span,
    ) -> Result<(), CodegenError> {
        let (resolved, _ty) = self.resolve_place(fb, place, span)?;
        match (resolved, val) {
            (ResolvedPlace::ZeroSized, _) | (_, LoweredValue::ZeroSized) => Ok(()),
            (ResolvedPlace::Var { var, .. }, LoweredValue::Scalar(v)) => {
                fb.def_var(var, v);
                super::debug::label(fb, self.mir_fn, place.local, v);
                Ok(())
            }
            (ResolvedPlace::Var { var, clif_ty }, LoweredValue::Addr { addr, .. }) => {
                let loaded = fb.ins().load(clif_ty, MemFlagsData::trusted(), addr, 0);
                fb.def_var(var, loaded);
                super::debug::label(fb, self.mir_fn, place.local, loaded);
                Ok(())
            }
            (ResolvedPlace::Addr { addr, size, .. }, LoweredValue::Scalar(v)) => {
                fb.ins().store(MemFlagsData::trusted(), v, addr, 0);
                // When a scalar default (e.g. `NullPtr` / `0`) is written into a composite
                // memory slot larger than 8 bytes, zero-initialize the trailing bytes so no
                // nested enum discriminant or ARC pointer contains uninitialized stack data.
                if size > 8 {
                    let zero64 = fb.ins().iconst(types::I64, 0);
                    let mut off = 8usize;
                    while off + 8 <= size {
                        fb.ins()
                            .store(MemFlagsData::trusted(), zero64, addr, off as i32);
                        off += 8;
                    }
                    if off < size {
                        let zero8 = fb.ins().iconst(types::I8, 0);
                        while off < size {
                            fb.ins()
                                .store(MemFlagsData::trusted(), zero8, addr, off as i32);
                            off += 1;
                        }
                    }
                }
                Ok(())
            }
            (
                ResolvedPlace::Addr {
                    addr: dst,
                    size,
                    align,
                    ..
                },
                LoweredValue::Addr { addr: src, .. },
            ) => {
                emit_memcpy(fb, dst, src, size, align);
                Ok(())
            }
            (
                ResolvedPlace::ArrayElem {
                    arr_handle,
                    index_val,
                    elem_size,
                    elem_align,
                    owner,
                    ..
                },
                val,
            ) => {
                let src_addr = match val {
                    LoweredValue::Scalar(v) => {
                        let (_, tmp) = Self::alloc_temp_slot(fb, elem_size, elem_align);
                        fb.ins().store(MemFlagsData::trusted(), v, tmp, 0);
                        tmp
                    }
                    LoweredValue::Addr { addr, .. } => addr,
                    LoweredValue::ZeroSized => fb.ins().iconst(PTR_CLIF_TYPE, 0),
                };
                let set_ref = self.runtime_func_ref(fb, symbols::RT_ARRAY_SET)?;
                let call = fb.ins().call(set_ref, &[arr_handle, index_val, src_addr]);
                let new_handle = fb.inst_results(call)[0];
                match owner {
                    ArrayOwner::Var(var) => fb.def_var(var, new_handle),
                    ArrayOwner::Addr(addr) => {
                        fb.ins().store(MemFlagsData::trusted(), new_handle, addr, 0);
                    }
                }
                Ok(())
            }
        }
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
                let fref = self.func_ref(fb, clif_id);
                LoweredValue::Scalar(fb.ins().func_addr(PTR_CLIF_TYPE, fref))
            }
            finch_mir::MirConst::String(s) => {
                if s.is_empty() {
                    LoweredValue::Scalar(fb.ins().iconst(PTR_CLIF_TYPE, 0))
                } else {
                    let data_id = self.cg.string_literals[s];
                    let gv = self.cg.object_module.declare_data_in_func(data_id, fb.func);
                    let bytes_ptr = fb.ins().symbol_value(PTR_CLIF_TYPE, gv);
                    let byte_len = fb.ins().iconst(types::I64, s.len() as i64);
                    let (_, out_slot) = Self::alloc_temp_slot(fb, 8, 8);
                    let from_utf8_ref = self.runtime_func_ref(fb, symbols::RT_STRING_FROM_UTF8)?;
                    fb.ins()
                        .call(from_utf8_ref, &[bytes_ptr, byte_len, out_slot]);
                    let handle = fb
                        .ins()
                        .load(PTR_CLIF_TYPE, MemFlagsData::trusted(), out_slot, 0);
                    LoweredValue::Scalar(handle)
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
            _ => Err(CodegenError::InvalidMir {
                function: self.mir_fn.symbol.clone(),
                message: format!("expected scalar value for {context}"),
                span,
            }),
        }
    }

    /// Materializes any non-zero-sized [`LoweredValue`] at an addressable pointer
    /// (spilling a scalar into a temporary stack slot if needed).
    pub fn materialize_addr(
        fb: &mut FunctionBuilder<'_>,
        val: LoweredValue,
        layout: &TypeLayout,
    ) -> Option<Value> {
        match val {
            LoweredValue::ZeroSized => None,
            LoweredValue::Addr { addr, .. } => Some(addr),
            LoweredValue::Scalar(v) => {
                let (_, addr) = Self::alloc_temp_slot(fb, layout.size, layout.align);
                fb.ins().store(MemFlagsData::trusted(), v, addr, 0);
                Some(addr)
            }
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

/// Copies `size` bytes from `src` to `dst` using aligned 8/4/2/1-byte loads and stores.
pub fn emit_memcpy(
    fb: &mut FunctionBuilder<'_>,
    dst: Value,
    src: Value,
    size: usize,
    align: usize,
) {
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
