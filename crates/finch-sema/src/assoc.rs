//! Local associated-type inference (`guide/src/traits-and-generics.md#associated-types-and-where-clauses`),
//! `where`-clause equivalence groups, and bounded cached projection normalization.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};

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
    /// How many implementations wait for the answer to one of their conditions.
    searches: Searches,
}

/// The conditions of nested types end long before this.
const MAX_SEARCHES: usize = 128;

/// Atomic only because the language server shares its snapshots between
/// threads. A copy starts without open searches.
#[derive(Debug, Default)]
struct Searches(AtomicUsize);

impl Clone for Searches {
    fn clone(&self) -> Self {
        Self::default()
    }
}

pub(crate) struct Search<'a>(&'a AtomicUsize);

impl Drop for Search<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

impl WhereEnv {
    /// `None` if too many searches for an implementation are open.
    pub(crate) fn enter_search(&self) -> Option<Search<'_>> {
        let search = Search(&self.searches.0);
        (search.0.fetch_add(1, Ordering::Relaxed) < MAX_SEARCHES).then_some(search)
    }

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

    /// Fast check returning `true` when `func` has no generic parameters, no
    /// `where` clauses (own or enclosing `impl`), and no `TraitDefault` `Self` bound.
    pub(crate) fn is_trivial_for(ctx: &SemaContext, func: &crate::hir::HirFunction) -> bool {
        if let Some(sig) = ctx.funcs.get(&func.def_id) {
            sig.generics.is_empty()
                && sig.where_predicates.is_empty()
                && !(sig.kind == crate::hir::FuncKind::TraitDefault && sig.trait_def.is_some())
                && sig.outer_generics(ctx).is_empty()
                && sig
                    .impl_id
                    .and_then(|id| ctx.impls.get(&id))
                    .is_none_or(|imp| imp.where_predicates.is_empty())
        } else {
            func.generics.is_empty() && func.where_predicates.is_empty()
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
                let l_idx = env.intern_resolved(ctx, lhs);
                let r_idx = env.intern_resolved(ctx, rhs);
                env.union(l_idx, r_idx);
            }
        }

        // Then attach all bounds to their equivalence group roots.
        for pred in predicates {
            if let HirWherePredicate::Bound { ty, trait_def } = pred {
                let idx = env.intern_resolved(ctx, ty);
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

    /// A condition can name an associated type that is already known, as
    /// `Self.Item` in an `impl`. It then holds for that type too.
    fn intern_resolved(&mut self, ctx: &SemaContext, ty: &Ty) -> usize {
        let idx = self.intern(ty.clone());
        let resolved = self.normalize(ctx, ty);
        if resolved != *ty {
            let other = self.intern(resolved);
            self.union(idx, other);
        }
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
        let na = self.normalize_cow(ctx, a);
        let nb = self.normalize_cow(ctx, b);
        if na == nb {
            return true;
        }
        if let (Some(&ia), Some(&ib)) = (
            self.index_of.get(na.as_ref()),
            self.index_of.get(nb.as_ref()),
        ) {
            return self.find_immut(ia) == self.find_immut(ib);
        }
        // Also check recursively for compound types like `Optional<C.Item>` vs `Optional<D.Input>`
        na.same_labels_and_transfers(&nb)
            && na
                .all_parts(&nb, &mut |x, y| self.are_equal(ctx, x, y))
                .unwrap_or(false)
    }

    /// Returns `true` if `ty` (or any type equal to it in this `WhereEnv`) has trait bound `trait_def`.
    pub fn has_bound(&self, ctx: &SemaContext, ty: &Ty, trait_def: DefId) -> bool {
        let norm = self.normalize_cow(ctx, ty);
        if let Some(&idx) = self.index_of.get(norm.as_ref()) {
            let root = self.find_immut(idx);
            if self
                .class_bounds
                .get(&root)
                .is_some_and(|set| set.contains(&trait_def))
            {
                return true;
            }
        }
        matches!(norm.as_ref(), Ty::Param { .. } | Ty::AssocProj { .. })
            && self.bounds_of(ctx, norm.as_ref()).contains(&trait_def)
    }

    /// Returns all trait bounds known for `ty` in this `WhereEnv`.
    pub fn bounds_of(&self, ctx: &SemaContext, ty: &Ty) -> Vec<DefId> {
        let norm = self.normalize_cow(ctx, ty);
        let mut out = HashSet::new();
        if let Some(&idx) = self.index_of.get(norm.as_ref()) {
            let root = self.find_immut(idx);
            if let Some(set) = self.class_bounds.get(&root) {
                out.extend(set.iter().copied());
            }
        }
        if let Ty::Param { id, .. } = norm.as_ref()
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
        } = norm.as_ref()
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

    fn normalize_cow<'a>(&self, ctx: &SemaContext, ty: &'a Ty) -> Cow<'a, Ty> {
        if !ty.mentions_assoc_proj() {
            return Cow::Borrowed(ty);
        }
        let mut in_progress = HashSet::new();
        let mut work = 0usize;
        Cow::Owned(self.normalize_unified(ctx, ty, &mut in_progress, &mut work, None))
    }

    /// Normalizes associated type projections using known conformances and `where` equalities,
    /// with cycle detection and bounded work limit (`guide/src/getting-started.md#running-single-file-scripts-with-finchc`).
    pub fn normalize(&self, ctx: &SemaContext, ty: &Ty) -> Ty {
        if !ty.mentions_assoc_proj() {
            return ty.clone();
        }
        let mut in_progress = HashSet::new();
        let mut work = 0usize;
        self.normalize_unified(ctx, ty, &mut in_progress, &mut work, None)
    }

    /// Normalizes with explicit diagnostic reporting for projection cycles or exhausted work limit.
    pub fn normalize_checked(
        &mut self,
        ctx: &mut SemaContext,
        ty: &Ty,
        span: Span,
        bag: &mut DiagnosticBag,
    ) -> Ty {
        if !ty.mentions_assoc_proj() {
            return ty.clone();
        }
        let mut in_progress = HashSet::new();
        let mut work = 0usize;
        let mut checked = CheckedNorm {
            staged_cache: HashMap::new(),
            cache_hits: 0,
            span,
            bag,
            emitted_limit: false,
        };
        let res = self.normalize_unified(ctx, ty, &mut in_progress, &mut work, Some(&mut checked));
        ctx.metrics.assoc_projection_cache_hits += checked.cache_hits;
        self.proj_cache.extend(checked.staged_cache);
        res
    }

    fn resolve_concrete_equivalence(&self, proj: &Ty) -> Option<Ty> {
        let &idx = self.index_of.get(proj)?;
        let root = self.find_immut(idx);
        self.types
            .iter()
            .enumerate()
            .find(|&(i, t)| self.find_immut(i) == root && has_known_shape(t))
            .map(|(_, t)| t.clone())
    }

    fn normalize_unified(
        &self,
        ctx: &SemaContext,
        ty: &Ty,
        in_progress: &mut HashSet<(Ty, DefId, String)>,
        work: &mut usize,
        mut mode: Option<&mut CheckedNorm<'_>>,
    ) -> Ty {
        if !ty.mentions_assoc_proj() {
            return ty.clone();
        }
        if *work >= MAX_PROJECTION_WORK {
            if let Some(m) = mode {
                if !m.emitted_limit {
                    m.emitted_limit = true;
                    m.bag.emit(
                        Diagnostic::error(format!(
                            "associated type projection limit ({MAX_PROJECTION_WORK}) exceeded while resolving `{}`",
                            ctx.display_ty(ty)
                        ))
                        .with_code("E0245")
                        .with_primary_label(m.span, "projection expansion limit exceeded"),
                    );
                }
                return Ty::Error;
            }
            return ty.clone();
        }
        match ty {
            Ty::AssocProj {
                base,
                trait_def,
                assoc_name,
            } => {
                *work += 1;
                let norm_base =
                    self.normalize_unified(ctx, base, in_progress, work, mode.as_deref_mut());
                if norm_base.is_error() {
                    return Ty::Error;
                }
                if assoc_name == "Iter"
                    && (*trait_def == WellKnown::Sequence.def_id()
                        || *trait_def == WellKnown::Iterable.def_id())
                    && matches!(norm_base, Ty::Param { .. } | Ty::SelfTy)
                    && self.has_bound(ctx, &norm_base, WellKnown::Cursor.def_id())
                {
                    return norm_base;
                }
                let key = (norm_base.clone(), *trait_def, assoc_name.clone());
                let cached = self
                    .proj_cache
                    .get(&key)
                    .or_else(|| mode.as_ref().and_then(|m| m.staged_cache.get(&key)))
                    .cloned();
                if let Some(cached) = cached {
                    if let Some(m) = mode {
                        m.cache_hits += 1;
                    }
                    return cached;
                }
                if !in_progress.insert(key.clone()) {
                    if let Some(m) = mode {
                        m.bag.emit(
                            Diagnostic::error(format!(
                                "cyclic associated type projection `{}.{assoc_name}`",
                                ctx.display_ty(&norm_base)
                            ))
                            .with_code("E0246")
                            .with_primary_label(
                                m.span,
                                "cycle detected while resolving associated type",
                            ),
                        );
                        return Ty::Error;
                    }
                    return Ty::AssocProj {
                        base: Box::new(norm_base),
                        trait_def: *trait_def,
                        assoc_name: assoc_name.clone(),
                    };
                }
                // Check concrete conformance table first, then concrete rigid equivalence group.
                let resolved = if let Some(bound_ty) =
                    crate::traits::lookup_assoc_binding(ctx, &norm_base, *trait_def, assoc_name)
                {
                    let is_canonical_iter = crate::traits::is_iter_projection(&bound_ty)
                        && matches!(&bound_ty, Ty::AssocProj { base: b, .. } if b.as_ref() == &norm_base)
                        && (crate::traits::is_iter_projection(&norm_base)
                            || crate::traits::builtin_iterable_item(&norm_base).is_some()
                            || matches!(norm_base, Ty::Param { .. } | Ty::SelfTy));
                    if is_canonical_iter {
                        bound_ty
                    } else {
                        self.normalize_unified(
                            ctx,
                            &bound_ty,
                            in_progress,
                            work,
                            mode.as_deref_mut(),
                        )
                    }
                } else {
                    let proj = Ty::AssocProj {
                        base: Box::new(norm_base),
                        trait_def: *trait_def,
                        assoc_name: assoc_name.clone(),
                    };
                    self.resolve_concrete_equivalence(&proj).unwrap_or(proj)
                };
                in_progress.remove(&key);
                if let Some(m) = mode {
                    m.staged_cache.insert(key, resolved.clone());
                }
                resolved
            }
            _ => ty.map_children(|child| {
                self.normalize_unified(ctx, child, in_progress, work, mode.as_deref_mut())
            }),
        }
    }
}

