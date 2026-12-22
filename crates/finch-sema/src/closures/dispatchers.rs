//! `let run = shareJob` hides what `shareJob` does with its argument. A
//! direct call proves that argument shareable. A call through a stored or
//! forwarded function value may have no proof: a generic body can take the
//! argument from `self`, a class, a tuple or another call, and its caller
//! sees only the type. A function that uses another task therefore becomes
//! an ordinary function value only where every later call is checked. All
//! routes to an unknown function are then safe without following the value.

use std::collections::{HashMap, HashSet};

use super::{
    callback_def,
    calls::{CallTargets, has_elements, is_item_of},
    trait_methods::{open_types, promise},
};
use crate::assoc::WhereEnv;
use crate::collect::SemaContext;
use crate::hir::{
    CallTarget, FuncKind, HirAssignTarget, HirBlock, HirExpr, HirExprKind, HirFunction, HirParam,
    HirPatternKind, HirStmt, HirStmtKind,
};
use crate::ids::{LocalId, WellKnown};
use crate::traits::is_ty_send;
use crate::ty::Ty;
use crate::visit::{Visitor, visit_block};
use finch_diagnostics::{Diagnostic, DiagnosticBag};

/// What a call supplies to a body. Callers do not prove `receiver` shareable.
#[derive(Clone, Copy)]
pub(super) struct Receives<'a> {
    pub(super) receiver: Option<LocalId>,
    pub(super) params: &'a [HirParam],
}

/// A type whose closures only the caller of a generic function can see.
pub(super) fn is_open(ty: &Ty) -> bool {
    let mut open = Vec::new();
    open_types(ty, &mut open);
    !open.is_empty()
}

/// Whether checking an argument of type `source` also checks a `part` taken
/// from it. A concrete part was already checked in the body that uses it.
pub(super) fn shows(ctx: &SemaContext, source: &Ty, part: &Ty) -> bool {
    fn carries(ctx: &SemaContext, source: &Ty, part: &Ty) -> bool {
        source == part
            || is_item_of(ctx, source, part)
            || match source {
                Ty::Struct { .. } => true,
                Ty::Array(item) | Ty::Set(item) | Ty::Optional(item) => carries(ctx, item, part),
                Ty::Dict(a, b) | Ty::Result { ok: a, err: b } => {
                    carries(ctx, a, part) || carries(ctx, b, part)
                }
                _ => false,
            }
    }
    let mut open = Vec::new();
    open_types(part, &mut open);
    open.is_empty() || open.into_iter().any(|part| carries(ctx, source, part))
}

fn is_intrinsic(target: &CallTarget) -> bool {
    callback_def(target).is_some_and(|def| WellKnown::from_def_id(def).is_some())
}

pub(super) fn feeds_elements(target: &CallTarget, receiver: Option<&HirExpr>) -> bool {
    is_intrinsic(target) && receiver.is_some_and(|r| has_elements(&r.ty))
}

/// The call of an intrinsic checks the elements of a built-in collection.
/// It cannot see what another receiver holds.
pub(super) fn checks_callbacks(target: &CallTarget, receiver: Option<&HirExpr>) -> bool {
    !is_intrinsic(target) || receiver.is_none_or(|r| has_elements(&r.ty))
}

pub(super) fn check(
    ctx: &SemaContext,
    env: &WhereEnv,
    calls: &CallTargets,
    body: &HirBlock,
    bag: &mut DiagnosticBag,
) {
    let mut values = Values {
        ctx,
        env,
        calls,
        written: HashMap::new(),
        checked: HashSet::new(),
        bag,
    };
    values.follow_writes(body);
    visit_block(body, &mut values);
}

struct Values<'a> {
    ctx: &'a SemaContext,
    env: &'a WhereEnv,
    calls: &'a CallTargets,
    /// Locals that may hold a function which uses another task, with the
    /// type that its callers must prove shareable.
    written: HashMap<LocalId, Ty>,
    /// Function values whose later calls all have their arguments checked.
    /// A parent is visited before its children.
    checked: HashSet<*const HirExpr>,
    bag: &'a mut DiagnosticBag,
}

/// A direct call through a local still checks its arguments. Every other use
/// of the local is inspected like the function that it may hold.
fn local_write(stmt: &HirStmt) -> Option<(LocalId, &HirExpr)> {
    match &stmt.kind {
        HirStmtKind::Let {
            pattern,
            init: Some(value),
        }
        | HirStmtKind::Var {
            pattern,
            init: Some(value),
        } => match pattern.kind {
            HirPatternKind::Binding(id) => Some((id, value)),
            _ => None,
        },
        HirStmtKind::Assign {
            target: HirAssignTarget::Local(id),
            value,
            ..
        } => Some((*id, value)),
        _ => None,
    }
}

/// The values that a branch can select, without anything they contain.
pub(super) fn selected<'a>(value: &'a HirExpr, out: &mut Vec<&'a HirExpr>) {
    match &value.kind {
        HirExprKind::ConvertFunction(inner) => selected(inner, out),
        HirExprKind::Block(block) => {
            if let Some(tail) = &block.tail_expr {
                selected(tail, out);
            }
        }
        HirExprKind::If {
            then_branch,
            else_branch,
            ..
        } => {
            if let Some(tail) = &then_branch.tail_expr {
                selected(tail, out);
            }
            if let Some(other) = else_branch {
                selected(other, out);
            }
        }
        HirExprKind::Match { arms, .. } => {
            for arm in arms {
                selected(&arm.body, out);
            }
        }
        _ => out.push(value),
    }
}

