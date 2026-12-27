//! Which implementation of a trait a concrete type uses. The rules are in
//! `finch-sema`. Here they get the concrete types of this lowering.

use std::collections::HashMap;

use finch_sema::{DefId, HirConformance, Ty, TypeParamId};

use super::LowerCtx;

impl<'pkg> LowerCtx<'pkg> {
    pub(super) fn conformances_for(
        &self,
        trait_def: DefId,
    ) -> impl Iterator<Item = &'pkg HirConformance> + '_ {
        self.package.conformances_for(trait_def)
    }

    pub(super) fn implementation(
        &self,
        conf: &HirConformance,
        requirement: DefId,
    ) -> Option<DefId> {
        let key = match self.functions.get(&requirement) {
            Some(method) => &method.callable_key,
            None => {
                &self
                    .package
                    .prelude_requirements
                    .get(&requirement)?
                    .callable_key
            }
        };
        conf.method_impls.get(key).copied()
    }

    /// The implementation whose head and conditions fit. A type can have a
    /// built-in one while a declared one for every `T: A` does not apply.
    pub(super) fn find_conformance(
        &self,
        concrete_ty: &Ty,
        trait_def: DefId,
    ) -> Option<(&'pkg HirConformance, HashMap<TypeParamId, Ty>)> {
        let normalize = |ty: &Ty| self.resolve_ty(ty, &HashMap::new(), None);
        self.package.applicable_conformance(
            concrete_ty,
            trait_def,
            |ty, bound| self.concrete_bound(&normalize(ty), bound),
            |left, right| normalize(left) == normalize(right),
        )
    }

    /// The implementation to read an associated type from. The rules for the
    /// built-in `Iter`, `Item` and `Record`, which have no implementation,
    /// are in `project`. They are a second copy of the ones in sema.
    pub(super) fn match_conformance(
        &self,
        concrete_ty: &Ty,
        trait_def: DefId,
    ) -> Option<(&'pkg HirConformance, HashMap<TypeParamId, Ty>)> {
        self.package.head_conformance(concrete_ty, trait_def)
    }
}
