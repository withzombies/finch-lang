//! Split `x[k] = change(x[k], more())` into what is evaluated before the
//! update and what the function of the update does with the old value.
//!
//! The program must see the same order of effects as in an ordinary
//! evaluation. So an operand moves in front of the update only if no step that
//! can be observed has used the old value before. Later operands go into the
//! function. That is not possible if they can leave the statement, or read the
//! collection, which has given the value away by then.

use super::places::{is_native, is_plain, replace_reads, same_place};
use super::{Expander, LibraryStep, Reach};
use crate::collect::SemaContext;
use crate::hir::{
    BinaryOp, FuncKind, HirBlock, HirExpr, HirExprKind, HirStmt, HirStmtKind, UnaryOp,
};
use crate::ids::LocalId;
use crate::infer::subscripts::KeyRead;
use crate::ty::Ty;
use crate::updates::{Names, assigns_locals};
use crate::visit::mutable::visit_expr as visit_expr_mut;
use crate::visit::{Visitor, visit_expr};

pub(super) struct Split<'s, 'c, 'a> {
    expander: &'s mut Expander<'c, 'a>,
    read: &'s HirExpr,
    old: &'s HirExpr,
    /// The variable that holds the collection.
    root: Option<LocalId>,
    /// Only statements of this function can change the collection. Otherwise
    /// any call of the program could.
    is_private: bool,
    reach: Reach,
    before: Vec<HirStmt>,
    /// The old value was read.
    has_read: bool,
    /// Something happened after that which the program can observe.
    has_stepped: bool,
}

impl<'s, 'c, 'a> Split<'s, 'c, 'a> {
    /// The statements before the update and the result of its function.
    /// `None` if the right side does not read the old value, or has to be
    /// evaluated as it stands.
    pub(super) fn run(
        expander: &'s mut Expander<'c, 'a>,
        step: &'s LibraryStep,
        old: &'s HirExpr,
        value: &HirExpr,
        reach: Reach,
    ) -> Option<(Vec<HirStmt>, HirExpr)> {
        let mut value = value.clone();
        expander.name_reads(step, &mut value);
        if !contains(&value, &step.read) || assigns_locals(&value) {
            return None;
        }
        let (root, in_object) = root(&step.place);
        let is_private =
            !in_object && root.is_some_and(|id| !expander.0.written_in_closures.contains(&id));
        let mut split = Split {
            expander,
            read: &step.read,
            old,
            root,
            is_private,
            reach,
            before: Vec::new(),
            has_read: false,
            has_stepped: false,
        };
        let value = split.part(value)?;
        Some((split.before, value))
    }

    fn part(&mut self, mut expr: HirExpr) -> Option<HirExpr> {
        if same_place(&expr, self.read) {
            self.has_read = true;
            return Some(HirExpr {
                span: expr.span,
                ..self.old.clone()
            });
        }
        if !contains(&expr, self.read) {
            return self.operand(expr);
        }
        match &mut expr.kind {
            HirExprKind::Binary { op, lhs, rhs } => {
                self.inside(lhs)?;
                // The right side is not always evaluated.
                if matches!(op, BinaryOp::Coalesce | BinaryOp::And | BinaryOp::Or) {
                    let span = rhs.span;
                    let more = std::mem::replace(&mut **rhs, HirExpr::error(span));
                    **rhs = self.in_place(more)?;
                    return Some(expr);
                }
                self.inside(rhs)?;
                let is_text = *op == BinaryOp::Add && lhs.ty == Ty::String;
                if !is_text {
                    self.steps(lhs.ty.nominal_def().is_some() || !is_plain(&lhs.ty))?;
                }
            }
            HirExprKind::Unary { op, operand } => {
                self.inside(operand)?;
                if *op != UnaryOp::Not {
                    self.steps(!is_plain(&operand.ty))?;
                }
            }
            HirExprKind::Call {
                callee,
                receiver,
                target,
                args,
                ..
            } => {
                for part in callee.iter_mut().chain(receiver) {
                    self.inside(part)?;
                }
                for part in &mut *args {
                    self.inside(part)?;
                }
                if !is_native(self.expander.0.ctx, target, args) {
                    self.steps(true)?;
                }
            }
            HirExprKind::Tuple(parts) | HirExprKind::ArrayLit(parts) => {
                for part in parts {
                    self.inside(part)?;
                }
            }
            HirExprKind::TupleIndex { receiver, .. }
            | HirExprKind::BoxExistential {
                inner: receiver, ..
            }
            | HirExprKind::ConvertFunction(receiver) => self.inside(receiver)?,
            HirExprKind::FieldAccess {
                receiver,
                is_class_field,
                ..
            } => {
                self.inside(receiver)?;
                self.has_stepped |= *is_class_field;
            }
            HirExprKind::ForceUnwrap(inner) => {
                self.inside(inner)?;
                self.steps(false)?;
            }
            HirExprKind::ComputedPropAccess { receiver, .. } => {
                self.inside(receiver)?;
                self.steps(true)?;
            }
            HirExprKind::InterpolatedString(parts) => {
                for part in parts.iter_mut().flat_map(|part| part.expressions_mut()) {
                    self.inside(part)?;
                }
                self.steps(true)?;
            }
            _ => return self.in_place(expr),
        }
        Some(expr)
    }