#[derive(Default)]
struct Writes<'a> {
    locals: Vec<(LocalId, Vec<&'a HirExpr>)>,
    /// The function parameters of closures written here.
    params: HashSet<LocalId>,
}

impl<'a> Visitor<'a> for Writes<'a> {
    fn statement(&mut self, stmt: &'a HirStmt) {
        if let Some((id, value)) = local_write(stmt)
            && matches!(value.ty, Ty::Fn { .. })
        {
            let mut values = Vec::new();
            selected(value, &mut values);
            self.locals.push((id, values));
        }
    }

    fn expression(&mut self, expr: &'a HirExpr) -> bool {
        if let HirExprKind::Closure { params, .. } = &expr.kind {
            self.params.extend(
                params
                    .iter()
                    .filter(|p| matches!(p.ty, Ty::Fn { .. }))
                    .map(|p| p.local_id),
            );
        }
        true
    }
}

/// The locals whose function a caller may have accepted because this body
/// proves each argument. A function read from a field, a collection, a call
/// or a trait method's parameter was already refused if it shares its
/// argument, so calling one of those needs no proof.
pub(super) fn held_locals(func: &HirFunction, body: &HirBlock) -> HashSet<LocalId> {
    let mut writes = Writes::default();
    visit_block(body, &mut writes);
    let mut held = writes.params;
    if !is_trait_method(func) {
        held.extend(
            func.params
                .iter()
                .filter(|p| matches!(p.ty, Ty::Fn { .. }))
                .map(|p| p.local_id),
        );
    }
    loop {
        let before = held.len();
        for (local, values) in &writes.locals {
            if values.iter().any(|value| may_share(&held, value)) {
                held.insert(*local);
            }
        }
        if held.len() == before {
            return held;
        }
    }
}

pub(super) fn may_share(held: &HashSet<LocalId>, function: &HirExpr) -> bool {
    match &function.kind {
        HirExprKind::FuncRef { .. } | HirExprKind::Closure { .. } => true,
        HirExprKind::Local(id) => held.contains(id),
        _ => false,
    }
}

/// Callers through the trait cannot see what an implementation does.
pub(super) fn is_trait_method(func: &HirFunction) -> bool {
    matches!(
        func.kind,
        FuncKind::TraitRequirement | FuncKind::TraitDefault | FuncKind::TraitImplMethod
    )
}

impl Visitor<'_> for Values<'_> {
    fn statement(&mut self, stmt: &HirStmt) {
        if let Some((_, value)) = local_write(stmt) {
            self.admit(value);
        }
    }

    fn expression(&mut self, expr: &HirExpr) -> bool {
        match &expr.kind {
            HirExprKind::Call {
                callee,
                receiver,
                target,
                args,
            } => {
                let callee = callee.as_deref();
                if let Some(callee) = callee {
                    self.admit(callee);
                }
                let contract = self.calls.resolve(self.ctx, target, callee, args);
                if checks_callbacks(target, receiver.as_deref()) {
                    for (index, arg) in args.iter().enumerate() {
                        if contract
                            .argument(index, &arg.ty)
                            .is_some_and(|s| !s.called_unchecked)
                        {
                            self.admit(arg);
                        }
                    }
                }
            }
            HirExprKind::FuncRef { .. } | HirExprKind::Closure { .. } | HirExprKind::Local(_)
                if !self.checked.contains(&std::ptr::from_ref(expr)) =>
            {
                self.refuse(expr);
            }
            _ => {}
        }
        true
    }
}

impl Values<'_> {
    fn admit(&mut self, value: &HirExpr) {
        let mut values = Vec::new();
        selected(value, &mut values);
        self.checked
            .extend(values.into_iter().map(std::ptr::from_ref));
    }

    /// A loop can use a local before the statement that writes it.
    fn follow_writes(&mut self, body: &HirBlock) {
        let mut writes = Writes::default();
        visit_block(body, &mut writes);
        loop {
            let before = self.written.len();
            for (local, values) in &writes.locals {
                if !self.written.contains_key(local)
                    && let Some(ty) = values.iter().find_map(|v| self.needs_proof(v))
                {
                    self.written.insert(*local, ty);
                }
            }
            if self.written.len() == before {
                return;
            }
        }
    }

    /// The parameter that this function shares although its type permits a
    /// value which only one task can use.
    fn needs_proof(&self, value: &HirExpr) -> Option<Ty> {
        if let HirExprKind::Local(id) = value.kind
            && let Some(ty) = self.written.get(&id)
        {
            return Some(ty.clone());
        }
        let Ty::Fn { params, .. } = &value.ty else {
            return None;
        };
        let effects = self.calls.effects(self.ctx, value)?;
        params
            .iter()
            .zip(effects)
            .find(|(ty, s)| s.reaches_task && !is_ty_send(self.ctx, ty, self.env))
            .map(|(ty, _)| ty.clone())
    }

    fn refuse(&mut self, value: &HirExpr) {
        let Some(ty) = &self.needs_proof(value) else {
            return;
        };
        self.bag.emit(
            Diagnostic::error("cannot hide that a function shares its argument with another task")
                .with_code("E0421")
                .with_primary_label(
                    value.span,
                    format!(
                        "a later call may pass a `{}` that only one task can use",
                        self.ctx.display_ty(ty)
                    ),
                )
                .with_help(format!(
                    "call the function directly, or make its parameter sendable: {}",
                    promise(self.ctx, ty, "that function")
                )),
        );
    }
}
