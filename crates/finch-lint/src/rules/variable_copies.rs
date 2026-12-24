//! `L0030` (`collection-copied-through-variable`): a collection is read from a
//! field, element or entry into a variable, changed there and stored again.
//!
//! The place still holds the old value at the first change, so that change
//! copies the whole collection. The compiler cannot empty the place for the
//! program, because an early return or another reader could then find it empty.
//! One expression that reads, changes and stores has no such gap.
//!
//! The walk follows the source order. It gives up at any other store to the
//! place or the variable, so some copies stay silent. It does not look into
//! functions that are called in between.

use finch_diagnostics::Span;
use finch_sema::hir::{
    HirAssignTarget, HirBlock, HirExpr, HirExprKind, HirPatternKind, HirStmt, HirStmtKind,
};
use finch_sema::updates::{Source, place, update};
use finch_sema::visit::{self, Visitor};
use finch_sema::{CallTarget, LocalId, Ty, WellKnown};
use finch_syntax::ast::BinaryOp;

use crate::rules::LintContext;
use crate::{CheckedModules, LintCode};

pub fn check_modules(modules: &CheckedModules, ctx: &mut LintContext<'_>) {
    if !ctx.config.is_enabled(LintCode::L0030) {
        return;
    }
    ctx.for_each_body(modules, |_, body, ctx| {
        visit::visit_block(body, &mut Blocks { ctx });
    });
}

struct Blocks<'a, 'b> {
    ctx: &'a mut LintContext<'b>,
}

impl Visitor<'_> for Blocks<'_, '_> {
    fn enter_block(&mut self, block: &HirBlock) {
        for (index, statement) in block.stmts.iter().enumerate() {
            let HirStmtKind::Var {
                pattern,
                init: Some(init),
            } = &statement.kind
            else {
                continue;
            };
            let HirPatternKind::Binding(variable) = pattern.kind else {
                continue;
            };
            if !matches!(init.ty, Ty::Array(_) | Ty::Dict(..) | Ty::Set(_)) {
                continue;
            }
            let Some(origin) = Place::read_by(init) else {
                continue;
            };
            let mut trail = Trail {
                variable,
                origin,
                changed: None,
                end: None,
            };
            for later in &block.stmts[index + 1..] {
                trail.follow(later);
                if trail.end.is_some() {
                    break;
                }
            }
            if let (Some(changed), Some(End::StoredAgain)) = (trail.changed, trail.end) {
                self.ctx.emit_warning(
                    LintCode::L0030,
                    changed,
                    "this copies the whole collection, because the place that it came from still holds it".to_owned(),
                    "the time grows with the size of the collection",
                    "read, change and store in one assignment, or store an empty collection in that place before the first change".to_owned(),
                );
            }
        }
    }
}

/// A field, or an element or entry of a collection in a variable or field.
struct Place<'h> {
    holder: Source,
    key: Option<&'h HirExpr>,
}

impl<'h> Place<'h> {
    /// The place whose collection `value` returns, also through a fallback.
    fn read_by(value: &'h HirExpr) -> Option<Self> {
        let found = match &value.kind {
            HirExprKind::Binary {
                op: BinaryOp::Coalesce,
                lhs,
                ..
            } => return Self::read_by(lhs),
            HirExprKind::ForceUnwrap(inner) => return Self::read_by(inner),
            HirExprKind::Index {
                receiver, index, ..
            } => Self::entry(receiver, index)?,
            HirExprKind::Call {
                receiver: Some(receiver),
                target: CallTarget::Direct { def_id, .. },
                args,
                ..
            } if *def_id == WellKnown::DictGetDefaultMethod.def_id() => {
                Self::entry(receiver, args.first()?)?
            }
            _ => Self {
                holder: place(value)?,
                key: None,
            },
        };
        // The last read of a plain local moves its value.
        (found.key.is_some() || !found.holder.path.is_empty()).then_some(found)
    }

    fn entry(receiver: &'h HirExpr, key: &'h HirExpr) -> Option<Self> {
        Some(Self {
            holder: place(receiver)?,
            key: Some(key),
        })
    }

    fn assigned(target: &'h HirAssignTarget) -> Option<Self> {
        match target {
            HirAssignTarget::Local(local) => Some(Self {
                holder: Source::local(*local),
                key: None,
            }),
            HirAssignTarget::Field {
                receiver,
                field_index,
                is_class_field,
                ..
            } => Some(Self {
                holder: place(receiver)?.part(*field_index, *is_class_field),
                key: None,
            }),
            HirAssignTarget::Index {
                receiver, index, ..
            } => Self::entry(receiver, index),
            HirAssignTarget::Wildcard | HirAssignTarget::Tuple(_) => None,
        }
    }

    fn is_same(&self, other: &Self) -> bool {
        self.holder == other.holder
            && match (self.key, other.key) {
                (None, None) => true,
                (Some(a), Some(b)) => same_key(a, b),
                _ => false,
            }
    }

