//! Top-level and member declaration parsing (`import`, `func`, `struct`, `class`, `actor`,
//! `enum`, `trait`, `impl`, `typealias`, module `let`, `@Test`, `///` doc comments).

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span};

use crate::ast::{
    AssocTypeDecl, ClassDecl, ComputedPropDecl, Decl, DeclKind, EnumCaseDecl, EnumDecl, Expr,
    ExprKind, FieldDecl, FuncDecl, Ident, ImplDecl, ImplItem, ImportDecl, InitDecl, ModuleLetDecl,
    Param, ParamLabel, Path, StructDecl, TestCase, TraitDecl, TypeAliasDecl, Visibility,
};
use crate::lexer::token::{Keyword, TokenKind};

use super::Parser;

/// Words that mark a function in Swift and need no marker here.
fn effect_hint(word: &str) -> Option<&'static str> {
    match word {
        "throws" | "rethrows" => Some("return `Result<T, E>` and pass errors on with `?`"),
        "async" => Some("any function can wait. Use `par let` to overlap calls"),
        _ => None,
    }
}

/// Declaration keywords from other languages.
fn declaration_hint(word: &str) -> Option<&'static str> {
    Some(match word {
        "protocol" | "interface" => "use `trait`",
        "extension" => "use `impl Type { ... }`, or `impl Trait for Type { ... }`",
        "fn" | "def" | "function" | "fun" => "use `func`",
        "const" | "final" => "use `let`",
        _ => return None,
    })
}

