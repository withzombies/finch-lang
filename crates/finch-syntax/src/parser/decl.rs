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

        let vis = self.eat_visibility();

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
        let name = self.expect_name(bag);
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

        let ret_ty = self.eat(&TokenKind::Arrow).map(|_| self.parse_type(bag));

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
            is_property: false,
            name,
            generics,
            params,
            ret_ty,
            where_clause,
            body,
            span: start.merge_or_self(end),
        }
    }

    /// `var count: Int` in a trait, with a body for a default, and
    /// `var count: Int { ... }` in an implementation of a trait.
    fn parse_trait_property(
        &mut self,
        doc: Option<String>,
        vis: Visibility,
        allow_bodyless: bool,
        start: Span,
        bag: &mut DiagnosticBag,
    ) -> Option<FuncDecl> {
        self.bump(); // 'var'
        let Some(name) = self.expect_ident(bag) else {
            self.sync_to_next_stmt();
            return None;
        };
        self.expect(&TokenKind::Colon, bag);
        let ty = self.parse_type(bag);
        let accessor = |kind: &TokenKind| matches!(kind, TokenKind::Ident(word) if word == "get" || word == "set");
        let mut body = None;
        let mut end = ty.span;
        if allow_bodyless
            && self.at(&TokenKind::LBrace)
            && accessor(&self.peek_nth(1).kind)
            && (self.peek_nth(2).kind == TokenKind::RBrace || accessor(&self.peek_nth(2).kind))
        {
            let mut braces = self.cur_span();
            while !self.at(&TokenKind::RBrace) && !self.at(&TokenKind::Eof) {
                self.bump();
            }
            braces = braces.merge_or_self(self.bump().span);
            let shown = self.source_slice(ty.span);
            bag.emit(
                Diagnostic::error("a property of a trait has no `get` or `set`")
                    .with_code("E0123")
                    .with_primary_label(braces, "remove this")
                    .with_help(format!(
                        "write `var {}: {shown}`. A trait can only read it. Use a method for a change",
                        name.name
                    )),
            );
        } else if self.at(&TokenKind::LBrace) {
            let block = self.parse_block(bag);
            end = block.span;
            body = Some(block);
        } else if self.at(&TokenKind::Eq) || !allow_bodyless {
            let (message, help) = if allow_bodyless {
                (
                    "a property of a trait has no stored value",
                    format!("write a default as `var {}: ... {{ value }}`", name.name),
                )
            } else {
                (
                    "a stored field belongs in the type",
                    format!(
                        "a field `{0}` of the type satisfies the trait without this line. Compute it with `var {0}: ... {{ value }}`",
                        name.name
                    ),
                )
            };
            bag.emit(
                Diagnostic::error(message)
                    .with_code("E0123")
                    .with_primary_label(self.cur_span(), "expected a body `{ ... }`")
                    .with_help(help),
            );
            self.sync_to_next_stmt();
            return None;
        }
        self.eat(&TokenKind::Semi);
        Some(FuncDecl {
            id: self.next_id(),
            doc,
            is_test: false,
            test_attr_span: None,
            test_cases: Vec::new(),
            vis,
            is_static: false,
            is_property: true,
            name,
            generics: Vec::new(),
            params: Vec::new(),
            ret_ty: Some(ty),
            where_clause: None,
            body,
            span: start.merge_or_self(end),
        })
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
        self.finish_brackets(&TokenKind::RParen, bag, |this, bag| {
            if !this.at(&TokenKind::RParen) && !this.at_eof() {
                loop {
                    let p_start = this.cur_span();

                    let (ext_label, int_name) =
                        if let Some(us_span) = this.eat_kw(Keyword::Underscore) {
                            if this.at(&TokenKind::Colon) {
                                // `_ : Type`
                                (ParamLabel::Omitted(us_span), Ident::new("_", us_span))
                            } else if let Some(us2) = this.eat_kw(Keyword::Underscore) {
                                (ParamLabel::Omitted(us_span), Ident::new("_", us2))
                            } else if let Some(internal) = this.expect_ident(bag) {
                                (ParamLabel::Omitted(us_span), internal)
                            } else {
                                break;
                            }
                        } else if let Some(first) = this.eat_label_ident() {
                            if this.at(&TokenKind::Colon) {
                                // `value: Int`
                                (ParamLabel::SameAsName, first)
                            } else if let Some(us_span) = this.eat_kw(Keyword::Underscore) {
                                (ParamLabel::Explicit(first), Ident::new("_", us_span))
                            } else if let Some(internal) = this.expect_ident(bag) {
                                // `withCollection items: [Int]`
                                (ParamLabel::Explicit(first), internal)
                            } else {
                                break;
                            }
                        } else {
                            let span = this.cur_span();
                            bag.emit(
                                Diagnostic::error(format!(
                                    "expected parameter name or `_`, found {}",
                                    this.cur_kind().describe()
                                ))
                                .with_code("E0100")
                                .with_primary_label(span, "expected parameter"),
                            );
                            break;
                        };

                    this.expect(&TokenKind::Colon, bag);
                    let ty = this.parse_type(bag);

                    let is_variadic = this.eat(&TokenKind::DotDotDot).is_some();

                    let default = this.eat(&TokenKind::Eq).map(|_| this.parse_expr(bag));

                    let p_end = default.as_ref().map(|d| d.span).unwrap_or(ty.span);

                    params.push(Param {
                        id: this.next_id(),
                        ext_label,
                        int_name,
                        ty,
                        default,
                        is_variadic,
                        span: p_start.merge_or_self(p_end),
                    });

                    if !this.eat_comma_in_parens() {
                        break;
                    }
                }
            }
        });
        super::check_parameter_count(bag, params.iter().map(|p| p.span));
        params
    }

    /// The name of a declaration, or a placeholder after reporting its absence.
    fn expect_name(&mut self, bag: &mut DiagnosticBag) -> Ident {
        self.expect_ident(bag)
            .unwrap_or_else(|| Ident::new("<error>", self.cur_span()))
    }

    /// Doc comment and start of the next member before the closing brace.
    fn next_member(&mut self) -> Option<(Option<String>, Span)> {
        self.eat_separators();
        if self.at(&TokenKind::RBrace) || self.at_eof() {
            return None;
        }
        let doc = self.collect_doc_comments();
        (!self.at(&TokenKind::RBrace) && !self.at_eof()).then(|| (doc, self.cur_span()))
    }

    /// Read `{ member ... }` and return the closing brace. A member that
    /// cannot be read skips to the next one.
    fn parse_members(
        &mut self,
        bag: &mut DiagnosticBag,
        mut member: impl FnMut(&mut Self, &mut DiagnosticBag, Option<String>, Span),
    ) -> Span {
        let open = self.cur_span();
        if self.expect(&TokenKind::LBrace, bag).is_none() {
            return open;
        }
        while let Some((doc, start)) = self.next_member() {
            member(self, bag, doc, start);
        }
        self.expect_or_here(&TokenKind::RBrace, bag)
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
        let name = self.expect_name(bag);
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
        let name = self.expect_name(bag);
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
        let close = self.parse_members(bag, |this, bag, member_doc, member_start| {
            let member_vis = this.eat_visibility();

            let weak_span = this.eat_kw(Keyword::Weak);
            let is_weak = weak_span.is_some();

            let is_var = if this.eat_kw(Keyword::Let).is_some() {
                if let Some(ws) = weak_span {
                    bag.emit(
                        Diagnostic::error("`weak` properties must be declared with `var`")
                            .with_code("E0105")
                            .with_primary_label(ws, "replace `weak let` with `weak var`"),
                    );
                }
                false
            } else if this.eat_kw(Keyword::Var).is_some() {
                true
            } else {
                let span = this.cur_span();
                let mut diagnostic = Diagnostic::error(format!(
                    "expected `let`, `var`, or `weak var` field declaration, found {}",
                    this.cur_kind().describe()
                ))
                .with_code("E0100")
                .with_primary_label(span, "expected field declaration");
                if this.at_kw(Keyword::Static) {
                    diagnostic = diagnostic
                        .with_help("put `static let` and `static func` in an `impl` of this type");
                }
                bag.emit(diagnostic);
                this.bump();
                this.sync_to_next_stmt();
                return;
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

            let Some(name) = this.expect_ident(bag) else {
                this.sync_to_next_stmt();
                return;
            };
            this.expect(&TokenKind::Colon, bag);
            let ty = this.parse_type(bag);

            // Computed property `var area: Int { this.width * this.height }`
            if this.at(&TokenKind::LBrace) {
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
                let body = this.parse_block(bag);
                let span = member_start.merge_or_self(body.span);
                computed_props.push(ComputedPropDecl {
                    id: this.next_id(),
                    doc: member_doc,
                    vis: member_vis,
                    name,
                    ty,
                    body,
                    span,
                });
            } else {
                let default = this.eat(&TokenKind::Eq).map(|_| this.parse_expr(bag));
                let end = default.as_ref().map(|d| d.span).unwrap_or(ty.span);
                this.eat(&TokenKind::Semi);
                fields.push(FieldDecl {
                    id: this.next_id(),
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
        });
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
        let name = self.expect_name(bag);
        let generics = self.parse_optional_generics(bag);
        let synthesized_traits = self.parse_synthesized_traits(bag);
        let where_clause = self.parse_optional_where_clause(bag);

        let mut cases = Vec::new();
        let end = self.parse_members(bag, |this, bag, case_doc, case_start| {
            if this.expect_kw(Keyword::Case, bag).is_none() {
                this.bump();
                this.sync_to_next_stmt();
                return;
            }
            let Some(case_name) = this.expect_ident(bag) else {
                this.sync_to_next_stmt();
                return;
            };

            let mut payload = Vec::new();
            let mut labels = Vec::new();
            let mut defaults = Vec::new();
            let mut case_end = case_name.span;
            if this.eat(&TokenKind::LParen).is_some() {
                let (values, end) = this.finish_list(bag, |this, bag| {
                    let label = this.eat_label_colon();
                    let ty = this.parse_type(bag);
                    let default = this.eat(&TokenKind::Eq).map(|_| this.parse_expr(bag));
                    (label, ty, default)
                });
                for (label, ty, default) in values {
                    labels.push(label);
                    payload.push(ty);
                    defaults.push(default);
                }
                case_end = end;
            }

            this.eat(&TokenKind::Semi);
            cases.push(EnumCaseDecl {
                id: this.next_id(),
                doc: case_doc,
                name: case_name,
                labels,
                payload,
                defaults,
                span: case_start.merge_or_self(case_end),
            });
        });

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
        let name = self.expect_name(bag);
        let generics = self.parse_optional_generics(bag);
        let supertraits = self.parse_optional_bounds(bag);
        if let Some(clause) = self.parse_optional_where_clause(bag) {
            bag.emit(
                Diagnostic::error("a trait cannot have a `where` clause")
                    .with_code("E0130")
                    .with_primary_label(clause.span, "remove this")
                    .with_help(
                        "write the condition after each method that needs it, as in `func has(_ item: Self.Item) -> Bool where Self.Item: Equatable`",
                    ),
            );
        }

        let mut assoc_types = Vec::new();
        let mut methods = Vec::new();

        let end = self.parse_members(bag, |this, bag, item_doc, item_start| {
            // Reject `type Item` inside `trait` with targeted suggestion for `associatedtype Item`
            if matches!(this.cur_kind(), TokenKind::Ident(s) if s == "type") {
                let type_span = this.bump().span;
                let item_name = if let TokenKind::Ident(n) = this.cur_kind() {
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
                assoc_types.extend(this.parse_assoc_type(item_doc, item_start, bag));
                this.eat(&TokenKind::Semi);
                return;
            }

            if this.eat_kw(Keyword::Associatedtype).is_some() {
                match this.parse_assoc_type(item_doc, item_start, bag) {
                    Some(assoc) => {
                        this.eat(&TokenKind::Semi);
                        assoc_types.push(assoc);
                    }
                    None => this.sync_to_next_stmt(),
                }
                return;
            }

            let m_vis = this.eat_visibility();
            let is_static = this.eat_kw(Keyword::Static).is_some();

            if this.at_kw(Keyword::Func) {
                let method =
                    this.parse_func_decl(item_doc, None, m_vis, is_static, true, item_start, bag);
                methods.push(method);
            } else if !is_static && this.at_kw(Keyword::Var) {
                methods.extend(this.parse_trait_property(item_doc, m_vis, true, item_start, bag));
            } else {
                let span = this.cur_span();
                let mut diagnostic = Diagnostic::error(format!(
                    "expected `associatedtype`, `func` or `var` inside `trait`, found {}",
                    this.cur_kind().describe()
                ))
                .with_code("E0100")
                .with_primary_label(span, "unexpected item in trait");
                if this.at_kw(Keyword::Let) {
                    diagnostic = diagnostic.with_help(
                        "write `var`. A `let` field of a type also satisfies the property",
                    );
                } else if this.at_kw(Keyword::Var) {
                    diagnostic =
                        diagnostic.with_help("write `static func`. Only a value has properties");
                }
                bag.emit(diagnostic);
                this.bump();
                this.sync_to_next_stmt();
            }
        });

        TraitDecl {
            id: self.next_id(),
            doc,
            vis,
            name,
            generics,
            supertraits,
            assoc_types,
            methods,
            span: start.merge_or_self(end),
        }
    }

    /// The name and the bounds after `associatedtype`.
    fn parse_assoc_type(
        &mut self,
        doc: Option<String>,
        start: Span,
        bag: &mut DiagnosticBag,
    ) -> Option<AssocTypeDecl> {
        let name = self.expect_ident(bag)?;
        let bounds = self.parse_optional_bounds(bag);
        let end = bounds.last().map_or(name.span, |b| b.span);
        Some(AssocTypeDecl {
            id: self.next_id(),
            doc,
            name,
            bounds,
            span: start.merge_or_self(end),
        })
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

        let end = self.parse_members(bag, |this, bag, item_doc, item_start| {
            // Reject explicit `associatedtype Item = Int` inside `impl` (`book/plan.md:378`)
            if let Some(assoc_span) = this.eat_kw(Keyword::Associatedtype) {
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
                this.sync_to_next_stmt();
                return;
            }

            let m_vis = this.eat_visibility();

            if this.at_kw(Keyword::Init) {
                if trait_ref.is_some() {
                    bag.emit(
                        Diagnostic::error(
                            "`init` declarations are only allowed in inherent `impl Type` blocks",
                        )
                        .with_code("E0120")
                        .with_primary_label(
                            this.cur_span(),
                            "`init` cannot appear in `impl Trait for Type`",
                        ),
                    );
                }
                let init = this.parse_init_decl(item_doc, m_vis, item_start, bag);
                items.push(ImplItem::Init(init));
                return;
            }

            if matches!(this.cur_kind(), TokenKind::Ident(word) if word == "mutating") {
                let span = this.bump().span;
                bag.emit(
                    Diagnostic::error("struct methods cannot change `self`")
                        .with_code("E0100")
                        .with_primary_label(span, "remove this")
                        .with_help(
                            "return a replacement with `self.copy(field: value)`, or use a class",
                        ),
                );
            }
            let is_static = this.eat_kw(Keyword::Static).is_some();
            if this.at_kw(Keyword::Func) {
                let method =
                    this.parse_func_decl(item_doc, None, m_vis, is_static, false, item_start, bag);
                items.push(ImplItem::Method(method));
            } else if !is_static && trait_ref.is_some() && this.at_kw(Keyword::Var) {
                let property = this.parse_trait_property(item_doc, m_vis, false, item_start, bag);
                items.extend(property.map(ImplItem::Method));
            } else if is_static && this.at_kw(Keyword::Let) {
                if trait_ref.is_some() {
                    let target = this.source_slice(target_ty.span);
                    bag.emit(
                        Diagnostic::error(
                            "`static let` is only allowed in inherent `impl Type` blocks",
                        )
                        .with_code("E0120")
                        .with_primary_label(
                            this.cur_span(),
                            "a constant is not part of a trait",
                        )
                        .with_help(format!("put `static let` in `impl {target}`")),
                    );
                }
                let binding = this.parse_module_let_decl(item_doc, m_vis, item_start, bag);
                items.push(ImplItem::Constant(binding));
            } else {
                let span = this.cur_span();
                let mut diagnostic = Diagnostic::error(format!(
                    "expected `init` or `func` inside `impl`, found {}",
                    this.cur_kind().describe()
                ))
                .with_code("E0100")
                .with_primary_label(span, "unexpected item in `impl`");
                if let Some(help) = match this.cur_kind() {
                    TokenKind::Kw(Keyword::Typealias) => {
                        Some("declare the `typealias` outside the `impl`")
                    }
                    TokenKind::Kw(Keyword::Var) if is_static => Some(
                        "use `static let` for a constant, and a module-level `Atomic` for a counter",
                    ),
                    TokenKind::Kw(Keyword::Let) => Some(
                        "declare stored fields in the type, or write `static let` for a constant of the type",
                    ),
                    TokenKind::Kw(Keyword::Var) => Some(
                        "declare stored fields in the type. For a computed value, use a method",
                    ),
                    _ => None,
                } {
                    diagnostic = diagnostic.with_help(help);
                }
                bag.emit(diagnostic);
                this.bump();
                this.sync_to_next_stmt();
            }
        });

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
        let name = self.expect_name(bag);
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
        let name = self.expect_name(bag);
        let ty = self.eat(&TokenKind::Colon).map(|_| self.parse_type(bag));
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
