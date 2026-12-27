//! Callback obligations follow a function value through immutable aliases.
//! Inference and checking must agree about the callee and the argument slots.

use std::collections::{BTreeMap, HashMap, HashSet};

use super::{
    ValueShareProof, align_arg_param_indices,
    dispatchers::{Receives, Writes, held_locals, may_share, selected},
    summaries::Summary,
};
use crate::assoc::WhereEnv;
use crate::collect::SemaContext;
use crate::hir::{
    CallTarget, HirBlock, HirExpr, HirExprKind, HirFunction, HirPatternKind, HirStmt, HirStmtKind,
    ParamSummary, ShareRequirement,
};
use crate::ids::{ClosureId, DefId, LocalId, WellKnown};
use crate::traits::{builtin_iterable_item, is_iter_projection, lookup_assoc_binding};
use crate::ty::Ty;
use crate::visit::{Visitor, visit_block};

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Target {
    Named(DefId),
    Literal(ClosureId),
}

/// Visit the types that built-in containers in `ty` hold, or `ty` itself.
fn for_each_leaf<'a>(ty: &'a Ty, visit: &mut impl FnMut(&'a Ty)) {
    match ty {
        Ty::Array(item) | Ty::Set(item) | Ty::Optional(item) => for_each_leaf(item, visit),
        Ty::Dict(a, b) | Ty::Result { ok: a, err: b } => {
            for_each_leaf(a, visit);
            for_each_leaf(b, visit);
        }
        leaf => visit(leaf),
    }
}

fn is_open_leaf(ty: &Ty) -> bool {
    matches!(ty, Ty::Param { .. } | Ty::AssocProj { .. } | Ty::SelfTy)
}

/// The open types which [`needs_contract`] defers to a caller.
pub(super) fn open_types(ty: &Ty) -> Vec<&Ty> {
    let mut open = Vec::new();
    for_each_leaf(ty, &mut |leaf| {
        if is_open_leaf(leaf) {
            open.push(leaf);
        }
    });
    open
}

/// A generic relay must export the obligation before knowing whether T
/// stands for a callback. Enforce it once a concrete argument supplies the
/// type. Plain data passed to a higher-order function stays task local.
pub(super) fn needs_contract(ty: &Ty, generic: bool) -> bool {
    let mut needed = false;
    for_each_leaf(ty, &mut |leaf| {
        needed |=
            matches!(leaf, Ty::Fn { .. } | Ty::Struct { .. }) || (generic && is_open_leaf(leaf));
    });
    needed
}

/// Use the same Iterable.Iter.Item projection as a for loop. A task-local
/// cursor can yield a perfectly ordinary value such as an integer.
///
/// `traits::iteration_types` answers for the loop itself. This lookup does not
/// normalize what it finds, so it gives no item for a wrapper that forwards the
/// cursor of another user type, such as `Relay<Numbers>`.
pub(super) fn item_type(ctx: &SemaContext, ty: &Ty) -> Option<Ty> {
    if let Some(item) = builtin_iterable_item(ty) {
        return Some(item);
    }
    if !matches!(ty, Ty::Class { .. } | Ty::Struct { .. } | Ty::Enum { .. }) {
        return None;
    }
    let cursor = lookup_assoc_binding(ctx, ty, WellKnown::Iterable.def_id(), "Iter")?;
    lookup_assoc_binding(ctx, &cursor, WellKnown::Cursor.def_id(), "Item")
}

/// A generic loop retains S.Iter.Item (or S.Item for a cursor) in HIR.
/// Both projections must refer to this exact source, including its type
/// parameter identity. Concrete sources can use their resolved conformance.
pub(super) fn is_item_of(ctx: &SemaContext, source: &Ty, item: &Ty) -> bool {
    if let Ty::AssocProj {
        base: cursor,
        trait_def,
        assoc_name,
    } = item
        && *trait_def == WellKnown::Cursor.def_id()
        && assoc_name == "Item"
        && (cursor.as_ref() == source
            || (is_iter_projection(cursor)
                && matches!(cursor.as_ref(), Ty::AssocProj { base, .. } if base.as_ref() == source)))
    {
        return true;
    }
    item_type(ctx, source).as_ref() == Some(item)
}

/// Methods of these built-in types pass their elements to callbacks.
pub(crate) fn has_elements(ty: &Ty) -> bool {
    matches!(
        ty,
        Ty::Array(_) | Ty::Dict(..) | Ty::Set(_) | Ty::Optional(_) | Ty::Result { .. }
    )
}

pub(super) fn checked_at_call(ty: &Ty) -> bool {
    needs_contract(ty, false)
}

