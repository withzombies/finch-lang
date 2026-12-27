//! A deadline and a cancellation handle both wrap a `Result<T, E>` on the
//! calling task. A boundary may lose to an ancestor after its body returns.
//! The boundary status selects control flow. The outcome header describes
//! which value, if any, still needs to be moved or released.

use cranelift_codegen::ir::{InstBuilder, Value, condcodes::IntCC, types};
use cranelift_frontend::{FunctionBuilder, Switch};
use finch_abi::prelude_cases::{CancellationErrorCase, PreludeCase, TimeoutErrorCase};
use finch_abi::tbb::with_cancellation_status::{
    ANCESTOR_INTERRUPTED, CANCELLED_BY_HANDLE as LOCAL_INTERRUPTION, COMPLETED,
};
use finch_abi::{
    CallStatus, OUTCOME_FLAG_PAYLOAD_INITIALIZED, OUTCOME_FLAGS_OFFSET, OUTCOME_STATUS_OFFSET,
    symbols,
};
use finch_diagnostics::Span;
use finch_mir::{ClosureAbi, EnumShape, MirType, RES_ERR_TAG, RES_OK_TAG};

use super::{Call, TRAP_INVALID_CALL_STATUS, callbacks, payload_addr, stack_outcome};
use crate::abi::outcome_layout;
use crate::error::CodegenError;
use crate::layout::{FieldLayout, PTR_ALIGN, PTR_CLIF_TYPE, PTR_SIZE, ResultLayout};
use crate::lower::emit::{load, load_ptr, store, store_const};
use crate::lower::func::{FuncLowering, LoweredValue, emit_memcpy};
use crate::lower::stmt::RELEASE;

/// Resolve a case of a prelude enum: its tag from the table, and its offsets
/// from the concrete layout. The enum has to be the one that declares the
/// case, by the identity that lowering recorded. Codegen cannot safely write
/// a case of another enum, or a malformed one.
pub(super) fn case<C: PreludeCase, const N: usize>(
    fl: &mut FuncLowering<'_, '_, '_>,
    ty: &MirType,
    case: C,
    span: Span,
) -> Result<(u32, [FieldLayout; N]), CodegenError> {
    let mut find = || {
        let MirType::Enum(id) = ty else {
            return None;
        };
        if fl.cg.mir.enum_def(*id)?.shape != EnumShape::Prelude(C::OWNER) {
            return None;
        }
        let layout = fl.cg.layouts.enum_layout(fl.cg.mir, *id);
        let fields: &[FieldLayout; N] = layout
            .variant_by_tag(case.tag())?
            .fields
            .as_slice()
            .try_into()
            .ok()?;
        Some((case.tag(), fields.clone()))
    };
    let found = find();
    found.ok_or_else(|| {
        let (owner, name) = (C::OWNER.name(), case.name());
        fl.invalid(
            format!("expected case {owner}.{name} with {N} fields in {ty:?}"),
            span,
        )
    })
}

/// The layout of a `Result` at a task boundary.
fn result(
    fl: &mut FuncLowering<'_, '_, '_>,
    ty: &MirType,
    span: Span,
) -> Result<ResultLayout, CodegenError> {
    let found = fl.cg.layouts.result_layout(fl.cg.mir, ty);
    found.ok_or_else(|| fl.invalid(format!("expected a Result in task boundary {ty:?}"), span))
}

pub(super) fn store_tag(fb: &mut FunctionBuilder<'_>, slot: Value, tag: u32) {
    store_const(fb, types::I32, i64::from(tag), slot, 0);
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
    let function = load_ptr(fb, closure, 0);
    let env = load_ptr(fb, closure, PTR_SIZE);
    if timeout {
        // The runtime consumes a claim even if the timer skips the body.
        fl.call_runtime(fb, symbols::RT_RC_INC, &[env])?;
        let function = callbacks::owned_entry(fl, fb, function, env)?;
        let (_, code) = FuncLowering::alloc_temp_slot(fb, 1, 1);
        let args = [arg, function, env, outcome, code];
        fl.call_runtime(fb, symbols::RT_TIMEOUT_CALL_THREE_EXIT, &args)?;
        return Ok(load(fb, types::I8, code, 0));
    }

    // The cancellation thunk borrows the environment and retains it only
    // when the runtime actually calls the body.
    let (_, ctx) = FuncLowering::alloc_temp_slot(fb, 3 * PTR_SIZE, PTR_ALIGN);
    for (i, value) in [function, env, outcome].into_iter().enumerate() {
        store(fb, value, ctx, i * PTR_SIZE);
    }
    let thunk = callbacks::body(fl.cg)?;
    let thunk = fl.func_addr(fb, thunk);
    let run = symbols::RT_TASKS_WITH_CANCELLATION_RUN;
    fl.runtime_value(fb, run, &[arg, thunk, ctx])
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
    let bits = load(fb, types::I8, outcome, OUTCOME_FLAGS_OFFSET);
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
    fl.for_each_reference(fb, payload, result, RELEASE)?;
    fb.ins().jump(resume, &[]);
    fb.switch_to_block(drop_error);
    fl.for_each_reference(fb, payload, error, RELEASE)?;
    fb.ins().jump(resume, &[]);
    fb.switch_to_block(resume);
    Ok(())
}

