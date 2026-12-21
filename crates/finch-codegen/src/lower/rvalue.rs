//! MIR [`Rvalue`] lowering: checked trapping arithmetic (`+`, `-`, `*`, `/`, `%`,
//! unary `-`), wrapping arithmetic (`&+`, `&-`, `&*`), casts, comparisons,
//! aggregates, `AllocClass`, `AllocClosure`, `Discriminant`, `IsUnique`,
//! `BoxExistential`, and `WeakLoad`.

use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::{InstBuilder, MemFlagsData, TrapCode, Value, types};
use cranelift_frontend::FunctionBuilder;
use cranelift_module::Module;
use finch_abi::{ObjHeader, symbols};
use finch_diagnostics::Span;
use finch_mir::{AggregateKind, BinaryOp, MirType, Operand, Place, Rvalue, UnaryOp};

use crate::error::CodegenError;
use crate::layout::{ClassLayout, PTR_CLIF_TYPE, PTR_SIZE};
use crate::lower::func::{FuncLowering, LoweredValue, ResolvedPlace, emit_memcpy};
use crate::lower::stmt::extract_weak_target_ptr;

/// A helper takes the same closure ABI for borrowed and escaping callers.
/// Keep its ordinary retains and releases balanced with the MIR claim.
/// The creator's frame holds one additional claim until the whole group
/// vanishes together. All outgoing references stay inside that group, so
/// retirement needs no destructor, heap free or collector registration.
fn allocate_object(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    dest: &Place,
    descriptor: Value,
    layout: &ClassLayout,
) -> Result<Value, CodegenError> {
    if !fl.cg.frame_captures.contains(fl.mir_fn.id, dest) {
        let alloc = fl.runtime_func_ref(fb, symbols::RT_ALLOC_OBJ)?;
        let call = fb.ins().call(alloc, &[descriptor]);
        return Ok(fb.inst_results(call)[0]);
    }

    let (_, address) = FuncLowering::alloc_temp_slot(fb, layout.alloc_size, layout.alloc_align);
    let claims = fb.ins().iconst(types::I64, 2);
    // Same local, black, unbuffered header as ObjHeader::new_local.
    fb.ins().store(
        MemFlagsData::trusted(),
        claims,
        address,
        std::mem::offset_of!(ObjHeader, count) as i32,
    );
    fb.ins().store(
        MemFlagsData::trusted(),
        descriptor,
        address,
        std::mem::offset_of!(ObjHeader, tagged_desc) as i32,
    );
    Ok(address)
}

