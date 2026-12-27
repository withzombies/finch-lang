//! Stack slots that one function reuses for the temporaries of its calls,
//! statements and terminators.

use cranelift_codegen::ir::{InstBuilder, StackSlot, Value, types};
use cranelift_frontend::FunctionBuilder;

use super::FuncLowering;
use crate::layout::{PTR_ALIGN, PTR_CLIF_TYPE, PTR_SIZE, TypeLayout, align_up};
use crate::lower::emit::{alloc_temp_slot, store_const, zero_words};

/// Per-function reusable scratch stack slots with strictly non-overlapping lifetimes.
#[derive(Default)]
pub struct ScratchSlots {
    /// Call result / `OutcomeHeader` / `sret` / optional-or-checked assembly buffer.
    /// Live only within a single MIR `Call` terminator after operand evaluation until
    /// copied/loaded into `dest` (or forwarded to `fl.outcome_ptr`) before jumping out.
    call_result: Option<StackSlot>,
    /// Runtime `Arg::Out` (`Target::slot`), distinct from `call_result` so `write_optional`
    /// and `write_checked` can read `out` while assembling `call_result`.
    runtime_out: Option<StackSlot>,
    /// Runtime `Arg::Found` word slot, distinct from `runtime_out`, `runtime_message`, and `call_result`.
    runtime_found: Option<StackSlot>,
    /// Runtime `Arg::Message` word slot, distinct from `runtime_out`, `runtime_found`, and `call_result`.
    runtime_message: Option<StackSlot>,
    /// Single-word out-slot for task runtime terminators (`drain`, `spawn_par`, `join`).
    task_word: Option<StackSlot>,
    /// Per-call by-address argument copy slots (`push_marshaled_args` and `runtime::spill`),
    /// reset at the start of each `lower_call`.
    call_args: SlotPool,
    /// Per-statement/terminator temporary expression slots (`read_element`, `spill`, `write_place`),
    /// reset before lowering each MIR statement and terminator.
    expr_slots: SlotPool,
}

/// Slots that are handed out in order until a reset, after which the same
/// slots serve again. A slot grows to the largest value it has held.
#[derive(Default)]
struct SlotPool {
    slots: Vec<StackSlot>,
    cursor: usize,
}

impl SlotPool {
    fn reset(&mut self) {
        self.cursor = 0;
    }

    /// The address of the next slot, which no earlier one since the reset shares.
    fn next(&mut self, fb: &mut FunctionBuilder<'_>, size: usize, align: usize) -> Value {
        let index = self.cursor;
        self.cursor += 1;
        if let Some(&slot) = self.slots.get(index) {
            grow_stack_slot(fb, slot, size, align);
            fb.ins().stack_addr(PTR_CLIF_TYPE, slot, 0)
        } else {
            let (slot, addr) = alloc_temp_slot(fb, size, align);
            self.slots.push(slot);
            addr
        }
    }
}

impl FuncLowering<'_, '_, '_> {
    /// Resets per-call marshaled argument scratch cursor at the beginning of a `Call` terminator.
    pub fn reset_call_scratch(&mut self) {
        self.scratch.call_args.reset();
    }

    /// Resets per-statement/terminator temporary expression scratch cursor.
    pub fn reset_expr_scratch(&mut self) {
        self.scratch.expr_slots.reset();
    }

    /// Acquires the next distinct temporary expression stack slot for the active statement/terminator.
    pub fn next_expr_slot(
        &mut self,
        fb: &mut FunctionBuilder<'_>,
        size: usize,
        align: usize,
    ) -> Value {
        self.scratch.expr_slots.next(fb, size, align)
    }

    /// Reusable call return / `OutcomeHeader` buffer slot, grown to the maximum size/alignment needed.
    pub fn call_result_slot(
        &mut self,
        fb: &mut FunctionBuilder<'_>,
        size: usize,
        align: usize,
    ) -> Value {
        reuse_or_alloc_slot(&mut self.scratch.call_result, fb, size, align)
    }

    /// Reusable word-aligned call return buffer for `layout`.
    pub fn call_result_word_slot(
        &mut self,
        fb: &mut FunctionBuilder<'_>,
        layout: &TypeLayout,
    ) -> Value {
        self.call_result_slot(fb, layout.size.max(PTR_SIZE), layout.align.max(PTR_ALIGN))
    }

    /// Reusable zeroed call return buffer for checked `Result` assembly.
    pub fn call_result_zeroed_slot(&mut self, fb: &mut FunctionBuilder<'_>, size: usize) -> Value {
        let size = align_up(size.max(PTR_SIZE), PTR_SIZE);
        let addr = self.call_result_slot(fb, size, PTR_ALIGN);
        zero_words(fb, addr, size);
        addr
    }

    /// Reusable runtime `Arg::Out` slot (distinct from `call_result_slot`).
    pub fn runtime_out_slot(
        &mut self,
        fb: &mut FunctionBuilder<'_>,
        size: usize,
        align: usize,
    ) -> Value {
        reuse_or_alloc_slot(&mut self.scratch.runtime_out, fb, size, align)
    }

    /// Reusable zeroed single-word slot for runtime `Arg::Found`.
    pub fn runtime_found_slot(&mut self, fb: &mut FunctionBuilder<'_>) -> Value {
        zeroed_word(fb, &mut self.scratch.runtime_found)
    }

    /// Reusable zeroed single-word slot for runtime `Arg::Message`.
    pub fn runtime_message_slot(&mut self, fb: &mut FunctionBuilder<'_>) -> Value {
        zeroed_word(fb, &mut self.scratch.runtime_message)
    }

    /// Reusable zeroed single-word slot for task runtime terminators (`drain`, `spawn_par`, `join`).
    pub fn task_word_slot(&mut self, fb: &mut FunctionBuilder<'_>) -> Value {
        zeroed_word(fb, &mut self.scratch.task_word)
    }

    /// Acquires the next distinct by-address argument copy slot for the active `Call` terminator.
    pub fn next_call_arg_slot(
        &mut self,
        fb: &mut FunctionBuilder<'_>,
        size: usize,
        align: usize,
    ) -> Value {
        self.scratch.call_args.next(fb, size, align)
    }
}

fn grow_stack_slot(fb: &mut FunctionBuilder<'_>, slot: StackSlot, size: usize, align: usize) {
    let sz = size.max(1) as u32;
    let align_shift = align.max(1).trailing_zeros() as u8;
    if let Some(data) = fb.func.sized_stack_slots.get_mut(slot) {
        if sz > data.size {
            data.size = sz;
        }
        if align_shift > data.align_shift {
            data.align_shift = align_shift;
        }
    }
}

/// The address of a reusable slot of one word, which starts as zero.
fn zeroed_word(fb: &mut FunctionBuilder<'_>, cached: &mut Option<StackSlot>) -> Value {
    let addr = reuse_or_alloc_slot(cached, fb, PTR_SIZE, PTR_ALIGN);
    store_const(fb, types::I64, 0, addr, 0);
    addr
}

fn reuse_or_alloc_slot(
    cached: &mut Option<StackSlot>,
    fb: &mut FunctionBuilder<'_>,
    size: usize,
    align: usize,
) -> Value {
    match *cached {
        Some(slot) => {
            grow_stack_slot(fb, slot, size, align);
            fb.ins().stack_addr(PTR_CLIF_TYPE, slot, 0)
        }
        None => {
            let (slot, addr) = alloc_temp_slot(fb, size, align);
            *cached = Some(slot);
            addr
        }
    }
}
