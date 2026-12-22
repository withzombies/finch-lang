//! Rust borrows last for one call. MIR has already evaluated each argument
//! into an owned temporary and pinned any directly borrowed collection.

use cranelift_codegen::ir::{InstBuilder, MemFlagsData, Type, Value, condcodes::IntCC, types};
use cranelift_frontend::FunctionBuilder;
use finch_abi::{OBJ_HEADER_SIZE, symbols};
use finch_diagnostics::Span;
use finch_mir::{MirType, ir::RustFunctionAbi};

use super::{invalid, leaf_type, tagged_layout};
use crate::error::CodegenError;
use crate::layout::PTR_CLIF_TYPE;
use crate::lower::func::{FuncLowering, LoweredValue};
use crate::lower::term::TRAP_PRECONDITION_FAILED;

struct Handle {
    wrapper: Value,
    exclusive: bool,
    consumed: bool,
}

pub(super) fn marshal(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    abi: &RustFunctionAbi,
    args: &[(LoweredValue, MirType)],
    span: Span,
) -> Result<Vec<Value>, CodegenError> {
    let mut argv = Vec::new();
    let mut handles = Vec::new();
    for (index, (value, ty)) in args.iter().enumerate() {
        let (scalar, leaf, optional) = match *value {
            LoweredValue::Addr { addr, .. } => {
                let (layout, optional) = tagged_layout(fl, ty)?;
                if !optional {
                    return Err(invalid(ty));
                }
                let field = &layout.variants[1].fields[0];
                let repr = leaf_type(fl, &field.ty)?;
                let tag = fb.ins().load(
                    types::I32,
                    MemFlagsData::trusted(),
                    addr,
                    layout.tag_offset as i32,
                );
                let present = fb.ins().ireduce(types::I8, tag);
                argv.push(present);
                let payload = optional_payload(fb, present, addr, field.offset, repr);
                (payload, field.ty.clone(), true)
            }
            other => {
                leaf_type(fl, ty)?;
                (
                    fl.expect_scalar(other, "Rust wrapper argument", span)?,
                    ty.clone(),
                    false,
                )
            }
        };
        match leaf {
            MirType::String | MirType::Array(_) => {
                // Empty Finch buffers can be null. Both length and data helpers
                // accept null, and the Rust wrapper handles the empty span.
                let (ptr_op, len_op) = if leaf == MirType::String {
                    (symbols::RT_STRING_BYTES_PTR, symbols::RT_STRING_BYTE_LEN)
                } else {
                    (symbols::RT_ARRAY_DATA_PTR, symbols::RT_ARRAY_LEN)
                };
                for op in [ptr_op, len_op] {
                    let fref = fl.runtime_func_ref(fb, op)?;
                    let inst = fb.ins().call(fref, &[scalar]);
                    argv.push(fb.inst_results(inst)[0]);
                }
            }
            MirType::OpaqueHandle(_) => {
                let raw = if optional {
                    let present = fb.ins().icmp_imm_s(IntCC::NotEqual, scalar, 0);
                    optional_payload(fb, present, scalar, OBJ_HEADER_SIZE, PTR_CLIF_TYPE)
                } else {
                    fb.ins().load(
                        PTR_CLIF_TYPE,
                        MemFlagsData::trusted(),
                        scalar,
                        OBJ_HEADER_SIZE as i32,
                    )
                };
                let consumed = abi.consumed.contains(&index);
                handles.push(Handle {
                    wrapper: scalar,
                    exclusive: consumed || abi.exclusive.contains(&index),
                    consumed,
                });
                argv.push(raw);
            }
            _ => argv.push(scalar),
        }
    }
    transfer_handles(fb, &handles);
    Ok(argv)
}

/// An inactive variant may have uninitialized payload bytes. Branch before
/// the load, even for scalars. A missing span or handle is represented by zero.
fn optional_payload(
    fb: &mut FunctionBuilder<'_>,
    present: Value,
    addr: Value,
    offset: usize,
    repr: Type,
) -> Value {
    let some = fb.create_block();
    let done = fb.create_block();
    fb.append_block_param(done, repr);
    let zero = if repr == types::F64 {
        fb.ins().f64const(0.0)
    } else {
        fb.ins().iconst(repr, 0)
    };
    fb.ins().brif(present, some, &[], done, &[zero.into()]);
    fb.switch_to_block(some);
    let value = fb
        .ins()
        .load(repr, MemFlagsData::trusted(), addr, offset as i32);
    fb.ins().jump(done, &[value.into()]);
    fb.switch_to_block(done);
    fb.block_params(done)[0]
}

/// Check aliases before the shim can form Rust references. A by-value
/// argument moves the Rust box out of its ARC wrapper. Leave a null payload
/// so the final-release hook cannot drop it twice.
fn transfer_handles(fb: &mut FunctionBuilder<'_>, handles: &[Handle]) {
    for (i, current) in handles.iter().enumerate() {
        for earlier in &handles[..i] {
            if current.exclusive || earlier.exclusive {
                let same = fb
                    .ins()
                    .icmp(IntCC::Equal, current.wrapper, earlier.wrapper);
                let present = fb.ins().icmp_imm_s(IntCC::NotEqual, current.wrapper, 0);
                let conflict = fb.ins().band(same, present);
                fb.ins().trapnz(conflict, TRAP_PRECONDITION_FAILED);
            }
        }
    }
    for handle in handles.iter().filter(|h| h.consumed) {
        let take = fb.create_block();
        let done = fb.create_block();
        fb.ins().brif(handle.wrapper, take, &[], done, &[]);
        fb.switch_to_block(take);
        let zero = fb.ins().iconst(PTR_CLIF_TYPE, 0);
        fb.ins().store(
            MemFlagsData::trusted(),
            zero,
            handle.wrapper,
            OBJ_HEADER_SIZE as i32,
        );
        fb.ins().jump(done, &[]);
        fb.switch_to_block(done);
    }
}
