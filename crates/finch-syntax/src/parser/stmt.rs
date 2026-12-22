//! Block and statement parsing (`let`, `var`, `par let`, `guard`, `while`, `for`,
//! `return`, `break`, `continue`, tuple swap `(a, b) = (b, a)`, `_ = expr`).

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span};

use crate::ast::{AssignOp, AssignTarget, Block, Expr, ExprKind, Stmt, StmtKind};
use crate::lexer::token::{Keyword, TokenKind};

use super::Parser;

impl<'src> Parser<'src> {
    /// Parses a braced block `{ stmt1; stmt2; ... }`.
    pub fn parse_block(&mut self, bag: &mut DiagnosticBag) -> Block {
        let start = self.cur_span();
        if self.expect(&TokenKind::LBrace, bag).is_none() {
            return Block {
                id: self.next_id(),
                stmts: Vec::new(),
                span: start,
            };
        }
        self.parse_block_body_after_lbrace(start, bag)
    }

    /// Parses the body and closing `}` of a block whose opening `{` was already consumed.
    pub(crate) fn parse_block_body_after_lbrace(
        &mut self,
        lbrace_span: Span,
        bag: &mut DiagnosticBag,
    ) -> Block {
        let Some(parent) = self.enter(bag) else {
            return Block {
                id: self.next_id(),
                stmts: Vec::new(),
                span: self.cur_span(),
            };
        };
        let result = self.parse_block_body_after_lbrace_inner(lbrace_span, bag);
        self.leave(parent);
        result
    }

    fn parse_block_body_after_lbrace_inner(
        &mut self,
        lbrace_span: Span,
        bag: &mut DiagnosticBag,
    ) -> Block {
        let prev_depth = self.grouping_depth;
        let prev_allow = self.allow_trailing_closure;
        self.grouping_depth = 0;
        self.allow_trailing_closure = true;

        let mut stmts = Vec::new();
        while !self.at(&TokenKind::RBrace) && !self.at_eof() {
            self.eat_separators();
            if self.at(&TokenKind::RBrace) || self.at_eof() {
                break;
            }
            let before = self.pos;
            let stmt = self.parse_stmt(bag);
            stmts.push(stmt);
            // Guarantee forward progress on malformed input
            if self.pos == before && !self.at(&TokenKind::RBrace) && !self.at_eof() {
                self.bump();
            }
        }

        let end = self
            .expect(&TokenKind::RBrace, bag)
            .unwrap_or_else(|| self.cur_span());

        self.grouping_depth = prev_depth;
        self.allow_trailing_closure = prev_allow;

        Block {
            id: self.next_id(),
            stmts,
            span: lbrace_span.merge_or_self(end),
        }
    }

    /// Parses a control-flow body block (`if`, `while`, `for`), diagnosing accidental
    /// trailing closures such as `if users.contains { user in user.active } { ... }`.
    pub(crate) fn parse_control_flow_block(
        &mut self,
        keyword: &str,
        bag: &mut DiagnosticBag,
    ) -> Block {
        if self.looks_like_closure_brace(bag) {
            let brace_span = self.cur_span();
            self.emit_control_flow_trailing_closure_error(keyword, brace_span, bag);
            let _ = self.parse_closure_expr(bag);
            if self.at(&TokenKind::LBrace) {
                return self.parse_block(bag);
            }
            return Block {
                id: self.next_id(),
                stmts: Vec::new(),
                span: brace_span,
            };
        }

        let block = self.parse_block(bag);

        // Also catch ungrouped 0-parameter trailing closures followed by the real body:
        // e.g. `if items.any { flag } { print("found") }`
        if self.at(&TokenKind::LBrace) && !self.cur_has_leading_newline() {
            let second_brace = self.cur_span();
            self.emit_control_flow_trailing_closure_error(keyword, block.span, bag);
            let _ = self.parse_block(bag);
            return Block {
                id: block.id,
                stmts: block.stmts,
                span: block.span.merge_or_self(second_brace),
            };
        }

        block
    }

