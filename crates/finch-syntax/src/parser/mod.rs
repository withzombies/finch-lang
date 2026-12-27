//! Recursive-descent and Pratt parser for Finch.

mod conditions;
mod decl;
mod expr;
mod fields;
mod local_decl;
mod pat;
mod stmt;
mod test_options;
mod trailing_closure;
mod ty;

use std::borrow::Cow;

use finch_diagnostics::{BytePos, Diagnostic, DiagnosticBag, DiagnosticCode, FileId, Span, codes};

use crate::ast::{
    Block, Expr, ExprKind, Ident, NodeId, NodeIdGen, Path, Pattern, PatternKind, SourceFile,
    TypeExpr, TypeKind, Visibility,
};
use crate::lexer::newlines;
use crate::lexer::token::{Keyword, Token, TokenKind};

/// Count source parameters before lowering adds a receiver, closure
/// environment or result pointer. Parse the rest for editor recovery.
fn check_parameter_count(bag: &mut DiagnosticBag, mut parameters: impl Iterator<Item = Span>) {
    const MAX_PARAMETERS: usize = 32;
    if let Some(span) = parameters.nth(MAX_PARAMETERS) {
        bag.emit(
            Diagnostic::error(format!(
                "functions can have at most {MAX_PARAMETERS} parameters"
            ))
            .with_code(codes::E0128)
            .with_primary_label(
                span,
                format!("parameter {} exceeds the limit", MAX_PARAMETERS + 1),
            )
            .with_help("group related arguments in a struct or split the function"),
        );
    }
}

/// The word that introduces a declaration, after any `@Test` and `pub`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeclHead {
    Import,
    Func,
    Static,
    Struct,
    Class,
    /// The contextual identifier `actor`.
    Actor,
    Enum,
    Trait,
    Impl,
    Typealias,
    Let,
    Var,
}

impl DeclHead {
    /// The head that `kind` spells at a place where only a declaration can
    /// start. There `actor` always introduces a type.
    fn at(kind: &TokenKind) -> Option<Self> {
        Some(match kind {
            TokenKind::Kw(Keyword::Import) => Self::Import,
            TokenKind::Kw(Keyword::Func) => Self::Func,
            TokenKind::Kw(Keyword::Static) => Self::Static,
            TokenKind::Kw(Keyword::Struct) => Self::Struct,
            TokenKind::Kw(Keyword::Class) => Self::Class,
            TokenKind::Ident(name) if name == "actor" => Self::Actor,
            TokenKind::Kw(Keyword::Enum) => Self::Enum,
            TokenKind::Kw(Keyword::Trait) => Self::Trait,
            TokenKind::Kw(Keyword::Impl) => Self::Impl,
            TokenKind::Kw(Keyword::Typealias) => Self::Typealias,
            TokenKind::Kw(Keyword::Let) => Self::Let,
            TokenKind::Kw(Keyword::Var) => Self::Var,
            _ => return None,
        })
    }
}

/// The declaration that `kind` starts when the token after it is `next`.
/// Use this where a statement could start too: `actor` is then an ordinary
/// identifier unless a name follows it.
pub fn starts_declaration(kind: &TokenKind, next: Option<&TokenKind>) -> Option<DeclHead> {
    let head = DeclHead::at(kind)?;
    (head != DeclHead::Actor || matches!(next, Some(TokenKind::Ident(_)))).then_some(head)
}

/// Stateful recursive-descent & Pratt parser over a preprocessed token stream.
pub struct Parser<'src> {
    file_id: FileId,
    source: &'src str,
    tokens: Cow<'src, [Token]>,
    pos: usize,
    /// The rest of a token whose start ended a type, as in `A<B<C>>`.
    pending: Option<Token>,
    /// Each `=` that such a split separated from the type before it.
    split_equals: Vec<BytePos>,
    /// Depth of enclosing `(...)`, `[...]` and f-string field groupings (reset inside `{ ... }`).
    grouping_depth: usize,
    /// Whether `{` may attach as a trailing closure to a call expression.
    /// Set to `false` inside outer `if`, `while`, `for`, `match` headers.
    allow_trailing_closure: bool,
    ids: NodeIdGen,
    eof_token: Token,
    nesting: Nesting,
    /// Number of active speculative lookahead checkpoints. When zero, `bump`
    /// can move `String` payloads out of `self.tokens` without cloning.
    checkpoint_depth: usize,
    // Number of diagnostics to keep when unwinding a truncated declaration.
    overflow: Option<usize>,
    /// Errors for declarations inside functions, reported after the file.
    local_decls: Vec<Diagnostic>,
}

