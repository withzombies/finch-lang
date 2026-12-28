//! Typed trees for a place with other forms.
//!
//! One process uses one change at most, so a place with the changes 1 and 2 is:
//!
//! ```text
//! { let a = ..; let b = ..;
//!   if on(1) { a <= b } else if on(2) { a != b } else { let v = a < b; note ..; v } }
//! ```
//!
//! Every operand is written once. `on` also notes that a test came here.
//! `runs_other` and `has_other_value` say what the change would have done. A test
//! that meets neither ends the same way with the change and need not run again,
//! so both err on the side of saying more.

mod binary;
mod lazy;
mod neighbors;
mod statements;
mod values;

pub(crate) use binary::{operators, range, side_type, update};
pub(crate) use lazy::{LazyForms, free_sides, lazy};
pub(crate) use neighbors::{can_save, neighbors};
pub(crate) use statements::{ignored, instead, left_out, missing};
pub(crate) use values::{Answers, answers, literals, unsigned};

use finch_diagnostics::Span;
use finch_sema::hir::{
    BinaryOp, ChangeStep, HirBlock, HirCondition, HirExpr, HirExprKind, HirPattern, HirPatternKind,
    HirStmt, HirStmtKind, UnaryOp,
};
use finch_sema::rewrite::Tools;
use finch_sema::{BuiltinProperty, LocalId, Ty};

/// Makes typed nodes for one place.
pub(crate) struct Build<'a> {
    pub tools: &'a mut dyn Tools,
    pub span: Span,
}

impl Build<'_> {
    /// For another part of the same place.
    pub(crate) fn again(&mut self) -> Build<'_> {
        Build {
            tools: self.tools,
            span: self.span,
        }
    }

    fn expr(&self, kind: HirExprKind, ty: Ty) -> HirExpr {
        HirExpr {
            kind,
            ty,
            span: self.span,
        }
    }

    fn truth(&self, value: bool) -> HirExpr {
        self.expr(HirExprKind::BoolLit(value), Ty::Bool)
    }

    /// Compute `value` now and name it.
    fn save(&mut self, stmts: &mut Vec<HirStmt>, name: &str, value: HirExpr) -> Saved {
        let ty = value.ty.clone();
        let id = self.tools.temporary(name, ty.clone(), self.span);
        let pattern = HirPattern {
            kind: HirPatternKind::Binding(id),
            ty: ty.clone(),
            span: self.span,
        };
        stmts.push(self.stmt(HirStmtKind::Let {
            pattern,
            init: Some(value),
        }));
        Saved { id, ty }
    }

    fn read(&self, saved: &Saved) -> HirExpr {
        self.expr(HirExprKind::Local(saved.id), saved.ty.clone())
    }

    fn stmt(&self, kind: HirStmtKind) -> HirStmt {
        HirStmt {
            kind,
            span: self.span,
        }
    }

    fn block(&self, stmts: Vec<HirStmt>, tail: Option<HirExpr>) -> HirBlock {
        HirBlock {
            stmts,
            ty: tail.as_ref().map_or(Ty::Void, |tail| tail.ty.clone()),
            tail_expr: tail.map(Box::new),
            span: self.span,
        }
    }

    fn block_expr(&self, stmts: Vec<HirStmt>, tail: HirExpr) -> HirExpr {
        let ty = tail.ty.clone();
        self.expr(HirExprKind::Block(self.block(stmts, Some(tail))), ty)
    }

    fn choose(&self, condition: HirExpr, yes: HirBlock, no: HirExpr) -> HirExpr {
        let ty = no.ty.clone();
        let kind = HirExprKind::If {
            conditions: vec![HirCondition::Expr(condition)],
            then_branch: yes,
            else_branch: Some(Box::new(no)),
        };
        self.expr(kind, ty)
    }

    /// `if on(number) { yes } else { no }`
    fn if_on(&self, number: u32, yes: HirExpr, no: HirExpr) -> HirExpr {
        self.choose(self.is_on(number), self.block(Vec::new(), Some(yes)), no)
    }

    fn is_on(&self, number: u32) -> HirExpr {
        let step = ChangeStep::IsOn;
        self.expr(HirExprKind::Change { number, step }, Ty::Bool)
    }

    fn note(&self, stmts: &mut Vec<HirStmt>, number: u32, step: ChangeStep) {
        let note = self.expr(HirExprKind::Change { number, step }, Ty::Void);
        stmts.push(self.stmt(HirStmtKind::Expr(note)));
    }

    /// `if condition { notes }`
    fn note_if(&self, stmts: &mut Vec<HirStmt>, condition: HirExpr, notes: Vec<HirStmt>) {
        let kind = HirExprKind::If {
            conditions: vec![HirCondition::Expr(condition)],
            then_branch: self.block(notes, None),
            else_branch: None,
        };
        stmts.push(self.stmt(HirStmtKind::Expr(self.expr(kind, Ty::Void))));
    }

    fn not(&self, value: HirExpr) -> HirExpr {
        let kind = HirExprKind::Unary {
            op: UnaryOp::Not,
            operand: Box::new(value),
        };
        self.expr(kind, Ty::Bool)
    }

    /// A yes or no that every optional or every `Result` answers itself, such as
    /// `value.isSome`. No type of a program needs an `==` for it.
    fn asks(&self, saved: &Saved, property: BuiltinProperty) -> HirExpr {
        let kind = HirExprKind::FieldAccess {
            receiver: Box::new(self.read(saved)),
            field_index: 0,
            field_name: property.name().to_owned(),
            name_span: Span::DUMMY,
            builtin: Some(property),
            is_class_field: false,
            is_weak: false,
        };
        self.expr(kind, Ty::Bool)
    }

    /// An operator of the language itself, which every other place has too.
    fn plain(&self, op: BinaryOp, lhs: HirExpr, rhs: HirExpr, ty: Ty) -> HirExpr {
        let kind = HirExprKind::Binary {
            op,
            lhs: Box::new(lhs),
            rhs: Box::new(rhs),
        };
        self.expr(kind, ty)
    }

    fn compare(&self, op: BinaryOp, lhs: HirExpr, rhs: HirExpr) -> HirExpr {
        self.plain(op, lhs, rhs, Ty::Bool)
    }

    /// A number of the type `ty`.
    fn number(&self, value: i128, ty: &Ty) -> HirExpr {
        let kind = match ty {
            Ty::Int(kind) => HirExprKind::IntLit { value, kind: *kind },
            _ => HirExprKind::FloatLit(value as f64),
        };
        self.expr(kind, ty.clone())
    }
}

