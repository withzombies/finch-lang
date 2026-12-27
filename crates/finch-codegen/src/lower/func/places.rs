//! The storage of a MIR local, the place a path through it reaches and
//! the value read from one: resolving, reading, writing and constants.

use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{InstBuilder, StackSlot, Value, types};
use cranelift_frontend::{FunctionBuilder, Variable};
use cranelift_module::Module;
use finch_abi::symbols;
use finch_diagnostics::Span;
use finch_mir::{MirType, Operand, Place, Projection};

use super::FuncLowering;
use crate::error::CodegenError;
use crate::layout::{FieldLayout, PTR_ALIGN, PTR_CLIF_TYPE, PTR_SIZE, StorageRepr, TypeLayout};
use crate::lower::emit::{field_addr, int_clif_ty, load, load_ptr, store, store_const};
use crate::lower::rvalue;

/// Storage backing one MIR local slot (`_N`) inside a Cranelift function.
#[derive(Debug, Clone, Copy)]
pub enum LocalStorage {
    /// Zero-sized value (`Void`, `Never`, empty struct/tuple).
    ZeroSized,
    /// Scalar SSA variable managed by Cranelift's `FunctionBuilder` (`def_var`/`use_var`).
    Var { var: Variable, clif_ty: types::Type },
    /// Aggregate stored in an aligned stack slot.
    Slot {
        slot: StackSlot,
        size: usize,
        align: usize,
    },
}

/// Storage location holding the array handle for an [`ResolvedPlace::ArrayElem`] write-back.
#[derive(Debug, Clone, Copy)]
pub enum ArrayOwner {
    /// Array handle is a direct scalar SSA variable (`arr[i] = v`).
    Var(Variable),
    /// Array handle lives in memory at `addr` (e.g. `obj->items[i] = v` or `s.items[i] = v`).
    Addr(Value),
}

/// Resolved target of a MIR [`Place`].
#[derive(Debug, Clone, Copy)]
pub enum ResolvedPlace {
    /// Zero-sized place.
    ZeroSized,
    /// Direct scalar SSA variable (no heap/memory indirection).
    Var { var: Variable, clif_ty: types::Type },
    /// Addressable memory location (stack slot, struct/enum field, class field, or boxed slot).
    Addr {
        addr: Value,
        size: usize,
        align: usize,
        scalar_ty: Option<types::Type>,
    },
    /// Bounds-checked `Array<T>` element access (`arr_handle`, `index_val`, `elem_layout`, `owner`).
    ArrayElem {
        arr_handle: Value,
        index_val: Value,
        elem_size: usize,
        elem_align: usize,
        owner: ArrayOwner,
    },
}

/// Evaluated MIR value (either zero-sized, a scalar SSA `Value`, or a memory pointer).
#[derive(Debug, Clone, Copy)]
pub enum LoweredValue {
    ZeroSized,
    Scalar(Value),
    Addr {
        addr: Value,
        size: usize,
        align: usize,
    },
}

impl LoweredValue {
    /// The value of the given layout at `addr`, loaded if it is a scalar.
    pub fn at(fb: &mut FunctionBuilder<'_>, addr: Value, layout: &TypeLayout) -> Self {
        match layout.repr {
            StorageRepr::ZeroSized => Self::ZeroSized,
            StorageRepr::Scalar(ty) => Self::Scalar(load(fb, ty, addr, 0)),
            StorageRepr::Memory { size, align } => Self::Addr { addr, size, align },
        }
    }

    /// The machine word that passes this value to a function, if it needs one.
    pub const fn word(self) -> Option<Value> {
        match self {
            Self::ZeroSized => None,
            Self::Scalar(value) | Self::Addr { addr: value, .. } => Some(value),
        }
    }
}

