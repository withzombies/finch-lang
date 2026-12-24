//! Line rendering, token-spacing predicates, and adjacent token-merge guards.

use finch_syntax::lexer::token::Keyword;

use crate::scanner::{Item, ItemKind, PunctKind};

use super::{AngleRole, ClassifiedItem, QuestionQuestionRole, SignRole, is_value_ending};

pub(super) fn render_line_items(line: &[ClassifiedItem<'_>], out: &mut String) {
    emit_line(line, |part| out.push_str(part));
}

pub(super) fn rendered_line_width(line: &[ClassifiedItem<'_>]) -> usize {
    let mut width: usize = 0;
    emit_line(line, |part| {
        width = width.saturating_add(part.chars().count())
    });
    width
}

// Width and rendering must make the same spacing decisions, including when
// a third token determines whether two neighbors can touch.
fn emit_line(line: &[ClassifiedItem<'_>], mut emit: impl FnMut(&str)) {
    let mut prev = None;
    for (i, &ci) in line.iter().enumerate() {
        if let Some(p) = prev
            && needs_space_between(p, ci, line.get(i + 1).map(|after| after.item.kind))
        {
            emit(" ");
        }
        let text = match ci.item.kind {
            ItemKind::LineComment | ItemKind::DocComment => {
                ci.item.text.trim_end_matches([' ', '\t'])
            }
            _ => ci.item.text,
        };
        emit(text);
        prev = Some(ci);
    }
}

fn needs_space_between(
    prev: ClassifiedItem<'_>,
    next: ClassifiedItem<'_>,
    after: Option<ItemKind>,
) -> bool {
    // 1. Comments
    if matches!(next.item.kind, ItemKind::LineComment | ItemKind::DocComment) {
        return true;
    }
    if next.item.kind == ItemKind::BlockComment {
        return !no_space_after_opener_or_prefix(prev);
    }
    if prev.item.kind == ItemKind::BlockComment {
        return !no_space_before_closer_or_punct(next);
    }

    // 2. Token-merging safety guard: never glue two tokens if lexing would merge them.
    if would_merge_if_adjacent(prev.item, next.item, after) {
        return true;
    }

    // 3. Empty braces `{}` stay tight.
    if prev.item.kind == ItemKind::Punct(PunctKind::LBrace)
        && next.item.kind == ItemKind::Punct(PunctKind::RBrace)
    {
        return false;
    }

    // 4. Tight attachments after openers, prefixes, dots, ranges, `@`, `#`, generic `<`.
    if no_space_after_opener_or_prefix(prev) {
        return false;
    }

    // 5. Tight attachments before closers, commas, colons, semicolons, postfix ops, ranges, `?.`, generic `>`/`>>`.
    if no_space_before_closer_or_punct(next) {
        return false;
    }

    // 6. Generic `<` attaches tightly to its callee/type name (`Result<T>`, `func f<T>`).
    if next.item.kind == ItemKind::Punct(PunctKind::Lt)
        && next.angle == Some(AngleRole::GenericOpen)
    {
        return false;
    }

    // 7. Dot `.`: tight in member access (`a.b`, `(.ok)`, `[.a]`), spaced after keywords/ops/separators (`return .ok`, `= .none`).
    if next.item.kind == ItemKind::Punct(PunctKind::Dot) {
        return space_before_dot(prev);
    }

    // 8. Opening paren `(`: tight after call/decl target (`foo(`, `init(`, `Result<T>(`, `f()(`), spaced after control keywords & ops.
    if next.item.kind == ItemKind::Punct(PunctKind::LParen) {
        return space_before_lparen(prev);
    }

    // 9. Opening bracket `[`: tight in subscripts (`arr[0]`, `get()[0]`), spaced after keywords/ops/separators (`= [1]`, `return [1]`).
    if next.item.kind == ItemKind::Punct(PunctKind::LBracket) {
        return space_before_lbracket(prev);
    }

    // 10. Opening brace `{`: tight after `(` or `[`, spaced everywhere else (`if cond {`, `else {`, `onExit: {`).
    if next.item.kind == ItemKind::Punct(PunctKind::LBrace) {
        return !matches!(
            prev.item.kind,
            ItemKind::Punct(PunctKind::LParen | PunctKind::LBracket)
        );
    }

    // 11. Closing brace `}`: spaced after non-brace content on same line (`{ return 1 }`),
    //     and after `}` tight before `)`, `]`, `,`, `;`, `.`, `?.`, `?`, postfix `!`.
    if next.item.kind == ItemKind::Punct(PunctKind::RBrace) {
        return true;
    }

    true
}

fn no_space_after_opener_or_prefix(prev: ClassifiedItem<'_>) -> bool {
    match prev.item.kind {
        ItemKind::Punct(
            PunctKind::LParen
            | PunctKind::LBracket
            | PunctKind::Dot
            | PunctKind::QuestionDot
            | PunctKind::DotDotLt
            | PunctKind::DotDotDot
            | PunctKind::At
            | PunctKind::Hash
            | PunctKind::Tilde,
        ) => true,
        ItemKind::Punct(PunctKind::Lt) => prev.angle == Some(AngleRole::GenericOpen),
        ItemKind::Punct(PunctKind::Minus | PunctKind::Plus | PunctKind::Bang) => {
            prev.sign == Some(SignRole::UnaryPrefix)
        }
        _ => false,
    }
}

fn no_space_before_closer_or_punct(next: ClassifiedItem<'_>) -> bool {
    match next.item.kind {
        ItemKind::Punct(
            PunctKind::RParen
            | PunctKind::RBracket
            | PunctKind::Comma
            | PunctKind::Colon
            | PunctKind::Semi
            | PunctKind::Question
            | PunctKind::QuestionDot
            | PunctKind::DotDotLt
            | PunctKind::DotDotDot,
        ) => true,
        ItemKind::Punct(PunctKind::Bang) => next.sign == Some(SignRole::Postfix),
        ItemKind::Punct(PunctKind::QuestionQuestion) => {
            next.qq == Some(QuestionQuestionRole::TypeOptional)
        }
        ItemKind::Punct(PunctKind::Gt | PunctKind::GtGt) => matches!(
            next.angle,
            Some(AngleRole::GenericClose | AngleRole::GenericDoubleClose)
        ),
        _ => false,
    }
}

fn space_before_dot(prev: ClassifiedItem<'_>) -> bool {
    !(is_value_ending(prev)
        || matches!(
            prev.item.kind,
            ItemKind::Punct(PunctKind::LParen | PunctKind::LBracket)
        )
        || (prev.item.kind == ItemKind::Punct(PunctKind::QuestionQuestion)
            && prev.qq == Some(QuestionQuestionRole::TypeOptional)))
}

fn space_before_lparen(prev: ClassifiedItem<'_>) -> bool {
    if matches!(
        prev.item.kind,
        ItemKind::StringLit | ItemKind::Kw(Keyword::True | Keyword::False | Keyword::Nil)
    ) {
        return true;
    }
    !(is_value_ending(prev)
        || matches!(
            prev.item.kind,
            ItemKind::Kw(Keyword::Init) | ItemKind::Punct(PunctKind::LParen | PunctKind::LBracket)
        ))
}

fn space_before_lbracket(prev: ClassifiedItem<'_>) -> bool {
    if matches!(
        prev.item.kind,
        ItemKind::StringLit
            | ItemKind::Kw(Keyword::True | Keyword::False | Keyword::Nil)
            | ItemKind::Punct(PunctKind::RBrace)
    ) {
        return true;
    }
    !(is_value_ending(prev)
        || matches!(
            prev.item.kind,
            ItemKind::Punct(PunctKind::LParen | PunctKind::LBracket)
        ))
}

fn is_word_like(kind: ItemKind) -> bool {
    matches!(kind, ItemKind::Ident | ItemKind::Kw(_) | ItemKind::Number)
}

fn would_merge_if_adjacent(prev: Item<'_>, next: Item<'_>, after: Option<ItemKind>) -> bool {
    if is_word_like(prev.kind) && is_word_like(next.kind) {
        return true;
    }

    match (prev.kind, next.kind) {
        (
            ItemKind::Punct(PunctKind::Hash),
            ItemKind::StringLit | ItemKind::Punct(PunctKind::Hash),
        ) => true,
        (
            ItemKind::Punct(PunctKind::Slash),
            ItemKind::Punct(
                PunctKind::Slash
                | PunctKind::Star
                | PunctKind::Eq
                | PunctKind::SlashEq
                | PunctKind::StarEq,
            ),
        ) => true,
        (
            ItemKind::Punct(PunctKind::Gt),
            ItemKind::Punct(PunctKind::Gt | PunctKind::GtGt | PunctKind::Eq | PunctKind::GtEq),
        ) => true,
        (
            ItemKind::Punct(PunctKind::Lt),
            ItemKind::Punct(PunctKind::Lt | PunctKind::LtLt | PunctKind::Eq | PunctKind::LtEq),
        ) => true,
        (
            ItemKind::Punct(PunctKind::Question),
            ItemKind::Punct(
                PunctKind::Question
                | PunctKind::QuestionQuestion
                | PunctKind::QuestionDot
                | PunctKind::Dot
                | PunctKind::DotDotLt
                | PunctKind::DotDotDot,
            ),
        ) => true,
        (
            ItemKind::Punct(PunctKind::Dot),
            ItemKind::Punct(PunctKind::Dot | PunctKind::DotDotLt | PunctKind::DotDotDot),
        ) => true,
        (
            ItemKind::Punct(PunctKind::Minus),
            ItemKind::Punct(PunctKind::Gt | PunctKind::GtGt | PunctKind::GtEq | PunctKind::Eq),
        ) => true,
        (
            ItemKind::Punct(PunctKind::Eq),
            ItemKind::Punct(
                PunctKind::Eq
                | PunctKind::EqEq
                | PunctKind::Gt
                | PunctKind::GtGt
                | PunctKind::GtEq
                | PunctKind::FatArrow,
            ),
        ) => true,
        (
            ItemKind::Punct(
                PunctKind::Bang | PunctKind::Plus | PunctKind::Star | PunctKind::Percent,
            ),
            ItemKind::Punct(PunctKind::Eq | PunctKind::EqEq | PunctKind::FatArrow),
        ) => true,
        (
            ItemKind::Punct(PunctKind::Amp),
            ItemKind::Punct(
                PunctKind::Plus
                | PunctKind::PlusEq
                | PunctKind::Minus
                | PunctKind::MinusEq
                | PunctKind::Star
                | PunctKind::StarEq
                | PunctKind::Amp
                | PunctKind::AmpAmp
                | PunctKind::AmpPlus
                | PunctKind::AmpMinus
                | PunctKind::AmpStar,
            ),
        ) => true,
        (
            ItemKind::Punct(PunctKind::Pipe),
            ItemKind::Punct(PunctKind::Pipe | PunctKind::PipePipe),
        ) => true,
        (ItemKind::Number, ItemKind::Punct(PunctKind::Dot)) => {
            // `pair.0 .1` has two integer tokens. Joining them would create
            // a float token. Already contiguous `0.1` scans as one item.
            after == Some(ItemKind::Number)
                && prev.text.bytes().all(|b| b.is_ascii_digit() || b == b'_')
        }
        _ => false,
    }
}
