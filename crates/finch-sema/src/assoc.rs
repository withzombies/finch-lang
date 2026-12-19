//! Local associated-type inference (`guide/src/traits-and-generics.md#associated-types-and-where-clauses`),
//! `where`-clause equivalence groups, and bounded cached projection normalization.

use std::collections::{BTreeMap, HashMap, HashSet};

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span};

use crate::collect::{FuncSig, ImplInfo, SemaContext};
use crate::hir::{HirGenericParam, HirWherePredicate};
use crate::ids::{DefId, TypeParamId, WellKnown};
use crate::ty::Ty;

/// Maximum number of projection expansion steps before reporting bounded work exhaustion.
pub const MAX_PROJECTION_WORK: usize = 128;

/// Constraint environment for one generic function, method, or `impl` signature.
///
/// Groups equal types via union-find so bounds attach to the equivalence group
/// symmetrically (`where A.Iter.Item == B.Iter.Item, A.Iter.Item: Send` implies
/// `B.Iter.Item: Send` regardless of clause order).
#[derive(Debug, Clone, Default)]
pub struct WhereEnv {
    /// Generic type parameter bounds declared inline (`<T: Scored & Send>`).
    pub param_bounds: HashMap<TypeParamId, Vec<DefId>>,
    /// Equivalence classes mapping each interned type index to its representative.
    types: Vec<Ty>,
    index_of: HashMap<Ty, usize>,
    parent: Vec<usize>,
    /// Trait bounds attached to each equivalence class root.
    class_bounds: HashMap<usize, HashSet<DefId>>,
    /// Memoized concrete projection resolutions.
    proj_cache: HashMap<(Ty, DefId, String), Ty>,
}

impl WhereEnv {
    /// Inference, ownership, and capture checks must all see the same
    /// enclosing bounds. In particular an associated type equality on an
    /// impl is available when checking every method body in that impl.
    pub(crate) fn for_signature(ctx: &SemaContext, sig: &FuncSig, bag: &mut DiagnosticBag) -> Self {
        let outer = sig.impl_id.and_then(|id| ctx.impls.get(&id));
        let predicates = outer.into_iter().flat_map(|imp| &imp.where_predicates);
        let mut env = Self::from_bounds(
            ctx,
            sig.outer_generics(ctx).iter().chain(&sig.generics),
            predicates.chain(&sig.where_predicates),
            sig.span,
            bag,
        );
        if sig.kind == crate::hir::FuncKind::TraitDefault
            && let Some(id) = sig.trait_def
        {
            env.add_self_trait_bound(ctx, id);
        }
        env
    }

    pub fn for_function(ctx: &SemaContext, func: &crate::hir::HirFunction) -> Self {
        let mut bag = DiagnosticBag::new();
        if let Some(sig) = ctx.funcs.get(&func.def_id) {
            Self::for_signature(ctx, sig, &mut bag)
        } else {
            Self::build(
                ctx,
                &func.generics,
                &func.where_predicates,
                func.span,
                &mut bag,
            )
        }
    }

    /// Constructs a [`WhereEnv`] from generic parameters and trailing `where` predicates,
    /// diagnosing contradictory concrete equalities (e.g. `C.Item == Int, C.Item == String`).
    pub fn build(
        ctx: &SemaContext,
        generics: &[HirGenericParam],
        predicates: &[HirWherePredicate],
        span: Span,
        bag: &mut DiagnosticBag,
    ) -> Self {
        Self::from_bounds(ctx, generics.iter(), predicates.iter(), span, bag)
    }

