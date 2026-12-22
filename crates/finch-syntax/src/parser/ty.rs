//! Type expression, generic parameter, trait bound, and `where` clause parsing.

use finch_diagnostics::{BytePos, Diagnostic, DiagnosticBag};

use crate::ast::{
    GenericParam, Ident, Path, TraitBound, TupleTypeElem, TypeExpr, TypeKind, TypePathSegment,
    WhereClause, WherePredicate,
};
use crate::lexer::token::{Keyword, TokenKind};

use super::Parser;

impl<'src> Parser<'src> {
    /// Parses a full [`TypeExpr`], including `any Trait & Send`,
    /// `(A, B) -> C`, tuples, `[T]`, `[K: V]`, `T?`, and associated projections `T.Iter.Item`.
    pub fn parse_type(&mut self, bag: &mut DiagnosticBag) -> TypeExpr {
        let Some(parent) = self.enter(bag) else {
            return TypeExpr {
                id: self.next_id(),
                kind: TypeKind::Error,
                span: self.cur_span(),
            };
        };
        let result = self.parse_type_inner(bag);
        self.leave(parent);
        result
    }

    fn parse_type_inner(&mut self, bag: &mut DiagnosticBag) -> TypeExpr {
        self.skip_stray_doc_comments();
        let start = self.cur_span();

        // Reject `weak` in type position (e.g. `func show(_ node: weak Node)`).
        if let Some(weak_span) = self.eat_kw(Keyword::Weak) {
            bag.emit(
                Diagnostic::error("`weak` is not allowed in type signatures")
                    .with_code("E0105")
                    .with_primary_label(
                        weak_span,
                        "`weak` is only valid on stored class properties",
                    )
                    .with_help("use an optional type `T?` in parameter, return, or local types"),
            );
            return self.parse_type(bag);
        }

        // Recover through the actual type, keeping ordinary identifiers named
        // `sending` legal after retiring the old signature annotation.
        if matches!(self.cur_kind(), TokenKind::Ident(name) if name == "sending")
            && matches!(
                self.peek_nth(1).kind,
                TokenKind::Ident(_)
                    | TokenKind::LParen
                    | TokenKind::LBracket
                    | TokenKind::Kw(Keyword::Any | Keyword::SelfUpper)
            )
        {
            let marker = self.bump().span;
            bag.emit(
                Diagnostic::error("`sending` is no longer a type annotation")
                    .with_code("E0108")
                    .with_primary_label(marker, "remove `sending` from this type")
                    .with_help("transfer ownership at the call site with `move name`"),
            );
            return self.parse_type(bag);
        }

        // `any Trait & Send`
        if self.eat_kw(Keyword::Any).is_some() {
            let bounds = self.parse_trait_bound_list(bag);
            let end_span = bounds.last().map(|b| b.span).unwrap_or(start);
            let ty = TypeExpr {
                id: self.next_id(),
                kind: TypeKind::Existential(bounds),
                span: start.merge_or_self(end_span),
            };
            return self.parse_optional_type_suffixes(ty, bag);
        }

        // Parse primary type (tuple/func, array/dict, or named/projected path)
        let ty = self.parse_primary_type(bag);

        // Postfix `?` / `??` optional shorthand (supports `T?`, `String??`, `String???`, etc.)
        self.parse_optional_type_suffixes(ty, bag)
    }

    fn parse_optional_type_suffixes(
        &mut self,
        mut ty: TypeExpr,
        bag: &mut DiagnosticBag,
    ) -> TypeExpr {
        loop {
            if let Some(q_span) = self.eat(&TokenKind::Question) {
                self.wrap_node(q_span, bag);
                let span = ty.span.merge_or_self(q_span);
                ty = TypeExpr {
                    id: self.next_id(),
                    kind: TypeKind::Optional(Box::new(ty)),
                    span,
                };
            } else if let Some(qq_span) = self.eat(&TokenKind::QuestionQuestion) {
                self.wrap_node(qq_span, bag);
                self.wrap_node(qq_span, bag);
                // Longest-match lexes `??` as QuestionQuestion; in type position
                // `String??` means `Optional<Optional<String>>`.
                let mid = BytePos(qq_span.start.0 + 1);
                let first_span = ty.span.merge_or_self(finch_diagnostics::Span::new(
                    qq_span.file,
                    qq_span.start,
                    mid,
                ));
                let first = TypeExpr {
                    id: self.next_id(),
                    kind: TypeKind::Optional(Box::new(ty)),
                    span: first_span,
                };
                let second_span = first.span.merge_or_self(qq_span);
                ty = TypeExpr {
                    id: self.next_id(),
                    kind: TypeKind::Optional(Box::new(first)),
                    span: second_span,
                };
            } else {
                break;
            }
        }
        ty
    }

