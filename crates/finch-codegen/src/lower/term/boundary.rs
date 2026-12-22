//! A deadline and a cancellation handle both wrap a `Result<T, E>` on the
//! calling task. A boundary may lose to an ancestor after its body returns.
//! The boundary status selects control flow. The outcome header describes
//! which value, if any, still needs to be moved or released.

use super::{
    Block, CallStatus, CodegenError, FuncLowering, FunctionBuilder, InstBuilder, IntCC,
    LoweredValue, MemFlagsData, MirType, OUTCOME_FLAG_PAYLOAD_INITIALIZED, OUTCOME_FLAGS_OFFSET,
    OUTCOME_HEADER_SIZE, OUTCOME_STATUS_OFFSET, PTR_ALIGN, PTR_CLIF_TYPE, PTR_SIZE, Place, Span,
    Switch, TRAP_INVALID_CALL_STATUS, TypeLayout, Value, emit_memcpy, ensure_tbb_cancel_body_thunk,
    outcome_layout, stack_outcome, symbols, types,
};
use crate::layout::FieldLayout;
use finch_abi::tbb::with_cancellation_status::{
    ANCESTOR_INTERRUPTED, CANCELLED_BY_HANDLE as LOCAL_INTERRUPTION, COMPLETED,
};

/// Resolve case names from the semantic enum and offsets from its concrete
/// layout. A missing or malformed case cannot safely be written by codegen.
fn case<const N: usize>(
    fl: &mut FuncLowering<'_, '_, '_>,
    ty: &MirType,
    name: &str,
    span: Span,
) -> Result<(u32, [FieldLayout; N]), CodegenError> {
    let invalid = || CodegenError::InvalidMir {
        function: fl.mir_fn.symbol.clone(),
        message: format!("expected case .{name} with {N} fields in task boundary type {ty:?}"),
        span,
    };
    let MirType::Enum(id) = ty else {
        return Err(invalid());
    };
    let tag = fl
        .cg
        .mir
        .enum_def(*id)
        .and_then(|def| def.variants.iter().find(|v| v.name == name))
        .ok_or_else(invalid)?
        .tag;
    let layout = fl.cg.layouts.enum_layout(fl.cg.mir, *id);
    let fields: &[FieldLayout; N] = layout
        .variant_by_tag(tag)
        .ok_or_else(invalid)?
        .fields
        .as_slice()
        .try_into()
        .map_err(|_| invalid())?;
    Ok((tag, fields.clone()))
}

fn store_tag(fb: &mut FunctionBuilder<'_>, slot: Value, tag: u32) {
    let value = fb.ins().iconst(types::I32, i64::from(tag));
    fb.ins().store(MemFlagsData::trusted(), value, slot, 0);
}

/// The two runtime entries use the same three boundary codes. The timeout
/// entry writes its code to an out byte. Its return value is a CallStatus.
fn invoke(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    timeout: bool,
    arg: Value,
    closure: Value,
    outcome: Value,
) -> Result<Value, CodegenError> {
    let flags = MemFlagsData::trusted();
    let function = fb.ins().load(PTR_CLIF_TYPE, flags, closure, 0);
    let env = fb
        .ins()
        .load(PTR_CLIF_TYPE, flags, closure, PTR_SIZE as i32);
    if timeout {
        // The runtime consumes a claim even if the timer skips the body.
        let retain = fl.runtime_func_ref(fb, symbols::RT_RC_INC)?;
        fb.ins().call(retain, &[env]);
        let (_, code) = FuncLowering::alloc_temp_slot(fb, 1, 1);
        let run = fl.runtime_func_ref(fb, symbols::RT_TIMEOUT_CALL_THREE_EXIT)?;
        fb.ins().call(run, &[arg, function, env, outcome, code]);
        return Ok(fb.ins().load(types::I8, flags, code, 0));
    }

    // The cancellation thunk borrows the environment and retains it only
    // when the runtime actually calls the body.
    let (_, ctx) = FuncLowering::alloc_temp_slot(fb, 3 * PTR_SIZE, PTR_ALIGN);
    for (i, value) in [function, env, outcome].into_iter().enumerate() {
        fb.ins().store(flags, value, ctx, (i * PTR_SIZE) as i32);
    }
    let thunk = ensure_tbb_cancel_body_thunk(fl.cg)?;
    let reference = fl.func_ref(fb, thunk);
    let ptr = fb.ins().func_addr(PTR_CLIF_TYPE, reference);
    let run = fl.runtime_func_ref(fb, symbols::RT_TASKS_WITH_CANCELLATION_RUN)?;
    let call = fb.ins().call(run, &[arg, ptr, ctx]);
    Ok(fb.inst_results(call)[0])
}

