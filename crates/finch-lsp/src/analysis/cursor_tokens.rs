//! Questions about the code around the cursor, answered from lexer tokens.
//!
//! The text is lexed up to the cursor with the lexer's own recovery, so a name
//! is what the compiler calls an identifier, and a string or a comment is
//! never read as code. Completion, signature help, hover and goto all ask here.

use finch_diagnostics::{DiagnosticBag, FileId};
use finch_syntax::lexer::is_ident_continue;
use finch_syntax::lexer::token::{Keyword, Token, TokenKind};

/// A word lexed behind the cursor. It comes back as a token of its own only
/// where code can start: not in a string, a comment or a format specification.
const PROBE: &str = "x";

/// The tokens of a document that end at or before the cursor.
pub(crate) struct CursorTokens<'a> {
    text: &'a str,
    end: usize,
    tokens: Vec<Token>,
    in_code: bool,
}

/// What stands around a `.` or a `?.`.
pub(crate) struct DotSite<'a> {
    /// Offset of the `.`, or of the `?` of `?.`.
    pub offset: usize,
    pub is_optional_chain: bool,
    /// An expression ends on this line before the dot. Otherwise the dot
    /// starts an enum shorthand such as `.ok`.
    pub has_receiver: bool,
    /// The words of a receiver that is a dotted name, as in `stats.Accumulator`.
    /// Empty for any other receiver.
    pub path: Vec<&'a str>,
}

impl<'a> CursorTokens<'a> {
    /// Lexes `text` up to `offset`.
    pub(crate) fn before(text: &'a str, offset: usize) -> Option<Self> {
        let mut lexed = text.get(..offset)?.to_owned();
        lexed.push(' ');
        lexed.push_str(PROBE);
        let mut tokens = finch_syntax::lex(FileId::new(0), &lexed, &mut DiagnosticBag::new());
        let in_code = tokens.iter().any(|token| {
            token.span.start.to_usize() == offset + 1
                && matches!(&token.kind, TokenKind::Ident(word) if word == PROBE)
        });
        // Recovery closes an open field with a token of no width.
        tokens.retain(|token| token.span.end.to_usize() <= offset && !token.span.is_empty());
        Some(Self {
            text,
            end: offset,
            tokens,
            in_code,
        })
    }

    /// Lexes `text` up to the end of the identifier that `offset` is in or next to.
    pub(crate) fn through_word(text: &'a str, offset: usize) -> Option<Self> {
        let rest = text.get(offset..)?;
        let word = rest.find(|ch| !is_ident_continue(ch)).unwrap_or(rest.len());
        Self::before(text, offset + word)
    }

    pub(crate) fn tokens(&self) -> &[Token] {
        &self.tokens
    }

    /// Whether code can start at the cursor.
    pub(crate) const fn in_code(&self) -> bool {
        self.in_code
    }