/// Snapshot of parser position used for bounded speculative lookahead (e.g. generic call `<T>(...)`
/// and closure headers `{ x, y in ... }`).
#[derive(Debug, Clone)]
struct ParserCheckpoint {
    pos: usize,
    pending: Option<Token>,
    split_equals_len: usize,
    grouping_depth: usize,
    allow_trailing_closure: bool,
    ids: NodeIdGen,
    diag_len: usize,
    local_decls_len: usize,
    nesting: Nesting,
}

/// Count both active recursive calls and the height of the result. A long
/// left-associative sum or postfix chain uses a loop in the parser but is
/// recursive when later passes visit, clone or drop the tree.
#[derive(Clone, Copy, Debug, Default)]
struct Nesting {
    depth: usize,
    height: usize,
}

impl<'src> Parser<'src> {
    /// Creates a new parser for `file_id`, original `source`, and lexed/preprocessed `tokens`.
    pub fn new(file_id: FileId, source: &'src str, tokens: impl Into<Cow<'src, [Token]>>) -> Self {
        let eof_pos = source.len() as u32;
        let eof_span = Span::point(file_id, BytePos(eof_pos));
        let eof_token = Token::new(TokenKind::Eof, eof_span, false, false);
        Self {
            file_id,
            source,
            tokens: tokens.into(),
            pos: 0,
            pending: None,
            split_equals: Vec::new(),
            grouping_depth: 0,
            allow_trailing_closure: true,
            ids: NodeIdGen::new(),
            eof_token,
            nesting: Nesting::default(),
            checkpoint_depth: 0,
            overflow: None,
            local_decls: Vec::new(),
        }
    }

    /// Parses a complete `.finch` source file into a [`SourceFile`] AST.
    pub fn parse_source_file(&mut self, bag: &mut DiagnosticBag) -> SourceFile {
        let mut decls = Vec::new();
        let start_span = self.cur_span();

        loop {
            self.eat_separators();
            if self.at_eof() {
                break;
            }
            let before = self.pos;
            let decl = self.parse_decl(bag);
            if let Some(retain) = self.overflow {
                // A skipped suffix would otherwise produce one missing
                // delimiter diagnostic per enclosing expression.
                bag.truncate(retain);
                break;
            }
            decls.push(decl);
            // Guarantee forward progress on error recovery
            if self.pos == before && !self.at_eof() {
                self.bump();
            }
        }

        if self.overflow.is_none() {
            for diagnostic in self.local_decls.drain(..) {
                bag.emit(diagnostic);
            }
        }

        let end_span = decls.last().map(|d| d.span).unwrap_or(start_span);
        SourceFile {
            file: self.file_id,
            decls,
            span: start_span.merge_or_self(end_span),
            tree_height: self.nesting.height,
        }
    }

    /// Where a type ends inside a token such as `>>=`. A space there gives
    /// the same program.
    pub fn split_equals(&self) -> &[BytePos] {
        &self.split_equals
    }

    pub(crate) fn next_id(&mut self) -> NodeId {
        self.ids.next_id()
    }

    fn expr(&mut self, kind: ExprKind, span: Span) -> Expr {
        let id = self.next_id();
        Expr { id, kind, span }
    }

    /// An expression that is the current token.
    fn token_expr(&mut self, kind: ExprKind) -> Expr {
        let span = self.bump().span;
        self.expr(kind, span)
    }

    fn token_pattern(&mut self, kind: PatternKind) -> Pattern {
        let span = self.bump().span;
        self.pattern(kind, span)
    }

    fn pattern(&mut self, kind: PatternKind, span: Span) -> Pattern {
        let id = self.next_id();
        Pattern { id, kind, span }
    }

    fn empty_block(&mut self, span: Span) -> Block {
        Block {
            id: self.next_id(),
            stmts: Vec::new(),
            span,
        }
    }

    fn type_expr(&mut self, kind: TypeKind, span: Span) -> TypeExpr {
        let id = self.next_id();
        TypeExpr { id, kind, span }
    }

