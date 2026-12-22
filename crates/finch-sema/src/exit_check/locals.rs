//! Recover the owners hidden in a local callback or trait value if every
//! write is visible here. An array must meet the stronger condition that
//! no element can run a hook, since the number of elements is unbounded.

use std::collections::{HashMap, HashSet};

use crate::assoc::WhereEnv;
use crate::closures::assigned_local;
use crate::collect::SemaContext;
use crate::hir::{
    CallTarget, HirAssignTarget, HirExpr, HirExprKind, HirFunction, HirPatternKind, HirStmt,
    HirStmtKind,
};
use crate::ids::LocalId;
use crate::isolation::{has_unbounded_drop, ty_has_drop};
use crate::ty::Ty;
use crate::visit;

pub(super) fn hides_owners(ty: &Ty) -> bool {
    ty.find_component(|t| matches!(t, Ty::Fn { .. } | Ty::Existential { .. }))
        .is_some()
}

pub(super) fn bounded_locals(
    ctx: &SemaContext,
    env: &WhereEnv,
    owner: &HirFunction,
) -> HashSet<LocalId> {
    let mut proof = BoundedLocals {
        ctx,
        env,
        locals: HashSet::new(),
        aliases: HashMap::new(),
    };
    if let Some(body) = &owner.body {
        // Include all branches and nested closures that could write a captured var.
        visit::visit_block(body, &mut proof);
    }
    proof.locals
}

struct BoundedLocals<'a> {
    ctx: &'a SemaContext,
    env: &'a WhereEnv,
    locals: HashSet<LocalId>,
    // Only immutable bindings can supply evidence to another initializer.
    aliases: HashMap<LocalId, Cleanup>,
}

/// Fixed fields take the worst bound of their components. Repeating
/// even one hook per array element loses that bound.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Cleanup {
    NoHooks,
    Bounded,
    Unknown,
}

impl BoundedLocals<'_> {
    fn stored(&self, ty: &Ty) -> Cleanup {
        if !ty_has_drop(self.ctx, self.env, ty) {
            Cleanup::NoHooks
        } else if !has_unbounded_drop(self.ctx, self.env, ty) {
            Cleanup::Bounded
        } else {
            Cleanup::Unknown
        }
    }

    fn binding(&self, id: LocalId, ty: &Ty) -> Cleanup {
        self.aliases
            .get(&id)
            .copied()
            .unwrap_or_else(|| self.stored(ty))
    }

    fn value(&self, expr: &HirExpr) -> Cleanup {
        match &expr.kind {
            HirExprKind::Local(id) => self.binding(*id, &expr.ty),
            HirExprKind::NilLit | HirExprKind::EnumUnit { .. } => Cleanup::NoHooks,
            HirExprKind::Call {
                target: CallTarget::EnumVariant { .. },
                args,
                ..
            }
            | HirExprKind::Tuple(args) => args
                .iter()
                .map(|arg| self.value(arg))
                .max()
                .unwrap_or(Cleanup::NoHooks),
            HirExprKind::ArrayLit(items) => {
                if items
                    .iter()
                    .all(|item| self.value(item) == Cleanup::NoHooks)
                {
                    Cleanup::NoHooks
                } else {
                    Cleanup::Unknown
                }
            }
            HirExprKind::FuncRef { receiver, .. } => receiver
                .as_ref()
                .map_or(Cleanup::NoHooks, |r| self.value(r)),
            HirExprKind::Closure { captures, .. } => captures
                .iter()
                .map(|c| self.binding(c.local, &c.ty))
                .max()
                .unwrap_or(Cleanup::NoHooks),
            HirExprKind::ConvertFunction(inner) | HirExprKind::BoxExistential { inner, .. } => {
                self.value(inner)
            }
            _ => self.stored(&expr.ty),
        }
    }

    fn invalidate(&mut self, target: &HirAssignTarget) {
        match target {
            HirAssignTarget::Local(id) => {
                self.locals.remove(id);
            }
            HirAssignTarget::Field { receiver, .. } | HirAssignTarget::Index { receiver, .. } => {
                if let Some(id) = assigned_local(receiver) {
                    self.locals.remove(&id);
                }
            }
            HirAssignTarget::Tuple(parts) => {
                for part in parts {
                    self.invalidate(part);
                }
            }
            HirAssignTarget::Wildcard => {}
        }
    }
}

impl visit::Visitor<'_> for BoundedLocals<'_> {
    fn statement(&mut self, statement: &HirStmt) {
        match &statement.kind {
            HirStmtKind::Let {
                pattern,
                init: Some(value),
            }
            | HirStmtKind::Var {
                pattern,
                init: Some(value),
            } => {
                let HirPatternKind::Binding(id) = pattern.kind else {
                    return;
                };
                if !hides_owners(&pattern.ty) {
                    return;
                }
                let cleanup = self.value(value);
                if matches!(statement.kind, HirStmtKind::Let { .. }) {
                    self.aliases.insert(id, cleanup);
                } else if cleanup != Cleanup::Unknown {
                    self.locals.insert(id);
                }
            }
            HirStmtKind::Assign { target, value, .. } => {
                if let HirAssignTarget::Local(id) = target
                    && self.locals.contains(id)
                    && self.value(value) != Cleanup::Unknown
                {
                    return;
                }
                self.invalidate(target);
            }
            _ => {}
        }
    }
}