    pub(crate) fn text_of(&self, token: &Token) -> &'a str {
        self.text
            .get(token.span.start.to_usize()..token.span.end.to_usize())
            .unwrap_or("")
    }

    /// The index of the token that ends at the cursor.
    pub(crate) fn touching(&self) -> Option<usize> {
        let last = self.tokens.len().checked_sub(1)?;
        (self.tokens.get(last)?.span.end.to_usize() == self.end).then_some(last)
    }

    /// The identifier or keyword at `index`.
    pub(crate) fn word(&self, index: usize) -> Option<&'a str> {
        let token = self.tokens.get(index)?;
        matches!(token.kind, TokenKind::Ident(_) | TokenKind::Kw(_)).then(|| self.text_of(token))
    }

    /// The words of the dotted name that ends with the word at `last`, as in
    /// `stats.Accumulator.new`.
    pub(crate) fn dotted_path(&self, last: usize) -> Vec<&'a str> {
        let mut path = Vec::from_iter(self.word(last));
        let mut at = last;
        while !path.is_empty()
            && let Some(before) = at.checked_sub(2)
            && self.kind(before + 1) == Some(&TokenKind::Dot)
            && let Some(word) = self.word(before)
        {
            path.push(word);
            at = before;
        }
        path.reverse();
        path
    }

    /// The index of the `.` or `?.` that the token at `member` follows on its
    /// line. `member` may be the number of tokens, for a dot before the cursor.
    pub(crate) fn dot_before(&self, member: usize) -> Option<usize> {
        let dot = member.checked_sub(1)?;
        (matches!(self.kind(dot)?, TokenKind::Dot | TokenKind::QuestionDot)
            && self.on_line_of_previous(member))
        .then_some(dot)
    }

    /// Describes the `.` or `?.` at `dot`.
    pub(crate) fn dot_site(&self, dot: usize) -> Option<DotSite<'a>> {
        let token = self.tokens.get(dot)?;
        let receiver = dot
            .checked_sub(1)
            .filter(|&index| self.on_line_of_previous(dot) && self.ends_expression(index));
        Some(DotSite {
            offset: token.span.start.to_usize(),
            is_optional_chain: token.kind == TokenKind::QuestionDot,
            has_receiver: receiver.is_some(),
            path: receiver.map_or_else(Vec::new, |index| self.dotted_path(index)),
        })
    }

    /// The index of the word that is called by the `(` at `lparen`, behind any
    /// generic arguments as in `make<Int, String>(`.
    pub(crate) fn callee_before(&self, lparen: usize) -> Option<usize> {
        let mut after = lparen;
        let mut open = 0usize;
        loop {
            if !self.on_line_of_previous(after) {
                return None;
            }
            let index = after.checked_sub(1)?;
            match self.kind(index)? {
                TokenKind::Gt => open += 1,
                TokenKind::GtGt => open += 2,
                TokenKind::Lt if open > 0 => open -= 1,
                _ if open == 0 => return self.word(index).map(|_| index),
                _ => {}
            }
            after = index;
        }
    }

    /// The module path typed so far on an `import` or `@Test import` line,
    /// as in `pkg.` for `import pkg.`.
    pub(crate) fn import_path(&self) -> Option<&'a str> {
        let tokens = &self.tokens;
        let import = tokens
            .iter()
            .rposition(|token| token.kind == TokenKind::Kw(Keyword::Import))?;
        let starts_line =
            |index: usize| index == 0 || tokens.get(index).is_some_and(|t| t.has_leading_newline);
        let after_test_attribute = import.checked_sub(2).is_some_and(|at| {
            starts_line(at)
                && self.kind(at) == Some(&TokenKind::At)
                && self.word(at + 1) == Some("Test")
                && self.on_line_of_previous(import)
        });
        if !starts_line(import) && !after_test_attribute {
            return None;
        }
        let path = tokens.get(import + 1..)?;
        let Some(first) = path.first() else {
            let gap = self
                .text
                .get(tokens.get(import)?.span.end.to_usize()..self.end)?;
            return (!gap.is_empty() && !gap.contains('\n')).then_some("");
        };
        let joined = path.iter().enumerate().all(|(index, token)| {
            matches!(
                token.kind,
                TokenKind::Ident(_) | TokenKind::Kw(_) | TokenKind::Dot
            ) && !token.has_leading_newline
                && token.has_leading_whitespace == (index == 0)
        });
        if !joined || self.touching().is_none() {
            return None;
        }
        self.text.get(first.span.start.to_usize()..self.end)
    }

    fn kind(&self, index: usize) -> Option<&TokenKind> {
        self.tokens.get(index).map(|token| &token.kind)
    }

    /// No line break separates the token at `index`, or the cursor behind the
    /// last token, from the token before it.
    fn on_line_of_previous(&self, index: usize) -> bool {
        match self.tokens.get(index) {
            Some(token) => !token.has_leading_newline,
            None => self.tokens.last().is_some_and(|last| {
                self.text
                    .get(last.span.end.to_usize()..self.end)
                    .is_some_and(|gap| !gap.contains('\n'))
            }),
        }
    }

    /// Whether the token at `index` can be the last of an expression, so that
    /// a dot behind it selects a member.
    fn ends_expression(&self, index: usize) -> bool {
        self.kind(index).is_some_and(|kind| {
            matches!(
                kind,
                TokenKind::Ident(_)
                    | TokenKind::Kw(
                        Keyword::SelfLower
                            | Keyword::SelfUpper
                            | Keyword::True
                            | Keyword::False
                            | Keyword::Nil
                    )
                    | TokenKind::IntLit { .. }
                    | TokenKind::FloatLit { .. }
                    | TokenKind::StringLit(_)
                    | TokenKind::StringEnd
                    | TokenKind::RParen
                    | TokenKind::RBracket
                    | TokenKind::Question
                    | TokenKind::Bang
            )
        })
    }
}