    /// Read the content of brackets, whose first token is already consumed,
    /// and the closing token. Newlines and trailing closures are allowed.
    fn finish_brackets<T>(
        &mut self,
        close: &TokenKind,
        bag: &mut DiagnosticBag,
        content: impl FnOnce(&mut Self, &mut DiagnosticBag) -> T,
    ) -> (T, Span) {
        self.grouping_depth += 1;
        let allowed = std::mem::replace(&mut self.allow_trailing_closure, true);
        let value = content(self, bag);
        let end = self.expect_or_here(close, bag);
        self.grouping_depth = self.grouping_depth.saturating_sub(1);
        self.allow_trailing_closure = allowed;
        (value, end)
    }

    /// Read the content of braces like a new statement context, and the
    /// closing token. The opening one is already consumed.
    fn finish_braces<T>(
        &mut self,
        bag: &mut DiagnosticBag,
        content: impl FnOnce(&mut Self, &mut DiagnosticBag) -> T,
    ) -> (T, Span) {
        let depth = std::mem::take(&mut self.grouping_depth);
        let allowed = std::mem::replace(&mut self.allow_trailing_closure, true);
        let value = content(self, bag);
        let end = self.expect_or_here(&TokenKind::RBrace, bag);
        self.grouping_depth = depth;
        self.allow_trailing_closure = allowed;
        (value, end)
    }

    /// Like [`Self::finish_brackets`] for zero or more items before `close`,
    /// with an optional final comma.
    fn finish_list<T>(
        &mut self,
        close: &TokenKind,
        bag: &mut DiagnosticBag,
        mut item: impl FnMut(&mut Self, &mut DiagnosticBag) -> T,
    ) -> (Vec<T>, Span) {
        self.finish_list_while(close, bag, |this, bag| Some(item(this, bag)))
    }

    /// Like [`Self::finish_list`], and an item that is `None` ends the list
    /// where it has reported its error.
    fn finish_list_while<T>(
        &mut self,
        close: &TokenKind,
        bag: &mut DiagnosticBag,
        mut item: impl FnMut(&mut Self, &mut DiagnosticBag) -> Option<T>,
    ) -> (Vec<T>, Span) {
        self.finish_brackets(close, bag, |this, bag| {
            let mut items = Vec::new();
            if !this.at(close) && !this.at_eof() {
                while let Some(item) = item(this, bag) {
                    items.push(item);
                    if !this.eat_comma_before(close) {
                        break;
                    }
                }
            }
            items
        })
    }

