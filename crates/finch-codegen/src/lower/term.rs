//! MIR [`Terminator`] lowering: `Goto`, `SwitchInt`, `Return`, `PropagateError`,
//! `PropagateCancel`, `Trap`, `Unreachable`, and direct/indirect/witness/runtime/foreign
//! `Call` (supporting both direct leaf ABI and 3-exit `Ok | Err | Cancel` ABI).
//!
//! This file dispatches terminators and holds what every call shares: its
//! evaluated arguments, its exits and the way out of the function. Each
//! child module lowers one kind of call. `finch_call` calls Finch code and
//! `status` takes the exit that a returned status selects.

use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{Block, InstBuilder, TrapCode, Value, types};
use cranelift_frontend::{FunctionBuilder, Switch};
use finch_abi::{
    CallStatus, OUTCOME_FLAG_PAYLOAD_INITIALIZED, OUTCOME_FLAGS_OFFSET, OUTCOME_HEADER_SIZE,
    OUTCOME_STATUS_OFFSET, traps,
};
use finch_diagnostics::Span;
use finch_mir::{LocalId, MirType, Operand, Place, Terminator, TerminatorKind, TrapReason};

use self::finch_call::lower_call;
use self::status::status_word;
use crate::abi::FuncAbiMode;
use crate::error::CodegenError;
use crate::layout::TypeLayout;
use crate::lower::emit::{emit_memcpy, store, store_const};
use crate::lower::func::{FuncLowering, LoweredValue};
use crate::lower::rvalue::store_value_at;

mod boundary;
mod callbacks;
mod externs;
mod finch_call;
mod plan;
mod runtime;
pub(crate) mod service;
mod status;
mod tasks;

pub(super) use tasks::ParThunkEntry;

/// A reason of the trap table as the code of a Cranelift trap. The codes
/// that Cranelift keeps for itself start at 251.
const fn user(reason: u32) -> TrapCode {
    TrapCode::unwrap_user(reason as u8)
}

/// Traps that only Finch raises. Each carries its reason from
/// [`finch_abi::traps`], so the trap table needs no second list.
pub const TRAP_INVALID_CALL_STATUS: TrapCode = user(traps::CALL_STATUS);
pub const TRAP_PRECONDITION_FAILED: TrapCode = user(traps::PRECONDITION);
pub const TRAP_UNREACHABLE: TrapCode = user(traps::UNREACHABLE);

/// Maps a MIR [`TrapReason`] to a Cranelift [`TrapCode`]. Three reasons use
/// the code that Cranelift's own checked instructions raise.
pub const fn trap_code_for_reason(reason: &TrapReason) -> TrapCode {
    match reason {
        TrapReason::IntegerOverflow => TrapCode::INTEGER_OVERFLOW,
        TrapReason::DivisionByZero => TrapCode::INTEGER_DIVISION_BY_ZERO,
        TrapReason::IndexOutOfBounds => TrapCode::HEAP_OUT_OF_BOUNDS,
        other => user(other.code()),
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
