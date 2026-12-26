//! MIR [`Statement`] lowering: `Assign`, `WeakStore`, `WeakClear`, `RcInc`,
//! `RcDec` (acyclic/cyclic), `MakeShared`, `MakeSharedLeaves`, `FlushSuspects`,
//! `SetCancelMask`, `SetKeyCallback`, `PollCheck`, and lifetime/exit-action markers.

use cranelift_codegen::ir::{InstBuilder, Value, condcodes::IntCC, types};
use cranelift_frontend::FunctionBuilder;
use finch_abi::symbols;
use finch_diagnostics::Span;
use finch_mir::{MirType, Operand, Place, Statement, StatementKind};

use crate::error::CodegenError;
use crate::layout::PTR_CLIF_TYPE;
use crate::lower::emit::{load, load_ptr};
use crate::lower::func::{FuncLowering, LoweredValue};
use crate::lower::rvalue;

/// Lowers one MIR [`Statement`] into Cranelift IR instructions.
pub fn lower_statement(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    stmt: &Statement,
) -> Result<(), CodegenError> {
    let span = stmt.span;
    match &stmt.kind {
        StatementKind::Assign { dest, value } => {
            rvalue::lower_assign_rvalue(fl, fb, dest, value, span)
        }

        StatementKind::WeakStore { dest, value } => {
            let slot = fl.place_addr(fb, dest, span)?;
            store_weak(fl, fb, slot, value, span)
        }

        StatementKind::WeakClear(place) => {
            let slot = fl.place_addr(fb, place, span)?;
            fl.call_runtime(fb, symbols::RT_WEAK_CLEAR, &[slot])?;
            Ok(())
        }

        StatementKind::RcInc(place) => lower_rc_op(fl, fb, place, [symbols::RT_RC_INC; 2], span),

        StatementKind::RcDec { place, cyclic } => {
            // Inside a class `Drop.drop(self)` hook, `Emitter::drop_hook` owns
            // keeping `count` non-zero during the call (for any internal retains,
            // field projections, or alias releases of `self`) and restoring
            // `count = 0` (`Dead`) upon return before `destroy_fields` + dealloc.
            // Elide direct `RcDec(_1)` on parameter 0 in O(1) via `fl.is_drop_fn`.
            if fl.is_drop_fn && place.is_local() && fl.mir_fn.params.first() == Some(&place.local) {
                return Ok(());
            }
            let release = if *cyclic {
                RELEASE
            } else {
                [symbols::RT_RC_DEC_ACYCLIC; 2]
            };
            lower_rc_op(fl, fb, place, release, span)
        }

        StatementKind::MakeShared(place) => {
            lower_rc_op(fl, fb, place, [symbols::RT_MAKE_SHARED; 2], span)
        }

        StatementKind::MakeSharedLeaves(place) => {
            lower_rc_op(fl, fb, place, [symbols::RT_MAKE_SHARED_LEAVES; 2], span)
        }

        StatementKind::FlushSuspects => {
            let task = fb.ins().iconst(PTR_CLIF_TYPE, 0);
            fl.call_runtime(fb, symbols::RT_FLUSH_SUSPECTS, &[task])?;
            Ok(())
        }

        StatementKind::SetCancelMask(masked) => {
            let task = fb.ins().iconst(PTR_CLIF_TYPE, 0);
            let flag = fb.ins().iconst(types::I8, i64::from(*masked));
            fl.call_runtime(fb, symbols::RT_SCOPED_MASK_SET, &[task, flag])?;
            Ok(())
        }

        StatementKind::SetKeyCallback(begins) => {
            let flag = fb.ins().iconst(types::I8, i64::from(*begins));
            fl.call_runtime(fb, symbols::RT_KEY_CALLBACK_SET, &[flag])?;
            Ok(())
        }

        StatementKind::PollCheck => {
            let task = fb.ins().iconst(PTR_CLIF_TYPE, 0);
            fl.call_runtime(fb, symbols::RT_POLL_CHECK, &[task])?;
            Ok(())
        }

        // Static MIR verification markers; no runtime instructions needed.
        StatementKind::ArmExitAction(_)
        | StatementKind::ConsumeExitAction(_)
        | StatementKind::Vacated(_)
        | StatementKind::Filled(_)
        | StatementKind::StorageLive(_)
        | StatementKind::StorageDead(_) => Ok(()),
    }
}

/// Give up one owner. A value that can be part of a cycle needs the
/// function that also considers it for collection.
pub(super) const RELEASE: [&str; 2] = [symbols::RT_RC_DEC_ACYCLIC, symbols::RT_RC_DEC_CYCLIC];

/// Apply a pair of runtime functions to every reference in a place. The
/// second one is for references that can be part of a cycle.
fn lower_rc_op(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    place: &Place,
    functions: [&str; 2],
    span: Span,
) -> Result<(), CodegenError> {
    let (value, ty) = fl.read_place(fb, place, span)?;
    if !ty.needs_arc(fl.cg.mir) {
        return Ok(());
    }
    match value {
        LoweredValue::ZeroSized => Ok(()),
        // MIR decided whether this handle can be part of a cycle.
        LoweredValue::Scalar(handle) => {
            fl.call_runtime(fb, functions[1], &[handle])?;
            Ok(())
        }
        LoweredValue::Addr { addr, .. } => fl.for_each_reference(fb, addr, &ty, functions),
    }
}

/// Point a weak slot at the object in `value`, which may be an optional.
/// The slot owns nothing, so an owner that MIR moved here ends.
pub(super) fn store_weak(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    slot: Value,
    value: &Operand,
    span: Span,
) -> Result<(), CodegenError> {
    let (target, ty) = fl.eval_operand(fb, value, span)?;
    let target = match (target, &ty) {
        (LoweredValue::Scalar(target), _) => target,
        (LoweredValue::Addr { addr, .. }, MirType::Enum(id)) => {
            let layout = fl.cg.layouts.enum_layout(fl.cg.mir, *id);
            let null = fb.ins().iconst(PTR_CLIF_TYPE, 0);
            match layout.variants.iter().find(|v| v.fields.len() == 1) {
                Some(some) => {
                    let tag = load(fb, types::I32, addr, layout.tag_offset);
                    let present = fb.ins().icmp_imm_s(IntCC::Equal, tag, i64::from(some.tag));
                    let target = load_ptr(fb, addr, some.fields[0].offset);
                    fb.ins().select(present, target, null)
                }
                None => null,
            }
        }
        _ => return Err(fl.invalid(format!("unsupported weak reference {ty:?}"), span)),
    };
    fl.call_runtime(fb, symbols::RT_WEAK_STORE, &[slot, target])?;
    if matches!(value, Operand::Move(_)) && ty.needs_arc(fl.cg.mir) {
        let release = RELEASE[usize::from(ty.reaches_cycle(fl.cg.mir))];
        fl.call_runtime(fb, release, &[target])?;
    }
    Ok(())
}
