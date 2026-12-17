//! `L0002` (`c-style-index-loop`): detects `var i = 0` (or `1`) followed by
//! `while i < <seq>.count { ...; i += 1 }` (or `i = i + 1`) where `i` is not
//! otherwise reassigned in the loop body.

use finch_diagnostics::Span;
use finch_syntax::ast::{
    self, AssignOp, AssignTarget, BinaryOp, Block, Expr, ExprKind, IfCondition, Pattern,
    PatternKind, Stmt, StmtKind,
};

use crate::LintCode;
use crate::rules::{LintContext, unwrap_grouped, walk_ast_decls_blocks};

/// Runs `L0002` (`c-style-index-loop`) on a parsed AST source file.
pub fn check_file(file: &ast::SourceFile, ctx: &mut LintContext<'_>) {
    if ctx.config.is_allowed(LintCode::L0002) || !ctx.should_lint_file(file.file) {
        return;
    }
    walk_ast_decls_blocks(&file.decls, &mut |block| check_block(block, ctx));
}

fn check_block(block: &Block, ctx: &mut LintContext<'_>) {
    let stmts = &block.stmts;
    for (idx, stmt) in stmts.iter().enumerate() {
        let Some((var_name, start_val)) = extract_index_var_init(stmt) else {
            continue;
        };

        // Look ahead past adjacent `let`/`var` bindings that don't reassign or shadow `var_name`.
        for candidate in stmts.get(idx + 1..).unwrap_or(&[]) {
            match &candidate.kind {
                StmtKind::While { conditions, body } => {
                    if let Some(seq_span) = match_while_lt_count(conditions, var_name)
                        && has_only_trailing_unit_increment(body, var_name)
                    {
                        let seq_text = ctx.snippet_or(seq_span, "items");
                        let help = if start_val == 0 {
                            format!(
                                "replace with `for item in {seq_text} {{ ... }}` (or `{seq_text}.slice(...)` for a subrange)"
                            )
                        } else {
                            format!(
                                "replace with `for item in {seq_text}.slice(from: {start_val}, to: {seq_text}.count) {{ ... }}` (or `for item in {seq_text}`)"
                            )
                        };
                        ctx.emit_warning_with_candidates(
                            LintCode::L0002,
                            candidate.span,
                            &[stmt.span, candidate.span],
                            format!(
                                "C-style index loop over `{seq_text}` using mutable index `{var_name}`"
                            ),
                            "manual index increment loop",
                            help,
                            Some((stmt.span, "index variable initialized here".to_string())),
                        );
                    }
                    break;
                }
                StmtKind::Let { pattern, init, .. } | StmtKind::Var { pattern, init, .. } => {
                    if pattern_binds(pattern, var_name) {
                        break;
                    }
                    if let Some(expr) = init
                        && count_expr_assigns(expr, var_name) > 0
                    {
                        break;
                    }
                }
                _ => break,
            }
        }
    }
}

/// Extracts `(name, 0 | 1)` from `var name = 0` or `var name = 1`.
fn extract_index_var_init(stmt: &Stmt) -> Option<(&str, u128)> {
    let StmtKind::Var {
        pattern,
        init: Some(init),
        ..
    } = &stmt.kind
    else {
        return None;
    };
    let PatternKind::Binding { name, .. } = &pattern.kind else {
        return None;
    };
    let ExprKind::IntLit { value, .. } = &unwrap_grouped(init).kind else {
        return None;
    };
    if *value == 0 || *value == 1 {
        Some((name.name.as_str(), *value))
    } else {
        None
    }
}