    fn parse_primary_type(&mut self, bag: &mut DiagnosticBag) -> TypeExpr {
        let start = self.cur_span();

        match self.cur_kind() {
            TokenKind::LParen => self.parse_paren_or_func_type(bag),
            TokenKind::LBracket => self.parse_bracket_type(bag),
            TokenKind::Ident(_) | TokenKind::Kw(Keyword::SelfUpper) => self.parse_path_type(bag),
            other => {
                let desc = other.describe();
                bag.emit(
                    Diagnostic::error(format!("expected type, found {desc}"))
                        .with_code("E0101")
                        .with_primary_label(start, "expected a type expression"),
                );
                TypeExpr {
                    id: self.next_id(),
                    kind: TypeKind::Error,
                    span: start,
                }
            }
        }
    }

    /// Parses `()`, `(T)`, `(A, B)`, `(low: Int, high: Int)`, or a function type
    /// `(A, B) -> C` or `((A, B) -> C) & Send`.
    fn parse_paren_or_func_type(&mut self, bag: &mut DiagnosticBag) -> TypeExpr {
        let start = self.bump().span; // '('
        self.grouping_depth += 1;

        let mut elems: Vec<TupleTypeElem> = Vec::new();
        let mut has_label = false;

        if !self.at(&TokenKind::RParen) && !self.at_eof() {
            loop {
                let elem_start = self.cur_span();
                // Check for labeled tuple element `label: Type`
                let label = if self.peek_nth(1).kind == TokenKind::Colon
                    && let Some(lbl) = self.eat_label_ident()
                {
                    self.bump(); // ':'
                    has_label = true;
                    Some(lbl)
                } else {
                    None
                };

                let elem_ty = self.parse_type(bag);
                let elem_span = elem_start.merge_or_self(elem_ty.span);
                elems.push(TupleTypeElem {
                    label,
                    ty: elem_ty,
                    span: elem_span,
                });

                if !self.eat_comma_in_parens() {
                    break;
                }
            }
        }

        let end = self
            .expect(&TokenKind::RParen, bag)
            .unwrap_or_else(|| self.cur_span());
        self.grouping_depth = self.grouping_depth.saturating_sub(1);

        // Function type `(A, B) -> Ret`
        if self.eat(&TokenKind::Arrow).is_some() {
            super::check_parameter_count(bag, elems.iter().map(|elem| elem.span));
            if has_label {
                bag.emit(
                    Diagnostic::error("function types cannot have labeled parameters")
                        .with_code("E0101")
                        .with_primary_label(
                            start.merge_or_self(end),
                            "remove parameter labels from function type",
                        ),
                );
            }
            let params = elems.into_iter().map(|e| e.ty).collect();
            let ret = self.parse_type(bag);
            let span = start.merge_or_self(ret.span);
            if let Some(amp) = self.eat(&TokenKind::Amp) {
                // The bound could belong to the result, as in `-> any Step & Send`.
                let bounds = self.parse_trait_bound_list(bag);
                let end = bounds.last().map_or(amp, |b| b.span);
                bag.emit(
                    Diagnostic::error("a sendable function type needs parentheses")
                        .with_code("E0101")
                        .with_primary_label(amp.merge_or_self(end), "this follows the result type")
                        .with_help("write `((Input) -> Output) & Send`"),
                );
            }
            return TypeExpr {
                id: self.next_id(),
                kind: TypeKind::Func {
                    params,
                    ret: Box::new(ret),
                    bounds: Vec::new(),
                },
                span,
            };
        }

        // Single unlabeled parenthesized type `(T)` unwraps to `T` (e.g. `(any Scored)?`, `((Int) -> Int)?`)
        if elems.len() == 1
            && !has_label
            && let Some(elem) = elems.pop()
        {
            let mut inner = elem.ty;
            inner.span = start.merge_or_self(end);
            if let Some(amp) = self.eat(&TokenKind::Amp) {
                let added = self.parse_trait_bound_list(bag);
                let end = added.last().map_or(amp, |b| b.span);
                if let TypeKind::Func { bounds, .. } = &mut inner.kind {
                    bounds.extend(added);
                    inner.span = inner.span.merge_or_self(end);
                } else {
                    bag.emit(
                        Diagnostic::error("`&` can only follow a function type written here")
                            .with_code("E0101")
                            .with_primary_label(amp.merge_or_self(end), "this type cannot take a bound")
                            .with_help(
                                "put `& Send` in the alias, as in `typealias Work = ((Input) -> Output) & Send`",
                            ),
                    );
                }
            }
            return inner;
        }

        TypeExpr {
            id: self.next_id(),
            kind: TypeKind::Tuple(elems),
            span: start.merge_or_self(end),
        }
    }