impl<'src> Parser<'src> {
    /// Parses a single top-level declaration with error recovery.
    pub fn parse_decl(&mut self, bag: &mut DiagnosticBag) -> Decl {
        let doc = self.collect_doc_comments();
        let start = self.cur_span();

        // Parse optional `@Test` attribute
        let mut test_attr_span = self.parse_optional_test_attr(bag);
        let rows = if let Some(attr) = test_attr_span
            && self.eat(&TokenKind::LParen).is_some()
        {
            let (rows, end) = self.parse_test_arguments(bag);
            test_attr_span = Some(attr.merge_or_self(end));
            rows
        } else {
            Vec::new()
        };

        let vis = match self.eat_kw(Keyword::Pub) {
            Some(s) => Visibility::Pub(s),
            None => Visibility::Private,
        };

        // Check for standalone `pub init` or `init` outside `impl` (`book/plan.md:214`)
        if self.at_kw(Keyword::Init) {
            let init_span = self.cur_span();
            bag.emit(
                Diagnostic::error(
                    "`init` declarations are only allowed inside an `impl Type` block",
                )
                .with_code("E0120")
                .with_primary_label(
                    start.merge_or_self(init_span),
                    "standalone `init` outside `impl`",
                )
                .with_help("move this initializer inside `impl YourType { ... }`"),
            );
            let _ = self.parse_init_decl(doc, vis, start, bag);
            return Decl {
                id: self.next_id(),
                doc: None,
                kind: DeclKind::Error,
                span: start.merge_or_self(init_span),
            };
        }

        // Check for `static` outside `impl`/`trait`
        let is_static = self.eat_kw(Keyword::Static).is_some();
        if is_static {
            bag.emit(
                Diagnostic::error("`static` is only allowed on methods inside `impl` or `trait`")
                    .with_code("E0121")
                    .with_primary_label(start, "unexpected `static` at module level"),
            );
        }

        // Only test bodies and their imports can carry the attribute.
        if let Some(attr_span) = test_attr_span
            && !matches!(
                self.cur_kind(),
                TokenKind::Kw(Keyword::Func | Keyword::Import)
            )
        {
            bag.emit(
                Diagnostic::error("`@Test` can only be applied to `func` or `import` declarations")
                    .with_code("E0122")
                    .with_primary_label(attr_span, "expected `func` or `import` after `@Test`"),
            );
        }

        match self.cur_kind() {
            TokenKind::Kw(Keyword::Import) => {
                if !rows.is_empty() {
                    bag.emit(
                        Diagnostic::error("only a test function accepts arguments")
                            .with_code("E0122")
                            .with_primary_label(start, "use `@Test import` without arguments"),
                    );
                }
                if vis.is_pub() {
                    bag.emit(
                        Diagnostic::error("`import` declarations cannot be marked `pub`")
                            .with_code("E0121")
                            .with_primary_label(start, "remove `pub` from `import`"),
                    );
                }
                let imp = self.parse_import_decl(test_attr_span, bag);
                let span = start.merge_or_self(imp.span);
                Decl {
                    id: self.next_id(),
                    doc,
                    kind: DeclKind::Import(imp),
                    span,
                }
            }
            TokenKind::Kw(Keyword::Func) => {
                let mut func = self.parse_func_decl(
                    doc.clone(),
                    test_attr_span,
                    vis,
                    is_static,
                    false,
                    start,
                    bag,
                );
                func.test_cases = rows
                    .into_iter()
                    .enumerate()
                    .map(|(index, row)| {
                        let span = row.span;
                        let source = self.source_slice(span).replace(['\n', '\r', '\t'], " ");
                        let mut label: String = source.chars().take(100).collect();
                        if label.len() < source.len() {
                            label.push('…');
                        }
                        let arguments = match row.kind {
                            ExprKind::Tuple(elements) if func.params.len() != 1 => {
                                elements.into_iter().map(|e| e.value).collect()
                            }
                            _ => vec![row],
                        };
                        TestCase {
                            name: format!("{}[{index}] {label}", func.name.name),
                            arguments,
                            span,
                        }
                    })
                    .collect();
                let span = func.span;
                Decl {
                    id: self.next_id(),
                    doc,
                    kind: DeclKind::Func(func),
                    span,
                }
            }
            TokenKind::Kw(Keyword::Struct) => {
                let s = self.parse_struct_decl(doc.clone(), vis, start, bag);
                let span = s.span;
                Decl {
                    id: self.next_id(),
                    doc,
                    kind: DeclKind::Struct(s),
                    span,
                }
            }
            _ if self.at_kw(Keyword::Class) || self.at_actor_decl() => {
                let c = self.parse_class_decl(doc.clone(), vis, start, bag);
                let span = c.span;
                Decl {
                    id: self.next_id(),
                    doc,
                    kind: DeclKind::Class(c),
                    span,
                }
            }
            TokenKind::Kw(Keyword::Enum) => {
                let e = self.parse_enum_decl(doc.clone(), vis, start, bag);
                let span = e.span;
                Decl {
                    id: self.next_id(),
                    doc,
                    kind: DeclKind::Enum(e),
                    span,
                }
            }
            TokenKind::Kw(Keyword::Trait) => {
                let t = self.parse_trait_decl(doc.clone(), vis, start, bag);
                let span = t.span;
                Decl {
                    id: self.next_id(),
                    doc,
                    kind: DeclKind::Trait(t),
                    span,
                }
            }
            TokenKind::Kw(Keyword::Impl) => {
                if vis.is_pub() {
                    bag.emit(
                        Diagnostic::error("`impl` blocks cannot be marked `pub`")
                            .with_code("E0121")
                            .with_primary_label(
                                start,
                                "place `pub` on individual methods inside `impl`",
                            ),
                    );
                }
                let imp = self.parse_impl_decl(doc.clone(), start, bag);
                let span = imp.span;
                Decl {
                    id: self.next_id(),
                    doc,
                    kind: DeclKind::Impl(imp),
                    span,
                }
            }
            TokenKind::Kw(Keyword::Typealias) => {
                let ta = self.parse_typealias_decl(doc.clone(), vis, start, bag);
                let span = ta.span;
                Decl {
                    id: self.next_id(),
                    doc,
                    kind: DeclKind::TypeAlias(ta),
                    span,
                }
            }
            TokenKind::Kw(Keyword::Let) | TokenKind::Kw(Keyword::Var) => {
                let ml = self.parse_module_let_decl(doc.clone(), vis, start, bag);
                let span = ml.span;
                Decl {
                    id: self.next_id(),
                    doc,
                    kind: DeclKind::ModuleLet(ml),
                    span,
                }
            }
            other => {
                let desc = other.describe();
                let hint = match other {
                    TokenKind::Ident(word) => declaration_hint(word),
                    _ => None,
                };
                let err_span = self.cur_span();
                let mut diagnostic =
                    Diagnostic::error(format!("expected declaration, found {desc}"))
                        .with_code("E0100")
                        .with_primary_label(err_span, "expected a top-level declaration");
                if let Some(help) = hint {
                    diagnostic = diagnostic.with_help(help);
                }
                bag.emit(diagnostic);
                self.bump();
                self.sync_to_next_decl();
                Decl {
                    id: self.next_id(),
                    doc,
                    kind: DeclKind::Error,
                    span: start.merge_or_self(err_span),
                }
            }
        }
    }

