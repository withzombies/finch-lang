//! An assignment through brackets of a library type is a call of `updating`.
//!
//! | Written | Stands for |
//! | --- | --- |
//! | `x[k] = v` | `x = x.updating(k) { _ in v }` |
//! | `x[k] = change(x[k])` | `x = x.updating(k) { old in change(old) }` |
//! | `x[i].name = v` | `x = x.updating(at: i) { old in var o = old; o.name = v; return o }` |
//!
//! `updating` takes the old value out of the collection before it calls the
//! function, so nobody else holds a list that grows there. [`split`] decides
//! which steps go into the function. If the old value has to survive, or an
//! effect would move, the right side is evaluated as it stands and reads the
//! old value with `get`. That is always correct and copies what it changes.
//!
//! The rest of the compiler only sees ordinary calls and closures.

use std::collections::HashSet;

use finch_diagnostics::Span;

use super::FnChecker;
use crate::hir::{
    AssignOp, CallNames, CaptureMode, HirAssignTarget, HirBlock, HirClosureCapture, HirCondition,
    HirExpr, HirExprKind, HirParam, HirPattern, HirPatternKind, HirStmt, HirStmtKind,
};
use crate::ids::{ClosureId, LocalId};
use crate::language_forms::Form;
use crate::ty::Ty;
use crate::updates::Names;
use crate::visit::mutable::{Visitor, visit_block};

mod places;
mod split;

use places::{
    assign, binding, is_plain, local, read, replace_in_target, replace_reads, same_place,
    statement, store,
};
use split::Split;

impl FnChecker<'_> {
    /// Turn each subscript of a library type in a finished body into calls.
    pub(super) fn expand_subscripts(&mut self, run: impl FnOnce(&mut Expander<'_, '_>)) {
        // Nothing compiles a program with an error. Its expressions stay as
        // they were written, for the messages of the later checks.
        if std::mem::take(&mut self.has_library_subscripts) && !self.bag.has_errors() {
            run(&mut Expander(self));
        }
    }
}

/// What a function of the program can do inside of an update.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reach {
    /// It cannot reach the collection. Without that knowledge none runs there.
    Known,
    /// The finished module says that none reaches the collection.
    Quiet,
    /// It can do anything, so the right side is evaluated as it stands.
    Any,
}

pub(super) struct Expander<'c, 'a>(&'c mut FnChecker<'a>);

impl Visitor for Expander<'_, '_> {
    fn statement(&mut self, statement: &mut HirStmt) {
        if let HirStmtKind::Assign { target, .. } = &statement.kind
            && self.changes_library_type(target)
        {
            let kind = std::mem::replace(&mut statement.kind, HirStmtKind::Break);
            if let HirStmtKind::Assign { target, op, value } = kind {
                statement.kind = self.expand(target, op, value, statement.span);
            }
        }
    }

    fn expression(&mut self, expr: &mut HirExpr) -> bool {
        match &mut expr.kind {
            HirExprKind::Index { receiver, .. } if self.is_library(&receiver.ty) => {
                self.read_by_call(expr);
                true
            }
            HirExprKind::Closure { body, locals, .. } => {
                let start = self.0.locals.len();
                visit_block(body, self);
                locals.extend_from_slice(&self.0.locals[start..]);
                false
            }
            _ => true,
        }
    }
}

/// `place[index]` of a library type inside a longer target.
#[derive(Clone)]
struct LibraryStep {
    place: HirExpr,
    index: HirExpr,
    by_key: bool,
    /// The step as a program reads it.
    read: HirExpr,
}

impl Expander<'_, '_> {
    fn is_library(&self, ty: &Ty) -> bool {
        let ty = self.0.where_env.normalize(self.0.ctx, ty);
        !matches!(
            ty,
            Ty::Array(_) | Ty::Dict(..) | Ty::Opaque { .. } | Ty::Error
        )
    }

    fn changes_library_type(&self, target: &HirAssignTarget) -> bool {
        match target {
            HirAssignTarget::Tuple(parts) => parts.iter().any(|p| self.changes_library_type(p)),
            HirAssignTarget::Index { receiver, .. } if self.is_library(&receiver.ty) => true,
            HirAssignTarget::Index { receiver, .. } | HirAssignTarget::Field { receiver, .. } => {
                self.library_step(receiver).is_some()
            }
            HirAssignTarget::Local(_) | HirAssignTarget::Wildcard => false,
        }
    }