/// Lowers `rvalue` and writes its result into `dest`.
pub fn lower_assign_rvalue(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    dest: &Place,
    rvalue: &Rvalue,
    span: Span,
) -> Result<(), CodegenError> {
    match rvalue {
        Rvalue::Use(op) => {
            let (val, _) = fl.eval_operand(fb, op, span)?;
            fl.write_place(fb, dest, val, span)
        }

        Rvalue::UnaryOp { op, operand } => {
            let val = lower_unary(fl, fb, *op, operand, span)?;
            fl.write_place(fb, dest, LoweredValue::Scalar(val), span)
        }

        Rvalue::BinaryOp { op, lhs, rhs } => {
            let val = lower_binary(fl, fb, *op, lhs, rhs, span)?;
            fl.write_place(fb, dest, LoweredValue::Scalar(val), span)
        }

        Rvalue::Aggregate { kind, operands } => lower_aggregate(fl, fb, dest, kind, operands, span),

        Rvalue::AllocClass { class_id, fields } => {
            let desc_id = *fl.cg.descriptors.class_descs.get(class_id).ok_or_else(|| {
                CodegenError::InvalidMir {
                    function: fl.mir_fn.symbol.clone(),
                    message: format!("missing TypeDesc for class {class_id}"),
                    span,
                }
            })?;
            let gv = fl.cg.object_module.declare_data_in_func(desc_id, fb.func);
            let desc_ptr = fb.ins().symbol_value(PTR_CLIF_TYPE, gv);
            let class_layout = fl.cg.layouts.class_layout(fl.cg.mir, *class_id).clone();
            let obj_ptr = allocate_object(fl, fb, dest, desc_ptr, &class_layout)?;
            for (idx, field_op) in fields.iter().enumerate() {
                let field_layout =
                    class_layout
                        .fields
                        .get(idx)
                        .ok_or_else(|| CodegenError::InvalidMir {
                            function: fl.mir_fn.symbol.clone(),
                            message: format!(
                                "AllocClass {class_id} has too many field initializers"
                            ),
                            span,
                        })?;
                let field_addr = fb.ins().iadd_imm_s(
                    obj_ptr,
                    (class_layout.payload_offset + field_layout.offset) as i64,
                );
                let (val, val_ty) = fl.eval_operand(fb, field_op, span)?;
                if field_layout.is_weak {
                    // Zero-initialize the weak slot pointer before calling `rt_weak_store`.
                    let zero = fb.ins().iconst(PTR_CLIF_TYPE, 0);
                    fb.ins().store(MemFlagsData::trusted(), zero, field_addr, 0);
                    let target_obj = extract_weak_target_ptr(fl, fb, val, &val_ty, span)?;
                    let weak_store_ref = fl.runtime_func_ref(fb, symbols::RT_WEAK_STORE)?;
                    fb.ins().call(weak_store_ref, &[field_addr, target_obj]);
                    if matches!(field_op, Operand::Move(_)) && val_ty.needs_arc(fl.cg.mir) {
                        let dec_sym = if val_ty.reaches_cycle(fl.cg.mir) {
                            symbols::RT_RC_DEC_CYCLIC
                        } else {
                            symbols::RT_RC_DEC_ACYCLIC
                        };
                        let dec_ref = fl.runtime_func_ref(fb, dec_sym)?;
                        fb.ins().call(dec_ref, &[target_obj]);
                    }
                } else {
                    store_value_at(fb, field_addr, val, field_layout.size, field_layout.align);
                }
            }

            fl.write_place(fb, dest, LoweredValue::Scalar(obj_ptr), span)
        }

        Rvalue::AllocClosure { func, captures } => {
            let clif_fid = *fl
                .cg
                .func_ids
                .get(func)
                .ok_or_else(|| CodegenError::InvalidMir {
                    function: fl.mir_fn.symbol.clone(),
                    message: format!("AllocClosure references unknown function {func}"),
                    span,
                })?;
            let fref = fl.func_ref(fb, clif_fid);
            let fn_addr = fb.ins().func_addr(PTR_CLIF_TYPE, fref);

            let env_ptr = if captures.is_empty() {
                fb.ins().iconst(PTR_CLIF_TYPE, 0)
            } else {
                let mut cap_tys = Vec::with_capacity(captures.len());
                let mut cap_vals = Vec::with_capacity(captures.len());
                for op in captures {
                    let (v, ty) = fl.eval_operand(fb, op, span)?;
                    cap_tys.push(ty);
                    cap_vals.push(v);
                }
                let desc_id = *fl
                    .cg
                    .descriptors
                    .closure_env_descs
                    .get(&cap_tys)
                    .ok_or_else(|| CodegenError::InvalidMir {
                        function: fl.mir_fn.symbol.clone(),
                        message: "missing closure environment TypeDesc".to_owned(),
                        span,
                    })?;
                let env_layout = fl.cg.layouts.closure_env_layout(fl.cg.mir, &cap_tys);
                let gv = fl.cg.object_module.declare_data_in_func(desc_id, fb.func);
                let desc_ptr = fb.ins().symbol_value(PTR_CLIF_TYPE, gv);
                let obj_ptr = allocate_object(fl, fb, dest, desc_ptr, &env_layout)?;

                for (field_layout, val) in env_layout.fields.iter().zip(cap_vals) {
                    let faddr = fb.ins().iadd_imm_s(
                        obj_ptr,
                        (env_layout.payload_offset + field_layout.offset) as i64,
                    );
                    store_value_at(fb, faddr, val, field_layout.size, field_layout.align);
                }
                obj_ptr
            };

            let (resolved, _) = fl.resolve_place(fb, dest, span)?;
            let dst_addr = match resolved {
                ResolvedPlace::Addr { addr, .. } => addr,
                _ => {
                    return Err(CodegenError::InvalidMir {
                        function: fl.mir_fn.symbol.clone(),
                        message: "AllocClosure destination must be a 2-word Closure place"
                            .to_owned(),
                        span,
                    });
                }
            };
            fb.ins()
                .store(MemFlagsData::trusted(), fn_addr, dst_addr, 0);
            fb.ins()
                .store(MemFlagsData::trusted(), env_ptr, dst_addr, PTR_SIZE as i32);
            Ok(())
        }

        Rvalue::Discriminant(place) => {
            let (resolved, ty) = fl.resolve_place(fb, place, span)?;
            let MirType::Enum(eid) = ty else {
                return Err(CodegenError::InvalidMir {
                    function: fl.mir_fn.symbol.clone(),
                    message: format!("Discriminant applied to non-enum {ty:?}"),
                    span,
                });
            };
            let el = fl.cg.layouts.enum_layout(fl.cg.mir, eid).clone();
            let tag_val = if !el.has_tag {
                fb.ins().iconst(types::I32, 0)
            } else if let ResolvedPlace::Addr { addr, .. } = resolved {
                fb.ins().load(
                    types::I32,
                    MemFlagsData::trusted(),
                    addr,
                    el.tag_offset as i32,
                )
            } else {
                return Err(CodegenError::InvalidMir {
                    function: fl.mir_fn.symbol.clone(),
                    message: "enum place for Discriminant is not addressable".to_owned(),
                    span,
                });
            };
            // Match the destination local's integer width (e.g. `Int32`/`UInt32` or `Int`/`I64`).
            let dest_ty = fl
                .cg
                .mir
                .place_ty(fl.mir_fn, dest)
                .unwrap_or(MirType::u32());
            let final_tag = match dest_ty {
                MirType::Int { bits: 64, .. } => fb.ins().uextend(types::I64, tag_val),
                MirType::Int { bits: 16, .. } => fb.ins().ireduce(types::I16, tag_val),
                MirType::Int { bits: 8, .. } => fb.ins().ireduce(types::I8, tag_val),
                _ => tag_val,
            };
            fl.write_place(fb, dest, LoweredValue::Scalar(final_tag), span)
        }

        Rvalue::SameBuffer(a, b) => {
            let (lhs, _) = fl.read_place(fb, a, span)?;
            let (rhs, _) = fl.read_place(fb, b, span)?;
            let same = fb.ins().icmp(
                IntCC::Equal,
                fl.expect_scalar(lhs, "SameBuffer", span)?,
                fl.expect_scalar(rhs, "SameBuffer", span)?,
            );
            fl.write_place(fb, dest, LoweredValue::Scalar(same), span)
        }

        Rvalue::IsUnique(place) => {
            let (val, _) = fl.read_place(fb, place, span)?;
            let handle = fl.expect_scalar(val, "IsUnique", span)?;
            let is_unique_ref = fl.runtime_func_ref(fb, symbols::RT_RC_IS_UNIQUE)?;
            let call = fb.ins().call(is_unique_ref, &[handle]);
            let res = fb.inst_results(call)[0];
            fl.write_place(fb, dest, LoweredValue::Scalar(res), span)
        }

        Rvalue::BoxExistential { operand, witness } => {
            let (val, val_ty) = fl.eval_operand(fb, operand, span)?;
            let wt_data_id = *fl
                .cg
                .descriptors
                .witness_tables
                .get(witness)
                .ok_or_else(|| CodegenError::InvalidMir {
                    function: fl.mir_fn.symbol.clone(),
                    message: format!("unknown witness table {witness} in BoxExistential"),
                    span,
                })?;
            let box_desc_id = *fl
                .cg
                .descriptors
                .witness_box_descs
                .get(witness)
                .ok_or_else(|| CodegenError::InvalidMir {
                    function: fl.mir_fn.symbol.clone(),
                    message: format!("missing boxed TypeDesc for witness {witness}"),
                    span,
                })?;

            // If concrete value is already a Class handle, reuse its ObjHeader directly;
            // otherwise allocate an ARC box via `rt_alloc_obj` and copy the value into payload.
            let payload_obj = match val_ty {
                MirType::Class(_) => fl.expect_scalar(val, "BoxExistential class", span)?,
                _ => {
                    let gv = fl
                        .cg
                        .object_module
                        .declare_data_in_func(box_desc_id, fb.func);
                    let desc_ptr = fb.ins().symbol_value(PTR_CLIF_TYPE, gv);
                    let alloc_ref = fl.runtime_func_ref(fb, symbols::RT_ALLOC_OBJ)?;
                    let call = fb.ins().call(alloc_ref, &[desc_ptr]);
                    let obj_ptr = fb.inst_results(call)[0];
                    let box_layout = fl.cg.layouts.boxed_value_layout(fl.cg.mir, &val_ty);
                    let payload_addr = fb
                        .ins()
                        .iadd_imm_s(obj_ptr, box_layout.payload_offset as i64);
                    store_value_at(
                        fb,
                        payload_addr,
                        val,
                        box_layout.payload_size,
                        box_layout.payload_align,
                    );
                    obj_ptr
                }
            };

            let wt_gv = fl
                .cg
                .object_module
                .declare_data_in_func(wt_data_id, fb.func);
            let wt_ptr = fb.ins().symbol_value(PTR_CLIF_TYPE, wt_gv);

            let (resolved, _) = fl.resolve_place(fb, dest, span)?;
            let dst_addr = match resolved {
                ResolvedPlace::Addr { addr, .. } => addr,
                _ => {
                    return Err(CodegenError::InvalidMir {
                        function: fl.mir_fn.symbol.clone(),
                        message: "BoxExistential destination must be a 2-word Existential place"
                            .to_owned(),
                        span,
                    });
                }
            };
            fb.ins()
                .store(MemFlagsData::trusted(), payload_obj, dst_addr, 0);
            fb.ins()
                .store(MemFlagsData::trusted(), wt_ptr, dst_addr, PTR_SIZE as i32);
            Ok(())
        }

        Rvalue::WeakLoad(place) => {
            let (resolved, _) = fl.resolve_place(fb, place, span)?;
            let slot_addr = match resolved {
                ResolvedPlace::Addr { addr, .. } => addr,
                _ => {
                    return Err(CodegenError::InvalidMir {
                        function: fl.mir_fn.symbol.clone(),
                        message: "WeakLoad requires an addressable weak field".to_owned(),
                        span,
                    });
                }
            };
            let weak_load_ref = fl.runtime_func_ref(fb, symbols::RT_WEAK_LOAD)?;
            let call = fb.ins().call(weak_load_ref, &[slot_addr]);
            let upgraded_ptr = fb.inst_results(call)[0];

            // Destination can either be a raw nullable handle (`Class` / `RawPtr`) or an
            // `Optional<Class>` enum (`none` = tag 0, `some(Class)` = tag 1).
            let dest_ty = fl
                .cg
                .mir
                .place_ty(fl.mir_fn, dest)
                .unwrap_or(MirType::RawPtr);
            match dest_ty {
                MirType::Enum(eid) => {
                    let el = fl.cg.layouts.enum_layout(fl.cg.mir, eid).clone();
                    let (dest_res, _) = fl.resolve_place(fb, dest, span)?;
                    let dst_addr = match dest_res {
                        ResolvedPlace::Addr { addr, .. } => addr,
                        _ => {
                            return Err(CodegenError::InvalidMir {
                                function: fl.mir_fn.symbol.clone(),
                                message: "WeakLoad enum destination must be addressable".to_owned(),
                                span,
                            });
                        }
                    };
                    // Find `.some` variant (first variant with 1 payload field) and `.none` (0 fields).
                    let none_tag = el
                        .variants
                        .iter()
                        .find(|v| v.fields.is_empty())
                        .map_or(0, |v| v.tag);
                    let some_var = el.variants.iter().find(|v| v.fields.len() == 1).cloned();
                    let is_non_null = fb.ins().icmp_imm_s(IntCC::NotEqual, upgraded_ptr, 0);
                    let some_tag = some_var.as_ref().map_or(1, |v| v.tag);
                    let tag_some = fb.ins().iconst(types::I32, some_tag as i64);
                    let tag_none = fb.ins().iconst(types::I32, none_tag as i64);
                    let tag = fb.ins().select(is_non_null, tag_some, tag_none);
                    fb.ins()
                        .store(MemFlagsData::trusted(), tag, dst_addr, el.tag_offset as i32);
                    if let Some(sv) = some_var
                        && let Some(pf) = sv.fields.first()
                    {
                        fb.ins().store(
                            MemFlagsData::trusted(),
                            upgraded_ptr,
                            dst_addr,
                            pf.offset as i32,
                        );
                    }
                    Ok(())
                }
                _ => fl.write_place(fb, dest, LoweredValue::Scalar(upgraded_ptr), span),
            }
        }
    }
}

