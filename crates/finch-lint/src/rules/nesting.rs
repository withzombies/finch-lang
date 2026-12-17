//! `L0010` (`deep-nesting`): flags control-flow and closure block nesting depth
//! exceeding [`MAX_NESTING_DEPTH`] (4) inside any function, method, initializer,
//! or computed property body.
//!
//! Counts `if`/`else`, `match`, `for`, `while`, `scoped` (via its closure
//! arguments), and closure bodies. `if ... else if ...` chains stay at the same
//! nesting depth rather than adding +1 per `else if`.

use finch_diagnostics::Span;
use finch_syntax::ast::{
    self, Block, Decl, DeclKind, Expr, ExprKind, IfCondition, ImplItem, Stmt, StmtKind, StringPart,
};

use crate::LintCode;
use crate::rules::LintContext;

/// Maximum permitted control-flow / closure nesting depth before `L0010` fires.
pub const MAX_NESTING_DEPTH: usize = 4;

/// Runs `L0010` (`deep-nesting`) on a parsed AST source file.
pub fn check_file(file: &ast::SourceFile, ctx: &mut LintContext<'_>) {
    if ctx.config.is_allowed(LintCode::L0010) || !ctx.should_lint_file(file.file) {
        return;
    }

    let mut visitor = NestingVisitor {
        ctx,
        depth: 0,
        reported_in_subtree: false,
    };
    visitor.visit_decls(&file.decls);
}

struct NestingVisitor<'a, 'b> {
    ctx: &'a mut LintContext<'b>,
    depth: usize,
    reported_in_subtree: bool,
}

impl NestingVisitor<'_, '_> {
    fn visit_decls(&mut self, decls: &[Decl]) {
        for decl in decls {
            match &decl.kind {
                DeclKind::Func(func) => {
                    if let Some(body) = &func.body {
                        self.visit_isolated_block(body);
                    }
                }
                DeclKind::Struct(s) => {
                    for prop in &s.computed_props {
                        self.visit_isolated_block(&prop.body);
                    }
                }
                DeclKind::Class(c) => {
                    for prop in &c.computed_props {
                        self.visit_isolated_block(&prop.body);
                    }
                }
                DeclKind::Trait(t) => {
                    for m in &t.methods {
                        if let Some(body) = &m.body {
                            self.visit_isolated_block(body);
                        }
                    }
                }
                DeclKind::Impl(imp) => {
                    for item in &imp.items {
                        match item {
                            ImplItem::Init(init) => self.visit_isolated_block(&init.body),
                            ImplItem::Method(m) => {
                                if let Some(body) = &m.body {
                                    self.visit_isolated_block(body);
                                }
                            }
                        }
                    }
                }
                DeclKind::ModuleLet(m) => {
                    let saved_depth = self.depth;
                    let saved_reported = self.reported_in_subtree;
                    self.depth = 0;
                    self.reported_in_subtree = false;
                    self.visit_expr(&m.init);
                    self.depth = saved_depth;
                    self.reported_in_subtree = saved_reported;
                }
                DeclKind::Import(_)
                | DeclKind::Enum(_)
                | DeclKind::TypeAlias(_)
                | DeclKind::Error => {}
            }
        }
    }

    fn visit_isolated_block(&mut self, block: &Block) {
        let saved_depth = self.depth;
        let saved_reported = self.reported_in_subtree;
        self.depth = 0;
        self.reported_in_subtree = false;
        self.visit_block(block);
        self.depth = saved_depth;
        self.reported_in_subtree = saved_reported;
    }

    fn enter_nested<F>(&mut self, span: Span, kind: &str, f: F)
    where
        F: FnOnce(&mut Self),
    {
        let next_depth = self.depth.saturating_add(1);
        let saved_depth = self.depth;
        let saved_reported = self.reported_in_subtree;
        self.depth = next_depth;

        if next_depth > MAX_NESTING_DEPTH && !self.reported_in_subtree {
            self.reported_in_subtree = true;
            self.ctx.emit_warning(
                LintCode::L0010,
                span,
                format!(
                    "{kind} nesting depth is {next_depth} (maximum recommended is {MAX_NESTING_DEPTH})"
                ),
                format!("nesting depth reaches {next_depth} here"),
                "flatten with `guard let ... else`, `?` propagation, or helper functions",
            );
        }

        f(self);

        self.depth = saved_depth;
        self.reported_in_subtree = saved_reported;
    }

    fn visit_block(&mut self, block: &Block) {
        for stmt in &block.stmts {
            self.visit_stmt(stmt);
        }
    }

    fn visit_stmt(&mut self, stmt: &Stmt) {
        match &stmt.kind {
            StmtKind::Let { init: Some(e), .. }
            | StmtKind::Var { init: Some(e), .. }
            | StmtKind::ParLet { init: e, .. }
            | StmtKind::Assign { value: e, .. }
            | StmtKind::Return(Some(e))
            | StmtKind::Expr { expr: e, .. } => self.visit_expr(e),
            StmtKind::Guard {
                conditions,
                else_body,
            } => {
                for c in conditions {
                    self.visit_cond(c);
                }
                // `guard ... else` flattens control flow; only visit its exit block at the same depth.
                self.visit_block(else_body);
            }
            StmtKind::While { conditions, body } => {
                for c in conditions {
                    self.visit_cond(c);
                }
                self.enter_nested(stmt.span, "`while` loop", |v| v.visit_block(body));
            }
            StmtKind::For { iterable, body, .. } => {
                self.visit_expr(iterable);
                self.enter_nested(stmt.span, "`for` loop", |v| v.visit_block(body));
            }
            StmtKind::Decl(d) => self.visit_decls(core::slice::from_ref(d.as_ref())),
            StmtKind::Let { init: None, .. }
            | StmtKind::Var { init: None, .. }
            | StmtKind::Return(None)
            | StmtKind::Break
            | StmtKind::Continue
            | StmtKind::Error => {}
        }
    }

