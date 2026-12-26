//! `L0031` (`operator-not-arithmetic`): a method behind `+`, `-`, `*`, `/`
//! or `%` that does no arithmetic.
//!
//! The compiler checks the shape of an operator: one type on both sides, a
//! struct, no waiting. It cannot check the meaning. This rule reports the
//! plainest signs that a type borrows `+` for something else:
//!
//! - the method joins a collection or a text of `self` to that of the other
//!   side, so `a + b` stacks or concatenates, although the type has another
//!   sign and so claims to be a number. A list or a text of a library has
//!   `Addable` alone, as those of the language do;
//! - the method never reads its other side;
//! - the method stops the program before anything else.
//!
//! It reads the body of the method and nothing more. A join hidden behind a
//! call is not reported.

use std::collections::HashSet;

use finch_diagnostics::Span;
use finch_sema::hir::{HirStmtKind, HirStringPart};
use finch_sema::ids::LocalId;
use finch_sema::updates::{self, Operands, UpdateKind};
use finch_sema::{
    CallTarget, HirBlock, HirExpr, HirExprKind, HirFunction, Ty, WellKnown, operators,
};

use crate::rules::{LintContext, walk_hir_block, walk_hir_expr};
use crate::{CheckedModules, LintCode};

const HELP: &str =
    "an operator is for numbers. Give this operation a name, such as `joined(with:)`";

pub fn check_modules(modules: &CheckedModules, ctx: &mut LintContext<'_>) {
    if !ctx.config.is_enabled(LintCode::L0031) {
        return;
    }
    let sign = |func: &HirFunction| {
        let of = WellKnown::from_def_id(func.trait_def?)?;
        operators::TRAITS.contains(&of).then_some(of)
    };
    let owner = |func: &HirFunction| func.owner_ty.as_ref().and_then(Ty::nominal_def);
    let methods: Vec<_> = modules
        .values()
        .flat_map(|module| module.callables())
        .filter_map(|func| Some((func, sign(func)?)))
        .collect();
    let numbers: HashSet<_> = methods
        .iter()
        .filter(|(_, sign)| !matches!(sign, WellKnown::Addable | WellKnown::Zero))
        .filter_map(|(func, _)| owner(func))
        .collect();
    for (func, _) in &methods {
        if let Some(body) = &func.body {
            let is_number = owner(func).is_some_and(|def| numbers.contains(&def));
            check_method(func, body, is_number, ctx);
        }
    }
}

fn check_method(func: &HirFunction, body: &HirBlock, is_number: bool, ctx: &mut LintContext<'_>) {
    let name = &func.name;
    if let Some(stop) = stops_first(body) {
        ctx.emit_warning(
            LintCode::L0031,
            stop,
            format!("`{name}` always stops the program"),
            "nothing runs after this",
            "an operator that cannot be used tells a reader that the type is a number when it is not. Leave the trait out",
        );
        return;
    }
    let this = func.locals.iter().find(|local| local.is_self).map(|l| l.id);
    let (Some(this), Some(other)) = (this, func.params.first().map(|p| p.local_id)) else {
        return;
    };
    let mut reads_other = false;
    let mut join = None;
    walk_hir_block(body, &mut |expr| {
        reads_other |= matches!(expr.kind, HirExprKind::Local(id) if id == other);
        if join.is_none() && joins(expr, this, other) {
            join = Some(expr.span);
        }
    });
    if let Some(span) = join.filter(|_| is_number) {
        ctx.emit_warning(
            LintCode::L0031,
            span,
            format!("`{name}` joins what both sides hold"),
            "this puts one side after the other",
            HELP,
        );
    } else if !reads_other {
        ctx.emit_warning(
            LintCode::L0031,
            func.span,
            format!("`{name}` never reads its other side"),
            "the result does not depend on the right operand",
            HELP,
        );
    }
}

/// The first statement, if it can only end the program.
fn stops_first(body: &HirBlock) -> Option<Span> {
    let first = match body.stmts.first() {
        Some(stmt) => match &stmt.kind {
            HirStmtKind::Expr(expr) => expr,
            _ => return None,
        },
        None => body.tail_expr.as_deref()?,
    };
    let HirExprKind::Call {
        target: CallTarget::Direct { def_id, .. },
        args,
        ..
    } = &first.kind
    else {
        return first.ty.is_never().then_some(first.span);
    };
    let checks = matches!(
        WellKnown::from_def_id(*def_id),
        Some(WellKnown::Precondition | WellKnown::Assert)
    );
    let refuses_all = matches!(
        args.first().map(|arg| &arg.kind),
        Some(HirExprKind::BoolLit(false))
    );
    ((checks && refuses_all) || first.ty.is_never()).then_some(first.span)
}

/// A join whose one part comes from `self` and whose other part comes from
/// the right operand: `self.items.appending(contentsOf: other.items)`,
/// `self.text + other.text` or `f"{self.text}{other.text}"`.
fn joins(expr: &HirExpr, this: LocalId, other: LocalId) -> bool {
    let Some(update) = updates::update(expr) else {
        return false;
    };
    if !matches!(
        update.kind,
        UpdateKind::ArrayAppendAll
            | UpdateKind::DictMerge
            | UpdateKind::DictCombine
            | UpdateKind::SetUnion
            | UpdateKind::StringJoin
    ) {
        return false;
    }
    let mut sides = Sides::default();
    sides.read(update.receiver, this, other);
    let first = sides;
    let mut rest = Sides::default();
    match update.operands {
        Operands::Values(values) => {
            for value in values {
                rest.read(value, this, other);
            }
        }
        Operands::Text(parts) => {
            for part in parts {
                if let HirStringPart::Formatted(field) = part {
                    rest.read(&field.value, this, other);
                }
            }
        }
    }
    (first.this && rest.other) || (first.other && rest.this)
}

#[derive(Default, Clone, Copy)]
struct Sides {
    this: bool,
    other: bool,
}

impl Sides {
    fn read(&mut self, expr: &HirExpr, this: LocalId, other: LocalId) {
        walk_hir_expr(expr, &mut |part| {
            if let HirExprKind::Local(id) = part.kind {
                self.this |= id == this;
                self.other |= id == other;
            }
        });
    }
}
