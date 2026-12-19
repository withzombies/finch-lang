//! The methods of `any A & B` occupy one table. Each bound contributes its
//! callable requirements and inherited methods in declaration order. A
//! shared ancestor contributes one group of slots, even across a diamond.

use finch_abi::TypeFlags;
use finch_diagnostics::Span;
use finch_sema::{DefId, Ty, WellKnown};

use super::LowerCtx;
use super::monomorphize::{MonoKey, PendingMono};
use crate::ir::module::WitnessSignature;
use crate::ir::{FuncId, MirType, TraitId, WitnessTableId};

impl LowerCtx<'_> {
    pub(super) fn witness_bounds(&self, traits: &[DefId]) -> Vec<DefId> {
        finch_sema::traits::inherited_traits(traits, |id| {
            self.traits.get(&id).map_or(&[], |t| &t.supertraits)
        })
    }

    /// Register the layout before the first call or box. Library code may
    /// dispatch through an existential without ever constructing one.
    fn witness_requirements(&mut self, bound: DefId) -> &[WitnessSignature] {
        let id = TraitId::new(bound.raw());
        if !self.module.witness_signatures.contains_key(&id) {
            let mut requirements = Vec::new();
            // The prelude seeds these signatures without an HIR declaration.
            let builtin = match WellKnown::from_def_id(bound) {
                Some(WellKnown::Display) => {
                    Some((WellKnown::DisplayDescriptionMethod, vec![], MirType::String))
                }
                Some(WellKnown::Debug) => {
                    Some((WellKnown::DebugDescriptionMethod, vec![], MirType::String))
                }
                Some(WellKnown::Hashable) => Some((
                    WellKnown::HashableHashMethod,
                    vec![MirType::Class(self.ensure_hasher_class())],
                    MirType::Void,
                )),
                _ => None,
            };
            if let Some((method, params, ret)) = builtin {
                requirements.push(WitnessSignature {
                    requirement: method.def_id().raw(),
                    params,
                    ret,
                });
            } else if let Some(tr) = self.traits.get(&bound).copied() {
                for method in &tr.methods {
                    let erased = |ty: &Ty| ty.mentions_self() || ty.mentions_assoc_proj();
                    if method.is_static
                        || !method.generics.is_empty()
                        || erased(&method.ret_ty)
                        || method.params.iter().any(|p| erased(&p.ty))
                        || method.def_id == WellKnown::DropMethod.def_id()
                    {
                        continue;
                    }
                    requirements.push(WitnessSignature {
                        requirement: method.def_id.raw(),
                        params: method.params.iter().map(|p| self.lower_ty(&p.ty)).collect(),
                        ret: self.lower_ty(&method.ret_ty),
                    });
                }
            }
            self.module.witness_signatures.insert(id, requirements);
        }
        &self.module.witness_signatures[&id]
    }

    pub(super) fn witness_slot(
        &mut self,
        receiver: &Ty,
        trait_def: DefId,
        method: DefId,
    ) -> Option<usize> {
        let Ty::Existential { traits, .. } = receiver else {
            return None;
        };
        let mut offset = 0;
        for bound in self.witness_bounds(traits) {
            let methods = self.witness_requirements(bound);
            if bound == trait_def {
                return methods
                    .iter()
                    .position(|m| m.requirement == method.raw())
                    .map(|i| offset + i);
            }
            offset += methods.len();
        }
        None
    }

    /// Narrowing `any A & B` to `any B` changes the slot of each B method.
    /// Box the original receiver and forward through its original table.
    /// A generic method specialized for an existential reuses this adapter.
    pub(super) fn request_witness_adapter(
        &mut self,
        source: &Ty,
        trait_def: DefId,
        method: DefId,
    ) -> Option<FuncId> {
        let slot = self.witness_slot(source, trait_def, method)?;
        let key = MonoKey::WitnessAdapter {
            source: source.clone(),
            slot,
            requirement: method.raw(),
        };
        if let Some(&fid) = self.mono_funcs.get(&key) {
            return Some(fid);
        }
        let sig = self
            .witness_requirements(trait_def)
            .iter()
            .find(|m| m.requirement == method.raw())?
            .clone();
        let span = self.functions.get(&method).map_or(Span::DUMMY, |f| f.span);
        let mut params = vec![(Some("self".into()), self.lower_ty(source), span)];
        params.extend(sig.params.into_iter().map(|ty| (None, ty, span)));
        let symbol = format!("forward${}${slot}", self.mangle_ty(source));
        let fid = self.reserve_func(symbol, params, sig.ret, span);
        self.mono_funcs.insert(key.clone(), fid);
        self.worklist.push_back(PendingMono { func_id: fid, key });
        Some(fid)
    }

    pub(super) fn ensure_witness_table(
        &mut self,
        traits: &[DefId],
        concrete: &Ty,
    ) -> Option<WitnessTableId> {
        let key = (self.witness_bounds(traits), concrete.clone());
        if let Some(&id) = self.witness_cache.get(&key) {
            return Some(id);
        }
        let (bounds, _) = &key;
        let mut methods = Vec::new();
        let mut name = format!("witness${}", self.mangle_ty(concrete));
        for &bound in bounds {
            name.push('$');
            name.push_str(&self.package.def_name(bound));
            let requirements: Vec<_> = self
                .witness_requirements(bound)
                .iter()
                .map(|m| DefId::new(m.requirement))
                .collect();
            for requirement in requirements {
                // Use ordinary conformance lookup, including label matching,
                // explicit overrides and defaults. Built-in implementations
                // have no impl body and need a callable function in the table.
                let fid = self
                    .resolve_trait_method_func(bound, requirement, concrete, &[])
                    .or_else(|| {
                        (!matches!(concrete, Ty::Existential { .. })
                            && matches!(
                                WellKnown::from_def_id(bound),
                                Some(WellKnown::Display | WellKnown::Debug | WellKnown::Hashable)
                            ))
                        .then(|| {
                            self.request_synthesized_trait_method(
                                bound,
                                concrete.clone(),
                                requirement,
                                vec![],
                            )
                        })
                    })?;
                methods.push(fid);
            }
        }
        let ty = self.lower_ty(concrete);
        let mut flags = 0;
        if ty.is_send(&self.module) {
            flags |= TypeFlags::SHAREABLE.bits();
        }
        if ty.can_cycle(&self.module) {
            flags |= TypeFlags::CAN_CYCLE.bits();
        }
        if ty.reaches_cycle(&self.module) {
            flags |= TypeFlags::REACHES_CYCLE.bits();
        }
        let id = self.module.add_witness_table_for_traits(
            name,
            bounds.iter().map(|t| TraitId::new(t.raw())).collect(),
            ty,
            methods,
            TypeFlags::from_bits(flags),
        );
        self.witness_cache.insert(key, id);
        Some(id)
    }
}