pub(super) fn lower(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    name: &str,
    call: &Call<'_>,
) -> Result<(), CodegenError> {
    let span = call.span;
    let invalid = |fl: &FuncLowering<'_, '_, '_>| {
        fl.invalid(format!("invalid arguments or result for {name}"), span)
    };
    let [
        arg,
        (
            LoweredValue::Addr { addr, .. },
            MirType::Closure {
                abi: ClosureAbi::Outcome(None),
                params,
                ret,
                ..
            },
        ),
    ] = call.args
    else {
        return Err(invalid(fl));
    };
    let Some(cancel) = call.exits.cancel else {
        return Err(invalid(fl));
    };
    if call.dest.is_none() || !params.is_empty() {
        return Err(invalid(fl));
    }
    let timeout = name == symbols::RT_SCOPE_WITH_TIMEOUT;
    let ResultLayout {
        ok: success,
        err: failure,
        ..
    } = result(fl, ret, span)?;
    let ResultLayout {
        ok: value,
        err: wrapper,
        ..
    } = result(fl, &call.ty, span)?;
    let ty = &wrapper.ty;
    let ((local, []), (operation, [error])) = if timeout {
        let expired = case(fl, ty, TimeoutErrorCase::Expired, span)?;
        (expired, case(fl, ty, TimeoutErrorCase::Operation, span)?)
    } else {
        let cancelled = case(fl, ty, CancellationErrorCase::Cancelled, span)?;
        (
            cancelled,
            case(fl, ty, CancellationErrorCase::Operation, span)?,
        )
    };
    if value.ty != success.ty || failure.ty != error.ty {
        return Err(invalid(fl));
    }

    let arg = fl.expect_scalar(arg.0, name, span)?;
    let size = fl.type_layout(ret).size;
    let (_, stride) = outcome_layout(size, 0);
    let outcome = stack_outcome(fl, fb, (size, stride));
    let code = invoke(fl, fb, timeout, arg, *addr, outcome)?;
    let payload = payload_addr(fb, outcome);
    let status = load(fb, types::I8, outcome, OUTCOME_STATUS_OFFSET);
    let (_, result) = FuncLowering::alloc_temp_slot(fb, call.layout.size, call.layout.align);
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
    store_tag(fb, result, RES_ERR_TAG);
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
    let tag = load(fb, types::I32, payload, 0);
    let mut select = Switch::new();
    select.set_entry(u128::from(RES_OK_TAG), success_case);
    select.set_entry(u128::from(RES_ERR_TAG), failure_case);
    select.emit(fb, tag, trap);

    fb.switch_to_block(success_case);
    store_tag(fb, result, RES_OK_TAG);
    let src = fb.ins().iadd_imm_s(payload, success.offset as i64);
    let dst = fb.ins().iadd_imm_s(result, value.offset as i64);
    emit_memcpy(fb, dst, src, success.size, success.align);
    fb.ins().jump(write, &[]);

    fb.switch_to_block(failure_case);
    let src = fb.ins().iadd_imm_s(payload, failure.offset as i64);
    fb.ins().jump(operation_case, &[src.into()]);
    fb.switch_to_block(operation_case);
    store_tag(fb, result, RES_ERR_TAG);
    store_tag(fb, wrapped, operation);
    let src = fb.block_params(operation_case)[0];
    let dst = fb.ins().iadd_imm_s(wrapped, error.offset as i64);
    emit_memcpy(fb, dst, src, error.size, error.align);
    fb.ins().jump(write, &[]);

    fb.switch_to_block(trap);
    fb.ins().trap(TRAP_INVALID_CALL_STATUS);
    fb.switch_to_block(write);
    call.finish_from(fl, fb, result)
}
