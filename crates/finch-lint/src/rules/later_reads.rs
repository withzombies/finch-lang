//! `L0033` (`collection-read-after-change`): a collection is changed while its
//! old value is still needed, so the change copies it.
//!
//! The compiler moves a collection out of a variable or parameter at its last
//! read. The walk goes through a body backwards and keeps the reads that can
//! follow each point. A change of a collection that is read again copies. So
//! does a change through a variable, if the place it came from is read again
//! on any path after the variable was made.
//!
//! One copy of a small list is no fault. The rule looks at loops, and at
//! methods that give back their own type, which others call in loops. It says
//! nothing about a whole variable other than `self`. A loop that makes several
//! new values from one, as in `prefix.appending(item)`, needs these copies.

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use finch_diagnostics::Span;
use finch_sema::hir::{
    AssignOp, HirAssignTarget, HirBlock, HirCondition, HirExpr, HirExprKind, HirPattern,
    HirPatternKind, HirStmt, HirStmtKind,
};
use finch_sema::updates::{Source, UpdateKind, call_inputs, place, rebuild, source, update};
use finch_sema::visit::{self, Visitor};
use finch_sema::{HirFunction, LocalId, Ty};
use finch_syntax::ast::BinaryOp;

use super::collection_copies::Program;
use crate::LintCode;
use crate::rules::LintContext;

pub(crate) fn check_body(
    program: &Program<'_>,
    function: &HirFunction,
    body: &HirBlock,
    ctx: &mut LintContext<'_>,
) {
    let returns_owner = function
        .owner_ty
        .as_ref()
        .is_some_and(|owner| gives_back(&function.ret_ty, owner));
    let mut walk = Walk {
        program,
        loops: Vec::new(),
        reported: returns_owner,
        own: function
            .locals
            .iter()
            .find(|local| local.is_self)
            .map(|local| local.id),
        found: BTreeMap::new(),
    };
    walk.block(body, Later::default());
    for (changed, read) in walk.found.into_values() {
        let text = ctx.snippet_or(read, "it").to_owned();
        ctx.emit_warning_with_candidates(
            LintCode::L0033,
            changed,
            &[changed],
            "this copies the whole collection, because its old value is needed later",
            "changing it copies it",
            format!("read what you need from `{text}` before the change, or change it only on the path that needs the new value"),
            Some((read, "the old value is read here".to_owned())),
        );
    }
}

/// Whether a value of type `returned` can be a new `owner`.
fn gives_back(returned: &Ty, owner: &Ty) -> bool {
    match returned {
        Ty::Optional(inner) => gives_back(inner, owner),
        Ty::Result { ok, .. } => gives_back(ok, owner),
        Ty::Tuple(parts) => parts.iter().any(|part| gives_back(&part.ty, owner)),
        _ => returned == owner,
    }
}

fn is_collection(ty: &Ty) -> bool {
    matches!(ty, Ty::Array(_) | Ty::Dict(..) | Ty::Set(_))
}

/// A part of a local that is read, in source order.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Read {
    at: Span,
    local: LocalId,
    path: Rc<[usize]>,
}

/// What can happen after a point.
#[derive(Clone, Default)]
struct Later {
    reads: BTreeSet<Read>,
    /// The nearest change of a collection in a local.
    changes: BTreeMap<LocalId, Span>,
}

impl Later {
    fn or(mut self, other: Self) -> Self {
        self.reads.extend(other.reads);
        for (local, change) in other.changes {
            self.changes.entry(local).or_insert(change);
        }
        self
    }

    fn read(&mut self, part: Source, at: Span) {
        self.reads.insert(Read {
            at,
            local: part.local,
            path: part.path.into(),
        });
    }

    /// `part` gets a new value here, so no later read concerns the old one.
    fn stored(&mut self, part: &Source) {
        self.reads
            .retain(|read| read.local != part.local || !read.path.starts_with(&part.path));
        if part.path.is_empty() {
            self.changes.remove(&part.local);
        }
    }

    /// The variables of a pattern begin here. In a loop each round has new
    /// ones, so a read in the next round is not one of these.
    fn bound(mut self, pattern: &HirPattern) -> Self {
        pattern.for_each_binding(&mut |local, _| self.stored(&Source::local(local)));
        self
    }

    /// The first read of `part`, or of something in or around it, in source
    /// order after `at`. A loop can also come back to an earlier one.
    fn next_read(&self, part: &Source, at: Span) -> Option<Span> {
        let mut found = self.reads.iter().filter(|read| {
            read.local == part.local
                && (read.path.starts_with(&part.path) || part.path.starts_with(&read.path))
                // The same read in the next round of a loop is not a second one.
                && !(at.start <= read.at.start && read.at.end <= at.end)
        });
        let first = found.next()?.at;
        let mut after = std::iter::once(first).chain(found.map(|read| read.at));
        Some(after.find(|read| read.start >= at.end).unwrap_or(first))
    }
}

