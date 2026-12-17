//! Recursive-descent and Pratt parser for Finch.

pub mod decl;
pub mod expr;
pub mod pat;
pub mod stmt;
pub mod trailing_closure;
pub mod ty;

use finch_diagnostics::{BytePos, Diagnostic, DiagnosticBag, FileId, Span};

use crate::ast::{Ident, NodeId, NodeIdGen, Path, SourceFile};
use crate::lexer::newlines;
use crate::lexer::token::{Keyword, Token, TokenKind};

/// Stateful recursive-descent & Pratt parser over a preprocessed token stream.
pub struct Parser<'src> {
    file_id: FileId,
    source: &'src str,
    tokens: Vec<Token>,
    pos: usize,
    /// When a `>>` token is split to close nested generic lists (`A<B<C>>`),
    /// holds the span of the remaining second `>` token.
    pending_gt: Option<Span>,
    /// Depth of enclosing `(...)`, `[...]`, and `\(...\)` groupings (reset inside `{ ... }`).
    grouping_depth: usize,
    /// Whether `{` may attach as a trailing closure to a call expression.
    /// Set to `false` inside outer `if`, `while`, `for`, `match` headers.
    allow_trailing_closure: bool,
    ids: NodeIdGen,
    eof_token: Token,
}

/// Snapshot of parser position used for bounded speculative lookahead (e.g. generic call `<T>(...)`
/// and closure headers `{ x, y in ... }`).
#[derive(Debug, Clone)]
pub(crate) struct ParserCheckpoint {
    pos: usize,
    pending_gt: Option<Span>,
    grouping_depth: usize,
    allow_trailing_closure: bool,
    ids: NodeIdGen,
    diag_len: usize,
}

impl<'src> Parser<'src> {
    /// Creates a new parser for `file_id`, original `source`, and lexed/preprocessed `tokens`.
    pub fn new(file_id: FileId, source: &'src str, tokens: Vec<Token>) -> Self {
        let eof_pos = source.len() as u32;
        let eof_span = Span::point(file_id, BytePos(eof_pos));
        let eof_token = Token::new(TokenKind::Eof, eof_span, false, false);
        Self {
            file_id,
            source,
            tokens,
            pos: 0,
            pending_gt: None,
            grouping_depth: 0,
            allow_trailing_closure: true,
            ids: NodeIdGen::new(),
            eof_token,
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
            decls.push(decl);
            // Guarantee forward progress on error recovery
            if self.pos == before && !self.at_eof() {
                self.bump();
            }
        }

        let end_span = decls.last().map(|d| d.span).unwrap_or(start_span);
        SourceFile {
            file: self.file_id,
            decls,
            span: start_span.merge_or_self(end_span),
        }
    }

    pub(crate) fn next_id(&mut self) -> NodeId {
        self.ids.next_id()
    }