    fn from_bounds<'a>(
        ctx: &SemaContext,
        generics: impl Iterator<Item = &'a HirGenericParam>,
        predicates: impl Iterator<Item = &'a HirWherePredicate> + Clone,
        span: Span,
        bag: &mut DiagnosticBag,
    ) -> Self {
        let mut env = Self::default();
        for gp in generics {
            env.param_bounds.insert(gp.id, gp.bounds.clone());
            let pty = Ty::Param {
                id: gp.id,
                name: gp.name.clone(),
            };
            let idx = env.intern(pty);
            for &b in &gp.bounds {
                env.add_bound_with_supers(ctx, idx, b);
            }
        }

        // First attach all equalities so equivalence groups are formed regardless of order.
        for pred in predicates.clone() {
            if let HirWherePredicate::Equal { lhs, rhs } = pred {
                let l_idx = env.intern(lhs.clone());
                let r_idx = env.intern(rhs.clone());
                env.union(l_idx, r_idx);
            }
        }

        // Then attach all bounds to their equivalence group roots.
        for pred in predicates {
            if let HirWherePredicate::Bound { ty, trait_def } = pred {
                let idx = env.intern(ty.clone());
                env.add_bound_with_supers(ctx, idx, *trait_def);
            }
        }

        // Also attach associated-type declared bounds (e.g. `associatedtype Iter: Cursor`).
        let snapshot: Vec<Ty> = env.types.clone();
        for ty in snapshot {
            if let Ty::AssocProj {
                trait_def,
                assoc_name,
                ..
            } = &ty
                && let Some(tinfo) = ctx.traits.get(trait_def)
                && let Some(ainfo) = tinfo.assoc_types.iter().find(|a| a.name == *assoc_name)
            {
                let idx = env.intern(ty.clone());
                for &b in &ainfo.bounds {
                    env.add_bound_with_supers(ctx, idx, b);
                }
            }
        }

        // Check for contradictory concrete types within any equivalence class.
        let mut concretes_by_root: HashMap<usize, Vec<Ty>> = HashMap::new();
        for idx in 0..env.types.len() {
            let root = env.find(idx);
            let ty = &env.types[idx];
            if is_concrete_rigid(ty) {
                concretes_by_root.entry(root).or_default().push(ty.clone());
            }
        }
        for (_root, list) in concretes_by_root {
            if list.len() > 1 {
                let first = &list[0];
                for other in &list[1..] {
                    if first != other {
                        bag.emit(
                            Diagnostic::error(format!(
                                "contradictory `where` equality constraints: `{}` cannot equal `{}`",
                                ctx.display_ty(first),
                                ctx.display_ty(other)
                            ))
                            .with_code("E0244")
                            .with_primary_label(span, "contradictory type equality"),
                        );
                        break;
                    }
                }
            }
        }

        env
    }

    /// Attaches a trait bound (and its supertraits) directly to `Ty::SelfTy`
    /// when checking default method bodies inside a trait declaration.
    pub fn add_self_trait_bound(&mut self, ctx: &SemaContext, trait_def: DefId) {
        let idx = self.intern(Ty::SelfTy);
        self.add_bound_with_supers(ctx, idx, trait_def);
    }

    fn intern(&mut self, ty: Ty) -> usize {
        if let Some(&idx) = self.index_of.get(&ty) {
            return idx;
        }
        let idx = self.types.len();
        self.types.push(ty.clone());
        self.index_of.insert(ty, idx);
        self.parent.push(idx);
        idx
    }

    fn find(&mut self, mut x: usize) -> usize {
        while self.parent[x] != x {
            let p = self.parent[x];
            self.parent[x] = self.parent[p];
            x = p;
        }
        x
    }

    fn find_immut(&self, mut x: usize) -> usize {
        while self.parent[x] != x {
            x = self.parent[x];
        }
        x
    }

    fn union(&mut self, a: usize, b: usize) {
        let ra = self.find(a);
        let rb = self.find(b);
        if ra == rb {
            return;
        }
        self.parent[rb] = ra;
        if let Some(b_bounds) = self.class_bounds.remove(&rb) {
            self.class_bounds.entry(ra).or_default().extend(b_bounds);
        }
    }

    fn add_bound_with_supers(&mut self, ctx: &SemaContext, idx: usize, trait_def: DefId) {
        let root = self.find(idx);
        add_supertraits(ctx, self.class_bounds.entry(root).or_default(), trait_def);
    }

    /// Returns `true` if `a` and `b` are proven equal in this `WhereEnv`.
    pub fn are_equal(&self, ctx: &SemaContext, a: &Ty, b: &Ty) -> bool {
        let na = self.normalize(ctx, a);
        let nb = self.normalize(ctx, b);
        if na == nb {
            return true;
        }
        if let (Some(&ia), Some(&ib)) = (self.index_of.get(&na), self.index_of.get(&nb)) {
            return self.find_immut(ia) == self.find_immut(ib);
        }
        // Also check recursively for compound types like `Optional<C.Item>` vs `Optional<D.Input>`
        match (&na, &nb) {
            (Ty::Optional(x), Ty::Optional(y))
            | (Ty::Array(x), Ty::Array(y))
            | (Ty::Set(x), Ty::Set(y)) => self.are_equal(ctx, x, y),
            (Ty::Dict(k1, v1), Ty::Dict(k2, v2)) => {
                self.are_equal(ctx, k1, k2) && self.are_equal(ctx, v1, v2)
            }
            (Ty::Result { ok: o1, err: e1 }, Ty::Result { ok: o2, err: e2 }) => {
                self.are_equal(ctx, o1, o2) && self.are_equal(ctx, e1, e2)
            }
            (Ty::Tuple(f1), Ty::Tuple(f2)) if f1.len() == f2.len() => f1
                .iter()
                .zip(f2.iter())
                .all(|(x, y)| x.label == y.label && self.are_equal(ctx, &x.ty, &y.ty)),
            (
                Ty::Fn {
                    params: p1,
                    ret: r1,
                    param_sending: moves1,
                    ret_sending: ret_move1,
                },
                Ty::Fn {
                    params: p2,
                    ret: r2,
                    param_sending: moves2,
                    ret_sending: ret_move2,
                },
            ) if p1.len() == p2.len() && moves1 == moves2 && ret_move1 == ret_move2 => {
                p1.iter()
                    .zip(p2.iter())
                    .all(|(x, y)| self.are_equal(ctx, x, y))
                    && self.are_equal(ctx, r1, r2)
            }
            (Ty::Struct { def: d1, args: a1 }, Ty::Struct { def: d2, args: a2 })
            | (Ty::Class { def: d1, args: a1 }, Ty::Class { def: d2, args: a2 })
            | (Ty::Enum { def: d1, args: a1 }, Ty::Enum { def: d2, args: a2 })
            | (Ty::Opaque { def: d1, args: a1 }, Ty::Opaque { def: d2, args: a2 })
                if d1 == d2 && a1.len() == a2.len() =>
            {
                a1.iter()
                    .zip(a2.iter())
                    .all(|(x, y)| self.are_equal(ctx, x, y))
            }
            _ => false,
        }
    }

    /// Returns `true` if `ty` (or any type equal to it in this `WhereEnv`) has trait bound `trait_def`.
    pub fn has_bound(&self, ctx: &SemaContext, ty: &Ty, trait_def: DefId) -> bool {
        let norm = self.normalize(ctx, ty);
        if let Some(&idx) = self.index_of.get(&norm) {
            let root = self.find_immut(idx);
            if self
                .class_bounds
                .get(&root)
                .is_some_and(|set| set.contains(&trait_def))
            {
                return true;
            }
        }
        matches!(norm, Ty::Param { .. } | Ty::AssocProj { .. })
            && self.bounds_of(ctx, &norm).contains(&trait_def)
    }

    /// Returns all trait bounds known for `ty` in this `WhereEnv`.
    pub fn bounds_of(&self, ctx: &SemaContext, ty: &Ty) -> Vec<DefId> {
        let norm = self.normalize(ctx, ty);
        let mut out = HashSet::new();
        if let Some(&idx) = self.index_of.get(&norm) {
            let root = self.find_immut(idx);
            if let Some(set) = self.class_bounds.get(&root) {
                out.extend(set.iter().copied());
            }
        }
        if let Ty::Param { id, .. } = &norm
            && let Some(bounds) = self.param_bounds.get(id)
        {
            for &bound in bounds {
                add_supertraits(ctx, &mut out, bound);
            }
        }
        if let Ty::AssocProj {
            trait_def,
            assoc_name,
            ..
        } = &norm
            && let Some(tinfo) = ctx.traits.get(trait_def)
            && let Some(ainfo) = tinfo.assoc_types.iter().find(|a| a.name == *assoc_name)
        {
            // A bound on C.Transport implies the methods of every
            // supertrait, even when C has no concrete associated type yet.
            for &bound in &ainfo.bounds {
                add_supertraits(ctx, &mut out, bound);
            }
        }
        out.into_iter().collect()
    }

    /// Normalizes associated type projections using known conformances and `where` equalities,
    /// with cycle detection and bounded work limit (`guide/src/getting-started.md#running-single-file-scripts-with-finchc`).
    pub fn normalize(&self, ctx: &SemaContext, ty: &Ty) -> Ty {
        let mut in_progress = HashSet::new();
        let mut work = 0usize;
        self.normalize_inner(ctx, ty, &mut in_progress, &mut work)
    }

    /// Normalizes with explicit diagnostic reporting for projection cycles or exhausted work limit.
    pub fn normalize_checked(
        &mut self,
        ctx: &mut SemaContext,
        ty: &Ty,
        span: Span,
        bag: &mut DiagnosticBag,
    ) -> Ty {
        let mut in_progress = HashSet::new();
        let mut work = 0usize;
        self.normalize_with_cache(ctx, ty, &mut in_progress, &mut work, span, bag)
    }

    fn normalize_inner(
        &self,
        ctx: &SemaContext,
        ty: &Ty,
        in_progress: &mut HashSet<(Ty, DefId, String)>,
        work: &mut usize,
    ) -> Ty {
        if *work >= MAX_PROJECTION_WORK {
            return ty.clone();
        }
        match ty {
            Ty::AssocProj {
                base,
                trait_def,
                assoc_name,
            } => {
                *work += 1;
                let norm_base = self.normalize_inner(ctx, base, in_progress, work);
                if assoc_name == "Iter"
                    && (*trait_def == WellKnown::Sequence.def_id()
                        || *trait_def == WellKnown::Iterable.def_id())
                    && matches!(norm_base, Ty::Param { .. } | Ty::SelfTy)
                    && self.has_bound(ctx, &norm_base, WellKnown::Cursor.def_id())
                {
                    return norm_base;
                }
                let key = (norm_base.clone(), *trait_def, assoc_name.clone());
                if let Some(cached) = self.proj_cache.get(&key) {
                    return cached.clone();
                }
                if !in_progress.insert(key.clone()) {
                    return Ty::AssocProj {
                        base: Box::new(norm_base),
                        trait_def: *trait_def,
                        assoc_name: assoc_name.clone(),
                    };
                }
                // Check concrete conformance table first.
                let resolved = if let Some(bound_ty) =
                    crate::traits::lookup_assoc_binding(ctx, &norm_base, *trait_def, assoc_name)
                {
                    self.normalize_inner(ctx, &bound_ty, in_progress, work)
                } else {
                    let proj = Ty::AssocProj {
                        base: Box::new(norm_base),
                        trait_def: *trait_def,
                        assoc_name: assoc_name.clone(),
                    };
                    // Check if equivalence group contains a concrete rigid type.
                    if let Some(&idx) = self.index_of.get(&proj) {
                        let root = self.find_immut(idx);
                        let mut concrete = None;
                        for (i, t) in self.types.iter().enumerate() {
                            if self.find_immut(i) == root && is_concrete_rigid(t) {
                                concrete = Some(t.clone());
                                break;
                            }
                        }
                        concrete.unwrap_or(proj)
                    } else {
                        proj
                    }
                };
                in_progress.remove(&key);
                resolved
            }
            _ => ty.map_children(|child| self.normalize_inner(ctx, child, in_progress, work)),
        }
    }

    fn normalize_with_cache(
        &mut self,
        ctx: &mut SemaContext,
        ty: &Ty,
        in_progress: &mut HashSet<(Ty, DefId, String)>,
        work: &mut usize,
        span: Span,
        bag: &mut DiagnosticBag,
    ) -> Ty {
        if *work >= MAX_PROJECTION_WORK {
            bag.emit(
                Diagnostic::error(format!(
                    "associated type projection limit ({MAX_PROJECTION_WORK}) exceeded while resolving `{}`",
                    ctx.display_ty(ty)
                ))
                .with_code("E0245")
                .with_primary_label(span, "projection expansion limit exceeded"),
            );
            return Ty::Error;
        }
        if let Ty::AssocProj {
            base,
            trait_def,
            assoc_name,
        } = ty
        {
            *work += 1;
            let norm_base = self.normalize_with_cache(ctx, base, in_progress, work, span, bag);
            if assoc_name == "Iter"
                && (*trait_def == WellKnown::Sequence.def_id()
                    || *trait_def == WellKnown::Iterable.def_id())
                && matches!(norm_base, Ty::Param { .. } | Ty::SelfTy)
                && self.has_bound(ctx, &norm_base, WellKnown::Cursor.def_id())
            {
                return norm_base;
            }
            let key = (norm_base.clone(), *trait_def, assoc_name.clone());
            if let Some(cached) = self.proj_cache.get(&key) {
                ctx.metrics.assoc_projection_cache_hits += 1;
                return cached.clone();
            }
            if !in_progress.insert(key.clone()) {
                bag.emit(
                    Diagnostic::error(format!(
                        "cyclic associated type projection `{}.{assoc_name}`",
                        ctx.display_ty(&norm_base)
                    ))
                    .with_code("E0246")
                    .with_primary_label(span, "cycle detected while resolving associated type"),
                );
                return Ty::Error;
            }
            let res = if let Some(bound_ty) =
                crate::traits::lookup_assoc_binding(ctx, &norm_base, *trait_def, assoc_name)
            {
                if bound_ty == *ty && crate::traits::is_iter_projection(&bound_ty) {
                    bound_ty
                } else {
                    self.normalize_with_cache(ctx, &bound_ty, in_progress, work, span, bag)
                }
            } else {
                Ty::AssocProj {
                    base: Box::new(norm_base),
                    trait_def: *trait_def,
                    assoc_name: assoc_name.clone(),
                }
            };
            in_progress.remove(&key);
            self.proj_cache.insert(key, res.clone());
            return res;
        }
        self.normalize_inner(ctx, ty, in_progress, work)
    }
}

