//! Pratt operator-precedence expression parser, calls, method selectors,
//! optional chaining vs grouped propagation, `if`, `match`, and `#expect`.

use finch_diagnostics::{BytePos, Diagnostic, DiagnosticBag, Span, Suggestion};

use crate::ast::{
    BinaryOp, CallArg, Expr, ExprKind, Ident, IfCondition, MatchArm, OptionalMember, Pattern,
    PatternKind, SelectorLabel, StringPart, TupleElem, TypeExpr, UnaryOp,
};
use crate::lexer::token::{Keyword, TokenKind};

use super::Parser;

impl<'src> Parser<'src> {
    /// Parses a full expression with trailing closures enabled.
    pub fn parse_expr(&mut self, bag: &mut DiagnosticBag) -> Expr {
        self.parse_expr_bp(0, bag)
    }

    /// Parses an expression with trailing closures disabled (outer `if`/`while`/`for`/`match` headers).
    pub(crate) fn parse_expr_no_trailing_closure(&mut self, bag: &mut DiagnosticBag) -> Expr {
        let prev = self.allow_trailing_closure;
        self.allow_trailing_closure = false;
        let expr = self.parse_expr_bp(0, bag);
        self.allow_trailing_closure = prev;
        expr
    }

    /// Core Pratt precedence-climbing expression parser.
    pub(crate) fn parse_expr_bp(&mut self, min_bp: u8, bag: &mut DiagnosticBag) -> Expr {
        let Some(parent) = self.enter(bag) else {
            return Expr {
                id: self.next_id(),
                kind: ExprKind::Error,
                span: self.cur_span(),
            };
        };
        let result = self.parse_expr_bp_inner(min_bp, bag);
        self.leave(parent);
        result
    }

    fn parse_expr_bp_inner(&mut self, min_bp: u8, bag: &mut DiagnosticBag) -> Expr {
        self.skip_stray_doc_comments();
        let mut lhs = self.parse_prefix(bag);

        loop {
            let before_docs = self.pos;
            self.skip_stray_doc_comments();

            // Stop infix continuation if a newline terminates the statement at block level.
            if self.newline_breaks_expr() {
                self.pos = before_docs;
                break;
            }

            let Some((op, l_bp, r_bp)) = infix_binding_power(self.cur_kind()) else {
                self.pos = before_docs;
                break;
            };

            if l_bp < min_bp {
                self.pos = before_docs;
                break;
            }

            let operator = self.bump().span;
            let rhs = self.parse_expr_bp(r_bp, bag);
            self.wrap_node(operator, bag);
            let span = lhs.span.merge_or_self(rhs.span);
            lhs = Expr {
                id: self.next_id(),
                kind: ExprKind::Binary {
                    op,
                    lhs: Box::new(lhs),
                    rhs: Box::new(rhs),
                },
                span,
            };
        }

        lhs
    }

    fn parse_prefix(&mut self, bag: &mut DiagnosticBag) -> Expr {
        let start = self.cur_span();
        match self.cur_kind() {
            TokenKind::Minus => {
                self.bump();
                let operand = self.parse_expr_bp(80, bag);
                let span = start.merge_or_self(operand.span);
                Expr {
                    id: self.next_id(),
                    kind: ExprKind::Unary {
                        op: UnaryOp::Neg,
                        operand: Box::new(operand),
                    },
                    span,
                }
            }
            TokenKind::Bang => {
                self.bump();
                let operand = self.parse_expr_bp(80, bag);
                let span = start.merge_or_self(operand.span);
                Expr {
                    id: self.next_id(),
                    kind: ExprKind::Unary {
                        op: UnaryOp::Not,
                        operand: Box::new(operand),
                    },
                    span,
                }
            }
            TokenKind::Tilde => {
                self.bump();
                let operand = self.parse_expr_bp(80, bag);
                let span = start.merge_or_self(operand.span);
                Expr {
                    id: self.next_id(),
                    kind: ExprKind::Unary {
                        op: UnaryOp::BitNot,
                        operand: Box::new(operand),
                    },
                    span,
                }
            }
            _ => {
                let primary = self.parse_primary(bag);
                self.parse_postfix(primary, bag)
            }
        }
    }