struct Saved {
    id: LocalId,
    ty: Ty,
}

/// A type whose operators run no code of a program and cost little.
pub(crate) fn is_plain(ty: &Ty) -> bool {
    matches!(ty, Ty::Int(_) | Ty::Float64 | Ty::Bool | Ty::String)
}

/// Whether nobody can notice that `expr` did not run. The list is short on
/// purpose: a call, an index or an addition can stop the program.
pub(crate) fn is_effect_free(expr: &HirExpr) -> bool {
    match &expr.kind {
        HirExprKind::IntLit { .. }
        | HirExprKind::FloatLit(_)
        | HirExprKind::BoolLit(_)
        | HirExprKind::NilLit
        | HirExprKind::StringLit(_)
        | HirExprKind::Constant(_)
        | HirExprKind::Local(_)
        | HirExprKind::ModuleLet(_)
        | HirExprKind::EnumUnit { .. } => true,
        HirExprKind::FieldAccess { receiver, .. } | HirExprKind::TupleIndex { receiver, .. } => {
            is_effect_free(receiver)
        }
        HirExprKind::Unary {
            op: UnaryOp::Not,
            operand,
        } => is_effect_free(operand),
        HirExprKind::Binary { op, lhs, rhs } => {
            let is_known = match op {
                BinaryOp::And | BinaryOp::Or => true,
                BinaryOp::Eq
                | BinaryOp::Ne
                | BinaryOp::Lt
                | BinaryOp::Le
                | BinaryOp::Gt
                | BinaryOp::Ge => is_plain(&lhs.ty),
                _ => false,
            };
            is_known && is_effect_free(lhs) && is_effect_free(rhs)
        }
        _ => false,
    }
}
