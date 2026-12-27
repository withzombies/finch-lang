//! MIR [`Terminator`] lowering: `Goto`, `SwitchInt`, `Return`, `PropagateError`,
//! `PropagateCancel`, `Trap`, `Unreachable`, and direct/indirect/witness/runtime/foreign
//! `Call` (supporting both direct leaf ABI and 3-exit `Ok | Err | Cancel` ABI).

use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{
    Block, FuncRef, InstBuilder, SigRef, Signature, TrapCode, Value, types,
};
use cranelift_frontend::{FunctionBuilder, Switch};
use finch_abi::{
    CallStatus, OUTCOME_FLAG_PAYLOAD_INITIALIZED, OUTCOME_FLAGS_OFFSET, OUTCOME_HEADER_SIZE,
    OUTCOME_PAYLOAD_SIZE_OFFSET, OUTCOME_STATUS_OFFSET, symbols,
};
use finch_diagnostics::Span;
use finch_mir::{
    ClosureAbi, LocalId, MirCallee, MirType, Operand, Place, Terminator, TerminatorKind, TrapReason,
};

use crate::abi::{
    FuncAbi, FuncAbiMode, OutcomeAllocation, call_mode, compute_indirect_sig, forwarded_ranges,
    outcome_layout,
};
use crate::descriptors::{WITNESS_METHOD_COUNT_OFFSET, WITNESS_METHODS_OFFSET};
use crate::error::CodegenError;
use crate::isa::default_call_conv;
use crate::layout::{PTR_SIZE, TypeLayout};
use crate::lower::emit::{load_ptr, signature, store, store_const};
use crate::lower::func::{FuncLowering, LoweredValue, emit_memcpy};
use crate::lower::rvalue::store_value_at;

mod boundary;
mod callbacks;
mod externs;
mod runtime;
pub(crate) mod service;
mod tasks;

pub(crate) use runtime::{Arg, plan};
pub(super) use tasks::ParThunkEntry;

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
            // Without an operand, the failed call already copied its error
            // into this function's outcome.
            let error = match error {
                Some(error) => Some(fl.eval_operand(fb, error, span)?),
                None => None,
            };
            leave(fl, fb, CallStatus::Err, error, span)
        }

        TerminatorKind::PropagateCancel => leave(fl, fb, CallStatus::Cancel, None, span),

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
        } => {
            let block = |id: &Option<_>| id.map(|id| fl.block(id)).transpose();
            let exits = Exits {
                ok: fl.block(*ok)?,
                err: block(err)?,
                cancel: block(cancel)?,
            };
            // Evaluate all arguments before anything that belongs to the call.
            let mut values = Vec::with_capacity(args.len());
            for arg in args {
                values.push(fl.eval_operand(fb, arg, span)?);
            }
            let dest = dest.as_ref();
            let ty = dest.and_then(|dest| fl.cg.mir.place_ty(fl.mir_fn, dest));
            let ty = ty.unwrap_or(MirType::Void);
            let call = Call {
                operands: args,
                args: &values,
                dest,
                layout: fl.type_layout(&ty),
                ty,
                exits,
                span,
            };
            lower_call(fl, fb, callee, call)
        }
    }
}

/// Where control goes after a call. Without an edge for an error or for
/// cancellation, this function leaves with the same status.
#[derive(Clone, Copy)]
struct Exits {
    ok: Block,
    err: Option<Block>,
    cancel: Option<Block>,
}

/// A call whose arguments have been evaluated.
struct Call<'a> {
    operands: &'a [Operand],
    args: &'a [(LoweredValue, MirType)],
    dest: Option<&'a Place>,
    /// The type of the destination and its layout.
    ty: MirType,
    layout: TypeLayout,
    exits: Exits,
    span: Span,
}

