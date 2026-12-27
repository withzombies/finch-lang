//! Lower trusted Finch declarations to their private, flat C signatures.

use cranelift_codegen::ir::{InstBuilder, condcodes::IntCC, types};
use cranelift_frontend::FunctionBuilder;
use finch_abi::builtins::{Builtin, Type};
use finch_abi::status::BUILTIN_SUSPEND_CANCELLED;
use finch_diagnostics::Span;
use finch_mir::{MirType, Place};

use super::emit::{load, store};
use super::func::{FuncLowering, LoweredValue};
use crate::error::CodegenError;
use crate::layout::PTR_SIZE;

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
        (Type::Optional(inner), MirType::Enum(_)) => {
            let layout = fl.cg.layouts.optional_layout(fl.cg.mir, actual)?;
            let tag = offset + layout.tag_offset;
            result.push(Slot {
                offset: tag,
                tag: true,
            });
            let some = layout.some;
            return slots(fl, *inner, &some.ty, offset + some.offset, result);
        }
        (Type::Fallible(inner), MirType::Enum(_)) => {
            let layout = fl.cg.layouts.result_layout(fl.cg.mir, actual)?;
            // The runtime reports a failure as a code.
            if layout.err.ty != MirType::i64() {
                return None;
            }
            let tag = offset + layout.tag_offset;
            result.push(Slot {
                offset: tag,
                tag: true,
            });
            let ok = layout.ok;
            return slots(fl, *inner, &ok.ty, offset + ok.offset, result);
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
    let mut argv = Vec::new();
    for (param, (value, ty)) in decl.params.iter().zip(args) {
        let mut fields = Vec::new();
        slots(fl, param.ty, ty, 0, &mut fields).ok_or_else(invalid)?;
        match (value, fields.as_slice()) {
            (LoweredValue::Scalar(value), [_]) => argv.push(*value),
            (LoweredValue::Addr { addr, .. }, [tag, payload])
                if param.ty == Type::Optional(&Type::Int) =>
            {
                let discriminant = load(fb, types::I32, *addr, tag.offset);
                let present = fb.ins().icmp_imm_s(IntCC::Equal, discriminant, 1);
                // Do not read the uninitialized payload of a nil optional.
                let empty = FuncLowering::zeroed_slot(fb, PTR_SIZE);
                let src = fb.ins().iadd_imm_s(*addr, payload.offset as i64);
                let selected = fb.ins().select(present, src, empty);
                argv.push(present);
                argv.push(load(fb, types::I64, selected, 0));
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
    if !matches!(
        decl.result,
        Type::Optional(_) | Type::Fallible(_) | Type::Tuple(_)
    ) {
        let result = fl.runtime_value(fb, decl.symbol, &argv)?;
        return fl.write_place(fb, dest, LoweredValue::Scalar(result), span);
    }

    let layout = fl.type_layout(dest_ty);
    let addr = FuncLowering::zeroed_slot(fb, layout.size);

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
    let inst = fl.call_runtime(fb, decl.symbol, &argv)?;
    if decl.effects == finch_abi::builtins::Effects::Suspend {
        let Type::Tuple([Type::Int, ..]) = decl.result else {
            return Err(invalid());
        };
        if let Some(cancel) = cancel {
            // An abandoned operation leaves every owned result slot empty.
            // Branch before marking the MIR destination as initialized.
            let status = load(fb, types::I64, addr, outputs[0].offset);
            let cancelled = fb
                .ins()
                .icmp_imm_s(IntCC::Equal, status, BUILTIN_SUSPEND_CANCELLED);
            let ready = fb.create_block();
            fb.ins().brif(cancelled, cancel, &[], ready, &[]);
            fb.switch_to_block(ready);
        }
    }
    for (tmp, offset) in tags {
        let found = load(fb, types::I8, tmp, 0);
        let tag = fb.ins().uextend(types::I32, found);
        store(fb, tag, addr, offset);
    }
    if status {
        let code = fb.inst_results(inst)[0];
        // Optional: 0 = none, 1 = some. Result: 0 = ok, any error
        // code selects err and replaces the first word with the status.
        let tag = if matches!(decl.result, Type::Fallible(_)) {
            let failed = fb.ins().icmp_imm_s(IntCC::NotEqual, code, 0);
            let offset = outputs.get(1).ok_or_else(invalid)?.offset;
            let successful = load(fb, types::I64, addr, offset);
            let error = fb.ins().uextend(types::I64, code);
            let first_word = fb.ins().select(failed, error, successful);
            store(fb, first_word, addr, offset);
            failed
        } else {
            code
        };
        let tag = fb.ins().uextend(types::I32, tag);
        store(fb, tag, addr, outputs[0].offset);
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