    /// The step closest to the variable on the way to a place.
    fn library_step(&self, place: &HirExpr) -> Option<LibraryStep> {
        let (receiver, step) = match &place.kind {
            HirExprKind::Index {
                receiver,
                index,
                is_dict,
            } => {
                let step = self.is_library(&receiver.ty).then(|| LibraryStep {
                    place: (**receiver).clone(),
                    index: (**index).clone(),
                    by_key: *is_dict,
                    read: place.clone(),
                });
                (receiver, step)
            }
            HirExprKind::FieldAccess {
                receiver,
                is_class_field: false,
                ..
            }
            | HirExprKind::TupleIndex { receiver, .. } => (receiver, None),
            // An object is changed where it is, whoever holds it.
            _ => return None,
        };
        self.library_step(receiver).or(step)
    }

    fn read_by_call(&mut self, expr: &mut HirExpr) {
        let HirExprKind::Index {
            receiver,
            index,
            is_dict,
        } = std::mem::replace(&mut expr.kind, HirExprKind::Error)
        else {
            return;
        };
        let form = if is_dict {
            Form::ReadKey
        } else {
            Form::ReadIndex
        };
        let ty = self.0.where_env.normalize(self.0.ctx, &receiver.ty);
        if let Some(method) = self.0.form_method(form, &ty) {
            expr.kind = HirExprKind::Call {
                callee: None,
                receiver: Some(receiver),
                target: method.target,
                args: vec![*index],
                names: CallNames::default(),
            };
        }
    }

    fn expand(
        &mut self,
        mut target: HirAssignTarget,
        op: AssignOp,
        mut value: HirExpr,
        span: Span,
    ) -> HirStmtKind {
        let mut out = Vec::new();
        self.fix_target(&mut target, &mut value, &mut out);
        if value.ty.is_never() {
            out.push(statement(HirStmtKind::Expr(value), span));
        } else if let HirAssignTarget::Tuple(parts) = target {
            let types = match &value.ty {
                Ty::Tuple(fields) => fields.iter().map(|field| field.ty.clone()).collect(),
                _ => Vec::new(),
            };
            let names: Vec<_> = types
                .into_iter()
                .map(|ty: Ty| binding(self.temporary("_value", ty.clone(), span), ty, span))
                .collect();
            let values = names.iter().filter_map(|name| match name.kind {
                HirPatternKind::Binding(id) => Some(local(id, name.ty.clone(), span)),
                _ => None,
            });
            let stores = parts.into_iter().zip(values);
            let stores: Vec<_> = stores
                .map(|(part, value)| assign(part, value, span))
                .collect();
            let pattern = HirPattern {
                kind: HirPatternKind::Tuple(names),
                ty: value.ty.clone(),
                span,
            };
            let init = Some(value);
            out.push(statement(HirStmtKind::Let { pattern, init }, span));
            out.extend(stores);
        } else {
            let place = read(&target, &value.ty, span);
            let value = match op.binary() {
                Some(op) => self
                    .0
                    .operation(op, place.clone(), value, place.ty.clone(), span),
                None => value,
            };
            if let Some(step) = self.library_step(&place) {
                out.extend(self.change(&step, &target, &value, span));
            }
        }
        let block = HirBlock {
            stmts: out,
            tail_expr: None,
            ty: Ty::Void,
            span,
        };
        HirStmtKind::Expr(HirExpr {
            kind: HirExprKind::Block(block),
            ty: Ty::Void,
            span,
        })
    }

    /// `place = place.updating(index) { old in ... }`
    ///
    /// In a field of an object, a function of the program in `value` could
    /// change the field itself. Only the finished module can tell, so there are
    /// two versions then, and it takes one.
    fn change(
        &mut self,
        step: &LibraryStep,
        target: &HirAssignTarget,
        value: &HirExpr,
        span: Span,
    ) -> Vec<HirStmt> {
        if let Some(sure) = self.update(step, target, value, Reach::Known, span) {
            return sure;
        }
        let quiet = self.update(step, target, value, Reach::Quiet, span);
        let general = self.update(step, target, value, Reach::Any, span);
        let (Some(quiet), Some(general)) = (quiet, general.clone()) else {
            return general.unwrap_or_default();
        };
        let block = |stmts| HirBlock {
            stmts,
            tail_expr: None,
            ty: Ty::Void,
            span,
        };
        let mut quiet = block(quiet);
        // Each closure of the program is there twice now.
        visit_block(&mut quiet, &mut |expr: &mut HirExpr| {
            if let HirExprKind::Closure { id, .. } = &mut expr.kind {
                *id = ClosureId::new(self.0.next_closure);
                self.0.next_closure += 1;
            }
            true
        });
        let asks = HirExpr {
            kind: HirExprKind::IsQuiet(span),
            ty: Ty::Bool,
            span,
        };
        let either = HirExprKind::If {
            conditions: vec![HirCondition::Expr(asks)],
            then_branch: quiet,
            else_branch: Some(Box::new(HirExpr {
                kind: HirExprKind::Block(block(general)),
                ty: Ty::Void,
                span,
            })),
        };
        let ty = Ty::Void;
        let either = HirExpr {
            kind: either,
            ty,
            span,
        };
        vec![statement(HirStmtKind::Expr(either), span)]
    }