    /// Parses `[T]` array shorthand or `[K: V]` dictionary shorthand.
    fn parse_bracket_type(&mut self, bag: &mut DiagnosticBag) -> TypeExpr {
        let start = self.bump().span; // '['
        self.grouping_depth += 1;

        let first = self.parse_type(bag);
        let kind = if self.eat(&TokenKind::Colon).is_some() {
            let value = self.parse_type(bag);
            TypeKind::Dict {
                key: Box::new(first),
                value: Box::new(value),
            }
        } else {
            TypeKind::Array(Box::new(first))
        };

        let end = self
            .expect(&TokenKind::RBracket, bag)
            .unwrap_or_else(|| self.cur_span());
        self.grouping_depth = self.grouping_depth.saturating_sub(1);

        TypeExpr {
            id: self.next_id(),
            kind,
            span: start.merge_or_self(end),
        }
    }

    /// Parses a named type or associated-type projection path: `Int`, `Self`,
    /// `Result<T, E>`, `geometry.Interval`, `T.Iter.Item`, `Array<T>.Iter`.
    fn parse_path_type(&mut self, bag: &mut DiagnosticBag) -> TypeExpr {
        let start = self.cur_span();
        let mut segments = Vec::new();

        loop {
            let seg_start = self.cur_span();
            let name = if self.at_kw(Keyword::SelfUpper) {
                let tok = self.bump();
                Ident::new("Self", tok.span)
            } else {
                match self.expect_ident(bag) {
                    Some(id) => id,
                    None => break,
                }
            };

            let (args, seg_end) = if self.at(&TokenKind::Lt) {
                self.parse_type_arg_list(bag)
            } else {
                (Vec::new(), name.span)
            };

            segments.push(TypePathSegment {
                name,
                args,
                span: seg_start.merge_or_self(seg_end),
            });

            if !self.at(&TokenKind::Dot) {
                break;
            }
            self.bump(); // '.'
        }

        let end_span = segments.last().map(|s| s.span).unwrap_or(start);
        TypeExpr {
            id: self.next_id(),
            kind: TypeKind::Path { segments },
            span: start.merge_or_self(end_span),
        }
    }

    /// Parses `<T, U>` generic type arguments, handling nested `>>` splits.
    pub(crate) fn parse_type_arg_list(
        &mut self,
        bag: &mut DiagnosticBag,
    ) -> (Vec<TypeExpr>, finch_diagnostics::Span) {
        let start = self.bump().span; // '<'
        let mut args = Vec::new();

        if !self.at_gt() && !self.at_eof() {
            loop {
                args.push(self.parse_type(bag));
                if self.eat(&TokenKind::Comma).is_none() {
                    break;
                }
                if self.at_gt() {
                    break;
                }
            }
        }

        let end = match self.eat_gt() {
            Some(s) => s,
            None => {
                let span = self.cur_span();
                bag.emit(
                    Diagnostic::error(format!(
                        "expected `>` to close generic argument list, found {}",
                        self.cur_kind().describe()
                    ))
                    .with_code("E0101")
                    .with_primary_label(span, "expected `>`"),
                );
                start
            }
        };

        (args, end)
    }

    /// Parses optional `<T: Bound1 & Bound2, U>` generic parameter list on declarations.
    pub(crate) fn parse_optional_generics(&mut self, bag: &mut DiagnosticBag) -> Vec<GenericParam> {
        if !self.at(&TokenKind::Lt) {
            return Vec::new();
        }
        self.bump(); // '<'
        let mut params = Vec::new();

        if !self.at_gt() && !self.at_eof() {
            loop {
                let param_start = self.cur_span();
                let Some(name) = self.expect_ident(bag) else {
                    break;
                };
                let bounds = if self.eat(&TokenKind::Colon).is_some() {
                    self.parse_trait_bound_list(bag)
                } else {
                    Vec::new()
                };
                let end = bounds.last().map(|b| b.span).unwrap_or(name.span);
                params.push(GenericParam {
                    id: self.next_id(),
                    name,
                    bounds,
                    span: param_start.merge_or_self(end),
                });
                if self.eat(&TokenKind::Comma).is_none() {
                    break;
                }
                if self.at_gt() {
                    break;
                }
            }
        }

        if self.eat_gt().is_none() {
            let span = self.cur_span();
            bag.emit(
                Diagnostic::error(format!(
                    "expected `>` to close generic parameter list, found {}",
                    self.cur_kind().describe()
                ))
                .with_code("E0101")
                .with_primary_label(span, "expected `>`"),
            );
        }

        params
    }