    fn parse_test_arguments(&mut self, bag: &mut DiagnosticBag) -> (Vec<Expr>, Span) {
        self.grouping_depth += 1;
        if let Some(label) = self.expect_ident(bag)
            && label.name != "arguments"
        {
            bag.emit(
                Diagnostic::error("unknown test argument label")
                    .with_code("E0122")
                    .with_primary_label(label.span, "expected `arguments:`"),
            );
        }
        self.expect(&TokenKind::Colon, bag);
        let rows = self.parse_expr(bag);
        let end = self.expect(&TokenKind::RParen, bag).unwrap_or(rows.span);
        self.grouping_depth = self.grouping_depth.saturating_sub(1);
        if let ExprKind::ArrayLit(values) = rows.kind
            && !values.is_empty()
        {
            return (values, end);
        }
        bag.emit(
            Diagnostic::error("test arguments require a nonempty array literal")
                .with_code("E0122")
                .with_primary_label(rows.span, "provide one element per test case"),
        );
        (Vec::new(), end)
    }

    fn parse_optional_test_attr(&mut self, bag: &mut DiagnosticBag) -> Option<Span> {
        let at_span = self.eat(&TokenKind::At)?;
        match self.cur_kind() {
            TokenKind::Ident(name) if name == "Test" => {
                let name_span = self.bump().span;
                Some(at_span.merge_or_self(name_span))
            }
            TokenKind::Ident(other) => {
                let other = other.clone();
                let name_span = self.bump().span;
                let full = at_span.merge_or_self(name_span);
                bag.emit(
                    Diagnostic::error(format!("unknown attribute `@{other}`"))
                        .with_code("E0122")
                        .with_primary_label(full, "only `@Test` is supported"),
                );
                None
            }
            _ => {
                bag.emit(
                    Diagnostic::error("expected attribute name after `@`")
                        .with_code("E0122")
                        .with_primary_label(at_span, "expected `Test`"),
                );
                None
            }
        }
    }