    fn parse_primary(&mut self, bag: &mut DiagnosticBag) -> Expr {
        let start = self.cur_span();
        match self.cur_kind().clone() {
            TokenKind::IntLit { raw, value, base } => {
                let span = self.bump().span;
                Expr {
                    id: self.next_id(),
                    kind: ExprKind::IntLit { raw, value, base },
                    span,
                }
            }
            TokenKind::FloatLit { raw } => {
                let span = self.bump().span;
                Expr {
                    id: self.next_id(),
                    kind: ExprKind::FloatLit { raw },
                    span,
                }
            }
            TokenKind::Kw(Keyword::True) => {
                let span = self.bump().span;
                Expr {
                    id: self.next_id(),
                    kind: ExprKind::BoolLit(true),
                    span,
                }
            }
            TokenKind::Kw(Keyword::False) => {
                let span = self.bump().span;
                Expr {
                    id: self.next_id(),
                    kind: ExprKind::BoolLit(false),
                    span,
                }
            }
            TokenKind::Kw(Keyword::Nil) => {
                let span = self.bump().span;
                Expr {
                    id: self.next_id(),
                    kind: ExprKind::NilLit,
                    span,
                }
            }
            TokenKind::StringLit(s) => {
                let span = self.bump().span;
                Expr {
                    id: self.next_id(),
                    kind: ExprKind::StringLit(s),
                    span,
                }
            }
            TokenKind::StringStart => self.parse_interpolated_string(bag),
            TokenKind::Ident(name) => {
                if self.at_move_marker() && !self.peek_nth(1).has_leading_newline {
                    bag.emit(
                        Diagnostic::error("`move` is only allowed on a call argument")
                            .with_code("E0113")
                            .with_primary_label(self.cur_span(), "unexpected `move`")
                            .with_help("place the marker after any argument label, as in `submit(job: move batch)`"),
                    );
                }
                let span = self.bump().span;
                Expr {
                    id: self.next_id(),
                    kind: ExprKind::Ident(Ident::new(name, span)),
                    span,
                }
            }
            TokenKind::Kw(Keyword::SelfLower) => {
                let span = self.bump().span;
                Expr {
                    id: self.next_id(),
                    kind: ExprKind::SelfVal,
                    span,
                }
            }
            TokenKind::Kw(Keyword::SelfUpper) => {
                let span = self.bump().span;
                Expr {
                    id: self.next_id(),
                    kind: ExprKind::SelfType,
                    span,
                }
            }
            TokenKind::Kw(Keyword::Underscore) => {
                let span = self.bump().span;
                Expr {
                    id: self.next_id(),
                    kind: ExprKind::Wildcard,
                    span,
                }
            }
            TokenKind::Dot => {
                self.bump();
                match self.expect_ident(bag) {
                    Some(member) => {
                        let span = start.merge_or_self(member.span);
                        Expr {
                            id: self.next_id(),
                            kind: ExprKind::ImplicitMember(member),
                            span,
                        }
                    }
                    None => Expr {
                        id: self.next_id(),
                        kind: ExprKind::Error,
                        span: start,
                    },
                }
            }
            TokenKind::LParen => self.parse_paren_or_tuple_expr(bag),
            TokenKind::LBracket => self.parse_array_or_dict_expr(bag),
            TokenKind::LBrace => self.parse_closure_expr(bag),
            TokenKind::Kw(Keyword::If) => self.parse_if_expr(bag),
            TokenKind::Kw(Keyword::Match) => self.parse_match_expr(bag),
            TokenKind::Hash => self.parse_hash_expr(bag),
            other => {
                bag.emit(
                    Diagnostic::error(format!("expected expression, found {}", other.describe()))
                        .with_code("E0106")
                        .with_primary_label(start, "expected expression"),
                );
                Expr {
                    id: self.next_id(),
                    kind: ExprKind::Error,
                    span: start,
                }
            }
        }
    }

    fn parse_interpolated_string(&mut self, bag: &mut DiagnosticBag) -> Expr {
        let start = self.bump().span; // StringStart
        let mut parts = Vec::new();
        let prev_allow = self.allow_trailing_closure;
        self.allow_trailing_closure = true;

        while !self.at(&TokenKind::StringEnd) && !self.at_eof() {
            match self.cur_kind().clone() {
                TokenKind::StringSegment(s) => {
                    self.bump();
                    parts.push(StringPart::Literal(s));
                }
                TokenKind::FieldStart => {
                    self.grouping_depth += 1;
                    parts.push(StringPart::Formatted(Box::new(
                        self.parse_format_field(bag),
                    )));
                    self.grouping_depth = self.grouping_depth.saturating_sub(1);
                }
                TokenKind::InterpStart => {
                    self.bump();
                    self.grouping_depth += 1;
                    let expr = self.parse_expr(bag);
                    parts.push(StringPart::Expr(expr));
                    self.expect(&TokenKind::InterpEnd, bag);
                    self.grouping_depth = self.grouping_depth.saturating_sub(1);
                }
                _ => {
                    let span = self.cur_span();
                    bag.emit(
                        Diagnostic::error("malformed string interpolation")
                            .with_code("E0106")
                            .with_primary_label(span, "unexpected token in interpolated string"),
                    );
                    self.bump();
                }
            }
        }

        self.allow_trailing_closure = prev_allow;
        let end = self
            .eat(&TokenKind::StringEnd)
            .unwrap_or_else(|| self.cur_span());
        Expr {
            id: self.next_id(),
            kind: ExprKind::InterpolatedString(parts),
            span: start.merge_or_self(end),
        }
    }

    /// Parses `()`, `(expr)` (as `Grouped`), `(a, b)`, or `(low: a, high: b)`.
    fn parse_paren_or_tuple_expr(&mut self, bag: &mut DiagnosticBag) -> Expr {
        let start = self.bump().span; // '('
        self.grouping_depth += 1;
        let prev_allow = self.allow_trailing_closure;
        self.allow_trailing_closure = true;

        if let Some(end) = self.eat(&TokenKind::RParen) {
            self.grouping_depth = self.grouping_depth.saturating_sub(1);
            self.allow_trailing_closure = prev_allow;
            return Expr {
                id: self.next_id(),
                kind: ExprKind::Tuple(Vec::new()),
                span: start.merge_or_self(end),
            };
        }

        let mut elems = Vec::new();
        let mut has_comma = false;
        let mut has_label = false;

        loop {
            let elem_start = self.cur_span();
            let label = if self.peek_nth(1).kind == TokenKind::Colon
                && let Some(lbl) = self.eat_label_ident()
            {
                self.bump(); // ':'
                has_label = true;
                Some(lbl)
            } else {
                None
            };

            let value = self.parse_expr(bag);
            let elem_span = elem_start.merge_or_self(value.span);
            elems.push(TupleElem {
                label,
                value,
                span: elem_span,
            });

            if self.eat(&TokenKind::Comma).is_some() {
                has_comma = true;
                if self.at(&TokenKind::RParen) {
                    break;
                }
            } else {
                break;
            }
        }

        let end = self
            .expect(&TokenKind::RParen, bag)
            .unwrap_or_else(|| self.cur_span());
        self.grouping_depth = self.grouping_depth.saturating_sub(1);
        self.allow_trailing_closure = prev_allow;

        if elems.len() == 1
            && !has_comma
            && !has_label
            && let Some(inner_elem) = elems.pop()
        {
            Expr {
                id: self.next_id(),
                kind: ExprKind::Grouped(Box::new(inner_elem.value)),
                span: start.merge_or_self(end),
            }
        } else {
            Expr {
                id: self.next_id(),
                kind: ExprKind::Tuple(elems),
                span: start.merge_or_self(end),
            }
        }
    }

