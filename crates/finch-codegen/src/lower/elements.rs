//! Read an element of an array or a byte of a string without a call.
//!
//! `finch_abi` holds the layout that this code shares with the runtime:
//! [`BufferHeader`] and [`array_data_offset`]. There is no other form. An
//! empty collection can be a null handle, and a slice is a buffer of its own
//! that starts with its first element.
//!
//! A bad index goes to the runtime function that a read called before. It
//! finds the mistake again, prints it with the line of this read and never
//! returns.

use std::mem::offset_of;

use cranelift_codegen::ir::{InstBuilder, Value, condcodes::IntCC, types};
use cranelift_frontend::FunctionBuilder;
use finch_abi::collections::array_data_offset;
use finch_abi::{BufferHeader, symbols};
use finch_mir::MirType;

use super::emit::{field_addr, load, store};
use super::func::{FuncLowering, LoweredValue, emit_memcpy};
use super::term::TRAP_UNREACHABLE;
use crate::error::CodegenError;
use crate::layout::{PTR_CLIF_TYPE, TypeLayout};

impl FuncLowering<'_, '_, '_> {
    /// An owned copy of an element, as `rt_array_get` makes it. The array can
    /// change before the value is used, so an aggregate goes to a slot.
    pub(super) fn read_element(
        &mut self,
        fb: &mut FunctionBuilder<'_>,
        [array, index]: [Value; 2],
        layout: &TypeLayout,
        ty: &MirType,
    ) -> Result<LoweredValue, CodegenError> {
        let value = self.element_in_place(fb, [array, index], layout, ty)?;
        let LoweredValue::Addr { addr, size, align } = value else {
            return Ok(value);
        };
        let copy = Self::alloc_temp_slot(fb, size, align).1;
        emit_memcpy(fb, copy, addr, size, align);
        Ok(LoweredValue::Addr {
            addr: copy,
            size,
            align,
        })
    }

    /// [`Self::read_element`] for a caller that stores the value at once. The
    /// address of an aggregate can lie in the array.
    pub(super) fn element_in_place(
        &mut self,
        fb: &mut FunctionBuilder<'_>,
        [array, index]: [Value; 2],
        layout: &TypeLayout,
        ty: &MirType,
    ) -> Result<LoweredValue, CodegenError> {
        self.check_index(fb, [array, index], |fl, fb| {
            // Nobody writes there, because the call does not return.
            let nowhere = fb.ins().iconst(PTR_CLIF_TYPE, 0);
            fl.call_runtime(fb, symbols::RT_ARRAY_GET, &[array, index, nowhere])
                .map(|_| ())
        })?;
        let start = field_addr(fb, array, array_data_offset(layout.align));
        let distance = fb.ins().imul_imm_s(index, layout.size as i64);
        let element = fb.ins().iadd(start, distance);
        let value = LoweredValue::at(fb, element, layout);
        self.retain(fb, value, ty)?;
        Ok(value)
    }

    /// Give the new copy of an element its own claims.
    fn retain(
        &mut self,
        fb: &mut FunctionBuilder<'_>,
        value: LoweredValue,
        ty: &MirType,
    ) -> Result<(), CodegenError> {
        match value {
            LoweredValue::Scalar(handle) if ty.needs_arc(self.cg.mir) => {
                self.call_runtime(fb, symbols::RT_RC_INC, &[handle])?;
                Ok(())
            }
            LoweredValue::Addr { addr, .. } => {
                self.for_each_reference(fb, addr, ty, [symbols::RT_RC_INC; 2])
            }
            _ => Ok(()),
        }
    }

    /// The byte of a string at a UTF-8 index.
    pub(super) fn read_byte(
        &mut self,
        fb: &mut FunctionBuilder<'_>,
        [text, index]: [Value; 2],
    ) -> Result<Value, CodegenError> {
        self.check_index(fb, [text, index], |fl, fb| {
            fl.call_runtime(fb, symbols::RT_STRING_BYTE_AT, &[text, index])
                .map(|_| ())
        })?;
        let start = field_addr(fb, text, BufferHeader::data_offset(1));
        let byte = fb.ins().iadd(start, index);
        Ok(load(fb, types::I8, byte, 0))
    }

    /// Go on where `buffer` has an element at `index`. Otherwise `refuse`
    /// stops the program. A negative index is a huge unsigned one.
    fn check_index(
        &mut self,
        fb: &mut FunctionBuilder<'_>,
        [buffer, index]: [Value; 2],
        refuse: impl FnOnce(&mut Self, &mut FunctionBuilder<'_>) -> Result<(), CodegenError>,
    ) -> Result<(), CodegenError> {
        let [filled, valid, bad] = [(); 3].map(|()| fb.create_block());
        fb.set_cold_block(bad);
        fb.ins().brif(buffer, filled, &[], bad, &[]);
        fb.switch_to_block(filled);
        let length = load(fb, types::I64, buffer, offset_of!(BufferHeader, len));
        let inside = fb.ins().icmp(IntCC::UnsignedLessThan, index, length);
        fb.ins().brif(inside, valid, &[], bad, &[]);
        fb.switch_to_block(bad);
        refuse(self, fb)?;
        fb.ins().trap(TRAP_UNREACHABLE);
        fb.switch_to_block(valid);
        Ok(())
    }

    /// Put a value where a later step needs its address.
    pub(super) fn spill(
        fb: &mut FunctionBuilder<'_>,
        value: LoweredValue,
        layout: &TypeLayout,
    ) -> Value {
        if let LoweredValue::Addr { addr, .. } = value {
            return addr;
        }
        let addr = Self::alloc_temp_slot(fb, layout.size, layout.align).1;
        if let LoweredValue::Scalar(value) = value {
            store(fb, value, addr, 0);
        }
        addr
    }
}