fn is_concrete_rigid(ty: &Ty) -> bool {
    matches!(
        ty,
        Ty::Void
            | Ty::Never
            | Ty::Bool
            | Ty::Int(_)
            | Ty::Float64
            | Ty::String
            | Ty::Struct { .. }
            | Ty::Class { .. }
            | Ty::Enum { .. }
            | Ty::Opaque { .. }
    )
}

fn add_supertraits(ctx: &SemaContext, out: &mut HashSet<DefId>, root: DefId) {
    if !out.insert(root) {
        return;
    }
    let mut work = Vec::new();
    let mut current = root;
    loop {
        if let Some(info) = ctx.traits.get(&current) {
            for &sup in &info.supertraits {
                if out.insert(sup) {
                    work.push(sup);
                }
            }
        }
        let Some(next) = work.pop() else { break };
        current = next;
    }
}

/// Infers all associated-type bindings **once** for a single trait conformance
/// strictly from explicitly declared `impl` method signatures (`guide/src/traits-and-generics.md#associated-types-and-where-clauses`).
///
/// - Never inspects method bodies or call sites.
/// - Omitted default methods supply zero evidence.
/// - Method-local generic parameters cannot escape into a conformance-level binding.
/// - Conflicting or missing bindings are diagnosed with spans at all conflicting declarations.
pub fn infer_assoc_bindings(
    ctx: &SemaContext,
    imp: &ImplInfo,
    trait_def: DefId,
    bag: &mut DiagnosticBag,
) -> BTreeMap<String, Ty> {
    let Some(tinfo) = ctx.traits.get(&trait_def) else {
        return BTreeMap::new();
    };
    if tinfo.assoc_types.is_empty() {
        return BTreeMap::new();
    }

    // Collect candidates: assoc_name -> Vec<(inferred_ty, span)>
    let mut candidates: HashMap<String, Vec<(Ty, Span)>> = HashMap::new();

    // Map declared impl methods by CallableKey (omitted defaults are NOT in `imp.methods`).
    let impl_methods_by_key: HashMap<&crate::ids::CallableKey, DefId> = imp
        .methods
        .iter()
        .map(|&m| (&ctx.funcs[&m].callable_key, m))
        .collect();

    for &req_id in &tinfo.methods {
        let req_sig = &ctx.funcs[&req_id];
        let Some(&impl_mid) = impl_methods_by_key.get(&req_sig.callable_key) else {
            // Omitted default method supplies NO evidence (`guide/src/traits-and-generics.md#associated-types-and-where-clauses`).
            continue;
        };
        let impl_sig = &ctx.funcs[&impl_mid];

        // Method-local type parameter IDs that may NOT escape into associated type bindings.
        let method_tps: HashSet<TypeParamId> = impl_sig.generics.iter().map(|g| g.id).collect();
        // Align method type parameters by position: req_tp -> impl_tp.
        let mut req_to_impl_tp: HashMap<TypeParamId, Ty> = HashMap::new();
        for (rp, ip) in req_sig.generics.iter().zip(impl_sig.generics.iter()) {
            req_to_impl_tp.insert(
                rp.id,
                Ty::Param {
                    id: ip.id,
                    name: ip.name.clone(),
                },
            );
        }

        // Pair parameters and return type structurally.
        for (rp, ip) in req_sig.params.iter().zip(impl_sig.params.iter()) {
            let expected = rp.ty.substitute(&req_to_impl_tp, Some(&imp.target_ty));
            match_assoc_structural(
                trait_def,
                &imp.target_ty,
                &expected,
                &ip.ty,
                ip.span,
                &method_tps,
                &mut candidates,
                ctx,
                bag,
            );
        }
        let expected_ret = req_sig
            .ret_ty
            .substitute(&req_to_impl_tp, Some(&imp.target_ty));
        match_assoc_structural(
            trait_def,
            &imp.target_ty,
            &expected_ret,
            &impl_sig.ret_ty,
            impl_sig.span,
            &method_tps,
            &mut candidates,
            ctx,
            bag,
        );
    }

    let mut bindings = BTreeMap::new();
    for assoc in &tinfo.assoc_types {
        match candidates.get(&assoc.name) {
            None => {
                bag.emit(
                    Diagnostic::error(format!(
                        "could not infer associated type `{}` for `impl {} for {}`",
                        assoc.name,
                        tinfo.name,
                        ctx.display_ty(&imp.target_ty)
                    ))
                    .with_code("E0247")
                    .with_primary_label(
                        imp.span,
                        format!(
                            "no explicit method signature in this `impl` determines `{}`",
                            assoc.name
                        ),
                    )
                    .with_note("omitted default methods and callers never supply evidence for associated type bindings"),
                );
            }
            Some(cands) => {
                let (first_ty, first_span) = &cands[0];
                let mut conflict = false;
                for (ty, span) in &cands[1..] {
                    if ty != first_ty && !ty.is_error() && !first_ty.is_error() {
                        conflict = true;
                        bag.emit(
                            Diagnostic::error(format!(
                                "conflicting inferred types for associated type `{}` in `impl {} for {}`: `{}` vs `{}`",
                                assoc.name,
                                tinfo.name,
                                ctx.display_ty(&imp.target_ty),
                                ctx.display_ty(first_ty),
                                ctx.display_ty(ty)
                            ))
                            .with_code("E0248")
                            .with_primary_label(*span, format!("infers `{}` = `{}` here", assoc.name, ctx.display_ty(ty)))
                            .with_secondary_label(*first_span, format!("infers `{}` = `{}` here", assoc.name, ctx.display_ty(first_ty))),
                        );
                    }
                }
                if !conflict {
                    bindings.insert(assoc.name.clone(), first_ty.clone());
                }
            }
        }
    }

    bindings
}