impl Call<'_> {
    /// An argument that fits in a register.
    fn word(&self, fl: &FuncLowering<'_, '_, '_>, index: usize) -> Result<Value, CodegenError> {
        match self.args.get(index) {
            Some((LoweredValue::Scalar(value), _)) => Ok(*value),
            _ => Err(fl.invalid(format!("argument {index} must be a scalar"), self.span)),
        }
    }

    /// Write the result, if the caller wants it, and continue.
    fn finish(
        &self,
        fl: &mut FuncLowering<'_, '_, '_>,
        fb: &mut FunctionBuilder<'_>,
        value: LoweredValue,
    ) -> Result<(), CodegenError> {
        if let Some(dest) = self.dest
            && !self.layout.is_zero_sized()
        {
            fl.write_place(fb, dest, value, self.span)?;
        }
        fb.ins().jump(self.exits.ok, &[]);
        Ok(())
    }

    /// Write the result from memory and continue.
    fn finish_from(
        &self,
        fl: &mut FuncLowering<'_, '_, '_>,
        fb: &mut FunctionBuilder<'_>,
        addr: Value,
    ) -> Result<(), CodegenError> {
        let value = match self.dest {
            Some(_) => LoweredValue::at(fb, addr, &self.layout),
            None => LoweredValue::ZeroSized,
        };
        self.finish(fl, fb, value)
    }
}

fn lower_return(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    span: Span,
) -> Result<(), CodegenError> {
    let (value, ty) = fl.read_place(fb, &Place::local(LocalId::RETURN_PLACE), span)?;
    if fl.abi.mode == FuncAbiMode::ThreeExit {
        return leave(fl, fb, CallStatus::Ok, Some((value, ty)), span);
    }
    match value {
        LoweredValue::ZeroSized => fb.ins().return_(&[]),
        LoweredValue::Scalar(value) => fb.ins().return_(&[value]),
        LoweredValue::Addr { addr, size, align } => {
            let Some(dest) = fl.sret_ptr else {
                return Err(fl.invalid("composite return missing sret pointer", span));
            };
            emit_memcpy(fb, dest, addr, size, align);
            fb.ins().return_(&[])
        }
    };
    Ok(())
}

/// Leave the function through one of the three exits. A payload replaces
/// what the outcome holds.
fn leave(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    status: CallStatus,
    payload: Option<(LoweredValue, MirType)>,
    span: Span,
) -> Result<(), CodegenError> {
    let Some(outcome) = fl.outcome_ptr else {
        return Err(fl.invalid(format!("function has no {status:?} exit"), span));
    };
    let status = status_word(fb, status);
    store(fb, status, outcome, OUTCOME_STATUS_OFFSET);
    if let Some((value, ty)) = payload {
        let layout = fl.type_layout(&ty);
        let flags = if layout.is_zero_sized() {
            0
        } else {
            OUTCOME_FLAG_PAYLOAD_INITIALIZED
        };
        store_const(
            fb,
            types::I8,
            i64::from(flags),
            outcome,
            OUTCOME_FLAGS_OFFSET,
        );
        let addr = payload_addr(fb, outcome);
        store_value_at(fb, addr, value, layout.size, layout.align);
    }
    fb.ins().return_(&[status]);
    Ok(())
}

fn payload_addr(fb: &mut FunctionBuilder<'_>, outcome: Value) -> Value {
    fb.ins().iadd_imm_s(outcome, OUTCOME_HEADER_SIZE as i64)
}

/// The code of a Finch function.
enum Code {
    Known(FuncRef),
    Pointer(Value, SigRef),
}

/// How to call a Finch function.
struct Convention {
    mode: FuncAbiMode,
    has_sret: bool,
    /// The type it returns. MIR may discard the result.
    layout: TypeLayout,
    err_size: usize,
    outcome: (usize, usize),
}

impl Convention {
    fn of(abi: &FuncAbi, layout: TypeLayout) -> Self {
        Self {
            mode: abi.mode,
            has_sret: abi.has_sret,
            layout,
            err_size: abi.err_size,
            outcome: (abi.outcome_payload_size, abi.outcome_total_size),
        }
    }
}