fn lower_unary(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    op: UnaryOp,
    operand: &Operand,
    span: Span,
) -> Result<Value, CodegenError> {
    let (val, ty) = fl.eval_operand(fb, operand, span)?;
    let v = fl.expect_scalar(val, "UnaryOp", span)?;

    match op {
        UnaryOp::Neg => match ty {
            MirType::Float64 => Ok(fb.ins().fneg(v)),
            MirType::Int { bits, signed } => {
                let clif_ty = int_clif_ty(bits);
                let zero = fb.ins().iconst(clif_ty, 0);
                let (res, ovf) = if signed {
                    fb.ins().ssub_overflow(zero, v)
                } else {
                    fb.ins().usub_overflow(zero, v)
                };
                fb.ins().trapnz(ovf, TrapCode::INTEGER_OVERFLOW);
                Ok(res)
            }
            _ => Err(CodegenError::InvalidMir {
                function: fl.mir_fn.symbol.clone(),
                message: format!("UnaryOp::Neg applied to unsupported type {ty:?}"),
                span,
            }),
        },

        UnaryOp::Not => {
            // Canonical Bool `0/1`: flip bit 0 with `bxor_imm_s 1`.
            Ok(fb.ins().bxor_imm_s(v, 1))
        }

        UnaryOp::BitNot => Ok(fb.ins().bnot(v)),

        UnaryOp::IntCast { to_bits, to_signed } => {
            let (from_bits, from_signed) = match ty {
                MirType::Int { bits, signed } => (bits, signed),
                MirType::Bool => (8, false),
                _ => {
                    return Err(CodegenError::InvalidMir {
                        function: fl.mir_fn.symbol.clone(),
                        message: format!("IntCast applied to non-integer {ty:?}"),
                        span,
                    });
                }
            };
            let dst_ty = int_clif_ty(to_bits);
            if from_bits == to_bits {
                // Same bit width: reinterpreting bits.
                let _ = to_signed;
                Ok(v)
            } else if from_bits < to_bits {
                if from_signed {
                    Ok(fb.ins().sextend(dst_ty, v))
                } else {
                    Ok(fb.ins().uextend(dst_ty, v))
                }
            } else {
                Ok(fb.ins().ireduce(dst_ty, v))
            }
        }

        UnaryOp::IntToFloat => match ty {
            MirType::Int { bits, signed } => {
                let widened = if bits < 32 {
                    if signed {
                        fb.ins().sextend(types::I32, v)
                    } else {
                        fb.ins().uextend(types::I32, v)
                    }
                } else {
                    v
                };
                if signed {
                    Ok(fb.ins().fcvt_from_sint(types::F64, widened))
                } else {
                    Ok(fb.ins().fcvt_from_uint(types::F64, widened))
                }
            }
            _ => Err(CodegenError::InvalidMir {
                function: fl.mir_fn.symbol.clone(),
                message: format!("IntToFloat applied to non-integer {ty:?}"),
                span,
            }),
        },

        UnaryOp::FloatToInt { to_bits, to_signed } => {
            let wide = if to_signed {
                fb.ins().fcvt_to_sint(types::I64, v)
            } else {
                fb.ins().fcvt_to_uint(types::I64, v)
            };
            if to_bits == 64 {
                Ok(wide)
            } else {
                Ok(fb.ins().ireduce(int_clif_ty(to_bits), wide))
            }
        }

        UnaryOp::FloatToBits => Ok(fb.ins().bitcast(types::I64, MemFlagsData::new(), v)),

        UnaryOp::BitsToFloat => Ok(fb.ins().bitcast(types::F64, MemFlagsData::new(), v)),
    }
}

