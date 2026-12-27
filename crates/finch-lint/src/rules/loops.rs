//! `L0002` (`c-style-index-loop`): detects `var i = 0` (or `1`) followed by
//! `while i < <seq>.count { ...; i += 1 }` (or `i = i + 1`) where `i` is not
//! otherwise reassigned in the loop body.
//!
//! The rule reads the checked program, so `i` is one variable and a second
//! binding of the same name inside the loop is another.

use std::collections::HashSet;

use finch_diagnostics::Span;
use finch_sema::hir::{BinaryOp, HirAssignTarget, HirCondition};
use finch_sema::visit::{self, Visitor};
use finch_sema::{
    DefId, HirBlock, HirExpr, HirExprKind, HirPatternKind, HirStmt, HirStmtKind, LocalId,
};

use crate::rules::LintContext;
use crate::{CheckedModules, LintCode};

/// The methods and computed properties named `count`. A stored or built-in
/// `count` carries its name in the expression.
pub(crate) struct CountDefs(HashSet<DefId>);

impl CountDefs {
    pub(crate) fn new(modules: &CheckedModules) -> Self {
        let callables = modules.values().flat_map(|module| module.callables());
        let named = callables.filter(|f| f.name == "count");
        Self(named.map(|f| f.def_id).collect())
    }
}

pub(crate) fn check_block(block: &HirBlock, counts: &CountDefs, ctx: &mut LintContext<'_>) {
    for (idx, stmt) in block.stmts.iter().enumerate() {
        let Some((index, start_val)) = index_var_init(stmt) else {
            continue;
        };

        // Look ahead past adjacent `let`/`var` bindings that don't reassign the index.
        for candidate in block.stmts.get(idx.saturating_add(1)..).unwrap_or(&[]) {
            match &candidate.kind {
                HirStmtKind::While { conditions, body } => {
                    if let Some((name_span, count_span)) = while_lt_count(conditions, index, counts)
                        && has_only_trailing_unit_increment(body, index)
                    {
                        let seq_text = count_receiver_text(ctx.snippet_or(count_span, ""));
                        let var_name = ctx.snippet_or(name_span, "index");
                        let help = if start_val == 0 {
                            format!(
                                "replace with `for item in {seq_text} {{ ... }}` (or `{seq_text}.slice(...)` for a subrange)"
                            )
                        } else {
                            format!(
                                "replace with `for item in {seq_text}.slice(from: {start_val}, to: {seq_text}.count) {{ ... }}` (or `for item in {seq_text}`)"
                            )
                        };
                        let message = format!(
                            "C-style index loop over `{seq_text}` using mutable index `{var_name}`"
                        );
                        ctx.emit_warning_with_candidates(
                            LintCode::L0002,
                            candidate.span,
                            &[stmt.span, candidate.span],
                            message,
                            "manual index increment loop",
                            help,
                            Some((stmt.span, "index variable initialized here".to_string())),
                        );
                    }
                    break;
                }
                HirStmtKind::Let { init, .. } | HirStmtKind::Var { init, .. } => {
                    let mut writes = Writes::to(index);
                    if let Some(init) = init {
                        visit::visit_expr(init, &mut writes);
                    }
                    if writes.count > 0 {
                        break;
                    }
                }
                _ => break,
            }
        }
    }
}

/// Extracts `(i, 0 | 1)` from `var i = 0` or `var i = 1`.
fn index_var_init(stmt: &HirStmt) -> Option<(LocalId, i128)> {
    let HirStmtKind::Var {
        pattern,
        init: Some(init),
    } = &stmt.kind
    else {
        return None;
    };
    let HirPatternKind::Binding(index) = pattern.kind else {
        return None;
    };
    match init.kind {
        HirExprKind::IntLit { value, .. } if value == 0 || value == 1 => Some((index, value)),
        _ => None,
    }
}