    pub(crate) fn source_slice(&self, span: Span) -> &'src str {
        if span.is_dummy() {
            return "";
        }
        let range = span.range();
        self.source.get(range).unwrap_or("")
    }

    fn checkpoint(&self, bag: &DiagnosticBag) -> ParserCheckpoint {
        ParserCheckpoint {
            pos: self.pos,
            pending: self.pending.clone(),
            split_equals_len: self.split_equals.len(),
            grouping_depth: self.grouping_depth,
            allow_trailing_closure: self.allow_trailing_closure,
            ids: self.ids.clone(),
            diag_len: bag.len(),
            local_decls_len: self.local_decls.len(),
            nesting: self.nesting,
        }
    }

    fn restore(&mut self, cp: ParserCheckpoint, bag: &mut DiagnosticBag) {
        if self.overflow.is_some() {
            return;
        }
        self.nesting = cp.nesting;
        self.pos = cp.pos;
        self.pending = cp.pending;
        self.split_equals.truncate(cp.split_equals_len);
        self.grouping_depth = cp.grouping_depth;
        self.allow_trailing_closure = cp.allow_trailing_closure;
        self.ids = cp.ids;
        self.local_decls.truncate(cp.local_decls_len);
        bag.truncate(cp.diag_len);
    }

    /// Runs a bounded speculative parse `attempt`, rolling back parser state and
    /// diagnostics if `attempt` returns `None`. Preserves token string payloads
    /// while speculative lookahead is active.
    pub(crate) fn speculative<T>(
        &mut self,
        bag: &mut DiagnosticBag,
        attempt: impl FnOnce(&mut Self, &mut DiagnosticBag, usize) -> Option<T>,
    ) -> Option<T> {
        let cp = self.checkpoint(bag);
        self.checkpoint_depth += 1;
        let result = attempt(self, bag, cp.diag_len);
        self.checkpoint_depth -= 1;
        if result.is_none() {
            self.restore(cp, bag);
        }
        result
    }

    fn enter(&mut self, bag: &mut DiagnosticBag) -> Option<usize> {
        if self.nesting.depth >= crate::MAX_NESTING || self.overflow.is_some() {
            self.stop_at_limit(self.cur_span(), bag);
            return None;
        }
        self.nesting.depth += 1;
        Some(std::mem::replace(&mut self.nesting.height, 1))
    }

    fn leave(&mut self, parent: usize) {
        self.nesting.depth -= 1;
        self.nesting.height = parent.max(self.nesting.height + 1);
    }

    /// Parse one nested node, or `None` past the limit for the depth.
    fn nested<T>(
        &mut self,
        bag: &mut DiagnosticBag,
        parse: impl FnOnce(&mut Self, &mut DiagnosticBag) -> T,
    ) -> Option<T> {
        let parent = self.enter(bag)?;
        let node = parse(self, bag);
        self.leave(parent);
        Some(node)
    }

    fn wrap_node(&mut self, span: Span, bag: &mut DiagnosticBag) {
        self.nesting.height += 1;
        if self.nesting.depth + self.nesting.height > crate::MAX_TREE_HEIGHT {
            self.stop_at_limit(span, bag);
        }
    }

    fn stop_at_limit(&mut self, span: Span, bag: &mut DiagnosticBag) {
        if self.overflow.is_none() {
            bag.emit(crate::too_deep(span));
            self.overflow = Some(bag.len());
        }
        self.pos = self.tokens.len();
        self.pending = None;
    }

    pub(crate) fn cur(&self) -> &Token {
        self.tokens.get(self.pos).unwrap_or(&self.eof_token)
    }

    pub(crate) fn peek_nth(&self, offset: usize) -> &Token {
        self.tokens
            .get(self.pos + offset)
            .unwrap_or(&self.eof_token)
    }

    pub(crate) fn cur_kind(&self) -> &TokenKind {
        &self.pending.as_ref().unwrap_or_else(|| self.cur()).kind
    }

    pub(crate) fn cur_span(&self) -> Span {
        self.pending.as_ref().unwrap_or_else(|| self.cur()).span
    }

    pub(crate) fn cur_has_leading_newline(&self) -> bool {
        self.pending.is_none() && self.cur().has_leading_newline
    }

    pub(crate) fn cur_has_leading_whitespace(&self) -> bool {
        self.pending.is_none() && self.cur().has_leading_whitespace
    }

    pub(crate) fn at(&self, kind: &TokenKind) -> bool {
        self.cur_kind() == kind
    }

    pub(crate) fn at_kw(&self, kw: Keyword) -> bool {
        *self.cur_kind() == TokenKind::Kw(kw)
    }

    pub(crate) fn at_eof(&self) -> bool {
        self.pending.is_none() && matches!(self.cur().kind, TokenKind::Eof)
    }

    pub(crate) fn bump(&mut self) -> Token {
        if let Some(rest) = self.pending.take() {
            return rest;
        }
        if self.checkpoint_depth == 0
            && let Cow::Owned(tokens) = &mut self.tokens
            && let Some(slot) = tokens.get_mut(self.pos)
        {
            if matches!(slot.kind, TokenKind::Eof) {
                return slot.clone();
            }
            let tok = Token {
                kind: slot.kind.take_payload(),
                span: slot.span,
                has_leading_whitespace: slot.has_leading_whitespace,
                has_leading_newline: slot.has_leading_newline,
            };
            self.pos += 1;
            return tok;
        }
        let tok = self.cur().clone();
        if self.pos < self.tokens.len() && !matches!(tok.kind, TokenKind::Eof) {
            self.pos += 1;
        }
        tok
    }

    /// Consumes a `>` that closes a generic list, also at the start of `>>`,
    /// `>=` or `>>=`.
    pub(crate) fn eat_gt(&mut self) -> Option<Span> {
        let rest = match self.cur_kind() {
            TokenKind::Gt => return Some(self.bump().span),
            TokenKind::GtGt => TokenKind::Gt,
            TokenKind::GtEq => TokenKind::Eq,
            TokenKind::GtGtEq => TokenKind::GtEq,
            _ => return None,
        };
        Some(self.split_token(rest))
    }

    /// Whether the current token closes a generic list.
    pub(crate) fn at_gt(&self) -> bool {
        matches!(
            self.cur_kind(),
            TokenKind::Gt | TokenKind::GtGt | TokenKind::GtEq | TokenKind::GtGtEq
        )
    }

    /// Consumes the first byte of an operator and leaves `rest` as the current
    /// token. The lexer cannot know that `Box<Box<Int>>= y` ends a type.
    fn split_token(&mut self, rest: TokenKind) -> Span {
        let full = self.bump().span;
        let mid = BytePos(full.start.0.saturating_add(1).min(full.end.0));
        if rest == TokenKind::Eq {
            self.split_equals.push(mid);
        }
        let rest_span = Span::new(full.file, mid, full.end);
        self.pending = Some(Token::new(rest, rest_span, false, false));
        Span::new(full.file, full.start, mid)
    }

    pub(crate) fn eat(&mut self, kind: &TokenKind) -> Option<Span> {
        if self.at(kind) {
            Some(self.bump().span)
        } else {
            None
        }
    }

    /// Whether another item follows in a list that `close` ends. Allows a final comma.
    pub(crate) fn eat_comma_before(&mut self, close: &TokenKind) -> bool {
        self.eat(&TokenKind::Comma).is_some() && !self.at(close)
    }

    pub(crate) fn eat_kw(&mut self, kw: Keyword) -> Option<Span> {
        if self.at_kw(kw) {
            Some(self.bump().span)
        } else {
            None
        }
    }

    fn eat_visibility(&mut self) -> Visibility {
        self.eat_kw(Keyword::Pub)
            .map_or(Visibility::Private, Visibility::Pub)
    }

    /// `label:` before an element or an argument.
    fn eat_label_colon(&mut self) -> Option<Ident> {
        if self.peek_nth(1).kind != TokenKind::Colon {
            return None;
        }
        let label = self.eat_label_ident()?;
        self.bump();
        Some(label)
    }

    pub(crate) fn expect(&mut self, kind: &TokenKind, bag: &mut DiagnosticBag) -> Option<Span> {
        if self.at(kind) {
            Some(self.bump().span)
        } else {
            let what = kind.describe();
            bag.emit(self.unexpected(
                codes::E0100,
                what,
                self.cur_span(),
                &format!("expected {what}"),
            ));
            None
        }
    }

    /// The error `expected {what}, found` the current token, labeled at `span`.
    fn unexpected(&self, code: DiagnosticCode, what: &str, span: Span, label: &str) -> Diagnostic {
        let found = self.cur_kind().describe();
        Diagnostic::error(format!("expected {what}, found {found}"))
            .with_code(code)
            .with_primary_label(span, label)
    }

    /// The expected token, or the place where it is missing.
    fn expect_or_here(&mut self, kind: &TokenKind, bag: &mut DiagnosticBag) -> Span {
        self.expect(kind, bag).unwrap_or_else(|| self.cur_span())
    }

    pub(crate) fn expect_kw(&mut self, kw: Keyword, bag: &mut DiagnosticBag) -> Option<Span> {
        self.expect(&TokenKind::Kw(kw), bag)
    }

    /// Consumes an identifier token if present, returning a spanned [`Ident`].
    pub(crate) fn eat_ident(&mut self) -> Option<Ident> {
        if let TokenKind::Ident(_) = self.cur_kind() {
            let tok = self.bump();
            if let TokenKind::Ident(name) = tok.kind {
                return Some(Ident::new(name, tok.span));
            }
        }
        None
    }

    /// Consumes an identifier token, returning a spanned [`Ident`].
    pub(crate) fn expect_ident(&mut self, bag: &mut DiagnosticBag) -> Option<Ident> {
        if let Some(ident) = self.eat_ident() {
            return Some(ident);
        }
        bag.emit(self.unexpected(
            codes::E0100,
            "identifier",
            self.cur_span(),
            "expected identifier",
        ));
        None
    }

    /// Consumes an identifier or contextual label keyword (such as `for`, `in`, `default`, etc.)
    /// when appearing as a parameter external label or argument label (`lookup(for: 7)`, `cursor(in: scope)`).
    pub(crate) fn eat_label_ident(&mut self) -> Option<Ident> {
        if let TokenKind::Kw(kw) = self.cur_kind()
            && Self::is_label_name(self.cur_kind())
        {
            let kw = *kw;
            return Some(Ident::new(kw.as_str(), self.bump().span));
        }
        self.eat_ident()
    }

    /// Checks whether a token kind can be used as an external argument label.
    pub(crate) fn is_label_name(kind: &TokenKind) -> bool {
        matches!(
            kind,
            TokenKind::Ident(_)
                | TokenKind::Kw(
                    Keyword::For
                        | Keyword::In
                        | Keyword::Where
                        | Keyword::Case
                        | Keyword::Init
                        | Keyword::Static
                        | Keyword::Import
                        | Keyword::Any
                        | Keyword::Weak
                        | Keyword::Par
                )
        )
    }

    /// Parses a dot-separated identifier path (`Point`, `geometry.Interval`, `Json.Serialize`).
    pub(crate) fn parse_path(&mut self, bag: &mut DiagnosticBag) -> Option<Path> {
        let first = self.expect_ident(bag)?;
        let mut span = first.span;
        let mut segments = vec![first];

        while self.at(&TokenKind::Dot) {
            self.bump();
            let seg = self.expect_ident(bag)?;
            span = span.merge_or_self(seg.span);
            segments.push(seg);
        }

        Some(Path { segments, span })
    }

    /// Collects any consecutive `///` doc comment tokens into a single newline-joined string.
    pub(crate) fn collect_doc_comments(&mut self) -> Option<String> {
        let mut lines = Vec::new();
        while let TokenKind::DocComment(_) = self.cur_kind() {
            if let TokenKind::DocComment(text) = self.bump().kind {
                lines.push(text);
            }
        }
        if lines.is_empty() {
            None
        } else {
            Some(lines.join("\n"))
        }
    }

    /// Skips stray `///` doc comments in positions where no declaration is expected.
    /// Advances `self.pos` directly rather than calling `bump()` so `DocComment`
    /// payloads remain intact when expression lookahead rewinds `self.pos`.
    pub(crate) fn skip_stray_doc_comments(&mut self) {
        while matches!(self.cur_kind(), TokenKind::DocComment(_)) {
            self.pos += 1;
        }
    }

    /// Consumes explicit `;` separators.
    pub(crate) fn eat_separators(&mut self) {
        while matches!(self.cur_kind(), TokenKind::Semi) {
            self.bump();
        }
    }

    /// Returns the most recent non-`DocComment` token before `self.pos`.
    pub(crate) fn prev_non_doc(&self) -> Option<&Token> {
        let mut idx = self.pos;
        while idx > 0 {
            idx -= 1;
            let tok = self.tokens.get(idx)?;
            if !matches!(tok.kind, TokenKind::DocComment(_)) {
                return Some(tok);
            }
        }
        None
    }

    /// Returns `true` if a newline occurred at the current token or at any skipped
    /// `DocComment` token since the previous non-doc token.
    pub(crate) fn saw_newline_since_prev_non_doc(&self) -> bool {
        if self.cur_has_leading_newline() {
            return true;
        }
        let mut idx = self.pos;
        while idx > 0 {
            idx -= 1;
            let Some(tok) = self.tokens.get(idx) else {
                break;
            };
            if matches!(tok.kind, TokenKind::DocComment(_)) {
                if tok.has_leading_newline {
                    return true;
                }
            } else {
                break;
            }
        }
        false
    }

    /// Returns `true` if the current position is at a statement boundary according
    /// to Finch's Swiftc-style newline rules.
    pub(crate) fn at_stmt_end(&self) -> bool {
        if self.at_eof() || matches!(self.cur_kind(), TokenKind::RBrace | TokenKind::Semi) {
            return true;
        }
        if self.saw_newline_since_prev_non_doc()
            && let Some(prev) = self.prev_non_doc()
        {
            return newlines::newline_terminates_stmt(
                &prev.kind,
                self.cur_kind(),
                self.grouping_depth,
            );
        }
        false
    }

    /// Returns `true` if a newline before the current token breaks an ongoing expression
    /// (stopping binary/postfix continuation at statement level).
    pub(crate) fn newline_breaks_expr(&self) -> bool {
        if !self.saw_newline_since_prev_non_doc() || self.grouping_depth > 0 {
            return false;
        }
        match self.prev_non_doc() {
            Some(prev) => {
                newlines::newline_terminates_stmt(&prev.kind, self.cur_kind(), self.grouping_depth)
            }
            None => false,
        }
    }

    /// `actor` is an ordinary identifier except at the start of a declaration.
    fn at_actor_decl(&self) -> bool {
        DeclHead::at(self.cur_kind()) == Some(DeclHead::Actor)
    }

    /// Synchronizes to the next likely declaration start after a parse error.
    pub(crate) fn sync_to_next_decl(&mut self) {
        while !self.at_eof() {
            if matches!(
                self.cur_kind(),
                TokenKind::Kw(Keyword::Pub)
                    | TokenKind::At
                    | TokenKind::DocComment(_)
                    | TokenKind::RBrace
            ) || DeclHead::at(self.cur_kind()).is_some()
            {
                break;
            }
            if self.cur_has_leading_newline() {
                break;
            }
            self.bump();
        }
    }

    /// Synchronizes to the next likely statement boundary after a parse error inside a block.
    pub(crate) fn sync_to_next_stmt(&mut self) {
        while !self.at_eof() {
            if matches!(self.cur_kind(), TokenKind::RBrace | TokenKind::Semi) {
                if self.at(&TokenKind::Semi) {
                    self.bump();
                }
                break;
            }
            if self.cur_has_leading_newline() {
                break;
            }
            self.bump();
        }
    }
}

