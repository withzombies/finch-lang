//! Dictionary and set descriptors use the same concrete Equatable and
//! Hashable implementations as Finch source. A one-field tuple has the
//! layout of its field and always uses the indirect aggregate ABI. Thus
//! even a scalar UInt16 or a boxed class key is passed by slot address.

use std::collections::HashSet;

use finch_diagnostics::Span;
use finch_sema::Ty;

use super::LowerCtx;
use crate::builder::MirBuilder;
use crate::ir::{BinaryOp, FuncId, LocalId, MirConst, MirModule, MirType, Operand, Place, Rvalue};
use finch_sema::WellKnown;

/// The SplitMix64 finalizer used by `Hasher.finish()`, before casting to Int.
/// Set members use the same finalizer before combining their contributions.
pub(super) fn finish_hash_word(b: &mut MirBuilder, hasher: LocalId, span: Span) -> LocalId {
    let mut state = b.new_temp(MirType::u64(), None, span);
    b.assign(
        state,
        Rvalue::Use(Operand::Copy(Place::local(hasher).class_field(0))),
        span,
    );
    let mut binary = |op, lhs, rhs| {
        let result = b.new_temp(MirType::u64(), None, span);
        b.assign(result, Rvalue::BinaryOp { op, lhs, rhs }, span);
        result
    };
    for (shift, multiplier) in [
        (30, Some(0xbf58_476d_1ce4_e5b9)),
        (27, Some(0x94d0_49bb_1331_11eb)),
        (31, None),
    ] {
        let shifted = binary(
            BinaryOp::Shr,
            Operand::copy_local(state),
            Operand::Const(MirConst::u64(shift)),
        );
        state = binary(
            BinaryOp::BitXor,
            Operand::move_local(state),
            Operand::move_local(shifted),
        );
        if let Some(multiplier) = multiplier {
            state = binary(
                BinaryOp::WrapMul,
                Operand::move_local(state),
                Operand::Const(MirConst::u64(multiplier)),
            );
        }
    }
    state
}

fn empty(module: &MirModule, ty: &MirType) -> bool {
    match ty {
        MirType::Void => true,
        MirType::Struct(id) => module
            .struct_def(*id)
            .is_some_and(|s| s.fields.iter().all(|field| empty(module, &field.ty))),
        MirType::Tuple(fields) => fields.iter().all(|field| empty(module, field)),
        MirType::Enum(id) => module.enum_def(*id).is_some_and(|e| e.variants.is_empty()),
        _ => false,
    }
}

/// Hashing and equality for these keys run entirely inside the runtime.
/// All other keys require a generated callback, which may call Finch code.
pub(super) fn uses_runtime_key_ops(key: &MirType) -> bool {
    matches!(
        key,
        MirType::Bool
            | MirType::String
            | MirType::Int {
                bits: 8 | 32 | 64,
                ..
            }
    )
}

