//! What a call does with the status it gets back: take the exit it selects
//! and forward an error or a cancellation to this function's own outcome.

use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{Block, InstBuilder, Value, types};
use cranelift_frontend::FunctionBuilder;
use finch_abi::{CallStatus, symbols};

use super::{Call, Exits, TRAP_INVALID_CALL_STATUS, payload_addr};
use crate::abi::forwarded_ranges;
use crate::error::CodegenError;
use crate::lower::emit::emit_memcpy;
use crate::lower::func::{FuncLowering, LoweredValue};

/// Take the exit that `status` selects. An error or cancellation moves to
/// this function's own outcome on the way to its edge.
pub(super) fn dispatch_outcome(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    status: Value,
    outcome: Value,
    err_size: usize,
    call: &Call<'_>,
) -> Result<(), CodegenError> {
    let ok = fb.create_block();
    let other = fb.create_block();
    branch_on(fb, status, CallStatus::Ok, ok, other);

    fb.switch_to_block(ok);
    if let Some(dest) = call.dest
        && !call.layout.is_zero_sized()
    {
        let addr = payload_addr(fb, outcome);
        let value = LoweredValue::at(fb, addr, &call.layout);
        fl.write_place(fb, dest, value, call.span)?;
    }
    fb.ins().jump(call.exits.ok, &[]);
    fb.switch_to_block(other);

    for (exit, edge, payload) in [
        (CallStatus::Err, call.exits.err, Some(err_size)),
        (CallStatus::Cancel, call.exits.cancel, None),
    ] {
        let take = fb.create_block();
        let other = fb.create_block();
        branch_on(fb, status, exit, take, other);
        fb.switch_to_block(take);
        if let Some(own) = fl.outcome_ptr {
            // Keep the capacity that the owner of the record wrote, which
            // includes any tail padding that a parallel task reserved.
            for bytes in forwarded_ranges(payload, fl.abi.outcome_payload_size) {
                let offset = bytes.start as i64;
                let to = fb.ins().iadd_imm_s(own, offset);
                let from = fb.ins().iadd_imm_s(outcome, offset);
                emit_memcpy(fb, to, from, bytes.len(), 8);
            }
        }
        if let Some(edge) = edge {
            fb.ins().jump(edge, &[]);
        } else if fl.outcome_ptr.is_some() {
            fb.ins().return_(&[status]);
        } else if exit == CallStatus::Cancel {
            stop_at_held_cancel(fl, fb)?;
        } else {
            fb.ins().trap(TRAP_INVALID_CALL_STATUS);
        }
        fb.switch_to_block(other);
    }
    fb.ins().trap(TRAP_INVALID_CALL_STATUS);
    Ok(())
}

/// A status as a function returns it.
pub(super) fn status_word(fb: &mut FunctionBuilder<'_>, status: CallStatus) -> Value {
    fb.ins().iconst(types::I8, i64::from(status.as_u8()))
}

pub(super) fn branch_on(
    fb: &mut FunctionBuilder<'_>,
    status: Value,
    expected: CallStatus,
    yes: Block,
    no: Block,
) {
    let expected = i64::from(expected.as_u8());
    let test = fb.ins().icmp_imm_s(IntCC::Equal, status, expected);
    fb.ins().brif(test, yes, &[], no, &[]);
}

/// This function holds cancellation back, so nothing it calls may report one.
/// If the runtime breaks that rule, say so and name the line.
pub(super) fn stop_at_held_cancel(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
) -> Result<(), CodegenError> {
    fl.call_runtime(fb, symbols::RT_HELD_CANCEL, &[])?;
    fb.ins().trap(TRAP_INVALID_CALL_STATUS);
    Ok(())
}

/// Take the exit that `status` selects after a call without a payload.
pub(super) fn dispatch_status(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    status: Value,
    exits: Exits,
) -> Result<(), CodegenError> {
    for (exit, edge) in [
        (CallStatus::Ok, Some(exits.ok)),
        (CallStatus::Err, exits.err),
        (CallStatus::Cancel, exits.cancel),
    ] {
        if edge.is_none() && exit == CallStatus::Err {
            continue;
        }
        let take = edge.unwrap_or_else(|| fb.create_block());
        let other = fb.create_block();
        branch_on(fb, status, exit, take, other);
        if edge.is_none() {
            fb.switch_to_block(take);
            stop_at_held_cancel(fl, fb)?;
        }
        fb.switch_to_block(other);
    }
    fb.ins().trap(TRAP_INVALID_CALL_STATUS);
    Ok(())
}

/// Continue here after success. Any other status takes the cancellation edge.
pub(super) fn unless_cancelled(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    status: Value,
    cancel: Option<Block>,
) -> Result<(), CodegenError> {
    let ready = fb.create_block();
    let other = cancel.unwrap_or_else(|| fb.create_block());
    branch_on(fb, status, CallStatus::Ok, ready, other);
    if cancel.is_none() {
        fb.switch_to_block(other);
        stop_at_held_cancel(fl, fb)?;
    }
    fb.switch_to_block(ready);
    Ok(())
}