    pub(crate) fn source_slice(&self, span: Span) -> &'src str {
        if span.is_dummy() {
            return "";
        }
        let range = span.range();
        self.source.get(range).unwrap_or("")
    }

    pub(crate) fn checkpoint(&self, bag: &DiagnosticBag) -> ParserCheckpoint {
        ParserCheckpoint {
            pos: self.pos,
            pending_gt: self.pending_gt,
            grouping_depth: self.grouping_depth,
            allow_trailing_closure: self.allow_trailing_closure,
            ids: self.ids.clone(),
            diag_len: bag.len(),
        }
    }

    pub(crate) fn restore(&mut self, cp: ParserCheckpoint, bag: &mut DiagnosticBag) {
        self.pos = cp.pos;
        self.pending_gt = cp.pending_gt;
        self.grouping_depth = cp.grouping_depth;
        self.allow_trailing_closure = cp.allow_trailing_closure;
        self.ids = cp.ids;
        if bag.len() > cp.diag_len {
            let mut v = std::mem::take(bag).into_vec();
            v.truncate(cp.diag_len);
            for d in v {
                bag.emit(d);
            }
        }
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
        if self.pending_gt.is_some() {
            &TokenKind::Gt
        } else {
            &self.cur().kind
        }
    }

    pub(crate) fn cur_span(&self) -> Span {
        self.pending_gt.unwrap_or_else(|| self.cur().span)
    }

    pub(crate) fn cur_has_leading_newline(&self) -> bool {
        if self.pending_gt.is_some() {
            false
        } else {
            self.cur().has_leading_newline
        }
    }

    pub(crate) fn cur_has_leading_whitespace(&self) -> bool {
        if self.pending_gt.is_some() {
            false
        } else {
            self.cur().has_leading_whitespace
        }
    }

    pub(crate) fn at(&self, kind: &TokenKind) -> bool {
        self.cur_kind() == kind
    }

    pub(crate) fn at_kw(&self, kw: Keyword) -> bool {
        *self.cur_kind() == TokenKind::Kw(kw)
    }

    pub(crate) fn at_eof(&self) -> bool {
        self.pending_gt.is_none() && matches!(self.cur().kind, TokenKind::Eof)
    }

    pub(crate) fn bump(&mut self) -> Token {
        if let Some(span) = self.pending_gt.take() {
            return Token::new(TokenKind::Gt, span, false, false);
        }
        let tok = self.cur().clone();
        if self.pos < self.tokens.len() && !matches!(tok.kind, TokenKind::Eof) {
            self.pos += 1;
        }
        tok
    }

    /// Consumes a `>` token, splitting `>>` (`GtGt`) into two `>` tokens when inside
    /// generic argument or parameter lists.
    pub(crate) fn eat_gt(&mut self) -> Option<Span> {
        if let Some(span) = self.pending_gt.take() {
            return Some(span);
        }
        match self.cur().kind {
            TokenKind::Gt => Some(self.bump().span),
            TokenKind::GtGt => {
                let full = self.bump().span;
                let mid = BytePos(full.start.0.saturating_add(1).min(full.end.0));
                let first = Span::new(full.file, full.start, mid);
                let second = Span::new(full.file, mid, full.end);
                self.pending_gt = Some(second);
                Some(first)
            }
            _ => None,
        }
    }

    /// Returns `true` if the current token is `>` or `>>` (closing a generic list).
    pub(crate) fn at_gt(&self) -> bool {
        self.pending_gt.is_some() || matches!(self.cur().kind, TokenKind::Gt | TokenKind::GtGt)
    }

    pub(crate) fn eat(&mut self, kind: &TokenKind) -> Option<Span> {
        if self.at(kind) {
            Some(self.bump().span)
        } else {
            None
        }
    }

    pub(crate) fn eat_kw(&mut self, kw: Keyword) -> Option<Span> {
        if self.at_kw(kw) {
            Some(self.bump().span)
        } else {
            None
        }
    }

    pub(crate) fn expect(&mut self, kind: &TokenKind, bag: &mut DiagnosticBag) -> Option<Span> {
        if self.at(kind) {
            Some(self.bump().span)
        } else {
            let span = self.cur_span();
            let found = self.cur_kind().describe();
            bag.emit(
                Diagnostic::error(format!("expected {}, found {found}", kind.describe()))
                    .with_code("E0100")
                    .with_primary_label(span, format!("expected {}", kind.describe())),
            );
            None
        }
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
        let span = self.cur_span();
        let found = self.cur_kind().describe();
        bag.emit(
            Diagnostic::error(format!("expected identifier, found {found}"))
                .with_code("E0100")
                .with_primary_label(span, "expected identifier"),
        );
        None
    }

    /// Consumes an identifier or contextual label keyword (such as `for`, `in`, `default`, etc.)
    /// when appearing as a parameter external label or argument label (`lookup(for: 7)`, `cursor(in: scope)`).
    pub(crate) fn eat_label_ident(&mut self) -> Option<Ident> {
        match self.cur_kind() {
            TokenKind::Ident(_) => {
                let tok = self.bump();
                if let TokenKind::Ident(name) = tok.kind {
                    Some(Ident::new(name, tok.span))
                } else {
                    None
                }
            }
            // In Swift/Finch, argument labels like `for:`, `in:`, `where:`, `case:` are legal
            // (see `guide/src/functions-and-closures.md`: `readScore(for id: Int)`, `cursor(in: scope)`).
            TokenKind::Kw(kw)
                if matches!(
                    kw,
                    Keyword::For
                        | Keyword::In
                        | Keyword::Where
                        | Keyword::Case
                        | Keyword::Init
                        | Keyword::Static
                        | Keyword::Import
                        | Keyword::Any
                        | Keyword::Sending
                        | Keyword::Weak
                        | Keyword::Par
                ) =>
            {
                let kw = *kw;
                let tok = self.bump();
                Some(Ident::new(kw.as_str(), tok.span))
            }
            _ => None,
        }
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
                        | Keyword::Sending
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
    pub(crate) fn skip_stray_doc_comments(&mut self) {
        while matches!(self.cur_kind(), TokenKind::DocComment(_)) {
            self.bump();
        }
    }

    /// Consumes explicit `;` or synthesized virtual separators.
    pub(crate) fn eat_separators(&mut self) {
        while matches!(self.cur_kind(), TokenKind::Semi | TokenKind::VirtualSemi) {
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
        if self.at_eof()
            || matches!(
                self.cur_kind(),
                TokenKind::RBrace | TokenKind::Semi | TokenKind::VirtualSemi
            )
        {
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

    /// Synchronizes to the next likely declaration start after a parse error.
    pub(crate) fn sync_to_next_decl(&mut self) {
        while !self.at_eof() {
            if matches!(
                self.cur_kind(),
                TokenKind::Kw(
                    Keyword::Import
                        | Keyword::Pub
                        | Keyword::Func
                        | Keyword::Static
                        | Keyword::Struct
                        | Keyword::Class
                        | Keyword::Enum
                        | Keyword::Trait
                        | Keyword::Impl
                        | Keyword::Typealias
                        | Keyword::Let
                        | Keyword::Var
                ) | TokenKind::At
                    | TokenKind::DocComment(_)
                    | TokenKind::RBrace
            ) {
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