    /// Parses `[]`, `[:]`, `[a, b, c]`, or `["a": 1, "b": 2]`.
    fn parse_array_or_dict_expr(&mut self, bag: &mut DiagnosticBag) -> Expr {
        let start = self.bump().span; // '['
        self.grouping_depth += 1;
        let prev_allow = self.allow_trailing_closure;
        self.allow_trailing_closure = true;

        // Empty array `[]`
        if let Some(end) = self.eat(&TokenKind::RBracket) {
            self.grouping_depth = self.grouping_depth.saturating_sub(1);
            self.allow_trailing_closure = prev_allow;
            return Expr {
                id: self.next_id(),
                kind: ExprKind::ArrayLit(Vec::new()),
                span: start.merge_or_self(end),
            };
        }

        // Empty dictionary `[:]`
        if self.eat(&TokenKind::Colon).is_some() {
            let end = self
                .expect(&TokenKind::RBracket, bag)
                .unwrap_or_else(|| self.cur_span());
            self.grouping_depth = self.grouping_depth.saturating_sub(1);
            self.allow_trailing_closure = prev_allow;
            return Expr {
                id: self.next_id(),
                kind: ExprKind::DictLit(Vec::new()),
                span: start.merge_or_self(end),
            };
        }

        let first = self.parse_expr(bag);

        // Dictionary literal `[k: v, ...]`
        if self.eat(&TokenKind::Colon).is_some() {
            let first_val = self.parse_expr(bag);
            let mut entries = vec![(first, first_val)];

            while self.eat(&TokenKind::Comma).is_some() {
                if self.at(&TokenKind::RBracket) {
                    break;
                }
                let k = self.parse_expr(bag);
                self.expect(&TokenKind::Colon, bag);
                let v = self.parse_expr(bag);
                entries.push((k, v));
            }

            let end = self
                .expect(&TokenKind::RBracket, bag)
                .unwrap_or_else(|| self.cur_span());
            self.grouping_depth = self.grouping_depth.saturating_sub(1);
            self.allow_trailing_closure = prev_allow;
            return Expr {
                id: self.next_id(),
                kind: ExprKind::DictLit(entries),
                span: start.merge_or_self(end),
            };
        }

        // Array literal `[e1, e2, ...]`
        let mut elems = vec![first];
        while self.eat(&TokenKind::Comma).is_some() {
            if self.at(&TokenKind::RBracket) {
                break;
            }
            elems.push(self.parse_expr(bag));
        }

        let end = self
            .expect(&TokenKind::RBracket, bag)
            .unwrap_or_else(|| self.cur_span());
        self.grouping_depth = self.grouping_depth.saturating_sub(1);
        self.allow_trailing_closure = prev_allow;
        Expr {
            id: self.next_id(),
            kind: ExprKind::ArrayLit(elems),
            span: start.merge_or_self(end),
        }
    }

