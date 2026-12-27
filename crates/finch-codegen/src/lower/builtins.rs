//! Lower trusted Finch declarations to their private, flat C signatures.

use cranelift_codegen::ir::{InstBuilder, MemFlagsData, condcodes::IntCC, types};
use cranelift_frontend::FunctionBuilder;
use finch_abi::builtins::{Builtin, Type};
use finch_abi::status::BUILTIN_SUSPEND_CANCELLED;
use finch_diagnostics::Span;
use finch_mir::{MirType, Place};

use super::func::{FuncLowering, LoweredValue};
use crate::error::CodegenError;
use crate::layout::align_up;

/// Offset of each scalar in the Finch layout. A discriminant uses a u32
/// internally even though a C presence flag occupies only one byte.
struct Slot {
    offset: usize,
    tag: bool,
}

/// Check every MIR field before passing addresses across the ABI, including
/// the error variant that shares storage with a successful result.
fn slots(
    fl: &mut FuncLowering<'_, '_, '_>,
    expected: Type,
    actual: &MirType,
    offset: usize,
    result: &mut Vec<Slot>,
) -> Option<()> {
    match (expected, actual) {
        (Type::Bytes | Type::ExclusiveBytes, MirType::Array(element))
            if matches!(
                **element,
                MirType::Int {
                    bits: 8,
                    signed: false
                }
            ) => {}
        (Type::Utf16Units, MirType::Array(element))
            if matches!(
                **element,
                MirType::Int {
                    bits: 16,
                    signed: false
                }
            ) => {}
        (Type::Utf32Units | Type::Scalars, MirType::Array(element))
            if matches!(
                **element,
                MirType::Int {
                    bits: 32,
                    signed: false
                }
            ) => {}
        (Type::Bool, MirType::Bool)
        | (Type::Float64, MirType::Float64)
        | (
            Type::Int,
            MirType::Int {
                bits: 64,
                signed: true,
            },
        )
        | (
            Type::UInt,
            MirType::Int {
                bits: 64,
                signed: false,
            },
        )
        | (Type::Text, MirType::String) => {}
        (Type::Tuple(parts), MirType::Tuple(fields)) if parts.len() == fields.len() => {
            let layout = fl.cg.layouts.tuple_layout(fl.cg.mir, fields);
            for (part, field) in parts.iter().zip(layout.fields) {
                slots(fl, *part, &field.ty, offset + field.offset, result)?;
            }
            return Some(());
        }
        (Type::Optional(inner) | Type::Fallible(inner), MirType::Enum(id)) => {
            let def = fl.cg.mir.enum_def(*id)?;
            let [first, second] = def.variants.as_slice() else {
                return None;
            };
            let optional = matches!(expected, Type::Optional(_));
            if (first.tag, second.tag) != (0, 1)
                || if optional {
                    first.name != "none" || second.name != "some" || !first.fields.is_empty()
                } else {
                    first.name != "ok" || second.name != "err" || second.fields != [MirType::i64()]
                }
            {
                return None;
            }
            let layout = fl.cg.layouts.enum_layout(fl.cg.mir, *id);
            result.push(Slot {
                offset: offset + layout.tag_offset,
                tag: true,
            });
            let payload = layout.variant_by_tag(u32::from(optional))?;
            let [field] = payload.fields.as_slice() else {
                return None;
            };
            let (ty, at) = (field.ty.clone(), offset + field.offset);
            return slots(fl, *inner, &ty, at, result);
        }
        _ => return None,
    }
    result.push(Slot { offset, tag: false });
    Some(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn lower(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    decl: &Builtin,
    args: &[(LoweredValue, MirType)],
    dest: Option<&Place>,
    dest_ty: &MirType,
    cancel: Option<cranelift_codegen::ir::Block>,
    span: Span,
) -> Result<(), CodegenError> {
    let function = fl.mir_fn.symbol.clone();
    let invalid = || CodegenError::InvalidMir {
        function: function.clone(),
        message: format!(
            "private call does not match the declaration of {}",
            decl.symbol
        ),
        span,
    };
    let dest = dest.ok_or_else(invalid)?;
    if decl.params.len() != args.len() {
        return Err(invalid());
    }
    let flags = MemFlagsData::trusted();
    let mut argv = Vec::new();
    for (param, (value, ty)) in decl.params.iter().zip(args) {
        let mut fields = Vec::new();
        slots(fl, param.ty, ty, 0, &mut fields).ok_or_else(invalid)?;
        match (value, fields.as_slice()) {
            (LoweredValue::Scalar(value), [_]) => argv.push(*value),
            (LoweredValue::Addr { addr, .. }, [tag, payload])
                if param.ty == Type::Optional(&Type::Int) =>
            {
                let discriminant = fb.ins().load(types::I32, flags, *addr, tag.offset as i32);
                let present = fb.ins().icmp_imm_s(IntCC::Equal, discriminant, 1);
                // Do not read the uninitialized payload of a nil optional.
                let (_, empty) = FuncLowering::alloc_temp_slot(fb, 8, 8);
                let zero = fb.ins().iconst(types::I64, 0);
                fb.ins().store(flags, zero, empty, 0);
                let src = fb.ins().iadd_imm_s(*addr, payload.offset as i64);
                let selected = fb.ins().select(present, src, empty);
                argv.push(present);
                argv.push(fb.ins().load(types::I64, flags, selected, 0));
            }
            _ => return Err(invalid()),
        }
    }

    let mut outputs = Vec::new();
    slots(fl, decl.result, dest_ty, 0, &mut outputs).ok_or_else(invalid)?;
    if decl.lowering == finch_abi::builtins::Lowering::Popcount {
        let [bits] = argv.as_slice() else {
            return Err(invalid());
        };
        let count = fb.ins().popcnt(*bits);
        return fl.write_place(fb, dest, LoweredValue::Scalar(count), span);
    }
    let fref = fl.runtime_func_ref(fb, decl.symbol)?;
    if !matches!(
        decl.result,
        Type::Optional(_) | Type::Fallible(_) | Type::Tuple(_)
    ) {
        let inst = fb.ins().call(fref, &argv);
        let result = fb.inst_results(inst)[0];
        return fl.write_place(fb, dest, LoweredValue::Scalar(result), span);
    }

    let layout = fl.type_layout(dest_ty);
    let size = align_up(layout.size, 8);
    let (_, addr) = FuncLowering::alloc_temp_slot(fb, size, 8);
    let zero = fb.ins().iconst(types::I64, 0);
    for off in (0..size).step_by(8) {
        fb.ins().store(flags, zero, addr, off as i32);
    }

    let status = matches!(decl.result, Type::Optional(_) | Type::Fallible(_));
    let mut tags = Vec::new();
    for slot in outputs.iter().skip(usize::from(status)) {
        if slot.tag {
            let (_, tmp) = FuncLowering::alloc_temp_slot(fb, 1, 1);
            argv.push(tmp);
            tags.push((tmp, slot.offset));
        } else {
            argv.push(fb.ins().iadd_imm_s(addr, slot.offset as i64));
        }
    }
    let inst = fb.ins().call(fref, &argv);
    if decl.effects == finch_abi::builtins::Effects::Suspend {
        let Type::Tuple([Type::Int, ..]) = decl.result else {
            return Err(invalid());
        };
        if let Some(cancel) = cancel {
            // An abandoned operation leaves every owned result slot empty.
            // Branch before marking the MIR destination as initialized.
            let status = fb
                .ins()
                .load(types::I64, flags, addr, outputs[0].offset as i32);
            let cancelled = fb
                .ins()
                .icmp_imm_s(IntCC::Equal, status, BUILTIN_SUSPEND_CANCELLED);
            let ready = fb.create_block();
            fb.ins().brif(cancelled, cancel, &[], ready, &[]);
            fb.switch_to_block(ready);
        }
    }
    for (tmp, offset) in tags {
        let found = fb.ins().load(types::I8, flags, tmp, 0);
        let tag = fb.ins().uextend(types::I32, found);
        fb.ins().store(flags, tag, addr, offset as i32);
    }
    if status {
        let code = fb.inst_results(inst)[0];
        // Optional: 0 = none, 1 = some. Result: 0 = ok, any error
        // code selects err and replaces the first word with the status.
        let tag = if matches!(decl.result, Type::Fallible(_)) {
            let failed = fb.ins().icmp_imm_s(IntCC::NotEqual, code, 0);
            let offset = outputs.get(1).ok_or_else(invalid)?.offset as i32;
            let successful = fb.ins().load(types::I64, flags, addr, offset);
            let error = fb.ins().uextend(types::I64, code);
            let first_word = fb.ins().select(failed, error, successful);
            fb.ins().store(flags, first_word, addr, offset);
            failed
        } else {
            code
        };
        let tag = fb.ins().uextend(types::I32, tag);
        fb.ins().store(flags, tag, addr, outputs[0].offset as i32);
    }

    fl.write_place(
        fb,
        dest,
        LoweredValue::Addr {
            addr,
            size: layout.size,
            align: layout.align,
        },
        span,
    )
}