fn lower_call(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    callee: &MirCallee,
    call: Call<'_>,
) -> Result<(), CodegenError> {
    fl.reset_call_scratch();
    let span = call.span;
    let conv = default_call_conv(fl.cg.target);
    match callee {
        MirCallee::Direct(id) => {
            let Some(&entry) = fl.cg.func_ids.get(id) else {
                return Err(fl.invalid(format!("direct call to unknown function {id}"), span));
            };
            let method = &fl.cg.mir.functions[id.index()];
            let layout = fl.type_layout(&method.return_ty);
            let convention = Convention::of(&fl.cg.func_abis[id], layout);
            // An actor method also learns where the call is, for the
            // description of a wait cycle.
            let body = fl.cg.actor_bodies.get(id).copied();
            let site = match body {
                Some(_) => fl.cg.actor_site(fb, &method.symbol, span)?.to_vec(),
                None => Vec::new(),
            };
            let code = Code::Known(fl.func_ref(fb, body.unwrap_or(entry)));
            call_finch(fl, fb, code, &convention, (None, &site), &call)
        }

        // Load the runtime witness table from the second word of the
        // existential. The slots after the methods hold thunks that take the
        // payload object and always have three exits.
        MirCallee::DynamicWitness { slot, .. } => {
            let Some((LoweredValue::Addr { addr, .. }, MirType::Existential { .. })) =
                call.args.first()
            else {
                return Err(fl.invalid("dynamic witness requires an existential receiver", span));
            };
            let object = load_ptr(fb, *addr, 0);
            let table = load_ptr(fb, *addr, PTR_SIZE);
            let count = load_ptr(fb, table, WITNESS_METHOD_COUNT_OFFSET as usize);
            let methods = load_ptr(fb, table, WITNESS_METHODS_OFFSET as usize);
            let index = fb.ins().iadd_imm_s(count, *slot as i64);
            let offset = fb.ins().ishl_imm_u(index, 3);
            let addr = fb.ins().iadd(methods, offset);
            let thunk = load_ptr(fb, addr, 0);

            let mut params = vec![crate::layout::PTR_CLIF_TYPE; 2];
            for (_, ty) in &call.args[1..] {
                params.extend(fl.type_layout(ty).parameter());
            }
            let sig = fb.import_signature(signature(conv, &params, &[types::I8]));
            let err_size = fl.abi.err_size;
            let convention = Convention {
                mode: FuncAbiMode::ThreeExit,
                has_sret: false,
                outcome: outcome_layout(call.layout.size.max(8), err_size),
                layout: call.layout.clone(),
                err_size,
            };
            let call = Call {
                args: &call.args[1..],
                ..call
            };
            let code = Code::Pointer(thunk, sig);
            call_finch(fl, fb, code, &convention, (Some(object), &[]), &call)
        }

        MirCallee::Witness { table, slot } => {
            let definition = fl.cg.mir.witness_table(*table);
            let Some(&method) = definition.and_then(|table| table.methods.get(*slot)) else {
                let message = format!("witness table {table} slot {slot} out of bounds");
                return Err(fl.invalid(message, span));
            };
            let abi = fl.cg.func_abis[&method].clone();
            let layout = fl.type_layout(&fl.cg.mir.functions[method.index()].return_ty);
            let table = fl.cg.descriptors.witness_tables[table];
            let table = fl.data_addr(fb, table);
            let methods = load_ptr(fb, table, WITNESS_METHODS_OFFSET as usize);
            let function = load_ptr(fb, methods, *slot * PTR_SIZE);
            let convention = Convention::of(&abi, layout);
            let code = Code::Pointer(function, fb.import_signature(abi.signature));
            call_finch(fl, fb, code, &convention, (None, &[]), &call)
        }

        MirCallee::Closure(place) => {
            let (value, ty) = fl.read_place(fb, place, span)?;
            let (
                LoweredValue::Addr { addr, .. },
                MirType::Closure {
                    abi, params, ret, ..
                },
            ) = (value, &ty)
            else {
                return Err(fl.invalid(format!("closure call through type {ty:?}"), span));
            };
            let function = load_ptr(fb, addr, 0);
            let environment = load_ptr(fb, addr, PTR_SIZE);
            // The callee can take one owner of its environment. The closure
            // keeps its own, so that it can be called again.
            if !fl.cg.mir.lends_receivers {
                fl.call_runtime(fb, symbols::RT_RC_INC, &[environment])?;
            }
            let (mode, err_size) = match abi {
                ClosureAbi::Direct => (FuncAbiMode::Direct, 0),
                ClosureAbi::Outcome(error) => (
                    FuncAbiMode::ThreeExit,
                    error.as_deref().map_or(0, |ty| fl.type_layout(ty).size),
                ),
            };
            let (sig, convention) = indirect(fl, params, ret, true, mode, err_size);
            let code = Code::Pointer(function, fb.import_signature(sig));
            call_finch(fl, fb, code, &convention, (Some(environment), &[]), &call)
        }

        MirCallee::FnPtr(place) => {
            let (value, ty) = fl.read_place(fb, place, span)?;
            let function = fl.expect_scalar(value, "FnPtr callee", span)?;
            let MirType::FnPtr { params, ret } = &ty else {
                return Err(fl.invalid(format!("function pointer call through {ty:?}"), span));
            };
            let mode = call_mode(call.exits.cancel.is_some(), call.exits.err.is_some());
            let (sig, convention) = indirect(fl, params, ret, false, mode, fl.abi.err_size);
            let code = Code::Pointer(function, fb.import_signature(sig));
            call_finch(fl, fb, code, &convention, (None, &[]), &call)
        }

        MirCallee::Builtin(id) => {
            super::builtins::lower(
                fl,
                fb,
                id.declaration(),
                call.args,
                call.dest,
                &call.ty,
                call.exits.cancel,
                span,
            )?;
            fb.ins().jump(call.exits.ok, &[]);
            Ok(())
        }

        MirCallee::Runtime(name) => {
            if runtime::lower(fl, fb, name, &call)? {
                return Ok(());
            }
            externs::lower(fl, fb, name, &call, true)
        }
        MirCallee::Foreign(name) => externs::lower(fl, fb, name, &call, false),
    }
}