#[allow(clippy::too_many_arguments)]
fn match_assoc_structural(
    trait_def: DefId,
    target_ty: &Ty,
    pattern: &Ty,
    actual: &Ty,
    span: Span,
    method_tps: &HashSet<TypeParamId>,
    candidates: &mut HashMap<String, Vec<(Ty, Span)>>,
    ctx: &SemaContext,
    bag: &mut DiagnosticBag,
) {
    match (pattern, actual) {
        (
            Ty::AssocProj {
                base,
                trait_def: pt,
                assoc_name,
            },
            act,
        ) if *pt == trait_def && (base.as_ref() == &Ty::SelfTy || base.as_ref() == target_ty) => {
            if mentions_any_param(act, method_tps) {
                bag.emit(
                    Diagnostic::error(format!(
                        "method-local type parameter cannot escape into associated type `{assoc_name}`"
                    ))
                    .with_code("E0249")
                    .with_primary_label(span, format!("`{}` uses a method-level type parameter", ctx.display_ty(act))),
                );
                return;
            }
            candidates
                .entry(assoc_name.clone())
                .or_default()
                .push((act.clone(), span));
        }
        (Ty::Optional(p), Ty::Optional(a))
        | (Ty::Array(p), Ty::Array(a))
        | (Ty::Set(p), Ty::Set(a)) => {
            match_assoc_structural(
                trait_def, target_ty, p, a, span, method_tps, candidates, ctx, bag,
            );
        }
        (Ty::Dict(pk, pv), Ty::Dict(ak, av)) => {
            match_assoc_structural(
                trait_def, target_ty, pk, ak, span, method_tps, candidates, ctx, bag,
            );
            match_assoc_structural(
                trait_def, target_ty, pv, av, span, method_tps, candidates, ctx, bag,
            );
        }
        (Ty::Result { ok: po, err: pe }, Ty::Result { ok: ao, err: ae }) => {
            match_assoc_structural(
                trait_def, target_ty, po, ao, span, method_tps, candidates, ctx, bag,
            );
            match_assoc_structural(
                trait_def, target_ty, pe, ae, span, method_tps, candidates, ctx, bag,
            );
        }
        (Ty::Tuple(pf), Ty::Tuple(af)) if pf.len() == af.len() => {
            for (x, y) in pf.iter().zip(af.iter()) {
                match_assoc_structural(
                    trait_def, target_ty, &x.ty, &y.ty, span, method_tps, candidates, ctx, bag,
                );
            }
        }
        (
            Ty::Fn {
                params: pp,
                ret: pr,
                ..
            },
            Ty::Fn {
                params: ap,
                ret: ar,
                ..
            },
        ) if pp.len() == ap.len() => {
            for (x, y) in pp.iter().zip(ap.iter()) {
                match_assoc_structural(
                    trait_def, target_ty, x, y, span, method_tps, candidates, ctx, bag,
                );
            }
            match_assoc_structural(
                trait_def, target_ty, pr, ar, span, method_tps, candidates, ctx, bag,
            );
        }
        (Ty::Struct { def: d1, args: a1 }, Ty::Struct { def: d2, args: a2 })
        | (Ty::Class { def: d1, args: a1 }, Ty::Class { def: d2, args: a2 })
        | (Ty::Enum { def: d1, args: a1 }, Ty::Enum { def: d2, args: a2 })
        | (Ty::Opaque { def: d1, args: a1 }, Ty::Opaque { def: d2, args: a2 })
            if d1 == d2 && a1.len() == a2.len() =>
        {
            for (x, y) in a1.iter().zip(a2.iter()) {
                match_assoc_structural(
                    trait_def, target_ty, x, y, span, method_tps, candidates, ctx, bag,
                );
            }
        }
        _ => {}
    }
}

fn mentions_any_param(ty: &Ty, set: &HashSet<TypeParamId>) -> bool {
    if set.is_empty() {
        return false;
    }
    ty.find_component(|t| matches!(t, Ty::Param { id, .. } if set.contains(id)))
        .is_some()
}