/// Matches `while <var_name> < <seq>.count` or `while <var_name> < <seq>.count()`.
fn match_while_lt_count(conditions: &[IfCondition], var_name: &str) -> Option<Span> {
    if conditions.len() != 1 {
        return None;
    }
    let IfCondition::Expr(cond) = conditions.first()? else {
        return None;
    };
    let ExprKind::Binary {
        op: BinaryOp::Lt,
        lhs,
        rhs,
    } = &unwrap_grouped(cond).kind
    else {
        return None;
    };
    let ExprKind::Ident(lhs_id) = &unwrap_grouped(lhs).kind else {
        return None;
    };
    if lhs_id.name != var_name {
        return None;
    }
    match &unwrap_grouped(rhs).kind {
        ExprKind::FieldAccess { receiver, field } if field.name == "count" => Some(receiver.span),
        ExprKind::Call { callee, args, .. } if args.is_empty() => {
            if let ExprKind::FieldAccess { receiver, field } = &unwrap_grouped(callee).kind
                && field.name == "count"
            {
                Some(receiver.span)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Returns `true` iff the final statement of `body` is `var_name += 1` or
/// `var_name = var_name + 1`, and `var_name` is assigned nowhere else in `body`.
fn has_only_trailing_unit_increment(body: &Block, var_name: &str) -> bool {
    let Some(last) = body.stmts.last() else {
        return false;
    };
    if !is_unit_increment(last, var_name) {
        return false;
    }
    count_block_assigns(body, var_name) == 1
}

fn is_unit_increment(stmt: &Stmt, var_name: &str) -> bool {
    let StmtKind::Assign { target, op, value } = &stmt.kind else {
        return false;
    };
    let AssignTarget::Place(place) = target else {
        return false;
    };
    let ExprKind::Ident(target_id) = &unwrap_grouped(place).kind else {
        return false;
    };
    if target_id.name != var_name {
        return false;
    }
    match op {
        AssignOp::AddAssign => is_int_one(value),
        AssignOp::Assign => {
            if let ExprKind::Binary {
                op: BinaryOp::Add | BinaryOp::WrapAdd,
                lhs,
                rhs,
            } = &unwrap_grouped(value).kind
            {
                (is_ident(lhs, var_name) && is_int_one(rhs))
                    || (is_int_one(lhs) && is_ident(rhs, var_name))
            } else {
                false
            }
        }
        _ => false,
    }
}

fn is_ident(expr: &Expr, name: &str) -> bool {
    matches!(&unwrap_grouped(expr).kind, ExprKind::Ident(id) if id.name == name)
}

fn is_int_one(expr: &Expr) -> bool {
    matches!(
        &unwrap_grouped(expr).kind,
        ExprKind::IntLit { value: 1, .. }
    )
}

fn pattern_binds(pat: &Pattern, name: &str) -> bool {
    match &pat.kind {
        PatternKind::Binding { name: id, .. } => id.name == name,
        PatternKind::Tuple(elems) | PatternKind::Or(elems) => {
            elems.iter().any(|p| pattern_binds(p, name))
        }
        PatternKind::EnumCase { args, .. } => args.iter().any(|p| pattern_binds(p, name)),
        PatternKind::Wildcard | PatternKind::Literal(_) | PatternKind::Error => false,
    }
}

fn count_block_assigns(block: &Block, name: &str) -> usize {
    let mut count = 0usize;
    for stmt in &block.stmts {
        match &stmt.kind {
            StmtKind::Let { pattern, init, .. } | StmtKind::Var { pattern, init, .. } => {
                if let Some(e) = init {
                    count = count.saturating_add(count_expr_assigns(e, name));
                }
                if pattern_binds(pattern, name) {
                    // Shadowed for the remainder of this block.
                    break;
                }
            }
            StmtKind::ParLet { name: id, init, .. } => {
                count = count.saturating_add(count_expr_assigns(init, name));
                if id.name == name {
                    break;
                }
            }
            StmtKind::Assign { target, value, .. } => {
                if assign_target_writes(target, name) {
                    count = count.saturating_add(1);
                }
                count = count.saturating_add(count_expr_assigns(value, name));
            }
            StmtKind::Return(Some(e)) | StmtKind::Expr { expr: e, .. } => {
                count = count.saturating_add(count_expr_assigns(e, name));
            }
            StmtKind::Guard {
                conditions,
                else_body,
            } => {
                let mut shadowed = false;
                for c in conditions {
                    count = count.saturating_add(count_cond_assigns(c, name, &mut shadowed));
                }
                count = count.saturating_add(count_block_assigns(else_body, name));
                if shadowed {
                    break;
                }
            }
            StmtKind::While { conditions, body } => {
                let mut shadowed = false;
                for c in conditions {
                    count = count.saturating_add(count_cond_assigns(c, name, &mut shadowed));
                }
                if !shadowed {
                    count = count.saturating_add(count_block_assigns(body, name));
                }
            }
            StmtKind::For {
                pattern,
                iterable,
                body,
            } => {
                count = count.saturating_add(count_expr_assigns(iterable, name));
                if !pattern_binds(pattern, name) {
                    count = count.saturating_add(count_block_assigns(body, name));
                }
            }
            StmtKind::Decl(_)
            | StmtKind::Return(None)
            | StmtKind::Break
            | StmtKind::Continue
            | StmtKind::Error => {}
        }
    }
    count
}

fn count_cond_assigns(cond: &IfCondition, name: &str, shadowed: &mut bool) -> usize {
    match cond {
        IfCondition::Expr(e) => count_expr_assigns(e, name),
        IfCondition::Let {
            name: id, value, ..
        } => {
            let c = value.as_ref().map_or(0, |e| count_expr_assigns(e, name));
            if id.name == name {
                *shadowed = true;
            }
            c
        }
        IfCondition::Case { pattern, value, .. } => {
            let c = count_expr_assigns(value, name);
            if pattern_binds(pattern, name) {
                *shadowed = true;
            }
            c
        }
    }
}

fn count_expr_assigns(expr: &Expr, name: &str) -> usize {
    match &expr.kind {
        ExprKind::Block(b) => count_block_assigns(b, name),
        ExprKind::Closure { params, body, .. } => {
            if params.iter().any(|p| p.name.name == name) {
                0
            } else {
                count_block_assigns(body, name)
            }
        }
        ExprKind::If {
            conditions,
            then_branch,
            else_branch,
        } => {
            let mut shadowed = false;
            let mut count = 0usize;
            for c in conditions {
                count = count.saturating_add(count_cond_assigns(c, name, &mut shadowed));
            }
            if !shadowed {
                count = count.saturating_add(count_block_assigns(then_branch, name));
            }
            if let Some(eb) = else_branch {
                count = count.saturating_add(count_expr_assigns(eb, name));
            }
            count
        }
        ExprKind::Match { subject, arms } => {
            let mut count = count_expr_assigns(subject, name);
            for arm in arms {
                if !pattern_binds(&arm.pattern, name) {
                    if let Some(g) = &arm.guard {
                        count = count.saturating_add(count_expr_assigns(g, name));
                    }
                    count = count.saturating_add(count_expr_assigns(&arm.body, name));
                }
            }
            count
        }
        ExprKind::Call { callee, args, .. } => {
            let mut count = count_expr_assigns(callee, name);
            for a in args {
                count = count.saturating_add(count_expr_assigns(&a.value, name));
            }
            count
        }
        ExprKind::Grouped(inner)
        | ExprKind::Unary { operand: inner, .. }
        | ExprKind::FieldAccess {
            receiver: inner, ..
        }
        | ExprKind::TupleIndex {
            receiver: inner, ..
        }
        | ExprKind::OptionalChain {
            receiver: inner, ..
        }
        | ExprKind::Propagate(inner)
        | ExprKind::ForceUnwrap(inner)
        | ExprKind::TypeApply { target: inner, .. }
        | ExprKind::Expect { expr: inner, .. } => count_expr_assigns(inner, name),
        ExprKind::Binary { lhs, rhs, .. }
        | ExprKind::Index {
            receiver: lhs,
            index: rhs,
        } => count_expr_assigns(lhs, name).saturating_add(count_expr_assigns(rhs, name)),
        ExprKind::Tuple(elems) => elems.iter().fold(0usize, |acc, e| {
            acc.saturating_add(count_expr_assigns(&e.value, name))
        }),
        ExprKind::ArrayLit(elems) => elems.iter().fold(0usize, |acc, e| {
            acc.saturating_add(count_expr_assigns(e, name))
        }),
        ExprKind::DictLit(entries) => entries.iter().fold(0usize, |acc, (k, v)| {
            acc.saturating_add(count_expr_assigns(k, name))
                .saturating_add(count_expr_assigns(v, name))
        }),
        ExprKind::InterpolatedString(parts) => parts.iter().fold(0usize, |acc, p| match p {
            ast::StringPart::Expr(e) => acc.saturating_add(count_expr_assigns(e, name)),
            ast::StringPart::Literal(_) => acc,
        }),
        _ => 0,
    }
}

fn assign_target_writes(target: &AssignTarget, name: &str) -> bool {
    match target {
        AssignTarget::Place(expr) => match &unwrap_grouped(expr).kind {
            ExprKind::Ident(id) => id.name == name,
            ExprKind::FieldAccess { receiver, .. }
            | ExprKind::TupleIndex { receiver, .. }
            | ExprKind::Index { receiver, .. } => place_root_is(receiver, name),
            _ => false,
        },
        AssignTarget::Tuple { elems, .. } => elems.iter().any(|e| assign_target_writes(e, name)),
        AssignTarget::Wildcard(_) => false,
    }
}

fn place_root_is(expr: &Expr, name: &str) -> bool {
    match &unwrap_grouped(expr).kind {
        ExprKind::Ident(id) => id.name == name,
        ExprKind::FieldAccess { receiver, .. }
        | ExprKind::TupleIndex { receiver, .. }
        | ExprKind::Index { receiver, .. } => place_root_is(receiver, name),
        _ => false,
    }
}