    /// The update, if what runs inside of it is as `reach` tells.
    fn update(
        &mut self,
        step: &LibraryStep,
        target: &HirAssignTarget,
        value: &HirExpr,
        reach: Reach,
        span: Span,
    ) -> Option<Vec<HirStmt>> {
        let mut out = Vec::new();
        let form = if step.by_key {
            Form::ChangeKey
        } else {
            Form::ChangeIndex
        };
        let owner = self.0.where_env.normalize(self.0.ctx, &step.place.ty);
        let method = self.0.form_method(form, &owner)?;
        let Some(Ty::Fn { params, ret, .. }) = method.params.get(1).cloned() else {
            return None;
        };
        let old_ty = params.into_iter().next()?;
        let start = self.0.locals.len();
        let old = self.temporary("_old", old_ty.clone(), step.read.span);
        self.0.locals[old.index()].is_param = true;
        let mut old_value = local(old, old_ty.clone(), step.read.span);
        // The target itself, or a part of the item there.
        let is_whole = matches!(target, HirAssignTarget::Index { receiver, .. } if same_place(receiver, &step.place));
        let mut body = Vec::new();
        if !is_whole {
            let changed = self.temporary("_item", old_ty.clone(), step.read.span);
            self.0.locals[changed.index()].is_var = true;
            body.push(statement(
                HirStmtKind::Var {
                    pattern: binding(changed, old_ty.clone(), span),
                    init: Some(old_value),
                },
                span,
            ));
            old_value = local(changed, old_ty.clone(), step.read.span);
        }
        let own: Vec<_> = self.0.locals[start..].to_vec();

        let changed = match reach {
            Reach::Any => self.keep(value.clone(), &mut out),
            _ => {
                let (before, changed) = Split::run(self, step, &old_value, value, reach)?;
                out.extend(before);
                changed
            }
        };
        let tail = if is_whole {
            changed
        } else {
            let mut target = target.clone();
            replace_in_target(&mut target, &step.read, &old_value);
            body.push(assign(target, changed, span));
            old_value
        };
        let closure = self.closure(own, old, body, tail, (*ret).clone(), span);
        let call = HirExpr {
            kind: HirExprKind::Call {
                callee: None,
                receiver: Some(Box::new(step.place.clone())),
                target: method.target,
                args: vec![step.index.clone(), closure],
                names: CallNames::default(),
            },
            ty: method.ret,
            span,
        };
        out.extend(store(step.place.clone(), call, span));
        Some(out)
    }

    fn closure(
        &mut self,
        mut locals: Vec<crate::hir::HirLocal>,
        old: LocalId,
        stmts: Vec<HirStmt>,
        tail: HirExpr,
        ret_ty: Ty,
        span: Span,
    ) -> HirExpr {
        let old_ty = self.0.locals[old.index()].ty.clone();
        let body = HirBlock {
            stmts,
            tail_expr: Some(Box::new(tail)),
            ty: ret_ty.clone(),
            span,
        };
        let block = HirExpr {
            kind: HirExprKind::Block(body),
            ty: ret_ty.clone(),
            span,
        };
        let names = Names::of(&block);
        let known: HashSet<_> = locals.iter().map(|local| local.id).collect();
        for &id in names.declared.iter().filter(|id| !known.contains(id)) {
            locals.push(self.0.locals[id.index()].clone());
        }
        let outside = |id: &&LocalId| !known.contains(id) && !names.declared.contains(id);
        let captures = names.used.iter().filter(outside);
        let captures = captures.map(|&id| {
            let info = &self.0.locals[id.index()];
            HirClosureCapture {
                local: id,
                name: info.name.clone(),
                ty: info.ty.clone(),
                mode: CaptureMode::ByValueSnapshot,
                is_mutated: false,
                is_consumed: false,
                transfer_aliases: None,
                span,
            }
        });
        let captures = captures.collect();
        let id = ClosureId::new(self.0.next_closure);
        self.0.next_closure += 1;
        let HirExprKind::Block(body) = block.kind else {
            return HirExpr::error(span);
        };
        HirExpr {
            kind: HirExprKind::Closure {
                id,
                params: vec![HirParam {
                    local_id: old,
                    ext_label: None,
                    int_name: self.0.locals[old.index()].name.clone(),
                    ty: old_ty.clone(),
                    is_sending: false,
                    move_origin: None,
                    is_variadic: false,
                    has_default: false,
                    default_const: None,
                    span,
                }],
                ret_ty: ret_ty.clone(),
                locals,
                captures,
                body,
                escapes: false,
                crosses_task: false,
                forced_par_joins: Vec::new(),
            },
            ty: Ty::func(vec![old_ty], ret_ty),
            span,
        }
    }

