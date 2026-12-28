//! Walk the stored fields of a particular specialization. Cleanup follows
//! strong edges. Sharing, transfer and borrow checks include weak aliases.

use std::collections::HashSet;

use finch_diagnostics::{Diagnostic, DiagnosticBag, codes};

use crate::assoc::WhereEnv;
use crate::collect::SemaContext;
use crate::hir::{HirGenericParam, bind_generics};
use crate::ids::{DefId, WellKnown};
use crate::traits::find_conformance;
use crate::ty::Ty;

pub(super) fn check_drop_acyclicity(ctx: &SemaContext, bag: &mut DiagnosticBag) {
    for conf in &ctx.conformances {
        if conf.trait_def != WellKnown::Drop.def_id() || !matches!(conf.target_ty, Ty::Class { .. })
        {
            continue;
        }
        // The impl's own equalities can prove, for instance, S.Item == Int.
        let env = WhereEnv::build(
            ctx,
            &conf.generics,
            &conf.where_predicates,
            conf.span,
            &mut DiagnosticBag::new(),
        );
        let Some(risk) = Storage::new(ctx, &env, Query::Cycle).find(&conf.target_ty) else {
            continue;
        };
        let owner = ctx.display_ty(&conf.target_ty);
        let stored = ctx.display_ty(&risk);
        let diagnostic = Diagnostic::error(format!(
            "cannot implement `Drop` for class `{owner}` because its storage can reach a strong reference cycle"
        )).with_code(codes::E0401);
        if is_open(&risk) {
            bag.emit(diagnostic
                .with_primary_label(conf.span, format!("cannot prove stored type `{stored}` is acyclic"))
                .with_help("implement `Drop` for a concrete specialization whose stored types are acyclic"));
        } else {
            let path = conf
                .target_ty
                .nominal_def()
                .and_then(|id| ctx.type_facts.get(&id))
                .filter(|facts| !facts.cycle_path.is_empty())
                .map_or_else(
                    || format!("{owner} -> {stored}"),
                    |facts| facts.cycle_path.join(" -> "),
                );
            bag.emit(
                diagnostic
                    .with_primary_label(conf.span, "`Drop` requires acyclic storage")
                    .with_note(format!("possible cycle path: {path}")),
            );
        }
    }
}

pub(crate) fn ty_has_drop(ctx: &SemaContext, env: &WhereEnv, ty: &Ty) -> bool {
    Storage::new(ctx, env, Query::Hook).normalized(ty).is_some()
}

/// One hook is bounded. A stored collection of hook owners need not be.
pub(crate) fn has_unbounded_drop(ctx: &SemaContext, env: &WhereEnv, ty: &Ty) -> bool {
    Storage::new(ctx, env, Query::Collection)
        .normalized(ty)
        .is_some()
}