struct Walk<'a> {
    program: &'a Program<'a>,
    /// What follows `break` and `continue` in each loop around this point.
    loops: Vec<(Later, Later)>,
    /// Whether a change outside a loop counts too.
    reported: bool,
    /// `self`, if this is a method.
    own: Option<LocalId>,
    /// The change and the later read, by the place of the change.
    found: BTreeMap<Span, (Span, Span)>,
}

impl Walk<'_> {
    /// Whether a copy of this value is worth a warning here.
    fn counts(&self, value: &Source) -> bool {
        (self.reported || !self.loops.is_empty())
            && (!value.path.is_empty() || self.own == Some(value.local))
    }

    fn block(&mut self, block: &HirBlock, mut later: Later) -> Later {
        if let Some(tail) = &block.tail_expr {
            later = self.expr(tail, later);
        }
        for statement in block.stmts.iter().rev() {
            later = self.statement(statement, later);
        }
        later
    }

    fn statement(&mut self, statement: &HirStmt, later: Later) -> Later {
        match &statement.kind {
            HirStmtKind::Let { pattern, init } | HirStmtKind::Var { pattern, init } => {
                let Some(init) = init else { return later };
                if let HirPatternKind::Binding(variable) = pattern.kind {
                    self.follow_variable(variable, init, &later);
                }
                self.expr(init, later.bound(pattern))
            }
            HirStmtKind::ParLet { init, .. } | HirStmtKind::Expr(init) => self.expr(init, later),
            HirStmtKind::Assign { target, op, value } => {
                self.assignment(target, *op, value, statement.span, later)
            }
            HirStmtKind::Return(value) => {
                let after = Later::default();
                match value {
                    Some(value) => self.expr(value, after),
                    None => after,
                }
            }
            HirStmtKind::Guard {
                conditions,
                else_body,
            } => {
                let other = self.block(else_body, Later::default());
                self.conditions(conditions, later, other)
            }
            HirStmtKind::While { conditions, body } => self.repeat(&later, |walk, next| {
                let inside = walk.block(body, next);
                walk.conditions(conditions, inside, later.clone())
            }),
            HirStmtKind::For {
                pattern,
                iterable,
                body,
                ..
            } => {
                let inside = self.repeat(&later, |walk, next| {
                    walk.block(body, next).bound(pattern).or(later.clone())
                });
                self.expr(iterable, inside)
            }
            HirStmtKind::Break => self
                .loops
                .last()
                .map(|(end, _)| end.clone())
                .unwrap_or_default(),
            HirStmtKind::Continue => self
                .loops
                .last()
                .map(|(_, next)| next.clone())
                .unwrap_or_default(),
        }
    }

    /// `round` returns what follows its start. A read there also follows its
    /// end, so go round a second time.
    fn repeat(&mut self, after: &Later, mut round: impl FnMut(&mut Self, Later) -> Later) -> Later {
        let mut start = after.clone();
        for _ in 0..2 {
            self.loops.push((after.clone(), start.clone()));
            start = round(self, start.clone()).or(start);
            self.loops.pop();
        }
        start
    }

    /// A new variable shares the collection of the place it was read from, if
    /// that place is read again. The first change of the variable copies then.
    fn follow_variable(&mut self, variable: LocalId, init: &HirExpr, later: &Later) {
        if !is_collection(&init.ty) {
            return;
        }
        let Some(origin) = source(init) else { return };
        if let Some(&changed) = later.changes.get(&variable)
            && self.counts(&origin)
            && let Some(read) = later.next_read(&origin, init.span)
        {
            self.found.insert(changed, (changed, read));
        }
    }

    fn assignment(
        &mut self,
        target: &HirAssignTarget,
        op: AssignOp,
        value: &HirExpr,
        span: Span,
        mut later: Later,
    ) -> Later {
        match target {
            HirAssignTarget::Local(local) if op == AssignOp::Assign => {
                later.stored(&Source::local(*local));
            }
            HirAssignTarget::Local(local) => {
                later.stored(&Source::local(*local));
                later.changes.insert(*local, span);
            }
            HirAssignTarget::Index {
                receiver, index, ..
            } => {
                let mut before = self.expr(value, later);
                match source(receiver) {
                    Some(found) if found.path.is_empty() => {
                        before.changes.insert(found.local, span);
                    }
                    _ => before = self.expr(receiver, before),
                }
                return self.expr(index, before);
            }
            HirAssignTarget::Field { receiver, .. } => {
                let before = self.expr(value, later);
                return self.expr(receiver, before);
            }
            HirAssignTarget::Tuple(parts) => {
                for part in parts {
                    if let HirAssignTarget::Local(local) = part {
                        later.stored(&Source::local(*local));
                    }
                }
            }
            HirAssignTarget::Wildcard => {}
        }
        self.expr(value, later)
    }

    /// `other` follows if one of the conditions is false.
    fn conditions(&mut self, conditions: &[HirCondition], then: Later, other: Later) -> Later {
        conditions.iter().rev().fold(then, |mut next, condition| {
            let value = match condition {
                HirCondition::Expr(value) => value,
                HirCondition::Let { local, value } => {
                    next.stored(&Source::local(*local));
                    value
                }
                HirCondition::Case { pattern, value } => {
                    next = next.bound(pattern);
                    value
                }
            };
            self.expr(value, next.or(other.clone()))
        })
    }

    fn expr(&mut self, expr: &HirExpr, mut later: Later) -> Later {
        if let Some(part) = place(expr) {
            later.read(part, expr.span);
            return later;
        }
        if let Some(changed) = self.changed(expr) {
            return self.change(expr, changed, later);
        }
        if let Some(whole) = rebuild(expr) {
            // `copy` reads the parts that it keeps after it has the new ones.
            let kept = whole.base.and_then(|base| {
                let fields = self.program.field_count(&base.ty)?;
                Some((base.span, place(base)?, fields))
            });
            if let Some((span, base, fields)) = &kept {
                let given = |index| whole.parts.iter().any(|(at, _)| *at == index);
                for index in (0..*fields).filter(|index| !given(*index)) {
                    later.read(base.clone().part(index, false), *span);
                }
            }
            for (_, part) in whole.parts.iter().rev() {
                later = self.expr(part, later);
            }
            return match whole.base {
                Some(base) if kept.is_none() => self.expr(base, later),
                _ => later,
            };
        }
        match &expr.kind {
            HirExprKind::Block(block) => self.block(block, later),
            HirExprKind::If {
                conditions,
                then_branch,
                else_branch,
            } => {
                let then = self.block(then_branch, later.clone());
                let other = match else_branch {
                    Some(other) => self.expr(other, later),
                    None => later,
                };
                self.conditions(conditions, then, other)
            }
            HirExprKind::Match { subject, arms } => {
                let mut start = Later::default();
                for arm in arms.iter().rev() {
                    let body = self.expr(&arm.body, later.clone());
                    start = match &arm.guard {
                        Some(guard) => self.expr(guard, body.or(start.clone())),
                        None => body,
                    }
                    .bound(&arm.pattern)
                    .or(start);
                }
                self.expr(subject, start)
            }
            HirExprKind::Binary {
                op: BinaryOp::And | BinaryOp::Or | BinaryOp::Coalesce,
                lhs,
                rhs,
            } => {
                let right = self.expr(rhs, later.clone());
                self.expr(lhs, right.or(later))
            }
            HirExprKind::Closure { body, .. } => {
                // It can run at any time from here on. Its own changes are
                // those of another function.
                visit::visit_block(body, &mut |inner: &HirExpr| match place(inner) {
                    Some(part) => {
                        later.read(part, inner.span);
                        false
                    }
                    None => true,
                });
                later
            }
            _ => {
                let mut parts = Vec::new();
                visit::walk_expr(expr, &mut Parts(&mut parts));
                parts
                    .into_iter()
                    .rev()
                    .fold(later, |next, part| self.expr(part, next))
            }
        }
    }

    /// The value whose collections this expression changes, if it returns the
    /// changed value.
    fn changed<'h>(&self, expr: &'h HirExpr) -> Option<&'h HirExpr> {
        if let Some(update) = update(expr) {
            return (update.kind != UpdateKind::StringJoin).then_some(update.receiver);
        }
        self.program.updated_input(expr)
    }

    fn change(&mut self, expr: &HirExpr, value: &HirExpr, mut later: Later) -> Later {
        let from = source(value);
        if let Some(from) = &from {
            if self.counts(from)
                && let Some(read) = later.next_read(from, expr.span)
            {
                self.found.insert(expr.span, (expr.span, read));
            }
            if from.path.is_empty() {
                later.changes.insert(from.local, expr.span);
            }
        }
        // The other inputs are read before the change.
        let inputs: Vec<_> = call_inputs(expr).collect();
        inputs
            .into_iter()
            .rev()
            .fold(later, |next, input| self.expr(input, next))
    }
}

/// The parts of one expression, but not what is inside them.
struct Parts<'a, 'h>(&'a mut Vec<&'h HirExpr>);

impl<'h> Visitor<'h> for Parts<'_, 'h> {
    fn expression(&mut self, expr: &'h HirExpr) -> bool {
        self.0.push(expr);
        false
    }
}
