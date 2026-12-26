//! MIR [`Rvalue`] lowering: checked trapping arithmetic (`+`, `-`, `*`, `/`, `%`,
//! unary `-`), wrapping arithmetic (`&+`, `&-`, `&*`), casts, comparisons,
//! aggregates, `AllocClass`, `AllocClosure`, `Discriminant`, `IsUnique`,
//! `BoxExistential`, and `WeakLoad`.

use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::{InstBuilder, MemFlagsData, TrapCode, Value, types};
use cranelift_frontend::FunctionBuilder;
use finch_abi::{BufferHeader, OBJ_HEADER_SIZE, ObjHeader, symbols};
use finch_diagnostics::Span;
use finch_mir::{AggregateKind, BinaryOp, MirConst, MirType, Operand, Place, Rvalue, UnaryOp};

use crate::error::CodegenError;
use crate::layout::{ClassLayout, FieldLayout, PTR_CLIF_TYPE, PTR_SIZE};
use crate::lower::elements::element_addr;
use crate::lower::emit::{field_addr, load, store, store_const};
use crate::lower::func::{FuncLowering, LoweredValue, ResolvedPlace, emit_memcpy};
use crate::lower::stmt::store_weak;

/// A helper takes the same closure ABI for borrowed and escaping callers.
/// Keep its ordinary retains and releases balanced with the MIR claim.
/// The creator's frame holds one additional claim until the whole group
/// vanishes together. All outgoing references stay inside that group, so
/// retirement needs no destructor, heap free or collector registration.
/// No other task sees such an object, so it takes only the bytes it needs.
fn allocate_object(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    dest: &Place,
    descriptor: Value,
    layout: &ClassLayout,
) -> Result<Value, CodegenError> {
    if !fl.cg.frame_captures.contains(fl.mir_fn.id, dest) {
        return fl.runtime_value(fb, symbols::RT_ALLOC_OBJ, &[descriptor]);
    }

    let (_, address) = FuncLowering::alloc_temp_slot(fb, layout.alloc_size, layout.alloc_align);
    // Same local, black, unbuffered header as ObjHeader::new_local.
    let count = std::mem::offset_of!(ObjHeader, count);
    store_const(fb, types::I64, 2, address, count);
    let tagged_desc = std::mem::offset_of!(ObjHeader, tagged_desc);
    store(fb, descriptor, address, tagged_desc);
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
            let val = match op {
                Operand::Copy(place) if place.is_array_element() => {
                    // The array keeps an element alive for a borrower.
                    let owned = !dest.whole().is_some_and(|id| fl.mir_fn.is_borrowed(id));
                    fl.read_to_store(fb, place, owned, span)?
                }
                // A borrower reads a literal where the program keeps it.
                Operand::Const(MirConst::String(text))
                    if !text.is_empty()
                        && dest.whole().is_some_and(|id| fl.mir_fn.is_borrowed(id)) =>
                {
                    let literal = fl.cg.string_literals[text];
                    LoweredValue::Scalar(fl.data_addr(fb, literal))
                }
                _ => fl.eval_operand(fb, op, span)?.0,
            };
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
            let Some(&descriptor) = fl.cg.descriptors.class_descs.get(class_id) else {
                return Err(fl.invalid(format!("missing TypeDesc for class {class_id}"), span));
            };
            let descriptor = fl.data_addr(fb, descriptor);
            let layout = fl.cg.layouts.class_layout(fl.cg.mir, *class_id).clone();
            if fields.len() > layout.fields.len() {
                let message = format!("AllocClass {class_id} has too many field initializers");
                return Err(fl.invalid(message, span));
            }
            let object = allocate_object(fl, fb, dest, descriptor, &layout)?;
            for (field, operand) in layout.fields.iter().zip(fields) {
                let addr = field_addr(fb, object, layout.payload_offset + field.offset);
                if field.is_weak {
                    // The runtime replaces the old reference, so there must be none.
                    store_const(fb, PTR_CLIF_TYPE, 0, addr, 0);
                    store_weak(fl, fb, addr, operand, span)?;
                } else {
                    let (value, _) = fl.eval_operand(fb, operand, span)?;
                    store_value_at(fb, addr, value, field.size, field.align);
                }
            }
            fl.write_place(fb, dest, LoweredValue::Scalar(object), span)
        }

        Rvalue::AllocClosure { func, captures } => {
            let Some(&function) = fl.cg.func_ids.get(func) else {
                let message = format!("AllocClosure references unknown function {func}");
                return Err(fl.invalid(message, span));
            };
            let function = fl.func_addr(fb, function);
            let environment = if captures.is_empty() {
                fb.ins().iconst(PTR_CLIF_TYPE, 0)
            } else {
                let (values, types) = eval_operands(fl, fb, captures, span)?;
                let layout = fl.cg.layouts.closure_env_layout(fl.cg.mir, &types);
                let Some(descriptor) = fl.cg.descriptors.closure_env(*func, types) else {
                    return Err(fl.invalid("missing closure environment TypeDesc", span));
                };
                let descriptor = fl.data_addr(fb, descriptor);
                let object = allocate_object(fl, fb, dest, descriptor, &layout)?;
                if fl.cg.mir.lends_receivers {
                    store(fb, function, object, OBJ_HEADER_SIZE);
                }
                store_fields(fb, object, layout.payload_offset, &layout.fields, values);
                object
            };
            store_pair(fl, fb, dest, [function, environment], span)
        }

        Rvalue::Discriminant(place) => {
            let (resolved, ty) = fl.resolve_place(fb, place, span)?;
            let MirType::Enum(eid) = ty else {
                return Err(fl.invalid(format!("Discriminant applied to non-enum {ty:?}"), span));
            };
            let el = fl.cg.layouts.enum_layout(fl.cg.mir, eid).clone();
            let tag_val = if !el.has_tag {
                fb.ins().iconst(types::I32, 0)
            } else if let ResolvedPlace::Addr { addr, .. } = resolved {
                load(fb, types::I32, addr, el.tag_offset)
            } else {
                return Err(fl.invalid("enum place for Discriminant is not addressable", span));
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
            let unique = fl.runtime_value(fb, symbols::RT_RC_IS_UNIQUE, &[handle])?;
            fl.write_place(fb, dest, LoweredValue::Scalar(unique), span)
        }

        Rvalue::BoxExistential { operand, witness } => {
            let (value, ty) = fl.eval_operand(fb, operand, span)?;
            let tables = &fl.cg.descriptors;
            let (Some(&table), Some(&descriptor)) = (
                tables.witness_tables.get(witness),
                tables.witness_box_descs.get(witness),
            ) else {
                return Err(fl.invalid(format!("unknown witness table {witness}"), span));
            };
            // A class handle already has an object header. Any other value
            // moves into a counted box.
            let object = if matches!(ty, MirType::Class(_)) {
                fl.expect_scalar(value, "BoxExistential class", span)?
            } else {
                let descriptor = fl.data_addr(fb, descriptor);
                let object = fl.runtime_value(fb, symbols::RT_ALLOC_OBJ, &[descriptor])?;
                let layout = fl.cg.layouts.boxed_value_layout(fl.cg.mir, &ty);
                let addr = field_addr(fb, object, layout.payload_offset);
                store_value_at(fb, addr, value, layout.payload_size, layout.payload_align);
                object
            };
            let table = fl.data_addr(fb, table);
            store_pair(fl, fb, dest, [object, table], span)
        }

        Rvalue::Take(place) => {
            let (value, _) = fl.read_place(fb, place, span)?;
            fl.write_place(fb, dest, value, span)?;
            fl.empty_place(fb, place, span)
        }

        Rvalue::WeakLoad(place) => {
            let slot = fl.place_addr(fb, place, span)?;
            let object = fl.runtime_value(fb, symbols::RT_WEAK_LOAD, &[slot])?;
            // The result is a handle that may be null or an optional class.
            let Some(MirType::Enum(id)) = fl.cg.mir.place_ty(fl.mir_fn, dest) else {
                return fl.write_place(fb, dest, LoweredValue::Scalar(object), span);
            };
            let layout = fl.cg.layouts.enum_layout(fl.cg.mir, id).clone();
            let addr = fl.place_addr(fb, dest, span)?;
            let case = |fields| layout.variants.iter().find(|v| v.fields.len() == fields);
            let some = case(1);
            let present = fb.ins().icmp_imm_s(IntCC::NotEqual, object, 0);
            let some_tag = some.map_or(1, |v| i64::from(v.tag));
            let some_tag = fb.ins().iconst(types::I32, some_tag);
            let none_tag = case(0).map_or(0, |v| i64::from(v.tag));
            let none_tag = fb.ins().iconst(types::I32, none_tag);
            let tag = fb.ins().select(present, some_tag, none_tag);
            store(fb, tag, addr, layout.tag_offset);
            if let Some(some) = some {
                store(fb, object, addr, some.fields[0].offset);
            }
            Ok(())
        }
    }
}

