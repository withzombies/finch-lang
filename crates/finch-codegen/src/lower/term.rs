//! MIR [`Terminator`] lowering: `Goto`, `SwitchInt`, `Return`, `PropagateError`,
//! `PropagateCancel`, `Trap`, `Unreachable`, and direct/indirect/witness/runtime/foreign
//! `Call` (supporting both direct leaf ABI and 3-exit `Ok | Err | Cancel` ABI).

use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{
    AbiParam, Block, InstBuilder, MemFlagsData, Signature, TrapCode, Value, types,
};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Switch};
use cranelift_module::{DataDescription, FuncId as ClifFuncId, Linkage, Module};
use finch_abi::{
    CallStatus, OBJ_HEADER_SIZE, OUTCOME_FLAG_PAYLOAD_INITIALIZED, OUTCOME_FLAGS_OFFSET,
    OUTCOME_HEADER_SIZE, OUTCOME_PAYLOAD_SIZE_OFFSET, OUTCOME_STATUS_OFFSET, TypeFlags, symbols,
};
use finch_diagnostics::Span;
use finch_mir::{
    BlockId, FuncId, LocalId, MirCallee, MirConst, MirType, Operand, Place, Terminator,
    TerminatorKind, TrapReason,
};

use crate::abi::{FuncAbiMode, OutcomeAllocation, compute_indirect_sig};
use crate::descriptors::{WITNESS_METHOD_COUNT_OFFSET, WITNESS_METHODS_OFFSET};
use crate::error::CodegenError;
use crate::isa::default_call_conv;
use crate::layout::{PTR_ALIGN, PTR_CLIF_TYPE, PTR_SIZE, StorageRepr, TypeLayout, align_up};
use crate::lower::ParThunkEntry;
use crate::lower::func::{FuncLowering, LoweredValue, ResolvedPlace, emit_memcpy};

/// Non-zero user trap codes for Finch-specific runtime traps.
pub const TRAP_INVALID_CALL_STATUS: TrapCode = TrapCode::unwrap_user(1);
pub const TRAP_ASSERTION_FAILED: TrapCode = TrapCode::unwrap_user(2);
pub const TRAP_PRECONDITION_FAILED: TrapCode = TrapCode::unwrap_user(3);
pub const TRAP_UNREACHABLE: TrapCode = TrapCode::unwrap_user(4);
pub const TRAP_CUSTOM: TrapCode = TrapCode::unwrap_user(5);

/// Maps a MIR [`TrapReason`] to a Cranelift [`TrapCode`].
pub const fn trap_code_for_reason(reason: &TrapReason) -> TrapCode {
    match reason {
        TrapReason::IntegerOverflow => TrapCode::INTEGER_OVERFLOW,
        TrapReason::DivisionByZero => TrapCode::INTEGER_DIVISION_BY_ZERO,
        TrapReason::IndexOutOfBounds => TrapCode::HEAP_OUT_OF_BOUNDS,
        TrapReason::InvalidCallStatus => TRAP_INVALID_CALL_STATUS,
        TrapReason::AssertionFailed => TRAP_ASSERTION_FAILED,
        TrapReason::PreconditionFailed => TRAP_PRECONDITION_FAILED,
        TrapReason::Unreachable => TRAP_UNREACHABLE,
        TrapReason::Custom(_) => TRAP_CUSTOM,
    }
}

/// Lowers one MIR [`Terminator`] into Cranelift control-flow instructions.
pub fn lower_terminator(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    term: &Terminator,
) -> Result<(), CodegenError> {
    let span = term.span;
    match &term.kind {
        TerminatorKind::Goto(target) => {
            let dst = fl.block(*target)?;
            fb.ins().jump(dst, &[]);
            Ok(())
        }

        TerminatorKind::SwitchInt {
            discr,
            targets,
            otherwise,
        } => {
            let (val, _) = fl.eval_operand(fb, discr, span)?;
            let discr_val = fl.expect_scalar(val, "SwitchInt discriminant", span)?;
            let otherwise_bb = fl.block(*otherwise)?;

            if targets.is_empty() {
                fb.ins().jump(otherwise_bb, &[]);
                return Ok(());
            }

            // Fast path for a single branch (e.g. `Bool` if/else): emit a direct `brif`.
            if targets.len() == 1 {
                let (arm_val, arm_bb_id) = targets[0];
                let arm_bb = fl.block(arm_bb_id)?;
                let cmp = fb.ins().icmp_imm_s(IntCC::Equal, discr_val, arm_val as i64);
                fb.ins().brif(cmp, arm_bb, &[], otherwise_bb, &[]);
                return Ok(());
            }

            let discr_bits = fb.func.dfg.value_type(discr_val).bits();
            let mask: u128 = if discr_bits >= 128 {
                u128::MAX
            } else {
                (1u128 << discr_bits) - 1
            };
            let mut switch = Switch::new();
            for &(arm_val, arm_bb_id) in targets {
                let arm_bb = fl.block(arm_bb_id)?;
                switch.set_entry((arm_val as u128) & mask, arm_bb);
            }
            switch.emit(fb, discr_val, otherwise_bb);
            Ok(())
        }

        TerminatorKind::Return => lower_return(fl, fb, span),

        TerminatorKind::PropagateError { error } => {
            lower_propagate_error(fl, fb, error.as_ref(), span)
        }

        TerminatorKind::PropagateCancel => lower_propagate_cancel(fl, fb, span),

        TerminatorKind::Trap { reason } => {
            fb.ins().trap(trap_code_for_reason(reason));
            Ok(())
        }

        TerminatorKind::Unreachable => {
            fb.ins().trap(TRAP_UNREACHABLE);
            Ok(())
        }

        TerminatorKind::Call {
            callee,
            args,
            dest,
            ok,
            err,
            cancel,
            ..
        } => lower_call(
            fl,
            fb,
            callee,
            args,
            dest.as_ref(),
            *ok,
            *err,
            *cancel,
            span,
        ),
    }
}

fn lower_return(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    span: Span,
) -> Result<(), CodegenError> {
    let ret_place = Place::local(LocalId::RETURN_PLACE);
    let (ret_val, ret_ty) = fl.read_place(fb, &ret_place, span)?;
    let ret_layout = fl.type_layout(&ret_ty);

    match fl.abi.mode {
        FuncAbiMode::Direct => match ret_val {
            LoweredValue::ZeroSized => {
                fb.ins().return_(&[]);
            }
            LoweredValue::Scalar(v) => {
                fb.ins().return_(&[v]);
            }
            LoweredValue::Addr { addr, .. } => {
                let sret = fl.sret_ptr.ok_or_else(|| CodegenError::InvalidMir {
                    function: fl.mir_fn.symbol.clone(),
                    message: "composite return missing sret pointer".to_owned(),
                    span,
                })?;
                emit_memcpy(fb, sret, addr, ret_layout.size, ret_layout.align);
                fb.ins().return_(&[]);
            }
        },
        FuncAbiMode::ThreeExit => {
            let outcome_ptr = fl.outcome_ptr.ok_or_else(|| CodegenError::InvalidMir {
                function: fl.mir_fn.symbol.clone(),
                message: "ThreeExit function missing outcome_ptr".to_owned(),
                span,
            })?;
            let status_ok = fb.ins().iconst(types::I8, CallStatus::Ok.as_u8() as i64);
            fb.ins().store(
                MemFlagsData::trusted(),
                status_ok,
                outcome_ptr,
                OUTCOME_STATUS_OFFSET as i32,
            );
            let flags_val = if ret_layout.size > 0 {
                OUTCOME_FLAG_PAYLOAD_INITIALIZED
            } else {
                0
            };
            let flags_c = fb.ins().iconst(types::I8, flags_val as i64);
            fb.ins().store(
                MemFlagsData::trusted(),
                flags_c,
                outcome_ptr,
                OUTCOME_FLAGS_OFFSET as i32,
            );
            let payload_addr = fb.ins().iadd_imm_s(outcome_ptr, OUTCOME_HEADER_SIZE as i64);
            match ret_val {
                LoweredValue::ZeroSized => {}
                LoweredValue::Scalar(v) => {
                    fb.ins().store(MemFlagsData::trusted(), v, payload_addr, 0);
                }
                LoweredValue::Addr { addr, .. } => {
                    emit_memcpy(fb, payload_addr, addr, ret_layout.size, ret_layout.align);
                }
            }
            fb.ins().return_(&[status_ok]);
        }
    }
    Ok(())
}

fn lower_propagate_error(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    error: Option<&Operand>,
    span: Span,
) -> Result<(), CodegenError> {
    let outcome_ptr = fl.outcome_ptr.ok_or_else(|| CodegenError::InvalidMir {
        function: fl.mir_fn.symbol.clone(),
        message: "PropagateError used in Direct (non-fallible) function".to_owned(),
        span,
    })?;
    let status_err = fb.ins().iconst(types::I8, CallStatus::Err.as_u8() as i64);
    fb.ins().store(
        MemFlagsData::trusted(),
        status_err,
        outcome_ptr,
        OUTCOME_STATUS_OFFSET as i32,
    );

    if let Some(err_op) = error {
        let (err_val, err_ty) = fl.eval_operand(fb, err_op, span)?;
        let err_layout = fl.type_layout(&err_ty);
        let flags_val = if err_layout.size > 0 {
            OUTCOME_FLAG_PAYLOAD_INITIALIZED
        } else {
            0
        };
        let flags_c = fb.ins().iconst(types::I8, flags_val as i64);
        fb.ins().store(
            MemFlagsData::trusted(),
            flags_c,
            outcome_ptr,
            OUTCOME_FLAGS_OFFSET as i32,
        );
        let payload_addr = fb.ins().iadd_imm_s(outcome_ptr, OUTCOME_HEADER_SIZE as i64);
        match err_val {
            LoweredValue::ZeroSized => {}
            LoweredValue::Scalar(v) => {
                fb.ins().store(MemFlagsData::trusted(), v, payload_addr, 0);
            }
            LoweredValue::Addr { addr, .. } => {
                emit_memcpy(fb, payload_addr, addr, err_layout.size, err_layout.align);
            }
        }
    }
    // When `error` is `None`, the callee's error payload was already copied into
    // `outcome_ptr` on the `Call`'s `err` edge!
    fb.ins().return_(&[status_err]);
    Ok(())
}