    /// The locals that decide which place this is.
    fn depends_on(&self, local: LocalId) -> bool {
        self.holder.local == local
            || self.key.is_some_and(|key| {
                let mut found = false;
                visit::visit_expr(key, &mut |expr: &HirExpr| {
                    found |= matches!(expr.kind, HirExprKind::Local(id) if id == local);
                    true
                });
                found
            })
    }
}

/// Whether both are the same literal or read the same variable or field.
fn same_key(a: &HirExpr, b: &HirExpr) -> bool {
    match (&a.kind, &b.kind) {
        (HirExprKind::IntLit { value: a, .. }, HirExprKind::IntLit { value: b, .. }) => a == b,
        (HirExprKind::StringLit(a), HirExprKind::StringLit(b)) => a == b,
        (
            HirExprKind::EnumUnit { enum_def, tag },
            HirExprKind::EnumUnit {
                enum_def: other_def,
                tag: other,
            },
        ) => (enum_def, tag) == (other_def, other),
        _ => place(a).is_some_and(|found| place(b) == Some(found)),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum End {
    /// The changed variable went back to its place.
    StoredAgain,
    /// The place or the variable got another value, so nothing is certain.
    Unknown,
}

/// What happens to a variable after it took a collection from a place.
struct Trail<'h> {
    variable: LocalId,
    origin: Place<'h>,
    changed: Option<Span>,
    end: Option<End>,
}

impl<'h> Trail<'h> {
    fn follow(&mut self, statement: &'h HirStmt) {
        visit::visit_stmt(statement, &mut Steps { trail: self });
    }

    fn assign(&mut self, target: &'h HirAssignTarget, value: &HirExpr, span: Span) {
        if let HirAssignTarget::Tuple(targets) = target {
            // Several values change at once.
            if targets.iter().any(|target| self.concerns(target)) {
                self.end = Some(End::Unknown);
            }
            return;
        }
        let Some(assigned) = Place::assigned(target) else {
            return;
        };
        if assigned.holder == Source::local(self.variable) {
            let result = if assigned.key.is_some() {
                Some(true)
            } else {
                self.updates(value)
            };
            match result {
                Some(true) => {
                    self.changed.get_or_insert(span);
                }
                Some(false) => {}
                None => self.end = Some(End::Unknown),
            }
        } else if assigned.is_same(&self.origin) {
            self.end = Some(if self.changed.is_some() && self.reads_variable(value) {
                End::StoredAgain
            } else {
                End::Unknown
            });
        } else if self.concerns(target) {
            self.end = Some(End::Unknown);
        }
    }

    /// Whether `value` is the variable after an update, on one path at least.
    /// `None` means that a path has a value from somewhere else.
    fn updates(&self, value: &HirExpr) -> Option<bool> {
        if self.is_variable(value) {
            return Some(false);
        }
        if let Some(found) = update(value) {
            return self.updates(found.receiver).map(|_| true);
        }
        let end = |block: &HirBlock| match &block.tail_expr {
            Some(tail) => self.updates(tail),
            // The path leaves the assignment.
            None => (block.ty == Ty::Never).then_some(false),
        };
        match &value.kind {
            HirExprKind::Block(block) => end(block),
            HirExprKind::If {
                then_branch,
                else_branch: Some(other),
                ..
            } => Some(end(then_branch)? | self.updates(other)?),
            HirExprKind::Match { arms, .. } => arms
                .iter()
                .try_fold(false, |found, arm| Some(found | self.updates(&arm.body)?)),
            _ => None,
        }
    }

    /// Whether the assignment can change the variable, the place or which
    /// place it is. An entry of the same collection could have an equal key.
    fn concerns(&self, target: &HirAssignTarget) -> bool {
        let Some(assigned) = Place::assigned(target) else {
            return false;
        };
        let (new, old) = (&assigned.holder, &self.origin.holder);
        if new.path.is_empty() && assigned.key.is_none() {
            return new.local == self.variable || self.origin.depends_on(new.local);
        }
        // Two names can stand for one object, so compare only the fields.
        assigned.key.is_none() && old.path.ends_with(&new.path[new.path.len() - 1..])
            || assigned.key.is_some() && new == old
    }

    fn is_variable(&self, value: &HirExpr) -> bool {
        matches!(value.kind, HirExprKind::Local(local) if local == self.variable)
    }

    fn reads_variable(&self, value: &HirExpr) -> bool {
        let mut found = false;
        visit::visit_expr(value, &mut |expr: &HirExpr| {
            found |= self.is_variable(expr);
            true
        });
        found
    }
}

struct Steps<'a, 'h> {
    trail: &'a mut Trail<'h>,
}

impl<'h> Visitor<'h> for Steps<'_, 'h> {
    fn statement(&mut self, statement: &'h HirStmt) {
        if self.trail.end.is_none()
            && let HirStmtKind::Assign { target, value, .. } = &statement.kind
        {
            self.trail.assign(target, value, statement.span);
        }
    }
}