fn lower_binary(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    op: BinaryOp,
    lhs_op: &Operand,
    rhs_op: &Operand,
    span: Span,
) -> Result<Value, CodegenError> {
    let (lhs_val, lhs_ty) = fl.eval_operand(fb, lhs_op, span)?;
    let (rhs_val, _rhs_ty) = fl.eval_operand(fb, rhs_op, span)?;
    let lhs = fl.expect_scalar(lhs_val, "BinaryOp lhs", span)?;
    let rhs = fl.expect_scalar(rhs_val, "BinaryOp rhs", span)?;

    match op {
        // -------------------------------------------------------------------
        // Checked trapping integer arithmetic (ALL build modes, historical design archive: `book/cranelift.md`)
        // -------------------------------------------------------------------
        BinaryOp::Add => {
            let signed = is_signed_int(&lhs_ty);
            let (res, ovf) = if signed {
                fb.ins().sadd_overflow(lhs, rhs)
            } else {
                fb.ins().uadd_overflow(lhs, rhs)
            };
            fb.ins().trapnz(ovf, TrapCode::INTEGER_OVERFLOW);
            Ok(res)
        }
        BinaryOp::Sub => {
            let signed = is_signed_int(&lhs_ty);
            let (res, ovf) = if signed {
                fb.ins().ssub_overflow(lhs, rhs)
            } else {
                fb.ins().usub_overflow(lhs, rhs)
            };
            fb.ins().trapnz(ovf, TrapCode::INTEGER_OVERFLOW);
            Ok(res)
        }
        BinaryOp::Mul => {
            let signed = is_signed_int(&lhs_ty);
            let (res, ovf) = if signed {
                fb.ins().smul_overflow(lhs, rhs)
            } else {
                fb.ins().umul_overflow(lhs, rhs)
            };
            fb.ins().trapnz(ovf, TrapCode::INTEGER_OVERFLOW);
            Ok(res)
        }
        BinaryOp::Div | BinaryOp::Rem => {
            // Explicit zero-divisor trap guard.
            fb.ins().trapz(rhs, TrapCode::INTEGER_DIVISION_BY_ZERO);
            match lhs_ty {
                MirType::Int { bits, signed: true } => {
                    // Explicit `MIN / -1` and `MIN % -1` signed overflow trap guard!
                    let min_val = signed_min(bits);
                    let is_min = fb.ins().icmp_imm_s(IntCC::Equal, lhs, min_val);
                    let is_neg1 = fb.ins().icmp_imm_s(IntCC::Equal, rhs, -1);
                    let ovf = fb.ins().band(is_min, is_neg1);
                    fb.ins().trapnz(ovf, TrapCode::INTEGER_OVERFLOW);
                    if op == BinaryOp::Div {
                        Ok(fb.ins().sdiv(lhs, rhs))
                    } else {
                        Ok(fb.ins().srem(lhs, rhs))
                    }
                }
                _ => {
                    if op == BinaryOp::Div {
                        Ok(fb.ins().udiv(lhs, rhs))
                    } else {
                        Ok(fb.ins().urem(lhs, rhs))
                    }
                }
            }
        }

        // -------------------------------------------------------------------
        // Explicit wrapping integer arithmetic (`&+`, `&-`, `&*`)
        // -------------------------------------------------------------------
        BinaryOp::WrapAdd => Ok(fb.ins().iadd(lhs, rhs)),
        BinaryOp::WrapSub => Ok(fb.ins().isub(lhs, rhs)),
        BinaryOp::WrapMul => Ok(fb.ins().imul(lhs, rhs)),

        // -------------------------------------------------------------------
        // IEEE-754 Float64 arithmetic
        // -------------------------------------------------------------------
        BinaryOp::FAdd => Ok(fb.ins().fadd(lhs, rhs)),
        BinaryOp::FSub => Ok(fb.ins().fsub(lhs, rhs)),
        BinaryOp::FMul => Ok(fb.ins().fmul(lhs, rhs)),
        BinaryOp::FDiv => Ok(fb.ins().fdiv(lhs, rhs)),

        // -------------------------------------------------------------------
        // Comparisons -> canonical `Bool` (`0` or `1` in `I8`)
        // -------------------------------------------------------------------
        BinaryOp::Eq => Ok(emit_cmp(
            fb,
            &lhs_ty,
            lhs,
            rhs,
            FloatCC::Equal,
            IntCC::Equal,
            IntCC::Equal,
        )),
        BinaryOp::Ne => Ok(emit_cmp(
            fb,
            &lhs_ty,
            lhs,
            rhs,
            FloatCC::NotEqual,
            IntCC::NotEqual,
            IntCC::NotEqual,
        )),
        BinaryOp::Lt => Ok(emit_cmp(
            fb,
            &lhs_ty,
            lhs,
            rhs,
            FloatCC::LessThan,
            IntCC::SignedLessThan,
            IntCC::UnsignedLessThan,
        )),
        BinaryOp::Le => Ok(emit_cmp(
            fb,
            &lhs_ty,
            lhs,
            rhs,
            FloatCC::LessThanOrEqual,
            IntCC::SignedLessThanOrEqual,
            IntCC::UnsignedLessThanOrEqual,
        )),
        BinaryOp::Gt => Ok(emit_cmp(
            fb,
            &lhs_ty,
            lhs,
            rhs,
            FloatCC::GreaterThan,
            IntCC::SignedGreaterThan,
            IntCC::UnsignedGreaterThan,
        )),
        BinaryOp::Ge => Ok(emit_cmp(
            fb,
            &lhs_ty,
            lhs,
            rhs,
            FloatCC::GreaterThanOrEqual,
            IntCC::SignedGreaterThanOrEqual,
            IntCC::UnsignedGreaterThanOrEqual,
        )),

        // -------------------------------------------------------------------
        // Bitwise operators
        // -------------------------------------------------------------------
        BinaryOp::BitAnd => Ok(fb.ins().band(lhs, rhs)),
        BinaryOp::BitOr => Ok(fb.ins().bor(lhs, rhs)),
        BinaryOp::BitXor => Ok(fb.ins().bxor(lhs, rhs)),
        BinaryOp::Shl => Ok(fb.ins().ishl(lhs, rhs)),
        BinaryOp::Shr => {
            if is_signed_int(&lhs_ty) {
                Ok(fb.ins().sshr(lhs, rhs))
            } else {
                Ok(fb.ins().ushr(lhs, rhs))
            }
        }
    }
}