    fn parse_import_decl(
        &mut self,
        test_attr: Option<Span>,
        bag: &mut DiagnosticBag,
    ) -> ImportDecl {
        let keyword = self.bump().span; // 'import'
        let start = test_attr.unwrap_or(keyword);
        let path = self.parse_path(bag).unwrap_or_else(|| Path {
            segments: Vec::new(),
            span: start,
        });
        let span = start.merge_or_self(path.span);
        self.eat(&TokenKind::Semi);
        ImportDecl {
            id: self.next_id(),
            is_test: test_attr.is_some(),
            path,
            span,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn parse_func_decl(
        &mut self,
        doc: Option<String>,
        test_attr_span: Option<Span>,
        vis: Visibility,
        is_static: bool,
        allow_bodyless: bool,
        start: Span,
        bag: &mut DiagnosticBag,
    ) -> FuncDecl {
        self.bump(); // 'func'
        let name = self
            .expect_ident(bag)
            .unwrap_or_else(|| Ident::new("<error>", self.cur_span()));
        let generics = self.parse_optional_generics(bag);
        let params = self.parse_param_list(bag);

        // Skip the marker so that the rest of the function still parses.
        if let TokenKind::Ident(word) = self.cur_kind()
            && let Some(help) = effect_hint(word)
        {
            let message = format!("functions have no `{word}` marker");
            let span = self.bump().span;
            bag.emit(
                Diagnostic::error(message)
                    .with_code("E0100")
                    .with_primary_label(span, "remove this")
                    .with_help(help),
            );
        }

        let ret_ty = if self.eat(&TokenKind::Arrow).is_some() {
            Some(self.parse_type(bag))
        } else {
            None
        };

        let where_clause = self.parse_optional_where_clause(bag);

        let body = if self.at(&TokenKind::LBrace) {
            Some(self.parse_block(bag))
        } else if allow_bodyless {
            self.eat(&TokenKind::Semi);
            None
        } else {
            let span = self.cur_span();
            bag.emit(
                Diagnostic::error(format!(
                    "expected `{{` to start body of function `{}`",
                    name.name
                ))
                .with_code("E0100")
                .with_primary_label(span, "expected function body"),
            );
            None
        };

        let end = body
            .as_ref()
            .map(|b| b.span)
            .or_else(|| where_clause.as_ref().map(|w| w.span))
            .or_else(|| ret_ty.as_ref().map(|r| r.span))
            .or_else(|| params.last().map(|p| p.span))
            .unwrap_or(name.span);

        FuncDecl {
            id: self.next_id(),
            doc,
            is_test: test_attr_span.is_some(),
            test_attr_span,
            test_cases: Vec::new(),
            vis,
            is_static,
            name,
            generics,
            params,
            ret_ty,
            where_clause,
            body,
            span: start.merge_or_self(end),
        }
    }

    fn parse_init_decl(
        &mut self,
        doc: Option<String>,
        vis: Visibility,
        start: Span,
        bag: &mut DiagnosticBag,
    ) -> InitDecl {
        self.bump(); // 'init'
        let params = self.parse_param_list(bag);
        let where_clause = self.parse_optional_where_clause(bag);
        let body = self.parse_block(bag);
        let span = start.merge_or_self(body.span);
        InitDecl {
            id: self.next_id(),
            doc,
            vis,
            params,
            where_clause,
            body,
            span,
        }
    }

    /// Parses `(param1, param2, ...)` supporting:
    /// - `value: Int` (`SameAsName`)
    /// - `withCollection items: [Int]` (`Explicit("withCollection")`, internal `"items"`)
    /// - `_ items: [Int]` (`Omitted`, internal `"items"`)
    /// - default values `attempts: Int = 3`
    /// - variadic final parameter `_ values: Int...`
    fn parse_param_list(&mut self, bag: &mut DiagnosticBag) -> Vec<Param> {
        let mut params = Vec::new();
        if self.expect(&TokenKind::LParen, bag).is_none() {
            return params;
        }
        self.grouping_depth += 1;

        if !self.at(&TokenKind::RParen) && !self.at_eof() {
            loop {
                let p_start = self.cur_span();

                let (ext_label, int_name) = if let Some(us_span) = self.eat_kw(Keyword::Underscore)
                {
                    if self.at(&TokenKind::Colon) {
                        // `_ : Type`
                        (ParamLabel::Omitted(us_span), Ident::new("_", us_span))
                    } else if let Some(us2) = self.eat_kw(Keyword::Underscore) {
                        (ParamLabel::Omitted(us_span), Ident::new("_", us2))
                    } else if let Some(internal) = self.expect_ident(bag) {
                        (ParamLabel::Omitted(us_span), internal)
                    } else {
                        break;
                    }
                } else if let Some(first) = self.eat_label_ident() {
                    if self.at(&TokenKind::Colon) {
                        // `value: Int`
                        (ParamLabel::SameAsName, first)
                    } else if let Some(us_span) = self.eat_kw(Keyword::Underscore) {
                        (ParamLabel::Explicit(first), Ident::new("_", us_span))
                    } else if let Some(internal) = self.expect_ident(bag) {
                        // `withCollection items: [Int]`
                        (ParamLabel::Explicit(first), internal)
                    } else {
                        break;
                    }
                } else {
                    let span = self.cur_span();
                    bag.emit(
                        Diagnostic::error(format!(
                            "expected parameter name or `_`, found {}",
                            self.cur_kind().describe()
                        ))
                        .with_code("E0100")
                        .with_primary_label(span, "expected parameter"),
                    );
                    break;
                };

                self.expect(&TokenKind::Colon, bag);
                let ty = self.parse_type(bag);

                let is_variadic = self.eat(&TokenKind::DotDotDot).is_some();

                let default = if self.eat(&TokenKind::Eq).is_some() {
                    Some(self.parse_expr(bag))
                } else {
                    None
                };

                let p_end = default.as_ref().map(|d| d.span).unwrap_or(ty.span);

                params.push(Param {
                    id: self.next_id(),
                    ext_label,
                    int_name,
                    ty,
                    default,
                    is_variadic,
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

        self.expect(&TokenKind::RParen, bag);
        self.grouping_depth = self.grouping_depth.saturating_sub(1);
        super::check_parameter_count(bag, params.iter().map(|p| p.span));
        params
    }

    fn parse_synthesized_traits(&mut self, bag: &mut DiagnosticBag) -> Vec<Path> {
        if self.eat(&TokenKind::Colon).is_none() {
            return Vec::new();
        }
        let mut traits = Vec::new();
        while let Some(p) = self.parse_path(bag) {
            traits.push(p);
            if self.eat(&TokenKind::Comma).is_none() {
                break;
            }
        }
        traits
    }

    fn parse_struct_decl(
        &mut self,
        doc: Option<String>,
        vis: Visibility,
        start: Span,
        bag: &mut DiagnosticBag,
    ) -> StructDecl {
        self.bump(); // 'struct'
        let name = self
            .expect_ident(bag)
            .unwrap_or_else(|| Ident::new("<error>", self.cur_span()));
        let generics = self.parse_optional_generics(bag);
        let synthesized_traits = self.parse_synthesized_traits(bag);
        let where_clause = self.parse_optional_where_clause(bag);
        let (fields, computed_props, end) = self.parse_type_member_body(false, bag);

        StructDecl {
            id: self.next_id(),
            doc,
            vis,
            name,
            generics,
            synthesized_traits,
            where_clause,
            fields,
            computed_props,
            span: start.merge_or_self(end),
        }
    }

    fn parse_class_decl(
        &mut self,
        doc: Option<String>,
        vis: Visibility,
        start: Span,
        bag: &mut DiagnosticBag,
    ) -> ClassDecl {
        let is_actor = self.at_actor_decl();
        self.bump(); // 'class' or contextual 'actor'
        let name = self
            .expect_ident(bag)
            .unwrap_or_else(|| Ident::new("<error>", self.cur_span()));
        let generics = self.parse_optional_generics(bag);
        let synthesized_traits = self.parse_synthesized_traits(bag);
        let where_clause = self.parse_optional_where_clause(bag);
        let (fields, computed_props, end) = self.parse_type_member_body(!is_actor, bag);

        ClassDecl {
            id: self.next_id(),
            doc,
            vis,
            is_actor,
            name,
            generics,
            synthesized_traits,
            where_clause,
            fields,
            computed_props,
            span: start.merge_or_self(end),
        }
    }

    fn parse_type_member_body(
        &mut self,
        allows_weak: bool,
        bag: &mut DiagnosticBag,
    ) -> (Vec<FieldDecl>, Vec<ComputedPropDecl>, Span) {
        let mut fields = Vec::new();
        let mut computed_props = Vec::new();
        let open = self.cur_span();

        if self.expect(&TokenKind::LBrace, bag).is_none() {
            return (fields, computed_props, open);
        }

        while !self.at(&TokenKind::RBrace) && !self.at_eof() {
            self.eat_separators();
            if self.at(&TokenKind::RBrace) || self.at_eof() {
                break;
            }

            let member_doc = self.collect_doc_comments();
            if self.at(&TokenKind::RBrace) || self.at_eof() {
                break;
            }

            let member_start = self.cur_span();
            let member_vis = match self.eat_kw(Keyword::Pub) {
                Some(s) => Visibility::Pub(s),
                None => Visibility::Private,
            };

            let weak_span = self.eat_kw(Keyword::Weak);
            let is_weak = weak_span.is_some();

            let is_var = if self.eat_kw(Keyword::Let).is_some() {
                if let Some(ws) = weak_span {
                    bag.emit(
                        Diagnostic::error("`weak` properties must be declared with `var`")
                            .with_code("E0105")
                            .with_primary_label(ws, "replace `weak let` with `weak var`"),
                    );
                }
                false
            } else if self.eat_kw(Keyword::Var).is_some() {
                true
            } else {
                let span = self.cur_span();
                bag.emit(
                    Diagnostic::error(format!(
                        "expected `let`, `var`, or `weak var` field declaration, found {}",
                        self.cur_kind().describe()
                    ))
                    .with_code("E0100")
                    .with_primary_label(span, "expected field declaration"),
                );
                self.bump();
                self.sync_to_next_stmt();
                continue;
            };

            if let Some(ws) = weak_span
                && !allows_weak
            {
                bag.emit(
                    Diagnostic::error("`weak` properties are only allowed on `class` declarations")
                        .with_code("E0105")
                        .with_primary_label(ws, "only a class can declare a `weak` field"),
                );
            }

            let Some(name) = self.expect_ident(bag) else {
                self.sync_to_next_stmt();
                continue;
            };
            self.expect(&TokenKind::Colon, bag);
            let ty = self.parse_type(bag);

            // Computed property `var area: Int { self.width * self.height }`
            if self.at(&TokenKind::LBrace) {
                if !is_var {
                    bag.emit(
                        Diagnostic::error("computed properties must be declared with `var`")
                            .with_code("E0123")
                            .with_primary_label(member_start, "use `var` for computed properties"),
                    );
                }
                if let Some(ws) = weak_span {
                    bag.emit(
                        Diagnostic::error("computed properties cannot be declared `weak`")
                            .with_code("E0105")
                            .with_primary_label(ws, "remove `weak` from computed property"),
                    );
                }
                let body = self.parse_block(bag);
                let span = member_start.merge_or_self(body.span);
                computed_props.push(ComputedPropDecl {
                    id: self.next_id(),
                    doc: member_doc,
                    vis: member_vis,
                    name,
                    ty,
                    body,
                    span,
                });
            } else {
                let default = if self.eat(&TokenKind::Eq).is_some() {
                    Some(self.parse_expr(bag))
                } else {
                    None
                };
                let end = default.as_ref().map(|d| d.span).unwrap_or(ty.span);
                self.eat(&TokenKind::Semi);
                fields.push(FieldDecl {
                    id: self.next_id(),
                    doc: member_doc,
                    vis: member_vis,
                    is_weak,
                    is_var,
                    name,
                    ty,
                    default,
                    span: member_start.merge_or_self(end),
                });
            }
        }

        let close = self
            .expect(&TokenKind::RBrace, bag)
            .unwrap_or_else(|| self.cur_span());
        (fields, computed_props, close)
    }

    fn parse_enum_decl(
        &mut self,
        doc: Option<String>,
        vis: Visibility,
        start: Span,
        bag: &mut DiagnosticBag,
    ) -> EnumDecl {
        self.bump(); // 'enum'
        let name = self
            .expect_ident(bag)
            .unwrap_or_else(|| Ident::new("<error>", self.cur_span()));
        let generics = self.parse_optional_generics(bag);
        let synthesized_traits = self.parse_synthesized_traits(bag);
        let where_clause = self.parse_optional_where_clause(bag);

        let mut cases = Vec::new();
        let open = self.cur_span();
        if self.expect(&TokenKind::LBrace, bag).is_none() {
            return EnumDecl {
                id: self.next_id(),
                doc,
                vis,
                name,
                generics,
                synthesized_traits,
                where_clause,
                cases,
                span: start.merge_or_self(open),
            };
        }

        while !self.at(&TokenKind::RBrace) && !self.at_eof() {
            self.eat_separators();
            if self.at(&TokenKind::RBrace) || self.at_eof() {
                break;
            }
            let case_doc = self.collect_doc_comments();
            if self.at(&TokenKind::RBrace) || self.at_eof() {
                break;
            }
            let case_start = self.cur_span();
            if self.expect_kw(Keyword::Case, bag).is_none() {
                self.bump();
                self.sync_to_next_stmt();
                continue;
            }
            let Some(case_name) = self.expect_ident(bag) else {
                self.sync_to_next_stmt();
                continue;
            };

            let mut payload = Vec::new();
            let mut labels = Vec::new();
            let mut case_end = case_name.span;
            if self.eat(&TokenKind::LParen).is_some() {
                self.grouping_depth += 1;
                if !self.at(&TokenKind::RParen) && !self.at_eof() {
                    loop {
                        let label = if self.peek_nth(1).kind == TokenKind::Colon
                            && let Some(label) = self.eat_label_ident()
                        {
                            self.bump();
                            Some(label)
                        } else {
                            None
                        };
                        labels.push(label);
                        payload.push(self.parse_type(bag));
                        if self.eat(&TokenKind::Comma).is_none() {
                            break;
                        }
                        if self.at(&TokenKind::RParen) {
                            break;
                        }
                    }
                }
                case_end = self
                    .expect(&TokenKind::RParen, bag)
                    .unwrap_or_else(|| self.cur_span());
                self.grouping_depth = self.grouping_depth.saturating_sub(1);
            }

            self.eat(&TokenKind::Semi);
            cases.push(EnumCaseDecl {
                id: self.next_id(),
                doc: case_doc,
                name: case_name,
                labels,
                payload,
                span: case_start.merge_or_self(case_end),
            });
        }

        let end = self
            .expect(&TokenKind::RBrace, bag)
            .unwrap_or_else(|| self.cur_span());

        EnumDecl {
            id: self.next_id(),
            doc,
            vis,
            name,
            generics,
            synthesized_traits,
            where_clause,
            cases,
            span: start.merge_or_self(end),
        }
    }

    fn parse_trait_decl(
        &mut self,
        doc: Option<String>,
        vis: Visibility,
        start: Span,
        bag: &mut DiagnosticBag,
    ) -> TraitDecl {
        self.bump(); // 'trait'
        let name = self
            .expect_ident(bag)
            .unwrap_or_else(|| Ident::new("<error>", self.cur_span()));
        let generics = self.parse_optional_generics(bag);
        let supertraits = if self.eat(&TokenKind::Colon).is_some() {
            self.parse_trait_bound_list(bag)
        } else {
            Vec::new()
        };
        let where_clause = self.parse_optional_where_clause(bag);

        let mut assoc_types = Vec::new();
        let mut methods = Vec::new();

        let open = self.cur_span();
        if self.expect(&TokenKind::LBrace, bag).is_none() {
            return TraitDecl {
                id: self.next_id(),
                doc,
                vis,
                name,
                generics,
                supertraits,
                where_clause,
                assoc_types,
                methods,
                span: start.merge_or_self(open),
            };
        }

        while !self.at(&TokenKind::RBrace) && !self.at_eof() {
            self.eat_separators();
            if self.at(&TokenKind::RBrace) || self.at_eof() {
                break;
            }
            let item_doc = self.collect_doc_comments();
            if self.at(&TokenKind::RBrace) || self.at_eof() {
                break;
            }

            let item_start = self.cur_span();

            // Reject `type Item` inside `trait` with targeted suggestion for `associatedtype Item`
            if matches!(self.cur_kind(), TokenKind::Ident(s) if s == "type") {
                let type_span = self.bump().span;
                let item_name = if let TokenKind::Ident(n) = self.cur_kind() {
                    n.clone()
                } else {
                    "Item".to_string()
                };
                bag.emit(
                    Diagnostic::error(
                        "use `associatedtype` to declare an associated type in a trait",
                    )
                    .with_code("E0124")
                    .with_primary_label(type_span, "`type` is not a keyword in Finch")
                    .with_help(format!(
                        "replace `type {item_name}` with `associatedtype {item_name}`"
                    )),
                );
                // Recover by parsing the associated type name and bounds anyway
                if let Some(assoc_name) = self.expect_ident(bag) {
                    let bounds = if self.eat(&TokenKind::Colon).is_some() {
                        self.parse_trait_bound_list(bag)
                    } else {
                        Vec::new()
                    };
                    let end = bounds.last().map(|b| b.span).unwrap_or(assoc_name.span);
                    assoc_types.push(AssocTypeDecl {
                        id: self.next_id(),
                        doc: item_doc,
                        name: assoc_name,
                        bounds,
                        span: item_start.merge_or_self(end),
                    });
                }
                self.eat(&TokenKind::Semi);
                continue;
            }

            if self.eat_kw(Keyword::Associatedtype).is_some() {
                let Some(assoc_name) = self.expect_ident(bag) else {
                    self.sync_to_next_stmt();
                    continue;
                };
                let bounds = if self.eat(&TokenKind::Colon).is_some() {
                    self.parse_trait_bound_list(bag)
                } else {
                    Vec::new()
                };
                let end = bounds.last().map(|b| b.span).unwrap_or(assoc_name.span);
                self.eat(&TokenKind::Semi);
                assoc_types.push(AssocTypeDecl {
                    id: self.next_id(),
                    doc: item_doc,
                    name: assoc_name,
                    bounds,
                    span: item_start.merge_or_self(end),
                });
                continue;
            }

            let m_vis = match self.eat_kw(Keyword::Pub) {
                Some(s) => Visibility::Pub(s),
                None => Visibility::Private,
            };
            let is_static = self.eat_kw(Keyword::Static).is_some();

            if self.at_kw(Keyword::Func) {
                let method =
                    self.parse_func_decl(item_doc, None, m_vis, is_static, true, item_start, bag);
                methods.push(method);
            } else {
                let span = self.cur_span();
                bag.emit(
                    Diagnostic::error(format!(
                        "expected `associatedtype` or `func` inside `trait`, found {}",
                        self.cur_kind().describe()
                    ))
                    .with_code("E0100")
                    .with_primary_label(span, "unexpected item in trait"),
                );
                self.bump();
                self.sync_to_next_stmt();
            }
        }

        let end = self
            .expect(&TokenKind::RBrace, bag)
            .unwrap_or_else(|| self.cur_span());

        TraitDecl {
            id: self.next_id(),
            doc,
            vis,
            name,
            generics,
            supertraits,
            where_clause,
            assoc_types,
            methods,
            span: start.merge_or_self(end),
        }
    }

    fn parse_impl_decl(
        &mut self,
        doc: Option<String>,
        start: Span,
        bag: &mut DiagnosticBag,
    ) -> ImplDecl {
        self.bump(); // 'impl'
        let generics = self.parse_optional_generics(bag);
        let first_ty = self.parse_type(bag);

        let (trait_ref, target_ty) = if self.eat_kw(Keyword::For).is_some() {
            let tr = self.type_to_trait_bound(first_ty, bag);
            let target = self.parse_type(bag);
            (tr, target)
        } else {
            (None, first_ty)
        };

        let where_clause = self.parse_optional_where_clause(bag);
        let mut items = Vec::new();

        let open = self.cur_span();
        if self.expect(&TokenKind::LBrace, bag).is_none() {
            return ImplDecl {
                id: self.next_id(),
                doc,
                generics,
                trait_ref,
                target_ty,
                where_clause,
                items,
                span: start.merge_or_self(open),
            };
        }

        while !self.at(&TokenKind::RBrace) && !self.at_eof() {
            self.eat_separators();
            if self.at(&TokenKind::RBrace) || self.at_eof() {
                break;
            }
            let item_doc = self.collect_doc_comments();
            if self.at(&TokenKind::RBrace) || self.at_eof() {
                break;
            }

            let item_start = self.cur_span();

            // Reject explicit `associatedtype Item = Int` inside `impl` (`book/plan.md:378`)
            if let Some(assoc_span) = self.eat_kw(Keyword::Associatedtype) {
                bag.emit(
                    Diagnostic::error(
                        "explicit `associatedtype` bindings are not allowed in `impl` blocks",
                    )
                    .with_code("E0125")
                    .with_primary_label(
                        assoc_span,
                        "associated types are inferred from method signatures",
                    )
                    .with_help(
                        "remove this line; Finch infers associated types from the declared `impl` method signatures",
                    ),
                );
                self.sync_to_next_stmt();
                continue;
            }

            let m_vis = match self.eat_kw(Keyword::Pub) {
                Some(s) => Visibility::Pub(s),
                None => Visibility::Private,
            };

            if self.at_kw(Keyword::Init) {
                if trait_ref.is_some() {
                    bag.emit(
                        Diagnostic::error(
                            "`init` declarations are only allowed in inherent `impl Type` blocks",
                        )
                        .with_code("E0120")
                        .with_primary_label(
                            self.cur_span(),
                            "`init` cannot appear in `impl Trait for Type`",
                        ),
                    );
                }
                let init = self.parse_init_decl(item_doc, m_vis, item_start, bag);
                items.push(ImplItem::Init(init));
                continue;
            }

            if matches!(self.cur_kind(), TokenKind::Ident(word) if word == "mutating") {
                let span = self.bump().span;
                bag.emit(
                    Diagnostic::error("struct methods cannot change `self`")
                        .with_code("E0100")
                        .with_primary_label(span, "remove this")
                        .with_help(
                            "return a replacement with `self.copy(field: value)`, or use a class",
                        ),
                );
            }
            let is_static = self.eat_kw(Keyword::Static).is_some();
            if self.at_kw(Keyword::Func) {
                let method =
                    self.parse_func_decl(item_doc, None, m_vis, is_static, false, item_start, bag);
                items.push(ImplItem::Method(method));
            } else {
                let span = self.cur_span();
                let mut diagnostic = Diagnostic::error(format!(
                    "expected `init` or `func` inside `impl`, found {}",
                    self.cur_kind().describe()
                ))
                .with_code("E0100")
                .with_primary_label(span, "unexpected item in `impl`");
                if let Some(help) = match self.cur_kind() {
                    TokenKind::Kw(Keyword::Typealias) => {
                        Some("declare the `typealias` outside the `impl`")
                    }
                    TokenKind::Kw(Keyword::Let | Keyword::Var) => Some(
                        "declare stored fields in the type. For a computed value, use a method",
                    ),
                    _ => None,
                } {
                    diagnostic = diagnostic.with_help(help);
                }
                bag.emit(diagnostic);
                self.bump();
                self.sync_to_next_stmt();
            }
        }

        let end = self
            .expect(&TokenKind::RBrace, bag)
            .unwrap_or_else(|| self.cur_span());

        ImplDecl {
            id: self.next_id(),
            doc,
            generics,
            trait_ref,
            target_ty,
            where_clause,
            items,
            span: start.merge_or_self(end),
        }
    }

    fn parse_typealias_decl(
        &mut self,
        doc: Option<String>,
        vis: Visibility,
        start: Span,
        bag: &mut DiagnosticBag,
    ) -> TypeAliasDecl {
        self.bump(); // 'typealias'
        let name = self
            .expect_ident(bag)
            .unwrap_or_else(|| Ident::new("<error>", self.cur_span()));
        let generics = self.parse_optional_generics(bag);
        self.expect(&TokenKind::Eq, bag);
        let target = self.parse_type(bag);
        let span = start.merge_or_self(target.span);
        self.eat(&TokenKind::Semi);

        TypeAliasDecl {
            id: self.next_id(),
            doc,
            vis,
            name,
            generics,
            target,
            span,
        }
    }

    fn parse_module_let_decl(
        &mut self,
        doc: Option<String>,
        vis: Visibility,
        start: Span,
        bag: &mut DiagnosticBag,
    ) -> ModuleLetDecl {
        let is_var = self.at_kw(Keyword::Var);
        self.bump(); // 'let' | 'var'
        let name = self
            .expect_ident(bag)
            .unwrap_or_else(|| Ident::new("<error>", self.cur_span()));
        let ty = if self.eat(&TokenKind::Colon).is_some() {
            Some(self.parse_type(bag))
        } else {
            None
        };
        self.expect(&TokenKind::Eq, bag);
        let init = self.parse_expr(bag);
        let span = start.merge_or_self(init.span);
        self.eat(&TokenKind::Semi);

        ModuleLetDecl {
            id: self.next_id(),
            doc,
            vis,
            is_var,
            name,
            ty,
            init,
            span,
        }
    }
}