#[derive(Default)]
pub(crate) struct CallTargets {
    aliases: HashMap<LocalId, Target>,
    literals: HashMap<ClosureId, Vec<ParamSummary>>,
    /// Literals that are still to be summarized. A call can come before the
    /// write of its function.
    pending: HashSet<ClosureId>,
    /// Every known function that a local may hold, including after a branch
    /// or another write. An alias holds exactly one.
    writes: HashMap<LocalId, HashSet<Target>>,
    /// See [`SemaContext::confined_callbacks`].
    confined: HashSet<LocalId>,
    /// The function parameters of the literals in this body.
    literal_params: HashSet<LocalId>,
    /// Locals whose unknown function may give its argument to another task.
    held: HashSet<LocalId>,
}

impl CallTargets {
    pub(crate) fn collect(
        ctx: &SemaContext,
        func: &HirFunction,
        body: &HirBlock,
        where_env: &WhereEnv,
    ) -> Self {
        if !func
            .locals
            .iter()
            .any(|l| matches!(l.ty, Ty::Fn { .. }) || (l.is_param && needs_contract(&l.ty, true)))
        {
            return Self::default();
        }
        let mut writes = Writes::default();
        visit_block(body, &mut writes);
        let confined = ctx.confined_callbacks.get(&func.def_id).cloned();
        let confined = confined.unwrap_or_default();
        let mut targets = Self {
            held: held_locals(func, &writes, &confined),
            confined,
            ..Self::default()
        };
        targets.follow(&writes);
        targets.literal_params = writes.params;
        targets.pending = writes.literals;
        let mut collector = Collector {
            ctx,
            where_env,
            name: &func.name,
            targets,
            writes: 0,
        };
        visit_block(body, &mut collector);
        collector.targets
    }

    pub(super) fn is_confined(&self, param: LocalId) -> bool {
        self.confined.contains(&param)
    }

    fn follow(&mut self, writes: &Writes) {
        let mut grew = true;
        while grew {
            grew = false;
            for (local, values) in &writes.locals {
                for value in values {
                    let found = self.possible(value);
                    let known = self.writes.entry(*local).or_default();
                    let before = known.len();
                    known.extend(found);
                    grew |= known.len() != before;
                }
            }
        }
    }

    /// The known functions that this expression can select.
    fn possible(&self, function: &HirExpr) -> Vec<Target> {
        let mut values = Vec::new();
        selected(function, &mut values);
        let mut targets = Vec::new();
        for value in values {
            match value.kind {
                HirExprKind::Local(id) => {
                    targets.extend(self.writes.get(&id).into_iter().flatten())
                }
                _ => targets.extend(self.value(value)),
            }
        }
        targets
    }

    pub(super) fn literal(&self, id: ClosureId) -> Option<&[ParamSummary]> {
        self.literals.get(&id).map(Vec::as_slice)
    }

    fn value(&self, expr: &HirExpr) -> Option<Target> {
        match &expr.kind {
            HirExprKind::FuncRef { def_id, .. } => Some(Target::Named(*def_id)),
            HirExprKind::Closure { id, .. } => Some(Target::Literal(*id)),
            HirExprKind::Local(id) => self.aliases.get(id).copied(),
            HirExprKind::ConvertFunction(inner) => self.value(inner),
            _ => None,
        }
    }

    fn params<'a>(&'a self, ctx: &'a SemaContext, target: Target) -> Option<&'a [ParamSummary]> {
        match target {
            Target::Named(id) => ctx.callback_summaries.get(&id),
            Target::Literal(id) => self.literals.get(&id),
        }
        .map(Vec::as_slice)
    }

    /// Intrinsic collection methods call a supplied function on the elements.
    /// If that function can forward one to a task, the collection must supply
    /// shareable elements. Inspect the declaration to distinguish a callback
    /// slot from an ordinary element that happens to have a function type.
    pub(super) fn shares_elements(
        &self,
        ctx: &SemaContext,
        target: &CallTarget,
        receiver: &HirExpr,
        args: &[HirExpr],
    ) -> bool {
        let dispatches = |callback: &HirExpr, param| self.dispatches(ctx, callback, param);
        self.uses_elements(ctx, target, receiver, args, dispatches)
    }