fn lower_aggregate(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    dest: &Place,
    kind: &AggregateKind,
    operands: &[Operand],
    span: Span,
) -> Result<(), CodegenError> {
    match kind {
        AggregateKind::Tuple => {
            let mut vals = Vec::with_capacity(operands.len());
            let mut tys = Vec::with_capacity(operands.len());
            for op in operands {
                let (v, t) = fl.eval_operand(fb, op, span)?;
                vals.push(v);
                tys.push(t);
            }
            let layout = fl.cg.layouts.tuple_layout(fl.cg.mir, &tys);
            if layout.size == 0 {
                return Ok(());
            }
            let (resolved, _) = fl.resolve_place(fb, dest, span)?;
            let ResolvedPlace::Addr { addr: dst_addr, .. } = resolved else {
                return Err(CodegenError::InvalidMir {
                    function: fl.mir_fn.symbol.clone(),
                    message: "tuple aggregate destination must be addressable".to_owned(),
                    span,
                });
            };
            for (field, val) in layout.fields.iter().zip(vals) {
                let faddr = if field.offset == 0 {
                    dst_addr
                } else {
                    fb.ins().iadd_imm_s(dst_addr, field.offset as i64)
                };
                store_value_at(fb, faddr, val, field.size, field.align);
            }
            Ok(())
        }

        AggregateKind::Struct(sid) => {
            let mut vals = Vec::with_capacity(operands.len());
            for op in operands {
                let (v, _) = fl.eval_operand(fb, op, span)?;
                vals.push(v);
            }
            let layout = fl.cg.layouts.struct_layout(fl.cg.mir, *sid).clone();
            if layout.size == 0 {
                return Ok(());
            }
            let (resolved, _) = fl.resolve_place(fb, dest, span)?;
            let ResolvedPlace::Addr { addr: dst_addr, .. } = resolved else {
                return Err(CodegenError::InvalidMir {
                    function: fl.mir_fn.symbol.clone(),
                    message: format!("struct {sid} aggregate destination must be addressable"),
                    span,
                });
            };
            for (field, val) in layout.fields.iter().zip(vals) {
                let faddr = if field.offset == 0 {
                    dst_addr
                } else {
                    fb.ins().iadd_imm_s(dst_addr, field.offset as i64)
                };
                store_value_at(fb, faddr, val, field.size, field.align);
            }
            Ok(())
        }

        AggregateKind::Enum { enum_id, tag } => {
            let mut vals = Vec::with_capacity(operands.len());
            for op in operands {
                let (v, _) = fl.eval_operand(fb, op, span)?;
                vals.push(v);
            }
            let layout = fl.cg.layouts.enum_layout(fl.cg.mir, *enum_id).clone();
            if !layout.has_tag {
                return Ok(());
            }
            let variant =
                layout
                    .variant_by_tag(*tag)
                    .cloned()
                    .ok_or_else(|| CodegenError::InvalidMir {
                        function: fl.mir_fn.symbol.clone(),
                        message: format!("enum {enum_id} has no variant tag {tag}"),
                        span,
                    })?;
            let (resolved, _) = fl.resolve_place(fb, dest, span)?;
            let ResolvedPlace::Addr { addr: dst_addr, .. } = resolved else {
                return Err(CodegenError::InvalidMir {
                    function: fl.mir_fn.symbol.clone(),
                    message: format!("enum {enum_id} aggregate destination must be addressable"),
                    span,
                });
            };
            let tag_val = fb.ins().iconst(types::I32, *tag as i64);
            fb.ins().store(
                MemFlagsData::trusted(),
                tag_val,
                dst_addr,
                layout.tag_offset as i32,
            );
            for (field, val) in variant.fields.iter().zip(vals) {
                let faddr = fb.ins().iadd_imm_s(dst_addr, field.offset as i64);
                store_value_at(fb, faddr, val, field.size, field.align);
            }
            Ok(())
        }

        AggregateKind::Array(elem_ty) => {
            if operands.is_empty() {
                let empty = fb.ins().iconst(PTR_CLIF_TYPE, 0);
                return fl.write_place(fb, dest, LoweredValue::Scalar(empty), span);
            }
            let ops_data_id = *fl
                .cg
                .descriptors
                .array_elem_ops
                .get(elem_ty)
                .ok_or_else(|| CodegenError::InvalidMir {
                    function: fl.mir_fn.symbol.clone(),
                    message: format!("missing ElemOps descriptor for array of {elem_ty:?}"),
                    span,
                })?;
            let elem_layout = fl.type_layout(elem_ty);
            let ops_gv = fl
                .cg
                .object_module
                .declare_data_in_func(ops_data_id, fb.func);
            let ops_ptr = fb.ins().symbol_value(PTR_CLIF_TYPE, ops_gv);
            let cap = fb.ins().iconst(types::I64, operands.len() as i64);
            let new_ref = fl.runtime_func_ref(fb, symbols::RT_ARRAY_NEW)?;
            let call = fb.ins().call(new_ref, &[cap, ops_ptr]);
            let mut arr_handle = fb.inst_results(call)[0];

            let push_ref = fl.runtime_func_ref(fb, symbols::RT_ARRAY_PUSH)?;
            let (_, elem_tmp) =
                FuncLowering::alloc_temp_slot(fb, elem_layout.size, elem_layout.align);
            for op in operands {
                let (val, _) = fl.eval_operand(fb, op, span)?;
                store_value_at(fb, elem_tmp, val, elem_layout.size, elem_layout.align);
                let push_call = fb.ins().call(push_ref, &[arr_handle, elem_tmp, ops_ptr]);
                arr_handle = fb.inst_results(push_call)[0];
                // MIR aggregate operands are owned. rt_array_push borrows the
                // slot and retains its own copy, so drop our claim once.
                if elem_ty.needs_arc(fl.cg.mir) {
                    let acyclic = fl.runtime_func_ref(fb, symbols::RT_RC_DEC_ACYCLIC)?;
                    let cyclic = fl.runtime_func_ref(fb, symbols::RT_RC_DEC_CYCLIC)?;
                    crate::descriptors::emit_walk_arc_value(
                        fb,
                        fl.cg.mir,
                        &mut fl.cg.layouts,
                        elem_tmp,
                        elem_ty,
                        &mut |fb, handle, reaches_cycle| {
                            fb.ins()
                                .call(if reaches_cycle { cyclic } else { acyclic }, &[handle]);
                        },
                    );
                }
            }
            fl.write_place(fb, dest, LoweredValue::Scalar(arr_handle), span)
        }
    }
}