struct CheckedNorm<'a> {
    staged_cache: HashMap<(Ty, DefId, String), Ty>,
    cache_hits: usize,
    span: Span,
    bag: &'a mut DiagnosticBag,
    emitted_limit: bool,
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

/// Like [`is_concrete_rigid`], and also a type such as `(Self.Key, Self.Value)`.
/// Its parts can still be unknown, so two of them need not contradict each other.
fn has_known_shape(ty: &Ty) -> bool {
    is_concrete_rigid(ty)
        || matches!(
            ty,
            Ty::Tuple(_)
                | Ty::Array(_)
                | Ty::Set(_)
                | Ty::Dict(..)
                | Ty::Optional(_)
                | Ty::Result { .. }
                | Ty::Fn { .. }
        )
}

pub(crate) fn add_supertraits(ctx: &SemaContext, out: &mut HashSet<DefId>, root: DefId) {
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
        let paired = req_sig.generics.iter().zip(&impl_sig.generics);
        let req_to_impl_tp: HashMap<_, _> = paired.map(|(rp, ip)| (rp.id, ip.ty())).collect();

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
                // A signature can also use an associated type by its name. That is
                // no evidence as long as another signature states the type itself.
                // `check_methods` compares all of them once every type is known.
                let stated: Vec<_> = cands
                    .iter()
                    .filter(|(ty, _)| !ty.mentions_assoc_proj())
                    .collect();
                let (first_ty, first_span) = stated.first().copied().unwrap_or(&cands[0]);
                let mut conflict = false;
                for (ty, span) in stated.iter().skip(1) {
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
            // `Self.Item` in the `impl` names the type and does not determine it.
            if act == pattern {
                return;
            }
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
        _ => {
            pattern.all_parts(actual, &mut |p, a| {
                match_assoc_structural(
                    trait_def, target_ty, p, a, span, method_tps, candidates, ctx, bag,
                );
                true
            });
        }
    }
}

fn mentions_any_param(ty: &Ty, set: &HashSet<TypeParamId>) -> bool {
    if set.is_empty() {
        return false;
    }
    ty.find_component(|t| matches!(t, Ty::Param { id, .. } if set.contains(id)))
        .is_some()
}