    /// Parses a single statement inside a block.
    pub fn parse_stmt(&mut self, bag: &mut DiagnosticBag) -> Stmt {
        self.skip_stray_doc_comments();
        let start = self.cur_span();

        // Reject `weak` on local variables (`guide/src/structs-and-classes.md#breaking-reference-cycles-with-weak-var:132`)
        if let Some(weak_span) = self.eat_kw(Keyword::Weak) {
            bag.emit(
                Diagnostic::error("`weak` is only allowed on stored class properties")
                    .with_code("E0105")
                    .with_primary_label(weak_span, "`weak` cannot be used on local variables"),
            );
            return self.parse_stmt(bag);
        }

        match self.cur_kind() {
            TokenKind::Kw(Keyword::Let) => self.parse_let_or_var_stmt(false, bag),
            TokenKind::Kw(Keyword::Var) => self.parse_let_or_var_stmt(true, bag),
            TokenKind::Kw(Keyword::Par) => self.parse_par_let_stmt(bag),
            TokenKind::Kw(Keyword::Return) => self.parse_return_stmt(bag),
            TokenKind::Kw(Keyword::Guard) => self.parse_guard_stmt(bag),
            TokenKind::Kw(Keyword::While) => self.parse_while_stmt(bag),
            TokenKind::Kw(Keyword::For) => self.parse_for_stmt(bag),
            TokenKind::Kw(Keyword::Break) => {
                let span = self.bump().span;
                self.eat(&TokenKind::Semi);
                Stmt {
                    id: self.next_id(),
                    kind: StmtKind::Break,
                    span,
                }
            }
            TokenKind::Kw(Keyword::Continue) => {
                let span = self.bump().span;
                self.eat(&TokenKind::Semi);
                Stmt {
                    id: self.next_id(),
                    kind: StmtKind::Continue,
                    span,
                }
            }
            TokenKind::Kw(
                Keyword::Func
                | Keyword::Struct
                | Keyword::Class
                | Keyword::Enum
                | Keyword::Trait
                | Keyword::Impl
                | Keyword::Typealias,
            ) => self.parse_decl_stmt(bag),
            // A bare `actor`, `actor.call()` or `actor = value` can also
            // start a statement. Only a following name introduces a type.
            _ if self.at_actor_decl()
                && !self.peek_nth(1).has_leading_newline
                && matches!(self.peek_nth(1).kind, TokenKind::Ident(_)) =>
            {
                self.parse_decl_stmt(bag)
            }
            _ => self.parse_expr_or_assign_stmt(start, bag),
        }
    }

    fn parse_decl_stmt(&mut self, bag: &mut DiagnosticBag) -> Stmt {
        let decl = self.parse_decl(bag);
        Stmt {
            id: self.next_id(),
            span: decl.span,
            kind: StmtKind::Decl(Box::new(decl)),
        }
    }

    fn parse_let_or_var_stmt(&mut self, is_var: bool, bag: &mut DiagnosticBag) -> Stmt {
        let start = self.bump().span; // 'let' | 'var'
        let pattern = self.parse_pattern(bag);

        let ty = if self.eat(&TokenKind::Colon).is_some() {
            Some(self.parse_type(bag))
        } else {
            None
        };

        let init = if self.eat(&TokenKind::Eq).is_some() {
            Some(self.parse_expr(bag))
        } else {
            None
        };

        let end = init
            .as_ref()
            .map(|e| e.span)
            .or_else(|| ty.as_ref().map(|t| t.span))
            .unwrap_or(pattern.span);
        self.eat(&TokenKind::Semi);

        let kind = if is_var {
            StmtKind::Var { pattern, ty, init }
        } else {
            StmtKind::Let { pattern, ty, init }
        };

        Stmt {
            id: self.next_id(),
            kind,
            span: start.merge_or_self(end),
        }
    }

    /// Parses `par let name [: Ty] = call()[?]`, recording `propagates: true` when
    /// the initializer ends with postfix `?`.
    fn parse_par_let_stmt(&mut self, bag: &mut DiagnosticBag) -> Stmt {
        let start = self.bump().span; // 'par'
        if self.expect_kw(Keyword::Let, bag).is_none() {
            self.sync_to_next_stmt();
            return Stmt {
                id: self.next_id(),
                kind: StmtKind::Error,
                span: start,
            };
        }

        let Some(name) = self.expect_ident(bag) else {
            self.sync_to_next_stmt();
            return Stmt {
                id: self.next_id(),
                kind: StmtKind::Error,
                span: start,
            };
        };

        let ty = if self.eat(&TokenKind::Colon).is_some() {
            Some(self.parse_type(bag))
        } else {
            None
        };

        self.expect(&TokenKind::Eq, bag);
        let raw_init = self.parse_expr(bag);
        let full_end = raw_init.span;

        let (init, propagates, propagate_span) = match raw_init.kind {
            ExprKind::Propagate(inner) => {
                let q_span = Span::new(raw_init.span.file, inner.span.end, raw_init.span.end);
                (*inner, true, Some(q_span))
            }
            _ => (raw_init, false, None),
        };

        self.eat(&TokenKind::Semi);
        Stmt {
            id: self.next_id(),
            kind: StmtKind::ParLet {
                name,
                ty,
                init,
                propagates,
                propagate_span,
            },
            span: start.merge_or_self(full_end),
        }
    }

    fn parse_return_stmt(&mut self, bag: &mut DiagnosticBag) -> Stmt {
        let start = self.bump().span; // 'return'
        if self.at_stmt_end() {
            self.eat(&TokenKind::Semi);
            return Stmt {
                id: self.next_id(),
                kind: StmtKind::Return(None),
                span: start,
            };
        }
        let expr = self.parse_expr(bag);
        let span = start.merge_or_self(expr.span);
        self.eat(&TokenKind::Semi);
        Stmt {
            id: self.next_id(),
            kind: StmtKind::Return(Some(expr)),
            span,
        }
    }

