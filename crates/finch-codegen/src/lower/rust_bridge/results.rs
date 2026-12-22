//! Plan trailing C out-pointers in declaration order. After the call, read
//! only the arm that Rust initialized, translating it into Finch storage.

use cranelift_codegen::ir::{InstBuilder, MemFlagsData, Type, Value, types};
use cranelift_frontend::FunctionBuilder;
use cranelift_module::{Linkage, Module};
use finch_abi::{BufferHeader, OBJ_HEADER_SIZE, symbols};
use finch_mir::MirType;

use super::{call, invalid, leaf_type, tagged_layout};
use crate::error::CodegenError;
use crate::layout::{PTR_CLIF_TYPE, align_up};
use crate::lower::func::{FuncLowering, LoweredValue};
use crate::lower::term::TRAP_INVALID_CALL_STATUS;

const WORD: usize = size_of::<usize>();

pub(super) enum Output {
    Unit,
    Leaf {
        ty: MirType,
        repr: Type,
        out: Option<Value>,
    },
    Tagged {
        ty: MirType,
        tag_out: Option<Value>,
        tag_offset: usize,
        arms: Vec<(usize, Output)>,
    },
}

impl Output {
    pub(super) fn prepare(
        fl: &mut FuncLowering<'_, '_, '_>,
        fb: &mut FunctionBuilder<'_>,
        ty: &MirType,
        argv: &mut Vec<Value>,
    ) -> Result<Self, CodegenError> {
        Self::plan(fl, fb, ty, argv, false)
    }

    fn plan(
        fl: &mut FuncLowering<'_, '_, '_>,
        fb: &mut FunctionBuilder<'_>,
        ty: &MirType,
        argv: &mut Vec<Value>,
        nested: bool,
    ) -> Result<Self, CodegenError> {
        if ty.is_void() {
            return Ok(Self::Unit);
        }
        let mut slot = |size, align| {
            let (_, ptr) = FuncLowering::alloc_temp_slot(fb, size, align);
            argv.push(ptr);
            ptr
        };
        if matches!(ty, MirType::Enum(_)) {
            let (layout, optional) = tagged_layout(fl, ty)?;
            // Result<Option<T>, E> has an extra out-byte for the inner tag.
            if nested && !optional {
                return Err(invalid(ty));
            }
            let tag_out = nested.then(|| slot(1, 1));
            let mut arms = Vec::with_capacity(2);
            for variant in layout.variants {
                let arm = match variant.fields.first() {
                    None => (0, Self::Unit),
                    Some(field) => (field.offset, Self::plan(fl, fb, &field.ty, argv, true)?),
                };
                arms.push(arm);
            }
            return Ok(Self::Tagged {
                ty: ty.clone(),
                tag_out,
                tag_offset: layout.tag_offset,
                arms,
            });
        }
        let repr = leaf_type(fl, ty)?;
        let out = if matches!(ty, MirType::String | MirType::Array(_)) {
            // FinchOwnedBuf { ptr, len, cap }, including for a direct return.
            Some(slot(3 * WORD, WORD))
        } else if nested {
            let layout = fl.type_layout(ty);
            Some(slot(layout.size, layout.align))
        } else {
            None
        };
        Ok(Self::Leaf {
            ty: ty.clone(),
            repr,
            out,
        })
    }

    pub(super) fn return_type(&self) -> Option<Type> {
        match self {
            Self::Unit | Self::Leaf { out: Some(_), .. } => None,
            Self::Leaf { repr, .. } => Some(*repr),
            Self::Tagged { .. } => Some(types::I8),
        }
    }

    pub(super) fn finish(
        self,
        fl: &mut FuncLowering<'_, '_, '_>,
        fb: &mut FunctionBuilder<'_>,
        direct: Option<Value>,
        free: Option<&str>,
    ) -> Result<LoweredValue, CodegenError> {
        match self {
            Self::Unit => Ok(LoweredValue::ZeroSized),
            Self::Leaf { ty, repr, out } => {
                let scalar = if matches!(ty, MirType::String | MirType::Array(_)) {
                    let record = out.ok_or_else(|| invalid(&ty))?;
                    let release = free.ok_or_else(|| invalid(&ty))?;
                    copy_buffer(fl, fb, &ty, record, release)?
                } else {
                    let raw = match out {
                        Some(ptr) => fb.ins().load(repr, MemFlagsData::trusted(), ptr, 0),
                        None => direct.ok_or_else(|| invalid(&ty))?,
                    };
                    if let MirType::OpaqueHandle(id) = ty {
                        let symbol = fl
                            .cg
                            .mir
                            .opaque_def(id)
                            .and_then(|d| d.rust_descriptor.as_deref())
                            .ok_or_else(|| invalid(&ty))?;
                        wrap_handle(fl, fb, symbol, raw)?
                    } else {
                        raw
                    }
                };
                Ok(LoweredValue::Scalar(scalar))
            }
            Self::Tagged {
                ty,
                tag_out,
                tag_offset,
                arms,
            } => {
                let tag = match tag_out {
                    Some(ptr) => fb.ins().load(types::I8, MemFlagsData::trusted(), ptr, 0),
                    None => direct.ok_or_else(|| invalid(&ty))?,
                };
                let layout = fl.type_layout(&ty);
                let size = align_up(layout.size, WORD);
                let (_, addr) = FuncLowering::alloc_temp_slot(fb, size, WORD);
                let zero = fb.ins().iconst(PTR_CLIF_TYPE, 0);
                for off in (0..size).step_by(WORD) {
                    fb.ins()
                        .store(MemFlagsData::trusted(), zero, addr, off as i32);
                }
                let tag32 = fb.ins().uextend(types::I32, tag);
                fb.ins()
                    .store(MemFlagsData::trusted(), tag32, addr, tag_offset as i32);
                let blocks = [fb.create_block(), fb.create_block()];
                let done = fb.create_block();
                fb.ins().brif(tag, blocks[1], &[], blocks[0], &[]);
                for (block, (offset, arm)) in blocks.into_iter().zip(arms) {
                    fb.switch_to_block(block);
                    let value = arm.finish(fl, fb, None, free)?;
                    let dest = fb.ins().iadd_imm_s(addr, offset as i64);
                    match value {
                        LoweredValue::Scalar(v) => {
                            fb.ins().store(MemFlagsData::trusted(), v, dest, 0);
                        }
                        LoweredValue::Addr { addr, size, align } => {
                            crate::lower::func::emit_memcpy(fb, dest, addr, size, align)
                        }
                        LoweredValue::ZeroSized => {}
                    }
                    fb.ins().jump(done, &[]);
                }
                fb.switch_to_block(done);
                Ok(LoweredValue::Addr {
                    addr,
                    size: layout.size,
                    align: layout.align,
                })
            }
        }
    }
}