    fn visit_if(&mut self, expr: &Expr) {
        let mut current = expr;
        let saved_reported = self.reported_in_subtree;
        let mut chain_reported = false;

        while let ExprKind::If {
            conditions,
            then_branch,
            else_branch,
        } = &current.kind
        {
            for c in conditions {
                self.visit_cond(c);
            }
            let next_depth = self.depth.saturating_add(1);
            let saved_depth = self.depth;
            self.depth = next_depth;

            if next_depth > MAX_NESTING_DEPTH && !self.reported_in_subtree && !chain_reported {
                chain_reported = true;
                self.reported_in_subtree = true;
                self.ctx.emit_warning(
                    LintCode::L0010,
                    current.span,
                    format!(
                        "`if` block nesting depth is {next_depth} (maximum recommended is {MAX_NESTING_DEPTH})"
                    ),
                    format!("nesting depth reaches {next_depth} here"),
                    "flatten with `guard let ... else`, `?` propagation, or helper functions",
                );
            } else if chain_reported {
                self.reported_in_subtree = true;
            }

            self.visit_block(then_branch);
            self.depth = saved_depth;
            self.reported_in_subtree = saved_reported;

            match else_branch {
                Some(eb) if matches!(&eb.kind, ExprKind::If { .. }) => {
                    // `else if` stays at the same nesting level as the preceding `if`.
                    current = eb;
                }
                Some(eb) => {
                    self.depth = next_depth;
                    if chain_reported {
                        self.reported_in_subtree = true;
                    }
                    match &eb.kind {
                        ExprKind::Block(b) => self.visit_block(b),
                        _ => self.visit_expr(eb),
                    }
                    self.depth = saved_depth;
                    self.reported_in_subtree = saved_reported;
                    break;
                }
                None => break,
            }
        }
    }

    fn visit_cond(&mut self, cond: &IfCondition) {
        match cond {
            IfCondition::Expr(e) | IfCondition::Case { value: e, .. } => self.visit_expr(e),
            IfCondition::Let { value: Some(e), .. } => self.visit_expr(e),
            IfCondition::Let { value: None, .. } => {}
        }
    }

    fn visit_expr(&mut self, expr: &Expr) {
        match &expr.kind {
            ExprKind::Closure { body, .. } => {
                self.enter_nested(expr.span, "closure", |v| v.visit_block(body));
            }
            ExprKind::Block(b) => self.visit_block(b),
            ExprKind::If { .. } => self.visit_if(expr),
            ExprKind::Match { subject, arms } => {
                self.visit_expr(subject);
                self.enter_nested(expr.span, "`match` expression", |v| {
                    for arm in arms {
                        if let Some(g) = &arm.guard {
                            v.visit_expr(g);
                        }
                        match &arm.body.kind {
                            ExprKind::Block(b) => v.visit_block(b),
                            ExprKind::Closure {
                                params,
                                ret_ty: None,
                                body,
                            } if params.is_empty() => v.visit_block(body),
                            _ => v.visit_expr(&arm.body),
                        }
                    }
                });
            }
            ExprKind::Call { callee, args, .. } => {
                self.visit_expr(callee);
                if matches!(&callee.kind, ExprKind::Ident(id) if id.name == "scoped") {
                    let has_closure = args
                        .iter()
                        .any(|a| matches!(&a.value.kind, ExprKind::Closure { .. }));
                    if has_closure {
                        self.enter_nested(expr.span, "`scoped` block", |v| {
                            for arg in args {
                                if let ExprKind::Closure { body, .. } = &arg.value.kind {
                                    v.visit_block(body);
                                } else {
                                    v.visit_expr(&arg.value);
                                }
                            }
                        });
                        return;
                    }
                }
                for arg in args {
                    self.visit_expr(&arg.value);
                }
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
            | ExprKind::Expect { expr: inner, .. } => self.visit_expr(inner),
            ExprKind::Binary { lhs, rhs, .. }
            | ExprKind::Index {
                receiver: lhs,
                index: rhs,
            } => {
                self.visit_expr(lhs);
                self.visit_expr(rhs);
            }
            ExprKind::Tuple(elems) => {
                for e in elems {
                    self.visit_expr(&e.value);
                }
            }
            ExprKind::ArrayLit(elems) => {
                for e in elems {
                    self.visit_expr(e);
                }
            }
            ExprKind::DictLit(entries) => {
                for (k, v) in entries {
                    self.visit_expr(k);
                    self.visit_expr(v);
                }
            }
            ExprKind::InterpolatedString(parts) => {
                for p in parts {
                    if let StringPart::Expr(e) = p {
                        self.visit_expr(e);
                    }
                }
            }
            ExprKind::MethodSelector {
                receiver: Some(r), ..
            } => self.visit_expr(r),
            _ => {}
        }
    }
}