fn is_open(ty: &Ty) -> bool {
    matches!(
        ty,
        Ty::Param { .. } | Ty::AssocProj { .. } | Ty::SelfTy | Ty::Infer(_)
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Query {
    Cycle,
    Collection,
    Hook,
}

struct Storage<'a> {
    ctx: &'a SemaContext,
    env: &'a WhereEnv,
    query: Query,
    path: Vec<Ty>,
    done: HashSet<Ty>,
}

impl<'a> Storage<'a> {
    fn new(ctx: &'a SemaContext, env: &'a WhereEnv, query: Query) -> Self {
        Self {
            ctx,
            env,
            query,
            path: vec![],
            done: HashSet::new(),
        }
    }

    fn normalized(&mut self, ty: &Ty) -> Option<Ty> {
        if ty.mentions_assoc_proj() {
            self.find(&self.env.normalize(self.ctx, ty))
        } else {
            self.find(ty)
        }
    }

    fn element(&mut self, ty: &Ty) -> Option<Ty> {
        if self.query == Query::Collection {
            // A recursive value can occur on both sides of an array edge.
            // Start a fresh hook search so the wrapper walk cannot prune it.
            Self::new(self.ctx, self.env, Query::Hook).find(ty)
        } else {
            self.find(ty)
        }
    }

    fn find(&mut self, ty: &Ty) -> Option<Ty> {
        match ty {
            Ty::Class { def, args } | Ty::Struct { def, args } | Ty::Enum { def, args } => {
                self.nominal(ty, *def, args)
            }
            Ty::Array(t) | Ty::Set(t) => self.element(t),
            Ty::Dict(a, b) => self.element(a).or_else(|| self.element(b)),
            Ty::Optional(t) => self.find(t),
            Ty::Result { ok, err } => self.find(ok).or_else(|| self.find(err)),
            Ty::Tuple(fields) => fields.iter().find_map(|field| self.find(&field.ty)),
            Ty::Opaque { def, args } => {
                if self.query == Query::Hook && self.has_hook(ty, *def) {
                    return Some(ty.clone());
                }
                args.iter().find_map(|arg| self.find(arg))
            }
            // A generic argument can itself be [Ticket]. Erased values
            // and closure environments can also own the entire collection.
            _ if is_open(ty) || matches!(ty, Ty::Fn { .. } | Ty::Existential { .. }) => {
                Some(ty.clone())
            }
            _ => None,
        }
    }

    fn has_hook(&self, ty: &Ty, def: DefId) -> bool {
        if !self
            .ctx
            .type_facts
            .get(&def)
            .is_some_and(|facts| facts.has_drop)
        {
            return false;
        }
        // The nominal flag means some specialization has a hook. Only an
        // open receiver or a built-in opaque handle needs that upper bound.
        matches!(ty, Ty::Opaque { .. })
            || ty.find_component(is_open).is_some()
            || find_conformance(self.ctx, ty, WellKnown::Drop.def_id(), self.env).is_some()
    }

    fn nominal(&mut self, ty: &Ty, def: DefId, args: &[Ty]) -> Option<Ty> {
        if self.done.contains(ty) {
            return None;
        }
        if self.query == Query::Hook && self.has_hook(ty, def) {
            return Some(ty.clone());
        }
        if let Some(i) = self.path.iter().position(|outer| outer == ty) {
            return match self.query {
                // A recursive value only forms a reference cycle through a class.
                Query::Cycle => self.path[i..]
                    .iter()
                    .any(|t| matches!(t, Ty::Class { .. }))
                    .then(|| ty.clone()),
                // A list can release one hook per node. Look for hooks
                // in one node just as we would in one array element.
                Query::Collection => self.element(ty),
                Query::Hook => None,
            };
        }
        // A specialization can be reached via another field declaration,
        // e.g. Box<Wrap<Int>> -> Wrap<Int> -> Box<Int>. Guard repeated
        // growth (Node<T> -> Node<[T]>) without discarding finite nesting.
        let mut ancestors = self
            .path
            .iter()
            .rev()
            .filter(|t| t.nominal_def() == Some(def));
        if let Some(outer) = ancestors.nth(1)
            && type_size(ty) > type_size(outer)
        {
            return Some(ty.clone());
        }
        self.path.push(ty.clone());
        let ctx = self.ctx;
        let subst = bind_generics(ctx.nominal_generics(def), args);
        let mut inspect = |field: &Ty| self.normalized(&field.substitute(&subst, Some(ty)));
        let result = if let Some(e) = ctx.enums.get(&def) {
            e.cases
                .iter()
                .flat_map(|case| &case.payload)
                .find_map(inspect)
        } else {
            super::strong_fields(ctx.stored_fields(def)).find_map(|f| inspect(&f.ty))
        };
        self.path.pop();
        self.done.insert(ty.clone());
        result
    }
}

fn type_size(ty: &Ty) -> usize {
    let mut size = 0;
    ty.visit_components(|_| size += 1);
    size
}

/// A single yes/no query over stored fields. Every caller stops at the
/// first failing field, so revisiting a specialization cannot change the
/// answer. This also bounds repeated fields such as Pair<T>(T, T).
#[derive(Default)]
pub(crate) struct StoredFields {
    seen: HashSet<Ty>,
    path: Vec<(DefId, usize)>,
}

impl StoredFields {
    /// Whether the walk is inside a declaration, at a value that it stores.
    pub(crate) fn in_holder(&self) -> bool {
        !self.path.is_empty()
    }

    pub(crate) fn any(
        &mut self,
        ctx: &SemaContext,
        ty: &Ty,
        mut check: impl FnMut(&Ty, &mut Self) -> bool,
    ) -> bool {
        !self.all(ctx, ty, |field, path| !check(field, path))
    }

    pub(crate) fn all(
        &mut self,
        ctx: &SemaContext,
        ty: &Ty,
        check: impl FnMut(&Ty, &mut Self) -> bool,
    ) -> bool {
        // Weak fields count too. A type whose declaration is not loaded has
        // no parts to ask about, and the answer for it is false.
        let Some(def) = ty.nominal_def() else {
            return false;
        };
        ctx.stored_parts(def).is_some_and(|parts| {
            let parts = parts.map(|part| part.ty);
            self.all_parts(ty, ctx.nominal_generics(def), parts, check)
        })
    }

    /// [`Self::all`] for a declaration that the caller has looked up.
    pub(crate) fn all_parts<'p>(
        &mut self,
        ty: &Ty,
        generics: &[HirGenericParam],
        mut parts: impl Iterator<Item = &'p Ty>,
        mut check: impl FnMut(&Ty, &mut Self) -> bool,
    ) -> bool {
        let (Ty::Struct { def, args } | Ty::Class { def, args } | Ty::Enum { def, args }) = ty
        else {
            return false;
        };
        if !self.seen.insert(ty.clone()) {
            return true;
        }
        // Box<Box<T>> -> Box<T> is finite nesting. Only stop expanding a
        // recursive declaration when the specialization fails to shrink,
        // e.g. Node<T> -> Node<[T]>. Inspect its new arguments in that case.
        let size = type_size(ty);
        if self
            .path
            .iter()
            .rev()
            .any(|(id, n)| id == def && size >= *n)
        {
            return args.iter().all(|arg| check(arg, self));
        }
        self.path.push((*def, size));
        let subst = bind_generics(generics, args);
        let result = parts.all(|part| check(&part.substitute(&subst, None), self));
        self.path.pop();
        result
    }
}