    /// Parses postfix chains: `.field`, `.0`, `?.field`, `<T>(args)`, `(args)`,
    /// selectors `(for:)`, `[index]`, `{ ... } label: { ... }`, `?`, `!`.
    fn parse_postfix(&mut self, mut expr: Expr, bag: &mut DiagnosticBag) -> Expr {
        let mut suffix = None;
        loop {
            if let Some(previous) = suffix {
                self.wrap_node(previous, bag);
            }
            suffix = Some(self.cur_span());
            let before_docs = self.pos;
            self.skip_stray_doc_comments();

            // Member access `.field` or tuple index `.0` (allowed across newlines!)
            if self.at(&TokenKind::Dot) {
                // Enforce `guide/src/error-handling.md`: parentheses required around `expr?` before `.member`
                if matches!(expr.kind, ExprKind::Propagate(_)) {
                    let dot_span = self.cur_span();
                    bag.emit(
                        Diagnostic::error(
                            "parentheses are required around a propagated expression before member access",
                        )
                        .with_code("E0112")
                        .with_primary_label(
                            dot_span,
                            "cannot access member directly on `?` without parentheses",
                        )
                        .with_help(
                            "write `(expr?).member` for member access after error propagation, or `expr?.member` for optional chaining",
                        ),
                    );
                }

                self.bump(); // '.'
                expr = self.parse_dot_member(expr, bag);
                continue;
            }

            // Optional chaining `?.member` (allowed across newlines!)
            if self.at(&TokenKind::QuestionDot) {
                self.bump(); // '?.'
                expr = self.parse_optional_chain_member(expr, bag);
                continue;
            }

            // Remaining postfix operators do NOT cross statement-terminating newlines
            if self.saw_newline_since_prev_non_doc() && self.grouping_depth == 0 {
                self.pos = before_docs;
                break;
            }

            // Speculative generic call arguments `foo<T, U>(...)` or type specialization `Result<Int, Never>.ok`
            if self.at(&TokenKind::Lt)
                && matches!(
                    expr.kind,
                    ExprKind::Ident(_)
                        | ExprKind::FieldAccess { .. }
                        | ExprKind::OptionalChain { .. }
                )
                && let Some((type_args, gt_span)) = self.try_parse_expr_type_args(bag)
            {
                if self.at(&TokenKind::LParen) {
                    expr = self.parse_call(expr, type_args, bag);
                    continue;
                }
                if self.allow_trailing_closure && self.at(&TokenKind::LBrace) {
                    let span = expr.span.merge_or_self(gt_span);
                    let call = Expr {
                        id: self.next_id(),
                        kind: ExprKind::Call {
                            callee: Box::new(expr),
                            type_args,
                            args: Vec::new(),
                        },
                        span,
                    };
                    expr = self.parse_trailing_closures(call, bag);
                    continue;
                }
                // Followed by `.` (e.g. `Result<Int, Never>.ok(42)`): distinct from a zero-arg call.
                let span = expr.span.merge_or_self(gt_span);
                expr = Expr {
                    id: self.next_id(),
                    kind: ExprKind::TypeApply {
                        target: Box::new(expr),
                        type_args,
                    },
                    span,
                };
                continue;
            }

            if self.at(&TokenKind::LParen) {
                // Inspect the suffix before moving the receiver. Cloning a
                // receiver here copies the entire chain for each new call.
                expr = match expr.kind {
                    ExprKind::Ident(name) if self.at_selector_labels() => {
                        self.parse_selector(None, name, expr.span)
                    }
                    ExprKind::FieldAccess { receiver, field } if self.at_selector_labels() => {
                        self.parse_selector(Some(receiver), field, expr.span)
                    }
                    _ => self.parse_call(expr, Vec::new(), bag),
                };
                continue;
            }

            // Trailing closure(s): `items.map { ... }` or `retry(attempts: 3) { ... } when: { ... }`
            if self.allow_trailing_closure
                && self.at(&TokenKind::LBrace)
                && Self::can_attach_trailing_closure(&expr.kind)
            {
                expr = self.parse_trailing_closures(expr, bag);
                continue;
            }

            // Subscript `receiver[index]`
            if self.at(&TokenKind::LBracket) {
                self.bump(); // '['
                self.grouping_depth += 1;
                let prev_allow = self.allow_trailing_closure;
                self.allow_trailing_closure = true;
                let index = self.parse_expr(bag);
                let end = self
                    .expect(&TokenKind::RBracket, bag)
                    .unwrap_or_else(|| self.cur_span());
                self.grouping_depth = self.grouping_depth.saturating_sub(1);
                self.allow_trailing_closure = prev_allow;
                let span = expr.span.merge_or_self(end);
                expr = Expr {
                    id: self.next_id(),
                    kind: ExprKind::Index {
                        receiver: Box::new(expr),
                        index: Box::new(index),
                    },
                    span,
                };
                continue;
            }

            // Postfix error propagation `expr?`
            if self.at(&TokenKind::Question) {
                let q_span = self.bump().span;
                let span = expr.span.merge_or_self(q_span);
                expr = Expr {
                    id: self.next_id(),
                    kind: ExprKind::Propagate(Box::new(expr)),
                    span,
                };
                continue;
            }

            // Postfix force-unwrap `expr!` (must NOT have leading whitespace!)
            if self.at(&TokenKind::Bang) && !self.cur_has_leading_whitespace() {
                let b_span = self.bump().span;
                let span = expr.span.merge_or_self(b_span);
                expr = Expr {
                    id: self.next_id(),
                    kind: ExprKind::ForceUnwrap(Box::new(expr)),
                    span,
                };
                continue;
            }

            self.pos = before_docs;
            break;
        }

        expr
    }

    // After a dot there is no type ambiguity with an existential `any Trait`.
    fn expect_member_name(&mut self, bag: &mut DiagnosticBag) -> Option<Ident> {
        if let Some(span) = self.eat_kw(Keyword::Any) {
            return Some(Ident::new("any", span));
        }
        self.expect_ident(bag)
    }

    // The lexer accepts integers up to u128. A failed conversion to the AST's
    // u32 index must never turn an invalid position into a different field.
    fn tuple_projection(
        &mut self,
        receiver: Expr,
        index: Option<u32>,
        index_span: Span,
        optional: bool,
        bag: &mut DiagnosticBag,
    ) -> Expr {
        let span = receiver.span.merge_or_self(index_span);
        let kind = match index {
            Some(index) if optional => ExprKind::OptionalChain {
                receiver: Box::new(receiver),
                member: OptionalMember::TupleIndex {
                    index,
                    span: index_span,
                },
            },
            Some(index) => ExprKind::TupleIndex {
                receiver: Box::new(receiver),
                index,
                index_span,
            },
            None => {
                bag.emit(
                    Diagnostic::error("tuple index is too large")
                        .with_code("E0127")
                        .with_primary_label(index_span, "this position exceeds the largest possible tuple index")
                        .with_help("tuple positions start at zero. Use an existing position or destructure the tuple"),
                );
                ExprKind::Error
            }
        };
        Expr {
            id: self.next_id(),
            kind,
            span,
        }
    }