fn indirect(
    fl: &mut FuncLowering<'_, '_, '_>,
    params: &[MirType],
    ret: &MirType,
    environment: bool,
    mode: FuncAbiMode,
    err_size: usize,
) -> (Signature, Convention) {
    let layout = fl.type_layout(ret);
    let cg = &mut *fl.cg;
    let (sig, has_sret) = compute_indirect_sig(
        cg.mir,
        params,
        ret,
        environment,
        mode,
        &mut cg.layouts,
        cg.target,
    );
    let convention = Convention {
        mode,
        has_sret,
        outcome: outcome_layout(layout.size, err_size),
        layout,
        err_size,
    };
    (sig, convention)
}

/// Call a Finch function. The result buffer or outcome comes first, then
/// the receiver of a thunk or closure, the arguments and any call site.
fn call_finch(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    code: Code,
    convention: &Convention,
    (receiver, site): (Option<Value>, &[Value]),
    call: &Call<'_>,
) -> Result<(), CodegenError> {
    let mut args = Vec::with_capacity(call.args.len() + 4);
    let buffer = match convention.mode {
        FuncAbiMode::Direct if convention.has_sret => {
            Some(fl.call_result_word_slot(fb, &convention.layout))
        }
        FuncAbiMode::Direct => None,
        FuncAbiMode::ThreeExit => Some(new_outcome(fl, fb, convention.outcome)?),
    };
    args.extend(buffer);
    args.extend(receiver);
    push_marshaled_args(fl, fb, call.args, &mut args);
    args.extend(site);
    let inst = match code {
        Code::Known(function) => fb.ins().call(function, &args),
        Code::Pointer(function, sig) => fb.ins().call_indirect(sig, function, &args),
    };
    let result = fb.inst_results(inst).first().copied();
    // The callee's type says what the call wrote, not the destination's.
    let call = &Call {
        layout: convention.layout.clone(),
        ty: MirType::Void,
        ..*call
    };
    match (convention.mode, buffer, result) {
        (FuncAbiMode::ThreeExit, Some(outcome), Some(status)) => {
            dispatch_outcome(fl, fb, status, outcome, convention.err_size, call)
        }
        (_, Some(result), _) => call.finish_from(fl, fb, result),
        (_, None, Some(result)) => call.finish(fl, fb, LoweredValue::Scalar(result)),
        (_, None, None) => call.finish(fl, fb, LoweredValue::ZeroSized),
    }
}