fn release(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    payload: Value,
    ty: &MirType,
) -> Result<(), CodegenError> {
    if ty.needs_arc(fl.cg.mir) {
        let cyclic = fl.runtime_func_ref(fb, symbols::RT_RC_DEC_CYCLIC)?;
        let acyclic = fl.runtime_func_ref(fb, symbols::RT_RC_DEC_ACYCLIC)?;
        crate::descriptors::emit_walk_arc_value(
            fb,
            fl.cg.mir,
            &mut fl.cg.layouts,
            payload,
            ty,
            &mut |fb, handle, can_cycle| {
                fb.ins()
                    .call(if can_cycle { cyclic } else { acyclic }, &[handle]);
            },
        );
    }
    Ok(())
}

/// A skipped or interrupted callback may have no payload. A completed
/// callback that lost the race still owns its full result or its bare error.
fn discard(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    outcome: Value,
    payload: Value,
    status: Value,
    result: &MirType,
    error: &MirType,
) -> Result<(), CodegenError> {
    if !result.needs_arc(fl.cg.mir) {
        return Ok(());
    }
    let check = fb.create_block();
    let drop_result = fb.create_block();
    let drop_error = fb.create_block();
    let resume = fb.create_block();
    let bits = fb.ins().load(
        types::I8,
        MemFlagsData::trusted(),
        outcome,
        OUTCOME_FLAGS_OFFSET as i32,
    );
    let initialized = fb
        .ins()
        .band_imm_s(bits, i64::from(OUTCOME_FLAG_PAYLOAD_INITIALIZED));
    fb.ins().brif(initialized, check, &[], resume, &[]);
    fb.switch_to_block(check);
    let mut active = Switch::new();
    active.set_entry(u128::from(CallStatus::Ok.as_u8()), drop_result);
    active.set_entry(u128::from(CallStatus::Err.as_u8()), drop_error);
    active.emit(fb, status, resume);
    fb.switch_to_block(drop_result);
    release(fl, fb, payload, result)?;
    fb.ins().jump(resume, &[]);
    fb.switch_to_block(drop_error);
    release(fl, fb, payload, error)?;
    fb.ins().jump(resume, &[]);
    fb.switch_to_block(resume);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn lower(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    name: &str,
    args: &[(LoweredValue, MirType)],
    dest: Option<&Place>,
    dest_ty: &MirType,
    dest_layout: &TypeLayout,
    ok_bb: Block,
    cancel_bb: Option<Block>,
    span: Span,
) -> Result<(), CodegenError> {
    let invalid = || CodegenError::InvalidMir {
        function: fl.mir_fn.symbol.clone(),
        message: format!("invalid arguments or result for {name}"),
        span,
    };
    let [
        arg,
        (
            LoweredValue::Addr { addr, .. },
            MirType::Closure {
                abi: finch_mir::ClosureAbi::Outcome(None),
                params,
                ret,
            },
        ),
    ] = args
    else {
        return Err(invalid());
    };
    let (Some(place), Some(cancel)) = (dest, cancel_bb) else {
        return Err(invalid());
    };
    if !params.is_empty() {
        return Err(invalid());
    }
    let timeout = name == symbols::RT_SCOPE_WITH_TIMEOUT;
    let local_case = if timeout { "expired" } else { "cancelled" };
    let (inner_ok, [success]) = case(fl, ret, "ok", span)?;
    let (inner_err, [failure]) = case(fl, ret, "err", span)?;
    let (outer_ok, [value]) = case(fl, dest_ty, "ok", span)?;
    let (outer_err, [wrapper]) = case(fl, dest_ty, "err", span)?;
    let (local, []) = case(fl, &wrapper.ty, local_case, span)?;
    let (operation, [error]) = case(fl, &wrapper.ty, "operation", span)?;
    if value.ty != success.ty || failure.ty != error.ty {
        return Err(invalid());
    }

    let arg = fl.expect_scalar(arg.0, name, span)?;
    let size = fl.type_layout(ret).size;
    let (_, stride) = outcome_layout(size, 0);
    let outcome = stack_outcome(fb, size, stride);
    let code = invoke(fl, fb, timeout, arg, *addr, outcome)?;
    let flags = MemFlagsData::trusted();
    let payload = fb.ins().iadd_imm_s(outcome, OUTCOME_HEADER_SIZE as i64);
    let status = fb
        .ins()
        .load(types::I8, flags, outcome, OUTCOME_STATUS_OFFSET as i32);
    let (_, result) = FuncLowering::alloc_temp_slot(fb, dest_layout.size, dest_layout.align);
    let wrapped = fb.ins().iadd_imm_s(result, wrapper.offset as i64);

    let completed = fb.create_block();
    let interrupted = fb.create_block();
    let local_error = fb.create_block();
    let write = fb.create_block();
    let trap = fb.create_block();
    let mut dispatch = Switch::new();
    dispatch.set_entry(u128::from(COMPLETED), completed);
    dispatch.set_entry(u128::from(LOCAL_INTERRUPTION), interrupted);
    dispatch.set_entry(u128::from(ANCESTOR_INTERRUPTED), interrupted);
    dispatch.emit(fb, code, trap);

    fb.switch_to_block(interrupted);
    discard(fl, fb, outcome, payload, status, ret, &failure.ty)?;
    let ancestor = fb
        .ins()
        .icmp_imm_s(IntCC::Equal, code, i64::from(ANCESTOR_INTERRUPTED));
    fb.ins().brif(ancestor, cancel, &[], local_error, &[]);

    fb.switch_to_block(local_error);
    store_tag(fb, result, outer_err);
    store_tag(fb, wrapped, local);
    fb.ins().jump(write, &[]);

    // Normal completion returns a whole Result, including .err(e). A
    // propagated CallStatus::Err carries just E in the outcome payload.
    fb.switch_to_block(completed);
    let inspect = fb.create_block();
    let success_case = fb.create_block();
    let failure_case = fb.create_block();
    let operation_case = fb.create_block();
    fb.append_block_param(operation_case, PTR_CLIF_TYPE);
    let raw_error = fb.create_block();
    let mut body = Switch::new();
    body.set_entry(u128::from(CallStatus::Ok.as_u8()), inspect);
    body.set_entry(u128::from(CallStatus::Err.as_u8()), raw_error);
    body.emit(fb, status, trap);
    fb.switch_to_block(raw_error);
    fb.ins().jump(operation_case, &[payload.into()]);
    fb.switch_to_block(inspect);
    let tag = fb.ins().load(types::I32, flags, payload, 0);
    let mut select = Switch::new();
    select.set_entry(u128::from(inner_ok), success_case);
    select.set_entry(u128::from(inner_err), failure_case);
    select.emit(fb, tag, trap);

    fb.switch_to_block(success_case);
    store_tag(fb, result, outer_ok);
    let src = fb.ins().iadd_imm_s(payload, success.offset as i64);
    let dst = fb.ins().iadd_imm_s(result, value.offset as i64);
    emit_memcpy(fb, dst, src, success.size, success.align);
    fb.ins().jump(write, &[]);

    fb.switch_to_block(failure_case);
    let src = fb.ins().iadd_imm_s(payload, failure.offset as i64);
    fb.ins().jump(operation_case, &[src.into()]);
    fb.switch_to_block(operation_case);
    store_tag(fb, result, outer_err);
    store_tag(fb, wrapped, operation);
    let src = fb.block_params(operation_case)[0];
    let dst = fb.ins().iadd_imm_s(wrapped, error.offset as i64);
    emit_memcpy(fb, dst, src, error.size, error.align);
    fb.ins().jump(write, &[]);

    fb.switch_to_block(trap);
    fb.ins().trap(TRAP_INVALID_CALL_STATUS);
    fb.switch_to_block(write);
    fl.write_place(
        fb,
        place,
        LoweredValue::Addr {
            addr: result,
            size: dest_layout.size,
            align: dest_layout.align,
        },
        span,
    )?;
    fb.ins().jump(ok_bb, &[]);
    Ok(())
}