    fn parse_dot_member(&mut self, receiver: Expr, bag: &mut DiagnosticBag) -> Expr {
        match self.cur_kind().clone() {
            TokenKind::IntLit { value, .. } => {
                let idx_span = self.bump().span;
                self.tuple_projection(receiver, u32::try_from(value).ok(), idx_span, false, bag)
            }
            // Support chained tuple indexing like `nested.0.1` where `0.1` lexed as a float
            TokenKind::FloatLit { raw } if raw.chars().all(|c| c.is_ascii_digit() || c == '.') => {
                let tok_span = self.bump().span;
                let mut cur_expr = receiver;
                let mut offset = tok_span.start.0;
                for part in raw.split('.') {
                    let part_len = part.len() as u32;
                    let part_span =
                        Span::new(tok_span.file, BytePos(offset), BytePos(offset + part_len));
                    cur_expr =
                        self.tuple_projection(cur_expr, part.parse().ok(), part_span, false, bag);
                    offset += part_len + 1; // skip '.'
                }
                cur_expr
            }
            _ => match self.expect_member_name(bag) {
                Some(field) => {
                    let span = receiver.span.merge_or_self(field.span);
                    Expr {
                        id: self.next_id(),
                        kind: ExprKind::FieldAccess {
                            receiver: Box::new(receiver),
                            field,
                        },
                        span,
                    }
                }
                None => receiver,
            },
        }
    }

    fn parse_optional_chain_member(&mut self, receiver: Expr, bag: &mut DiagnosticBag) -> Expr {
        match self.cur_kind().clone() {
            TokenKind::IntLit { value, .. } => {
                let idx_span = self.bump().span;
                self.tuple_projection(receiver, u32::try_from(value).ok(), idx_span, true, bag)
            }
            _ => match self.expect_member_name(bag) {
                Some(field) => {
                    let span = receiver.span.merge_or_self(field.span);
                    Expr {
                        id: self.next_id(),
                        kind: ExprKind::OptionalChain {
                            receiver: Box::new(receiver),
                            member: OptionalMember::Field(field),
                        },
                        span,
                    }
                }
                None => receiver,
            },
        }
    }

    /// Speculatively tries to parse `<Type1, Type2>` followed immediately by `(`, `{`, or `.`.
    fn try_parse_expr_type_args(
        &mut self,
        bag: &mut DiagnosticBag,
    ) -> Option<(Vec<TypeExpr>, Span)> {
        let cp = self.checkpoint(bag);
        let (args, gt_span) = self.parse_type_arg_list(bag);
        if bag.len() > cp.diag_len || args.is_empty() {
            self.restore(cp, bag);
            return None;
        }
        let valid_follower = self.at(&TokenKind::LParen)
            || self.at(&TokenKind::Dot)
            || (self.allow_trailing_closure && self.at(&TokenKind::LBrace));
        if valid_follower {
            Some((args, gt_span))
        } else {
            self.restore(cp, bag);
            None
        }
    }

    fn parse_call(
        &mut self,
        callee: Expr,
        type_args: Vec<TypeExpr>,
        bag: &mut DiagnosticBag,
    ) -> Expr {
        let (args, end) = self.parse_call_arg_list(bag);
        let span = callee.span.merge_or_self(end);
        Expr {
            id: self.next_id(),
            kind: ExprKind::Call {
                callee: Box::new(callee),
                type_args,
                args,
            },
            span,
        }
    }

    /// A selector has one or more labels, each immediately followed by a
    /// colon, then `)`. An ordinary labeled call has a value after the colon.
    fn at_selector_labels(&self) -> bool {
        let mut idx = 1; // skip '('
        loop {
            let label = &self.peek_nth(idx).kind;
            if !(Self::is_label_name(label) || matches!(label, TokenKind::Kw(Keyword::Underscore)))
                || self.peek_nth(idx + 1).kind != TokenKind::Colon
            {
                return false;
            }
            idx += 2;
            if self.peek_nth(idx).kind == TokenKind::RParen {
                return true;
            }
        }
    }

    /// Consume the selector recognized by `at_selector_labels`.
    fn parse_selector(&mut self, receiver: Option<Box<Expr>>, name: Ident, start: Span) -> Expr {
        self.bump(); // '('
        let mut labels = Vec::new();
        loop {
            if let Some(span) = self.eat_kw(Keyword::Underscore) {
                labels.push(SelectorLabel::Unnamed(span));
            } else if let Some(label) = self.eat_label_ident() {
                labels.push(SelectorLabel::Named(label));
            } else {
                break;
            }
            self.bump(); // ':'
        }
        let end = self.bump().span; // ')'
        Expr {
            id: self.next_id(),
            kind: ExprKind::MethodSelector {
                receiver,
                name,
                labels,
            },
            span: start.merge_or_self(end),
        }
    }

    /// A bare `move`, a label `move:` and a call `move(x)` all remain ordinary
    /// identifiers. Recognize invalid operands like `self.field` for diagnostics.
    fn at_move_marker(&self) -> bool {
        matches!(self.cur_kind(), TokenKind::Ident(name) if name == "move")
            && matches!(
                self.peek_nth(1).kind,
                TokenKind::Ident(_)
                    | TokenKind::Kw(
                        Keyword::SelfLower
                            | Keyword::SelfUpper
                            | Keyword::True
                            | Keyword::False
                            | Keyword::Nil
                            | Keyword::Underscore
                    )
                    | TokenKind::IntLit { .. }
                    | TokenKind::FloatLit { .. }
                    | TokenKind::StringLit(_)
                    | TokenKind::StringStart
            )
    }

