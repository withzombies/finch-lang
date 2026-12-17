//! MIR [`Terminator`] lowering: `Goto`, `SwitchInt`, `Return`, `PropagateError`,
//! `PropagateCancel`, `Trap`, `Unreachable`, and direct/indirect/witness/runtime/foreign
//! `Call` (supporting both direct leaf ABI and 3-exit `Ok | Err | Cancel` ABI).

use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{InstBuilder, MemFlagsData, TrapCode, Value, types};
use cranelift_frontend::{FunctionBuilder, Switch};
use cranelift_module::Module;
use finch_abi::{
    CallStatus, OUTCOME_FLAG_PAYLOAD_INITIALIZED, OUTCOME_FLAGS_OFFSET, OUTCOME_HEADER_SIZE,
    OUTCOME_PAYLOAD_SIZE_OFFSET, OUTCOME_STATUS_OFFSET, symbols,
};
use finch_diagnostics::Span;
use finch_mir::{
    BlockId, LocalId, MirCallee, MirType, Operand, Place, Terminator, TerminatorKind, TrapReason,
};

use crate::abi::{FuncAbiMode, OutcomeAllocation, compute_indirect_sig};
use crate::descriptors::WITNESS_METHODS_OFFSET;
use crate::error::CodegenError;
use crate::layout::{PTR_CLIF_TYPE, PTR_SIZE, StorageRepr, align_up};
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

    // Evaluate all user arguments left-to-right (`book/mir.md`).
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
                && dest.is_none()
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

    // Invalid status (>= 3): trap (`book/cranelift.md` line 122).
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