    fn temporary(&mut self, name: &str, ty: Ty, span: Span) -> LocalId {
        let id = self.0.add_local(name, ty, span);
        self.0.locals[id.index()].is_temporary = true;
        id
    }

    /// Evaluate a value now and use the result by name.
    fn keep(&mut self, value: HirExpr, out: &mut Vec<HirStmt>) -> HirExpr {
        let (ty, span) = (value.ty.clone(), value.span);
        let id = self.temporary("_value", ty.clone(), span);
        let pattern = binding(id, ty.clone(), span);
        let init = Some(value);
        out.push(statement(HirStmtKind::Let { pattern, init }, span));
        local(id, ty, span)
    }

    /// The target is read and then written. Evaluate what can differ between
    /// the two only once: an object on the way, and each key and index.
    fn fix_target(
        &mut self,
        target: &mut HirAssignTarget,
        value: &mut HirExpr,
        out: &mut Vec<HirStmt>,
    ) {
        match target {
            HirAssignTarget::Tuple(parts) => {
                for part in parts {
                    self.fix_target(part, value, out);
                }
            }
            HirAssignTarget::Field {
                receiver,
                is_class_field,
                ..
            } => self.fix_place(receiver, *is_class_field, value, out),
            HirAssignTarget::Index {
                receiver, index, ..
            } => {
                self.fix_place(receiver, false, value, out);
                self.fix(index, value, out);
            }
            HirAssignTarget::Local(_) | HirAssignTarget::Wildcard => {}
        }
    }

    fn fix_place(
        &mut self,
        place: &mut HirExpr,
        is_object: bool,
        value: &mut HirExpr,
        out: &mut Vec<HirStmt>,
    ) {
        if is_object {
            self.fix(place, value, out);
            return;
        }
        match &mut place.kind {
            HirExprKind::Local(_) => {}
            HirExprKind::FieldAccess {
                receiver,
                is_class_field,
                ..
            } => self.fix_place(receiver, *is_class_field, value, out),
            HirExprKind::TupleIndex { receiver, .. } => {
                self.fix_place(receiver, false, value, out);
            }
            HirExprKind::Index {
                receiver, index, ..
            } => {
                self.fix_place(receiver, false, value, out);
                self.fix(index, value, out);
            }
            _ => self.fix(place, value, out),
        }
    }

    fn fix(&mut self, expr: &mut HirExpr, value: &mut HirExpr, out: &mut Vec<HirStmt>) {
        let assigns = crate::updates::assigns_locals(value);
        if self.is_settled(expr) && !assigns {
            return;
        }
        let place = expr.clone();
        *expr = self.keep(place.clone(), out);
        // `x[i % 2] = change(x[i % 2])` names one place.
        if !assigns && self.repeats(&place) {
            replace_reads(value, &place, expr);
        }
    }

    /// Whether this gives the same value until a statement of this function
    /// assigns one of its variables. It runs no code of the program.
    fn repeats(&self, expr: &HirExpr) -> bool {
        match &expr.kind {
            HirExprKind::Binary { lhs, rhs, .. } => {
                is_plain(&lhs.ty) && self.repeats(lhs) && self.repeats(rhs)
            }
            HirExprKind::Unary { operand, .. } => is_plain(&operand.ty) && self.repeats(operand),
            HirExprKind::Index {
                receiver, index, ..
            } => {
                !self.is_library(&receiver.ty)
                    && is_plain(&index.ty)
                    && self.repeats(receiver)
                    && self.repeats(index)
            }
            HirExprKind::InterpolatedString(parts) => parts
                .iter()
                .flat_map(|part| part.expressions())
                .all(|field| is_plain(&field.ty) && self.repeats(field)),
            _ => self.is_settled(expr),
        }
    }

    /// Whether reading this runs no code and gives the same value until
    /// a statement of this function assigns one of its variables.
    fn is_settled(&self, expr: &HirExpr) -> bool {
        match &expr.kind {
            HirExprKind::IntLit { .. }
            | HirExprKind::FloatLit(_)
            | HirExprKind::BoolLit(_)
            | HirExprKind::StringLit(_)
            | HirExprKind::NilLit
            | HirExprKind::Constant(_)
            | HirExprKind::ModuleLet(_)
            | HirExprKind::EnumUnit { .. } => true,
            HirExprKind::Local(id) => {
                !self.0.written_in_closures.contains(id) && !self.0.locals[id.index()].is_par_let
            }
            HirExprKind::FieldAccess {
                receiver,
                is_class_field: false,
                ..
            }
            | HirExprKind::TupleIndex { receiver, .. } => self.is_settled(receiver),
            _ => false,
        }
    }
}
