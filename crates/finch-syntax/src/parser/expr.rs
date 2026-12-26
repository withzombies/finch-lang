//! Pratt operator-precedence expression parser, calls, method selectors,
//! optional chaining vs grouped propagation, `if`, `match`, and `#expect`.

use finch_diagnostics::{BytePos, Diagnostic, DiagnosticBag, Span, Suggestion};

use crate::ast::{
    BinaryOp, CallArg, CheckKind, Expr, ExprKind, Ident, IfCondition, MatchArm, OptionalMember,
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
        self.nested(bag, |this, bag| this.parse_expr_bp_inner(min_bp, bag))
            .unwrap_or_else(|| self.expr(ExprKind::Error, self.cur_span()))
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
            if op.is_lazy() && self.at(&TokenKind::Eq) && !self.cur_has_leading_whitespace() {
                lhs = self.refuse_lazy_assignment(op, lhs, operator, bag);
                break;
            }
            let rhs = self.parse_expr_bp(r_bp, bag);
            self.wrap_node(operator, bag);
            let span = lhs.span.merge_or_self(rhs.span);
            lhs = self.expr(
                ExprKind::Binary {
                    op,
                    lhs: Box::new(lhs),
                    rhs: Box::new(rhs),
                },
                span,
            );
        }

        lhs
    }

    /// `x ??= y` from other languages. Its store would depend on `x`, which
    /// an assignment must not hide.
    fn refuse_lazy_assignment(
        &mut self,
        op: BinaryOp,
        place: Expr,
        operator: Span,
        bag: &mut DiagnosticBag,
    ) -> Expr {
        let operator = operator.merge_or_self(self.bump().span);
        let name = self.source_slice(place.span);
        let (text, help) = match op {
            // An entry of a dictionary reads as an optional and stores a plain value.
            BinaryOp::Coalesce if matches!(place.kind, ExprKind::Index { .. }) => {
                ("??", format!("write `{name} = {name} ?? ...`"))
            }
            BinaryOp::Coalesce => ("??", format!("write `{name} = .some({name} ?? ...)`")),
            BinaryOp::And => ("&&", format!("write `{name} = {name} && ...`")),
            _ => ("||", format!("write `{name} = {name} || ...`")),
        };
        bag.emit(
            Diagnostic::error(format!("`{text}` has no assignment `{text}=`"))
                .with_code("E0107")
                .with_primary_label(operator, "this might not evaluate or store the right side")
                .with_help(help),
        );
        let value = self.parse_expr(bag);
        let span = place.span.merge_or_self(value.span);
        self.expr(ExprKind::Error, span)
    }

    fn parse_prefix(&mut self, bag: &mut DiagnosticBag) -> Expr {
        let op = match self.cur_kind() {
            TokenKind::Minus => UnaryOp::Neg,
            TokenKind::Bang => UnaryOp::Not,
            TokenKind::Tilde => UnaryOp::BitNot,
            _ => {
                let primary = self.parse_primary(bag);
                return self.parse_postfix(primary, bag);
            }
        };
        let start = self.bump().span;
        let operand = Box::new(self.parse_expr_bp(80, bag));
        let span = start.merge_or_self(operand.span);
        self.expr(ExprKind::Unary { op, operand }, span)
    }

    fn parse_primary(&mut self, bag: &mut DiagnosticBag) -> Expr {
        let start = self.cur_span();
        match self.cur_kind() {
            TokenKind::IntLit { .. } => {
                let tok = self.bump();
                match tok.kind {
                    TokenKind::IntLit { raw, value, base } => {
                        self.expr(ExprKind::IntLit { raw, value, base }, tok.span)
                    }
                    _ => self.expr(ExprKind::Error, tok.span),
                }
            }
            TokenKind::FloatLit { .. } => {
                let tok = self.bump();
                match tok.kind {
                    TokenKind::FloatLit { raw } => self.expr(ExprKind::FloatLit { raw }, tok.span),
                    _ => self.expr(ExprKind::Error, tok.span),
                }
            }
            TokenKind::Kw(Keyword::True) => self.token_expr(ExprKind::BoolLit(true)),
            TokenKind::Kw(Keyword::False) => self.token_expr(ExprKind::BoolLit(false)),
            TokenKind::Kw(Keyword::Nil) => self.token_expr(ExprKind::NilLit),
            TokenKind::StringLit(_) => {
                let tok = self.bump();
                match tok.kind {
                    TokenKind::StringLit(s) => self.expr(ExprKind::StringLit(s), tok.span),
                    _ => self.expr(ExprKind::Error, tok.span),
                }
            }
            TokenKind::StringStart => self.parse_interpolated_string(bag),
            TokenKind::Ident(_) => {
                if self.at_move_marker() && !self.peek_nth(1).has_leading_newline {
                    bag.emit(
                        Diagnostic::error("`move` is only allowed on a call argument")
                            .with_code("E0113")
                            .with_primary_label(self.cur_span(), "unexpected `move`")
                            .with_help("place the marker after any argument label, as in `submit(job: move batch)`"),
                    );
                }
                let tok = self.bump();
                match tok.kind {
                    TokenKind::Ident(name) => {
                        self.expr(ExprKind::Ident(Ident::new(name, tok.span)), tok.span)
                    }
                    _ => self.expr(ExprKind::Error, tok.span),
                }
            }
            TokenKind::Kw(Keyword::SelfLower) => self.token_expr(ExprKind::SelfVal),
            TokenKind::Kw(Keyword::SelfUpper) => self.token_expr(ExprKind::SelfType),
            TokenKind::Kw(Keyword::Underscore) => self.token_expr(ExprKind::Wildcard),
            TokenKind::Dot => {
                self.bump();
                match self.expect_ident(bag) {
                    Some(member) => {
                        let span = start.merge_or_self(member.span);
                        self.expr(ExprKind::ImplicitMember(member), span)
                    }
                    None => self.expr(ExprKind::Error, start),
                }
            }
            TokenKind::LParen => self.parse_paren_or_tuple_expr(bag),
            TokenKind::LBracket => self.parse_array_or_dict_expr(bag),
            TokenKind::LBrace => self.parse_closure_expr(bag),
            TokenKind::Kw(Keyword::If) => self.parse_if_expr(bag),
            TokenKind::Kw(Keyword::Match) => self.parse_match_expr(bag),
            TokenKind::Hash => self.parse_hash_expr(bag),
            other => {
                let found = other.describe();
                bag.emit(
                    Diagnostic::error(format!("expected expression, found {found}"))
                        .with_code("E0106")
                        .with_primary_label(start, "expected expression"),
                );
                self.expr(ExprKind::Error, start)
            }
        }
    }

    fn parse_interpolated_string(&mut self, bag: &mut DiagnosticBag) -> Expr {
        let start = self.bump().span; // StringStart
        let mut parts = Vec::new();
        let prev_allow = self.allow_trailing_closure;
        self.allow_trailing_closure = true;

        while !self.at(&TokenKind::StringEnd) && !self.at_eof() {
            match self.cur_kind() {
                TokenKind::StringSegment(_) => {
                    if let TokenKind::StringSegment(s) = self.bump().kind {
                        parts.push(StringPart::Literal(s));
                    }
                }
                TokenKind::FieldStart => {
                    self.grouping_depth += 1;
                    parts.push(StringPart::Formatted(Box::new(
                        self.parse_format_field(bag),
                    )));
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
        self.expr(
            ExprKind::InterpolatedString(parts),
            start.merge_or_self(end),
        )
    }

    /// Parses `()`, `(expr)` (as `Grouped`), `(a, b)`, or `(low: a, high: b)`.
    fn parse_paren_or_tuple_expr(&mut self, bag: &mut DiagnosticBag) -> Expr {
        let start = self.bump().span; // '('
        let mut has_comma = false;
        let (mut elems, end) = self.finish_brackets(&TokenKind::RParen, bag, |this, bag| {
            let mut elems = Vec::new();
            while !this.at(&TokenKind::RParen) {
                let start = this.cur_span();
                let label = this.eat_label_colon();
                let value = this.parse_expr(bag);
                let span = start.merge_or_self(value.span);
                elems.push(TupleElem { label, value, span });
                if this.eat(&TokenKind::Comma).is_none() {
                    break;
                }
                has_comma = true;
            }
            elems
        });

        if elems.len() == 1
            && !has_comma
            && elems.iter().all(|e| e.label.is_none())
            && let Some(inner_elem) = elems.pop()
        {
            self.expr(
                ExprKind::Grouped(Box::new(inner_elem.value)),
                start.merge_or_self(end),
            )
        } else {
            self.expr(ExprKind::Tuple(elems), start.merge_or_self(end))
        }
    }

    /// Parses `[]`, `[:]`, `[a, b, c]`, or `["a": 1, "b": 2]`.
    fn parse_array_or_dict_expr(&mut self, bag: &mut DiagnosticBag) -> Expr {
        let start = self.bump().span; // '['
        let (kind, end) = self.finish_brackets(&TokenKind::RBracket, bag, |this, bag| {
            if this.at(&TokenKind::RBracket) {
                return ExprKind::ArrayLit(Vec::new());
            }
            if this.eat(&TokenKind::Colon).is_some() {
                return ExprKind::DictLit(Vec::new());
            }
            let first = this.parse_expr(bag);
            // Whether another element follows. Allows a final comma.
            let more = |this: &mut Self| {
                this.eat(&TokenKind::Comma).is_some() && !this.at(&TokenKind::RBracket)
            };
            if this.eat(&TokenKind::Colon).is_none() {
                let mut elems = vec![first];
                while more(this) {
                    elems.push(this.parse_expr(bag));
                }
                return ExprKind::ArrayLit(elems);
            }
            let mut entries = vec![(first, this.parse_expr(bag))];
            while more(this) {
                let key = this.parse_expr(bag);
                this.expect(&TokenKind::Colon, bag);
                entries.push((key, this.parse_expr(bag)));
            }
            ExprKind::DictLit(entries)
        });
        self.expr(kind, start.merge_or_self(end))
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
                    let call = self.expr(
                        ExprKind::Call {
                            callee: Box::new(expr),
                            type_args,
                            args: Vec::new(),
                        },
                        span,
                    );
                    expr = self.parse_trailing_closures(call, bag);
                    continue;
                }
                // Followed by `.` (e.g. `Result<Int, Never>.ok(42)`): distinct from a zero-arg call.
                let span = expr.span.merge_or_self(gt_span);
                expr = self.expr(
                    ExprKind::TypeApply {
                        target: Box::new(expr),
                        type_args,
                    },
                    span,
                );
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
                let (index, end) =
                    self.finish_brackets(&TokenKind::RBracket, bag, Self::parse_expr);
                let span = expr.span.merge_or_self(end);
                expr = self.expr(
                    ExprKind::Index {
                        receiver: Box::new(expr),
                        index: Box::new(index),
                    },
                    span,
                );
                continue;
            }

            // Postfix error propagation `expr?`
            if self.at(&TokenKind::Question) {
                let q_span = self.bump().span;
                let span = expr.span.merge_or_self(q_span);
                expr = self.expr(ExprKind::Propagate(Box::new(expr)), span);
                continue;
            }

            // Postfix force-unwrap `expr!` (must NOT have leading whitespace!)
            if self.at(&TokenKind::Bang) && !self.cur_has_leading_whitespace() {
                let b_span = self.bump().span;
                let span = expr.span.merge_or_self(b_span);
                expr = self.expr(ExprKind::ForceUnwrap(Box::new(expr)), span);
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
        self.expr(kind, span)
    }

    fn parse_dot_member(&mut self, receiver: Expr, bag: &mut DiagnosticBag) -> Expr {
        match self.cur_kind() {
            TokenKind::IntLit { value, .. } => {
                let value = *value;
                let idx_span = self.bump().span;
                self.tuple_projection(receiver, u32::try_from(value).ok(), idx_span, false, bag)
            }
            // Support chained tuple indexing like `nested.0.1` where `0.1` lexed as a float
            TokenKind::FloatLit { raw } if raw.bytes().all(|b| b.is_ascii_digit() || b == b'.') => {
                let tok = self.bump();
                let tok_span = tok.span;
                let TokenKind::FloatLit { raw } = tok.kind else {
                    return receiver;
                };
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
                    self.expr(
                        ExprKind::FieldAccess {
                            receiver: Box::new(receiver),
                            field,
                        },
                        span,
                    )
                }
                None => receiver,
            },
        }
    }

    fn parse_optional_chain_member(&mut self, receiver: Expr, bag: &mut DiagnosticBag) -> Expr {
        match self.cur_kind() {
            TokenKind::IntLit { value, .. } => {
                let value = *value;
                let idx_span = self.bump().span;
                self.tuple_projection(receiver, u32::try_from(value).ok(), idx_span, true, bag)
            }
            _ => match self.expect_member_name(bag) {
                Some(field) => {
                    let span = receiver.span.merge_or_self(field.span);
                    self.expr(
                        ExprKind::OptionalChain {
                            receiver: Box::new(receiver),
                            member: OptionalMember::Field(field),
                        },
                        span,
                    )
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
        self.speculative(bag, |this, bag, diag_len| {
            let (args, gt_span) = this.parse_type_arg_list(bag);
            if bag.len() > diag_len || args.is_empty() {
                return None;
            }
            let valid_follower = this.at(&TokenKind::LParen)
                || this.at(&TokenKind::Dot)
                || (this.allow_trailing_closure && this.at(&TokenKind::LBrace));
            valid_follower.then_some((args, gt_span))
        })
    }

    fn parse_call(
        &mut self,
        callee: Expr,
        type_args: Vec<TypeExpr>,
        bag: &mut DiagnosticBag,
    ) -> Expr {
        let (args, end) = self.parse_call_arg_list(bag);
        let span = callee.span.merge_or_self(end);
        self.expr(
            ExprKind::Call {
                callee: Box::new(callee),
                type_args,
                args,
            },
            span,
        )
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
        self.expr(
            ExprKind::MethodSelector {
                receiver,
                name,
                labels,
            },
            start.merge_or_self(end),
        )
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
        self.finish_list(bag, |this, bag| {
            let start = this.cur_span();
            let label = this.eat_label_colon();
            let move_span = this.at_move_marker().then(|| this.bump().span);
            let value = this.parse_expr(bag);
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
            CallArg {
                label,
                move_span,
                span: start.merge_or_self(value.span),
                value,
                is_trailing_closure: false,
            }
        })
    }

    /// Parses `if <conditions> { ... } [else if ... | else { ... }]`.
    pub(crate) fn parse_if_expr(&mut self, bag: &mut DiagnosticBag) -> Expr {
        self.nested(bag, |this, bag| this.parse_if_expr_inner(bag))
            .unwrap_or_else(|| self.expr(ExprKind::Error, self.cur_span()))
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
                Some(Box::new(self.expr(ExprKind::Block(b), span)))
            }
        } else {
            None
        };

        let end = else_branch
            .as_ref()
            .map(|e| e.span)
            .unwrap_or(then_branch.span);
        self.expr(
            ExprKind::If {
                conditions,
                then_branch,
                else_branch,
            },
            start.merge_or_self(end),
        )
    }

    /// Parses comma-separated conditions for `if`, `guard`, and `while`,
    /// supporting `let x = expr`, shorthand `let x`, `case pat = expr`, and boolean `expr`.
    pub(crate) fn parse_condition_list(&mut self, bag: &mut DiagnosticBag) -> Vec<IfCondition> {
        let mut conds = Vec::new();
        loop {
            let cond_start = self.cur_span();
            if self.eat_kw(Keyword::Let).is_some() {
                let Some(cond) = self.parse_let_condition(cond_start, bag) else {
                    break;
                };
                conds.push(cond);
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
            return self.expr(
                ExprKind::Match {
                    subject: Box::new(subject),
                    arms: Vec::new(),
                },
                start,
            );
        }

        let (arms, end) = self.finish_braces(bag, |this, bag| {
            let mut arms = Vec::new();
            while !this.at(&TokenKind::RBrace) && !this.at_eof() {
                this.eat_separators();
                this.skip_stray_doc_comments();
                if this.at(&TokenKind::RBrace) || this.at_eof() {
                    break;
                }

                let arm_start = this.cur_span();
                let misplaced_else = this.at_match_else();
                let pattern = if misplaced_else {
                    let span = this.bump().span;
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
                    this.pattern(PatternKind::Error, span)
                } else {
                    if this.expect_kw(Keyword::Case, bag).is_none() {
                        this.skip_invalid_match_arm();
                        continue;
                    }
                    let pattern = this.parse_pattern(bag);
                    if let Some(error) = this.match_range_error(&pattern) {
                        bag.emit(error);
                        this.skip_invalid_match_arm();
                        continue;
                    }
                    pattern
                };
                let guard = if this.eat_kw(Keyword::If).is_some() {
                    Some(this.parse_expr(bag))
                } else {
                    None
                };

                this.expect(&TokenKind::FatArrow, bag);
                let body = this.parse_arm_body(bag);
                let arm_span = arm_start.merge_or_self(body.span);

                // Optional `,` or `;` between arms.
                this.eat(&TokenKind::Comma);
                this.eat_separators();
                // Exhaustiveness treats an error pattern as a wildcard. Keep a
                // final fallback to avoid a spurious missing-case error, but
                // never let a misplaced `else` hide subsequent valid arms.
                if misplaced_else && !this.at(&TokenKind::RBrace) {
                    continue;
                }
                arms.push(MatchArm {
                    id: this.next_id(),
                    pattern,
                    guard,
                    body,
                    span: arm_span,
                });
            }

            arms
        });

        // Detect accidental second `{` right after a misparsed 0-param trailing closure
        if self.at(&TokenKind::LBrace) && !self.cur_has_leading_newline() {
            let brace_span = self.cur_span();
            self.emit_control_flow_trailing_closure_error("match", brace_span, bag);
            let _ = self.parse_block(bag);
        }

        self.expr(
            ExprKind::Match {
                subject: Box::new(subject),
                arms,
            },
            start.merge_or_self(end),
        )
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
        let mut block = self.empty_block(span);
        block.stmts.extend(statement);
        self.expr(ExprKind::Block(block), span)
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

    /// Parses `#expect(expr)` or `#require(expr)` with the source text of `expr`.
    fn parse_hash_expr(&mut self, bag: &mut DiagnosticBag) -> Expr {
        let start = self.bump().span; // '#'
        let kind = match self.cur_kind() {
            TokenKind::Ident(name) if name == "expect" => Some(CheckKind::Expect),
            TokenKind::Ident(name) if name == "require" => Some(CheckKind::Require),
            _ => None,
        };
        match kind {
            Some(kind) => {
                self.bump();
                if self.expect(&TokenKind::LParen, bag).is_none() {
                    return self.expr(ExprKind::Error, start);
                }
                let (inner, end) = self.finish_brackets(&TokenKind::RParen, bag, Self::parse_expr);
                let source_text = self.source_slice(inner.span).to_string();
                self.expr(
                    ExprKind::Check {
                        kind,
                        expr: Box::new(inner),
                        source_text,
                    },
                    start.merge_or_self(end),
                )
            }
            None => {
                let span = self.cur_span();
                bag.emit(
                    Diagnostic::error("expected `#expect(...)` or `#require(...)`")
                        .with_code("E0106")
                        .with_primary_label(start.merge_or_self(span), "unknown `#` expression"),
                );
                self.expr(ExprKind::Error, start.merge_or_self(span))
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