    /// Parses `Bound1 & Bound2 & ...`.
    pub(crate) fn parse_trait_bound_list(&mut self, bag: &mut DiagnosticBag) -> Vec<TraitBound> {
        let mut bounds = Vec::new();
        if let Some(first) = self.parse_trait_bound(bag) {
            bounds.push(first);
            while self.eat(&TokenKind::Amp).is_some() {
                if let Some(next) = self.parse_trait_bound(bag) {
                    bounds.push(next);
                } else {
                    break;
                }
            }
        }
        bounds
    }

    /// Parses a single trait bound such as `Scored` or `Json.Serialize`.
    pub(crate) fn parse_trait_bound(&mut self, bag: &mut DiagnosticBag) -> Option<TraitBound> {
        let path = self.parse_path(bag)?;
        let start = path.span;
        let (args, end) = if self.at(&TokenKind::Lt) {
            self.parse_type_arg_list(bag)
        } else {
            (Vec::new(), path.span)
        };
        Some(TraitBound {
            path,
            args,
            span: start.merge_or_self(end),
        })
    }

    /// Parses an optional trailing `where` clause: `where C.Item == D.Input, C.Item: Scored & Send`.
    pub(crate) fn parse_optional_where_clause(
        &mut self,
        bag: &mut DiagnosticBag,
    ) -> Option<WhereClause> {
        let where_span = self.eat_kw(Keyword::Where)?;
        let mut predicates = Vec::new();

        loop {
            let pred_start = self.cur_span();
            let lhs = self.parse_type(bag);

            if self.eat(&TokenKind::EqEq).is_some() {
                let rhs = self.parse_type(bag);
                let span = pred_start.merge_or_self(rhs.span);
                predicates.push(WherePredicate::Equal { lhs, rhs, span });
            } else if self.eat(&TokenKind::Colon).is_some() {
                let bounds = self.parse_trait_bound_list(bag);
                let end = bounds.last().map(|b| b.span).unwrap_or(lhs.span);
                predicates.push(WherePredicate::Bound {
                    ty: lhs,
                    bounds,
                    span: pred_start.merge_or_self(end),
                });
            } else {
                let span = self.cur_span();
                bag.emit(
                    Diagnostic::error(format!(
                        "expected `==` or `:` in `where` clause constraint, found {}",
                        self.cur_kind().describe()
                    ))
                    .with_code("E0102")
                    .with_primary_label(span, "expected `==` or `:`"),
                );
                break;
            }

            if self.eat(&TokenKind::Comma).is_none() {
                break;
            }
            if self.at(&TokenKind::LBrace) || self.at_eof() {
                break;
            }
        }

        let end = predicates
            .last()
            .map(|p| match p {
                WherePredicate::Equal { span, .. } | WherePredicate::Bound { span, .. } => *span,
            })
            .unwrap_or(where_span);

        Some(WhereClause {
            predicates,
            span: where_span.merge_or_self(end),
        })
    }

    /// Converts a parsed [`TypeExpr`] into a [`TraitBound`] when `impl Trait for Type` is detected.
    pub(crate) fn type_to_trait_bound(
        &self,
        ty: TypeExpr,
        bag: &mut DiagnosticBag,
    ) -> Option<TraitBound> {
        match ty.kind {
            TypeKind::Path { mut segments } if !segments.is_empty() => {
                let last_args = segments
                    .last_mut()
                    .map(|s| std::mem::take(&mut s.args))
                    .unwrap_or_default();
                let path_segments: Vec<Ident> = segments.into_iter().map(|s| s.name).collect();
                let span = ty.span;
                Some(TraitBound {
                    path: Path {
                        segments: path_segments,
                        span,
                    },
                    args: last_args,
                    span,
                })
            }
            _ => {
                bag.emit(
                    Diagnostic::error("expected trait name before `for` in `impl` declaration")
                        .with_code("E0103")
                        .with_primary_label(ty.span, "expected a trait path"),
                );
                None
            }
        }
    }
}
