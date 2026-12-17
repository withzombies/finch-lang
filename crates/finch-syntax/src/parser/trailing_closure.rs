//! Trailing closure attachment, closure header parsing, and control-flow brace diagnostics.

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span};

use crate::ast::{CallArg, ClosureParam, Expr, ExprKind, Ident, TypeExpr};
use crate::lexer::token::{Keyword, TokenKind};

use super::Parser;

impl<'src> Parser<'src> {
    /// Returns `true` if `expr` is a valid target to receive trailing closure arguments.
    pub(crate) fn can_attach_trailing_closure(kind: &ExprKind) -> bool {
        matches!(
            kind,
            ExprKind::Ident(_)
                | ExprKind::FieldAccess { .. }
                | ExprKind::OptionalChain { .. }
                | ExprKind::Call { .. }
                | ExprKind::ImplicitMember(_)
        )
    }

    /// Parses one unlabeled trailing closure followed by zero or more labeled
    /// `label: { ... }` trailing closures, attaching them to `base`.
    ///
    /// Also diagnoses missing labels on subsequent trailing closures, e.g.
    /// `retry { fetchPage(id) } { error in error.isTransient }` (`book/calls.md:118`).
    pub(crate) fn parse_trailing_closures(&mut self, base: Expr, bag: &mut DiagnosticBag) -> Expr {
        let mut trailing_args = Vec::new();

        // First trailing closure (unlabeled)
        let first_closure = self.parse_closure_expr(bag);
        let first_span = first_closure.span;
        trailing_args.push(CallArg {
            label: None,
            value: first_closure,
            is_trailing_closure: true,
            span: first_span,
        });

        // Subsequent labeled trailing closures: `label: { ... }`
        loop {
            // Look ahead for `label: {` (even across a newline, since `label: {` cannot start a statement)
            if Self::is_label_name(self.cur_kind())
                && self.peek_nth(1).kind == TokenKind::Colon
                && self.peek_nth(2).kind == TokenKind::LBrace
            {
                let label = self.eat_label_ident().expect("checked label");
                self.bump(); // ':'
                let closure = self.parse_closure_expr(bag);
                let arg_span = label.span.merge_or_self(closure.span);
                trailing_args.push(CallArg {
                    label: Some(label),
                    value: closure,
                    is_trailing_closure: true,
                    span: arg_span,
                });
                continue;
            }

            // Reject unlabeled second trailing closure: `retry { ... } { ... }`
            if self.at(&TokenKind::LBrace)
                && (!self.cur_has_leading_newline() || self.grouping_depth > 0)
            {
                let brace_span = self.cur_span();
                bag.emit(
                    Diagnostic::error(
                        "additional trailing closure requires an external argument label",
                    )
                    .with_code("E0111")
                    .with_primary_label(brace_span, "missing label before `{`")
                    .with_help("write `label: { ... }` for every trailing closure after the first"),
                );
                let closure = self.parse_closure_expr(bag);
                let arg_span = closure.span;
                trailing_args.push(CallArg {
                    label: None,
                    value: closure,
                    is_trailing_closure: true,
                    span: arg_span,
                });
                continue;
            }

            break;
        }

        let end_span = trailing_args.last().map(|a| a.span).unwrap_or(base.span);
        let full_span = base.span.merge_or_self(end_span);

        // Merge trailing closures into an existing Call expression, or wrap in a new Call.
        match base.kind {
            ExprKind::Call {
                callee,
                type_args,
                mut args,
            } => {
                args.extend(trailing_args);
                Expr {
                    id: base.id,
                    kind: ExprKind::Call {
                        callee,
                        type_args,
                        args,
                    },
                    span: full_span,
                }
            }
            _ => Expr {
                id: self.next_id(),
                kind: ExprKind::Call {
                    callee: Box::new(base),
                    type_args: Vec::new(),
                    args: trailing_args,
                },
                span: full_span,
            },
        }
    }

    /// Parses a closure expression `{ [params [-> Ret] in] stmts... }`.
    pub(crate) fn parse_closure_expr(&mut self, bag: &mut DiagnosticBag) -> Expr {
        let start = self.cur_span();
        if self.expect(&TokenKind::LBrace, bag).is_none() {
            return Expr {
                id: self.next_id(),
                kind: ExprKind::Error,
                span: start,
            };
        }

        let (params, ret_ty) = self
            .try_parse_closure_header(bag)
            .unwrap_or_else(|| (Vec::new(), None));

        let body = self.parse_block_body_after_lbrace(start, bag);
        let span = start.merge_or_self(body.span);

        Expr {
            id: self.next_id(),
            kind: ExprKind::Closure {
                params,
                ret_ty: ret_ty.map(Box::new),
                body,
            },
            span,
        }
    }