    fn parse_call_arg_list(&mut self, bag: &mut DiagnosticBag) -> (Vec<CallArg>, Span) {
        self.bump(); // '('
        self.grouping_depth += 1;
        let prev_allow = self.allow_trailing_closure;
        self.allow_trailing_closure = true;

        let mut args = Vec::new();
        if !self.at(&TokenKind::RParen) && !self.at_eof() {
            loop {
                let arg_start = self.cur_span();
                let label = if self.peek_nth(1).kind == TokenKind::Colon
                    && let Some(lbl) = self.eat_label_ident()
                {
                    self.bump(); // ':'
                    Some(lbl)
                } else {
                    None
                };

                let move_span = self.at_move_marker().then(|| self.bump().span);
                let value = self.parse_expr(bag);
                if let Some(marker) = move_span
                    && !matches!(&value.kind, ExprKind::Ident(_))
                {
                    bag.emit(
                        Diagnostic::error("`move` requires a whole local name or parameter")
                            .with_code("E0113")
                            .with_primary_label(
                                marker.merge_or_self(value.span),
                                "cannot move this expression",
                            )
                            .with_help("pass a name, as in `submit(job: move batch)`"),
                    );
                }
                let arg_span = arg_start.merge_or_self(value.span);
                args.push(CallArg {
                    label,
                    move_span,
                    value,
                    is_trailing_closure: false,
                    span: arg_span,
                });

                if self.eat(&TokenKind::Comma).is_none() {
                    break;
                }
                if self.at(&TokenKind::RParen) {
                    break;
                }
            }
        }

        let end = self
            .expect(&TokenKind::RParen, bag)
            .unwrap_or_else(|| self.cur_span());
        self.grouping_depth = self.grouping_depth.saturating_sub(1);
        self.allow_trailing_closure = prev_allow;
        (args, end)
    }

    /// Parses `if <conditions> { ... } [else if ... | else { ... }]`.
    pub(crate) fn parse_if_expr(&mut self, bag: &mut DiagnosticBag) -> Expr {
        let Some(parent) = self.enter(bag) else {
            return Expr {
                id: self.next_id(),
                kind: ExprKind::Error,
                span: self.cur_span(),
            };
        };
        let result = self.parse_if_expr_inner(bag);
        self.leave(parent);
        result
    }

    fn parse_if_expr_inner(&mut self, bag: &mut DiagnosticBag) -> Expr {
        let start = self.bump().span; // 'if'
        let conditions = self.parse_condition_list(bag);
        let then_branch = self.parse_control_flow_block("if", bag);

        let else_branch = if self.eat_kw(Keyword::Else).is_some() {
            if self.at_kw(Keyword::If) {
                Some(Box::new(self.parse_if_expr(bag)))
            } else {
                let b = self.parse_block(bag);
                let span = b.span;
                Some(Box::new(Expr {
                    id: self.next_id(),
                    kind: ExprKind::Block(b),
                    span,
                }))
            }
        } else {
            None
        };

        let end = else_branch
            .as_ref()
            .map(|e| e.span)
            .unwrap_or(then_branch.span);
        Expr {
            id: self.next_id(),
            kind: ExprKind::If {
                conditions,
                then_branch,
                else_branch,
            },
            span: start.merge_or_self(end),
        }
    }

    /// Parses comma-separated conditions for `if`, `guard`, and `while`,
    /// supporting `let x = expr`, shorthand `let x`, `case pat = expr`, and boolean `expr`.
    pub(crate) fn parse_condition_list(&mut self, bag: &mut DiagnosticBag) -> Vec<IfCondition> {
        let mut conds = Vec::new();
        loop {
            let cond_start = self.cur_span();
            if self.eat_kw(Keyword::Let).is_some() {
                if self.at(&TokenKind::LParen) {
                    conds.push(self.recover_tuple_condition(cond_start, bag));
                    if self.eat(&TokenKind::Comma).is_none() {
                        break;
                    }
                    continue;
                }
                let Some(name) = self.expect_ident(bag) else {
                    break;
                };
                let ty = if self.eat(&TokenKind::Colon).is_some() {
                    Some(self.parse_type(bag))
                } else {
                    None
                };
                let value = if self.eat(&TokenKind::Eq).is_some() {
                    Some(self.parse_expr_no_trailing_closure(bag))
                } else {
                    None
                };
                let end = value
                    .as_ref()
                    .map(|v| v.span)
                    .or_else(|| ty.as_ref().map(|t| t.span))
                    .unwrap_or(name.span);
                conds.push(IfCondition::Let {
                    name,
                    ty,
                    value,
                    span: cond_start.merge_or_self(end),
                });
            } else if self.eat_kw(Keyword::Case).is_some() {
                let pattern = self.parse_pattern(bag);
                self.expect(&TokenKind::Eq, bag);
                let value = self.parse_expr_no_trailing_closure(bag);
                let span = cond_start.merge_or_self(value.span);
                conds.push(IfCondition::Case {
                    pattern,
                    value,
                    span,
                });
            } else {
                let expr = self.parse_expr_no_trailing_closure(bag);
                conds.push(IfCondition::Expr(expr));
            }

            if self.eat(&TokenKind::Comma).is_none() {
                break;
            }
        }
        conds
    }

