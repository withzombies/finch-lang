//! Dictionary and set descriptors use the same concrete Equatable and
//! Hashable implementations as Finch source. A one-field tuple has the
//! layout of its field and always uses the indirect aggregate ABI. Thus
//! even a scalar UInt16 or a boxed class key is passed by slot address.

use std::collections::HashMap;

use finch_diagnostics::Span;
use finch_sema::hir::{HirClass, HirEnum, HirStruct};
use finch_sema::updates::{Declarations, foreign_key};
use finch_sema::{DefId, Ty, WellKnown};

use super::LowerCtx;
use crate::builder::MirBuilder;
use crate::ir::{
    BinaryOp, FuncId, LocalId, MirCallee, MirFunction, MirModule, MirType, Operand, Place, Rvalue,
    TerminatorKind,
};

/// The SplitMix64 finalizer used by `Hasher.finish()`, before casting to Int.
/// Set members use the same finalizer before combining their contributions.
pub(super) fn finish_hash_word(b: &mut MirBuilder, hasher: LocalId, span: Span) -> LocalId {
    let mut state = b.new_temp(MirType::u64(), None, span);
    b.set(
        state,
        Operand::Copy(Place::local(hasher).class_field(0)),
        span,
    );
    let mut binary = |op, lhs, rhs| b.compute(MirType::u64(), Rvalue::binary(op, lhs, rhs), span);
    for (shift, multiplier) in [
        (30, Some(0xbf58_476d_1ce4_e5b9)),
        (27, Some(0x94d0_49bb_1331_11eb)),
        (31, None),
    ] {
        let shifted = binary(
            BinaryOp::Shr,
            Operand::copy_local(state),
            Operand::const_u64(shift),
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
                Operand::const_u64(multiplier),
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

impl Declarations for LowerCtx<'_> {
    fn structure(&self, def: DefId) -> Option<&HirStruct> {
        self.structs.get(&def).copied()
    }

    fn enumeration(&self, def: DefId) -> Option<&HirEnum> {
        self.enums.get(&def).copied()
    }

    fn class(&self, def: DefId) -> Option<&HirClass> {
        self.classes.get(&def).copied()
    }

    fn is_generated(&self, ty: &Ty, conformance: WellKnown) -> bool {
        self.find_conformance(ty, conformance.def_id())
            .is_some_and(|(found, _)| found.is_synthesized)
    }

    fn normalize(&self, ty: Ty) -> Ty {
        self.resolve_ty(&ty, &HashMap::new(), None)
    }
}

impl LowerCtx<'_> {
    pub(super) fn lower_key_type(&mut self, ty: &Ty) -> MirType {
        let key = self.lower_ty(ty);
        if !uses_runtime_key_ops(&key)
            && !self.derived_keys.contains(&key)
            && foreign_key(ty, self).is_none()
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

    /// Whether hashing and equality of a key only ever run code that the
    /// runtime or the compiler supplies.
    pub(super) fn has_quiet_keys(&self, collection: &MirType) -> bool {
        matches!(collection, MirType::Dict(key, _) | MirType::Set(key)
            if uses_runtime_key_ops(key) || self.derived_keys.contains(&**key))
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
        // The operation that calls this cannot stop halfway. Let what comes
        // from outside wait, but not a scope or a time limit in the user's code.
        b.set_key_callback(true, span);
        let value = if zero {
            if hash {
                Operand::copy_local(right)
            } else {
                Operand::const_bool(true)
            }
        } else if hash {
            let cid = self.ensure_hasher_class();
            let hasher = b.compute(
                MirType::Class(cid),
                Rvalue::AllocClass {
                    class_id: cid,
                    fields: vec![Operand::copy_local(right)],
                },
                span,
            );
            self.emit_hash_value(&mut b, hasher, Operand::field(left, 0), ty, None, span);
            self.hash_word(&mut b, hasher, Operand::copy_local(LocalId::new(3)), span);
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
        b.set(LocalId::RETURN_PLACE, value, span);
        b.set_key_callback(false, span);
        b.ret(span);
        let mut callback = b.finish();
        self.locate_key_calls(&mut callback);
        self.module.functions[id.index()] = callback;
    }

    /// A callback has no source of its own. If it has to stop the program, it
    /// names the `==` or `hash` that it called.
    fn locate_key_calls(&self, callback: &mut MirFunction) {
        for block in &mut callback.blocks {
            let Some(end) = &mut block.terminator else {
                continue;
            };
            let TerminatorKind::Call {
                callee: MirCallee::Direct(called),
                ..
            } = &end.kind
            else {
                continue;
            };
            let at = self.module.functions[called.index()].span;
            if callback.span == Span::DUMMY {
                callback.span = at;
            }
            if callback.span.file == at.file {
                end.span = at;
            }
        }
    }
}