fn push_marshaled_args(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    args: &[(LoweredValue, MirType)],
    out: &mut Vec<Value>,
) {
    for (value, ty) in args {
        if let LoweredValue::Addr { addr, .. } = value {
            // The callee reads a copy that later writes cannot change.
            let layout = fl.type_layout(ty);
            let copy = fl.next_call_arg_slot(fb, layout.size, layout.align);
            emit_memcpy(fb, copy, *addr, layout.size, layout.align);
            out.push(copy);
        } else {
            out.extend(value.word());
        }
    }
}

fn stack_outcome(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    (payload, total): (usize, usize),
) -> Value {
    let addr = fl.call_result_slot(fb, total.max(OUTCOME_HEADER_SIZE), 16);
    let zero = fb.ins().iconst(types::I64, 0);
    store(fb, zero, addr, 0);
    store(fb, zero, addr, 8);
    let size = payload as i64;
    store_const(fb, types::I32, size, addr, OUTCOME_PAYLOAD_SIZE_OFFSET);
    addr
}

fn new_outcome(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    size: (usize, usize),
) -> Result<Value, CodegenError> {
    match fl.cg.outcome_allocation {
        OutcomeAllocation::StackSlot => Ok(stack_outcome(fl, fb, size)),
        OutcomeAllocation::Heap => {
            let payload = fb.ins().iconst(types::I32, size.0 as i64);
            fl.runtime_value(fb, symbols::RT_OUTCOME_NEW, &[payload])
        }
    }
}

/// Take the exit that `status` selects. An error or cancellation moves to
/// this function's own outcome on the way to its edge.
fn dispatch_outcome(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    status: Value,
    outcome: Value,
    err_size: usize,
    call: &Call<'_>,
) -> Result<(), CodegenError> {
    let free = |fl: &mut FuncLowering<'_, '_, '_>, fb: &mut FunctionBuilder<'_>| {
        if fl.cg.outcome_allocation == OutcomeAllocation::Heap {
            fl.call_runtime(fb, symbols::RT_OUTCOME_FREE, &[outcome])?;
        }
        Ok::<_, CodegenError>(())
    };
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
    free(fl, fb)?;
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
            // Keep the capacity that the allocator wrote, which includes any
            // tail padding that a parallel task reserved.
            for bytes in forwarded_ranges(payload, fl.abi.outcome_payload_size) {
                let offset = bytes.start as i64;
                let to = fb.ins().iadd_imm_s(own, offset);
                let from = fb.ins().iadd_imm_s(outcome, offset);
                emit_memcpy(fb, to, from, bytes.len(), 8);
            }
        }
        free(fl, fb)?;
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
fn status_word(fb: &mut FunctionBuilder<'_>, status: CallStatus) -> Value {
    fb.ins().iconst(types::I8, i64::from(status.as_u8()))
}

fn branch_on(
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
fn stop_at_held_cancel(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
) -> Result<(), CodegenError> {
    fl.call_runtime(fb, symbols::RT_HELD_CANCEL, &[])?;
    fb.ins().trap(TRAP_INVALID_CALL_STATUS);
    Ok(())
}

/// Take the exit that `status` selects after a call without a payload.
fn dispatch_status(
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
fn unless_cancelled(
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