    fn inside(&mut self, expr: &mut HirExpr) -> Option<()> {
        let part = std::mem::replace(expr, HirExpr::error(expr.span));
        *expr = self.part(part)?;
        Some(())
    }

    /// The old value was used in a way that the program can observe.
    fn steps(&mut self, runs_program: bool) -> Option<()> {
        self.has_stepped = true;
        (self.can_run() || !runs_program).then_some(())
    }

    /// Whether a function of the program can run inside of the update.
    fn can_run(&self) -> bool {
        self.is_private || self.reach == Reach::Quiet
    }

    /// An operand that does not read the old value.
    fn operand(&mut self, expr: HirExpr) -> Option<HirExpr> {
        if let HirExprKind::Closure { captures, .. } = &expr.kind {
            let fixed = |id: LocalId| !self.expander.0.locals[id.index()].is_var;
            return captures.iter().all(|c| fixed(c.local)).then_some(expr);
        }
        if self.expander.is_settled(&expr) {
            return Some(if self.is_fixed(&expr) {
                expr
            } else {
                self.before(expr)
            });
        }
        if self.has_stepped {
            return self.in_place(expr);
        }
        if !self.is_private && self.has_read && runs_program(self.expander.0.ctx, &expr) {
            // It could change the collection, and then the old value is not
            // the one that was read before.
            return self.in_place(expr);
        }
        (!expr.ty.is_never()).then(|| self.before(expr))
    }

    fn before(&mut self, expr: HirExpr) -> HirExpr {
        self.expander.keep(expr, &mut self.before)
    }

    /// Whether a closure can read this itself. It would share a variable that
    /// changes, so it gets the value instead.
    fn is_fixed(&self, expr: &HirExpr) -> bool {
        let locals = &self.expander.0.locals;
        let names = Names::of(expr);
        names.used.iter().all(|id| !locals[id.index()].is_var)
    }

    /// Leave an expression where it is, in the function of the update.
    fn in_place(&mut self, mut expr: HirExpr) -> Option<HirExpr> {
        if leaves(&expr) || (!self.can_run() && runs_program(self.expander.0.ctx, &expr)) {
            return None;
        }
        // Nothing tells that the update calls its function only once.
        if any(&expr, |part| matches!(part.kind, HirExprKind::Move { .. })) {
            return None;
        }
        self.has_stepped |= !self.expander.is_settled(&expr);
        self.has_read |= contains(&expr, self.read);
        replace_reads(&mut expr, self.read, self.old);
        if contains(&expr, self.read) {
            return None;
        }
        let names = Names::of(&expr);
        let own = Names::of(self.old).used;
        for id in names.used {
            let info = &self.expander.0.locals[id.index()];
            if names.declared.contains(&id) || own.contains(&id) {
                continue;
            }
            // A closure cannot hold a local `Mutex`, nor an object that its
            // initializer has not finished.
            let is_unfinished = info.is_self && self.expander.0.func_kind == FuncKind::Init;
            if info.ty.is_noncopyable() || is_unfinished {
                return None;
            }
            if !(info.is_var || info.is_par_let) {
                continue;
            }
            // Its value here is the one there, unless a call can change it.
            // The collection itself must not get a second owner.
            let place = HirExpr {
                kind: HirExprKind::Local(id),
                ty: info.ty.clone(),
                span: expr.span,
            };
            if Some(id) == self.root || !self.expander.is_settled(&place) || captured(&expr, id) {
                return None;
            }
            let value = self.before(place.clone());
            replace_reads(&mut expr, &place, &value);
        }
        Some(expr)
    }
}

