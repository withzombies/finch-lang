//! Canonical Finch indentation and token-spacing rules.
//!
//! Operates on the lossless [`Item`] stream produced by [`crate::scanner::scan`]
//! so comments, `#if` directives, raw/multiline/interpolated strings, and
//! numeric literals are preserved without loss.

mod classify;
mod expand;
mod spacing;

use std::collections::VecDeque;

use finch_syntax::lexer::token::Keyword;

use crate::FormatConfig;
use crate::scanner::{Item, ItemKind, PunctKind};

use self::classify::classify_items;
use self::expand::try_expand_line;
use self::spacing::render_line_items;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AngleRole {
    GenericOpen,
    GenericClose,
    GenericDoubleClose,
    Binary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SignRole {
    UnaryPrefix,
    Postfix,
    Binary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum QuestionQuestionRole {
    TypeOptional,
    BinaryCoalesce,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DelimKind {
    Brace,
    Bracket,
    Paren,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DelimFrame {
    pub(super) kind: DelimKind,
    pub(super) base_indent: usize,
    pub(super) inner_indent: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CondDirective {
    If,
    ElseIf,
    Else,
    EndIf,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct ClassifiedItem<'src> {
    pub(super) item: Item<'src>,
    pub(super) angle: Option<AngleRole>,
    pub(super) sign: Option<SignRole>,
    pub(super) qq: Option<QuestionQuestionRole>,
}

/// Formats a lossless scanned item stream according to `config`.
pub fn format_items(items: &[Item<'_>], config: &FormatConfig) -> String {
    let classified = classify_items(items);
    let mut pending: VecDeque<Vec<ClassifiedItem<'_>>> = split_into_lines(&classified).into();

    let mut out = String::new();
    let mut delim_stack: Vec<DelimFrame> = Vec::new();
    let mut cond_stack: Vec<Vec<DelimFrame>> = Vec::new();
    let mut prev_line_ended_continuation = false;
    let mut prev_line_ended_value = false;
    let mut continuation_base_indent: Option<usize> = None;
    let mut consecutive_blank_lines: usize = 0;
    let mut emitted_any_line = false;

    while let Some(line_buf) = pending.pop_front() {
        let line = line_buf.as_slice();
        if line.is_empty() {
            if emitted_any_line {
                consecutive_blank_lines = consecutive_blank_lines.saturating_add(1);
            }
            continue;
        }

        // Emit at most one blank line between non-empty lines.
        if emitted_any_line && consecutive_blank_lines > 0 {
            out.push('\n');
        }
        consecutive_blank_lines = 0;

        if let Some(dir) = detect_cond_directive(line) {
            match dir {
                CondDirective::If => {
                    let indent = current_base_indent(&delim_stack);
                    push_indent(&mut out, indent, config.indent_width);
                    render_line_items(line, &mut out);
                    out.push('\n');
                    cond_stack.push(delim_stack.clone());
                }
                CondDirective::ElseIf | CondDirective::Else => {
                    if let Some(saved) = cond_stack.last() {
                        delim_stack.clone_from(saved);
                    }
                    let indent = current_base_indent(&delim_stack);
                    push_indent(&mut out, indent, config.indent_width);
                    render_line_items(line, &mut out);
                    out.push('\n');
                }
                CondDirective::EndIf => {
                    let saved = cond_stack.pop();
                    let indent = saved
                        .as_deref()
                        .map_or_else(|| current_base_indent(&delim_stack), current_base_indent);
                    push_indent(&mut out, indent, config.indent_width);
                    render_line_items(line, &mut out);
                    out.push('\n');
                }
            }
            prev_line_ended_continuation = false;
            prev_line_ended_value = false;
            continuation_base_indent = None;
            emitted_any_line = true;
            continue;
        }

        let first_code = line.iter().find(|ci| ci.item.is_code());
        let is_comment_only = first_code.is_none();

        if is_comment_only {
            let indent = current_base_indent(&delim_stack);
            push_indent(&mut out, indent, config.indent_width);
            render_line_items(line, &mut out);
            out.push('\n');
            emitted_any_line = true;
            continue;
        }

        // Count leading closing delimiters (`}`, `]`, `)`).
        let leading_closer_count = count_leading_closers(line);

        // Expand single-line `if ... else` statements and long fluent dot-method chains
        // before mutating `delim_stack`. Every sub-line is strictly shorter than `line`,
        // guaranteeing termination and single-pass idempotency on nested constructs.
        if leading_closer_count == 0
            && let Some(sub_lines) = try_expand_line(
                line,
                first_code,
                &delim_stack,
                prev_line_ended_continuation,
                prev_line_ended_value,
                continuation_base_indent,
                config,
            )
        {
            for sub in sub_lines.into_iter().rev() {
                pending.push_front(sub);
            }
            continue;
        }

        // Pop leading closing delimiters (`}`, `]`, `)`).
        let mut popped_base: Option<usize> = None;
        for ci in line.iter().take(leading_closer_count) {
            if let Some(kind) = closing_delim_kind(ci.item.kind)
                && let Some(frame) = pop_matching_delim(&mut delim_stack, kind)
            {
                popped_base = Some(frame.base_indent);
            }
        }

        let base_indent = popped_base.unwrap_or_else(|| current_base_indent(&delim_stack));

        let starts_header_cont = leading_closer_count == 0
            && first_code.is_some_and(|ci| is_header_continuation(ci.item.kind));
        let starts_chain_cont = leading_closer_count == 0
            && first_code.is_some_and(|ci| is_leading_continuation(ci, prev_line_ended_value));

        let is_continuation = leading_closer_count == 0
            && (prev_line_ended_continuation || starts_header_cont || starts_chain_cont);

        let (stmt_base, line_indent) = if is_continuation {
            let sb = continuation_base_indent.unwrap_or(base_indent);
            (sb, sb.saturating_add(1))
        } else {
            (base_indent, base_indent)
        };

        push_indent(&mut out, line_indent, config.indent_width);
        render_line_items(line, &mut out);
        out.push('\n');
        emitted_any_line = true;

        // Update delimiter stack for the remainder of the line (after leading closers).
        let mut opened_brace_on_line = false;
        let mut opened_non_brace_on_line = false;
        let mut preceding_group_base = None;
        for ci in line.iter().skip(leading_closer_count) {
            if !ci.item.is_code() {
                continue;
            }
            // When the final item and `] {` or `) {` share a line, align
            // the body with the header that opened the group. Only the
            // immediately following brace inherits its indentation.
            let group_base = preceding_group_base.take();
            if let Some(kind) = opening_delim_kind(ci.item.kind) {
                let frame_base = match kind {
                    DelimKind::Brace if starts_header_cont => stmt_base,
                    DelimKind::Brace => group_base.unwrap_or(line_indent),
                    _ => line_indent,
                };
                delim_stack.push(DelimFrame {
                    kind,
                    base_indent: frame_base,
                    inner_indent: frame_base.saturating_add(1),
                });
                if kind == DelimKind::Brace {
                    opened_brace_on_line = true;
                } else {
                    opened_non_brace_on_line = true;
                }
            } else if let Some(kind) = closing_delim_kind(ci.item.kind) {
                let closed = pop_matching_delim(&mut delim_stack, kind);
                if kind != DelimKind::Brace {
                    preceding_group_base = closed.map(|frame| frame.base_indent);
                }
            }
        }

        let last_code = line.iter().rev().find(|ci| ci.item.is_code());
        let reset_continuation = last_code.is_some_and(|ci| {
            opening_delim_kind(ci.item.kind).is_some()
                || (opened_brace_on_line && ci.item.kind == ItemKind::Punct(PunctKind::LBrace))
                || (opened_non_brace_on_line
                    && !delim_stack.is_empty()
                    && matches!(
                        ci.item.kind,
                        ItemKind::Punct(PunctKind::LParen | PunctKind::LBracket | PunctKind::Comma)
                    ))
        });

        if reset_continuation {
            prev_line_ended_continuation = false;
            prev_line_ended_value = false;
            continuation_base_indent = None;
        } else if let Some(last) = last_code {
            prev_line_ended_continuation = is_trailing_continuation(*last);
            prev_line_ended_value = is_value_ending(*last);
            if prev_line_ended_continuation || is_continuation {
                continuation_base_indent = Some(stmt_base);
            } else {
                continuation_base_indent = None;
            }
        }
    }

    out
}

pub(super) fn current_base_indent(stack: &[DelimFrame]) -> usize {
    stack.last().map_or(0, |f| f.inner_indent)
}

fn push_indent(out: &mut String, level: usize, width: usize) {
    let spaces = level.saturating_mul(width);
    for _ in 0..spaces {
        out.push(' ');
    }
}

pub(super) fn opening_delim_kind(kind: ItemKind) -> Option<DelimKind> {
    match kind {
        ItemKind::Punct(PunctKind::LBrace) => Some(DelimKind::Brace),
        ItemKind::Punct(PunctKind::LBracket) => Some(DelimKind::Bracket),
        ItemKind::Punct(PunctKind::LParen) => Some(DelimKind::Paren),
        _ => None,
    }
}

pub(super) fn closing_delim_kind(kind: ItemKind) -> Option<DelimKind> {
    match kind {
        ItemKind::Punct(PunctKind::RBrace) => Some(DelimKind::Brace),
        ItemKind::Punct(PunctKind::RBracket) => Some(DelimKind::Bracket),
        ItemKind::Punct(PunctKind::RParen) => Some(DelimKind::Paren),
        _ => None,
    }
}

fn pop_matching_delim(stack: &mut Vec<DelimFrame>, kind: DelimKind) -> Option<DelimFrame> {
    if let Some(pos) = stack.iter().rposition(|f| f.kind == kind) {
        let frame = stack.get(pos).copied();
        stack.truncate(pos);
        frame
    } else {
        stack.pop()
    }
}

fn count_leading_closers(line: &[ClassifiedItem<'_>]) -> usize {
    let mut count: usize = 0;
    for ci in line {
        if closing_delim_kind(ci.item.kind).is_some() {
            count = count.saturating_add(1);
        } else {
            break;
        }
    }
    count
}

fn detect_cond_directive(line: &[ClassifiedItem<'_>]) -> Option<CondDirective> {
    let first = line.first()?;
    if first.item.kind != ItemKind::Punct(PunctKind::Hash) {
        return None;
    }
    let second = line.get(1)?;
    match second.item.kind {
        ItemKind::Kw(Keyword::If) => Some(CondDirective::If),
        ItemKind::Kw(Keyword::Else) => Some(CondDirective::Else),
        ItemKind::Ident if second.item.text == "elseif" => Some(CondDirective::ElseIf),
        ItemKind::Ident if second.item.text == "endif" => Some(CondDirective::EndIf),
        _ => None,
    }
}

pub(super) fn is_header_continuation(kind: ItemKind) -> bool {
    matches!(
        kind,
        ItemKind::Punct(PunctKind::Arrow) | ItemKind::Kw(Keyword::Where)
    )
}

pub(super) fn is_leading_continuation(
    ci: &ClassifiedItem<'_>,
    prev_line_ended_value: bool,
) -> bool {
    match ci.item.kind {
        ItemKind::Punct(PunctKind::Dot | PunctKind::QuestionDot) => prev_line_ended_value,
        ItemKind::Punct(PunctKind::Arrow) | ItemKind::Kw(Keyword::Where) => true,
        ItemKind::Punct(
            PunctKind::AmpAmp
            | PunctKind::PipePipe
            | PunctKind::EqEq
            | PunctKind::BangEq
            | PunctKind::LtEq
            | PunctKind::GtEq
            | PunctKind::Star
            | PunctKind::Slash
            | PunctKind::Percent
            | PunctKind::AmpPlus
            | PunctKind::AmpMinus
            | PunctKind::AmpStar,
        ) => prev_line_ended_value,
        ItemKind::Punct(PunctKind::QuestionQuestion) => {
            ci.qq == Some(QuestionQuestionRole::BinaryCoalesce) && prev_line_ended_value
        }
        _ => false,
    }
}

fn is_trailing_continuation(ci: ClassifiedItem<'_>) -> bool {
    match ci.item.kind {
        ItemKind::Punct(
            PunctKind::Plus
            | PunctKind::Minus
            | PunctKind::Star
            | PunctKind::Slash
            | PunctKind::Percent
            | PunctKind::AmpPlus
            | PunctKind::AmpMinus
            | PunctKind::AmpStar
            | PunctKind::EqEq
            | PunctKind::BangEq
            | PunctKind::LtEq
            | PunctKind::GtEq
            | PunctKind::AmpAmp
            | PunctKind::PipePipe
            | PunctKind::Amp
            | PunctKind::Pipe
            | PunctKind::Caret
            | PunctKind::LtLt
            | PunctKind::Eq
            | PunctKind::PlusEq
            | PunctKind::MinusEq
            | PunctKind::StarEq
            | PunctKind::SlashEq
            | PunctKind::PercentEq
            | PunctKind::Arrow
            | PunctKind::FatArrow
            | PunctKind::Dot
            | PunctKind::QuestionDot,
        ) => true,
        ItemKind::Punct(PunctKind::Lt | PunctKind::Gt | PunctKind::GtGt) => {
            ci.angle == Some(AngleRole::Binary)
        }
        ItemKind::Punct(PunctKind::QuestionQuestion) => {
            ci.qq == Some(QuestionQuestionRole::BinaryCoalesce)
        }
        _ => false,
    }
}

pub(super) fn is_value_ending(ci: ClassifiedItem<'_>) -> bool {
    match ci.item.kind {
        ItemKind::Ident
        | ItemKind::Number
        | ItemKind::StringLit
        | ItemKind::Kw(
            Keyword::SelfLower | Keyword::SelfUpper | Keyword::True | Keyword::False | Keyword::Nil,
        )
        | ItemKind::Punct(
            PunctKind::RParen | PunctKind::RBracket | PunctKind::RBrace | PunctKind::Question,
        ) => true,
        ItemKind::Punct(PunctKind::Bang) => ci.sign == Some(SignRole::Postfix),
        ItemKind::Punct(PunctKind::Gt | PunctKind::GtGt) => {
            matches!(
                ci.angle,
                Some(AngleRole::GenericClose | AngleRole::GenericDoubleClose)
            )
        }
        _ => false,
    }
}

fn split_into_lines<'src>(items: &[ClassifiedItem<'src>]) -> Vec<Vec<ClassifiedItem<'src>>> {
    let mut lines: Vec<Vec<ClassifiedItem<'src>>> = Vec::new();
    let mut current: Vec<ClassifiedItem<'src>> = Vec::new();

    for &ci in items {
        match ci.item.kind {
            ItemKind::Spaces => {}
            ItemKind::Newline => {
                lines.push(current);
                current = Vec::new();
            }
            _ => {
                current.push(ci);
            }
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }

    lines
}