/// Evaluate operands from left to right.
fn eval_operands(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    operands: &[Operand],
    span: Span,
) -> Result<(Vec<LoweredValue>, Vec<MirType>), CodegenError> {
    let mut values = Vec::with_capacity(operands.len());
    let mut types = Vec::with_capacity(operands.len());
    for operand in operands {
        let (value, ty) = fl.eval_operand(fb, operand, span)?;
        values.push(value);
        types.push(ty);
    }
    Ok((values, types))
}

/// Initialize the fields of a value whose first field begins at `offset`.
fn store_fields(
    fb: &mut FunctionBuilder<'_>,
    base: Value,
    offset: usize,
    fields: &[FieldLayout],
    values: Vec<LoweredValue>,
) {
    for (field, value) in fields.iter().zip(values) {
        let addr = field_addr(fb, base, offset + field.offset);
        store_value_at(fb, addr, value, field.size, field.align);
    }
}

/// Write a closure or an existential, which are both a pair of pointers.
fn store_pair(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    dest: &Place,
    [first, second]: [Value; 2],
    span: Span,
) -> Result<(), CodegenError> {
    let addr = fl.place_addr(fb, dest, span)?;
    store(fb, first, addr, 0);
    store(fb, second, addr, PTR_SIZE);
    Ok(())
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
            _ => Err(fl.invalid(
                format!("UnaryOp::Neg applied to unsupported type {ty:?}"),
                span,
            )),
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
                    return Err(fl.invalid(format!("IntCast applied to non-integer {ty:?}"), span));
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
            _ => Err(fl.invalid(format!("IntToFloat applied to non-integer {ty:?}"), span)),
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

    let signed = is_signed_int(&lhs_ty);
    match op {
        BinaryOp::Add
        | BinaryOp::AddOverflows
        | BinaryOp::Sub
        | BinaryOp::SubOverflows
        | BinaryOp::Mul
        | BinaryOp::MulOverflows => {
            let ins = fb.ins();
            let result = match (op, signed) {
                (BinaryOp::Add | BinaryOp::AddOverflows, true) => ins.sadd_overflow(lhs, rhs),
                (BinaryOp::Add | BinaryOp::AddOverflows, false) => ins.uadd_overflow(lhs, rhs),
                (BinaryOp::Sub | BinaryOp::SubOverflows, true) => ins.ssub_overflow(lhs, rhs),
                (BinaryOp::Sub | BinaryOp::SubOverflows, false) => ins.usub_overflow(lhs, rhs),
                (_, true) => ins.smul_overflow(lhs, rhs),
                (_, false) => ins.umul_overflow(lhs, rhs),
            };
            Ok(overflow_result(fb, op, result))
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
        BinaryOp::Eq | BinaryOp::Ne | BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge => {
            let (float, int) = match op {
                BinaryOp::Eq => (FloatCC::Equal, IntCC::Equal),
                BinaryOp::Ne => (FloatCC::NotEqual, IntCC::NotEqual),
                BinaryOp::Lt => (FloatCC::LessThan, IntCC::SignedLessThan),
                BinaryOp::Le => (FloatCC::LessThanOrEqual, IntCC::SignedLessThanOrEqual),
                BinaryOp::Gt => (FloatCC::GreaterThan, IntCC::SignedGreaterThan),
                _ => (FloatCC::GreaterThanOrEqual, IntCC::SignedGreaterThanOrEqual),
            };
            Ok(if lhs_ty == MirType::Float64 {
                fb.ins().fcmp(float, lhs, rhs)
            } else {
                let int = if signed { int } else { int.unsigned() };
                fb.ins().icmp(int, lhs, rhs)
            })
        }

        // -------------------------------------------------------------------
        // Bitwise operators
        // -------------------------------------------------------------------
        BinaryOp::BitAnd => Ok(fb.ins().band(lhs, rhs)),
        BinaryOp::BitOr => Ok(fb.ins().bor(lhs, rhs)),
        BinaryOp::BitXor => Ok(fb.ins().bxor(lhs, rhs)),
        BinaryOp::Shl => Ok(fb.ins().ishl(lhs, rhs)),
        BinaryOp::Shr => {
            if signed {
                Ok(fb.ins().sshr(lhs, rhs))
            } else {
                Ok(fb.ins().ushr(lhs, rhs))
            }
        }
    }
}

/// Checked arithmetic traps on overflow. A test for overflow returns the flag.
fn overflow_result(
    fb: &mut FunctionBuilder<'_>,
    op: BinaryOp,
    (value, overflow): (Value, Value),
) -> Value {
    if op.is_checked() {
        fb.ins().trapnz(overflow, TrapCode::INTEGER_OVERFLOW);
        value
    } else {
        overflow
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
    if let AggregateKind::Array(elem_ty) = kind {
        return lower_array(fl, fb, dest, elem_ty, operands, span);
    }
    let (values, types) = eval_operands(fl, fb, operands, span)?;
    let (size, fields, tag) = match kind {
        AggregateKind::Tuple => {
            let layout = fl.cg.layouts.tuple_layout(fl.cg.mir, &types);
            (layout.size, layout.fields, None)
        }
        AggregateKind::Struct(id) => {
            let layout = fl.cg.layouts.struct_layout(fl.cg.mir, *id);
            (layout.size, layout.fields.clone(), None)
        }
        AggregateKind::Enum { enum_id, tag } => {
            let layout = fl.cg.layouts.enum_layout(fl.cg.mir, *enum_id);
            if !layout.has_tag {
                return Ok(());
            }
            let Some(variant) = layout.variant_by_tag(*tag) else {
                return Err(fl.invalid(format!("enum {enum_id} has no variant tag {tag}"), span));
            };
            let tag = (i64::from(*tag), layout.tag_offset);
            (layout.size, variant.fields.clone(), Some(tag))
        }
        AggregateKind::Array(_) => return Ok(()),
    };
    if size == 0 {
        return Ok(());
    }
    let addr = fl.place_addr(fb, dest, span)?;
    if let Some((tag, offset)) = tag {
        store_const(fb, types::I32, tag, addr, offset);
    }
    store_fields(fb, addr, 0, &fields, values);
    Ok(())
}

fn lower_array(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    dest: &Place,
    elem_ty: &MirType,
    operands: &[Operand],
    span: Span,
) -> Result<(), CodegenError> {
    if operands.is_empty() {
        let empty = fb.ins().iconst(PTR_CLIF_TYPE, 0);
        return fl.write_place(fb, dest, LoweredValue::Scalar(empty), span);
    }
    let layout = fl.type_layout(elem_ty);
    let ops = fl.elem_ops(fb, elem_ty, span)?;
    let capacity = fb.ins().iconst(types::I64, operands.len() as i64);
    let array = fl.runtime_value(fb, symbols::RT_ARRAY_NEW, &[capacity, ops])?;
    // Nobody else knows the new array. MIR aggregate operands are owned, so
    // each element takes its claims along.
    for (index, operand) in operands.iter().enumerate() {
        let (value, _) = fl.eval_operand(fb, operand, span)?;
        let index = fb.ins().iconst(types::I64, index as i64);
        let slot = element_addr(fb, [array, index], &layout);
        store_value_at(fb, slot, value, layout.size, layout.align);
    }
    store(fb, capacity, array, std::mem::offset_of!(BufferHeader, len));
    fl.write_place(fb, dest, LoweredValue::Scalar(array), span)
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
