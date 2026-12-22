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
    /// `retry { fetchPage(id) } { error in error.isTransient }` (`guide/src/functions-and-closures.md:118`).
    pub(crate) fn parse_trailing_closures(&mut self, base: Expr, bag: &mut DiagnosticBag) -> Expr {
        let mut trailing_args = Vec::new();

        // First trailing closure (unlabeled)
        let first_closure = self.parse_closure_expr(bag);
        trailing_args.push(closure_arg(None, first_closure));

        // Subsequent labeled trailing closures: `label: { ... }`
        loop {
            // Look ahead for `label: {` (even across a newline, since `label: {` cannot start a statement)
            if self.peek_nth(1).kind == TokenKind::Colon
                && self.peek_nth(2).kind == TokenKind::LBrace
                && let Some(label) = self.eat_label_ident()
            {
                self.bump(); // ':'
                let closure = self.parse_closure_expr(bag);
                trailing_args.push(closure_arg(Some(label), closure));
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
                trailing_args.push(closure_arg(None, closure));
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
            _ => self.expr(
                ExprKind::Call {
                    callee: Box::new(base),
                    type_args: Vec::new(),
                    args: trailing_args,
                },
                full_span,
            ),
        }
    }

    /// Parses a closure expression `{ [params [-> Ret] in] stmts... }`.
    pub(crate) fn parse_closure_expr(&mut self, bag: &mut DiagnosticBag) -> Expr {
        let start = self.cur_span();
        if self.expect(&TokenKind::LBrace, bag).is_none() {
            return self.expr(ExprKind::Error, start);
        }

        let (params, ret_ty) = self
            .try_parse_closure_header(bag)
            .unwrap_or_else(|| (Vec::new(), None));
        super::check_parameter_count(bag, params.iter().map(|p| p.span));

        let body = self.parse_block_body_after_lbrace(start, bag);
        let span = start.merge_or_self(body.span);

        self.expr(
            ExprKind::Closure {
                params,
                ret_ty: ret_ty.map(Box::new),
                body,
            },
            span,
        )
    }

    /// Speculatively checks if the tokens immediately inside `{` form a closure signature
    /// (`x in`, `x, y in`, `_ in`, `(a: Int) -> Bool in`). If so, consumes it through `in`.
    pub(crate) fn try_parse_closure_header(
        &mut self,
        bag: &mut DiagnosticBag,
    ) -> Option<(Vec<ClosureParam>, Option<TypeExpr>)> {
        let cp = self.checkpoint(bag);
        let header = self.closure_header(bag);
        if header.is_none() {
            self.restore(cp, bag);
        }
        header
    }

    fn closure_header(
        &mut self,
        bag: &mut DiagnosticBag,
    ) -> Option<(Vec<ClosureParam>, Option<TypeExpr>)> {
        let mut params = Vec::new();
        if self.eat(&TokenKind::LParen).is_some() {
            self.grouping_depth += 1;
            if !self.at(&TokenKind::RParen) {
                loop {
                    let name = self.eat_closure_param()?;
                    let ty = match self.eat(&TokenKind::Colon) {
                        Some(_) => Some(self.parse_valid_type(bag)?),
                        None => None,
                    };
                    let end = ty.as_ref().map_or(name.span, |t| t.span);
                    let span = name.span.merge_or_self(end);
                    params.push(ClosureParam { name, ty, span });
                    if !self.eat_comma_in_parens() {
                        break;
                    }
                }
            }
            self.eat(&TokenKind::RParen)?;
            self.grouping_depth = self.grouping_depth.saturating_sub(1);
        } else {
            loop {
                let name = self.eat_closure_param()?;
                let span = name.span;
                let ty = None;
                params.push(ClosureParam { name, ty, span });
                if self.eat(&TokenKind::Comma).is_none() {
                    break;
                }
            }
        }
        let ret_ty = match self.eat(&TokenKind::Arrow) {
            Some(_) => Some(self.parse_valid_type(bag)?),
            None => None,
        };
        self.eat_kw(Keyword::In)?;
        Some((params, ret_ty))
    }

    fn eat_closure_param(&mut self) -> Option<Ident> {
        match self.eat_kw(Keyword::Underscore) {
            Some(span) => Some(Ident::new("_", span)),
            None => self.eat_ident(),
        }
    }

    /// A type, or `None` if it has an error.
    fn parse_valid_type(&mut self, bag: &mut DiagnosticBag) -> Option<TypeExpr> {
        let before = bag.len();
        let ty = self.parse_type(bag);
        (bag.len() == before).then_some(ty)
    }

    /// Peeks whether the `{` at the current position begins with a closure parameter header
    /// (`{ user in ... }`, `{ _ in ... }`, `{ (x: Int) in ... }`).
    ///
    /// Used to diagnose accidental trailing closures in control-flow headers such as
    /// `if users.contains { user in user.active } { print("found") }` (`guide/src/functions-and-closures.md:152`).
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

fn closure_arg(label: Option<Ident>, closure: Expr) -> CallArg {
    let start = label.as_ref().map_or(closure.span, |l| l.span);
    CallArg {
        label,
        move_span: None,
        span: start.merge_or_self(closure.span),
        value: closure,
        is_trailing_closure: true,
    }
}