    /// Read `if let (a, b) = pair()` as the pattern it stands for, so that
    /// the body still sees both names.
    fn recover_tuple_condition(&mut self, start: Span, bag: &mut DiagnosticBag) -> IfCondition {
        let tuple = self.parse_pattern_with_let(true, bag);
        bag.emit(
            Diagnostic::error("`let` in a condition binds one name")
                .with_code("E0100")
                .with_primary_label(tuple.span, "tuple pattern needs `case let`")
                .with_help("write `case let .some((a, b)) = value`"),
        );
        let pattern = Pattern {
            id: self.next_id(),
            span: tuple.span,
            kind: PatternKind::EnumCase {
                path: None,
                case_name: Ident::new("some", tuple.span),
                args: vec![tuple],
                has_leading_let: true,
            },
        };
        self.expect(&TokenKind::Eq, bag);
        let value = self.parse_expr_no_trailing_closure(bag);
        let span = start.merge_or_self(value.span);
        IfCondition::Case {
            pattern,
            value,
            span,
        }
    }

    /// Parses `match <subject> { case <pat> [if <guard>] => <body> ... }`.
    pub(crate) fn parse_match_expr(&mut self, bag: &mut DiagnosticBag) -> Expr {
        let start = self.bump().span; // 'match'
        let subject = self.parse_expr_no_trailing_closure(bag);

        // Detect accidental trailing closure `{ ident in ... }` before `{ case ... }`
        if self.looks_like_closure_brace(bag) {
            let brace_span = self.cur_span();
            self.emit_control_flow_trailing_closure_error("match", brace_span, bag);
            let _ = self.parse_closure_expr(bag);
        }

        if self.expect(&TokenKind::LBrace, bag).is_none() {
            return Expr {
                id: self.next_id(),
                kind: ExprKind::Match {
                    subject: Box::new(subject),
                    arms: Vec::new(),
                },
                span: start,
            };
        }

        let prev_depth = self.grouping_depth;
        let prev_allow = self.allow_trailing_closure;
        self.grouping_depth = 0;
        self.allow_trailing_closure = true;

        let mut arms = Vec::new();
        while !self.at(&TokenKind::RBrace) && !self.at_eof() {
            self.eat_separators();
            self.skip_stray_doc_comments();
            if self.at(&TokenKind::RBrace) || self.at_eof() {
                break;
            }

            let arm_start = self.cur_span();
            let misplaced_else = self.at_match_else();
            let pattern = if misplaced_else {
                let span = self.bump().span;
                bag.emit(
                    Diagnostic::error("a match fallback must start with `case _`")
                        .with_code("E0100")
                        .with_primary_label(span, "`else` cannot start a match arm")
                        .with_suggestion(Suggestion::replace(
                            span,
                            "case _",
                            "use `case _ =>` to match all remaining values",
                        )),
                );
                Pattern {
                    id: self.next_id(),
                    kind: PatternKind::Error,
                    span,
                }
            } else {
                if self.expect_kw(Keyword::Case, bag).is_none() {
                    self.skip_invalid_match_arm();
                    continue;
                }
                let pattern = self.parse_pattern(bag);
                if let Some(error) = self.match_range_error(&pattern) {
                    bag.emit(error);
                    self.skip_invalid_match_arm();
                    continue;
                }
                pattern
            };
            let guard = if self.eat_kw(Keyword::If).is_some() {
                Some(self.parse_expr(bag))
            } else {
                None
            };

            self.expect(&TokenKind::FatArrow, bag);
            let body = self.parse_arm_body(bag);
            let arm_span = arm_start.merge_or_self(body.span);

            // Optional `,` or `;` between arms.
            self.eat(&TokenKind::Comma);
            self.eat_separators();
            // Exhaustiveness treats an error pattern as a wildcard. Keep a
            // final fallback to avoid a spurious missing-case error, but
            // never let a misplaced `else` hide subsequent valid arms.
            if misplaced_else && !self.at(&TokenKind::RBrace) {
                continue;
            }
            arms.push(MatchArm {
                id: self.next_id(),
                pattern,
                guard,
                body,
                span: arm_span,
            });
        }

        let end = self
            .expect(&TokenKind::RBrace, bag)
            .unwrap_or_else(|| self.cur_span());
        self.grouping_depth = prev_depth;
        self.allow_trailing_closure = prev_allow;

        // Detect accidental second `{` right after a misparsed 0-param trailing closure
        if self.at(&TokenKind::LBrace) && !self.cur_has_leading_newline() {
            let brace_span = self.cur_span();
            self.emit_control_flow_trailing_closure_error("match", brace_span, bag);
            let _ = self.parse_block(bag);
        }

        Expr {
            id: self.next_id(),
            kind: ExprKind::Match {
                subject: Box::new(subject),
                arms,
            },
            span: start.merge_or_self(end),
        }
    }

    fn at_match_else(&self) -> bool {
        self.at_kw(Keyword::Else) && self.peek_nth(1).kind == TokenKind::FatArrow
    }

    /// Read a statement in place of an arm's expression, so that one error
    /// can explain it without losing the arms that follow.
    fn parse_arm_body(&mut self, bag: &mut DiagnosticBag) -> Expr {
        let start = self.cur_span();
        let mark = bag.len();
        let keyword = matches!(
            self.cur_kind(),
            TokenKind::Kw(Keyword::Return | Keyword::Break | Keyword::Continue)
        );
        let mut statement = keyword.then(|| self.parse_stmt(bag));
        let body = if keyword {
            None
        } else {
            let value = self.parse_expr(bag);
            if self.at_assignment() {
                statement = Some(self.finish_assignment(start, value, bag));
                None
            } else {
                Some(value)
            }
        };
        if let Some(body) = body {
            return body;
        }
        let span = statement.as_ref().map_or(start, |s| s.span);
        if bag.len() == mark {
            bag.emit(
                Diagnostic::error("a match arm takes an expression")
                    .with_code("E0100")
                    .with_primary_label(span, "this is a statement")
                    .with_help("put it in braces, as in `case .a => { return 1 }`"),
            );
        }
        Expr {
            id: self.next_id(),
            kind: ExprKind::Block(crate::ast::Block {
                id: self.next_id(),
                stmts: statement.into_iter().collect(),
                span,
            }),
            span,
        }
    }