fn lower_propagate_cancel(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    span: Span,
) -> Result<(), CodegenError> {
    let outcome_ptr = fl.outcome_ptr.ok_or_else(|| CodegenError::InvalidMir {
        function: fl.mir_fn.symbol.clone(),
        message: "PropagateCancel used in non-cancellable Direct function".to_owned(),
        span,
    })?;
    let status_cancel = fb
        .ins()
        .iconst(types::I8, CallStatus::Cancel.as_u8() as i64);
    fb.ins().store(
        MemFlagsData::trusted(),
        status_cancel,
        outcome_ptr,
        OUTCOME_STATUS_OFFSET as i32,
    );
    fb.ins().return_(&[status_cancel]);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn lower_call(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    callee: &MirCallee,
    args: &[Operand],
    dest: Option<&Place>,
    ok_bb_id: BlockId,
    err_bb_id: Option<BlockId>,
    cancel_bb_id: Option<BlockId>,
    span: Span,
) -> Result<(), CodegenError> {
    let ok_bb = fl.block(ok_bb_id)?;
    let err_bb = match err_bb_id {
        Some(id) => Some(fl.block(id)?),
        None => None,
    };
    let cancel_bb = match cancel_bb_id {
        Some(id) => Some(fl.block(id)?),
        None => None,
    };

    // Evaluate all user arguments left-to-right (historical design archive: `book/mir.md`).
    let mut lowered_args = Vec::with_capacity(args.len());
    for arg in args {
        let (val, ty) = fl.eval_operand(fb, arg, span)?;
        lowered_args.push((val, ty));
    }

    let dest_ty = dest
        .and_then(|p| fl.cg.mir.place_ty(fl.mir_fn, p))
        .unwrap_or(MirType::Void);
    let dest_layout = fl.type_layout(&dest_ty);

    match callee {
        MirCallee::Direct(fid) => {
            let clif_fid = *fl
                .cg
                .func_ids
                .get(fid)
                .ok_or_else(|| CodegenError::InvalidMir {
                    function: fl.mir_fn.symbol.clone(),
                    message: format!("direct call to unknown function {fid}"),
                    span,
                })?;
            let callee_abi = fl.cg.func_abis[fid].clone();
            let fref = fl.func_ref(fb, clif_fid);

            match callee_abi.mode {
                FuncAbiMode::Direct => {
                    let mut clif_args = Vec::new();
                    let sret_addr = if callee_abi.has_sret {
                        let (_, addr) = FuncLowering::alloc_temp_slot(
                            fb,
                            dest_layout.size.max(8),
                            dest_layout.align.max(8),
                        );
                        clif_args.push(addr);
                        Some(addr)
                    } else {
                        None
                    };
                    push_marshaled_args(fl, fb, &lowered_args, &mut clif_args);
                    let call_inst = fb.ins().call(fref, &clif_args);
                    let results: Vec<Value> = fb.inst_results(call_inst).to_vec();
                    write_direct_call_dest(fl, fb, dest, &dest_layout, &results, sret_addr, span)?;
                    fb.ins().jump(ok_bb, &[]);
                    Ok(())
                }
                FuncAbiMode::ThreeExit => {
                    let (outcome_ptr, is_heap) = alloc_outcome_record(
                        fl,
                        fb,
                        callee_abi.outcome_payload_size,
                        callee_abi.outcome_total_size,
                    )?;
                    let mut clif_args = vec![outcome_ptr];
                    push_marshaled_args(fl, fb, &lowered_args, &mut clif_args);
                    let call_inst = fb.ins().call(fref, &clif_args);
                    let status = fb.inst_results(call_inst)[0];
                    dispatch_three_exit(
                        fl,
                        fb,
                        status,
                        outcome_ptr,
                        is_heap,
                        callee_abi.err_size,
                        dest,
                        &dest_layout,
                        ok_bb,
                        err_bb,
                        cancel_bb,
                        span,
                    )
                }
            }
        }

        MirCallee::Witness { table, slot } => {
            if let Some((ex_val, MirType::Existential { .. })) = lowered_args.first() {
                // Dynamic existential dispatch through `ExistentialBox { payload, witness }`:
                // load the runtime `WitnessTable` pointer from word 1 and invoke the
                // uniform `ThreeExit` unboxing thunk at `methods[method_count + slot]`.
                let ex_addr = match *ex_val {
                    LoweredValue::Addr { addr, .. } => addr,
                    _ => {
                        return Err(CodegenError::InvalidMir {
                            function: fl.mir_fn.symbol.clone(),
                            message: "Existential receiver must be addressable 2-word box"
                                .to_owned(),
                            span,
                        });
                    }
                };
                let payload_obj_ptr =
                    fb.ins()
                        .load(PTR_CLIF_TYPE, MemFlagsData::trusted(), ex_addr, 0);
                let dynamic_wt_ptr = fb.ins().load(
                    PTR_CLIF_TYPE,
                    MemFlagsData::trusted(),
                    ex_addr,
                    PTR_SIZE as i32,
                );
                let method_count = fb.ins().load(
                    PTR_CLIF_TYPE,
                    MemFlagsData::trusted(),
                    dynamic_wt_ptr,
                    WITNESS_METHOD_COUNT_OFFSET,
                );
                let methods_ptr = fb.ins().load(
                    PTR_CLIF_TYPE,
                    MemFlagsData::trusted(),
                    dynamic_wt_ptr,
                    WITNESS_METHODS_OFFSET,
                );
                let thunk_idx = fb.ins().iadd_imm_s(method_count, *slot as i64);
                let byte_off = fb.ins().ishl_imm_u(thunk_idx, 3);
                let slot_addr = fb.ins().iadd(methods_ptr, byte_off);
                let thunk_ptr = fb
                    .ins()
                    .load(PTR_CLIF_TYPE, MemFlagsData::trusted(), slot_addr, 0);

                let call_conv = default_call_conv(fl.cg.target);
                let mut sig = Signature::new(call_conv);
                sig.params.push(AbiParam::new(PTR_CLIF_TYPE)); // outcome_ptr
                sig.params.push(AbiParam::new(PTR_CLIF_TYPE)); // payload_obj_ptr
                for (_, arg_ty) in lowered_args.iter().skip(1) {
                    let alayout = fl.type_layout(arg_ty);
                    match alayout.repr {
                        StorageRepr::ZeroSized => {}
                        StorageRepr::Scalar(t) => sig.params.push(AbiParam::new(t)),
                        StorageRepr::Memory { .. } => sig.params.push(AbiParam::new(PTR_CLIF_TYPE)),
                    }
                }
                sig.returns.push(AbiParam::new(types::I8));
                let sig_ref = fb.import_signature(sig);

                let payload_sz = dest_layout.size.max(fl.abi.err_size).max(8);
                let total_sz = align_up(OUTCOME_HEADER_SIZE + payload_sz, 16);
                let (outcome_ptr, is_heap) = alloc_outcome_record(fl, fb, payload_sz, total_sz)?;
                let mut clif_args = vec![outcome_ptr, payload_obj_ptr];
                push_marshaled_args(fl, fb, &lowered_args[1..], &mut clif_args);
                let call_inst = fb.ins().call_indirect(sig_ref, thunk_ptr, &clif_args);
                let status = fb.inst_results(call_inst)[0];
                return dispatch_three_exit(
                    fl,
                    fb,
                    status,
                    outcome_ptr,
                    is_heap,
                    fl.abi.err_size,
                    dest,
                    &dest_layout,
                    ok_bb,
                    err_bb,
                    cancel_bb,
                    span,
                );
            }

            let wt_def = fl.cg.mir.witness_table(*table).cloned().ok_or_else(|| {
                CodegenError::InvalidMir {
                    function: fl.mir_fn.symbol.clone(),
                    message: format!("unknown witness table {table}"),
                    span,
                }
            })?;
            let method_fid =
                *wt_def
                    .methods
                    .get(*slot)
                    .ok_or_else(|| CodegenError::InvalidMir {
                        function: fl.mir_fn.symbol.clone(),
                        message: format!("witness table {table} slot {slot} out of bounds"),
                        span,
                    })?;
            let callee_abi = fl.cg.func_abis[&method_fid].clone();
            let wt_data_id = fl.cg.descriptors.witness_tables[table];
            let wt_gv = fl
                .cg
                .object_module
                .declare_data_in_func(wt_data_id, fb.func);
            let wt_ptr = fb.ins().symbol_value(PTR_CLIF_TYPE, wt_gv);
            let methods_ptr = fb.ins().load(
                PTR_CLIF_TYPE,
                MemFlagsData::trusted(),
                wt_ptr,
                WITNESS_METHODS_OFFSET,
            );
            let fn_ptr = fb.ins().load(
                PTR_CLIF_TYPE,
                MemFlagsData::trusted(),
                methods_ptr,
                (*slot * PTR_SIZE) as i32,
            );
            let sig_ref = fb.import_signature(callee_abi.signature.clone());

            match callee_abi.mode {
                FuncAbiMode::Direct => {
                    let mut clif_args = Vec::new();
                    let sret_addr = if callee_abi.has_sret {
                        let (_, addr) = FuncLowering::alloc_temp_slot(
                            fb,
                            dest_layout.size.max(8),
                            dest_layout.align.max(8),
                        );
                        clif_args.push(addr);
                        Some(addr)
                    } else {
                        None
                    };
                    push_marshaled_args(fl, fb, &lowered_args, &mut clif_args);
                    let call_inst = fb.ins().call_indirect(sig_ref, fn_ptr, &clif_args);
                    let results: Vec<Value> = fb.inst_results(call_inst).to_vec();
                    write_direct_call_dest(fl, fb, dest, &dest_layout, &results, sret_addr, span)?;
                    fb.ins().jump(ok_bb, &[]);
                    Ok(())
                }
                FuncAbiMode::ThreeExit => {
                    let (outcome_ptr, is_heap) = alloc_outcome_record(
                        fl,
                        fb,
                        callee_abi.outcome_payload_size,
                        callee_abi.outcome_total_size,
                    )?;
                    let mut clif_args = vec![outcome_ptr];
                    push_marshaled_args(fl, fb, &lowered_args, &mut clif_args);
                    let call_inst = fb.ins().call_indirect(sig_ref, fn_ptr, &clif_args);
                    let status = fb.inst_results(call_inst)[0];
                    dispatch_three_exit(
                        fl,
                        fb,
                        status,
                        outcome_ptr,
                        is_heap,
                        callee_abi.err_size,
                        dest,
                        &dest_layout,
                        ok_bb,
                        err_bb,
                        cancel_bb,
                        span,
                    )
                }
            }
        }

        MirCallee::Closure(place) => {
            let (resolved, ty) = fl.resolve_place(fb, place, span)?;
            let MirType::Closure { params, ret } = ty else {
                return Err(CodegenError::InvalidMir {
                    function: fl.mir_fn.symbol.clone(),
                    message: format!("Closure callee place has non-closure type {ty:?}"),
                    span,
                });
            };
            let ResolvedPlace::Addr { addr, .. } = resolved else {
                return Err(CodegenError::InvalidMir {
                    function: fl.mir_fn.symbol.clone(),
                    message: "Closure callee place is not addressable".to_owned(),
                    span,
                });
            };
            let fn_ptr = fb
                .ins()
                .load(PTR_CLIF_TYPE, MemFlagsData::trusted(), addr, 0);
            let env_ptr = fb.ins().load(
                PTR_CLIF_TYPE,
                MemFlagsData::trusted(),
                addr,
                PTR_SIZE as i32,
            );
            // Retain `env_ptr` for the callee's consumed parameter claim (safe no-op when null)
            // so the caller's closure handle remains reusable across multiple invocations.
            let rc_inc_ref = fl.runtime_func_ref(fb, symbols::RT_RC_INC)?;
            fb.ins().call(rc_inc_ref, &[env_ptr]);

            let mode = if err_bb.is_some() || cancel_bb.is_some() {
                FuncAbiMode::ThreeExit
            } else {
                FuncAbiMode::Direct
            };
            let (sig, has_sret) = compute_indirect_sig(
                fl.cg.mir,
                &params,
                &ret,
                true,
                mode,
                &mut fl.cg.layouts,
                fl.cg.target,
            );
            let sig_ref = fb.import_signature(sig);

            match mode {
                FuncAbiMode::Direct => {
                    let mut clif_args = Vec::new();
                    let sret_addr = if has_sret {
                        let (_, saddr) = FuncLowering::alloc_temp_slot(
                            fb,
                            dest_layout.size.max(8),
                            dest_layout.align.max(8),
                        );
                        clif_args.push(saddr);
                        Some(saddr)
                    } else {
                        None
                    };
                    clif_args.push(env_ptr);
                    push_marshaled_args(fl, fb, &lowered_args, &mut clif_args);
                    let call_inst = fb.ins().call_indirect(sig_ref, fn_ptr, &clif_args);
                    let results: Vec<Value> = fb.inst_results(call_inst).to_vec();
                    write_direct_call_dest(fl, fb, dest, &dest_layout, &results, sret_addr, span)?;
                    fb.ins().jump(ok_bb, &[]);
                    Ok(())
                }
                FuncAbiMode::ThreeExit => {
                    let payload_sz = dest_layout.size.max(fl.abi.err_size);
                    let total_sz = align_up(OUTCOME_HEADER_SIZE + payload_sz, 16);
                    let (outcome_ptr, is_heap) =
                        alloc_outcome_record(fl, fb, payload_sz, total_sz)?;
                    let mut clif_args = vec![outcome_ptr, env_ptr];
                    push_marshaled_args(fl, fb, &lowered_args, &mut clif_args);
                    let call_inst = fb.ins().call_indirect(sig_ref, fn_ptr, &clif_args);
                    let status = fb.inst_results(call_inst)[0];
                    dispatch_three_exit(
                        fl,
                        fb,
                        status,
                        outcome_ptr,
                        is_heap,
                        fl.abi.err_size,
                        dest,
                        &dest_layout,
                        ok_bb,
                        err_bb,
                        cancel_bb,
                        span,
                    )
                }
            }
        }

        MirCallee::FnPtr(place) => {
            let (val, ty) = fl.read_place(fb, place, span)?;
            let fn_ptr = fl.expect_scalar(val, "FnPtr callee", span)?;
            let MirType::FnPtr { params, ret } = ty else {
                return Err(CodegenError::InvalidMir {
                    function: fl.mir_fn.symbol.clone(),
                    message: format!("FnPtr callee place has non-FnPtr type {ty:?}"),
                    span,
                });
            };
            let mode = if err_bb.is_some() || cancel_bb.is_some() {
                FuncAbiMode::ThreeExit
            } else {
                FuncAbiMode::Direct
            };
            let (sig, has_sret) = compute_indirect_sig(
                fl.cg.mir,
                &params,
                &ret,
                false,
                mode,
                &mut fl.cg.layouts,
                fl.cg.target,
            );
            let sig_ref = fb.import_signature(sig);
            match mode {
                FuncAbiMode::Direct => {
                    let mut clif_args = Vec::new();
                    let sret_addr = if has_sret {
                        let (_, saddr) = FuncLowering::alloc_temp_slot(
                            fb,
                            dest_layout.size.max(8),
                            dest_layout.align.max(8),
                        );
                        clif_args.push(saddr);
                        Some(saddr)
                    } else {
                        None
                    };
                    push_marshaled_args(fl, fb, &lowered_args, &mut clif_args);
                    let call_inst = fb.ins().call_indirect(sig_ref, fn_ptr, &clif_args);
                    let results: Vec<Value> = fb.inst_results(call_inst).to_vec();
                    write_direct_call_dest(fl, fb, dest, &dest_layout, &results, sret_addr, span)?;
                    fb.ins().jump(ok_bb, &[]);
                    Ok(())
                }
                FuncAbiMode::ThreeExit => {
                    let payload_sz = dest_layout.size.max(fl.abi.err_size);
                    let total_sz = align_up(OUTCOME_HEADER_SIZE + payload_sz, 16);
                    let (outcome_ptr, is_heap) =
                        alloc_outcome_record(fl, fb, payload_sz, total_sz)?;
                    let mut clif_args = vec![outcome_ptr];
                    push_marshaled_args(fl, fb, &lowered_args, &mut clif_args);
                    let call_inst = fb.ins().call_indirect(sig_ref, fn_ptr, &clif_args);
                    let status = fb.inst_results(call_inst)[0];
                    dispatch_three_exit(
                        fl,
                        fb,
                        status,
                        outcome_ptr,
                        is_heap,
                        fl.abi.err_size,
                        dest,
                        &dest_layout,
                        ok_bb,
                        err_bb,
                        cancel_bb,
                        span,
                    )
                }
            }
        }

        MirCallee::Runtime(name) | MirCallee::Foreign(name) => {
            if let MirCallee::Runtime(rt_name) = callee
                && lower_specialized_runtime_call(
                    fl,
                    fb,
                    rt_name,
                    args,
                    &lowered_args,
                    dest,
                    &dest_ty,
                    &dest_layout,
                    ok_bb,
                    err_bb,
                    cancel_bb,
                    span,
                )?
            {
                return Ok(());
            }

            let has_status_edges = err_bb.is_some() || cancel_bb.is_some();
            let sig = fl
                .cg
                .compute_extern_call_sig(fl.mir_fn, name, args, dest, has_status_edges);
            let ext_id = fl.cg.ensure_extern_import(name, sig.clone())?;
            let fref = fl.func_ref(fb, ext_id);

            let mut clif_args = Vec::new();
            let sret_addr = if matches!(dest_layout.repr, StorageRepr::Memory { .. })
                && sig.returns.is_empty()
                && sig.params.len() > lowered_args.len()
            {
                let (_, saddr) = FuncLowering::alloc_temp_slot(
                    fb,
                    dest_layout.size.max(8),
                    dest_layout.align.max(8),
                );
                clif_args.push(saddr);
                Some(saddr)
            } else {
                None
            };
            push_marshaled_args(fl, fb, &lowered_args, &mut clif_args);

            // Pad missing trailing pointer/zero params if a known C runtime helper
            // expects a leading null task pointer (e.g. `rt_poll_check(NULL)`).
            if clif_args.len() < sig.params.len() {
                let missing = sig.params.len() - clif_args.len();
                let mut padded = Vec::with_capacity(sig.params.len());
                for i in 0..missing {
                    let pty = sig.params[i].value_type;
                    padded.push(crate::lower::func::zero_const(fb, pty));
                }
                padded.extend(clif_args);
                clif_args = padded;
            }

            let call_inst = fb.ins().call(fref, &clif_args);
            let results: Vec<Value> = fb.inst_results(call_inst).to_vec();

            if has_status_edges
                && (dest.is_none() || dest_layout.is_zero_sized())
                && results.len() == 1
                && sig.returns[0].value_type == types::I8
            {
                let status = results[0];
                dispatch_status_only(fb, status, ok_bb, err_bb, cancel_bb);
                return Ok(());
            }

            write_direct_call_dest(fl, fb, dest, &dest_layout, &results, sret_addr, span)?;
            fb.ins().jump(ok_bb, &[]);
            Ok(())
        }
    }
}

/// Lowers runtime calls whose C ABI requires spilling element/key/value arguments
/// to pointers, passing static `ElemOps`/`DictOps`/`SetOps` descriptor tables, or
/// converting `(bool, *mut out)` results into Finch `Optional<T>` enums.
///
/// Returns `Ok(true)` if handled, or `Ok(false)` to fall through to generic extern call.
#[allow(clippy::too_many_arguments)]
fn lower_specialized_runtime_call(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    name: &str,
    mir_args: &[Operand],
    lowered_args: &[(LoweredValue, MirType)],
    dest: Option<&Place>,
    dest_ty: &MirType,
    dest_layout: &TypeLayout,
    ok_bb: Block,
    err_bb: Option<Block>,
    cancel_bb: Option<Block>,
    span: Span,
) -> Result<bool, CodegenError> {
    match name {
        symbols::RT_ARRAY_PUSH if lowered_args.len() >= 2 => {
            let elem_ty = match dest_ty {
                MirType::Array(inner) => (**inner).clone(),
                _ => match &lowered_args[0].1 {
                    MirType::Array(inner) => (**inner).clone(),
                    _ => lowered_args[1].1.clone(),
                },
            };
            let buf_ptr = fl.expect_scalar(lowered_args[0].0, "rt_array_push buf", span)?;
            let elem_ptr = spill_value_to_ptr(fl, fb, lowered_args[1].0, &elem_ty);
            let ops_data_id = *fl
                .cg
                .descriptors
                .array_elem_ops
                .get(&elem_ty)
                .ok_or_else(|| CodegenError::InvalidMir {
                    function: fl.mir_fn.symbol.clone(),
                    message: format!(
                        "missing ElemOps descriptor for array element type {elem_ty:?}"
                    ),
                    span,
                })?;
            let ops_gv = fl
                .cg
                .object_module
                .declare_data_in_func(ops_data_id, fb.func);
            let ops_ptr = fb.ins().symbol_value(PTR_CLIF_TYPE, ops_gv);

            let fref = fl.runtime_func_ref(fb, symbols::RT_ARRAY_PUSH)?;
            let call_inst = fb.ins().call(fref, &[buf_ptr, elem_ptr, ops_ptr]);
            let results: Vec<Value> = fb.inst_results(call_inst).to_vec();
            write_direct_call_dest(fl, fb, dest, dest_layout, &results, None, span)?;
            fb.ins().jump(ok_bb, &[]);
            Ok(true)
        }

        symbols::RT_DICT_INSERT if lowered_args.len() >= 3 => {
            let (k_ty, v_ty) = match dest_ty {
                MirType::Dict(k, v) => ((**k).clone(), (**v).clone()),
                _ => match &lowered_args[0].1 {
                    MirType::Dict(k, v) => ((**k).clone(), (**v).clone()),
                    _ => (lowered_args[1].1.clone(), lowered_args[2].1.clone()),
                },
            };
            let buf_ptr = fl.expect_scalar(lowered_args[0].0, "rt_dict_insert buf", span)?;
            let key_ptr = spill_value_to_ptr(fl, fb, lowered_args[1].0, &k_ty);
            let val_ptr = spill_value_to_ptr(fl, fb, lowered_args[2].0, &v_ty);
            let ops_data_id = *fl
                .cg
                .descriptors
                .dict_ops
                .get(&(k_ty.clone(), v_ty.clone()))
                .ok_or_else(|| CodegenError::InvalidMir {
                    function: fl.mir_fn.symbol.clone(),
                    message: format!("missing DictOps descriptor for ({k_ty:?}, {v_ty:?})"),
                    span,
                })?;
            let ops_gv = fl
                .cg
                .object_module
                .declare_data_in_func(ops_data_id, fb.func);
            let ops_ptr = fb.ins().symbol_value(PTR_CLIF_TYPE, ops_gv);

            let fref = fl.runtime_func_ref(fb, symbols::RT_DICT_INSERT)?;
            let call_inst = fb.ins().call(fref, &[buf_ptr, key_ptr, val_ptr, ops_ptr]);
            let results: Vec<Value> = fb.inst_results(call_inst).to_vec();
            write_direct_call_dest(fl, fb, dest, dest_layout, &results, None, span)?;
            fb.ins().jump(ok_bb, &[]);
            Ok(true)
        }

        symbols::RT_DICT_GET if lowered_args.len() == 2 => {
            let (k_ty, v_ty) = match &lowered_args[0].1 {
                MirType::Dict(k, v) => ((**k).clone(), (**v).clone()),
                _ => (lowered_args[1].1.clone(), MirType::i64()),
            };
            let buf_ptr = fl.expect_scalar(lowered_args[0].0, "rt_dict_get buf", span)?;
            let key_ptr = spill_value_to_ptr(fl, fb, lowered_args[1].0, &k_ty);
            let v_layout = fl.type_layout(&v_ty);
            let (_, out_val_addr) =
                FuncLowering::alloc_temp_slot(fb, v_layout.size.max(8), v_layout.align.max(8));
            // Zero-init `out_val` so unused bytes in `None` are deterministic.
            let zero64 = fb.ins().iconst(types::I64, 0);
            fb.ins()
                .store(MemFlagsData::trusted(), zero64, out_val_addr, 0);

            let fref = fl.runtime_func_ref(fb, symbols::RT_DICT_GET)?;
            let call_inst = fb.ins().call(fref, &[buf_ptr, key_ptr, out_val_addr]);
            let found_i8 = fb.inst_results(call_inst)[0];
            write_optional_enum_dest(
                fl,
                fb,
                dest,
                dest_ty,
                dest_layout,
                found_i8,
                out_val_addr,
                &v_layout,
                span,
            )?;
            fb.ins().jump(ok_bb, &[]);
            Ok(true)
        }

        symbols::RT_DICT_REMOVE | "rt_dict_contains_key" if lowered_args.len() == 2 => {
            let k_ty = match &lowered_args[0].1 {
                MirType::Dict(k, _) => (**k).clone(),
                _ => lowered_args[1].1.clone(),
            };
            let buf_ptr = fl.expect_scalar(lowered_args[0].0, "dict key op buf", span)?;
            let key_ptr = spill_value_to_ptr(fl, fb, lowered_args[1].0, &k_ty);
            let fref = fl.runtime_func_ref(fb, name)?;
            let call_inst = fb.ins().call(fref, &[buf_ptr, key_ptr]);
            let results: Vec<Value> = fb.inst_results(call_inst).to_vec();
            write_direct_call_dest(fl, fb, dest, dest_layout, &results, None, span)?;
            fb.ins().jump(ok_bb, &[]);
            Ok(true)
        }

        symbols::RT_SET_INSERT if lowered_args.len() >= 2 => {
            let k_ty = match dest_ty {
                MirType::Set(k) => (**k).clone(),
                _ => match &lowered_args[0].1 {
                    MirType::Set(k) => (**k).clone(),
                    _ => lowered_args[1].1.clone(),
                },
            };
            let buf_ptr = fl.expect_scalar(lowered_args[0].0, "rt_set_insert buf", span)?;
            let key_ptr = spill_value_to_ptr(fl, fb, lowered_args[1].0, &k_ty);
            let ops_data_id =
                *fl.cg
                    .descriptors
                    .set_ops
                    .get(&k_ty)
                    .ok_or_else(|| CodegenError::InvalidMir {
                        function: fl.mir_fn.symbol.clone(),
                        message: format!("missing SetOps descriptor for {k_ty:?}"),
                        span,
                    })?;
            let ops_gv = fl
                .cg
                .object_module
                .declare_data_in_func(ops_data_id, fb.func);
            let ops_ptr = fb.ins().symbol_value(PTR_CLIF_TYPE, ops_gv);

            let fref = fl.runtime_func_ref(fb, symbols::RT_SET_INSERT)?;
            let call_inst = fb.ins().call(fref, &[buf_ptr, key_ptr, ops_ptr]);
            let results: Vec<Value> = fb.inst_results(call_inst).to_vec();
            write_direct_call_dest(fl, fb, dest, dest_layout, &results, None, span)?;
            fb.ins().jump(ok_bb, &[]);
            Ok(true)
        }

        symbols::RT_SET_CONTAINS | symbols::RT_SET_REMOVE if lowered_args.len() == 2 => {
            let k_ty = match &lowered_args[0].1 {
                MirType::Set(k) => (**k).clone(),
                _ => lowered_args[1].1.clone(),
            };
            let buf_ptr = fl.expect_scalar(lowered_args[0].0, "set key op buf", span)?;
            let key_ptr = spill_value_to_ptr(fl, fb, lowered_args[1].0, &k_ty);
            let fref = fl.runtime_func_ref(fb, name)?;
            let call_inst = fb.ins().call(fref, &[buf_ptr, key_ptr]);
            let results: Vec<Value> = fb.inst_results(call_inst).to_vec();
            write_direct_call_dest(fl, fb, dest, dest_layout, &results, None, span)?;
            fb.ins().jump(ok_bb, &[]);
            Ok(true)
        }

        symbols::RT_STRING_SLICE_UTF8 if lowered_args.len() == 3 => {
            let s_ptr = fl.expect_scalar(lowered_args[0].0, "rt_string_slice_utf8 str", span)?;
            let start = fl.expect_scalar(lowered_args[1].0, "rt_string_slice_utf8 start", span)?;
            let end = fl.expect_scalar(lowered_args[2].0, "rt_string_slice_utf8 end", span)?;
            let (_, out_handle_addr) = FuncLowering::alloc_temp_slot(fb, PTR_SIZE, PTR_ALIGN);
            let zero = fb.ins().iconst(PTR_CLIF_TYPE, 0);
            fb.ins()
                .store(MemFlagsData::trusted(), zero, out_handle_addr, 0);

            let fref = fl.runtime_func_ref(fb, symbols::RT_STRING_SLICE_UTF8)?;
            let call_inst = fb.ins().call(fref, &[s_ptr, start, end, out_handle_addr]);
            let ok_i8 = fb.inst_results(call_inst)[0];
            let str_layout = fl.type_layout(&MirType::String);
            write_optional_enum_dest(
                fl,
                fb,
                dest,
                dest_ty,
                dest_layout,
                ok_i8,
                out_handle_addr,
                &str_layout,
                span,
            )?;
            fb.ins().jump(ok_bb, &[]);
            Ok(true)
        }

        symbols::RT_STRING_FROM_UTF8_ARRAY if lowered_args.len() == 1 => {
            let bytes_ptr =
                fl.expect_scalar(lowered_args[0].0, "rt_string_from_utf8_array bytes", span)?;
            let (_, out_handle_addr) = FuncLowering::alloc_temp_slot(fb, PTR_SIZE, PTR_ALIGN);
            let zero = fb.ins().iconst(PTR_CLIF_TYPE, 0);
            fb.ins()
                .store(MemFlagsData::trusted(), zero, out_handle_addr, 0);

            let fref = fl.runtime_func_ref(fb, symbols::RT_STRING_FROM_UTF8_ARRAY)?;
            let call_inst = fb.ins().call(fref, &[bytes_ptr, out_handle_addr]);
            let ok_i8 = fb.inst_results(call_inst)[0];
            let str_layout = fl.type_layout(&MirType::String);
            write_optional_enum_dest(
                fl,
                fb,
                dest,
                dest_ty,
                dest_layout,
                ok_i8,
                out_handle_addr,
                &str_layout,
                span,
            )?;
            fb.ins().jump(ok_bb, &[]);
            Ok(true)
        }

        "rt_string_byte_offset_of" if lowered_args.len() == 2 => {
            let s_ptr = fl.expect_scalar(lowered_args[0].0, "byte_offset str", span)?;
            let needle_ptr = fl.expect_scalar(lowered_args[1].0, "byte_offset needle", span)?;
            let (_, out_off_addr) = FuncLowering::alloc_temp_slot(fb, 8, 8);
            let zero = fb.ins().iconst(types::I64, 0);
            fb.ins()
                .store(MemFlagsData::trusted(), zero, out_off_addr, 0);

            let fref = fl.runtime_func_ref(fb, "rt_string_byte_offset_of")?;
            let call_inst = fb.ins().call(fref, &[s_ptr, needle_ptr, out_off_addr]);
            let found_i8 = fb.inst_results(call_inst)[0];
            let i64_layout = fl.type_layout(&MirType::i64());
            write_optional_enum_dest(
                fl,
                fb,
                dest,
                dest_ty,
                dest_layout,
                found_i8,
                out_off_addr,
                &i64_layout,
                span,
            )?;
            fb.ins().jump(ok_bb, &[]);
            Ok(true)
        }

        symbols::RT_SCOPE_DRAIN if lowered_args.len() == 1 => {
            let scope_ptr = fl.expect_scalar(lowered_args[0].0, "rt_scope_drain scope", span)?;
            let (_, out_err_addr) = FuncLowering::alloc_temp_slot(fb, 8, 8);
            let zero = fb.ins().iconst(types::I64, 0);
            fb.ins()
                .store(MemFlagsData::trusted(), zero, out_err_addr, 0);
            let fref = fl.runtime_func_ref(fb, symbols::RT_SCOPE_DRAIN)?;
            let call_inst = fb.ins().call(fref, &[scope_ptr, out_err_addr]);
            let status = fb.inst_results(call_inst)[0];

            let free_ref = fl.runtime_func_ref(fb, "rt_free_raw")?;
            let bb_ok_branch = fb.create_block();
            let bb_err_branch = fb.create_block();
            let bb_cancel_branch = fb.create_block();

            let mut sw = Switch::new();
            sw.set_entry(u128::from(CallStatus::Ok.as_u8()), bb_ok_branch);
            sw.set_entry(u128::from(CallStatus::Err.as_u8()), bb_err_branch);
            sw.set_entry(u128::from(CallStatus::Cancel.as_u8()), bb_cancel_branch);
            sw.emit(fb, status, bb_ok_branch);

            // Ok branch: if dest is requested (err_box_ptr: i64), store 0.
            fb.switch_to_block(bb_ok_branch);
            if let Some(place) = dest
                && dest_layout.size > 0
            {
                fl.write_place(fb, place, LoweredValue::Scalar(zero), span)?;
            }
            fb.ins().jump(ok_bb, &[]);

            // Err branch: if dest is requested and err_bb is None, return err_box_ptr via dest
            // and jump to ok_bb (for MIR definite-init compatibility); otherwise free box & jump.
            fb.switch_to_block(bb_err_branch);
            let err_box_ptr =
                fb.ins()
                    .load(PTR_CLIF_TYPE, MemFlagsData::trusted(), out_err_addr, 0);
            if let Some(place) = dest
                && err_bb.is_none()
                && dest_layout.size > 0
            {
                fl.write_place(fb, place, LoweredValue::Scalar(err_box_ptr), span)?;
                fb.ins().jump(ok_bb, &[]);
            } else {
                let is_non_null = fb.ins().icmp_imm_s(IntCC::NotEqual, err_box_ptr, 0);
                let bb_free = fb.create_block();
                let bb_err_done = err_bb.unwrap_or(ok_bb);
                fb.ins().brif(is_non_null, bb_free, &[], bb_err_done, &[]);
                fb.switch_to_block(bb_free);
                let total_sz = fb
                    .ins()
                    .load(types::I64, MemFlagsData::trusted(), err_box_ptr, 0);
                fb.ins().call(free_ref, &[err_box_ptr, total_sz]);
                fb.ins().jump(bb_err_done, &[]);
            }

            // Cancel branch
            fb.switch_to_block(bb_cancel_branch);
            if let Some(cb) = cancel_bb {
                fb.ins().jump(cb, &[]);
            } else {
                if let Some(place) = dest
                    && dest_layout.size > 0
                {
                    fl.write_place(fb, place, LoweredValue::Scalar(zero), span)?;
                }
                fb.ins().jump(ok_bb, &[]);
            }
            Ok(true)
        }

        "rt_unpack_par_err" if lowered_args.len() == 1 => {
            let err_box_ptr = fl.expect_scalar(lowered_args[0].0, "rt_unpack_par_err box", span)?;
            if let Some(place) = dest
                && dest_layout.size > 0
            {
                let payload_addr = fb.ins().iadd_imm_s(err_box_ptr, 8);
                let val = match dest_layout.repr {
                    StorageRepr::ZeroSized => LoweredValue::ZeroSized,
                    StorageRepr::Scalar(clif_ty) => LoweredValue::Scalar(fb.ins().load(
                        clif_ty,
                        MemFlagsData::trusted(),
                        payload_addr,
                        0,
                    )),
                    StorageRepr::Memory { size, align } => LoweredValue::Addr {
                        addr: payload_addr,
                        size,
                        align,
                    },
                };
                fl.write_place(fb, place, val, span)?;
            }
            let total_sz = fb
                .ins()
                .load(types::I64, MemFlagsData::trusted(), err_box_ptr, 0);
            let free_ref = fl.runtime_func_ref(fb, "rt_free_raw")?;
            fb.ins().call(free_ref, &[err_box_ptr, total_sz]);
            fb.ins().jump(ok_bb, &[]);
            Ok(true)
        }

        symbols::RT_MUTEX_LOCK_MULTI | symbols::RT_MUTEX_UNLOCK_MULTI
            if lowered_args.len() == 2 =>
        {
            let buf_ptr = fl.expect_scalar(lowered_args[0].0, "mutex multi buf", span)?;
            let count = fl.expect_scalar(lowered_args[1].0, "mutex multi count", span)?;
            let data_ptr = if matches!(lowered_args[0].1, MirType::Array(_)) {
                let dref = fl.runtime_func_ref(fb, "rt_array_data_ptr")?;
                let dcall = fb.ins().call(dref, &[buf_ptr]);
                fb.inst_results(dcall)[0]
            } else {
                buf_ptr
            };
            let fref = fl.runtime_func_ref(fb, name)?;
            let call_inst = fb.ins().call(fref, &[data_ptr, count]);
            if name == symbols::RT_MUTEX_LOCK_MULTI && (err_bb.is_some() || cancel_bb.is_some()) {
                let status = fb.inst_results(call_inst)[0];
                dispatch_status_only(fb, status, ok_bb, err_bb, cancel_bb);
            } else {
                fb.ins().jump(ok_bb, &[]);
            }
            Ok(true)
        }

        symbols::RT_SCOPE_SIGNAL_ERR if lowered_args.len() == 2 => {
            let scope_ptr =
                fl.expect_scalar(lowered_args[0].0, "rt_scope_signal_err scope", span)?;
            let child_id = fb.ins().iconst(types::I64, 0);
            let (err_val, err_ty) = lowered_args[1].clone();
            let err_layout = fl.type_layout(&err_ty);
            let box_total_size = align_up(8 + err_layout.size, 16);
            let alloc_ref = fl.runtime_func_ref(fb, "rt_alloc_raw")?;
            let box_sz_v = fb.ins().iconst(types::I64, box_total_size as i64);
            let alloc_call = fb.ins().call(alloc_ref, &[box_sz_v]);
            let err_box_ptr = fb.inst_results(alloc_call)[0];
            fb.ins()
                .store(MemFlagsData::trusted(), box_sz_v, err_box_ptr, 0);

            if err_layout.size > 0 {
                let payload_addr = fb.ins().iadd_imm_s(err_box_ptr, 8);
                match err_val {
                    LoweredValue::ZeroSized => {}
                    LoweredValue::Scalar(v) => {
                        fb.ins().store(MemFlagsData::trusted(), v, payload_addr, 0);
                    }
                    LoweredValue::Addr { addr, .. } => {
                        emit_memcpy(fb, payload_addr, addr, err_layout.size, err_layout.align);
                    }
                }
                if err_ty.needs_arc(fl.cg.mir) {
                    let make_shared_ref = fl.runtime_func_ref(fb, symbols::RT_MAKE_SHARED)?;
                    crate::descriptors::emit_walk_arc_value(
                        fb,
                        fl.cg.mir,
                        &mut fl.cg.layouts,
                        payload_addr,
                        &err_ty,
                        &mut |fb, handle_val, _is_cyclic| {
                            fb.ins().call(make_shared_ref, &[handle_val]);
                        },
                    );
                }
            }

            let fref = fl.runtime_func_ref(fb, symbols::RT_SCOPE_SIGNAL_ERR)?;
            fb.ins().call(fref, &[scope_ptr, child_id, err_box_ptr]);
            fb.ins().jump(ok_bb, &[]);
            Ok(true)
        }

        // `scope.spawn { ... }` — 2 args `(scope, Closure)`
        symbols::RT_SCOPE_SPAWN
            if lowered_args.len() == 2 && matches!(lowered_args[1].1, MirType::Closure { .. }) =>
        {
            let scope_ptr = fl.expect_scalar(lowered_args[0].0, "scope.spawn scope", span)?;
            let cl_addr = match lowered_args[1].0 {
                LoweredValue::Addr { addr, .. } => addr,
                _ => {
                    return Err(CodegenError::InvalidMir {
                        function: fl.mir_fn.symbol.clone(),
                        message: "scope.spawn closure must be addressable 2-word pair".to_owned(),
                        span,
                    });
                }
            };
            let fn_ptr = fb
                .ins()
                .load(PTR_CLIF_TYPE, MemFlagsData::trusted(), cl_addr, 0);
            let env_ptr = fb.ins().load(
                PTR_CLIF_TYPE,
                MemFlagsData::trusted(),
                cl_addr,
                PTR_SIZE as i32,
            );
            let make_shared_ref = fl.runtime_func_ref(fb, symbols::RT_MAKE_SHARED)?;
            fb.ins().call(make_shared_ref, &[env_ptr]);
            // Ownership (`+1`) of `env_ptr` is transferred directly by ARC elaboration
            // (`callee_consumes_arg(RT_SCOPE_SPAWN, 1) == true`).
            let fref = fl.runtime_func_ref(fb, "rt_scope_spawn_closure_void")?;
            let call_inst = fb.ins().call(fref, &[scope_ptr, fn_ptr, env_ptr]);
            let results: Vec<Value> = fb.inst_results(call_inst).to_vec();
            write_direct_call_dest(fl, fb, dest, dest_layout, &results, None, span)?;
            fb.ins().jump(ok_bb, &[]);
            Ok(true)
        }

        // `par let x = f(args...)` — `(scope, FnPtr(thunk_fid), args...)`
        symbols::RT_SCOPE_SPAWN
            if mir_args.len() >= 2 && matches!(mir_args[1], Operand::Const(MirConst::FnPtr(_))) =>
        {
            let Operand::Const(MirConst::FnPtr(thunk_fid)) = mir_args[1] else {
                return Err(CodegenError::InvalidMir {
                    function: fl.mir_fn.symbol.clone(),
                    message: "par_let spawn thunk argument must be a FnPtr constant".to_owned(),
                    span,
                });
            };
            let entry_info = ensure_par_thunk_entry(fl.cg, thunk_fid)?;
            let scope_ptr = fl.expect_scalar(lowered_args[0].0, "par_let spawn scope", span)?;

            let alloc_ref = fl.runtime_func_ref(fb, "rt_alloc_raw")?;
            let ctx_sz_val = fb.ins().iconst(types::I64, entry_info.ctx_size as i64);
            let ctx_call = fb.ins().call(alloc_ref, &[ctx_sz_val]);
            let ctx_ptr = fb.inst_results(ctx_call)[0];

            let out_sz_val = fb.ins().iconst(types::I64, entry_info.outcome_size as i64);
            let out_call = fb.ins().call(alloc_ref, &[out_sz_val]);
            let outcome_ptr = fb.inst_results(out_call)[0];
            // Record `outcome_size` at `OUTCOME_PAYLOAD_SIZE_OFFSET` so `rt_task_join`
            // knows the exact allocation size when calling `rt_free_raw`.
            fb.ins().store(
                MemFlagsData::trusted(),
                out_sz_val,
                outcome_ptr,
                OUTCOME_PAYLOAD_SIZE_OFFSET as i32,
            );
            fb.ins()
                .store(MemFlagsData::trusted(), outcome_ptr, ctx_ptr, 0);

            for (i, (off, layout)) in entry_info.arg_offsets.iter().enumerate() {
                if let Some((arg_val, _)) = lowered_args.get(2 + i) {
                    let dst = fb.ins().iadd_imm_s(ctx_ptr, *off as i64);
                    match *arg_val {
                        LoweredValue::ZeroSized => {}
                        LoweredValue::Scalar(v) => {
                            fb.ins().store(MemFlagsData::trusted(), v, dst, 0);
                        }
                        LoweredValue::Addr { addr, .. } => {
                            emit_memcpy(fb, dst, addr, layout.size, layout.align);
                        }
                    }
                }
            }

            let entry_fref = fl.func_ref(fb, entry_info.entry_clif_id);
            let entry_addr = fb.ins().func_addr(PTR_CLIF_TYPE, entry_fref);
            let null_drop = fb.ins().iconst(PTR_CLIF_TYPE, 0);
            let propagates_err = fb.ins().iconst(
                types::I8,
                i64::from(u8::from(
                    fl.cg.mir.functions[thunk_fid.index()].error_ty.is_some(),
                )),
            );

            // Consult the ambient `tasks.Pool` so `par let` runs inline when saturated
            // (preventing deadlock at `limit: 1` and respecting the pool's quota).
            let (_, tok_slot) = FuncLowering::alloc_temp_slot(fb, PTR_SIZE, PTR_ALIGN);
            let zero_ptr = fb.ins().iconst(PTR_CLIF_TYPE, 0);
            fb.ins()
                .store(MemFlagsData::trusted(), zero_ptr, tok_slot, 0);
            let should_ref = fl.runtime_func_ref(fb, symbols::RT_POOL_SHOULD_SPAWN_SIBLING)?;
            let should_call = fb.ins().call(should_ref, &[tok_slot]);
            let should_i8 = fb.inst_results(should_call)[0];
            let tok_ptr = fb
                .ins()
                .load(PTR_CLIF_TYPE, MemFlagsData::trusted(), tok_slot, 0);
            fb.ins()
                .store(MemFlagsData::trusted(), tok_ptr, ctx_ptr, PTR_SIZE as i32);

            let bb_spawn = fb.create_block();
            let bb_inline = fb.create_block();
            let bb_done = fb.create_block();
            fb.append_block_param(bb_done, PTR_CLIF_TYPE);
            let is_spawn = fb.ins().icmp_imm_s(IntCC::NotEqual, should_i8, 0);
            fb.ins().brif(is_spawn, bb_spawn, &[], bb_inline, &[]);

            fb.switch_to_block(bb_spawn);
            let spawn_ref = fl.runtime_func_ref(fb, "rt_par_spawn_raw")?;
            let call_inst = fb.ins().call(
                spawn_ref,
                &[scope_ptr, entry_addr, ctx_ptr, null_drop, propagates_err],
            );
            let spawned_ptr = fb.inst_results(call_inst)[0];
            let is_rejected = fb.ins().icmp_imm_s(IntCC::Equal, spawned_ptr, 0);
            let has_tok = fb.ins().icmp_imm_s(IntCC::NotEqual, tok_ptr, 0);
            let need_rel = fb.ins().band(is_rejected, has_tok);
            let bb_rel_tok = fb.create_block();
            fb.ins().brif(
                need_rel,
                bb_rel_tok,
                &[],
                bb_done,
                &[cranelift_codegen::ir::BlockArg::Value(spawned_ptr)],
            );
            fb.switch_to_block(bb_rel_tok);
            let rel_ref = fl.runtime_func_ref(fb, symbols::RT_POOL_RELEASE_SIBLING)?;
            fb.ins().call(rel_ref, &[tok_ptr]);
            let dec_ref = fl.runtime_func_ref(fb, symbols::RT_RC_DEC_ACYCLIC)?;
            fb.ins().call(dec_ref, &[tok_ptr]);
            fb.ins().jump(
                bb_done,
                &[cranelift_codegen::ir::BlockArg::Value(spawned_ptr)],
            );

            fb.switch_to_block(bb_inline);
            let (_, inline_out_word) = FuncLowering::alloc_temp_slot(fb, PTR_SIZE, PTR_ALIGN);
            let zero_id = fb.ins().iconst(types::I64, 0);
            let inline_call = fb
                .ins()
                .call(entry_fref, &[ctx_ptr, scope_ptr, zero_id, inline_out_word]);
            let inline_st = fb.inst_results(inline_call)[0];
            let inline_out_ptr =
                fb.ins()
                    .load(PTR_CLIF_TYPE, MemFlagsData::trusted(), inline_out_word, 0);
            let sixteen = fb.ins().iconst(types::I64, 16);
            let ibox_call = fb.ins().call(alloc_ref, &[sixteen]);
            let ibox_ptr = fb.inst_results(ibox_call)[0];
            fb.ins()
                .store(MemFlagsData::trusted(), inline_out_ptr, ibox_ptr, 0);
            fb.ins()
                .store(MemFlagsData::trusted(), inline_st, ibox_ptr, 8);
            let tagged_ptr = fb.ins().bor_imm_u(ibox_ptr, 1);
            fb.ins().jump(
                bb_done,
                &[cranelift_codegen::ir::BlockArg::Value(tagged_ptr)],
            );

            fb.switch_to_block(bb_done);
            let final_task = fb.block_params(bb_done)[0];
            write_direct_call_dest(fl, fb, dest, dest_layout, &[final_task], None, span)?;
            fb.ins().jump(ok_bb, &[]);
            Ok(true)
        }

        // `par let` lazy join — 1 arg `(par_task)` -> `value`
        symbols::RT_TASK_JOIN if lowered_args.len() == 1 => {
            let par_task = fl.expect_scalar(lowered_args[0].0, "rt_task_join handle", span)?;
            let free_ref = fl.runtime_func_ref(fb, "rt_free_raw")?;
            let (_, out_word_addr) = FuncLowering::alloc_temp_slot(fb, PTR_SIZE, PTR_ALIGN);
            let zero = fb.ins().iconst(PTR_CLIF_TYPE, 0);
            fb.ins()
                .store(MemFlagsData::trusted(), zero, out_word_addr, 0);

            let tag_bit = fb.ins().band_imm_u(par_task, 1);
            let is_inline = fb.ins().icmp_imm_s(IntCC::NotEqual, tag_bit, 0);
            let bb_inline_join = fb.create_block();
            let bb_spawn_join = fb.create_block();
            let bb_dispatch = fb.create_block();
            fb.append_block_param(bb_dispatch, types::I8);
            fb.append_block_param(bb_dispatch, PTR_CLIF_TYPE);
            fb.ins()
                .brif(is_inline, bb_inline_join, &[], bb_spawn_join, &[]);

            fb.switch_to_block(bb_inline_join);
            let ibox_ptr = fb.ins().band_imm_s(par_task, !1_i64);
            let in_out = fb
                .ins()
                .load(PTR_CLIF_TYPE, MemFlagsData::trusted(), ibox_ptr, 0);
            let in_st = fb
                .ins()
                .load(types::I8, MemFlagsData::trusted(), ibox_ptr, 8);
            let sixteen = fb.ins().iconst(types::I64, 16);
            fb.ins().call(free_ref, &[ibox_ptr, sixteen]);
            fb.ins().jump(
                bb_dispatch,
                &[
                    cranelift_codegen::ir::BlockArg::Value(in_st),
                    cranelift_codegen::ir::BlockArg::Value(in_out),
                ],
            );

            fb.switch_to_block(bb_spawn_join);
            let join_ref = fl.runtime_func_ref(fb, "rt_par_join_raw")?;
            let call_inst = fb.ins().call(join_ref, &[par_task, out_word_addr]);
            let sp_st = fb.inst_results(call_inst)[0];
            let sp_out = fb
                .ins()
                .load(PTR_CLIF_TYPE, MemFlagsData::trusted(), out_word_addr, 0);
            fb.ins().jump(
                bb_dispatch,
                &[
                    cranelift_codegen::ir::BlockArg::Value(sp_st),
                    cranelift_codegen::ir::BlockArg::Value(sp_out),
                ],
            );

            fb.switch_to_block(bb_dispatch);
            let status = fb.block_params(bb_dispatch)[0];
            let outcome_ptr = fb.block_params(bb_dispatch)[1];

            let bb_ok_copy = fb.create_block();
            let bb_err_copy = fb.create_block();
            let bb_cancel_copy = fb.create_block();
            let bb_trap = fb.create_block();

            let mut sw = Switch::new();
            sw.set_entry(u128::from(CallStatus::Ok.as_u8()), bb_ok_copy);
            sw.set_entry(u128::from(CallStatus::Err.as_u8()), bb_err_copy);
            sw.set_entry(u128::from(CallStatus::Cancel.as_u8()), bb_cancel_copy);
            sw.emit(fb, status, bb_trap);

            // Ok branch: copy return value from `outcome_ptr + OUTCOME_HEADER_SIZE`, then free.
            fb.switch_to_block(bb_ok_copy);
            if let Some(place) = dest
                && dest_layout.size > 0
            {
                let payload_addr = fb.ins().iadd_imm_s(outcome_ptr, OUTCOME_HEADER_SIZE as i64);
                let val = match dest_layout.repr {
                    StorageRepr::ZeroSized => LoweredValue::ZeroSized,
                    StorageRepr::Scalar(clif_ty) => LoweredValue::Scalar(fb.ins().load(
                        clif_ty,
                        MemFlagsData::trusted(),
                        payload_addr,
                        0,
                    )),
                    StorageRepr::Memory { size, align } => LoweredValue::Addr {
                        addr: payload_addr,
                        size,
                        align,
                    },
                };
                fl.write_place(fb, place, val, span)?;
            }
            let total_sz_ok = fb.ins().load(
                types::I64,
                MemFlagsData::trusted(),
                outcome_ptr,
                OUTCOME_PAYLOAD_SIZE_OFFSET as i32,
            );
            fb.ins().call(free_ref, &[outcome_ptr, total_sz_ok]);
            fb.ins().jump(ok_bb, &[]);

            // Err branch: forward error payload if caller has an error outcome slot, then free.
            fb.switch_to_block(bb_err_copy);
            if let Some(eb) = err_bb {
                if fl.abi.err_size > 0
                    && let Some(caller_out) = fl.outcome_ptr
                {
                    let src = fb.ins().iadd_imm_s(outcome_ptr, OUTCOME_HEADER_SIZE as i64);
                    let dst = fb.ins().iadd_imm_s(caller_out, OUTCOME_HEADER_SIZE as i64);
                    emit_memcpy(fb, dst, src, fl.abi.err_size, 8);
                }
                let is_non_null = fb.ins().icmp_imm_s(IntCC::NotEqual, outcome_ptr, 0);
                let bb_free_e = fb.create_block();
                fb.ins().brif(is_non_null, bb_free_e, &[], eb, &[]);
                fb.switch_to_block(bb_free_e);
                let total_sz_e = fb.ins().load(
                    types::I64,
                    MemFlagsData::trusted(),
                    outcome_ptr,
                    OUTCOME_PAYLOAD_SIZE_OFFSET as i32,
                );
                fb.ins().call(free_ref, &[outcome_ptr, total_sz_e]);
                fb.ins().jump(eb, &[]);
            } else {
                fb.ins().trap(TRAP_INVALID_CALL_STATUS);
            }

            // Cancel branch
            fb.switch_to_block(bb_cancel_copy);
            if let Some(cb) = cancel_bb {
                fb.ins().jump(cb, &[]);
            } else {
                fb.ins().trap(TRAP_INVALID_CALL_STATUS);
            }

            fb.switch_to_block(bb_trap);
            fb.ins().trap(TRAP_INVALID_CALL_STATUS);
            Ok(true)
        }

        // `tasks.withTimeout(milliseconds: ms) { body }` — 2 args `(ms: i64, Closure)`
        symbols::RT_SCOPE_WITH_TIMEOUT
            if lowered_args.len() == 2 && matches!(lowered_args[1].1, MirType::Closure { .. }) =>
        {
            let ms_val = fl.expect_scalar(lowered_args[0].0, "withTimeout ms", span)?;
            let MirType::Closure {
                ret: inner_ret_ty, ..
            } = &lowered_args[1].1
            else {
                return Err(CodegenError::InvalidMir {
                    function: fl.mir_fn.symbol.clone(),
                    message: "withTimeout second argument must be a closure".to_owned(),
                    span,
                });
            };
            let cl_addr = match lowered_args[1].0 {
                LoweredValue::Addr { addr, .. } => addr,
                _ => {
                    return Err(CodegenError::InvalidMir {
                        function: fl.mir_fn.symbol.clone(),
                        message: "withTimeout closure must be addressable".to_owned(),
                        span,
                    });
                }
            };
            let fn_ptr = fb
                .ins()
                .load(PTR_CLIF_TYPE, MemFlagsData::trusted(), cl_addr, 0);
            let env_ptr = fb.ins().load(
                PTR_CLIF_TYPE,
                MemFlagsData::trusted(),
                cl_addr,
                PTR_SIZE as i32,
            );
            let rc_inc_ref = fl.runtime_func_ref(fb, symbols::RT_RC_INC)?;
            fb.ins().call(rc_inc_ref, &[env_ptr]);

            let inner_layout = fl.type_layout(inner_ret_ty);
            let outcome_total = align_up(OUTCOME_HEADER_SIZE + inner_layout.size.max(8), 16);
            let (_, outcome_addr) = FuncLowering::alloc_temp_slot(fb, outcome_total, 16);
            let zero64 = fb.ins().iconst(types::I64, 0);
            fb.ins()
                .store(MemFlagsData::trusted(), zero64, outcome_addr, 0);
            fb.ins()
                .store(MemFlagsData::trusted(), zero64, outcome_addr, 8);
            let (_, expired_addr) = FuncLowering::alloc_temp_slot(fb, 8, 8);
            fb.ins()
                .store(MemFlagsData::trusted(), zero64, expired_addr, 0);

            let fref = fl.runtime_func_ref(fb, "rt_timeout_call_three_exit")?;
            fb.ins()
                .call(fref, &[ms_val, fn_ptr, env_ptr, outcome_addr, expired_addr]);

            if let Some(place) = dest
                && let MirType::Enum(out_res_eid) = *dest_ty
            {
                let out_el = fl.cg.layouts.enum_layout(fl.cg.mir, out_res_eid).clone();
                let (_, tmp_dest) = FuncLowering::alloc_temp_slot(
                    fb,
                    dest_layout.size.max(8),
                    dest_layout.align.max(8),
                );
                let te_ty = out_el
                    .variant_by_tag(1)
                    .and_then(|v| v.fields.first())
                    .map(|f| f.ty.clone());
                let te_el = match te_ty {
                    Some(MirType::Enum(eid)) => {
                        Some(fl.cg.layouts.enum_layout(fl.cg.mir, eid).clone())
                    }
                    _ => None,
                };
                let expired_tag = te_el
                    .as_ref()
                    .and_then(|el| el.variants.iter().find(|v| v.fields.is_empty()))
                    .map_or(0, |v| v.tag);
                let op_tag = te_el
                    .as_ref()
                    .and_then(|el| el.variants.iter().find(|v| !v.fields.is_empty()))
                    .map_or(1, |v| v.tag);

                let expired_u8 = fb
                    .ins()
                    .load(types::I8, MemFlagsData::trusted(), expired_addr, 0);
                let is_expired = fb.ins().icmp_imm_s(IntCC::NotEqual, expired_u8, 0);
                let bb_exp = fb.create_block();
                let bb_done = fb.create_block();
                let bb_write = fb.create_block();
                fb.ins().brif(is_expired, bb_exp, &[], bb_done, &[]);

                // Expired: write `.err(.expired)`.
                fb.switch_to_block(bb_exp);
                let err_tag_c = fb.ins().iconst(types::I32, 1);
                fb.ins().store(
                    MemFlagsData::trusted(),
                    err_tag_c,
                    tmp_dest,
                    out_el.tag_offset as i32,
                );
                if let Some(tel) = &te_el {
                    let te_dst = fb.ins().iadd_imm_s(tmp_dest, out_el.payload_offset as i64);
                    let exp_c = fb.ins().iconst(types::I32, expired_tag as i64);
                    fb.ins().store(
                        MemFlagsData::trusted(),
                        exp_c,
                        te_dst,
                        tel.tag_offset as i32,
                    );
                }
                fb.ins().jump(bb_write, &[]);

                // Completed: unwrap `Result<T, E>` at `outcome_addr + OUTCOME_HEADER_SIZE`.
                fb.switch_to_block(bb_done);
                let inner_res_addr = fb
                    .ins()
                    .iadd_imm_s(outcome_addr, OUTCOME_HEADER_SIZE as i64);
                if let MirType::Enum(in_eid) = inner_ret_ty.as_ref() {
                    let in_el = fl.cg.layouts.enum_layout(fl.cg.mir, *in_eid).clone();
                    let in_tag = fb.ins().load(
                        types::I32,
                        MemFlagsData::trusted(),
                        inner_res_addr,
                        in_el.tag_offset as i32,
                    );
                    let is_ok = fb.ins().icmp_imm_s(IntCC::Equal, in_tag, 0);
                    let bb_inner_ok = fb.create_block();
                    let bb_inner_err = fb.create_block();
                    fb.ins().brif(is_ok, bb_inner_ok, &[], bb_inner_err, &[]);

                    fb.switch_to_block(bb_inner_ok);
                    let ok_tag_c = fb.ins().iconst(types::I32, 0);
                    fb.ins().store(
                        MemFlagsData::trusted(),
                        ok_tag_c,
                        tmp_dest,
                        out_el.tag_offset as i32,
                    );
                    if let Some(ok_f) = in_el.variant_by_tag(0).and_then(|v| v.fields.first())
                        && ok_f.size > 0
                    {
                        let src = fb
                            .ins()
                            .iadd_imm_s(inner_res_addr, in_el.payload_offset as i64);
                        let dst = fb.ins().iadd_imm_s(tmp_dest, out_el.payload_offset as i64);
                        emit_memcpy(fb, dst, src, ok_f.size, ok_f.align);
                    }
                    fb.ins().jump(bb_write, &[]);

                    fb.switch_to_block(bb_inner_err);
                    let err_tag_c2 = fb.ins().iconst(types::I32, 1);
                    fb.ins().store(
                        MemFlagsData::trusted(),
                        err_tag_c2,
                        tmp_dest,
                        out_el.tag_offset as i32,
                    );
                    if let Some(tel) = &te_el {
                        let te_dst = fb.ins().iadd_imm_s(tmp_dest, out_el.payload_offset as i64);
                        let op_c = fb.ins().iconst(types::I32, op_tag as i64);
                        fb.ins().store(
                            MemFlagsData::trusted(),
                            op_c,
                            te_dst,
                            tel.tag_offset as i32,
                        );
                        if let Some(err_f) = in_el.variant_by_tag(1).and_then(|v| v.fields.first())
                            && err_f.size > 0
                        {
                            let src = fb
                                .ins()
                                .iadd_imm_s(inner_res_addr, in_el.payload_offset as i64);
                            let dst = fb.ins().iadd_imm_s(te_dst, tel.payload_offset as i64);
                            emit_memcpy(fb, dst, src, err_f.size, err_f.align);
                        }
                    }
                    fb.ins().jump(bb_write, &[]);
                } else {
                    fb.ins().jump(bb_write, &[]);
                }

                fb.switch_to_block(bb_write);
                fl.write_place(
                    fb,
                    place,
                    LoweredValue::Addr {
                        addr: tmp_dest,
                        size: dest_layout.size,
                        align: dest_layout.align,
                    },
                    span,
                )?;
            }
            fb.ins().jump(ok_bb, &[]);
            Ok(true)
        }

        // `scope.serve(svc, factory)` — 3 args `(scope, svc, Closure)`
        symbols::RT_SERVICE_SERVE
            if lowered_args.len() == 3 && matches!(lowered_args[2].1, MirType::Closure { .. }) =>
        {
            let scope_ptr = fl.expect_scalar(lowered_args[0].0, "service.serve scope", span)?;
            let svc_ptr = fl.expect_scalar(lowered_args[1].0, "service.serve svc", span)?;
            let MirType::Closure {
                ret: fac_ret_ty, ..
            } = &lowered_args[2].1
            else {
                return Err(CodegenError::InvalidMir {
                    function: fl.mir_fn.symbol.clone(),
                    message: "scope.serve third argument must be a factory closure".to_owned(),
                    span,
                });
            };
            let cl_addr = match lowered_args[2].0 {
                LoweredValue::Addr { addr, .. } => addr,
                _ => {
                    return Err(CodegenError::InvalidMir {
                        function: fl.mir_fn.symbol.clone(),
                        message: "scope.serve factory closure must be addressable".to_owned(),
                        span,
                    });
                }
            };
            let fn_ptr = fb
                .ins()
                .load(PTR_CLIF_TYPE, MemFlagsData::trusted(), cl_addr, 0);
            let env_ptr = fb.ins().load(
                PTR_CLIF_TYPE,
                MemFlagsData::trusted(),
                cl_addr,
                PTR_SIZE as i32,
            );
            let make_shared_ref = fl.runtime_func_ref(fb, symbols::RT_MAKE_SHARED)?;
            fb.ins().call(make_shared_ref, &[env_ptr]);
            let rc_inc_ref = fl.runtime_func_ref(fb, symbols::RT_RC_INC)?;
            fb.ins().call(rc_inc_ref, &[env_ptr]);

            let fac_res_layout = fl.type_layout(fac_ret_ty);
            let (payload_off, state_is_arc, err_size) =
                if let MirType::Enum(res_eid) = fac_ret_ty.as_ref() {
                    let el = fl.cg.layouts.enum_layout(fl.cg.mir, *res_eid).clone();
                    let s_arc = el
                        .variant_by_tag(0)
                        .and_then(|v| v.fields.first())
                        .is_some_and(|f| f.ty.needs_arc(fl.cg.mir));
                    let e_sz = el
                        .variant_by_tag(1)
                        .and_then(|v| v.fields.first())
                        .map_or(0, |f| f.size);
                    (el.payload_offset, u8::from(s_arc), e_sz)
                } else {
                    (8usize, 0u8, 0usize)
                };

            let (_, err_kind_addr) = FuncLowering::alloc_temp_slot(fb, 8, 8);
            let zero64 = fb.ins().iconst(types::I64, 0);
            fb.ins()
                .store(MemFlagsData::trusted(), zero64, err_kind_addr, 0);
            let (_, err_buf_addr) = FuncLowering::alloc_temp_slot(fb, err_size.max(8), 8);
            fb.ins()
                .store(MemFlagsData::trusted(), zero64, err_buf_addr, 0);

            let res_sz_v = fb.ins().iconst(types::I64, fac_res_layout.size as i64);
            let off_v = fb.ins().iconst(types::I64, payload_off as i64);
            let arc_v = fb.ins().iconst(types::I8, i64::from(state_is_arc));
            let err_sz_v = fb.ins().iconst(types::I64, err_size as i64);

            let fref = fl.runtime_func_ref(fb, "rt_service_serve_closure")?;
            let call_inst = fb.ins().call(
                fref,
                &[
                    svc_ptr,
                    scope_ptr,
                    fn_ptr,
                    env_ptr,
                    res_sz_v,
                    off_v,
                    arc_v,
                    err_kind_addr,
                    err_buf_addr,
                    err_sz_v,
                ],
            );
            let status = fb.inst_results(call_inst)[0];

            if let Some(place) = dest
                && let MirType::Enum(out_eid) = *dest_ty
            {
                let out_el = fl.cg.layouts.enum_layout(fl.cg.mir, out_eid).clone();
                let (_, tmp_dest) = FuncLowering::alloc_temp_slot(
                    fb,
                    dest_layout.size.max(8),
                    dest_layout.align.max(8),
                );
                let is_ok =
                    fb.ins()
                        .icmp_imm_s(IntCC::Equal, status, CallStatus::Ok.as_u8() as i64);
                let zero_tag = fb.ins().iconst(types::I32, 0);
                let one_tag = fb.ins().iconst(types::I32, 1);
                let res_tag = fb.ins().select(is_ok, zero_tag, one_tag);
                fb.ins().store(
                    MemFlagsData::trusted(),
                    res_tag,
                    tmp_dest,
                    out_el.tag_offset as i32,
                );
                if dest_layout.size > out_el.payload_offset {
                    let payload_dst = fb.ins().iadd_imm_s(tmp_dest, out_el.payload_offset as i64);
                    let ek = fb
                        .ins()
                        .load(types::I8, MemFlagsData::trusted(), err_kind_addr, 0);
                    let ek_i32 = fb.ins().uextend(types::I32, ek);
                    fb.ins()
                        .store(MemFlagsData::trusted(), ek_i32, payload_dst, 0);
                }
                fl.write_place(
                    fb,
                    place,
                    LoweredValue::Addr {
                        addr: tmp_dest,
                        size: dest_layout.size,
                        align: dest_layout.align,
                    },
                    span,
                )?;
            }
            fb.ins().jump(ok_bb, &[]);
            Ok(true)
        }

        // `svc.call { state in ... }` — 2 args `(svc, Closure)`
        symbols::RT_SERVICE_CALL
            if lowered_args.len() == 2 && matches!(lowered_args[1].1, MirType::Closure { .. }) =>
        {
            let svc_ptr = fl.expect_scalar(lowered_args[0].0, "service.call svc", span)?;
            let MirType::Closure {
                params: cb_params,
                ret: reply_ty,
            } = &lowered_args[1].1
            else {
                return Err(CodegenError::InvalidMir {
                    function: fl.mir_fn.symbol.clone(),
                    message: "service.call second argument must be a closure".to_owned(),
                    span,
                });
            };
            let cl_addr = match lowered_args[1].0 {
                LoweredValue::Addr { addr, .. } => addr,
                _ => {
                    return Err(CodegenError::InvalidMir {
                        function: fl.mir_fn.symbol.clone(),
                        message: "service.call closure must be addressable".to_owned(),
                        span,
                    });
                }
            };
            let fn_ptr = fb
                .ins()
                .load(PTR_CLIF_TYPE, MemFlagsData::trusted(), cl_addr, 0);
            let env_ptr = fb.ins().load(
                PTR_CLIF_TYPE,
                MemFlagsData::trusted(),
                cl_addr,
                PTR_SIZE as i32,
            );
            let make_shared_ref = fl.runtime_func_ref(fb, symbols::RT_MAKE_SHARED)?;
            fb.ins().call(make_shared_ref, &[env_ptr]);
            // Ownership (`+1`) of `env_ptr` is transferred directly by ARC elaboration
            // (`callee_consumes_arg(RT_SERVICE_CALL, 1) == true`).

            let state_is_arc = cb_params.first().is_some_and(|t| t.needs_arc(fl.cg.mir));
            let reply_is_arc_handle = matches!(
                reply_ty.as_ref(),
                MirType::String
                    | MirType::Array(_)
                    | MirType::Dict(_, _)
                    | MirType::Set(_)
                    | MirType::Stream(_)
                    | MirType::Class(_)
                    | MirType::OpaqueHandle(_)
            );
            let reply_layout = fl.type_layout(reply_ty);
            let (_, reply_buf) = FuncLowering::alloc_temp_slot(
                fb,
                reply_layout.size.max(8),
                reply_layout.align.max(8),
            );
            let zero64 = fb.ins().iconst(types::I64, 0);
            fb.ins()
                .store(MemFlagsData::trusted(), zero64, reply_buf, 0);
            let (_, err_kind_addr) = FuncLowering::alloc_temp_slot(fb, 8, 8);
            fb.ins()
                .store(MemFlagsData::trusted(), zero64, err_kind_addr, 0);

            let flags = u8::from(state_is_arc) | (u8::from(reply_is_arc_handle) << 1);
            let arc_v = fb.ins().iconst(types::I8, i64::from(flags));
            let reply_sz_v = fb.ins().iconst(types::I64, reply_layout.size as i64);

            let fref = fl.runtime_func_ref(fb, "rt_service_call_closure")?;
            let call_inst = fb.ins().call(
                fref,
                &[
                    svc_ptr,
                    fn_ptr,
                    env_ptr,
                    arc_v,
                    reply_buf,
                    reply_sz_v,
                    err_kind_addr,
                ],
            );
            let status = fb.inst_results(call_inst)[0];

            if let Some(place) = dest
                && let MirType::Enum(out_eid) = *dest_ty
            {
                let out_el = fl.cg.layouts.enum_layout(fl.cg.mir, out_eid).clone();
                let (_, tmp_dest) = FuncLowering::alloc_temp_slot(
                    fb,
                    dest_layout.size.max(8),
                    dest_layout.align.max(8),
                );
                let is_ok =
                    fb.ins()
                        .icmp_imm_s(IntCC::Equal, status, CallStatus::Ok.as_u8() as i64);
                let bb_res_ok = fb.create_block();
                let bb_res_err = fb.create_block();
                let bb_write = fb.create_block();
                fb.ins().brif(is_ok, bb_res_ok, &[], bb_res_err, &[]);

                fb.switch_to_block(bb_res_ok);
                let ok_tag = fb.ins().iconst(types::I32, 0);
                fb.ins().store(
                    MemFlagsData::trusted(),
                    ok_tag,
                    tmp_dest,
                    out_el.tag_offset as i32,
                );
                if reply_layout.size > 0 {
                    let dst = fb.ins().iadd_imm_s(tmp_dest, out_el.payload_offset as i64);
                    emit_memcpy(fb, dst, reply_buf, reply_layout.size, reply_layout.align);
                }
                fb.ins().jump(bb_write, &[]);

                fb.switch_to_block(bb_res_err);
                let err_tag = fb.ins().iconst(types::I32, 1);
                fb.ins().store(
                    MemFlagsData::trusted(),
                    err_tag,
                    tmp_dest,
                    out_el.tag_offset as i32,
                );
                let ek = fb
                    .ins()
                    .load(types::I8, MemFlagsData::trusted(), err_kind_addr, 0);
                let ek_sub = fb.ins().iadd_imm_s(ek, -1);
                let ek_i32 = fb.ins().uextend(types::I32, ek_sub);
                let err_dst = fb.ins().iadd_imm_s(tmp_dest, out_el.payload_offset as i64);
                fb.ins().store(MemFlagsData::trusted(), ek_i32, err_dst, 0);
                fb.ins().jump(bb_write, &[]);

                fb.switch_to_block(bb_write);
                fl.write_place(
                    fb,
                    place,
                    LoweredValue::Addr {
                        addr: tmp_dest,
                        size: dest_layout.size,
                        align: dest_layout.align,
                    },
                    span,
                )?;
            }
            fb.ins().jump(ok_bb, &[]);
            Ok(true)
        }

        "rt_finch_listener_bind"
        | "rt_finch_listener_accept"
        | "rt_finch_socket_connect"
        | "rt_finch_socket_read"
        | "rt_finch_socket_read_byte"
        | "rt_finch_socket_read_line"
        | "rt_finch_socket_write_all"
        | "rt_finch_socket_write_bytes"
        | "rt_finch_file_open"
        | "rt_finch_file_read_line"
        | "rt_finch_file_read_all"
        | "rt_finch_file_write_all"
        | "rt_finch_file_write_bytes"
        | "rt_finch_file_reader"
        | "rt_finch_reader_read_line"
        | "rt_finch_reader_read_bytes" => {
            let (_, out_ok_addr) = FuncLowering::alloc_temp_slot(fb, 8, 8);
            let (_, out_err_msg_addr) = FuncLowering::alloc_temp_slot(fb, 8, 8);
            let zero64 = fb.ins().iconst(types::I64, 0);
            fb.ins()
                .store(MemFlagsData::trusted(), zero64, out_ok_addr, 0);
            fb.ins()
                .store(MemFlagsData::trusted(), zero64, out_err_msg_addr, 0);

            let mut clif_args = Vec::with_capacity(lowered_args.len() + 2);
            for (val, _) in lowered_args {
                let sv = fl.expect_scalar(*val, name, span)?;
                clif_args.push(sv);
            }
            clif_args.push(out_ok_addr);
            clif_args.push(out_err_msg_addr);

            let fref = fl.runtime_func_ref(fb, name)?;
            let call_inst = fb.ins().call(fref, &clif_args);
            let status = fb.inst_results(call_inst)[0];

            // `-2` => task cancelled while parked in kqueue
            let is_cancel = fb.ins().icmp_imm_s(IntCC::Equal, status, -2);
            let bb_not_cancel = fb.create_block();
            if let Some(cb) = cancel_bb {
                fb.ins().brif(is_cancel, cb, &[], bb_not_cancel, &[]);
            } else {
                fb.ins().jump(bb_not_cancel, &[]);
            }

            fb.switch_to_block(bb_not_cancel);
            if let Some(place) = dest
                && let MirType::Enum(out_eid) = dest_ty
            {
                let out_el = fl.cg.layouts.enum_layout(fl.cg.mir, *out_eid).clone();
                let (_, tmp_dest) = FuncLowering::alloc_temp_slot(
                    fb,
                    dest_layout.size.max(8),
                    dest_layout.align.max(8),
                );
                // Zero-init `tmp_dest` so padding/unused payload slots are deterministic.
                let zero_sz = dest_layout.size;
                let mut zoff = 0usize;
                while zoff + 8 <= zero_sz {
                    fb.ins()
                        .store(MemFlagsData::trusted(), zero64, tmp_dest, zoff as i32);
                    zoff += 8;
                }
                while zoff < zero_sz {
                    let z8 = fb.ins().iconst(types::I8, 0);
                    fb.ins()
                        .store(MemFlagsData::trusted(), z8, tmp_dest, zoff as i32);
                    zoff += 1;
                }

                let is_ok = fb.ins().icmp_imm_s(IntCC::Equal, status, -1);
                let bb_res_ok = fb.create_block();
                let bb_res_err = fb.create_block();
                let bb_write = fb.create_block();
                fb.ins().brif(is_ok, bb_res_ok, &[], bb_res_err, &[]);

                // `.ok(val)`
                fb.switch_to_block(bb_res_ok);
                let ok_tag = fb.ins().iconst(types::I32, 0);
                fb.ins().store(
                    MemFlagsData::trusted(),
                    ok_tag,
                    tmp_dest,
                    out_el.tag_offset as i32,
                );
                let ok_has_payload = out_el
                    .variants
                    .first()
                    .and_then(|v| v.fields.first())
                    .is_some_and(|f| f.size > 0);
                if ok_has_payload {
                    let ok_val = fb
                        .ins()
                        .load(types::I64, MemFlagsData::trusted(), out_ok_addr, 0);
                    let ok_dst = fb.ins().iadd_imm_s(tmp_dest, out_el.payload_offset as i64);
                    fb.ins().store(MemFlagsData::trusted(), ok_val, ok_dst, 0);
                }
                fb.ins().jump(bb_write, &[]);

                // `.err(IOError)`
                fb.switch_to_block(bb_res_err);
                let err_tag = fb.ins().iconst(types::I32, 1);
                fb.ins().store(
                    MemFlagsData::trusted(),
                    err_tag,
                    tmp_dest,
                    out_el.tag_offset as i32,
                );
                let err_dst = fb.ins().iadd_imm_s(tmp_dest, out_el.payload_offset as i64);
                if let Some(MirType::Enum(io_err_eid)) = out_el
                    .variants
                    .get(1)
                    .and_then(|v| v.fields.first())
                    .map(|f| &f.ty)
                {
                    let err_el = fl.cg.layouts.enum_layout(fl.cg.mir, *io_err_eid).clone();
                    fb.ins().store(
                        MemFlagsData::trusted(),
                        status,
                        err_dst,
                        err_el.tag_offset as i32,
                    );
                    let err_msg =
                        fb.ins()
                            .load(PTR_CLIF_TYPE, MemFlagsData::trusted(), out_err_msg_addr, 0);
                    let err_payload_dst =
                        fb.ins().iadd_imm_s(err_dst, err_el.payload_offset as i64);
                    fb.ins()
                        .store(MemFlagsData::trusted(), err_msg, err_payload_dst, 0);
                }
                fb.ins().jump(bb_write, &[]);

                fb.switch_to_block(bb_write);
                fl.write_place(
                    fb,
                    place,
                    LoweredValue::Addr {
                        addr: tmp_dest,
                        size: dest_layout.size,
                        align: dest_layout.align,
                    },
                    span,
                )?;
            }
            fb.ins().jump(ok_bb, &[]);
            Ok(true)
        }

        "rt_codec_enc_begin_record"
        | "rt_codec_enc_field_key"
        | "rt_codec_enc_end_record"
        | "rt_codec_enc_begin_list"
        | "rt_codec_enc_end_list"
        | "rt_codec_enc_integer"
        | "rt_codec_enc_float"
        | "rt_codec_enc_string"
        | "rt_codec_enc_boolean"
        | "rt_codec_enc_null"
        | "rt_codec_dec_check_unknown" => {
            let (_, out_err_msg_addr) = FuncLowering::alloc_temp_slot(fb, 8, 8);
            let zero64 = fb.ins().iconst(types::I64, 0);
            fb.ins()
                .store(MemFlagsData::trusted(), zero64, out_err_msg_addr, 0);

            let mut clif_args = Vec::with_capacity(lowered_args.len() + 1);
            for (val, _) in lowered_args {
                clif_args.push(fl.expect_scalar(*val, name, span)?);
            }
            clif_args.push(out_err_msg_addr);

            let fref = fl.runtime_func_ref(fb, name)?;
            let call_inst = fb.ins().call(fref, &clif_args);
            let status = fb.inst_results(call_inst)[0];

            if let Some(place) = dest
                && let MirType::Enum(out_eid) = dest_ty
            {
                let out_el = fl.cg.layouts.enum_layout(fl.cg.mir, *out_eid).clone();
                let (_, tmp_dest) = FuncLowering::alloc_temp_slot(
                    fb,
                    dest_layout.size.max(8),
                    dest_layout.align.max(8),
                );
                let mut zoff = 0usize;
                while zoff + 8 <= dest_layout.size {
                    fb.ins()
                        .store(MemFlagsData::trusted(), zero64, tmp_dest, zoff as i32);
                    zoff += 8;
                }
                while zoff < dest_layout.size {
                    let z8 = fb.ins().iconst(types::I8, 0);
                    fb.ins()
                        .store(MemFlagsData::trusted(), z8, tmp_dest, zoff as i32);
                    zoff += 1;
                }

                let is_ok = fb.ins().icmp_imm_s(IntCC::Equal, status, -1);
                let bb_res_ok = fb.create_block();
                let bb_res_err = fb.create_block();
                let bb_write = fb.create_block();
                fb.ins().brif(is_ok, bb_res_ok, &[], bb_res_err, &[]);

                fb.switch_to_block(bb_res_ok);
                let ok_tag = fb.ins().iconst(types::I32, 0);
                fb.ins().store(
                    MemFlagsData::trusted(),
                    ok_tag,
                    tmp_dest,
                    out_el.tag_offset as i32,
                );
                fb.ins().jump(bb_write, &[]);

                fb.switch_to_block(bb_res_err);
                let err_tag = fb.ins().iconst(types::I32, 1);
                fb.ins().store(
                    MemFlagsData::trusted(),
                    err_tag,
                    tmp_dest,
                    out_el.tag_offset as i32,
                );
                let err_dst = fb.ins().iadd_imm_s(tmp_dest, out_el.payload_offset as i64);
                if let Some(MirType::Enum(inner_err_eid)) = out_el
                    .variants
                    .get(1)
                    .and_then(|v| v.fields.first())
                    .map(|f| &f.ty)
                {
                    let err_el = fl.cg.layouts.enum_layout(fl.cg.mir, *inner_err_eid).clone();
                    let err_tag_val = if name == "rt_codec_dec_check_unknown" {
                        let unk_tag = fl
                            .cg
                            .mir
                            .enum_def(*inner_err_eid)
                            .and_then(|ed| {
                                ed.variants
                                    .iter()
                                    .find(|v| v.name == "unknownKey")
                                    .map(|v| v.tag)
                            })
                            .unwrap_or(1);
                        fb.ins().iconst(types::I32, i64::from(unk_tag))
                    } else {
                        status
                    };
                    fb.ins().store(
                        MemFlagsData::trusted(),
                        err_tag_val,
                        err_dst,
                        err_el.tag_offset as i32,
                    );
                    let err_msg =
                        fb.ins()
                            .load(PTR_CLIF_TYPE, MemFlagsData::trusted(), out_err_msg_addr, 0);
                    let err_payload_dst =
                        fb.ins().iadd_imm_s(err_dst, err_el.payload_offset as i64);
                    fb.ins()
                        .store(MemFlagsData::trusted(), err_msg, err_payload_dst, 0);
                }
                fb.ins().jump(bb_write, &[]);

                fb.switch_to_block(bb_write);
                fl.write_place(
                    fb,
                    place,
                    LoweredValue::Addr {
                        addr: tmp_dest,
                        size: dest_layout.size,
                        align: dest_layout.align,
                    },
                    span,
                )?;
            }
            fb.ins().jump(ok_bb, &[]);
            Ok(true)
        }

        "rt_codec_parse_json"
        | "rt_codec_parse_tiny"
        | "rt_codec_dec_record"
        | "rt_codec_dec_integer"
        | "rt_codec_dec_float"
        | "rt_codec_dec_string"
        | "rt_codec_dec_boolean"
        | "rt_codec_dec_list_len"
        | "rt_codec_dec_map_len" => {
            let (_, out_ok_addr) = FuncLowering::alloc_temp_slot(fb, 8, 8);
            let (_, out_err_msg_addr) = FuncLowering::alloc_temp_slot(fb, 8, 8);
            let zero64 = fb.ins().iconst(types::I64, 0);
            fb.ins()
                .store(MemFlagsData::trusted(), zero64, out_ok_addr, 0);
            fb.ins()
                .store(MemFlagsData::trusted(), zero64, out_err_msg_addr, 0);

            let mut clif_args = Vec::with_capacity(lowered_args.len() + 2);
            for (val, _) in lowered_args {
                clif_args.push(fl.expect_scalar(*val, name, span)?);
            }
            clif_args.push(out_ok_addr);
            clif_args.push(out_err_msg_addr);

            let fref = fl.runtime_func_ref(fb, name)?;
            let call_inst = fb.ins().call(fref, &clif_args);
            let status = fb.inst_results(call_inst)[0];

            if let Some(place) = dest
                && let MirType::Enum(out_eid) = dest_ty
            {
                let out_el = fl.cg.layouts.enum_layout(fl.cg.mir, *out_eid).clone();
                let (_, tmp_dest) = FuncLowering::alloc_temp_slot(
                    fb,
                    dest_layout.size.max(8),
                    dest_layout.align.max(8),
                );
                let mut zoff = 0usize;
                while zoff + 8 <= dest_layout.size {
                    fb.ins()
                        .store(MemFlagsData::trusted(), zero64, tmp_dest, zoff as i32);
                    zoff += 8;
                }
                while zoff < dest_layout.size {
                    let z8 = fb.ins().iconst(types::I8, 0);
                    fb.ins()
                        .store(MemFlagsData::trusted(), z8, tmp_dest, zoff as i32);
                    zoff += 1;
                }

                let is_ok = fb.ins().icmp_imm_s(IntCC::Equal, status, -1);
                let bb_res_ok = fb.create_block();
                let bb_res_err = fb.create_block();
                let bb_write = fb.create_block();
                fb.ins().brif(is_ok, bb_res_ok, &[], bb_res_err, &[]);

                fb.switch_to_block(bb_res_ok);
                let ok_tag = fb.ins().iconst(types::I32, 0);
                fb.ins().store(
                    MemFlagsData::trusted(),
                    ok_tag,
                    tmp_dest,
                    out_el.tag_offset as i32,
                );
                let ok_dst = fb.ins().iadd_imm_s(tmp_dest, out_el.payload_offset as i64);
                if name == "rt_codec_dec_boolean" {
                    let b = fb
                        .ins()
                        .load(types::I8, MemFlagsData::trusted(), out_ok_addr, 0);
                    fb.ins().store(MemFlagsData::trusted(), b, ok_dst, 0);
                } else {
                    let v = fb
                        .ins()
                        .load(types::I64, MemFlagsData::trusted(), out_ok_addr, 0);
                    fb.ins().store(MemFlagsData::trusted(), v, ok_dst, 0);
                }
                fb.ins().jump(bb_write, &[]);

                fb.switch_to_block(bb_res_err);
                let err_tag = fb.ins().iconst(types::I32, 1);
                fb.ins().store(
                    MemFlagsData::trusted(),
                    err_tag,
                    tmp_dest,
                    out_el.tag_offset as i32,
                );
                let err_dst = fb.ins().iadd_imm_s(tmp_dest, out_el.payload_offset as i64);
                if let Some(MirType::Enum(inner_err_eid)) = out_el
                    .variants
                    .get(1)
                    .and_then(|v| v.fields.first())
                    .map(|f| &f.ty)
                {
                    let err_el = fl.cg.layouts.enum_layout(fl.cg.mir, *inner_err_eid).clone();
                    let err_tag_val = if name == "rt_codec_parse_json"
                        || name == "rt_codec_parse_tiny"
                    {
                        let syn_tag = fl
                            .cg
                            .mir
                            .enum_def(*inner_err_eid)
                            .and_then(|ed| {
                                ed.variants
                                    .iter()
                                    .find(|v| v.name == "invalidSyntax" || v.name == "invalidValue")
                                    .map(|v| v.tag)
                            })
                            .unwrap_or(0);
                        let dup_tag = fl
                            .cg
                            .mir
                            .enum_def(*inner_err_eid)
                            .and_then(|ed| {
                                ed.variants
                                    .iter()
                                    .find(|v| v.name == "duplicateKey")
                                    .map(|v| v.tag)
                            })
                            .unwrap_or(syn_tag);
                        let is_dup = fb.ins().icmp_imm_s(IntCC::Equal, status, 3);
                        let syn_c = fb.ins().iconst(types::I32, i64::from(syn_tag));
                        let dup_c = fb.ins().iconst(types::I32, i64::from(dup_tag));
                        fb.ins().select(is_dup, dup_c, syn_c)
                    } else {
                        status
                    };
                    fb.ins().store(
                        MemFlagsData::trusted(),
                        err_tag_val,
                        err_dst,
                        err_el.tag_offset as i32,
                    );
                    let err_msg =
                        fb.ins()
                            .load(PTR_CLIF_TYPE, MemFlagsData::trusted(), out_err_msg_addr, 0);
                    let err_payload_dst =
                        fb.ins().iadd_imm_s(err_dst, err_el.payload_offset as i64);
                    fb.ins()
                        .store(MemFlagsData::trusted(), err_msg, err_payload_dst, 0);
                }
                fb.ins().jump(bb_write, &[]);

                fb.switch_to_block(bb_write);
                fl.write_place(
                    fb,
                    place,
                    LoweredValue::Addr {
                        addr: tmp_dest,
                        size: dest_layout.size,
                        align: dest_layout.align,
                    },
                    span,
                )?;
            }
            fb.ins().jump(ok_bb, &[]);
            Ok(true)
        }

        // TBB-inspired stream, worklist, parallel array, race, cancellation, and listener streams.
        sym if is_specialized_tbb_runtime_call(sym) => lower_tbb_runtime_call(
            fl,
            fb,
            sym,
            lowered_args,
            dest,
            dest_ty,
            dest_layout,
            ok_bb,
            cancel_bb,
            span,
        ),

        _ => Ok(false),
    }
}

/// Emits and caches a C ABI `RtChildEntryFn` wrapper `(ctx, scope, child_id, out_payload) -> u8`
/// for a `par let` child thunk `MirFunction`.
fn ensure_par_thunk_entry(
    cg: &mut crate::lower::ModuleCodegen<'_>,
    thunk_fid: FuncId,
) -> Result<ParThunkEntry, CodegenError> {
    if let Some(cached) = cg.par_thunk_entries.get(&thunk_fid) {
        return Ok(cached.clone());
    }

    let thunk_fn = &cg.mir.functions[thunk_fid.index()];
    let thunk_clif_id = cg.func_ids[&thunk_fid];
    let thunk_abi = cg.func_abis[&thunk_fid].clone();

    // Layout of heap `ctx` pack: `[0..8]: outcome_ptr`, `[8..16]: pool_tok`, then each forwarded user arg (`params[1..]`).
    let mut ctx_off = 2 * PTR_SIZE;
    let mut arg_offsets = Vec::new();
    for &param_local in thunk_fn.params.iter().skip(1) {
        let pty = &thunk_fn.locals[param_local.index()].ty;
        let layout = cg.layouts.type_layout(cg.mir, pty);
        if layout.size > 0 {
            ctx_off = align_up(ctx_off, layout.align.max(8));
        }
        let sz = layout.size;
        arg_offsets.push((ctx_off, layout));
        ctx_off += sz;
    }
    let ctx_size = align_up(ctx_off.max(16), 16);
    let ret_layout = cg.layouts.type_layout(cg.mir, &thunk_fn.return_ty);
    let outcome_size = align_up(
        OUTCOME_HEADER_SIZE + ret_layout.size.max(thunk_abi.err_size).max(8),
        16,
    );

    let call_conv = default_call_conv(cg.target);
    let mut sig = Signature::new(call_conv);
    sig.params.push(AbiParam::new(PTR_CLIF_TYPE)); // ctx
    sig.params.push(AbiParam::new(PTR_CLIF_TYPE)); // scope
    sig.params.push(AbiParam::new(types::I64)); // child_id
    sig.params.push(AbiParam::new(PTR_CLIF_TYPE)); // out_payload
    sig.returns.push(AbiParam::new(types::I8)); // CallStatus

    let wrapper_sym = format!("{}$par_entry", thunk_fn.symbol);
    let entry_clif_id = cg
        .object_module
        .declare_function(&wrapper_sym, Linkage::Local, &sig)
        .map_err(|e| CodegenError::Module(e.to_string()))?;

    let free_id = cg.ensure_known_runtime_import("rt_free_raw")?;
    let enter_id = cg.ensure_known_runtime_import(symbols::RT_POOL_SIBLING_ENTER)?;
    let release_id = cg.ensure_known_runtime_import(symbols::RT_POOL_RELEASE_SIBLING)?;
    let dec_id = cg.ensure_known_runtime_import(symbols::RT_RC_DEC_ACYCLIC)?;

    let mut ctx = cg.object_module.make_context();
    ctx.func.signature = sig;
    let mut fb_ctx = FunctionBuilderContext::new();
    {
        let mut fb = FunctionBuilder::new(&mut ctx.func, &mut fb_ctx);
        let entry_bb = fb.create_block();
        fb.append_block_params_for_function_params(entry_bb);
        fb.switch_to_block(entry_bb);
        fb.seal_block(entry_bb);

        let ctx_ptr = fb.block_params(entry_bb)[0];
        let scope_ptr = fb.block_params(entry_bb)[1];
        let out_payload_ptr = fb.block_params(entry_bb)[3];

        let outcome_ptr = fb
            .ins()
            .load(PTR_CLIF_TYPE, MemFlagsData::trusted(), ctx_ptr, 0);
        let pool_tok = fb.ins().load(
            PTR_CLIF_TYPE,
            MemFlagsData::trusted(),
            ctx_ptr,
            PTR_SIZE as i32,
        );
        let enter_fref = cg.object_module.declare_func_in_func(enter_id, fb.func);
        fb.ins().call(enter_fref, &[pool_tok]);

        let thunk_fref = cg
            .object_module
            .declare_func_in_func(thunk_clif_id, fb.func);
        let mut call_args = Vec::new();
        if thunk_abi.mode == FuncAbiMode::ThreeExit {
            call_args.push(outcome_ptr);
        }
        call_args.push(scope_ptr);
        for (off, layout) in &arg_offsets {
            let arg_addr = fb.ins().iadd_imm_s(ctx_ptr, *off as i64);
            match layout.repr {
                StorageRepr::ZeroSized => {}
                StorageRepr::Scalar(clif_ty) => {
                    let v = fb.ins().load(clif_ty, MemFlagsData::trusted(), arg_addr, 0);
                    call_args.push(v);
                }
                StorageRepr::Memory { .. } => {
                    call_args.push(arg_addr);
                }
            }
        }

        let call_inst = fb.ins().call(thunk_fref, &call_args);
        let status = if thunk_abi.mode == FuncAbiMode::ThreeExit {
            fb.inst_results(call_inst)[0]
        } else {
            fb.ins().iconst(types::I8, CallStatus::Ok.as_u8() as i64)
        };

        let release_fref = cg.object_module.declare_func_in_func(release_id, fb.func);
        fb.ins().call(release_fref, &[pool_tok]);
        let dec_fref = cg.object_module.declare_func_in_func(dec_id, fb.func);
        fb.ins().call(dec_fref, &[pool_tok]);

        let free_fref = cg.object_module.declare_func_in_func(free_id, fb.func);
        let ctx_sz_v = fb.ins().iconst(types::I64, ctx_size as i64);
        fb.ins().call(free_fref, &[ctx_ptr, ctx_sz_v]);

        fb.ins()
            .store(MemFlagsData::trusted(), outcome_ptr, out_payload_ptr, 0);
        fb.ins().return_(&[status]);
        fb.finalize(cg.object_module.target_config());
    }

    let ir_text = ctx.func.display().to_string();
    cranelift_codegen::verify_function(&ctx.func, cg.object_module.isa()).map_err(|e| {
        CodegenError::ClifVerify {
            symbol: wrapper_sym.clone(),
            details: e.to_string(),
            clif: ir_text,
        }
    })?;
    cg.object_module
        .define_function(entry_clif_id, &mut ctx)
        .map_err(|e| CodegenError::Module(e.to_string()))?;
    cg.object_module.clear_context(&mut ctx);

    let info = ParThunkEntry {
        entry_clif_id,
        ctx_size,
        arg_offsets,
        outcome_size,
    };
    cg.par_thunk_entries.insert(thunk_fid, info.clone());
    Ok(info)
}

fn spill_value_to_ptr(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    val: LoweredValue,
    ty: &MirType,
) -> Value {
    let layout = fl.type_layout(ty);
    match val {
        LoweredValue::ZeroSized => fb.ins().iconst(PTR_CLIF_TYPE, layout.align.max(1) as i64),
        LoweredValue::Scalar(v) => {
            let (_, slot_addr) =
                FuncLowering::alloc_temp_slot(fb, layout.size.max(8), layout.align.max(8));
            fb.ins().store(MemFlagsData::trusted(), v, slot_addr, 0);
            slot_addr
        }
        LoweredValue::Addr { addr, .. } => {
            let (_, slot_addr) =
                FuncLowering::alloc_temp_slot(fb, layout.size.max(8), layout.align.max(8));
            emit_memcpy(fb, slot_addr, addr, layout.size, layout.align);
            slot_addr
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn write_optional_enum_dest(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    dest: Option<&Place>,
    dest_ty: &MirType,
    dest_layout: &TypeLayout,
    found_i8: Value,
    out_payload_addr: Value,
    inner_layout: &TypeLayout,
    span: Span,
) -> Result<(), CodegenError> {
    let Some(place) = dest else {
        return Ok(());
    };
    let MirType::Enum(eid) = *dest_ty else {
        return Err(CodegenError::InvalidMir {
            function: fl.mir_fn.symbol.clone(),
            message: format!("expected Optional enum dest, got {dest_ty:?}"),
            span,
        });
    };
    let enum_layout = fl.cg.layouts.enum_layout(fl.cg.mir, eid).clone();
    let (_, tmp_enum_addr) =
        FuncLowering::alloc_temp_slot(fb, dest_layout.size.max(8), dest_layout.align.max(8));
    // `OPT_NONE_TAG == 0`, `OPT_SOME_TAG == 1`, matching `found_i8` (0 or 1)!
    let tag_i32 = fb.ins().uextend(types::I32, found_i8);
    fb.ins().store(
        MemFlagsData::trusted(),
        tag_i32,
        tmp_enum_addr,
        enum_layout.tag_offset as i32,
    );
    if inner_layout.size > 0 {
        let payload_dst = fb
            .ins()
            .iadd_imm_s(tmp_enum_addr, enum_layout.payload_offset as i64);
        emit_memcpy(
            fb,
            payload_dst,
            out_payload_addr,
            inner_layout.size,
            inner_layout.align,
        );
    }
    fl.write_place(
        fb,
        place,
        LoweredValue::Addr {
            addr: tmp_enum_addr,
            size: dest_layout.size,
            align: dest_layout.align,
        },
        span,
    )
}

fn push_marshaled_args(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    lowered_args: &[(LoweredValue, MirType)],
    out: &mut Vec<Value>,
) {
    for (val, ty) in lowered_args {
        let layout = fl.type_layout(ty);
        match val {
            LoweredValue::ZeroSized => {}
            LoweredValue::Scalar(v) => out.push(*v),
            LoweredValue::Addr { addr, .. } => {
                // Copy into a temporary stack slot so callee reads a stable value snapshot.
                let (_, tmp) = FuncLowering::alloc_temp_slot(fb, layout.size, layout.align);
                emit_memcpy(fb, tmp, *addr, layout.size, layout.align);
                out.push(tmp);
            }
        }
    }
}

fn write_direct_call_dest(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    dest: Option<&Place>,
    dest_layout: &crate::layout::TypeLayout,
    results: &[Value],
    sret_addr: Option<Value>,
    span: Span,
) -> Result<(), CodegenError> {
    let Some(dest_place) = dest else {
        return Ok(());
    };
    if dest_layout.is_zero_sized() {
        return Ok(());
    }
    if let Some(addr) = sret_addr {
        return fl.write_place(
            fb,
            dest_place,
            LoweredValue::Addr {
                addr,
                size: dest_layout.size,
                align: dest_layout.align,
            },
            span,
        );
    }
    if let Some(&res_val) = results.first() {
        return fl.write_place(fb, dest_place, LoweredValue::Scalar(res_val), span);
    }
    Ok(())
}

fn alloc_outcome_record(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    payload_size: usize,
    total_size: usize,
) -> Result<(Value, bool), CodegenError> {
    match fl.cg.outcome_allocation {
        OutcomeAllocation::StackSlot => {
            let (_, addr) =
                FuncLowering::alloc_temp_slot(fb, total_size.max(OUTCOME_HEADER_SIZE), 16);
            let zero64 = fb.ins().iconst(types::I64, 0);
            fb.ins().store(MemFlagsData::trusted(), zero64, addr, 0);
            fb.ins().store(MemFlagsData::trusted(), zero64, addr, 8);
            let sz32 = fb.ins().iconst(types::I32, payload_size as i64);
            fb.ins().store(
                MemFlagsData::trusted(),
                sz32,
                addr,
                OUTCOME_PAYLOAD_SIZE_OFFSET as i32,
            );
            Ok((addr, false))
        }
        OutcomeAllocation::Heap => {
            let new_ref = fl.runtime_func_ref(fb, symbols::RT_OUTCOME_NEW)?;
            let sz32 = fb.ins().iconst(types::I32, payload_size as i64);
            let call = fb.ins().call(new_ref, &[sz32]);
            Ok((fb.inst_results(call)[0], true))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn dispatch_three_exit(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    status: Value,
    outcome_ptr: Value,
    is_heap_outcome: bool,
    callee_err_size: usize,
    dest: Option<&Place>,
    dest_layout: &crate::layout::TypeLayout,
    ok_bb: cranelift_codegen::ir::Block,
    err_bb: Option<cranelift_codegen::ir::Block>,
    cancel_bb: Option<cranelift_codegen::ir::Block>,
    span: Span,
) -> Result<(), CodegenError> {
    let bb_ok_take = fb.create_block();
    let bb_check_err = fb.create_block();
    let bb_err_take = fb.create_block();
    let bb_check_cancel = fb.create_block();
    let bb_cancel_take = fb.create_block();
    let bb_invalid = fb.create_block();

    // Branch 1: status == CallStatus::Ok (0)
    let is_ok = fb
        .ins()
        .icmp_imm_s(IntCC::Equal, status, CallStatus::Ok.as_u8() as i64);
    fb.ins().brif(is_ok, bb_ok_take, &[], bb_check_err, &[]);

    // Ok landing block: take success payload, free outcome if heap, jump to `ok_bb`.
    fb.switch_to_block(bb_ok_take);
    if let Some(dest_place) = dest
        && !dest_layout.is_zero_sized()
    {
        let payload_addr = fb.ins().iadd_imm_s(outcome_ptr, OUTCOME_HEADER_SIZE as i64);
        match dest_layout.repr {
            StorageRepr::ZeroSized => {}
            StorageRepr::Scalar(clif_ty) => {
                let v = fb
                    .ins()
                    .load(clif_ty, MemFlagsData::trusted(), payload_addr, 0);
                fl.write_place(fb, dest_place, LoweredValue::Scalar(v), span)?;
            }
            StorageRepr::Memory { size, align } => {
                fl.write_place(
                    fb,
                    dest_place,
                    LoweredValue::Addr {
                        addr: payload_addr,
                        size,
                        align,
                    },
                    span,
                )?;
            }
        }
    }
    if is_heap_outcome {
        let free_ref = fl.runtime_func_ref(fb, symbols::RT_OUTCOME_FREE)?;
        fb.ins().call(free_ref, &[outcome_ptr]);
    }
    fb.ins().jump(ok_bb, &[]);

    // Branch 2: status == CallStatus::Err (1)
    fb.switch_to_block(bb_check_err);
    let is_err = fb
        .ins()
        .icmp_imm_s(IntCC::Equal, status, CallStatus::Err.as_u8() as i64);
    fb.ins()
        .brif(is_err, bb_err_take, &[], bb_check_cancel, &[]);

    // Err landing block: forward error header + payload into our own `outcome_ptr`, free heap record, jump to `err_bb`.
    fb.switch_to_block(bb_err_take);
    if let Some(caller_outcome) = fl.outcome_ptr {
        // Copy 16-byte OutcomeHeader + min(callee_err_size, caller_err_size) payload bytes.
        let copy_payload = callee_err_size.min(fl.abi.outcome_payload_size);
        emit_memcpy(
            fb,
            caller_outcome,
            outcome_ptr,
            OUTCOME_HEADER_SIZE + copy_payload,
            8,
        );
    }
    if is_heap_outcome {
        let free_ref = fl.runtime_func_ref(fb, symbols::RT_OUTCOME_FREE)?;
        fb.ins().call(free_ref, &[outcome_ptr]);
    }
    if let Some(ebb) = err_bb {
        fb.ins().jump(ebb, &[]);
    } else if fl.outcome_ptr.is_some() {
        let status_err = fb.ins().iconst(types::I8, CallStatus::Err.as_u8() as i64);
        fb.ins().return_(&[status_err]);
    } else {
        fb.ins().trap(TRAP_INVALID_CALL_STATUS);
    }

    // Branch 3: status == CallStatus::Cancel (2)
    fb.switch_to_block(bb_check_cancel);
    let is_cancel = fb
        .ins()
        .icmp_imm_s(IntCC::Equal, status, CallStatus::Cancel.as_u8() as i64);
    fb.ins()
        .brif(is_cancel, bb_cancel_take, &[], bb_invalid, &[]);

    // Cancel landing block: preserve targeted cancel header (`scope_id`, `flags`) into caller's outcome.
    fb.switch_to_block(bb_cancel_take);
    if let Some(caller_outcome) = fl.outcome_ptr {
        emit_memcpy(fb, caller_outcome, outcome_ptr, OUTCOME_HEADER_SIZE, 8);
    }
    if is_heap_outcome {
        let free_ref = fl.runtime_func_ref(fb, symbols::RT_OUTCOME_FREE)?;
        fb.ins().call(free_ref, &[outcome_ptr]);
    }
    if let Some(cbb) = cancel_bb {
        fb.ins().jump(cbb, &[]);
    } else if fl.outcome_ptr.is_some() {
        let status_cancel = fb
            .ins()
            .iconst(types::I8, CallStatus::Cancel.as_u8() as i64);
        fb.ins().return_(&[status_cancel]);
    } else {
        fb.ins().trap(TRAP_INVALID_CALL_STATUS);
    }

    // Invalid status (>= 3): trap (historical design archive: `book/cranelift.md` line 122).
    fb.switch_to_block(bb_invalid);
    fb.ins().trap(TRAP_INVALID_CALL_STATUS);
    Ok(())
}

fn dispatch_status_only(
    fb: &mut FunctionBuilder<'_>,
    status: Value,
    ok_bb: cranelift_codegen::ir::Block,
    err_bb: Option<cranelift_codegen::ir::Block>,
    cancel_bb: Option<cranelift_codegen::ir::Block>,
) {
    let bb_check_err = fb.create_block();
    let bb_check_cancel = fb.create_block();
    let bb_invalid = fb.create_block();

    let is_ok = fb
        .ins()
        .icmp_imm_s(IntCC::Equal, status, CallStatus::Ok.as_u8() as i64);
    fb.ins().brif(is_ok, ok_bb, &[], bb_check_err, &[]);

    fb.switch_to_block(bb_check_err);
    if let Some(ebb) = err_bb {
        let is_err = fb
            .ins()
            .icmp_imm_s(IntCC::Equal, status, CallStatus::Err.as_u8() as i64);
        fb.ins().brif(is_err, ebb, &[], bb_check_cancel, &[]);
    } else {
        fb.ins().jump(bb_check_cancel, &[]);
    }

    fb.switch_to_block(bb_check_cancel);
    if let Some(cbb) = cancel_bb {
        let is_cancel =
            fb.ins()
                .icmp_imm_s(IntCC::Equal, status, CallStatus::Cancel.as_u8() as i64);
        fb.ins().brif(is_cancel, cbb, &[], bb_invalid, &[]);
    } else {
        fb.ins().jump(bb_invalid, &[]);
    }

    fb.switch_to_block(bb_invalid);
    fb.ins().trap(TRAP_INVALID_CALL_STATUS);
}

// ---------------------------------------------------------------------------
// TBB-inspired stream, worklist, parallel array, race & cancellation lowering
// ---------------------------------------------------------------------------

fn is_specialized_tbb_runtime_call(name: &str) -> bool {
    matches!(
        name,
        symbols::RT_STREAM_CURSOR_NEXT
            | symbols::RT_STREAM_FROM_ARRAY
            | symbols::RT_STREAM_FROM_SET
            | symbols::RT_STREAM_MAP
            | symbols::RT_STREAM_FILTER
            | symbols::RT_STREAM_CHAIN
            | symbols::RT_STREAM_MERGE_TWO
            | symbols::RT_STREAM_MERGE_ARRAY
            | symbols::RT_STREAM_ZIP
            | symbols::RT_STREAM_BATCHED
            | symbols::RT_STREAM_BUFFER
            | symbols::RT_STREAM_LATEST
            | symbols::RT_STREAM_PAR_MAP
            | symbols::RT_STREAM_TO_ARRAY
            | symbols::RT_STREAM_PAR_EACH
            | symbols::RT_STREAM_PAR_REDUCE
            | symbols::RT_STREAM_WORKLIST
            | symbols::RT_FEEDER_PUSH
            | symbols::RT_ARRAY_PAR_MAP
            | symbols::RT_ARRAY_PAR_EACH
            | symbols::RT_ARRAY_PAR_REDUCE
            | symbols::RT_TASKS_PAR_RACE
            | symbols::RT_TASKS_WITH_CANCELLATION_RUN
            | symbols::RT_LISTENER_CONNECTIONS_STREAM
    )
}

fn elem_ops_ptr(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    ty: &MirType,
    span: Span,
) -> Result<Value, CodegenError> {
    let data_id =
        *fl.cg
            .descriptors
            .array_elem_ops
            .get(ty)
            .ok_or_else(|| CodegenError::InvalidMir {
                function: fl.mir_fn.symbol.clone(),
                message: format!("missing ElemOps descriptor for TBB element type {ty:?}"),
                span,
            })?;
    let gv = fl.cg.object_module.declare_data_in_func(data_id, fb.func);
    Ok(fb.ins().symbol_value(PTR_CLIF_TYPE, gv))
}

fn set_ops_ptr(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    ty: &MirType,
    span: Span,
) -> Result<Value, CodegenError> {
    let data_id = *fl
        .cg
        .descriptors
        .set_ops
        .get(ty)
        .ok_or_else(|| CodegenError::InvalidMir {
            function: fl.mir_fn.symbol.clone(),
            message: format!("missing SetOps descriptor for TBB key type {ty:?}"),
            span,
        })?;
    let gv = fl.cg.object_module.declare_data_in_func(data_id, fb.func);
    Ok(fb.ins().symbol_value(PTR_CLIF_TYPE, gv))
}

fn stream_or_array_elem(ty: &MirType) -> MirType {
    match ty {
        MirType::Stream(inner) | MirType::Array(inner) | MirType::Set(inner) => (**inner).clone(),
        _ => MirType::Void,
    }
}

fn ensure_tbb_closure_wrap_desc(
    cg: &mut crate::lower::ModuleCodegen<'_>,
) -> Result<cranelift_module::DataId, CodegenError> {
    if let Some(id) = cg.tbb_closure_wrap_desc {
        return Ok(id);
    }
    let call_conv = default_call_conv(cg.target);

    // `destroy_fields(payload: *mut u8)`: releases `orig_env` at `payload + 8`.
    let rc_dec_id = cg.ensure_known_runtime_import(symbols::RT_RC_DEC)?;
    let make_shared_id = cg.ensure_known_runtime_import(symbols::RT_MAKE_SHARED)?;
    let mut hook_sig = Signature::new(call_conv);
    hook_sig.params.push(AbiParam::new(PTR_CLIF_TYPE));

    let destroy_id = cg
        .object_module
        .declare_function("__finch_tbb_clwrap_destroy", Linkage::Local, &hook_sig)
        .map_err(|e| CodegenError::Module(e.to_string()))?;
    {
        let mut ctx = cg.object_module.make_context();
        ctx.func.signature = hook_sig.clone();
        let mut fb_ctx = FunctionBuilderContext::new();
        {
            let mut fb = FunctionBuilder::new(&mut ctx.func, &mut fb_ctx);
            let bb = fb.create_block();
            fb.append_block_params_for_function_params(bb);
            fb.switch_to_block(bb);
            fb.seal_block(bb);
            let payload = fb.block_params(bb)[0];
            let env = fb.ins().load(
                PTR_CLIF_TYPE,
                MemFlagsData::trusted(),
                payload,
                PTR_SIZE as i32,
            );
            let fref = cg.object_module.declare_func_in_func(rc_dec_id, fb.func);
            fb.ins().call(fref, &[env]);
            fb.ins().return_(&[]);
            fb.finalize(cg.object_module.target_config());
        }
        cg.object_module
            .define_function(destroy_id, &mut ctx)
            .map_err(|e| CodegenError::Module(e.to_string()))?;
        cg.object_module.clear_context(&mut ctx);
    }

    let promote_id = cg
        .object_module
        .declare_function("__finch_tbb_clwrap_promote", Linkage::Local, &hook_sig)
        .map_err(|e| CodegenError::Module(e.to_string()))?;
    {
        let mut ctx = cg.object_module.make_context();
        ctx.func.signature = hook_sig;
        let mut fb_ctx = FunctionBuilderContext::new();
        {
            let mut fb = FunctionBuilder::new(&mut ctx.func, &mut fb_ctx);
            let bb = fb.create_block();
            fb.append_block_params_for_function_params(bb);
            fb.switch_to_block(bb);
            fb.seal_block(bb);
            let payload = fb.block_params(bb)[0];
            let env = fb.ins().load(
                PTR_CLIF_TYPE,
                MemFlagsData::trusted(),
                payload,
                PTR_SIZE as i32,
            );
            let fref = cg
                .object_module
                .declare_func_in_func(make_shared_id, fb.func);
            fb.ins().call(fref, &[env]);
            fb.ins().return_(&[]);
            fb.finalize(cg.object_module.target_config());
        }
        cg.object_module
            .define_function(promote_id, &mut ctx)
            .map_err(|e| CodegenError::Module(e.to_string()))?;
        cg.object_module.clear_context(&mut ctx);
    }

    let desc_id = cg
        .object_module
        .declare_data("__finch_tbb_clwrap_desc", Linkage::Local, false, false)
        .map_err(|e| CodegenError::Module(e.to_string()))?;
    let mut bytes = vec![0u8; 72];
    bytes[0..8].copy_from_slice(&0x4649_4E43_485F_4357_u64.to_le_bytes()); // "FINCH_CW"
    bytes[8..16].copy_from_slice(&((OBJ_HEADER_SIZE + 2 * PTR_SIZE) as u64).to_le_bytes());
    bytes[16..24].copy_from_slice(&8_u64.to_le_bytes());
    bytes[24..32].copy_from_slice(&(OBJ_HEADER_SIZE as u64).to_le_bytes());
    bytes[32..40].copy_from_slice(&u64::from(TypeFlags::SHAREABLE.bits()).to_le_bytes());
    let mut dd = DataDescription::new();
    dd.set_align(8);
    dd.define(bytes.into_boxed_slice());
    let d_ref = cg.object_module.declare_func_in_data(destroy_id, &mut dd);
    dd.write_function_addr(48, d_ref);
    let p_ref = cg.object_module.declare_func_in_data(promote_id, &mut dd);
    dd.write_function_addr(64, p_ref);
    cg.object_module
        .define_data(desc_id, &dd)
        .map_err(|e| CodegenError::Module(e.to_string()))?;
    cg.tbb_closure_wrap_desc = Some(desc_id);
    Ok(desc_id)
}

/// Emits and caches a pointer-slot `RtUnaryThunk` / `RtBinaryThunk` adapter:
/// `(outcome: *mut u8, wrap_env: *mut u8, arg0: *mut u8, [arg1: *mut u8]) -> u8`.
fn ensure_tbb_slot_thunk(
    cg: &mut crate::lower::ModuleCodegen<'_>,
    params: &[MirType],
    ret: &MirType,
) -> Result<ClifFuncId, CodegenError> {
    let key = (params.to_vec(), ret.clone());
    if let Some(&id) = cg.tbb_slot_thunks.get(&key) {
        return Ok(id);
    }
    let idx = cg.tbb_slot_thunks.len();
    let call_conv = default_call_conv(cg.target);
    let mut sig = Signature::new(call_conv);
    sig.params.push(AbiParam::new(PTR_CLIF_TYPE)); // outcome
    sig.params.push(AbiParam::new(PTR_CLIF_TYPE)); // wrap_env
    for _ in params {
        sig.params.push(AbiParam::new(PTR_CLIF_TYPE)); // arg_ptr
    }
    sig.returns.push(AbiParam::new(types::I8)); // CallStatus

    let sym = format!("__finch_tbb_slot_thunk_{}_{idx}", params.len());
    let fid = cg
        .object_module
        .declare_function(&sym, Linkage::Local, &sig)
        .map_err(|e| CodegenError::Module(e.to_string()))?;

    let rc_inc_id = cg.ensure_known_runtime_import(symbols::RT_RC_INC)?;
    let rc_dec_id = cg.ensure_known_runtime_import(symbols::RT_RC_DEC_ACYCLIC)?;
    let (target_sig, _) = compute_indirect_sig(
        cg.mir,
        params,
        ret,
        true,
        FuncAbiMode::ThreeExit,
        &mut cg.layouts,
        cg.target,
    );
    let param_layouts: Vec<TypeLayout> = params
        .iter()
        .map(|p| cg.layouts.type_layout(cg.mir, p))
        .collect();

    let mut ctx = cg.object_module.make_context();
    ctx.func.signature = sig;
    let mut fb_ctx = FunctionBuilderContext::new();
    {
        let mut fb = FunctionBuilder::new(&mut ctx.func, &mut fb_ctx);
        let bb = fb.create_block();
        fb.append_block_params_for_function_params(bb);
        fb.switch_to_block(bb);
        fb.seal_block(bb);

        let bparams = fb.block_params(bb).to_vec();
        let outcome = bparams[0];
        let wrap_env = bparams[1];
        let fn_ptr = fb.ins().load(
            PTR_CLIF_TYPE,
            MemFlagsData::trusted(),
            wrap_env,
            OBJ_HEADER_SIZE as i32,
        );
        let orig_env = fb.ins().load(
            PTR_CLIF_TYPE,
            MemFlagsData::trusted(),
            wrap_env,
            (OBJ_HEADER_SIZE + PTR_SIZE) as i32,
        );
        // Retain `orig_env` for callee consumption before releasing our `+1` claim on `wrap_env`.
        let inc_ref = cg.object_module.declare_func_in_func(rc_inc_id, fb.func);
        fb.ins().call(inc_ref, &[orig_env]);
        let dec_ref = cg.object_module.declare_func_in_func(rc_dec_id, fb.func);
        fb.ins().call(dec_ref, &[wrap_env]);

        let mut call_args = Vec::with_capacity(2 + params.len());
        call_args.push(outcome);
        call_args.push(orig_env);
        for (i, layout) in param_layouts.iter().enumerate() {
            let arg_ptr = bparams[2 + i];
            match layout.repr {
                StorageRepr::ZeroSized => {}
                StorageRepr::Scalar(clif_ty) => {
                    let v = fb.ins().load(clif_ty, MemFlagsData::trusted(), arg_ptr, 0);
                    call_args.push(v);
                }
                StorageRepr::Memory { .. } => {
                    call_args.push(arg_ptr);
                }
            }
        }
        let sig_ref = fb.import_signature(target_sig);
        let call_inst = fb.ins().call_indirect(sig_ref, fn_ptr, &call_args);
        let status = fb.inst_results(call_inst)[0];
        fb.ins().return_(&[status]);
        fb.finalize(cg.object_module.target_config());
    }
    cg.object_module
        .define_function(fid, &mut ctx)
        .map_err(|e| CodegenError::Module(e.to_string()))?;
    cg.object_module.clear_context(&mut ctx);
    cg.tbb_slot_thunks.insert(key, fid);
    Ok(fid)
}

/// Packs a Finch `Closure { fn_ptr, env_ptr }` into `(thunk_fn_ptr, borrowed_env_ptr, opt_temp_wrap)`.
/// For nullary closures (`RtNullaryThunk`), passes `(fn_ptr, orig_env)` directly with `None`.
/// For unary/binary closures, wraps `(fn_ptr, orig_env)` in a temporary ARC wrapper object whose
/// `+1` caller claim must be released via `dec_temp_wraps` after the borrowing runtime call returns.
fn pack_tbb_closure(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    cl_lv: LoweredValue,
    cl_ty: &MirType,
    span: Span,
) -> Result<(Value, Value, Option<Value>), CodegenError> {
    let MirType::Closure { params, ret } = cl_ty else {
        return Err(CodegenError::InvalidMir {
            function: fl.mir_fn.symbol.clone(),
            message: format!("expected Closure argument for TBB runtime call, got {cl_ty:?}"),
            span,
        });
    };
    let LoweredValue::Addr { addr, .. } = cl_lv else {
        return Err(CodegenError::InvalidMir {
            function: fl.mir_fn.symbol.clone(),
            message: "TBB closure argument must be addressable 2-word pair".to_owned(),
            span,
        });
    };
    let fn_ptr = fb
        .ins()
        .load(PTR_CLIF_TYPE, MemFlagsData::trusted(), addr, 0);
    let orig_env = fb.ins().load(
        PTR_CLIF_TYPE,
        MemFlagsData::trusted(),
        addr,
        PTR_SIZE as i32,
    );
    let make_shared_ref = fl.runtime_func_ref(fb, symbols::RT_MAKE_SHARED)?;
    fb.ins().call(make_shared_ref, &[orig_env]);

    if params.is_empty() {
        return Ok((fn_ptr, orig_env, None));
    }

    let thunk_id = ensure_tbb_slot_thunk(fl.cg, params, ret)?;
    let thunk_fref = fl.func_ref(fb, thunk_id);
    let thunk_addr = fb.ins().func_addr(PTR_CLIF_TYPE, thunk_fref);
    let desc_id = ensure_tbb_closure_wrap_desc(fl.cg)?;
    let desc_gv = fl.cg.object_module.declare_data_in_func(desc_id, fb.func);
    let desc_ptr = fb.ins().symbol_value(PTR_CLIF_TYPE, desc_gv);

    let rc_inc_ref = fl.runtime_func_ref(fb, symbols::RT_RC_INC)?;
    fb.ins().call(rc_inc_ref, &[orig_env]);
    let alloc_ref = fl.runtime_func_ref(fb, symbols::RT_ALLOC_OBJ)?;
    let alloc_inst = fb.ins().call(alloc_ref, &[desc_ptr]);
    let wrap = fb.inst_results(alloc_inst)[0];
    fb.ins().store(
        MemFlagsData::trusted(),
        fn_ptr,
        wrap,
        OBJ_HEADER_SIZE as i32,
    );
    fb.ins().store(
        MemFlagsData::trusted(),
        orig_env,
        wrap,
        (OBJ_HEADER_SIZE + PTR_SIZE) as i32,
    );
    fb.ins().call(make_shared_ref, &[wrap]);
    Ok((thunk_addr, wrap, Some(wrap)))
}

fn dec_temp_wraps(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    wraps: &[Option<Value>],
) -> Result<(), CodegenError> {
    if wraps.iter().all(Option::is_none) {
        return Ok(());
    }
    let dec_ref = fl.runtime_func_ref(fb, symbols::RT_RC_DEC_ACYCLIC)?;
    for w in wraps.iter().flatten() {
        fb.ins().call(dec_ref, &[*w]);
    }
    Ok(())
}

fn ensure_tbb_cancel_body_thunk(
    cg: &mut crate::lower::ModuleCodegen<'_>,
) -> Result<ClifFuncId, CodegenError> {
    if let Some(id) = cg.tbb_cancel_body_thunk {
        return Ok(id);
    }
    let call_conv = default_call_conv(cg.target);
    let mut sig = Signature::new(call_conv);
    sig.params.push(AbiParam::new(PTR_CLIF_TYPE)); // ctx
    sig.returns.push(AbiParam::new(types::I8)); // CallStatus

    let fid = cg
        .object_module
        .declare_function("__finch_tbb_cancel_body_thunk", Linkage::Local, &sig)
        .map_err(|e| CodegenError::Module(e.to_string()))?;
    let rc_inc_id = cg.ensure_known_runtime_import(symbols::RT_RC_INC)?;
    let mut target_sig = Signature::new(call_conv);
    target_sig.params.push(AbiParam::new(PTR_CLIF_TYPE)); // outcome
    target_sig.params.push(AbiParam::new(PTR_CLIF_TYPE)); // env
    target_sig.returns.push(AbiParam::new(types::I8)); // CallStatus

    let mut ctx = cg.object_module.make_context();
    ctx.func.signature = sig;
    let mut fb_ctx = FunctionBuilderContext::new();
    {
        let mut fb = FunctionBuilder::new(&mut ctx.func, &mut fb_ctx);
        let bb = fb.create_block();
        fb.append_block_params_for_function_params(bb);
        fb.switch_to_block(bb);
        fb.seal_block(bb);
        let ctx_ptr = fb.block_params(bb)[0];
        let fn_ptr = fb
            .ins()
            .load(PTR_CLIF_TYPE, MemFlagsData::trusted(), ctx_ptr, 0);
        let env_ptr = fb
            .ins()
            .load(PTR_CLIF_TYPE, MemFlagsData::trusted(), ctx_ptr, 8);
        let outcome_ptr = fb
            .ins()
            .load(PTR_CLIF_TYPE, MemFlagsData::trusted(), ctx_ptr, 16);
        let inc_ref = cg.object_module.declare_func_in_func(rc_inc_id, fb.func);
        fb.ins().call(inc_ref, &[env_ptr]);
        let sig_ref = fb.import_signature(target_sig);
        let ci = fb
            .ins()
            .call_indirect(sig_ref, fn_ptr, &[outcome_ptr, env_ptr]);
        let st = fb.inst_results(ci)[0];
        fb.ins().return_(&[st]);
        fb.finalize(cg.object_module.target_config());
    }
    cg.object_module
        .define_function(fid, &mut ctx)
        .map_err(|e| CodegenError::Module(e.to_string()))?;
    cg.object_module.clear_context(&mut ctx);
    cg.tbb_cancel_body_thunk = Some(fid);
    Ok(fid)
}

fn ensure_tbb_accept_thunk(
    cg: &mut crate::lower::ModuleCodegen<'_>,
) -> Result<ClifFuncId, CodegenError> {
    if let Some(id) = cg.tbb_accept_thunk {
        return Ok(id);
    }
    let call_conv = default_call_conv(cg.target);
    let mut sig = Signature::new(call_conv);
    sig.params.push(AbiParam::new(PTR_CLIF_TYPE)); // listener_box
    sig.params.push(AbiParam::new(PTR_CLIF_TYPE)); // out_conn
    sig.returns.push(AbiParam::new(types::I8)); // CallStatus

    let fid = cg
        .object_module
        .declare_function("__finch_tbb_accept_thunk", Linkage::Local, &sig)
        .map_err(|e| CodegenError::Module(e.to_string()))?;
    let accept_id = cg.ensure_known_runtime_import("rt_finch_listener_accept")?;
    let rc_dec_id = cg.ensure_known_runtime_import(symbols::RT_RC_DEC_ACYCLIC)?;

    let mut ctx = cg.object_module.make_context();
    ctx.func.signature = sig;
    let mut fb_ctx = FunctionBuilderContext::new();
    {
        let mut fb = FunctionBuilder::new(&mut ctx.func, &mut fb_ctx);
        let bb = fb.create_block();
        fb.append_block_params_for_function_params(bb);
        fb.switch_to_block(bb);
        fb.seal_block(bb);
        let box_ptr = fb.block_params(bb)[0];
        let out_conn = fb.block_params(bb)[1];
        let raw_listener = fb.ins().load(
            PTR_CLIF_TYPE,
            MemFlagsData::trusted(),
            box_ptr,
            OBJ_HEADER_SIZE as i32,
        );
        let (_, out_sock) = FuncLowering::alloc_temp_slot(&mut fb, 8, 8);
        let (_, out_err) = FuncLowering::alloc_temp_slot(&mut fb, 8, 8);
        let zero64 = fb.ins().iconst(types::I64, 0);
        fb.ins().store(MemFlagsData::trusted(), zero64, out_sock, 0);
        fb.ins().store(MemFlagsData::trusted(), zero64, out_err, 0);
        let accept_ref = cg.object_module.declare_func_in_func(accept_id, fb.func);
        let ci = fb
            .ins()
            .call(accept_ref, &[raw_listener, out_sock, out_err]);
        let st_i32 = fb.inst_results(ci)[0];
        // `finch_io::STATUS_OK` is `-1` (`0..=3` are `IOERR_*` discriminants).
        let is_ok = fb.ins().icmp_imm_s(IntCC::Equal, st_i32, -1);
        let bb_ok = fb.create_block();
        let bb_err = fb.create_block();
        fb.ins().brif(is_ok, bb_ok, &[], bb_err, &[]);

        fb.switch_to_block(bb_ok);
        let sock = fb
            .ins()
            .load(PTR_CLIF_TYPE, MemFlagsData::trusted(), out_sock, 0);
        fb.ins().store(MemFlagsData::trusted(), sock, out_conn, 0);
        let ok_c = fb.ins().iconst(types::I8, CallStatus::Ok.as_u8() as i64);
        fb.ins().return_(&[ok_c]);

        fb.switch_to_block(bb_err);
        let emsg = fb
            .ins()
            .load(PTR_CLIF_TYPE, MemFlagsData::trusted(), out_err, 0);
        let dec_ref = cg.object_module.declare_func_in_func(rc_dec_id, fb.func);
        fb.ins().call(dec_ref, &[emsg]);
        let err_c = fb.ins().iconst(types::I8, CallStatus::Err.as_u8() as i64);
        fb.ins().return_(&[err_c]);

        fb.seal_all_blocks();
        fb.finalize(cg.object_module.target_config());
    }
    cg.object_module
        .define_function(fid, &mut ctx)
        .map_err(|e| CodegenError::Module(e.to_string()))?;
    cg.object_module.clear_context(&mut ctx);
    cg.tbb_accept_thunk = Some(fid);
    Ok(fid)
}

#[allow(clippy::too_many_arguments)]
fn finish_tbb_status_out_slot(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    status: Value,
    dest: Option<&Place>,
    dest_layout: &TypeLayout,
    out_slot: Value,
    ok_bb: Block,
    cancel_bb: Option<Block>,
    span: Span,
) -> Result<(), CodegenError> {
    let bb_ok_write = fb.create_block();
    let bb_cancel = fb.create_block();
    let is_ok = fb
        .ins()
        .icmp_imm_s(IntCC::Equal, status, CallStatus::Ok.as_u8() as i64);
    fb.ins().brif(is_ok, bb_ok_write, &[], bb_cancel, &[]);

    fb.switch_to_block(bb_ok_write);
    if let Some(place) = dest
        && dest_layout.size > 0
    {
        let lv = match dest_layout.repr {
            StorageRepr::ZeroSized => LoweredValue::ZeroSized,
            StorageRepr::Scalar(clif_ty) => {
                LoweredValue::Scalar(fb.ins().load(clif_ty, MemFlagsData::trusted(), out_slot, 0))
            }
            StorageRepr::Memory { size, align } => LoweredValue::Addr {
                addr: out_slot,
                size,
                align,
            },
        };
        fl.write_place(fb, place, lv, span)?;
    }
    fb.ins().jump(ok_bb, &[]);

    fb.switch_to_block(bb_cancel);
    if let Some(cb) = cancel_bb {
        fb.ins().jump(cb, &[]);
    } else {
        fb.ins().trap(TRAP_INVALID_CALL_STATUS);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn lower_tbb_runtime_call(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    name: &str,
    lowered_args: &[(LoweredValue, MirType)],
    dest: Option<&Place>,
    dest_ty: &MirType,
    dest_layout: &TypeLayout,
    ok_bb: Block,
    cancel_bb: Option<Block>,
    span: Span,
) -> Result<bool, CodegenError> {
    match name {
        symbols::RT_STREAM_CURSOR_NEXT if lowered_args.len() == 1 => {
            let cur = fl.expect_scalar(lowered_args[0].0, "rt_stream_cursor_next cur", span)?;
            let elem_ty = if let MirType::Enum(eid) = *dest_ty {
                fl.cg
                    .layouts
                    .enum_layout(fl.cg.mir, eid)
                    .variant_by_tag(1)
                    .and_then(|v| v.fields.first())
                    .map_or(MirType::Void, |f| f.ty.clone())
            } else {
                MirType::Void
            };
            let elem_layout = fl.type_layout(&elem_ty);
            let (_, has_addr) = FuncLowering::alloc_temp_slot(fb, 8, 8);
            let (_, elem_addr) = FuncLowering::alloc_temp_slot(
                fb,
                elem_layout.size.max(8),
                elem_layout.align.max(8),
            );
            let zero64 = fb.ins().iconst(types::I64, 0);
            fb.ins().store(MemFlagsData::trusted(), zero64, has_addr, 0);
            fb.ins()
                .store(MemFlagsData::trusted(), zero64, elem_addr, 0);
            let fref = fl.runtime_func_ref(fb, symbols::RT_STREAM_CURSOR_NEXT)?;
            let ci = fb.ins().call(fref, &[cur, has_addr, elem_addr]);
            let status = fb.inst_results(ci)[0];

            let bb_ok_opt = fb.create_block();
            let bb_cancel = fb.create_block();
            let is_ok = fb
                .ins()
                .icmp_imm_s(IntCC::Equal, status, CallStatus::Ok.as_u8() as i64);
            fb.ins().brif(is_ok, bb_ok_opt, &[], bb_cancel, &[]);

            fb.switch_to_block(bb_ok_opt);
            let has_i8 = fb
                .ins()
                .load(types::I8, MemFlagsData::trusted(), has_addr, 0);
            write_optional_enum_dest(
                fl,
                fb,
                dest,
                dest_ty,
                dest_layout,
                has_i8,
                elem_addr,
                &elem_layout,
                span,
            )?;
            fb.ins().jump(ok_bb, &[]);

            fb.switch_to_block(bb_cancel);
            if let Some(cb) = cancel_bb {
                fb.ins().jump(cb, &[]);
            } else {
                fb.ins().trap(TRAP_INVALID_CALL_STATUS);
            }
            Ok(true)
        }

        symbols::RT_STREAM_FROM_ARRAY if lowered_args.len() == 1 => {
            let arr = fl.expect_scalar(lowered_args[0].0, "rt_stream_from_array arr", span)?;
            let elem_ty = stream_or_array_elem(&lowered_args[0].1);
            let ops = elem_ops_ptr(fl, fb, &elem_ty, span)?;
            let fref = fl.runtime_func_ref(fb, symbols::RT_STREAM_FROM_ARRAY)?;
            let ci = fb.ins().call(fref, &[arr, ops]);
            let res: Vec<Value> = fb.inst_results(ci).to_vec();
            write_direct_call_dest(fl, fb, dest, dest_layout, &res, None, span)?;
            fb.ins().jump(ok_bb, &[]);
            Ok(true)
        }

        symbols::RT_STREAM_FROM_SET if lowered_args.len() == 1 => {
            let set = fl.expect_scalar(lowered_args[0].0, "rt_stream_from_set set", span)?;
            let elem_ty = stream_or_array_elem(&lowered_args[0].1);
            let sops = set_ops_ptr(fl, fb, &elem_ty, span)?;
            let eops = elem_ops_ptr(fl, fb, &elem_ty, span)?;
            let fref = fl.runtime_func_ref(fb, symbols::RT_STREAM_FROM_SET)?;
            let ci = fb.ins().call(fref, &[set, sops, eops]);
            let res: Vec<Value> = fb.inst_results(ci).to_vec();
            write_direct_call_dest(fl, fb, dest, dest_layout, &res, None, span)?;
            fb.ins().jump(ok_bb, &[]);
            Ok(true)
        }

        symbols::RT_STREAM_MAP if lowered_args.len() == 2 => {
            let up = fl.expect_scalar(lowered_args[0].0, "rt_stream_map up", span)?;
            let in_ty = stream_or_array_elem(&lowered_args[0].1);
            let out_ty = stream_or_array_elem(dest_ty);
            let in_ops = elem_ops_ptr(fl, fb, &in_ty, span)?;
            let out_ops = elem_ops_ptr(fl, fb, &out_ty, span)?;
            let (fn_p, env_p, wrap) =
                pack_tbb_closure(fl, fb, lowered_args[1].0, &lowered_args[1].1, span)?;
            let fref = fl.runtime_func_ref(fb, symbols::RT_STREAM_MAP)?;
            let ci = fb.ins().call(fref, &[up, fn_p, env_p, in_ops, out_ops]);
            let res: Vec<Value> = fb.inst_results(ci).to_vec();
            dec_temp_wraps(fl, fb, &[wrap])?;
            write_direct_call_dest(fl, fb, dest, dest_layout, &res, None, span)?;
            fb.ins().jump(ok_bb, &[]);
            Ok(true)
        }

        symbols::RT_STREAM_FILTER if lowered_args.len() == 2 => {
            let up = fl.expect_scalar(lowered_args[0].0, "rt_stream_filter up", span)?;
            let elem_ty = stream_or_array_elem(&lowered_args[0].1);
            let ops = elem_ops_ptr(fl, fb, &elem_ty, span)?;
            let (fn_p, env_p, wrap) =
                pack_tbb_closure(fl, fb, lowered_args[1].0, &lowered_args[1].1, span)?;
            let fref = fl.runtime_func_ref(fb, symbols::RT_STREAM_FILTER)?;
            let ci = fb.ins().call(fref, &[up, fn_p, env_p, ops]);
            let res: Vec<Value> = fb.inst_results(ci).to_vec();
            dec_temp_wraps(fl, fb, &[wrap])?;
            write_direct_call_dest(fl, fb, dest, dest_layout, &res, None, span)?;
            fb.ins().jump(ok_bb, &[]);
            Ok(true)
        }

        symbols::RT_STREAM_CHAIN | symbols::RT_STREAM_MERGE_TWO if lowered_args.len() == 2 => {
            let a = fl.expect_scalar(lowered_args[0].0, "stream combine a", span)?;
            let b = fl.expect_scalar(lowered_args[1].0, "stream combine b", span)?;
            let elem_ty = stream_or_array_elem(dest_ty);
            let ops = elem_ops_ptr(fl, fb, &elem_ty, span)?;
            let fref = fl.runtime_func_ref(fb, name)?;
            let ci = fb.ins().call(fref, &[a, b, ops]);
            let res: Vec<Value> = fb.inst_results(ci).to_vec();
            write_direct_call_dest(fl, fb, dest, dest_layout, &res, None, span)?;
            fb.ins().jump(ok_bb, &[]);
            Ok(true)
        }

        symbols::RT_STREAM_MERGE_ARRAY if lowered_args.len() == 1 => {
            let arr = fl.expect_scalar(lowered_args[0].0, "rt_stream_merge_array arr", span)?;
            let elem_ty = stream_or_array_elem(dest_ty);
            let ops = elem_ops_ptr(fl, fb, &elem_ty, span)?;
            let fref = fl.runtime_func_ref(fb, symbols::RT_STREAM_MERGE_ARRAY)?;
            let ci = fb.ins().call(fref, &[arr, ops]);
            let res: Vec<Value> = fb.inst_results(ci).to_vec();
            write_direct_call_dest(fl, fb, dest, dest_layout, &res, None, span)?;
            fb.ins().jump(ok_bb, &[]);
            Ok(true)
        }

        symbols::RT_STREAM_ZIP if lowered_args.len() == 2 => {
            let a = fl.expect_scalar(lowered_args[0].0, "rt_stream_zip a", span)?;
            let b = fl.expect_scalar(lowered_args[1].0, "rt_stream_zip b", span)?;
            let a_ty = stream_or_array_elem(&lowered_args[0].1);
            let b_ty = stream_or_array_elem(&lowered_args[1].1);
            let pair_ty = stream_or_array_elem(dest_ty);
            let a_ops = elem_ops_ptr(fl, fb, &a_ty, span)?;
            let b_ops = elem_ops_ptr(fl, fb, &b_ty, span)?;
            let pair_ops = elem_ops_ptr(fl, fb, &pair_ty, span)?;
            let a_layout = fl.type_layout(&a_ty);
            let b_layout = fl.type_layout(&b_ty);
            let b_off = align_up(a_layout.size, b_layout.align.max(1));
            let b_off_v = fb.ins().iconst(types::I64, b_off as i64);
            let fref = fl.runtime_func_ref(fb, symbols::RT_STREAM_ZIP)?;
            let ci = fb
                .ins()
                .call(fref, &[a, b, a_ops, b_ops, pair_ops, b_off_v]);
            let res: Vec<Value> = fb.inst_results(ci).to_vec();
            write_direct_call_dest(fl, fb, dest, dest_layout, &res, None, span)?;
            fb.ins().jump(ok_bb, &[]);
            Ok(true)
        }

        symbols::RT_STREAM_BATCHED if lowered_args.len() == 3 => {
            let up = fl.expect_scalar(lowered_args[0].0, "rt_stream_batched up", span)?;
            let max_sz = fl.expect_scalar(lowered_args[1].0, "rt_stream_batched size", span)?;
            let flush_ms = fl.expect_scalar(lowered_args[2].0, "rt_stream_batched flush", span)?;
            let elem_ty = stream_or_array_elem(&lowered_args[0].1);
            let ops = elem_ops_ptr(fl, fb, &elem_ty, span)?;
            let is_cyc = fb.ins().iconst(
                types::I8,
                i64::from(u8::from(elem_ty.reaches_cycle(fl.cg.mir))),
            );
            let fref = fl.runtime_func_ref(fb, symbols::RT_STREAM_BATCHED)?;
            let ci = fb.ins().call(fref, &[up, max_sz, flush_ms, ops, is_cyc]);
            let res: Vec<Value> = fb.inst_results(ci).to_vec();
            write_direct_call_dest(fl, fb, dest, dest_layout, &res, None, span)?;
            fb.ins().jump(ok_bb, &[]);
            Ok(true)
        }

        symbols::RT_STREAM_BUFFER if lowered_args.len() == 2 => {
            let up = fl.expect_scalar(lowered_args[0].0, "rt_stream_buffer up", span)?;
            let cap = fl.expect_scalar(lowered_args[1].0, "rt_stream_buffer cap", span)?;
            let elem_ty = stream_or_array_elem(&lowered_args[0].1);
            let ops = elem_ops_ptr(fl, fb, &elem_ty, span)?;
            let fref = fl.runtime_func_ref(fb, symbols::RT_STREAM_BUFFER)?;
            let ci = fb.ins().call(fref, &[up, cap, ops]);
            let res: Vec<Value> = fb.inst_results(ci).to_vec();
            write_direct_call_dest(fl, fb, dest, dest_layout, &res, None, span)?;
            fb.ins().jump(ok_bb, &[]);
            Ok(true)
        }

        symbols::RT_STREAM_LATEST if lowered_args.len() == 1 => {
            let up = fl.expect_scalar(lowered_args[0].0, "rt_stream_latest up", span)?;
            let elem_ty = stream_or_array_elem(&lowered_args[0].1);
            let ops = elem_ops_ptr(fl, fb, &elem_ty, span)?;
            let fref = fl.runtime_func_ref(fb, symbols::RT_STREAM_LATEST)?;
            let ci = fb.ins().call(fref, &[up, ops]);
            let res: Vec<Value> = fb.inst_results(ci).to_vec();
            write_direct_call_dest(fl, fb, dest, dest_layout, &res, None, span)?;
            fb.ins().jump(ok_bb, &[]);
            Ok(true)
        }

        symbols::RT_STREAM_PAR_MAP if lowered_args.len() == 5 => {
            let up = fl.expect_scalar(lowered_args[0].0, "rt_stream_par_map up", span)?;
            let limit = fl.expect_scalar(lowered_args[1].0, "rt_stream_par_map limit", span)?;
            let max_in = fl.expect_scalar(lowered_args[2].0, "rt_stream_par_map max", span)?;
            let ordered = fl.expect_scalar(lowered_args[3].0, "rt_stream_par_map ordered", span)?;
            let in_ty = stream_or_array_elem(&lowered_args[0].1);
            let out_ty = stream_or_array_elem(dest_ty);
            let in_ops = elem_ops_ptr(fl, fb, &in_ty, span)?;
            let out_ops = elem_ops_ptr(fl, fb, &out_ty, span)?;
            let (fn_p, env_p, wrap) =
                pack_tbb_closure(fl, fb, lowered_args[4].0, &lowered_args[4].1, span)?;
            let fref = fl.runtime_func_ref(fb, symbols::RT_STREAM_PAR_MAP)?;
            let ci = fb.ins().call(
                fref,
                &[up, limit, max_in, ordered, fn_p, env_p, in_ops, out_ops],
            );
            let res: Vec<Value> = fb.inst_results(ci).to_vec();
            dec_temp_wraps(fl, fb, &[wrap])?;
            write_direct_call_dest(fl, fb, dest, dest_layout, &res, None, span)?;
            fb.ins().jump(ok_bb, &[]);
            Ok(true)
        }

        symbols::RT_STREAM_TO_ARRAY if lowered_args.len() == 1 => {
            let up = fl.expect_scalar(lowered_args[0].0, "rt_stream_to_array up", span)?;
            let elem_ty = stream_or_array_elem(&lowered_args[0].1);
            let ops = elem_ops_ptr(fl, fb, &elem_ty, span)?;
            let is_cyc = fb.ins().iconst(
                types::I8,
                i64::from(u8::from(elem_ty.reaches_cycle(fl.cg.mir))),
            );
            let (_, out_slot) = FuncLowering::alloc_temp_slot(fb, PTR_SIZE, PTR_ALIGN);
            let zero = fb.ins().iconst(PTR_CLIF_TYPE, 0);
            fb.ins().store(MemFlagsData::trusted(), zero, out_slot, 0);
            let fref = fl.runtime_func_ref(fb, symbols::RT_STREAM_TO_ARRAY)?;
            let ci = fb.ins().call(fref, &[up, ops, is_cyc, out_slot]);
            let status = fb.inst_results(ci)[0];
            finish_tbb_status_out_slot(
                fl,
                fb,
                status,
                dest,
                dest_layout,
                out_slot,
                ok_bb,
                cancel_bb,
                span,
            )?;
            Ok(true)
        }

        symbols::RT_STREAM_PAR_EACH | symbols::RT_ARRAY_PAR_EACH if lowered_args.len() == 3 => {
            let src = fl.expect_scalar(lowered_args[0].0, "par_each src", span)?;
            let limit = fl.expect_scalar(lowered_args[1].0, "par_each limit", span)?;
            let in_ty = stream_or_array_elem(&lowered_args[0].1);
            let ops = elem_ops_ptr(fl, fb, &in_ty, span)?;
            let (fn_p, env_p, wrap) =
                pack_tbb_closure(fl, fb, lowered_args[2].0, &lowered_args[2].1, span)?;
            let fref = fl.runtime_func_ref(fb, name)?;
            let ci = fb.ins().call(fref, &[src, limit, fn_p, env_p, ops]);
            let status = fb.inst_results(ci)[0];
            dec_temp_wraps(fl, fb, &[wrap])?;
            dispatch_status_only(fb, status, ok_bb, None, cancel_bb);
            Ok(true)
        }

        symbols::RT_STREAM_PAR_REDUCE | symbols::RT_ARRAY_PAR_REDUCE if lowered_args.len() == 5 => {
            let src = fl.expect_scalar(lowered_args[0].0, "par_reduce src", span)?;
            let limit = fl.expect_scalar(lowered_args[1].0, "par_reduce limit", span)?;
            let in_ty = stream_or_array_elem(&lowered_args[0].1);
            let in_ops = elem_ops_ptr(fl, fb, &in_ty, span)?;
            let acc_ops = elem_ops_ptr(fl, fb, dest_ty, span)?;
            let (id_fn, id_env, w0) =
                pack_tbb_closure(fl, fb, lowered_args[2].0, &lowered_args[2].1, span)?;
            let (fold_fn, fold_env, w1) =
                pack_tbb_closure(fl, fb, lowered_args[3].0, &lowered_args[3].1, span)?;
            let (merge_fn, merge_env, w2) =
                pack_tbb_closure(fl, fb, lowered_args[4].0, &lowered_args[4].1, span)?;
            let (_, out_slot) = FuncLowering::alloc_temp_slot(
                fb,
                dest_layout.size.max(8),
                dest_layout.align.max(8),
            );
            let zero64 = fb.ins().iconst(types::I64, 0);
            fb.ins().store(MemFlagsData::trusted(), zero64, out_slot, 0);
            let fref = fl.runtime_func_ref(fb, name)?;
            let ci = fb.ins().call(
                fref,
                &[
                    src, limit, id_fn, id_env, fold_fn, fold_env, merge_fn, merge_env, in_ops,
                    acc_ops, out_slot,
                ],
            );
            let status = fb.inst_results(ci)[0];
            dec_temp_wraps(fl, fb, &[w0, w1, w2])?;
            finish_tbb_status_out_slot(
                fl,
                fb,
                status,
                dest,
                dest_layout,
                out_slot,
                ok_bb,
                cancel_bb,
                span,
            )?;
            Ok(true)
        }

        symbols::RT_STREAM_WORKLIST if lowered_args.len() == 4 || lowered_args.len() == 5 => {
            let seeds = fl.expect_scalar(lowered_args[0].0, "worklist seeds", span)?;
            let limit = fl.expect_scalar(lowered_args[1].0, "worklist limit", span)?;
            let max_in = fl.expect_scalar(lowered_args[2].0, "worklist max", span)?;
            let item_ty = stream_or_array_elem(&lowered_args[0].1);
            let out_ty = stream_or_array_elem(dest_ty);
            let item_ops = elem_ops_ptr(fl, fb, &item_ty, span)?;
            let out_ops = elem_ops_ptr(fl, fb, &out_ty, span)?;
            let (key_fn, key_env, key_sops, w_key, worker_idx) = if lowered_args.len() == 5 {
                let (kf, ke, wk) =
                    pack_tbb_closure(fl, fb, lowered_args[3].0, &lowered_args[3].1, span)?;
                let key_ty = match &lowered_args[3].1 {
                    MirType::Closure { ret, .. } => (**ret).clone(),
                    _ => MirType::i64(),
                };
                let ks = set_ops_ptr(fl, fb, &key_ty, span)?;
                (kf, ke, ks, wk, 4)
            } else {
                let null = fb.ins().iconst(PTR_CLIF_TYPE, 0);
                (null, null, null, None, 3)
            };
            let (worker_fn, worker_env, w_worker) = pack_tbb_closure(
                fl,
                fb,
                lowered_args[worker_idx].0,
                &lowered_args[worker_idx].1,
                span,
            )?;
            let fref = fl.runtime_func_ref(fb, symbols::RT_STREAM_WORKLIST)?;
            let ci = fb.ins().call(
                fref,
                &[
                    seeds, limit, max_in, key_fn, key_env, key_sops, worker_fn, worker_env,
                    item_ops, out_ops,
                ],
            );
            let res: Vec<Value> = fb.inst_results(ci).to_vec();
            dec_temp_wraps(fl, fb, &[w_key, w_worker])?;
            write_direct_call_dest(fl, fb, dest, dest_layout, &res, None, span)?;
            fb.ins().jump(ok_bb, &[]);
            Ok(true)
        }

        symbols::RT_FEEDER_PUSH if lowered_args.len() == 2 => {
            let feeder = fl.expect_scalar(lowered_args[0].0, "rt_feeder_push feeder", span)?;
            let item_ptr = spill_value_to_ptr(fl, fb, lowered_args[1].0, &lowered_args[1].1);
            let fref = fl.runtime_func_ref(fb, symbols::RT_FEEDER_PUSH)?;
            let ci = fb.ins().call(fref, &[feeder, item_ptr]);
            let res: Vec<Value> = fb.inst_results(ci).to_vec();
            write_direct_call_dest(fl, fb, dest, dest_layout, &res, None, span)?;
            fb.ins().jump(ok_bb, &[]);
            Ok(true)
        }

        symbols::RT_ARRAY_PAR_MAP if lowered_args.len() == 4 => {
            let arr = fl.expect_scalar(lowered_args[0].0, "rt_array_par_map arr", span)?;
            let limit = fl.expect_scalar(lowered_args[1].0, "rt_array_par_map limit", span)?;
            let ordered = fl.expect_scalar(lowered_args[2].0, "rt_array_par_map ordered", span)?;
            let in_ty = stream_or_array_elem(&lowered_args[0].1);
            let out_ty = stream_or_array_elem(dest_ty);
            let in_ops = elem_ops_ptr(fl, fb, &in_ty, span)?;
            let out_ops = elem_ops_ptr(fl, fb, &out_ty, span)?;
            let is_cyc = fb.ins().iconst(
                types::I8,
                i64::from(u8::from(out_ty.reaches_cycle(fl.cg.mir))),
            );
            let (fn_p, env_p, wrap) =
                pack_tbb_closure(fl, fb, lowered_args[3].0, &lowered_args[3].1, span)?;
            let (_, out_slot) = FuncLowering::alloc_temp_slot(fb, PTR_SIZE, PTR_ALIGN);
            let zero = fb.ins().iconst(PTR_CLIF_TYPE, 0);
            fb.ins().store(MemFlagsData::trusted(), zero, out_slot, 0);
            let fref = fl.runtime_func_ref(fb, symbols::RT_ARRAY_PAR_MAP)?;
            let ci = fb.ins().call(
                fref,
                &[
                    arr, limit, ordered, fn_p, env_p, in_ops, out_ops, is_cyc, out_slot,
                ],
            );
            let status = fb.inst_results(ci)[0];
            dec_temp_wraps(fl, fb, &[wrap])?;
            finish_tbb_status_out_slot(
                fl,
                fb,
                status,
                dest,
                dest_layout,
                out_slot,
                ok_bb,
                cancel_bb,
                span,
            )?;
            Ok(true)
        }

        symbols::RT_TASKS_PAR_RACE if lowered_args.len() == 2 => {
            let out_ops = elem_ops_ptr(fl, fb, dest_ty, span)?;
            let (fa, ea, wa) =
                pack_tbb_closure(fl, fb, lowered_args[0].0, &lowered_args[0].1, span)?;
            let (fb_fn, eb, wb) =
                pack_tbb_closure(fl, fb, lowered_args[1].0, &lowered_args[1].1, span)?;
            let (_, out_slot) = FuncLowering::alloc_temp_slot(
                fb,
                dest_layout.size.max(8),
                dest_layout.align.max(8),
            );
            let zero64 = fb.ins().iconst(types::I64, 0);
            fb.ins().store(MemFlagsData::trusted(), zero64, out_slot, 0);
            let fref = fl.runtime_func_ref(fb, symbols::RT_TASKS_PAR_RACE)?;
            let ci = fb.ins().call(fref, &[fa, ea, fb_fn, eb, out_ops, out_slot]);
            let status = fb.inst_results(ci)[0];
            dec_temp_wraps(fl, fb, &[wa, wb])?;
            finish_tbb_status_out_slot(
                fl,
                fb,
                status,
                dest,
                dest_layout,
                out_slot,
                ok_bb,
                cancel_bb,
                span,
            )?;
            Ok(true)
        }

        symbols::RT_TASKS_WITH_CANCELLATION_RUN
            if lowered_args.len() == 2 && matches!(lowered_args[1].1, MirType::Closure { .. }) =>
        {
            let token = fl.expect_scalar(lowered_args[0].0, "withCancellation token", span)?;
            let MirType::Closure {
                ret: inner_ret_ty, ..
            } = &lowered_args[1].1
            else {
                return Ok(false);
            };
            let LoweredValue::Addr { addr: cl_addr, .. } = lowered_args[1].0 else {
                return Err(CodegenError::InvalidMir {
                    function: fl.mir_fn.symbol.clone(),
                    message: "withCancellation closure must be addressable".to_owned(),
                    span,
                });
            };
            let fn_ptr = fb
                .ins()
                .load(PTR_CLIF_TYPE, MemFlagsData::trusted(), cl_addr, 0);
            let env_ptr = fb.ins().load(
                PTR_CLIF_TYPE,
                MemFlagsData::trusted(),
                cl_addr,
                PTR_SIZE as i32,
            );
            let inner_layout = fl.type_layout(inner_ret_ty);
            let outcome_total = align_up(OUTCOME_HEADER_SIZE + inner_layout.size.max(8), 16);
            let (_, outcome_addr) = FuncLowering::alloc_temp_slot(fb, outcome_total, 16);
            let zero64 = fb.ins().iconst(types::I64, 0);
            fb.ins()
                .store(MemFlagsData::trusted(), zero64, outcome_addr, 0);
            fb.ins()
                .store(MemFlagsData::trusted(), zero64, outcome_addr, 8);
            let (_, ctx_addr) = FuncLowering::alloc_temp_slot(fb, 24, 8);
            fb.ins().store(MemFlagsData::trusted(), fn_ptr, ctx_addr, 0);
            fb.ins()
                .store(MemFlagsData::trusted(), env_ptr, ctx_addr, 8);
            fb.ins()
                .store(MemFlagsData::trusted(), outcome_addr, ctx_addr, 16);

            let thunk_id = ensure_tbb_cancel_body_thunk(fl.cg)?;
            let thunk_fref = fl.func_ref(fb, thunk_id);
            let thunk_addr = fb.ins().func_addr(PTR_CLIF_TYPE, thunk_fref);
            let fref = fl.runtime_func_ref(fb, symbols::RT_TASKS_WITH_CANCELLATION_RUN)?;
            let ci = fb.ins().call(fref, &[token, thunk_addr, ctx_addr]);
            let code = fb.inst_results(ci)[0];

            let (_, tmp_dest) = FuncLowering::alloc_temp_slot(
                fb,
                dest_layout.size.max(8),
                dest_layout.align.max(8),
            );
            let bb_completed = fb.create_block();
            let bb_cancelled = fb.create_block();
            let bb_ancestor = fb.create_block();
            let mut sw = Switch::new();
            sw.set_entry(
                u128::from(finch_abi::tbb::with_cancellation_status::COMPLETED),
                bb_completed,
            );
            sw.set_entry(
                u128::from(finch_abi::tbb::with_cancellation_status::CANCELLED_BY_HANDLE),
                bb_cancelled,
            );
            sw.emit(fb, code, bb_ancestor);

            fb.switch_to_block(bb_ancestor);
            if let Some(cb) = cancel_bb {
                fb.ins().jump(cb, &[]);
            } else {
                fb.ins().trap(TRAP_INVALID_CALL_STATUS);
            }

            if let Some(place) = dest
                && let MirType::Enum(out_res_eid) = *dest_ty
            {
                let out_el = fl.cg.layouts.enum_layout(fl.cg.mir, out_res_eid).clone();
                let ce_ty = out_el
                    .variant_by_tag(1)
                    .and_then(|v| v.fields.first())
                    .map(|f| f.ty.clone());
                let ce_el = match ce_ty {
                    Some(MirType::Enum(eid)) => {
                        Some(fl.cg.layouts.enum_layout(fl.cg.mir, eid).clone())
                    }
                    _ => None,
                };
                let cancelled_tag = ce_el
                    .as_ref()
                    .and_then(|el| el.variants.iter().find(|v| v.fields.is_empty()))
                    .map_or(0, |v| v.tag);
                let op_tag = ce_el
                    .as_ref()
                    .and_then(|el| el.variants.iter().find(|v| !v.fields.is_empty()))
                    .map_or(1, |v| v.tag);
                let bb_write = fb.create_block();

                fb.switch_to_block(bb_cancelled);
                let err_tag_c = fb.ins().iconst(types::I32, 1);
                fb.ins().store(
                    MemFlagsData::trusted(),
                    err_tag_c,
                    tmp_dest,
                    out_el.tag_offset as i32,
                );
                if let Some(cel) = &ce_el {
                    let ce_dst = fb.ins().iadd_imm_s(tmp_dest, out_el.payload_offset as i64);
                    let canc_c = fb.ins().iconst(types::I32, cancelled_tag as i64);
                    fb.ins().store(
                        MemFlagsData::trusted(),
                        canc_c,
                        ce_dst,
                        cel.tag_offset as i32,
                    );
                }
                fb.ins().jump(bb_write, &[]);

                fb.switch_to_block(bb_completed);
                let inner_res_addr = fb
                    .ins()
                    .iadd_imm_s(outcome_addr, OUTCOME_HEADER_SIZE as i64);
                if let MirType::Enum(in_eid) = inner_ret_ty.as_ref() {
                    let in_el = fl.cg.layouts.enum_layout(fl.cg.mir, *in_eid).clone();
                    let in_tag = fb.ins().load(
                        types::I32,
                        MemFlagsData::trusted(),
                        inner_res_addr,
                        in_el.tag_offset as i32,
                    );
                    let is_ok = fb.ins().icmp_imm_s(IntCC::Equal, in_tag, 0);
                    let bb_inner_ok = fb.create_block();
                    let bb_inner_err = fb.create_block();
                    fb.ins().brif(is_ok, bb_inner_ok, &[], bb_inner_err, &[]);

                    fb.switch_to_block(bb_inner_ok);
                    let ok_tag_c = fb.ins().iconst(types::I32, 0);
                    fb.ins().store(
                        MemFlagsData::trusted(),
                        ok_tag_c,
                        tmp_dest,
                        out_el.tag_offset as i32,
                    );
                    if let Some(ok_f) = in_el.variant_by_tag(0).and_then(|v| v.fields.first())
                        && ok_f.size > 0
                    {
                        let src = fb
                            .ins()
                            .iadd_imm_s(inner_res_addr, in_el.payload_offset as i64);
                        let dst = fb.ins().iadd_imm_s(tmp_dest, out_el.payload_offset as i64);
                        emit_memcpy(fb, dst, src, ok_f.size, ok_f.align);
                    }
                    fb.ins().jump(bb_write, &[]);

                    fb.switch_to_block(bb_inner_err);
                    let err_tag_c2 = fb.ins().iconst(types::I32, 1);
                    fb.ins().store(
                        MemFlagsData::trusted(),
                        err_tag_c2,
                        tmp_dest,
                        out_el.tag_offset as i32,
                    );
                    if let Some(cel) = &ce_el {
                        let ce_dst = fb.ins().iadd_imm_s(tmp_dest, out_el.payload_offset as i64);
                        let op_c = fb.ins().iconst(types::I32, op_tag as i64);
                        fb.ins().store(
                            MemFlagsData::trusted(),
                            op_c,
                            ce_dst,
                            cel.tag_offset as i32,
                        );
                        if let Some(err_f) = in_el.variant_by_tag(1).and_then(|v| v.fields.first())
                            && err_f.size > 0
                        {
                            let src = fb
                                .ins()
                                .iadd_imm_s(inner_res_addr, in_el.payload_offset as i64);
                            let dst = fb.ins().iadd_imm_s(ce_dst, cel.payload_offset as i64);
                            emit_memcpy(fb, dst, src, err_f.size, err_f.align);
                        }
                    }
                    fb.ins().jump(bb_write, &[]);
                } else {
                    fb.ins().jump(bb_write, &[]);
                }

                fb.switch_to_block(bb_write);
                fl.write_place(
                    fb,
                    place,
                    LoweredValue::Addr {
                        addr: tmp_dest,
                        size: dest_layout.size,
                        align: dest_layout.align,
                    },
                    span,
                )?;
            } else {
                fb.switch_to_block(bb_cancelled);
                fb.ins().jump(ok_bb, &[]);
                fb.switch_to_block(bb_completed);
            }
            fb.ins().jump(ok_bb, &[]);
            Ok(true)
        }

        symbols::RT_LISTENER_CONNECTIONS_STREAM if lowered_args.len() == 1 => {
            let box_ptr = fl.expect_scalar(lowered_args[0].0, "listener.connections box", span)?;
            let elem_ty = stream_or_array_elem(dest_ty);
            let ops = elem_ops_ptr(fl, fb, &elem_ty, span)?;
            let thunk_id = ensure_tbb_accept_thunk(fl.cg)?;
            let thunk_fref = fl.func_ref(fb, thunk_id);
            let thunk_addr = fb.ins().func_addr(PTR_CLIF_TYPE, thunk_fref);
            let fref = fl.runtime_func_ref(fb, symbols::RT_LISTENER_CONNECTIONS_STREAM)?;
            let ci = fb.ins().call(fref, &[box_ptr, thunk_addr, ops]);
            let res: Vec<Value> = fb.inst_results(ci).to_vec();
            write_direct_call_dest(fl, fb, dest, dest_layout, &res, None, span)?;
            fb.ins().jump(ok_bb, &[]);
            Ok(true)
        }

        _ => Ok(false),
    }
}
