//! MIR [`Terminator`] lowering: `Goto`, `SwitchInt`, `Return`, `PropagateError`,
//! `PropagateCancel`, `Trap`, `Unreachable`, and direct/indirect/witness/runtime/foreign
//! `Call` (supporting both direct leaf ABI and 3-exit `Ok | Err | Cancel` ABI).

use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{
    AbiParam, Block, FuncRef, InstBuilder, MemFlagsData, Signature, TrapCode, Value, types,
};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Switch};
use cranelift_module::{DataDescription, FuncId as ClifFuncId, Linkage, Module};
use finch_abi::tbb::SiblingAdmission;
use finch_abi::{
    CallStatus, OBJ_HEADER_SIZE, OUTCOME_FLAG_PAYLOAD_INITIALIZED, OUTCOME_FLAGS_OFFSET,
    OUTCOME_HEADER_SIZE, OUTCOME_PAYLOAD_SIZE_OFFSET, OUTCOME_STATUS_OFFSET, TypeFlags, symbols,
};
use finch_diagnostics::Span;
use finch_mir::{
    BlockId, ClosureAbi, FuncId, LocalId, MirCallee, MirConst, MirType, Operand, Place, Terminator,
    TerminatorKind, TrapReason,
};

use crate::abi::{
    FuncAbiMode, OutcomeAllocation, compute_indirect_sig, forwarded_ranges, outcome_layout,
};
use crate::descriptors::{WITNESS_METHOD_COUNT_OFFSET, WITNESS_METHODS_OFFSET};
use crate::error::CodegenError;
use crate::isa::default_call_conv;
use crate::layout::{PTR_ALIGN, PTR_CLIF_TYPE, PTR_SIZE, StorageRepr, TypeLayout, align_up};
use crate::lower::ParThunkEntry;
use crate::lower::emit::{ClifOutput, define_checked};
use crate::lower::func::{FuncLowering, LoweredValue, ResolvedPlace, emit_memcpy};

mod boundary;
mod service;