impl Expander<'_, '_> {
    /// `x.get(k)` reads `x[k]`, and `x.get(k, default: d)` reads `x[k] ?? d`.
    /// The second only where the type keeps the body of the trait.
    fn name_reads(&mut self, step: &LibraryStep, value: &mut HirExpr) {
        if !step.by_key {
            return;
        }
        visit_expr_mut(value, &mut |expr: &mut HirExpr| {
            let HirExprKind::Call {
                receiver: Some(receiver),
                target,
                args,
                ..
            } = &mut expr.kind
            else {
                return !matches!(expr.kind, HirExprKind::Closure { .. });
            };
            let is_read = args.first().is_some_and(|key| same_place(key, &step.index))
                && same_place(receiver, &step.place);
            let given = is_read.then(|| self.0.reads_a_key(target)).flatten();
            let read = || HirExpr {
                span: expr.span,
                ..step.read.clone()
            };
            match (given, args.pop()) {
                (Some(KeyRead::Optional), _) => *expr = read(),
                (Some(KeyRead::OrDefault), Some(default)) => {
                    *expr = self.or_default(read(), default, expr.ty.clone());
                }
                (_, last) => args.extend(last),
            }
            true
        });
    }

    /// `{ let default = d; x[k] ?? default }`: a call evaluates `d` always.
    fn or_default(&mut self, read: HirExpr, default: HirExpr, ty: Ty) -> HirExpr {
        let span = read.span;
        let mut stmts = Vec::new();
        let default = if self.is_settled(&default)
            || matches!(&default.kind, HirExprKind::ArrayLit(items) if items.is_empty())
        {
            default
        } else {
            self.keep(default, &mut stmts)
        };
        let value = HirExpr {
            kind: HirExprKind::Binary {
                op: BinaryOp::Coalesce,
                lhs: Box::new(read),
                rhs: Box::new(default),
            },
            ty: ty.clone(),
            span,
        };
        if stmts.is_empty() {
            return value;
        }
        let tail_expr = Some(Box::new(value));
        let block = HirBlock {
            stmts,
            tail_expr,
            ty: ty.clone(),
            span,
        };
        HirExpr {
            kind: HirExprKind::Block(block),
            ty,
            span,
        }
    }
}

/// The variable behind a place, and whether an object lies between them.
fn root(place: &HirExpr) -> (Option<LocalId>, bool) {
    match &place.kind {
        HirExprKind::Local(id) => (Some(*id), false),
        HirExprKind::FieldAccess {
            receiver,
            is_class_field,
            ..
        } => {
            let (id, in_object) = root(receiver);
            (id, in_object || *is_class_field)
        }
        HirExprKind::TupleIndex { receiver, .. } | HirExprKind::Index { receiver, .. } => {
            root(receiver)
        }
        _ => (None, true),
    }
}

fn contains(expr: &HirExpr, place: &HirExpr) -> bool {
    any(expr, |part| same_place(part, place))
}

fn any(expr: &HirExpr, test: impl Fn(&HirExpr) -> bool) -> bool {
    let mut found = false;
    visit_expr(expr, &mut |part: &HirExpr| {
        found |= test(part);
        !found
    });
    found
}

/// A closure inside has the variable already.
fn captured(expr: &HirExpr, id: LocalId) -> bool {
    any(
        expr,
        |part| matches!(&part.kind, HirExprKind::Closure { captures, .. } if captures.iter().any(|c| c.local == id)),
    )
}

/// Whether evaluating this can run code of the program.
fn runs_program(ctx: &SemaContext, expr: &HirExpr) -> bool {
    any(expr, |part| match &part.kind {
        HirExprKind::Call { target, args, .. } => !is_native(ctx, target, args),
        HirExprKind::Binary { op, lhs, .. } => {
            !matches!(op, BinaryOp::Coalesce) && !is_plain(&lhs.ty)
        }
        HirExprKind::Unary { operand, .. } => !is_plain(&operand.ty),
        HirExprKind::ComputedPropAccess { .. } | HirExprKind::DictLit(_) => true,
        // A subscript of a library type is a call. A key of a dictionary is hashed.
        HirExprKind::Index { receiver, .. } => !matches!(receiver.ty, Ty::Array(_)),
        HirExprKind::InterpolatedString(parts) => {
            let mut fields = parts.iter().flat_map(|part| part.expressions());
            fields.any(|field| !is_plain(&field.ty))
        }
        _ => false,
    })
}

/// Whether evaluating this can end the statement early.
fn leaves(expr: &HirExpr) -> bool {
    struct Exits(bool);
    impl Visitor<'_> for Exits {
        fn statement(&mut self, statement: &HirStmt) {
            self.0 |= matches!(
                statement.kind,
                HirStmtKind::Return(_)
                    | HirStmtKind::Break
                    | HirStmtKind::Continue
                    | HirStmtKind::ParLet {
                        propagates: true,
                        ..
                    }
            );
        }
        fn expression(&mut self, expr: &HirExpr) -> bool {
            self.0 |= matches!(
                expr.kind,
                HirExprKind::Propagate(_) | HirExprKind::Check { .. }
            );
            !self.0 && !matches!(expr.kind, HirExprKind::Closure { .. })
        }
    }
    let mut exits = Exits(false);
    visit_expr(expr, &mut exits);
    exits.0
}