impl FuncLowering<'_, '_, '_> {
    /// Resolves a MIR [`Place`] into a [`ResolvedPlace`] (variable, memory address, or array element).
    pub fn resolve_place(
        &mut self,
        fb: &mut FunctionBuilder<'_>,
        place: &Place,
        span: Span,
    ) -> Result<(ResolvedPlace, MirType), CodegenError> {
        let Some(base) = self.mir_fn.local_decl(place.local) else {
            return Err(self.invalid(format!("out-of-bounds local {}", place.local), span));
        };
        let storage = self.locals[place.local.index()];
        let mut ty = base.ty.clone();
        let mut is_weak = base.is_weak;

        if place.projections.is_empty() {
            let resolved = match storage {
                LocalStorage::ZeroSized => ResolvedPlace::ZeroSized,
                LocalStorage::Var { var, clif_ty } => ResolvedPlace::Var { var, clif_ty },
                LocalStorage::Slot { slot, size, align } => ResolvedPlace::Addr {
                    addr: fb.ins().stack_addr(PTR_CLIF_TYPE, slot, 0),
                    size,
                    align,
                    scalar_ty: None,
                },
            };
            return Ok((resolved, ty));
        }

        // Walk projections left-to-right. The base may still be a register.
        let mut register = None;
        let mut addr = None;
        match storage {
            LocalStorage::Slot { slot, .. } => {
                addr = Some(fb.ins().stack_addr(PTR_CLIF_TYPE, slot, 0));
            }
            LocalStorage::Var { var, .. } => register = Some(fb.use_var(var)),
            LocalStorage::ZeroSized => {}
        }
        for (position, projection) in place.projections.iter().enumerate() {
            let missing = |ty: &MirType| format!("no place for {projection:?} in {ty:?}");
            // An aggregate has an address. A handle is in a register or in memory.
            let (base, field) = match (projection, &ty) {
                (Projection::Field(index), MirType::Struct(id)) => {
                    let layout = self.cg.layouts.struct_layout(self.cg.mir, *id);
                    (addr, layout.fields.get(*index).cloned())
                }
                (Projection::Field(index), MirType::Tuple(elems)) => {
                    let layout = self.cg.layouts.tuple_layout(self.cg.mir, elems);
                    (addr, layout.fields.get(*index).cloned())
                }
                (Projection::VariantPayload { tag, field }, MirType::Enum(id)) => {
                    let layout = self.cg.layouts.enum_layout(self.cg.mir, *id);
                    let variant = layout.variant_by_tag(*tag);
                    let field = variant.and_then(|v| v.fields.get(*field).cloned());
                    (
                        addr,
                        field.map(|field| FieldLayout {
                            is_weak: false,
                            ..field
                        }),
                    )
                }
                (Projection::ClassField(index), MirType::Class(id)) => {
                    let layout = self.cg.layouts.class_layout(self.cg.mir, *id);
                    let field = layout.fields.get(*index).cloned().map(|field| FieldLayout {
                        offset: layout.payload_offset + field.offset,
                        ..field
                    });
                    (
                        register.or_else(|| addr.map(|addr| load_ptr(fb, addr, 0))),
                        field,
                    )
                }
                (Projection::Index(index), MirType::Array(elem_ty)) => {
                    let (arr_handle, owner) = match (addr, register, storage) {
                        (Some(addr), ..) => (load_ptr(fb, addr, 0), ArrayOwner::Addr(addr)),
                        (_, Some(value), LocalStorage::Var { var, .. }) => {
                            (value, ArrayOwner::Var(var))
                        }
                        _ => return Err(self.invalid(missing(&ty), span)),
                    };
                    let LocalStorage::Var { var, clif_ty } = self.locals[index.index()] else {
                        return Err(self.invalid(missing(&ty), span));
                    };
                    let mut index_val = fb.use_var(var);
                    if clif_ty != types::I64 {
                        index_val = fb.ins().uextend(types::I64, index_val);
                    }
                    let elem_ty = (**elem_ty).clone();
                    let layout = self.type_layout(&elem_ty);
                    if position + 1 == place.projections.len() {
                        let element = ResolvedPlace::ArrayElem {
                            arr_handle,
                            index_val,
                            elem_size: layout.size,
                            elem_align: layout.align,
                            owner,
                        };
                        return Ok((element, elem_ty));
                    }
                    // The next projection needs an address. Copy the element.
                    let read = [arr_handle, index_val];
                    let copy = self.read_element(fb, read, &layout, &elem_ty)?;
                    addr = Some(self.spill(fb, copy, &layout));
                    register = None;
                    ty = elem_ty;
                    is_weak = false;
                    continue;
                }
                _ => (None, None),
            };
            // A value without a size has no address, and neither have its parts.
            if let (LocalStorage::ZeroSized, Projection::Field(_), Some(field)) =
                (storage, projection, &field)
                && field.size == 0
                && !field.is_weak
            {
                ty = field.ty.clone();
                is_weak = false;
                continue;
            }
            let (Some(base), Some(field)) = (base, field) else {
                return Err(self.invalid(missing(&ty), span));
            };
            addr = Some(field_addr(fb, base, field.offset));
            register = None;
            ty = field.ty;
            is_weak = field.is_weak;
        }

        let layout = self.type_layout(&ty);
        if layout.is_zero_sized() && !is_weak {
            return Ok((ResolvedPlace::ZeroSized, ty));
        }
        let Some(addr) = addr else {
            return Err(self.invalid("projected place did not resolve to an address", span));
        };
        let (size, align, scalar_ty) = if is_weak {
            (PTR_SIZE, PTR_ALIGN, Some(PTR_CLIF_TYPE))
        } else {
            (layout.size, layout.align, layout.scalar())
        };
        let resolved = ResolvedPlace::Addr {
            addr,
            size,
            align,
            scalar_ty,
        };
        Ok((resolved, ty))
    }

    /// Resolves a place that must live in memory, such as a closure pair.
    pub fn place_addr(
        &mut self,
        fb: &mut FunctionBuilder<'_>,
        place: &Place,
        span: Span,
    ) -> Result<Value, CodegenError> {
        match self.resolve_place(fb, place, span)?.0 {
            ResolvedPlace::Addr { addr, .. } => Ok(addr),
            _ => Err(self.invalid(format!("{place:?} must be addressable"), span)),
        }
    }

    /// Reads a [`Place`] into a [`LoweredValue`].
    pub fn read_place(
        &mut self,
        fb: &mut FunctionBuilder<'_>,
        place: &Place,
        span: Span,
    ) -> Result<(LoweredValue, MirType), CodegenError> {
        let (resolved, ty) = self.resolve_place(fb, place, span)?;
        let (addr, size, align, scalar) = match resolved {
            ResolvedPlace::ZeroSized | ResolvedPlace::ArrayElem { elem_size: 0, .. } => {
                return Ok((LoweredValue::ZeroSized, ty));
            }
            ResolvedPlace::Var { var, .. } => {
                return Ok((LoweredValue::Scalar(fb.use_var(var)), ty));
            }
            ResolvedPlace::Addr {
                addr,
                size,
                align,
                scalar_ty,
                ..
            } => (addr, size, align, scalar_ty),
            ResolvedPlace::ArrayElem {
                arr_handle,
                index_val,
                ..
            } => {
                let layout = self.type_layout(&ty);
                let value = self.read_element(fb, [arr_handle, index_val], &layout, &ty)?;
                return Ok((value, ty));
            }
        };
        let value = match scalar {
            Some(ty) => LoweredValue::Scalar(load(fb, ty, addr, 0)),
            None => LoweredValue::Addr { addr, size, align },
        };
        Ok((value, ty))
    }

    /// Reads an array element that the caller stores at once, with a claim of
    /// its own if the new place owns one.
    pub(in crate::lower) fn read_to_store(
        &mut self,
        fb: &mut FunctionBuilder<'_>,
        place: &Place,
        owned: bool,
        span: Span,
    ) -> Result<LoweredValue, CodegenError> {
        match self.resolve_place(fb, place, span)? {
            (ResolvedPlace::ArrayElem { elem_size: 0, .. }, _) => Ok(LoweredValue::ZeroSized),
            (
                ResolvedPlace::ArrayElem {
                    arr_handle,
                    index_val,
                    ..
                },
                ty,
            ) => {
                let layout = self.type_layout(&ty);
                let value = self.element_in_place(fb, [arr_handle, index_val], &layout)?;
                if owned {
                    self.retain(fb, value, &ty)?;
                }
                Ok(value)
            }
            _ => Ok(self.read_place(fb, place, span)?.0),
        }
    }

    /// Clear a part of a local, so that a release of it finds nothing.
    pub fn empty_place(
        &mut self,
        fb: &mut FunctionBuilder<'_>,
        place: &Place,
        span: Span,
    ) -> Result<(), CodegenError> {
        match self.resolve_place(fb, place, span)?.0 {
            ResolvedPlace::ZeroSized => Ok(()),
            ResolvedPlace::Addr { addr, size, .. } => {
                zero_bytes(fb, addr, 0..size);
                Ok(())
            }
            ResolvedPlace::Var { .. } | ResolvedPlace::ArrayElem { .. } => {
                Err(self.invalid(format!("cannot empty {place:?}"), span))
            }
        }
    }

    /// Writes a [`LoweredValue`] into a [`Place`].
    pub fn write_place(
        &mut self,
        fb: &mut FunctionBuilder<'_>,
        place: &Place,
        val: LoweredValue,
        span: Span,
    ) -> Result<(), CodegenError> {
        let (resolved, ty) = self.resolve_place(fb, place, span)?;
        match resolved {
            ResolvedPlace::ZeroSized => {}
            ResolvedPlace::Var { var, clif_ty } => {
                let value = match val {
                    LoweredValue::ZeroSized => return Ok(()),
                    LoweredValue::Scalar(value) => value,
                    LoweredValue::Addr { addr, .. } => load(fb, clif_ty, addr, 0),
                };
                fb.def_var(var, value);
                crate::lower::debug::label(fb, self.mir_fn, place.local, value);
            }
            ResolvedPlace::Addr {
                addr, size, align, ..
            } => {
                rvalue::store_value_at(fb, addr, val, size, align);
                // A scalar default such as `NullPtr` can initialize a larger
                // composite. Clear the rest, so that no nested discriminant or
                // reference holds old stack data.
                if matches!(val, LoweredValue::Scalar(_)) && size > 8 {
                    zero_bytes(fb, addr, 8..size);
                }
            }
            ResolvedPlace::ArrayElem {
                arr_handle,
                index_val,
                elem_size,
                elem_align,
                owner,
            } => {
                let layout = self.type_layout(&ty);
                let done = fb.create_block();
                if self.is_plain(&ty, &layout, val) && !layout.is_zero_sized() {
                    let at = [arr_handle, index_val];
                    let runtime = Self::set_in_place(fb, at, &layout, val);
                    fb.ins().jump(done, &[]);
                    fb.switch_to_block(runtime);
                }
                let source = match val {
                    LoweredValue::ZeroSized => return Ok(()),
                    LoweredValue::Addr { addr, .. } => addr,
                    LoweredValue::Scalar(value) => {
                        let copy = self.next_expr_slot(fb, elem_size, elem_align);
                        store(fb, value, copy, 0);
                        copy
                    }
                };
                let array = [arr_handle, index_val, source];
                let array = self.runtime_value(fb, symbols::RT_ARRAY_SET, &array)?;
                match owner {
                    ArrayOwner::Var(var) => fb.def_var(var, array),
                    ArrayOwner::Addr(addr) => store(fb, array, addr, 0),
                }
                fb.ins().jump(done, &[]);
                fb.switch_to_block(done);
            }
        }
        Ok(())
    }

    /// Evaluates a flat [`Operand`] into a [`LoweredValue`].
    pub fn eval_operand(
        &mut self,
        fb: &mut FunctionBuilder<'_>,
        op: &Operand,
        span: Span,
    ) -> Result<(LoweredValue, MirType), CodegenError> {
        match op {
            Operand::Const(c) => self.eval_const(fb, c, span),
            Operand::Copy(p) | Operand::Move(p) => self.read_place(fb, p, span),
        }
    }

    /// Evaluates a [`MirConst`](finch_mir::MirConst) into a [`LoweredValue`].
    pub fn eval_const(
        &mut self,
        fb: &mut FunctionBuilder<'_>,
        c: &finch_mir::MirConst,
        _span: Span,
    ) -> Result<(LoweredValue, MirType), CodegenError> {
        let ty = c.ty();
        let val = match c {
            finch_mir::MirConst::Void => LoweredValue::ZeroSized,
            finch_mir::MirConst::Bool(b) => {
                LoweredValue::Scalar(fb.ins().iconst(types::I8, i64::from(*b)))
            }
            // The passes answer this for a whole module. Nobody asked them.
            finch_mir::MirConst::IsQuiet(_) => LoweredValue::Scalar(fb.ins().iconst(types::I8, 0)),
            finch_mir::MirConst::Int { value, bits, .. } => {
                LoweredValue::Scalar(fb.ins().iconst(int_clif_ty(*bits), *value as i64))
            }
            finch_mir::MirConst::Float64(bits) => {
                LoweredValue::Scalar(fb.ins().f64const(f64::from_bits(*bits)))
            }
            finch_mir::MirConst::NullPtr | finch_mir::MirConst::EmptyBuffer(_) => {
                LoweredValue::Scalar(fb.ins().iconst(PTR_CLIF_TYPE, 0))
            }
            finch_mir::MirConst::FnPtr(fid) => {
                let clif_id = self.cg.func_ids[fid];
                LoweredValue::Scalar(self.func_addr(fb, clif_id))
            }
            finch_mir::MirConst::Made(maker, _) => {
                LoweredValue::Scalar(self.made_constant(fb, *maker)?)
            }
            finch_mir::MirConst::IsMade(maker) => {
                let made = self.made_constant(fb, *maker)?;
                LoweredValue::Scalar(fb.ins().icmp_imm_s(IntCC::NotEqual, made, 0))
            }
            finch_mir::MirConst::PackedFiles(symbol) => {
                let id = self.cg.object_module.declare_data(
                    symbol,
                    cranelift_module::Linkage::Import,
                    false,
                    false,
                )?;
                LoweredValue::Scalar(self.data_addr(fb, id))
            }
            finch_mir::MirConst::String(s) => {
                if s.is_empty() {
                    LoweredValue::Scalar(fb.ins().iconst(PTR_CLIF_TYPE, 0))
                } else {
                    LoweredValue::Scalar(self.data_addr(fb, self.cg.string_literals[s]))
                }
            }
        };
        Ok((val, ty))
    }

    /// Materializes a [`LoweredValue`] as a scalar SSA `Value` (errors if zero-sized/memory).
    pub fn expect_scalar(
        &self,
        val: LoweredValue,
        context: &str,
        span: Span,
    ) -> Result<Value, CodegenError> {
        match val {
            LoweredValue::Scalar(v) => Ok(v),
            _ => Err(self.invalid(format!("expected scalar value for {context}"), span)),
        }
    }
}

/// Emits a zero constant of `clif_ty`.
pub fn zero_const(fb: &mut FunctionBuilder<'_>, clif_ty: types::Type) -> Value {
    if clif_ty.is_float() {
        fb.ins().f64const(0.0)
    } else {
        fb.ins().iconst(clif_ty, 0)
    }
}

/// Clears these bytes. The range starts at a whole word.
fn zero_bytes(fb: &mut FunctionBuilder<'_>, addr: Value, bytes: std::ops::Range<usize>) {
    let words = bytes.end & !(PTR_SIZE - 1);
    let zero = fb.ins().iconst(types::I64, 0);
    for offset in (bytes.start..words).step_by(PTR_SIZE) {
        store(fb, zero, addr, offset);
    }
    for offset in words..bytes.end {
        store_const(fb, types::I8, 0, addr, offset);
    }
}
