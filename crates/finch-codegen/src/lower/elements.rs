//! Read an element of an array or a byte of a string without a call, and
//! change an array of plain values in place.
//!
//! `finch_abi` holds the layout that this code shares with the runtime:
//! [`BufferHeader`] and [`array_data_offset`]. There is no other form. An
//! empty collection can be a null handle, and a slice is a buffer of its own
//! that starts with its first element.
//!
//! A bad index goes to the runtime function that a read called before. It
//! finds the mistake again, prints it with the line of this read and never
//! returns.
//!
//! An edit needs the only claim on the array. Compiled code handles the usual
//! case, a count of one that no other task has seen. The runtime decides all
//! others, such as the last claim on an array that was shared. Counted
//! elements always go there, because an array and its children share as one.

use std::mem::offset_of;

use cranelift_codegen::ir::{Block, InstBuilder, MemFlagsData, Value, condcodes::IntCC, types};
use cranelift_frontend::FunctionBuilder;
use finch_abi::collections::array_data_offset;
use finch_abi::{BufferHeader, ObjHeader, symbols};
use finch_mir::MirType;

use super::emit::{field_addr, load, store};
use super::func::{FuncLowering, LoweredValue, emit_memcpy};
use super::rvalue::store_value_at;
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
        let value = self.element_in_place(fb, [array, index], layout)?;
        self.retain(fb, value, ty)?;
        let LoweredValue::Addr { addr, size, align } = value else {
            return Ok(value);
        };
        let copy = self.next_expr_slot(fb, size, align);
        emit_memcpy(fb, copy, addr, size, align);
        Ok(LoweredValue::Addr {
            addr: copy,
            size,
            align,
        })
    }

    /// An element that still belongs to the array, for a caller that retains
    /// or stores it at once. The address of an aggregate lies in the array.
    pub(super) fn element_in_place(
        &mut self,
        fb: &mut FunctionBuilder<'_>,
        [array, index]: [Value; 2],
        layout: &TypeLayout,
    ) -> Result<LoweredValue, CodegenError> {
        self.check_index(fb, [array, index], |fl, fb| {
            // Nobody writes there, because the call does not return.
            let nowhere = fb.ins().iconst(PTR_CLIF_TYPE, 0);
            fl.call_runtime(fb, symbols::RT_ARRAY_GET, &[array, index, nowhere])
                .map(|_| ())
        })?;
        let element = element_addr(fb, [array, index], layout);
        Ok(LoweredValue::at(fb, element, layout))
    }

    /// Give the new copy of an element its own claims.
    pub(super) fn retain(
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

    /// Can compiled code store this value as an element? It has to be plain,
    /// and a word that stands for a larger empty value leaves bytes open.
    pub(super) fn is_plain(&self, ty: &MirType, layout: &TypeLayout, value: LoweredValue) -> bool {
        let whole = matches!(value, LoweredValue::Scalar(_)) == layout.scalar().is_some();
        whole && !ty.needs_arc(self.cg.mir)
    }

    /// Replace a plain element if the array can be edited here. This ends in
    /// the block where that has happened. The block that it returns has to
    /// call the runtime.
    pub(super) fn set_in_place(
        fb: &mut FunctionBuilder<'_>,
        [array, index]: [Value; 2],
        layout: &TypeLayout,
        value: LoweredValue,
    ) -> Block {
        let (private, runtime) = check_private(fb, array);
        let length = load(fb, types::I64, array, offset_of!(BufferHeader, len));
        let inside = fb.ins().icmp(IntCC::UnsignedLessThan, index, length);
        store_if(
            fb,
            [private, inside],
            [array, index],
            layout,
            value,
            runtime,
        );
        runtime
    }

    /// [`Self::set_in_place`] for a new last element in a free slot.
    pub(super) fn push_in_place(
        fb: &mut FunctionBuilder<'_>,
        array: Value,
        layout: &TypeLayout,
        value: LoweredValue,
    ) -> Block {
        let (private, runtime) = check_private(fb, array);
        let length = load(fb, types::I64, array, offset_of!(BufferHeader, len));
        let capacity = load(fb, types::I64, array, offset_of!(BufferHeader, cap));
        let free = fb.ins().icmp(IntCC::UnsignedLessThan, length, capacity);
        store_if(fb, [private, free], [array, length], layout, value, runtime);
        let length = fb.ins().iadd_imm_s(length, 1);
        store(fb, length, array, offset_of!(BufferHeader, len));
        runtime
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
        &mut self,
        fb: &mut FunctionBuilder<'_>,
        value: LoweredValue,
        layout: &TypeLayout,
    ) -> Value {
        if let LoweredValue::Addr { addr, .. } = value {
            return addr;
        }
        let addr = self.next_expr_slot(fb, layout.size, layout.align);
        if let LoweredValue::Scalar(value) = value {
            store(fb, value, addr, 0);
        }
        addr
    }
}

pub(super) fn element_addr(
    fb: &mut FunctionBuilder<'_>,
    [array, index]: [Value; 2],
    layout: &TypeLayout,
) -> Value {
    let start = field_addr(fb, array, array_data_offset(layout.align));
    let distance = fb.ins().imul_imm_s(index, layout.size as i64);
    fb.ins().iadd(start, distance)
}

/// Whether this claim is the only one, in the block for an array that exists,
/// and the block for everything else. This is the first case of
/// `try_demote_unique_cow_buffer`. The collector never marks an array of
/// plain values. A native borrow can end on another thread, so the edit has
/// to come after it.
fn check_private(fb: &mut FunctionBuilder<'_>, array: Value) -> (Value, Block) {
    let [filled, runtime] = [(); 2].map(|()| fb.create_block());
    fb.set_cold_block(runtime);
    fb.ins().brif(array, filled, &[], runtime, &[]);
    fb.switch_to_block(filled);
    let count = load(fb, types::I64, array, offset_of!(ObjHeader, count));
    let borrows = field_addr(fb, array, offset_of!(BufferHeader, foreign_borrows));
    let borrows = fb
        .ins()
        .atomic_load(types::I64, MemFlagsData::trusted(), borrows);
    let one = fb.ins().icmp_imm_s(IntCC::Equal, count, 1);
    let free = fb.ins().icmp_imm_s(IntCC::Equal, borrows, 0);
    (fb.ins().band(one, free), runtime)
}

fn store_if(
    fb: &mut FunctionBuilder<'_>,
    [private, inside]: [Value; 2],
    at: [Value; 2],
    layout: &TypeLayout,
    value: LoweredValue,
    runtime: Block,
) {
    let direct = fb.create_block();
    let both = fb.ins().band(private, inside);
    fb.ins().brif(both, direct, &[], runtime, &[]);
    fb.switch_to_block(direct);
    let slot = element_addr(fb, at, layout);
    store_value_at(fb, slot, value, layout.size, layout.align);
}
