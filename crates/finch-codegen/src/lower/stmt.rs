//! MIR [`Statement`] lowering: `Assign`, `WeakStore`, `WeakClear`, `RcInc`,
//! `RcDec` (acyclic/cyclic), `MakeShared`, `MakeSharedLeaves`, `FlushSuspects`,
//! `SetCancelMask`, `PollCheck`, and lifetime/exit-action markers.

use cranelift_codegen::ir::{InstBuilder, MemFlagsData, types};
use cranelift_frontend::FunctionBuilder;
use finch_abi::symbols;
use finch_diagnostics::Span;
use finch_mir::{MirType, Place, Statement, StatementKind};

use crate::descriptors::emit_walk_arc_value;
use crate::error::CodegenError;
use crate::layout::PTR_CLIF_TYPE;
use crate::lower::func::{FuncLowering, LoweredValue, ResolvedPlace};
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
            let (dest_res, _) = fl.resolve_place(fb, dest, span)?;
            let slot_addr = match dest_res {
                ResolvedPlace::Addr { addr, .. } => addr,
                _ => {
                    return Err(CodegenError::InvalidMir {
                        function: fl.mir_fn.symbol.clone(),
                        message: "WeakStore requires an addressable weak field".to_owned(),
                        span,
                    });
                }
            };
            let (val, val_ty) = fl.eval_operand(fb, value, span)?;
            let target_ptr = extract_weak_target_ptr(fl, fb, val, &val_ty, span)?;
            let weak_store_ref = fl.runtime_func_ref(fb, symbols::RT_WEAK_STORE)?;
            fb.ins().call(weak_store_ref, &[slot_addr, target_ptr]);
            // `rt_weak_store` registers a weak slot without consuming a strong reference.
            // If MIR moved an owned strong claim (e.g. temporary `Optional<Class>.some(obj)`)
            // into `WeakStore`, release that strong claim now so the object is not leaked.
            if matches!(value, finch_mir::Operand::Move(_)) && val_ty.needs_arc(fl.cg.mir) {
                let dec_sym = if val_ty.reaches_cycle(fl.cg.mir) {
                    symbols::RT_RC_DEC_CYCLIC
                } else {
                    symbols::RT_RC_DEC_ACYCLIC
                };
                let dec_ref = fl.runtime_func_ref(fb, dec_sym)?;
                fb.ins().call(dec_ref, &[target_ptr]);
            }
            Ok(())
        }

        StatementKind::WeakClear(place) => {
            let (res, _) = fl.resolve_place(fb, place, span)?;
            let slot_addr = match res {
                ResolvedPlace::Addr { addr, .. } => addr,
                _ => {
                    return Err(CodegenError::InvalidMir {
                        function: fl.mir_fn.symbol.clone(),
                        message: "WeakClear requires an addressable weak field".to_owned(),
                        span,
                    });
                }
            };
            let weak_clear_ref = fl.runtime_func_ref(fb, symbols::RT_WEAK_CLEAR)?;
            fb.ins().call(weak_clear_ref, &[slot_addr]);
            Ok(())
        }

        StatementKind::RcInc(place) => lower_rc_op(fl, fb, place, RcOp::Inc, span),

        StatementKind::RcDec { place, cyclic } => {
            // Inside a class `Drop.drop(self)` hook, `self` (`_1`) is already at
            // refcount 0 (`Dead`) inside runtime destruction; elide any verifier-satisfying
            // `RcDec(_1)` so we never double-release `self` in `finch-rt`.
            if place.is_local()
                && fl.mir_fn.params.first() == Some(&place.local)
                && fl
                    .cg
                    .mir
                    .classes
                    .iter()
                    .any(|c| c.drop_fn == Some(fl.mir_fn.id))
            {
                return Ok(());
            }
            lower_rc_op(
                fl,
                fb,
                place,
                if *cyclic {
                    RcOp::DecCyclic
                } else {
                    RcOp::DecAcyclic
                },
                span,
            )
        }

        StatementKind::MakeShared(place) => lower_rc_op(fl, fb, place, RcOp::MakeShared, span),

        StatementKind::MakeSharedLeaves(place) => {
            lower_rc_op(fl, fb, place, RcOp::MakeSharedLeaves, span)
        }

        StatementKind::FlushSuspects => {
            let flush_ref = fl.runtime_func_ref(fb, symbols::RT_FLUSH_SUSPECTS)?;
            let null_ptr = fb.ins().iconst(PTR_CLIF_TYPE, 0);
            fb.ins().call(flush_ref, &[null_ptr]);
            Ok(())
        }

        StatementKind::SetCancelMask(masked) => {
            let mask_ref = fl.runtime_func_ref(fb, symbols::RT_SCOPED_MASK_SET)?;
            let null_task = fb.ins().iconst(PTR_CLIF_TYPE, 0);
            let flag = fb.ins().iconst(types::I8, i64::from(*masked));
            fb.ins().call(mask_ref, &[null_task, flag]);
            Ok(())
        }

        StatementKind::PollCheck => {
            let poll_ref = fl.runtime_func_ref(fb, symbols::RT_POLL_CHECK)?;
            let null_task = fb.ins().iconst(PTR_CLIF_TYPE, 0);
            fb.ins().call(poll_ref, &[null_task]);
            Ok(())
        }

        // Static MIR verification markers; no runtime instructions needed.
        StatementKind::ArmExitAction(_)
        | StatementKind::ConsumeExitAction(_)
        | StatementKind::StorageLive(_)
        | StatementKind::StorageDead(_) => Ok(()),
    }
}