    /// Whether a callback that receives elements satisfies `uses`.
    pub(super) fn uses_elements(
        &self,
        ctx: &SemaContext,
        target: &CallTarget,
        receiver: &HirExpr,
        args: &[HirExpr],
        uses: impl Fn(&HirExpr, usize) -> bool,
    ) -> bool {
        let Some(def) = target.static_callee_def() else {
            return false;
        };
        let Some(sig) = ctx.funcs.get(&def) else {
            return false;
        };
        let is_well_known = WellKnown::from_def_id(def).is_some();
        let iterable_elem = if is_well_known {
            if !has_elements(&receiver.ty) {
                return false;
            }
            None
        } else if sig.owner_ty.is_some() && !sig.is_static {
            let Some(elem) = item_type(ctx, &receiver.ty) else {
                return false;
            };
            Some(elem)
        } else {
            return false;
        };
        let mapping = align_arg_param_indices(ctx, Some(def), args, sig.params.len());
        args.iter().enumerate().any(|(i, arg)| {
            let Ty::Fn { params, .. } = &arg.ty else {
                return false;
            };
            let slot = mapping
                .as_ref()
                .and_then(|m| m.get(i))
                .copied()
                .unwrap_or(i);
            let Some(Ty::Fn {
                params: formal_params,
                ..
            }) = sig.params.get(slot).map(|p| &p.ty)
            else {
                return false;
            };
            params.iter().enumerate().any(|(index, ty)| {
                if let Some(elem) = &iterable_elem {
                    let is_method_generic = formal_params
                        .get(index)
                        .is_some_and(|fp| sig.generics.iter().any(|g| &g.ty() == fp));
                    !is_method_generic && ty == elem && needs_contract(ty, true) && uses(arg, index)
                } else {
                    // The first reducer parameter is the accumulator, not an element.
                    !(def == WellKnown::ArrayReduceMethod.def_id() && index == 0)
                        && needs_contract(ty, true)
                        && uses(arg, index)
                }
            })
        })
    }

    /// Whether a known function gives this argument to another task. An
    /// unknown one does not: `dispatchers` checked it where it was made.
    pub(super) fn reaches_task(&self, ctx: &SemaContext, callback: &HirExpr, param: usize) -> bool {
        self.possible(callback)
            .into_iter()
            .any(|target| match self.params(ctx, target) {
                Some(effects) => effects.get(param).is_some_and(|s| s.reaches_task),
                None => matches!(target, Target::Literal(id) if self.pending.contains(&id)),
            })
    }

    /// A literal's own parameter can hold a function that shares, because
    /// each direct call of the literal proves the arguments it can see. It
    /// cannot see a captured value.
    pub(super) fn is_literal_param(&self, callback: &HirExpr) -> bool {
        matches!(&callback.kind, HirExprKind::Local(id) if self.literal_params.contains(id))
    }

    fn effects<'a>(
        &'a self,
        ctx: &'a SemaContext,
        callback: &HirExpr,
    ) -> Option<&'a [ParamSummary]> {
        self.value(callback).and_then(|v| self.params(ctx, v))
    }

    fn may_share(&self, function: &HirExpr) -> bool {
        let mut values = Vec::new();
        selected(function, &mut values);
        values.iter().any(|value| may_share(&self.held, value))
    }

    pub(super) fn dispatches(&self, ctx: &SemaContext, callback: &HirExpr, param: usize) -> bool {
        self.effects(ctx, callback)
            .and_then(|effects| effects.get(param))
            .map_or_else(
                || self.may_share(callback),
                |s| s.required_sharing != ShareRequirement::Local || s.crosses_task,
            )
    }

    pub(crate) fn resolve<'a>(
        &'a self,
        ctx: &'a SemaContext,
        target: &CallTarget,
        callee: Option<&HirExpr>,
        args: &[HirExpr],
    ) -> Contract<'a> {
        let resolved = match target {
            CallTarget::Indirect => callee.and_then(|e| self.value(e)),
            _ => target.static_callee_def().map(Target::Named),
        };
        let def = match resolved {
            Some(Target::Named(def)) => Some(def),
            _ => None,
        };
        let params = resolved.and_then(|value| self.params(ctx, value));
        let indices = params.and_then(|p| align_arg_param_indices(ctx, def, args, p.len()));
        let shares_seed = def == Some(WellKnown::ArrayReduceMethod.def_id())
            && matches!(args, [seed, combine] if needs_contract(&seed.ty, true)
                && self.dispatches(ctx, combine, 0));
        let fallback =
            if shares_seed || (matches!(target, CallTarget::Indirect) && params.is_none()) {
                // A mutable function variable or higher-order parameter can refer
                // to a dispatcher. `dispatchers` keeps one out of every other
                // place. Any function can store its argument.
                let shares = shares_seed || callee.is_some_and(|c| self.may_share(c));
                Some(ParamSummary {
                    escapes: true,
                    // Defer checking a generic argument until its concrete
                    // callback type is known at the instantiating call.
                    required_sharing: if shares {
                        ShareRequirement::Value
                    } else {
                        ShareRequirement::Local
                    },
                    feeds_result_back: shares && !shares_seed,
                    retains_env_in_return: true,
                    reaches_task: matches!(args, [_, combine] if shares_seed
                        && self.reaches_task(ctx, combine, 0)),
                    called_unchecked: true,
                    ..ParamSummary::default()
                })
            } else {
                None
            };
        Contract {
            def,
            params,
            indices,
            fallback,
            shares_seed,
        }
    }

    /// The first call uses the checked seed. Later calls receive the previous
    /// result. A reducer can return its unchanged parameter or a value with
    /// an independent proof, but an arbitrary callback result is opaque.
    pub(super) fn safe_accumulator_result(
        &self,
        combine: &HirExpr,
        factories: &BTreeMap<DefId, ValueShareProof>,
    ) -> bool {
        if let Some(Target::Named(id)) = self.value(combine) {
            return factories.get(&id) == Some(&ValueShareProof::ProvenShareable);
        }
        let HirExprKind::Closure { params, body, .. } = &combine.kind else {
            return false;
        };
        let Some(seed) = params.first() else {
            return false;
        };
        let mut returns = AccumulatorReturns {
            seed: seed.local_id,
            factories,
            safe: true,
        };
        visit_block(body, &mut returns);
        returns.safe && body.tail_expr.as_ref().is_none_or(|e| returns.proven(e))
    }
}