    /// Speculatively checks if the tokens immediately inside `{` form a closure signature
    /// (`x in`, `x, y in`, `_ in`, `(a: Int) -> Bool in`). If so, consumes it through `in`.
    pub(crate) fn try_parse_closure_header(
        &mut self,
        bag: &mut DiagnosticBag,
    ) -> Option<(Vec<ClosureParam>, Option<TypeExpr>)> {
        let cp = self.checkpoint(bag);
        let mut params = Vec::new();

        if self.at(&TokenKind::LParen) {
            self.bump(); // '('
            self.grouping_depth += 1;
            if !self.at(&TokenKind::RParen) {
                loop {
                    let p_start = self.cur_span();
                    let name = match self.cur_kind() {
                        TokenKind::Ident(_) => {
                            let tok = self.bump();
                            match tok.kind {
                                TokenKind::Ident(s) => Ident::new(s, tok.span),
                                _ => unreachable!(),
                            }
                        }
                        TokenKind::Kw(Keyword::Underscore) => {
                            let tok = self.bump();
                            Ident::new("_", tok.span)
                        }
                        _ => {
                            self.restore(cp, bag);
                            return None;
                        }
                    };

                    let ty = if self.eat(&TokenKind::Colon).is_some() {
                        let diag_before = bag.len();
                        let t = self.parse_type(bag);
                        if bag.len() > diag_before {
                            self.restore(cp, bag);
                            return None;
                        }
                        Some(t)
                    } else {
                        None
                    };

                    let p_end = ty.as_ref().map(|t| t.span).unwrap_or(name.span);
                    params.push(ClosureParam {
                        name,
                        ty,
                        span: p_start.merge_or_self(p_end),
                    });

                    if self.eat(&TokenKind::Comma).is_none() {
                        break;
                    }
                    if self.at(&TokenKind::RParen) {
                        break;
                    }
                }
            }
            if self.eat(&TokenKind::RParen).is_none() {
                self.restore(cp, bag);
                return None;
            }
            self.grouping_depth = self.grouping_depth.saturating_sub(1);
        } else if matches!(
            self.cur_kind(),
            TokenKind::Ident(_) | TokenKind::Kw(Keyword::Underscore)
        ) {
            loop {
                let name = match self.cur_kind() {
                    TokenKind::Ident(_) => {
                        let tok = self.bump();
                        match tok.kind {
                            TokenKind::Ident(s) => Ident::new(s, tok.span),
                            _ => unreachable!(),
                        }
                    }
                    TokenKind::Kw(Keyword::Underscore) => {
                        let tok = self.bump();
                        Ident::new("_", tok.span)
                    }
                    _ => {
                        self.restore(cp, bag);
                        return None;
                    }
                };
                let span = name.span;
                params.push(ClosureParam {
                    name,
                    ty: None,
                    span,
                });
                if self.eat(&TokenKind::Comma).is_none() {
                    break;
                }
            }
        } else {
            return None;
        }

        let ret_ty = if self.eat(&TokenKind::Arrow).is_some() {
            let diag_before = bag.len();
            let t = self.parse_type(bag);
            if bag.len() > diag_before {
                self.restore(cp, bag);
                return None;
            }
            Some(t)
        } else {
            None
        };

        if self.eat_kw(Keyword::In).is_some() {
            Some((params, ret_ty))
        } else {
            self.restore(cp, bag);
            None
        }
    }

    /// Peeks whether the `{` at the current position begins with a closure parameter header
    /// (`{ user in ... }`, `{ _ in ... }`, `{ (x: Int) in ... }`).
    ///
    /// Used to diagnose accidental trailing closures in control-flow headers such as
    /// `if users.contains { user in user.active } { print("found") }` (`book/calls.md:152`).
    pub(crate) fn looks_like_closure_brace(&mut self, bag: &mut DiagnosticBag) -> bool {
        if !self.at(&TokenKind::LBrace) {
            return false;
        }
        let cp = self.checkpoint(bag);
        self.bump(); // '{'
        let is_closure = self.try_parse_closure_header(bag).is_some();
        self.restore(cp, bag);
        is_closure
    }

    /// Emits the targeted control-flow brace diagnostic suggesting parenthesized forms.
    pub(crate) fn emit_control_flow_trailing_closure_error(
        &self,
        keyword: &str,
        brace_span: Span,
        bag: &mut DiagnosticBag,
    ) {
        bag.emit(
            Diagnostic::error(format!(
                "trailing closure cannot appear directly in `{keyword}` header; the first `{{` starts the `{keyword}` body"
            ))
            .with_code("E0110")
            .with_primary_label(
                brace_span,
                format!("parsed as the start of the `{keyword}` body, not a trailing closure"),
            )
            .with_help(format!(
                "wrap the call in parentheses, e.g. `{keyword} (users.contains {{ ... }}) {{ ... }}`, or pass the closure inside the argument list `{keyword} users.contains({{ ... }}) {{ ... }}`"
            )),
        );
    }
}