    /// A missing `case` can occur at the first token on a line. Statement
    /// recovery would stop there without consuming anything. Skip the bad arm
    /// up to the next peer `case`, a mistaken `else =>`, or this match's closing brace.
    fn skip_invalid_match_arm(&mut self) {
        let mut braces = 0usize;
        while !self.at_eof() {
            match self.cur_kind() {
                TokenKind::Kw(Keyword::Case) | TokenKind::RBrace if braces == 0 => break,
                TokenKind::Kw(Keyword::Else) if braces == 0 && self.at_match_else() => break,
                TokenKind::LBrace => braces += 1,
                TokenKind::RBrace => braces -= 1,
                // A conditional pattern belongs to the discarded expression.
                TokenKind::Kw(Keyword::If | Keyword::Guard | Keyword::While) => {
                    self.bump();
                    if !self.cur_has_leading_newline() {
                        self.eat_kw(Keyword::Case);
                    }
                    continue;
                }
                _ => {}
            }
            self.bump();
        }
    }

    /// Parses `#expect(expr)` capturing the raw source text of `expr`.
    fn parse_hash_expr(&mut self, bag: &mut DiagnosticBag) -> Expr {
        let start = self.bump().span; // '#'
        match self.cur_kind() {
            TokenKind::Ident(name) if name == "expect" => {
                self.bump();
                if self.expect(&TokenKind::LParen, bag).is_none() {
                    return Expr {
                        id: self.next_id(),
                        kind: ExprKind::Error,
                        span: start,
                    };
                }
                self.grouping_depth += 1;
                let prev_allow = self.allow_trailing_closure;
                self.allow_trailing_closure = true;
                let inner = self.parse_expr(bag);
                let source_text = self.source_slice(inner.span).to_string();
                let end = self
                    .expect(&TokenKind::RParen, bag)
                    .unwrap_or_else(|| self.cur_span());
                self.grouping_depth = self.grouping_depth.saturating_sub(1);
                self.allow_trailing_closure = prev_allow;
                Expr {
                    id: self.next_id(),
                    kind: ExprKind::Expect {
                        expr: Box::new(inner),
                        source_text,
                    },
                    span: start.merge_or_self(end),
                }
            }
            _ => {
                let span = self.cur_span();
                bag.emit(
                    Diagnostic::error("expected `#expect(...)` expression")
                        .with_code("E0106")
                        .with_primary_label(start.merge_or_self(span), "unknown `#` expression"),
                );
                Expr {
                    id: self.next_id(),
                    kind: ExprKind::Error,
                    span: start.merge_or_self(span),
                }
            }
        }
    }
}

/// Returns `(BinaryOp, left_bp, right_bp)` for Pratt precedence climbing.
/// Right-associative operators (`??`) have `r_bp == l_bp`; left-associative have `r_bp == l_bp + 1`.
fn infix_binding_power(kind: &TokenKind) -> Option<(BinaryOp, u8, u8)> {
    Some(match kind {
        TokenKind::PipePipe => (BinaryOp::Or, 10, 11),
        TokenKind::AmpAmp => (BinaryOp::And, 20, 21),

        TokenKind::EqEq => (BinaryOp::Eq, 30, 31),
        TokenKind::BangEq => (BinaryOp::Ne, 30, 31),
        TokenKind::Lt => (BinaryOp::Lt, 30, 31),
        TokenKind::LtEq => (BinaryOp::Le, 30, 31),
        TokenKind::Gt => (BinaryOp::Gt, 30, 31),
        TokenKind::GtEq => (BinaryOp::Ge, 30, 31),

        // Right-associative nil-coalescing (`a ?? b ?? c` == `a ?? (b ?? c)`)
        TokenKind::QuestionQuestion => (BinaryOp::Coalesce, 35, 35),

        // Range formation (`0..<limit + 1` == `0..<(limit + 1)`)
        TokenKind::DotDotLt => (BinaryOp::RangeHalfOpen, 40, 41),
        TokenKind::DotDotDot => (BinaryOp::RangeClosed, 40, 41),

        // Additive & bitwise OR/XOR
        TokenKind::Plus => (BinaryOp::Add, 50, 51),
        TokenKind::Minus => (BinaryOp::Sub, 50, 51),
        TokenKind::AmpPlus => (BinaryOp::WrapAdd, 50, 51),
        TokenKind::AmpMinus => (BinaryOp::WrapSub, 50, 51),
        TokenKind::Pipe => (BinaryOp::BitOr, 50, 51),
        TokenKind::Caret => (BinaryOp::BitXor, 50, 51),

        // Multiplicative & bitwise AND
        TokenKind::Star => (BinaryOp::Mul, 60, 61),
        TokenKind::Slash => (BinaryOp::Div, 60, 61),
        TokenKind::Percent => (BinaryOp::Rem, 60, 61),
        TokenKind::AmpStar => (BinaryOp::WrapMul, 60, 61),
        TokenKind::Amp => (BinaryOp::BitAnd, 60, 61),

        // Bitwise shifts
        TokenKind::LtLt => (BinaryOp::Shl, 70, 71),
        TokenKind::GtGt => (BinaryOp::Shr, 70, 71),

        _ => return None,
    })
}