/// Whether a `:` follows `offset`, as behind an argument label.
pub(crate) fn colon_follows(text: &str, offset: usize) -> bool {
    text.get(offset..)
        .is_some_and(|rest| rest.trim_start().starts_with(':'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at_end(text: &str) -> CursorTokens<'_> {
        CursorTokens::before(text, text.len()).unwrap()
    }

    fn receiver(text: &str) -> Option<(bool, Vec<&str>)> {
        let tokens = at_end(text);
        let site = tokens.dot_site(tokens.dot_before(tokens.tokens().len())?)?;
        Some((site.has_receiver, site.path))
    }

    #[test]
    fn a_receiver_is_a_name_and_not_a_number_or_a_call() {
        assert_eq!(receiver("user."), Some((true, vec!["user"])));
        assert_eq!(receiver("user  ."), Some((true, vec!["user"])));
        assert_eq!(receiver("_item_2."), Some((true, vec!["_item_2"])));
        assert_eq!(receiver("self.name."), Some((true, vec!["self", "name"])));
        assert_eq!(receiver("42."), Some((true, vec![])));
        assert_eq!(receiver("foo()."), Some((true, vec![])));
        assert_eq!(receiver("\"text\"."), Some((true, vec![])));
        assert_eq!(receiver("user\n."), Some((false, vec![])));
        assert_eq!(receiver(""), None);
    }

    #[test]
    fn a_dot_behind_a_keyword_or_an_operator_starts_a_shorthand() {
        assert_eq!(receiver("let d: Status = ."), Some((false, vec![])));
        assert_eq!(receiver("return ."), Some((false, vec![])));
        assert_eq!(receiver("case ."), Some((false, vec![])));
        assert_eq!(receiver("f(."), Some((false, vec![])));
    }

    #[test]
    fn a_qualifier_stands_before_the_name_of_a_type() {
        let src = "let x = stats.Accumulator.";
        assert_eq!(receiver(src), Some((true, vec!["stats", "Accumulator"])));
        assert_eq!(receiver("Accumulator."), Some((true, vec!["Accumulator"])));
        assert_eq!(receiver("a?.b."), Some((true, vec!["b"])));
    }

    #[test]
    fn names_are_the_identifiers_of_the_lexer() {
        assert_eq!(receiver("größe."), Some((true, vec!["größe"])));
        let text = "let naïve = café.crème";
        let tokens = CursorTokens::through_word(text, text.find("rème").unwrap()).unwrap();
        let word = tokens.touching().unwrap();
        assert_eq!(tokens.dotted_path(word), ["café", "crème"]);
        let tokens = CursorTokens::through_word(text, text.find("ïve").unwrap()).unwrap();
        assert_eq!(tokens.word(tokens.touching().unwrap()), Some("naïve"));
    }

    #[test]
    fn strings_and_comments_are_not_code() {
        assert!(at_end("let a = b").in_code());
        assert!(at_end("f\"total {user").in_code());
        assert!(at_end("/* done */ user").in_code());
        assert!(at_end("\"done\" ").in_code());
        assert!(!at_end("\"see user").in_code());
        assert!(!at_end("f\"{total} for user").in_code());
        assert!(!at_end("f\"{total:").in_code());
        assert!(!at_end("#\"raw user").in_code());
        assert!(!at_end("// see user").in_code());
        assert!(!at_end("/// See user").in_code());
        assert!(!at_end("/* see user").in_code());
        let text = "\"see user.name\"";
        let inside = CursorTokens::through_word(text, text.find("ser").unwrap()).unwrap();
        assert!(!inside.in_code());
    }

    #[test]
    fn a_word_in_a_string_or_a_comment_is_not_a_token_at_the_cursor() {
        let word = |text: &'static str| {
            let tokens = at_end(text);
            tokens.touching().and_then(|index| tokens.word(index))
        };
        assert_eq!(word("let a = user"), Some("user"));
        assert_eq!(word("f\"total {user"), Some("user"));
        assert_eq!(word("/* done */ user"), Some("user"));
        assert_eq!(word("\"done\" user"), Some("user"));
        for text in [
            "\"see user",
            "\"a\\nuser",
            "\"\"\"\nsee user",
            "#\"raw user",
            "f\"{total} for user",
            "f\"{total:user",
            "f\"{total:>user",
            "// see user",
            "/// See user",
            "/* see user",
        ] {
            assert_eq!(word(text), None, "{text:?}");
            assert!(!at_end(text).in_code(), "{text:?}");
        }
    }

    #[test]
    fn a_callee_stands_before_its_generic_arguments() {
        let callee = |text: &str| {
            let tokens = at_end(text);
            let index = tokens.callee_before(tokens.tokens().len() - 1)?;
            Some((tokens.word(index)?.to_owned(), tokens.dot_before(index)))
        };
        assert_eq!(callee("foo("), Some(("foo".into(), None)));
        assert_eq!(callee("a.foo ("), Some(("foo".into(), Some(1))));
        assert_eq!(callee("a?.foo("), Some(("foo".into(), Some(1))));
        assert_eq!(callee("make<Int, String>("), Some(("make".into(), None)));
        assert_eq!(
            callee("x.make<Array<Int>>("),
            Some(("make".into(), Some(1)))
        );
        assert_eq!(callee("make<(Int) -> Int>("), Some(("make".into(), None)));
        assert_eq!(callee("größe("), Some(("größe".into(), None)));
        assert_eq!(callee("a > ("), None);
        assert_eq!(callee("foo\n("), None);
        assert_eq!(callee("("), None);
    }

    #[test]
    fn an_import_line_gives_the_module_path_typed_so_far() {
        let path = |text: &'static str| at_end(text).import_path();
        assert_eq!(path("import "), Some(""));
        assert_eq!(path("import st"), Some("st"));
        assert_eq!(path("import pkg."), Some("pkg."));
        assert_eq!(path("let a = 1\n  @Test import pkg.ut"), Some("pkg.ut"));
        assert_eq!(path("import"), None);
        assert_eq!(path("import\n"), None);
        assert_eq!(path("import pkg "), None);
        assert_eq!(path("import pkg\nst"), None);
        assert_eq!(path("let import st"), None);
    }
}