/// Non-zero user trap codes for Finch-specific runtime traps.
pub const TRAP_INVALID_CALL_STATUS: TrapCode = TrapCode::unwrap_user(1);
pub const TRAP_ASSERTION_FAILED: TrapCode = TrapCode::unwrap_user(2);
pub const TRAP_PRECONDITION_FAILED: TrapCode = TrapCode::unwrap_user(3);
pub const TRAP_UNREACHABLE: TrapCode = TrapCode::unwrap_user(4);
pub const TRAP_CUSTOM: TrapCode = TrapCode::unwrap_user(5);
pub const TRAP_NIL: TrapCode = TrapCode::unwrap_user(6);
pub const TRAP_CONVERSION: TrapCode = TrapCode::unwrap_user(7);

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
        TrapReason::ForceUnwrapNil => TRAP_NIL,
        TrapReason::ConversionOutOfRange => TRAP_CONVERSION,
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

    // A typed callee determines the storage it writes, even when MIR discards
    // the result. Only calls without a separate return type need the place.
    let mir = fl.cg.mir;
    let caller = fl.mir_fn;
    let destination_ty = || {
        dest.and_then(|p| mir.place_ty(caller, p))
            .unwrap_or(MirType::Void)
    };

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
            let body = fl.cg.actor_bodies.get(fid).copied();
            let fref = fl.func_ref(fb, body.unwrap_or(clif_fid));

            let ret_layout = fl.type_layout(&mir.functions[fid.index()].return_ty);
            match callee_abi.mode {
                FuncAbiMode::Direct => {
                    let mut clif_args = Vec::new();
                    let sret_addr = push_sret(fb, &mut clif_args, callee_abi.has_sret, &ret_layout);
                    push_marshaled_args(fl, fb, &lowered_args, &mut clif_args);
                    let call_inst = fb.ins().call(fref, &clif_args);
                    let results: Vec<Value> = fb.inst_results(call_inst).to_vec();
                    write_direct_call_dest(fl, fb, dest, &ret_layout, &results, sret_addr, span)?;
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
                    if body.is_some() {
                        let method = &fl.cg.mir.functions[fid.index()].symbol;
                        clif_args.extend(fl.cg.actor_site(fb, method, span)?);
                    }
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
                        &ret_layout,
                        ok_bb,
                        err_bb,
                        cancel_bb,
                        span,
                    )
                }
            }
        }

        MirCallee::DynamicWitness { slot, .. } => {
            let dest_layout = fl.type_layout(&destination_ty());
            let Some((ex_val, MirType::Existential { .. })) = lowered_args.first() else {
                return Err(CodegenError::InvalidMir {
                    function: fl.mir_fn.symbol.clone(),
                    message: "dynamic witness requires an existential receiver".to_owned(),
                    span,
                });
            };
            // Dynamic existential dispatch through `ExistentialBox { payload, witness }`:
            // load the runtime `WitnessTable` pointer from word 1 and invoke the
            // uniform `ThreeExit` unboxing thunk at `methods[method_count + slot]`.
            let ex_addr = match *ex_val {
                LoweredValue::Addr { addr, .. } => addr,
                _ => {
                    return Err(CodegenError::InvalidMir {
                        function: fl.mir_fn.symbol.clone(),
                        message: "Existential receiver must be addressable 2-word box".to_owned(),
                        span,
                    });
                }
            };
            let payload_obj_ptr = fb
                .ins()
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

            let (payload_sz, total_sz) = outcome_layout(dest_layout.size.max(8), fl.abi.err_size);
            let (outcome_ptr, is_heap) = alloc_outcome_record(fl, fb, payload_sz, total_sz)?;
            let mut clif_args = vec![outcome_ptr, payload_obj_ptr];
            push_marshaled_args(fl, fb, &lowered_args[1..], &mut clif_args);
            let call_inst = fb.ins().call_indirect(sig_ref, thunk_ptr, &clif_args);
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

            let ret_layout = fl.type_layout(&mir.functions[method_fid.index()].return_ty);
            match callee_abi.mode {
                FuncAbiMode::Direct => {
                    let mut clif_args = Vec::new();
                    let sret_addr = push_sret(fb, &mut clif_args, callee_abi.has_sret, &ret_layout);
                    push_marshaled_args(fl, fb, &lowered_args, &mut clif_args);
                    let call_inst = fb.ins().call_indirect(sig_ref, fn_ptr, &clif_args);
                    let results: Vec<Value> = fb.inst_results(call_inst).to_vec();
                    write_direct_call_dest(fl, fb, dest, &ret_layout, &results, sret_addr, span)?;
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
                        &ret_layout,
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
            let MirType::Closure { abi, params, ret } = ty else {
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

            let (mode, err_size) = match abi {
                ClosureAbi::Direct => (FuncAbiMode::Direct, 0),
                ClosureAbi::Outcome(error) => (
                    FuncAbiMode::ThreeExit,
                    error.as_deref().map_or(0, |ty| fl.type_layout(ty).size),
                ),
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

            let ret_layout = fl.type_layout(&ret);
            match mode {
                FuncAbiMode::Direct => {
                    let mut clif_args = Vec::new();
                    let sret_addr = push_sret(fb, &mut clif_args, has_sret, &ret_layout);
                    clif_args.push(env_ptr);
                    push_marshaled_args(fl, fb, &lowered_args, &mut clif_args);
                    let call_inst = fb.ins().call_indirect(sig_ref, fn_ptr, &clif_args);
                    let results: Vec<Value> = fb.inst_results(call_inst).to_vec();
                    write_direct_call_dest(fl, fb, dest, &ret_layout, &results, sret_addr, span)?;
                    fb.ins().jump(ok_bb, &[]);
                    Ok(())
                }
                FuncAbiMode::ThreeExit => {
                    let (payload_sz, total_sz) = outcome_layout(ret_layout.size, err_size);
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
                        err_size,
                        dest,
                        &ret_layout,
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
            let ret_layout = fl.type_layout(&ret);
            match mode {
                FuncAbiMode::Direct => {
                    let mut clif_args = Vec::new();
                    let sret_addr = push_sret(fb, &mut clif_args, has_sret, &ret_layout);
                    push_marshaled_args(fl, fb, &lowered_args, &mut clif_args);
                    let call_inst = fb.ins().call_indirect(sig_ref, fn_ptr, &clif_args);
                    let results: Vec<Value> = fb.inst_results(call_inst).to_vec();
                    write_direct_call_dest(fl, fb, dest, &ret_layout, &results, sret_addr, span)?;
                    fb.ins().jump(ok_bb, &[]);
                    Ok(())
                }
                FuncAbiMode::ThreeExit => {
                    let (payload_sz, total_sz) = outcome_layout(ret_layout.size, fl.abi.err_size);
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
                        &ret_layout,
                        ok_bb,
                        err_bb,
                        cancel_bb,
                        span,
                    )
                }
            }
        }

        MirCallee::Builtin(id) => {
            let dest_ty = destination_ty();
            super::builtins::lower(
                fl,
                fb,
                id.declaration(),
                &lowered_args,
                dest,
                &dest_ty,
                cancel_bb,
                span,
            )?;
            fb.ins().jump(ok_bb, &[]);
            Ok(())
        }
        MirCallee::Runtime(name) | MirCallee::Foreign(name) => {
            let dest_ty = destination_ty();
            if matches!(callee, MirCallee::Foreign(_))
                && let Some(abi) = mir.rust_functions.get(name)
            {
                let result = super::rust_bridge::lower(
                    fl,
                    fb,
                    name,
                    abi,
                    &lowered_args,
                    &dest_ty,
                    cancel_bb,
                    span,
                )?;
                if let Some(dest) = dest {
                    fl.write_place(fb, dest, result, span)?;
                }
                fb.ins().jump(ok_bb, &[]);
                return Ok(());
            }
            let dest_layout = fl.type_layout(&dest_ty);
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
            let &ext_id = fl
                .cg
                .extern_funcs
                .get(name)
                .ok_or_else(|| CodegenError::InvalidMir {
                    function: fl.mir_fn.symbol.clone(),
                    message: format!("missing import declaration for `{name}`"),
                    span,
                })?;
            let fref = fl.func_ref(fb, ext_id);
            let sig_ref = fb.func.dfg.ext_funcs[fref].signature;
            let sig = &fb.func.dfg.signatures[sig_ref];
            let param_count = sig.params.len();
            let returns_status =
                matches!(sig.returns.as_slice(), [ret] if ret.value_type == types::I8);

            let mut clif_args = Vec::with_capacity(param_count);
            // Mirror infer_extern_signature. Zero-sized operands consume
            // no ABI slot and cannot tell us whether a result pointer exists.
            let has_sret =
                matches!(dest_layout.repr, StorageRepr::Memory { .. }) && sig.returns.is_empty();
            let sret_addr = push_sret(fb, &mut clif_args, has_sret, &dest_layout);
            push_marshaled_args(fl, fb, &lowered_args, &mut clif_args);
            if clif_args.len() != param_count {
                return Err(CodegenError::InvalidMir {
                    function: fl.mir_fn.symbol.clone(),
                    message: format!(
                        "call to `{name}` expects {param_count} ABI arguments, found {}",
                        clif_args.len()
                    ),
                    span,
                });
            }

            // MIR keeps the source span. Materialize a stable file path and
            // the original line here, where the source map is available.
            if matches!(callee, MirCallee::Runtime(_))
                && matches!(
                    name.as_str(),
                    symbols::RT_ASSERT_FAIL | symbols::RT_PRECONDITION_FAIL
                )
                && let Some((file, loc)) =
                    fl.cg.source_map.and_then(|map| map.lookup_span_start(span))
                && let [_, _, file_ptr, file_len, line] = clif_args.as_mut_slice()
            {
                [*file_ptr, *file_len] =
                    fl.cg.static_diagnostic_bytes(fb, file.name().to_owned())?;
                *line = fb.ins().iconst(types::I32, loc.line as i64);
            }

            let call_inst = fb.ins().call(fref, &clif_args);
            let results: Vec<Value> = fb.inst_results(call_inst).to_vec();

            if has_status_edges
                && (dest.is_none() || dest_layout.is_zero_sized())
                && results.len() == 1
                && returns_status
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
        symbols::RT_MODULE_ATOMIC | symbols::RT_MODULE_SERVICE => {
            let (
                [
                    Operand::Const(MirConst::Int {
                        value: declaration, ..
                    }),
                    _,
                ],
                Some(out),
            ) = (mir_args, dest)
            else {
                return Err(CodegenError::InvalidMir {
                    function: fl.mir_fn.symbol.clone(),
                    message: "module handle needs a declaration and initializer".into(),
                    span,
                });
            };
            let slot = if let Some(&slot) = fl.cg.module_slots.get(declaration) {
                slot
            } else {
                let slot = fl
                    .cg
                    .object_module
                    .declare_anonymous_data(true, false)
                    .map_err(|e| CodegenError::Module(e.to_string()))?;
                let mut cell = DataDescription::new();
                cell.set_align(8);
                cell.define_zeroinit(8);
                fl.cg
                    .object_module
                    .define_data(slot, &cell)
                    .map_err(|e| CodegenError::Module(e.to_string()))?;
                fl.cg.module_slots.insert(*declaration, slot);
                slot
            };
            let gv = fl.cg.object_module.declare_data_in_func(slot, fb.func);
            let address = fb.ins().symbol_value(PTR_CLIF_TYPE, gv);
            let init = fl.expect_scalar(lowered_args[1].0, "module initializer", span)?;
            let reference = fl.runtime_func_ref(fb, name)?;
            let result = fb.ins().call(reference, &[address, init]);
            let handle = fb.inst_results(result)[0];
            fl.write_place(fb, out, LoweredValue::Scalar(handle), span)?;
            fb.ins().jump(ok_bb, &[]);
            Ok(true)
        }
        symbols::RT_ACTOR_ENTER if lowered_args.len() == 1 => {
            let actor = fl.expect_scalar(lowered_args[0].0, "actor receiver", span)?;
            let cancelled = cancel_bb.ok_or_else(|| CodegenError::InvalidMir {
                function: fl.mir_fn.symbol.clone(),
                message: "actor acquisition requires a cancellation edge".into(),
                span,
            })?;
            let [.., ptr, len] = fb.block_params(fl.blocks[0]) else {
                return Err(CodegenError::InvalidMir {
                    function: fl.mir_fn.symbol.clone(),
                    message: "actor missing call site".into(),
                    span,
                });
            };
            let (ptr, len) = (*ptr, *len);
            let enter = fl.runtime_func_ref(fb, symbols::RT_ACTOR_ENTER)?;
            let request = fb.ins().call(enter, &[actor, ptr, len]);
            let granted = fb.inst_results(request)[0];
            fb.ins().brif(granted, ok_bb, &[], cancelled, &[]);
            Ok(true)
        }
        symbols::RT_ARRAY_PUSH | symbols::RT_ARRAY_INSERT if lowered_args.len() >= 2 => {
            let elem_ty = match dest_ty {
                MirType::Array(inner) => (**inner).clone(),
                _ => match &lowered_args[0].1 {
                    MirType::Array(inner) => (**inner).clone(),
                    _ => lowered_args[1].1.clone(),
                },
            };
            let buf_ptr = fl.expect_scalar(lowered_args[0].0, "array edit buf", span)?;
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

            let mut args = vec![buf_ptr, elem_ptr, ops_ptr];
            if name == symbols::RT_ARRAY_INSERT {
                let at = lowered_args
                    .get(2)
                    .ok_or_else(|| CodegenError::InvalidMir {
                        function: fl.mir_fn.symbol.clone(),
                        message: "array insertion needs an index".into(),
                        span,
                    })?;
                args.push(fl.expect_scalar(at.0, "array insertion index", span)?);
            }
            let fref = fl.runtime_func_ref(fb, name)?;
            let call_inst = fb.ins().call(fref, &args);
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

        symbols::RT_DICT_REMOVE | symbols::RT_DICT_CONTAINS_KEY if lowered_args.len() == 2 => {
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

        symbols::RT_STRING_BYTE_OFFSET_OF if lowered_args.len() == 2 => {
            let s_ptr = fl.expect_scalar(lowered_args[0].0, "byte_offset str", span)?;
            let needle_ptr = fl.expect_scalar(lowered_args[1].0, "byte_offset needle", span)?;
            let (_, out_off_addr) = FuncLowering::alloc_temp_slot(fb, 8, 8);
            let zero = fb.ins().iconst(types::I64, 0);
            fb.ins()
                .store(MemFlagsData::trusted(), zero, out_off_addr, 0);

            let fref = fl.runtime_func_ref(fb, symbols::RT_STRING_BYTE_OFFSET_OF)?;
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
            // Run children that no worker has started, one after another,
            // then wait for the rest.
            let next = fb.create_block();
            let run = fb.create_block();
            let wait = fb.create_block();
            fb.ins().jump(next, &[]);
            fb.switch_to_block(next);
            let claim_ref = fl.runtime_func_ref(fb, symbols::RT_SCOPE_CLAIM_NEXT)?;
            let call = fb.ins().call(claim_ref, &[scope_ptr]);
            let claim = fb.inst_results(call)[0];
            fb.ins().brif(claim, run, &[], wait, &[]);
            fb.switch_to_block(run);
            call_claimed_child(fl, fb, claim)?;
            fb.ins().jump(next, &[]);
            fb.switch_to_block(wait);
            let (_, out_err_addr) = FuncLowering::alloc_temp_slot(fb, 8, 8);
            let zero = fb.ins().iconst(types::I64, 0);
            fb.ins()
                .store(MemFlagsData::trusted(), zero, out_err_addr, 0);
            let fref = fl.runtime_func_ref(fb, symbols::RT_SCOPE_DRAIN)?;
            // No consumer means the scope retains ownership of the
            // failure and invokes its type-specific destructor on drain.
            let output = if dest.is_some() && err_bb.is_none() && dest_layout.size > 0 {
                out_err_addr
            } else {
                zero
            };
            let call_inst = fb.ins().call(fref, &[scope_ptr, output]);
            let status = fb.inst_results(call_inst)[0];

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
                fb.ins().jump(err_bb.unwrap_or(ok_bb), &[]);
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

        symbols::RT_UNPACK_PAR_ERR if lowered_args.len() == 1 => {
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
            let free_ref = fl.runtime_func_ref(fb, symbols::RT_FREE_RAW)?;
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
                let dref = fl.runtime_func_ref(fb, symbols::RT_ARRAY_DATA_PTR)?;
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
            let (err_val, err_ty) = lowered_args[1].clone();
            let err_layout = fl.type_layout(&err_ty);
            let box_total_size = align_up(8 + err_layout.size, 16);
            let alloc_ref = fl.runtime_func_ref(fb, symbols::RT_ALLOC_RAW)?;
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
                    // An error is owned by the child until completion. Its
                    // parent takes any private state after the child drains.
                    let publication = if err_ty.is_send(fl.cg.mir) {
                        symbols::RT_MAKE_SHARED
                    } else {
                        symbols::RT_MAKE_SHARED_LEAVES
                    };
                    let make_shared_ref = fl.runtime_func_ref(fb, publication)?;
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

            let cleanup =
                emit_par_cleanup(fl.cg, box_total_size, &[(8, err_ty)], ParCleanup::Error)?;
            let cleanup_ref = fl.func_ref(fb, cleanup);
            let cleanup_addr = fb.ins().func_addr(PTR_CLIF_TYPE, cleanup_ref);
            let fref = fl.runtime_func_ref(fb, symbols::RT_SCOPE_SIGNAL_OWNED_ERR)?;
            fb.ins().call(fref, &[scope_ptr, err_box_ptr, cleanup_addr]);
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
            // MIR already selected full or leaf-only promotion for spawn.
            // Ownership (`+1`) of `env_ptr` is transferred directly by ARC elaboration
            // (`callee_consumes_arg(RT_SCOPE_SPAWN, 1) == true`).
            let fref = fl.runtime_func_ref(fb, symbols::RT_SCOPE_SPAWN_CLOSURE_VOID)?;
            let call = fb.ins().call(fref, &[scope_ptr, fn_ptr, env_ptr]);
            let status = fb.inst_results(call)[0];
            dispatch_status_only(fb, status, ok_bb, err_bb, cancel_bb);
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
            if lowered_args.len() != 2 + entry_info.arg_offsets.len() {
                return Err(CodegenError::InvalidMir {
                    function: fl.mir_fn.symbol.clone(),
                    message: "par let capture count disagrees with the child layout".into(),
                    span,
                });
            }
            let scope_ptr = fl.expect_scalar(lowered_args[0].0, "par_let spawn scope", span)?;

            let alloc_ref = fl.runtime_func_ref(fb, symbols::RT_ALLOC_RAW)?;
            let out_sz_val = fb.ins().iconst(types::I64, entry_info.outcome_size as i64);
            let out_call = fb.ins().call(alloc_ref, &[out_sz_val]);
            let outcome_ptr = fb.inst_results(out_call)[0];
            // Match the ABI's u32 payload byte count without clobbering
            // the adjacent scope ID. Join adds the header back when freeing.
            let payload_size = fb.ins().iconst(
                types::I32,
                (entry_info.outcome_size - OUTCOME_HEADER_SIZE) as i64,
            );
            fb.ins().store(
                MemFlagsData::trusted(),
                payload_size,
                outcome_ptr,
                OUTCOME_PAYLOAD_SIZE_OFFSET as i32,
            );
            // Waiting for a pool slot may park. Ordinary captures are already
            // local snapshots. Copy projected memory now so both branches see
            // the value that was evaluated before the wait.
            let mut captures = Vec::with_capacity(entry_info.arg_offsets.len());
            for (op, (value, ty)) in mir_args[2..].iter().zip(&lowered_args[2..]) {
                let mut capture = *value;
                if let LoweredValue::Addr { addr, .. } = &mut capture
                    && op.place().is_some_and(|p| !p.is_local())
                {
                    *addr = spill_value_to_ptr(fl, fb, *value, ty);
                }
                captures.push(capture);
            }

            let discard = fl.func_ref(fb, entry_info.discard_clif_id);
            let discard_addr = fb.ins().func_addr(PTR_CLIF_TYPE, discard);
            let propagates_err = fb.ins().iconst(
                types::I8,
                i64::from(u8::from(
                    fl.cg.mir.functions[thunk_fid.index()].error_ty.is_some(),
                )),
            );

            // A child runs inline if its parent already owns a pool slot, or
            // if the parent would only wait for it. An interrupted
            // waiter must discard its captures without starting a child.
            let (_, tok_slot) = FuncLowering::alloc_temp_slot(fb, PTR_SIZE, PTR_ALIGN);
            let zero_ptr = fb.ins().iconst(PTR_CLIF_TYPE, 0);
            fb.ins()
                .store(MemFlagsData::trusted(), zero_ptr, tok_slot, 0);
            let admit = fl.runtime_func_ref(fb, symbols::RT_POOL_ADMIT_SIBLING)?;
            let parent_waits = fb.ins().iconst(
                types::I8,
                i64::from(fl.cg.mir.functions[thunk_fid.index()].parent_waits),
            );
            let admission = fb.ins().call(admit, &[tok_slot, parent_waits]);
            let decision = fb.inst_results(admission)[0];
            let bb_pack = fb.create_block();
            let bb_abandon = fb.create_block();
            let bb_spawn = fb.create_block();
            let bb_inline = fb.create_block();
            let bb_done = fb.create_block();
            fb.append_block_param(bb_done, PTR_CLIF_TYPE);
            let inline =
                fb.ins()
                    .icmp_imm_s(IntCC::Equal, decision, SiblingAdmission::Inline as i64);
            fb.ins().brif(inline, bb_inline, &[], bb_pack, &[]);

            fb.switch_to_block(bb_pack);
            // Use the same typed destructor for cancellation on either
            // side of the handoff. The success payload is still uninitialized.
            let ctx_sz_val = fb.ins().iconst(types::I64, entry_info.ctx_size as i64);
            let ctx_call = fb.ins().call(alloc_ref, &[ctx_sz_val]);
            let ctx_ptr = fb.inst_results(ctx_call)[0];

            fb.ins()
                .store(MemFlagsData::trusted(), outcome_ptr, ctx_ptr, 0);

            for ((off, layout), arg_val) in entry_info.arg_offsets.iter().zip(&captures) {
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

            let entry_fref = fl.func_ref(fb, entry_info.entry_clif_id);
            let entry_addr = fb.ins().func_addr(PTR_CLIF_TYPE, entry_fref);
            let abandon = fl.func_ref(fb, entry_info.abandon_clif_id);
            let abandon_addr = fb.ins().func_addr(PTR_CLIF_TYPE, abandon);
            let tok_ptr = fb
                .ins()
                .load(PTR_CLIF_TYPE, MemFlagsData::trusted(), tok_slot, 0);
            fb.ins()
                .store(MemFlagsData::trusted(), tok_ptr, ctx_ptr, PTR_SIZE as i32);

            let spawn = fb
                .ins()
                .icmp_imm_s(IntCC::Equal, decision, SiblingAdmission::Spawn as i64);
            fb.ins().brif(spawn, bb_spawn, &[], bb_abandon, &[]);

            fb.switch_to_block(bb_abandon);
            fb.set_cold_block(bb_abandon);
            fb.ins().call(abandon, &[ctx_ptr]);
            fb.ins()
                .jump(bb_done, &[cranelift_codegen::ir::BlockArg::Value(zero_ptr)]);

            fb.switch_to_block(bb_spawn);
            let spawn_ref = fl.runtime_func_ref(fb, symbols::RT_PAR_SPAWN_OWNED)?;
            let call_inst = fb.ins().call(
                spawn_ref,
                &[
                    scope_ptr,
                    entry_addr,
                    ctx_ptr,
                    abandon_addr,
                    discard_addr,
                    propagates_err,
                ],
            );
            let spawned_ptr = fb.inst_results(call_inst)[0];
            fb.ins().jump(
                bb_done,
                &[cranelift_codegen::ir::BlockArg::Value(spawned_ptr)],
            );

            fb.switch_to_block(bb_inline);
            // The inline thunk consumes the same argument claims directly.
            // Its prologue copies indirect parameters before running user code.
            // Leave the outcome owned until the first read or scope teardown.
            let thunk = fl.func_ref(fb, fl.cg.func_ids[&thunk_fid]);
            let args = captures.iter().filter_map(|capture| match *capture {
                LoweredValue::ZeroSized => None,
                LoweredValue::Scalar(v) => Some(v),
                LoweredValue::Addr { addr, .. } => Some(addr),
            });
            // A same-stack child is still a distinct logical task. It cannot
            // inherit permission to enter its parent's actor directly.
            let suspend = fl.runtime_func_ref(fb, symbols::RT_ACTOR_INLINE_ENTER)?;
            let restore = fl.runtime_func_ref(fb, symbols::RT_ACTOR_INLINE_EXIT)?;
            fb.ins().call(suspend, &[]);
            let inline_st = call_par_thunk(
                fb,
                thunk,
                fl.cg.func_abis[&thunk_fid].mode,
                outcome_ptr,
                scope_ptr,
                args,
            );
            fb.ins().call(restore, &[]);
            let register = fl.runtime_func_ref(fb, symbols::RT_PAR_INLINE_OWNED)?;
            let registered = fb
                .ins()
                .call(register, &[scope_ptr, inline_st, outcome_ptr, discard_addr]);
            let inline_ptr = fb.inst_results(registered)[0];
            fb.ins().jump(
                bb_done,
                &[cranelift_codegen::ir::BlockArg::Value(inline_ptr)],
            );

            fb.switch_to_block(bb_done);
            let final_task = fb.block_params(bb_done)[0];
            // A closed scope can also refuse a scheduled child. A failed
            // inline child has already published its error to this scope.
            // Take the MIR cleanup path even if the binding is never read.
            let cancel = cancel_bb.ok_or_else(|| CodegenError::InvalidMir {
                function: fl.mir_fn.symbol.clone(),
                message: "par let admission requires a cancellation edge".to_owned(),
                span,
            })?;
            let accepted = fb.create_block();
            let refused = fb.ins().icmp_imm_s(IntCC::Equal, final_task, 0);
            fb.ins().brif(refused, cancel, &[], accepted, &[]);
            fb.switch_to_block(accepted);
            write_direct_call_dest(fl, fb, dest, dest_layout, &[final_task], None, span)?;
            fb.ins().jump(ok_bb, &[]);
            Ok(true)
        }

        // `par let` lazy join — 1 arg `(par_task)` -> `value`
        symbols::RT_TASK_JOIN if lowered_args.len() == 1 => {
            let par_task = fl.expect_scalar(lowered_args[0].0, "rt_task_join handle", span)?;
            let free_ref = fl.runtime_func_ref(fb, symbols::RT_FREE_RAW)?;
            let (_, out_word_addr) = FuncLowering::alloc_temp_slot(fb, PTR_SIZE, PTR_ALIGN);
            let zero = fb.ins().iconst(PTR_CLIF_TYPE, 0);
            fb.ins()
                .store(MemFlagsData::trusted(), zero, out_word_addr, 0);

            // The child may still be queued. Run it here instead of waiting.
            let run = fb.create_block();
            let read = fb.create_block();
            let claim_ref = fl.runtime_func_ref(fb, symbols::RT_PAR_CLAIM)?;
            let call = fb.ins().call(claim_ref, &[par_task]);
            let claim = fb.inst_results(call)[0];
            fb.ins().brif(claim, run, &[], read, &[]);
            fb.switch_to_block(run);
            fb.set_cold_block(run);
            call_claimed_child(fl, fb, claim)?;
            fb.ins().jump(read, &[]);
            fb.switch_to_block(read);

            let join_ref = fl.runtime_func_ref(fb, symbols::RT_PAR_JOIN_OWNED)?;
            let call_inst = fb.ins().call(join_ref, &[par_task, out_word_addr]);
            let status = fb.inst_results(call_inst)[0];
            let outcome_ptr =
                fb.ins()
                    .load(PTR_CLIF_TYPE, MemFlagsData::trusted(), out_word_addr, 0);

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
            let payload_size = fb.ins().load(
                types::I32,
                MemFlagsData::trusted(),
                outcome_ptr,
                OUTCOME_PAYLOAD_SIZE_OFFSET as i32,
            );
            let payload_size = fb.ins().uextend(types::I64, payload_size);
            let total = fb
                .ins()
                .iadd_imm_s(payload_size, OUTCOME_HEADER_SIZE as i64);
            fb.ins().call(free_ref, &[outcome_ptr, total]);
            fb.ins().jump(ok_bb, &[]);

            // Owned joins only return successful payloads. Propagated
            // errors have their own typed scope slot and interrupt a join.
            fb.switch_to_block(bb_err_copy);
            fb.ins().trap(TRAP_INVALID_CALL_STATUS);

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

        symbols::RT_SCOPE_WITH_TIMEOUT | symbols::RT_TASKS_WITH_CANCELLATION_RUN => {
            boundary::lower(
                fl,
                fb,
                name,
                lowered_args,
                dest,
                dest_ty,
                dest_layout,
                ok_bb,
                cancel_bb,
                span,
            )?;
            Ok(true)
        }

        symbols::RT_SERVICE_SERVE | symbols::RT_SERVICE_CALL => {
            service::lower(
                fl,
                fb,
                name,
                lowered_args,
                dest,
                dest_ty,
                dest_layout,
                ok_bb,
                cancel_bb,
                span,
            )?;
            Ok(true)
        }

        symbols::RT_FINCH_LISTENER_BIND
        | symbols::RT_FINCH_LISTENER_ACCEPT
        | symbols::RT_FINCH_UDP_BIND
        | symbols::RT_FINCH_UDP_CONNECT
        | symbols::RT_FINCH_UDP_LOCAL
        | symbols::RT_FINCH_UDP_PEER
        | symbols::RT_FINCH_UDP_SEND
        | symbols::RT_FINCH_UDP_SEND_TO
        | symbols::RT_FINCH_UDP_RECEIVE
        | symbols::RT_FINCH_SOCKET_CONNECT
        | symbols::RT_FINCH_SOCKET_CONNECT_HOST
        | symbols::RT_FINCH_SOCKET_PEER_ENDPOINT
        | symbols::RT_FINCH_SOCKET_READ
        | symbols::RT_FINCH_SOCKET_READ_BYTE
        | symbols::RT_FINCH_SOCKET_READ_LINE
        | symbols::RT_FINCH_SOCKET_WRITE_ALL
        | symbols::RT_FINCH_SOCKET_WRITE_BYTES
        | symbols::RT_FINCH_FILE_OPEN
        | symbols::RT_FINCH_FILE_OPEN_READ_ONLY
        | symbols::RT_FINCH_FILE_READ_LINE
        | symbols::RT_FINCH_FILE_READ_ALL
        | symbols::RT_FINCH_FILE_WRITE_ALL
        | symbols::RT_FINCH_FILE_WRITE_BYTES
        | symbols::RT_FINCH_FILE_READER
        | symbols::RT_FINCH_READER_READ_LINE
        | symbols::RT_FINCH_READER_READ_BYTES => {
            // A datagram returns an owned byte buffer and sender string in
            // the same operation. Other I/O results fit in one machine word.
            let ok_capacity = if name == symbols::RT_FINCH_UDP_RECEIVE {
                16
            } else {
                8
            };
            let (_, out_ok_addr) = FuncLowering::alloc_temp_slot(fb, ok_capacity, 8);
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
                let ok_size = out_el
                    .variants
                    .first()
                    .and_then(|v| v.fields.first())
                    .map_or(0, |field| field.size);
                if ok_size > ok_capacity || (ok_capacity == 16 && ok_size != 16) {
                    return Err(CodegenError::InvalidMir {
                        function: fl.mir_fn.symbol.clone(),
                        message: format!("invalid I/O result size {ok_size} for {name}"),
                        span,
                    });
                }
                if ok_size > 0 {
                    let ok_dst = fb.ins().iadd_imm_s(tmp_dest, out_el.payload_offset as i64);
                    emit_memcpy(fb, ok_dst, out_ok_addr, ok_size, 8);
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

        symbols::RT_CODEC_ENC_BEGIN_RECORD
        | symbols::RT_CODEC_ENC_FIELD_KEY
        | symbols::RT_CODEC_ENC_END_RECORD
        | symbols::RT_CODEC_ENC_BEGIN_LIST
        | symbols::RT_CODEC_ENC_END_LIST
        | symbols::RT_CODEC_ENC_INTEGER
        | symbols::RT_CODEC_ENC_UNSIGNED
        | symbols::RT_CODEC_ENC_FLOAT
        | symbols::RT_CODEC_ENC_STRING
        | symbols::RT_CODEC_ENC_BOOLEAN
        | symbols::RT_CODEC_ENC_NULL
        | symbols::RT_CODEC_DEC_CHECK_UNKNOWN => {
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
                    let err_tag_val = if name == symbols::RT_CODEC_DEC_CHECK_UNKNOWN {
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

        symbols::RT_CODEC_PARSE_JSON
        | symbols::RT_CODEC_PARSE_TINY
        | symbols::RT_CODEC_DEC_RECORD
        | symbols::RT_CODEC_DEC_INTEGER
        | symbols::RT_CODEC_DEC_UNSIGNED
        | symbols::RT_CODEC_DEC_FLOAT
        | symbols::RT_CODEC_DEC_STRING
        | symbols::RT_CODEC_DEC_BOOLEAN
        | symbols::RT_CODEC_DEC_LIST_LEN
        | symbols::RT_CODEC_DEC_MAP_LEN => {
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
                if name == symbols::RT_CODEC_DEC_BOOLEAN {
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
                    let err_tag_val = if name == symbols::RT_CODEC_PARSE_JSON
                        || name == symbols::RT_CODEC_PARSE_TINY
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

        // TBB-inspired stream, worklist, parallel array, race, and listener streams.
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

/// Each child allocation has a matching type-aware destructor. Before
/// admission, all forwarded parameters and the unused outcome are owned by
/// the pack. Afterwards a completed outcome or failure owns its payload
/// until exactly one reader takes it or the enclosing scope drains.
enum ParCleanup {
    Pack { outcome_size: usize },
    Outcome,
    Error,
}

fn emit_par_cleanup(
    cg: &mut crate::lower::ModuleCodegen<'_>,
    bytes: usize,
    fields: &[(usize, MirType)],
    kind: ParCleanup,
) -> Result<ClifFuncId, CodegenError> {
    let mut sig = Signature::new(default_call_conv(cg.target));
    sig.params.push(AbiParam::new(PTR_CLIF_TYPE));
    let id = cg
        .object_module
        .declare_anonymous_function(&sig)
        .map_err(|e| CodegenError::Module(e.to_string()))?;
    let free = cg.ensure_known_runtime_import(symbols::RT_FREE_RAW)?;
    let abandon_slot = cg.ensure_known_runtime_import(symbols::RT_POOL_ABANDON_SIBLING)?;
    let dec = cg.ensure_known_runtime_import(symbols::RT_RC_DEC)?;
    let acyclic = cg.ensure_known_runtime_import(symbols::RT_RC_DEC_ACYCLIC)?;
    let mut ctx = cg.object_module.make_context();
    ctx.func.signature = sig;
    let mut fb_ctx = FunctionBuilderContext::new();
    {
        let mut fb = FunctionBuilder::new(&mut ctx.func, &mut fb_ctx);
        let entry = fb.create_block();
        fb.append_block_params_for_function_params(entry);
        fb.switch_to_block(entry);
        fb.seal_block(entry);
        let base = fb.block_params(entry)[0];

        let free = cg.object_module.declare_func_in_func(free, fb.func);
        let dec = cg.object_module.declare_func_in_func(dec, fb.func);
        let acyclic = cg.object_module.declare_func_in_func(acyclic, fb.func);
        let done = if matches!(kind, ParCleanup::Outcome) {
            // On cancellation or propagated failure the success payload
            // was never initialized. The error has its own allocation.
            let done = fb.create_block();
            let success = fb.create_block();
            let status = fb.ins().load(
                types::I8,
                MemFlagsData::trusted(),
                base,
                OUTCOME_STATUS_OFFSET as i32,
            );
            let ok = fb
                .ins()
                .icmp_imm_s(IntCC::Equal, status, i64::from(CallStatus::Ok.as_u8()));
            fb.ins().brif(ok, success, &[], done, &[]);
            fb.switch_to_block(success);
            Some(done)
        } else {
            None
        };
        for (offset, ty) in fields {
            if ty.needs_arc(cg.mir) {
                let addr = fb.ins().iadd_imm_s(base, *offset as i64);
                crate::descriptors::emit_walk_arc_value(
                    &mut fb,
                    cg.mir,
                    &mut cg.layouts,
                    addr,
                    ty,
                    &mut |fb, handle, cyclic| {
                        fb.ins().call(if cyclic { dec } else { acyclic }, &[handle]);
                    },
                );
            }
        }
        if let Some(done) = done {
            fb.ins().jump(done, &[]);
            fb.switch_to_block(done);
        }
        if let ParCleanup::Pack { outcome_size } = kind {
            let token = fb.ins().load(
                PTR_CLIF_TYPE,
                MemFlagsData::trusted(),
                base,
                PTR_SIZE as i32,
            );
            let release = cg.object_module.declare_func_in_func(abandon_slot, fb.func);
            fb.ins().call(release, &[token]);
            fb.ins().call(acyclic, &[token]);
            let outcome = fb
                .ins()
                .load(PTR_CLIF_TYPE, MemFlagsData::trusted(), base, 0);
            let size = fb.ins().iconst(types::I64, outcome_size as i64);
            fb.ins().call(free, &[outcome, size]);
        }
        let size = fb.ins().iconst(types::I64, bytes as i64);
        fb.ins().call(free, &[base, size]);
        fb.ins().return_(&[]);
        fb.seal_all_blocks();
        fb.finalize(cg.object_module.target_config());
    }
    define_checked(
        &mut cg.object_module,
        id,
        format_args!("par_cleanup_{id}"),
        &mut ctx,
        &mut ClifOutput::Skip,
    )
}

/// Both worker entry and inline calls must set the status before handing
/// the outcome to its destructor, even when no success value was written.
/// Call a claimed child through the words at the start of its frame, which
/// `finch_rt::scope::claim::Call` defines. Both kinds of child take pointer
/// words in registers. A closure's entry ignores the last two.
fn call_claimed_child(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    claim: Value,
) -> Result<(), CodegenError> {
    let word = |fb: &mut FunctionBuilder<'_>, index: i32| {
        let offset = index * PTR_SIZE as i32;
        fb.ins()
            .load(PTR_CLIF_TYPE, MemFlagsData::trusted(), claim, offset)
    };
    let entry = word(fb, 0);
    let args = [1, 2, 3, 4].map(|index| word(fb, index));
    let mut sig = Signature::new(default_call_conv(fl.cg.target));
    sig.params.extend([AbiParam::new(PTR_CLIF_TYPE); 4]);
    sig.returns.push(AbiParam::new(types::I8));
    let sig = fb.import_signature(sig);
    let call = fb.ins().call_indirect(sig, entry, &args);
    let status = fb.inst_results(call)[0];
    let finish = fl.runtime_func_ref(fb, symbols::RT_CLAIM_FINISH)?;
    fb.ins().call(finish, &[claim, status]);
    Ok(())
}

fn call_par_thunk(
    fb: &mut FunctionBuilder<'_>,
    thunk: FuncRef,
    mode: FuncAbiMode,
    outcome: Value,
    scope: Value,
    captures: impl IntoIterator<Item = Value>,
) -> Value {
    let mut args = Vec::new();
    if mode == FuncAbiMode::ThreeExit {
        args.push(outcome);
    }
    args.push(scope);
    args.extend(captures);
    let call = fb.ins().call(thunk, &args);
    let status = if mode == FuncAbiMode::ThreeExit {
        fb.inst_results(call)[0]
    } else {
        fb.ins().iconst(types::I8, CallStatus::Ok.as_u8() as i64)
    };
    fb.ins().store(
        MemFlagsData::trusted(),
        status,
        outcome,
        OUTCOME_STATUS_OFFSET as i32,
    );
    status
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
    let (_, outcome_size) = outcome_layout(ret_layout.size.max(8), thunk_abi.err_size);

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

    let free_id = cg.ensure_known_runtime_import(symbols::RT_FREE_RAW)?;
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
        let mut captures = Vec::with_capacity(arg_offsets.len());
        for (off, layout) in &arg_offsets {
            let arg_addr = fb.ins().iadd_imm_s(ctx_ptr, *off as i64);
            match layout.repr {
                StorageRepr::ZeroSized => {}
                StorageRepr::Scalar(clif_ty) => {
                    let v = fb.ins().load(clif_ty, MemFlagsData::trusted(), arg_addr, 0);
                    captures.push(v);
                }
                StorageRepr::Memory { .. } => captures.push(arg_addr),
            }
        }

        let status = call_par_thunk(
            &mut fb,
            thunk_fref,
            thunk_abi.mode,
            outcome_ptr,
            scope_ptr,
            captures,
        );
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

    define_checked(
        &mut cg.object_module,
        entry_clif_id,
        &wrapper_sym,
        &mut ctx,
        &mut ClifOutput::Skip,
    )?;

    let fields: Vec<_> = thunk_fn
        .params
        .iter()
        .skip(1)
        .zip(&arg_offsets)
        .map(|(local, (offset, _))| (*offset, thunk_fn.locals[local.index()].ty.clone()))
        .collect();
    let abandon_clif_id =
        emit_par_cleanup(cg, ctx_size, &fields, ParCleanup::Pack { outcome_size })?;
    let discard_clif_id = emit_par_cleanup(
        cg,
        outcome_size,
        &[(OUTCOME_HEADER_SIZE, thunk_fn.return_ty.clone())],
        ParCleanup::Outcome,
    )?;
    let info = ParThunkEntry {
        entry_clif_id,
        abandon_clif_id,
        discard_clif_id,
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

/// The hidden return buffer precedes any closure environment and user arguments.
fn push_sret(
    fb: &mut FunctionBuilder<'_>,
    args: &mut Vec<Value>,
    has_sret: bool,
    layout: &TypeLayout,
) -> Option<Value> {
    if !has_sret {
        return None;
    }
    let (_, addr) =
        FuncLowering::alloc_temp_slot(fb, layout.size.max(PTR_SIZE), layout.align.max(PTR_ALIGN));
    args.push(addr);
    Some(addr)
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

fn stack_outcome(fb: &mut FunctionBuilder<'_>, payload_size: usize, total_size: usize) -> Value {
    let (_, addr) = FuncLowering::alloc_temp_slot(fb, total_size.max(OUTCOME_HEADER_SIZE), 16);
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
    addr
}

fn alloc_outcome_record(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    payload_size: usize,
    total_size: usize,
) -> Result<(Value, bool), CodegenError> {
    match fl.cg.outcome_allocation {
        OutcomeAllocation::StackSlot => Ok((stack_outcome(fb, payload_size, total_size), false)),
        OutcomeAllocation::Heap => {
            let new_ref = fl.runtime_func_ref(fb, symbols::RT_OUTCOME_NEW)?;
            let sz32 = fb.ins().iconst(types::I32, payload_size as i64);
            let call = fb.ins().call(new_ref, &[sz32]);
            Ok((fb.inst_results(call)[0], true))
        }
    }
}

/// Preserve the capacity written by the allocator, including the size
/// of any tail padding reserved by a parallel task.
fn forward_exit(
    fb: &mut FunctionBuilder<'_>,
    caller: Value,
    callee: Value,
    error_bytes: Option<usize>,
    capacity: usize,
) {
    for bytes in forwarded_ranges(error_bytes, capacity) {
        let offset = bytes.start as i64;
        let dst = fb.ins().iadd_imm_s(caller, offset);
        let src = fb.ins().iadd_imm_s(callee, offset);
        emit_memcpy(fb, dst, src, bytes.len(), 8);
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
        forward_exit(
            fb,
            caller_outcome,
            outcome_ptr,
            Some(callee_err_size),
            fl.abi.outcome_payload_size,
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
        forward_exit(
            fb,
            caller_outcome,
            outcome_ptr,
            None,
            fl.abi.outcome_payload_size,
        );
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
// TBB-inspired stream, worklist, parallel array, race & listener lowering
// ---------------------------------------------------------------------------

fn is_specialized_tbb_runtime_call(name: &str) -> bool {
    matches!(
        name,
        symbols::RT_STREAM_CURSOR_NEXT
            | symbols::RT_STREAM_FROM_ARRAY
            | symbols::RT_STREAM_FROM_SET
            | symbols::RT_TASK_BIND
            | symbols::RT_TASK_READ
            | symbols::RT_STREAM_FROM_PULL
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
                message: format!("missing ElemOps descriptor for slot type {ty:?}"),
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

/// The two environment hooks differ only in which runtime operation
/// they apply to the captured environment in the wrapper's second slot.
fn emit_closure_env_hook(
    cg: &mut crate::lower::ModuleCodegen<'_>,
    symbol: &str,
    operation: ClifFuncId,
) -> Result<ClifFuncId, CodegenError> {
    let mut sig = Signature::new(default_call_conv(cg.target));
    sig.params.push(AbiParam::new(PTR_CLIF_TYPE));
    let id = cg
        .object_module
        .declare_function(symbol, Linkage::Local, &sig)
        .map_err(|e| CodegenError::Module(e.to_string()))?;
    let mut ctx = cg.object_module.make_context();
    ctx.func.signature = sig;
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
        let fref = cg.object_module.declare_func_in_func(operation, fb.func);
        fb.ins().call(fref, &[env]);
        fb.ins().return_(&[]);
        fb.finalize(cg.object_module.target_config());
    }
    define_checked(
        &mut cg.object_module,
        id,
        symbol,
        &mut ctx,
        &mut ClifOutput::Skip,
    )
}

fn ensure_tbb_closure_wrap_desc(
    cg: &mut crate::lower::ModuleCodegen<'_>,
) -> Result<cranelift_module::DataId, CodegenError> {
    if let Some(id) = cg.tbb_closure_wrap_desc {
        return Ok(id);
    }
    let rc_dec_id = cg.ensure_known_runtime_import(symbols::RT_RC_DEC)?;
    let make_shared_id = cg.ensure_known_runtime_import(symbols::RT_MAKE_SHARED)?;
    let destroy_id = emit_closure_env_hook(cg, "__finch_tbb_clwrap_destroy", rc_dec_id)?;
    let promote_id = emit_closure_env_hook(cg, "__finch_tbb_clwrap_promote", make_shared_id)?;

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
    define_checked(
        &mut cg.object_module,
        fid,
        &sym,
        &mut ctx,
        &mut ClifOutput::Skip,
    )?;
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
    pack_slot_closure(fl, fb, cl_lv, cl_ty, Capture::Borrow, span)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Capture {
    Borrow,
    Transfer,
}

/// A slot thunk consumes its arguments by address for every Finch layout.
/// Services take the wrapper claim. Stream calls borrow it for the call.
fn pack_slot_closure(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    cl_lv: LoweredValue,
    cl_ty: &MirType,
    capture: Capture,
    span: Span,
) -> Result<(Value, Value, Option<Value>), CodegenError> {
    let MirType::Closure {
        abi: ClosureAbi::Outcome(None),
        params,
        ret,
    } = cl_ty
    else {
        return Err(CodegenError::InvalidMir {
            function: fl.mir_fn.symbol.clone(),
            message: format!("expected runtime callback, got {cl_ty:?}"),
            span,
        });
    };
    let LoweredValue::Addr { addr, .. } = cl_lv else {
        return Err(CodegenError::InvalidMir {
            function: fl.mir_fn.symbol.clone(),
            message: "runtime callback must be an addressable 2-word pair".to_owned(),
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

    if capture == Capture::Borrow {
        let rc_inc_ref = fl.runtime_func_ref(fb, symbols::RT_RC_INC)?;
        fb.ins().call(rc_inc_ref, &[orig_env]);
    }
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
    Ok((
        thunk_addr,
        wrap,
        (capture == Capture::Borrow).then_some(wrap),
    ))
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
    define_checked(
        &mut cg.object_module,
        fid,
        "__finch_tbb_cancel_body_thunk",
        &mut ctx,
        &mut ClifOutput::Skip,
    )?;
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
    let accept_id = cg.ensure_known_runtime_import(symbols::RT_FINCH_LISTENER_ACCEPT)?;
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
    define_checked(
        &mut cg.object_module,
        fid,
        "__finch_tbb_accept_thunk",
        &mut ctx,
        &mut ClifOutput::Skip,
    )?;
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

        symbols::RT_TASK_BIND | symbols::RT_TASK_READ if lowered_args.len() == 2 => {
            let key = fl.expect_scalar(lowered_args[0].0, "scoped value key", span)?;
            let (value, ty) = &lowered_args[1];
            let input = spill_value_to_ptr(fl, fb, *value, ty);
            let ops = elem_ops_ptr(fl, fb, ty, span)?;
            let fref = fl.runtime_func_ref(fb, name)?;
            if name == symbols::RT_TASK_BIND {
                let ci = fb.ins().call(fref, &[key, input, ops]);
                let results: Vec<Value> = fb.inst_results(ci).to_vec();
                write_direct_call_dest(fl, fb, dest, dest_layout, &results, None, span)?;
                fb.ins().jump(ok_bb, &[]);
            } else {
                if ty != dest_ty {
                    return Err(CodegenError::InvalidMir {
                        function: fl.mir_fn.symbol.clone(),
                        message: "scoped default and result types must agree".into(),
                        span,
                    });
                }
                let (_, out) = FuncLowering::alloc_temp_slot(
                    fb,
                    dest_layout.size.max(8),
                    dest_layout.align.max(8),
                );
                fb.ins().call(fref, &[key, input, ops, out]);
                let status = fb.ins().iconst(types::I8, CallStatus::Ok.as_u8() as i64);
                finish_tbb_status_out_slot(
                    fl,
                    fb,
                    status,
                    dest,
                    dest_layout,
                    out,
                    ok_bb,
                    cancel_bb,
                    span,
                )?;
            }
            Ok(true)
        }
        symbols::RT_STREAM_FROM_PULL if lowered_args.len() == 2 => {
            let invalid = || CodegenError::InvalidMir {
                function: fl.mir_fn.symbol.clone(),
                message: "stream factory must open a scoped cursor and step it to an optional item"
                    .into(),
                span,
            };
            let (
                MirType::Closure {
                    params: open_params,
                    ret: cursor,
                    ..
                },
                MirType::Closure {
                    params: step_params,
                    ret: optional,
                    ..
                },
            ) = (&lowered_args[0].1, &lowered_args[1].1)
            else {
                return Err(invalid());
            };
            let MirType::Enum(eid) = **optional else {
                return Err(invalid());
            };
            let item = stream_or_array_elem(dest_ty);
            let layout = fl.cg.layouts.enum_layout(fl.cg.mir, eid);
            if open_params.len() != 1
                || step_params.as_slice() != std::slice::from_ref(cursor.as_ref())
                || layout.tag_offset != 0
                || layout
                    .variant_by_tag(1)
                    .and_then(|v| v.fields.first())
                    .is_none_or(|f| f.ty != item)
            {
                return Err(invalid());
            }
            let offset = fb.ins().iconst(PTR_CLIF_TYPE, layout.payload_offset as i64);
            let cursor_ops = elem_ops_ptr(fl, fb, cursor, span)?;
            let optional_ops = elem_ops_ptr(fl, fb, optional, span)?;
            let item_ops = elem_ops_ptr(fl, fb, &item, span)?;
            let (open_fn, open_env, w_open) =
                pack_tbb_closure(fl, fb, lowered_args[0].0, &lowered_args[0].1, span)?;
            let (step_fn, step_env, w_step) =
                pack_tbb_closure(fl, fb, lowered_args[1].0, &lowered_args[1].1, span)?;
            let fref = fl.runtime_func_ref(fb, symbols::RT_STREAM_FROM_PULL)?;
            let ci = fb.ins().call(
                fref,
                &[
                    open_fn,
                    open_env,
                    step_fn,
                    step_env,
                    cursor_ops,
                    optional_ops,
                    item_ops,
                    offset,
                ],
            );
            let res: Vec<Value> = fb.inst_results(ci).to_vec();
            dec_temp_wraps(fl, fb, &[w_open, w_step])?;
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