fn wrap_handle(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    symbol: &str,
    raw: Value,
) -> Result<Value, CodegenError> {
    let module = &mut fl.cg.object_module;
    let id = module
        .declare_data(symbol, Linkage::Import, false, false)
        .map_err(|e| CodegenError::Module(e.to_string()))?;
    let gv = module.declare_data_in_func(id, fb.func);
    let desc = fb.ins().symbol_value(PTR_CLIF_TYPE, gv);
    let alloc = fl.runtime_func_ref(fb, symbols::RT_ALLOC_OBJ)?;
    let inst = fb.ins().call(alloc, &[desc]);
    let wrapper = fb.inst_results(inst)[0];
    fb.ins().store(
        MemFlagsData::trusted(),
        raw,
        wrapper,
        OBJ_HEADER_SIZE as i32,
    );
    Ok(wrapper)
}

fn copy_buffer(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    ty: &MirType,
    record: Value,
    free: &str,
) -> Result<Value, CodegenError> {
    let [ptr, len, cap] = [0, WORD, 2 * WORD].map(|offset| {
        fb.ins().load(
            PTR_CLIF_TYPE,
            MemFlagsData::trusted(),
            record,
            offset as i32,
        )
    });
    let value = if *ty == MirType::String {
        let (_, out) = FuncLowering::alloc_temp_slot(fb, WORD, WORD);
        let from_utf8 = fl.runtime_func_ref(fb, symbols::RT_STRING_FROM_UTF8)?;
        let inst = fb.ins().call(from_utf8, &[ptr, len, out]);
        let valid = fb.inst_results(inst)[0];
        fb.ins().trapz(valid, TRAP_INVALID_CALL_STATUS);
        fb.ins()
            .load(PTR_CLIF_TYPE, MemFlagsData::trusted(), out, 0)
    } else {
        copy_bytes(fl, fb, ptr, len)?
    };
    call(fl, fb, free, &[ptr, len, cap], None, None)?;
    Ok(value)
}

/// Allocate exactly once. A freshly allocated [UInt8] has no element hooks
/// and no aliases. Publish its length only after initializing every byte.
/// The empty array is a null handle, so skip both stores in that case.
fn copy_bytes(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    ptr: Value,
    len: Value,
) -> Result<Value, CodegenError> {
    let ops = fl
        .cg
        .descriptors
        .array_elem_ops
        .get(&MirType::u8())
        .ok_or_else(|| CodegenError::Module("missing UInt8 element descriptor".into()))?;
    let gv = fl.cg.object_module.declare_data_in_func(*ops, fb.func);
    let ops_ptr = fb.ins().symbol_value(PTR_CLIF_TYPE, gv);
    let alloc = fl.runtime_func_ref(fb, symbols::RT_ARRAY_NEW)?;
    let inst = fb.ins().call(alloc, &[len, ops_ptr]);
    let handle = fb.inst_results(inst)[0];
    let copy = fb.create_block();
    let done = fb.create_block();
    fb.ins().brif(len, copy, &[], done, &[]);
    fb.switch_to_block(copy);
    let data = fl.runtime_func_ref(fb, symbols::RT_ARRAY_DATA_PTR)?;
    let inst = fb.ins().call(data, &[handle]);
    let dest = fb.inst_results(inst)[0];
    fb.call_memcpy(fl.cg.object_module.target_config(), dest, ptr, len);
    fb.ins().store(
        MemFlagsData::trusted(),
        len,
        handle,
        std::mem::offset_of!(BufferHeader, len) as i32,
    );
    fb.ins().jump(done, &[]);
    fb.switch_to_block(done);
    Ok(handle)
}