struct AccumulatorReturns<'a> {
    seed: LocalId,
    factories: &'a BTreeMap<DefId, ValueShareProof>,
    safe: bool,
}

impl AccumulatorReturns<'_> {
    fn proven(&self, expr: &HirExpr) -> bool {
        match &expr.kind {
            HirExprKind::Local(id) => *id == self.seed,
            HirExprKind::FuncRef { receiver: None, .. } => true,
            HirExprKind::Closure { captures, .. } => captures.is_empty(),
            HirExprKind::Call {
                target: CallTarget::Direct { def_id, .. },
                ..
            } => self.factories.get(def_id) == Some(&ValueShareProof::ProvenShareable),
            _ => false,
        }
    }
}

impl Visitor<'_> for AccumulatorReturns<'_> {
    fn statement(&mut self, stmt: &HirStmt) {
        if let HirStmtKind::Return(Some(expr)) = &stmt.kind {
            self.safe &= self.proven(expr);
        }
    }

    fn expression(&mut self, expr: &HirExpr) -> bool {
        !matches!(expr.kind, HirExprKind::Closure { .. })
    }
}

pub(crate) struct Contract<'a> {
    pub(crate) def: Option<DefId>,
    params: Option<&'a [ParamSummary]>,
    indices: Option<Vec<usize>>,
    fallback: Option<ParamSummary>,
    shares_seed: bool,
}

impl Contract<'_> {
    pub(crate) fn argument(&self, index: usize, ty: &Ty) -> Option<&ParamSummary> {
        if self.shares_seed && index == 0 {
            return self.fallback.as_ref();
        }
        let param = self
            .indices
            .as_ref()
            .and_then(|m| m.get(index))
            .copied()
            .unwrap_or(index);
        self.params
            .and_then(|params| params.get(param))
            .or_else(|| self.fallback.as_ref().filter(|_| needs_contract(ty, true)))
    }
}

struct Collector<'a> {
    ctx: &'a SemaContext,
    where_env: &'a WhereEnv,
    name: &'a str,
    targets: CallTargets,
    writes: usize,
}

impl Visitor<'_> for Collector<'_> {
    fn statement(&mut self, stmt: &HirStmt) {
        self.writes += usize::from(super::summaries::is_write(stmt));
        if let HirStmtKind::Let {
            pattern,
            init: Some(expr),
        } = &stmt.kind
            && let HirPatternKind::Binding(local) = pattern.kind
            && let Some(target) = self.targets.value(expr)
        {
            self.targets.aliases.insert(local, target);
        }
    }

    fn expression(&mut self, expr: &HirExpr) -> bool {
        if let HirExprKind::Closure {
            id, params, body, ..
        } = &expr.kind
            && self.targets.pending.contains(id)
        {
            // The enclosing summary describes captures. A separate summary
            // describes what a call to this literal can do with its arguments.
            // Resolve aliases and nested literals before computing that one.
            let before = self.writes;
            visit_block(body, self);
            let (effects, _) = Summary::for_params(
                self.ctx,
                self.where_env,
                self.name,
                Receives {
                    receiver: None,
                    params,
                },
                body,
                &self.targets,
                self.writes != before,
            );
            self.targets.literals.insert(*id, effects);
            self.targets.pending.remove(id);
            return false;
        }
        true
    }
}