#[cfg(test)]
mod tests {
    use finch_diagnostics::{DiagnosticBag, FileId};

    use super::{DeclHead, Parser, starts_declaration};
    use crate::lexer::lex;

    /// Every user of the predicate sees the same heads. `actor` is a head
    /// only before a name, so `actor.send()` and `actor = 1` stay statements.
    #[test]
    fn starts_declaration_reads_the_keyword_and_the_contextual_actor() {
        let heads = |source: &str| {
            let mut bag = DiagnosticBag::new();
            let tokens = lex(FileId::new(0), source, &mut bag);
            assert!(!bag.has_errors(), "{source}");
            let next = tokens.get(1).map(|t| &t.kind);
            tokens
                .first()
                .and_then(|t| starts_declaration(&t.kind, next))
        };
        for (source, head) in [
            ("import json", Some(DeclHead::Import)),
            ("func main() {}", Some(DeclHead::Func)),
            ("static let limit = 1", Some(DeclHead::Static)),
            ("struct Point {}", Some(DeclHead::Struct)),
            ("class Box {}", Some(DeclHead::Class)),
            ("actor Counter {}", Some(DeclHead::Actor)),
            ("enum Side {}", Some(DeclHead::Enum)),
            ("trait Shape {}", Some(DeclHead::Trait)),
            ("impl Point {}", Some(DeclHead::Impl)),
            ("typealias Id = Int", Some(DeclHead::Typealias)),
            ("let x = 1", Some(DeclHead::Let)),
            ("var x = 1", Some(DeclHead::Var)),
            ("actor.send()", None),
            ("actor = 1", None),
            ("actor", None),
            ("print(1)", None),
            ("pub func f() {}", None),
        ] {
            assert_eq!(heads(source), head, "{source}");
        }
    }

    /// A consumed token keeps its own spacing flags, from an owned stream
    /// (the payload is moved out) and from a borrowed one (the token is cloned).
    #[test]
    fn bump_keeps_the_leading_whitespace_and_newline_flags() {
        let source = "a b\nc";
        let file = FileId::new(0);
        let mut bag = DiagnosticBag::new();
        let tokens = lex(file, source, &mut bag);
        assert!(!bag.has_errors());
        let expected = [(false, false), (true, false), (true, true)];

        let mut owned = Parser::new(file, source, tokens.clone());
        let mut borrowed = Parser::new(file, source, tokens.as_slice());
        for (whitespace, newline) in expected {
            for parser in [&mut owned, &mut borrowed] {
                let token = parser.bump();
                assert_eq!(
                    (token.has_leading_whitespace, token.has_leading_newline),
                    (whitespace, newline),
                    "{:?}",
                    token.kind
                );
            }
        }
    }
}