#[derive(Debug, Clone, Copy)]
enum RcOp {
    Inc,
    DecAcyclic,
    DecCyclic,
    MakeShared,
    MakeSharedLeaves,
}

fn lower_rc_op(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    place: &Place,
    op: RcOp,
    span: Span,
) -> Result<(), CodegenError> {
    let (resolved, ty) = fl.resolve_place(fb, place, span)?;
    if !ty.needs_arc(fl.cg.mir) {
        return Ok(());
    }

    let helper_sym = match op {
        RcOp::Inc => symbols::RT_RC_INC,
        RcOp::DecAcyclic => symbols::RT_RC_DEC_ACYCLIC,
        RcOp::DecCyclic => symbols::RT_RC_DEC_CYCLIC,
        RcOp::MakeShared => symbols::RT_MAKE_SHARED,
        RcOp::MakeSharedLeaves => symbols::RT_MAKE_SHARED_LEAVES,
    };
    let helper_ref = fl.runtime_func_ref(fb, helper_sym)?;

    match resolved {
        ResolvedPlace::ZeroSized => Ok(()),
        ResolvedPlace::Var { var, .. } => {
            // Direct heap handle (Class, String, Array, Dict, Set, OpaqueHandle).
            let handle = fb.use_var(var);
            fb.ins().call(helper_ref, &[handle]);
            Ok(())
        }
        ResolvedPlace::Addr {
            addr,
            scalar_ty: Some(_),
            ..
        } => {
            let handle = fb
                .ins()
                .load(PTR_CLIF_TYPE, MemFlagsData::trusted(), addr, 0);
            fb.ins().call(helper_ref, &[handle]);
            Ok(())
        }
        ResolvedPlace::Addr {
            addr,
            scalar_ty: None,
            ..
        } => {
            // Aggregate (struct, tuple, enum, closure, existential): recursively walk ARC slots!
            let dec_acyclic_ref = if matches!(op, RcOp::DecAcyclic | RcOp::DecCyclic) {
                Some(fl.runtime_func_ref(fb, symbols::RT_RC_DEC_ACYCLIC)?)
            } else {
                None
            };
            let dec_cyclic_ref = if matches!(op, RcOp::DecAcyclic | RcOp::DecCyclic) {
                Some(fl.runtime_func_ref(fb, symbols::RT_RC_DEC_CYCLIC)?)
            } else {
                None
            };

            emit_walk_arc_value(
                fb,
                fl.cg.mir,
                &mut fl.cg.layouts,
                addr,
                &ty,
                &mut |fb, handle, field_cyclic| {
                    let target_ref = match op {
                        RcOp::DecAcyclic => dec_acyclic_ref.unwrap(),
                        RcOp::DecCyclic => {
                            if field_cyclic {
                                dec_cyclic_ref.unwrap()
                            } else {
                                dec_acyclic_ref.unwrap()
                            }
                        }
                        _ => helper_ref,
                    };
                    fb.ins().call(target_ref, &[handle]);
                },
            );
            Ok(())
        }
        ResolvedPlace::ArrayElem { .. } => {
            // Uncommon: read element and apply RC op on it.
            let (val, elem_ty) = fl.read_place(fb, place, span)?;
            let layout = fl.type_layout(&elem_ty);
            if let Some(addr) = FuncLowering::materialize_addr(fb, val, &layout) {
                emit_walk_arc_value(
                    fb,
                    fl.cg.mir,
                    &mut fl.cg.layouts,
                    addr,
                    &elem_ty,
                    &mut |fb, handle, _| {
                        fb.ins().call(helper_ref, &[handle]);
                    },
                );
            }
            Ok(())
        }
    }
}

/// Extracts `*mut ObjHeader` (or null for `.none`) from a `WeakStore` or `AllocClass` weak operand.
pub(crate) fn extract_weak_target_ptr(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    val: LoweredValue,
    ty: &MirType,
    span: Span,
) -> Result<cranelift_codegen::ir::Value, CodegenError> {
    match (val, ty) {
        (LoweredValue::Scalar(v), _) => Ok(v),
        (LoweredValue::Addr { addr, .. }, MirType::Enum(eid)) => {
            let el = fl.cg.layouts.enum_layout(fl.cg.mir, *eid).clone();
            let some_var = el.variants.iter().find(|v| v.fields.len() == 1).cloned();
            let null = fb.ins().iconst(PTR_CLIF_TYPE, 0);
            if let Some(sv) = some_var
                && let Some(pf) = sv.fields.first()
            {
                let tag = fb.ins().load(
                    types::I32,
                    MemFlagsData::trusted(),
                    addr,
                    el.tag_offset as i32,
                );
                let is_some = fb.ins().icmp_imm_s(
                    cranelift_codegen::ir::condcodes::IntCC::Equal,
                    tag,
                    sv.tag as i64,
                );
                let payload_ptr = fb.ins().load(
                    PTR_CLIF_TYPE,
                    MemFlagsData::trusted(),
                    addr,
                    pf.offset as i32,
                );
                Ok(fb.ins().select(is_some, payload_ptr, null))
            } else {
                Ok(null)
            }
        }
        _ => Err(CodegenError::InvalidMir {
            function: fl.mir_fn.symbol.clone(),
            message: format!("unsupported WeakStore operand type {ty:?}"),
            span,
        }),
    }
}