/// Stores `val` into memory at `dst_addr`.
pub fn store_value_at(
    fb: &mut FunctionBuilder<'_>,
    dst_addr: Value,
    val: LoweredValue,
    size: usize,
    align: usize,
) {
    match val {
        LoweredValue::ZeroSized => {}
        LoweredValue::Scalar(v) => {
            fb.ins().store(MemFlagsData::trusted(), v, dst_addr, 0);
        }
        LoweredValue::Addr { addr: src_addr, .. } => {
            emit_memcpy(fb, dst_addr, src_addr, size, align);
        }
    }
}

fn emit_cmp(
    fb: &mut FunctionBuilder<'_>,
    lhs_ty: &MirType,
    lhs: Value,
    rhs: Value,
    fcc: FloatCC,
    signed_cc: IntCC,
    unsigned_cc: IntCC,
) -> Value {
    if matches!(lhs_ty, MirType::Float64) {
        fb.ins().fcmp(fcc, lhs, rhs)
    } else {
        let cc = if is_signed_int(lhs_ty) {
            signed_cc
        } else {
            unsigned_cc
        };
        fb.ins().icmp(cc, lhs, rhs)
    }
}

const fn is_signed_int(ty: &MirType) -> bool {
    matches!(ty, MirType::Int { signed: true, .. })
}

const fn int_clif_ty(bits: u8) -> types::Type {
    match bits {
        8 => types::I8,
        16 => types::I16,
        32 => types::I32,
        _ => types::I64,
    }
}

const fn signed_min(bits: u8) -> i64 {
    match bits {
        8 => i8::MIN as i64,
        16 => i16::MIN as i64,
        32 => i32::MIN as i64,
        _ => i64::MIN,
    }
}