/// The text of `<seq>` as written, cut from the text of `<seq>.count` or
/// `<seq>.count()`. The checked expression of `(xs + ys).count` has lost the
/// parentheses of its receiver, and the suggestion needs them.
fn count_receiver_text(count_text: &str) -> &str {
    let member = count_text.trim_end();
    let member = member.strip_suffix(')').map_or(member, |call| {
        call.trim_end().strip_suffix('(').unwrap_or(call).trim_end()
    });
    let receiver = member
        .strip_suffix("count")
        .and_then(|rest| rest.trim_end().strip_suffix('.'))
        .map(str::trim_end)
        .filter(|receiver| !receiver.is_empty());
    receiver.unwrap_or("items")
}

/// Matches `while i < <seq>.count` or `while i < <seq>.count()`. Returns the
/// spans of `i` and of `<seq>.count`.
fn while_lt_count(
    conditions: &[HirCondition],
    index: LocalId,
    counts: &CountDefs,
) -> Option<(Span, Span)> {
    let [HirCondition::Expr(cond)] = conditions else {
        return None;
    };
    let HirExprKind::Binary {
        op: BinaryOp::Lt,
        lhs,
        rhs,
    } = &cond.kind
    else {
        return None;
    };
    if !is_local(lhs, index) {
        return None;
    }
    let is_count = match &rhs.kind {
        HirExprKind::Call {
            callee,
            receiver,
            target,
            args,
            ..
        } if args.is_empty() => match (callee, receiver) {
            // A stored function named `count`.
            (Some(callee), _) => is_count_member(callee, counts),
            (None, Some(_)) => {
                (target.callee_def()).is_some_and(|method| counts.0.contains(&method))
            }
            (None, None) => false,
        },
        _ => is_count_member(rhs, counts),
    };
    is_count.then_some((lhs.span, rhs.span))
}

/// `<seq>.count` as a stored field or a computed property.
fn is_count_member(expr: &HirExpr, counts: &CountDefs) -> bool {
    match &expr.kind {
        HirExprKind::FieldAccess { field_name, .. } => field_name == "count",
        HirExprKind::ComputedPropAccess { prop_def, .. } => counts.0.contains(prop_def),
        _ => false,
    }
}

/// Returns `true` iff the final statement of `body` is `i += 1` or
/// `i = i + 1`, and `i` is assigned nowhere else in `body`.
fn has_only_trailing_unit_increment(body: &HirBlock, index: LocalId) -> bool {
    if body.tail_expr.is_some()
        || !body
            .stmts
            .last()
            .is_some_and(|s| is_unit_increment(s, index))
    {
        return false;
    }
    let mut writes = Writes::to(index);
    visit::visit_block(body, &mut writes);
    writes.count == 1
}

fn is_unit_increment(stmt: &HirStmt, index: LocalId) -> bool {
    let HirStmtKind::Assign { target, op, value } = &stmt.kind else {
        return false;
    };
    if !matches!(target, HirAssignTarget::Local(id) if *id == index) {
        return false;
    }
    match op.binary() {
        Some(BinaryOp::Add | BinaryOp::WrapAdd) => is_int_one(value),
        None => {
            if let HirExprKind::Binary {
                op: BinaryOp::Add | BinaryOp::WrapAdd,
                lhs,
                rhs,
            } = &value.kind
            {
                (is_local(lhs, index) && is_int_one(rhs))
                    || (is_int_one(lhs) && is_local(rhs, index))
            } else {
                false
            }
        }
        _ => false,
    }
}

fn is_local(expr: &HirExpr, local: LocalId) -> bool {
    matches!(expr.kind, HirExprKind::Local(id) if id == local)
}

fn is_int_one(expr: &HirExpr) -> bool {
    matches!(expr.kind, HirExprKind::IntLit { value: 1, .. })
}

/// Counts the assignments that change one variable, wholly or in part,
/// including those of a closure that captures it.
struct Writes {
    local: LocalId,
    count: usize,
}

impl Writes {
    fn to(local: LocalId) -> Self {
        Self { local, count: 0 }
    }
}

impl Visitor<'_> for Writes {
    fn statement(&mut self, stmt: &HirStmt) {
        if let HirStmtKind::Assign { target, .. } = &stmt.kind {
            let mut written = false;
            target.for_each_written_local(&mut |id| written |= id == self.local);
            self.count = self.count.saturating_add(usize::from(written));
        }
    }
}
