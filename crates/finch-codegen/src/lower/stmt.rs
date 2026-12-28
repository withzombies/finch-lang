//! MIR [`Statement`] lowering: `Assign`, `WeakStore`, `WeakClear`, `RcInc`,
//! `RcDec` (acyclic/cyclic), `MakeShared`, `MakeSharedLeaves`, `FlushSuspects`,
//! `SetCancelMask`, `SetKeyCallback`, `PollCheck`, and lifetime/exit-action markers.

use cranelift_codegen::ir::{InstBuilder, Value, condcodes::IntCC, types};
use cranelift_frontend::FunctionBuilder;
use cranelift_module::{Linkage, Module as _};
use finch_abi::{counts::counter_of, symbols};
use finch_diagnostics::Span;
use finch_mir::{MarkUse, OPT_SOME_TAG, Operand, Place, Statement, StatementKind};

use crate::error::CodegenError;
use crate::layout::PTR_CLIF_TYPE;
use crate::lower::ModuleSlot;
use crate::lower::emit::{RELEASE, data_addr, load, load_ptr, store};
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

        StatementKind::Mark(number) => match fl.cg.mir.mark_use {
            MarkUse::Tell => lower_mark(fl, fb, *number),
            MarkUse::Count => lower_count(fl, fb, *number),
        },

        // Static MIR verification markers; no runtime instructions needed.
        StatementKind::ArmExitAction(_)
        | StatementKind::ConsumeExitAction(_)
        | StatementKind::Vacated(_)
        | StatementKind::Filled(_)
        | StatementKind::StorageLive(_)
        | StatementKind::StorageDead(_) => Ok(()),
    }
}

/// Tell the runner once that a test came here. Afterwards this is one read,
/// which leaves the byte in the cache of every core.
///
/// The byte changes after the record is written. So whoever finds it set can
/// stop the process, and the place is not lost. Tasks that come here together
/// the first time can each write the record.
fn lower_mark(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    number: u32,
) -> Result<(), CodegenError> {
    let marks = fl.cg.module_slot(ModuleSlot::Marks)?;
    let marks = data_addr(&mut fl.cg.object_module, fb, marks);
    let known = load(fb, types::I8, marks, number as usize);
    let (first, next) = (fb.create_block(), fb.create_block());
    fb.set_cold_block(first);
    fb.ins().brif(known, next, &[], first, &[]);
    fb.seal_block(first);
    fb.switch_to_block(first);
    let place = fb.ins().iconst(types::I64, i64::from(number));
    fl.call_runtime(fb, symbols::RT_TEST_REACHED, &[place])?;
    let set = fb.ins().iconst(types::I8, 1);
    store(fb, set, marks, number as usize);
    fb.ins().jump(next, &[]);
    fb.seal_block(next);
    fb.switch_to_block(next);
    Ok(())
}

/// Add one to the counter of a place. The number that would be zero again after
/// 255 is one, because zero means that no try came here.
fn lower_count(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    number: u32,
) -> Result<(), CodegenError> {
    let counters = symbols::TEST_COUNTS;
    let module = &mut fl.cg.object_module;
    let counters = module.declare_data(counters, Linkage::Import, true, false)?;
    let counters = data_addr(module, fb, counters);
    let counter = counter_of(number);
    let count = load(fb, types::I8, counters, counter);
    let count = fb.ins().uextend(types::I32, count);
    let more = fb.ins().iadd_imm_s(count, 1);
    let carry = fb.ins().ushr_imm_u(more, 8);
    let more = fb.ins().iadd(more, carry);
    let more = fb.ins().ireduce(types::I8, more);
    store(fb, more, counters, counter);
    Ok(())
}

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
    let optional = fl.cg.layouts.optional_layout(fl.cg.mir, &ty);
    let target = match (target, optional) {
        (LoweredValue::Scalar(target), _) => target,
        (LoweredValue::Addr { addr, .. }, Some(optional)) => {
            let null = fb.ins().iconst(PTR_CLIF_TYPE, 0);
            let tag = load(fb, types::I32, addr, optional.tag_offset);
            let some = i64::from(OPT_SOME_TAG);
            let present = fb.ins().icmp_imm_s(IntCC::Equal, tag, some);
            let target = load_ptr(fb, addr, optional.some.offset);
            fb.ins().select(present, target, null)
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