    /// Parses `guard let x else { ... }`, `guard let x = expr else { ... }`,
    /// `guard cond else { ... }`, and comma-separated chains.
    fn parse_guard_stmt(&mut self, bag: &mut DiagnosticBag) -> Stmt {
        let start = self.bump().span; // 'guard'
        let conditions = self.parse_condition_list(bag);
        self.expect_kw(Keyword::Else, bag);
        let else_body = self.parse_block(bag);
        let span = start.merge_or_self(else_body.span);
        Stmt {
            id: self.next_id(),
            kind: StmtKind::Guard {
                conditions,
                else_body,
            },
            span,
        }
    }

    /// Parses `while <conditions> { ... }` (including `while let item = cursor.next() { ... }`).
    fn parse_while_stmt(&mut self, bag: &mut DiagnosticBag) -> Stmt {
        let start = self.bump().span; // 'while'
        let conditions = self.parse_condition_list(bag);
        let body = self.parse_control_flow_block("while", bag);
        let span = start.merge_or_self(body.span);
        Stmt {
            id: self.next_id(),
            kind: StmtKind::While { conditions, body },
            span,
        }
    }

    /// Parses `for <pattern> in <iterable> { ... }`.
    fn parse_for_stmt(&mut self, bag: &mut DiagnosticBag) -> Stmt {
        let start = self.bump().span; // 'for'
        let pattern = self.parse_pattern(bag);
        self.expect_kw(Keyword::In, bag);
        let iterable = self.parse_expr_no_trailing_closure(bag);
        let body = self.parse_control_flow_block("for", bag);
        let span = start.merge_or_self(body.span);
        Stmt {
            id: self.next_id(),
            kind: StmtKind::For {
                pattern,
                iterable,
                body,
            },
            span,
        }
    }

    pub(super) fn at_assignment(&self) -> bool {
        !self.newline_breaks_expr() && assign_op(self.cur_kind()).is_some()
    }

    /// Read the operator and value after the target was read as an expression.
    pub(super) fn finish_assignment(
        &mut self,
        start: Span,
        target: Expr,
        bag: &mut DiagnosticBag,
    ) -> Stmt {
        let op = assign_op(self.cur_kind()).unwrap_or(AssignOp::Assign);
        self.bump();
        let target = expr_to_assign_target(target, op, bag);
        let value = self.parse_expr(bag);
        let span = start.merge_or_self(value.span);
        self.eat(&TokenKind::Semi);
        Stmt {
            id: self.next_id(),
            kind: StmtKind::Assign { target, op, value },
            span,
        }
    }

    fn parse_expr_or_assign_stmt(&mut self, start: Span, bag: &mut DiagnosticBag) -> Stmt {
        let expr = self.parse_expr(bag);

        if self.at_assignment() {
            return self.finish_assignment(start, expr, bag);
        }

        // Diagnose stray `_` used as a standalone value expression
        if matches!(expr.kind, ExprKind::Wildcard) {
            bag.emit(
                Diagnostic::error("`_` can only appear on the left-hand side of an assignment")
                    .with_code("E0107")
                    .with_primary_label(expr.span, "expected `=` after `_`"),
            );
        }

        let has_semi = self.eat(&TokenKind::Semi).is_some();
        let span = expr.span;
        Stmt {
            id: self.next_id(),
            kind: StmtKind::Expr { expr, has_semi },
            span,
        }
    }
}

fn assign_op(kind: &TokenKind) -> Option<AssignOp> {
    Some(match kind {
        TokenKind::Eq => AssignOp::Assign,
        TokenKind::PlusEq => AssignOp::AddAssign,
        TokenKind::MinusEq => AssignOp::SubAssign,
        TokenKind::StarEq => AssignOp::MulAssign,
        TokenKind::SlashEq => AssignOp::DivAssign,
        TokenKind::PercentEq => AssignOp::RemAssign,
        _ => return None,
    })
}

fn expr_to_assign_target(expr: Expr, op: AssignOp, bag: &mut DiagnosticBag) -> AssignTarget {
    match expr.kind {
        ExprKind::Wildcard => {
            if op != AssignOp::Assign {
                bag.emit(
                    Diagnostic::error("compound assignment cannot target `_`")
                        .with_code("E0107")
                        .with_primary_label(expr.span, "use plain `=` to discard a value"),
                );
            }
            AssignTarget::Wildcard(expr.span)
        }
        ExprKind::Tuple(elems) => {
            if op != AssignOp::Assign {
                bag.emit(
                    Diagnostic::error("compound assignment cannot target a tuple")
                        .with_code("E0107")
                        .with_primary_label(expr.span, "use plain `=` for tuple assignment"),
                );
            }
            let mut targets = Vec::with_capacity(elems.len());
            for elem in elems {
                if let Some(lbl) = elem.label {
                    bag.emit(
                        Diagnostic::error("tuple assignment targets cannot have labels")
                            .with_code("E0107")
                            .with_primary_label(lbl.span, "unexpected tuple label"),
                    );
                }
                targets.push(expr_to_assign_target(elem.value, op, bag));
            }
            AssignTarget::Tuple {
                elems: targets,
                span: expr.span,
            }
        }
        _ => AssignTarget::Place(expr),
    }
}