impl LowerCtx<'_> {
    pub(super) fn lower_key_type(&mut self, ty: &Ty) -> MirType {
        let key = self.lower_ty(ty);
        if !uses_runtime_key_ops(&key)
            && !self.derived_keys.contains(&key)
            && self.has_derived_key_ops(ty, &mut HashSet::new())
        {
            self.derived_keys.insert(key.clone());
        }
        if !uses_runtime_key_ops(&key)
            && !self.module.key_callbacks.contains_key(&key)
            && !self.pending_keys.iter().any(|(pending, _)| pending == &key)
        {
            self.pending_keys.push_back((key.clone(), ty.clone()));
        }
        key
    }

    /// Hashing and equality only ever run code the compiler generated, for
    /// this type and everything it stores. A handwritten method or a class
    /// can run any code, so both make the whole key unsuitable.
    fn has_derived_key_ops(&self, ty: &Ty, seen: &mut HashSet<Ty>) -> bool {
        match ty {
            Ty::Bool | Ty::Int(_) | Ty::Float64 | Ty::String => true,
            Ty::Optional(item) | Ty::Array(item) | Ty::Set(item) => {
                self.has_derived_key_ops(item, seen)
            }
            Ty::Tuple(fields) => fields
                .iter()
                .all(|field| self.has_derived_key_ops(&field.ty, seen)),
            Ty::Struct { .. } | Ty::Enum { .. } => {
                if !seen.insert(ty.clone()) {
                    return true;
                }
                let derived = |wanted: WellKnown| {
                    self.find_conformance(ty, wanted.def_id())
                        .is_some_and(|(found, _)| found.is_synthesized)
                };
                derived(WellKnown::Hashable)
                    && derived(WellKnown::Equatable)
                    && self.stored_types(ty).is_some_and(|stored| {
                        stored.iter().all(|ty| self.has_derived_key_ops(ty, seen))
                    })
            }
            _ => false,
        }
    }

    /// Every type a struct's fields or an enum's cases can hold.
    fn stored_types(&self, ty: &Ty) -> Option<Vec<Ty>> {
        let def = ty.nominal_def()?;
        let subst = self.build_owner_subst(ty);
        let stored: Vec<&Ty> = if let Some(record) = self.structs.get(&def) {
            record.fields.iter().map(|field| &field.ty).collect()
        } else {
            let record = self.enums.get(&def)?;
            record.cases.iter().flat_map(|case| &case.payload).collect()
        };
        Some(
            stored
                .into_iter()
                .map(|ty_| self.resolve_ty(ty_, &subst, Some(ty)))
                .collect(),
        )
    }

    pub(super) fn lower_key_callbacks(&mut self, key: MirType, ty: &Ty) {
        let zero = empty(&self.module, &key);
        let slot = if zero {
            MirType::RawPtr
        } else {
            MirType::Tuple(vec![key.clone()])
        };
        let hash = self.key_function("hash", &slot, true);
        let eq = self.key_function("equals", &slot, false);
        // Resolve recursive conformances only after registering both IDs.
        self.module.key_callbacks.insert(key, (hash, eq));
        self.key_body(hash, ty, zero, true);
        self.key_body(eq, ty, zero, false);
    }

    fn key_function(&mut self, name: &str, slot: &MirType, hash: bool) -> FuncId {
        let span = Span::DUMMY;
        let mut params = vec![(Some("key".into()), slot.clone(), span)];
        let result = if hash {
            params.push((Some("seed0".into()), MirType::u64(), span));
            params.push((Some("seed1".into()), MirType::u64(), span));
            MirType::u64()
        } else {
            params.push((Some("other".into()), slot.clone(), span));
            MirType::Bool
        };
        let id = self.fresh_synthetic_id();
        self.reserve_func(format!("__finch_key_{name}_{id}"), params, result, span)
    }

    fn key_body(&mut self, id: FuncId, ty: &Ty, zero: bool, hash: bool) {
        let span = Span::DUMMY;
        let mut b = MirBuilder::new(self.module.functions[id.index()].clone());
        b.func_mut().is_cancellable = false;
        // The runtime lends each slot for the call. Establish the ordinary
        // owned-parameter convention before generated ARC handles releases.
        let left = LocalId::new(1);
        let right = LocalId::new(2);
        if b.func().locals[left.index()].ty.needs_arc(&self.module) {
            b.rc_inc(left, span);
            if !hash {
                b.rc_inc(right, span);
            }
        }
        // C callbacks have no cancellation status channel. Delay sticky
        // cancellation until the current key operation returns to Finch.
        b.set_cancel_mask(true, span);
        let value = if zero {
            if hash {
                Operand::copy_local(right)
            } else {
                Operand::const_bool(true)
            }
        } else if hash {
            let cid = self.ensure_hasher_class();
            let hasher = b.new_temp(MirType::Class(cid), None, span);
            b.assign(
                hasher,
                Rvalue::AllocClass {
                    class_id: cid,
                    fields: vec![Operand::copy_local(right)],
                },
                span,
            );
            self.emit_hash_value(
                &mut b,
                hasher,
                Operand::Copy(Place::local(left).field(0)),
                ty,
                None,
                span,
            );
            self.emit_hasher_mix_u64(&mut b, hasher, Operand::copy_local(LocalId::new(3)), span);
            Operand::Copy(Place::local(hasher).class_field(0))
        } else {
            Operand::move_local(self.emit_value_equals(
                &mut b,
                Place::local(left).field(0),
                Place::local(right).field(0),
                ty,
                None,
                span,
            ))
        };
        b.assign(LocalId::RETURN_PLACE, Rvalue::Use(value), span);
        b.set_cancel_mask(false, span);
        b.ret(span);
        self.module.functions[id.index()] = b.finish();
    }
}
