//! Canonical Finch indentation and token-spacing rules.
//!
//! Operates on the lossless [`Item`] stream produced by [`crate::scanner::scan`]
//! so comments, `#if` directives, raw/multiline/interpolated strings, and
//! numeric literals are preserved without loss.

use std::collections::VecDeque;

use finch_syntax::lexer::token::Keyword;

use crate::FormatConfig;
use crate::scanner::{Item, ItemKind, PunctKind};

/// Soft column width above which fluent dot-method chains with `>= 3` calls are broken.
const FLUENT_CHAIN_SOFT_WIDTH: usize = 72;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AngleRole {
    GenericOpen,
    GenericClose,
    GenericDoubleClose,
    Binary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SignRole {
    UnaryPrefix,
    Postfix,
    Binary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QuestionQuestionRole {
    TypeOptional,
    BinaryCoalesce,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DelimKind {
    Brace,
    Bracket,
    Paren,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DelimFrame {
    kind: DelimKind,
    base_indent: usize,
    inner_indent: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CondDirective {
    If,
    ElseIf,
    Else,
    EndIf,
}

#[derive(Debug, Clone, Copy)]
struct ClassifiedItem<'src> {
    item: Item<'src>,
    angle: Option<AngleRole>,
    sign: Option<SignRole>,
    qq: Option<QuestionQuestionRole>,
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

fn current_base_indent(stack: &[DelimFrame]) -> usize {
    stack.last().map_or(0, |f| f.inner_indent)
}

fn push_indent(out: &mut String, level: usize, width: usize) {
    let spaces = level.saturating_mul(width);
    for _ in 0..spaces {
        out.push(' ');
    }
}

fn opening_delim_kind(kind: ItemKind) -> Option<DelimKind> {
    match kind {
        ItemKind::Punct(PunctKind::LBrace) => Some(DelimKind::Brace),
        ItemKind::Punct(PunctKind::LBracket) => Some(DelimKind::Bracket),
        ItemKind::Punct(PunctKind::LParen) => Some(DelimKind::Paren),
        _ => None,
    }
}

fn closing_delim_kind(kind: ItemKind) -> Option<DelimKind> {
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

fn is_header_continuation(kind: ItemKind) -> bool {
    matches!(
        kind,
        ItemKind::Punct(PunctKind::Arrow) | ItemKind::Kw(Keyword::Where)
    )
}

fn is_leading_continuation(ci: &ClassifiedItem<'_>, prev_line_ended_value: bool) -> bool {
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

fn is_value_ending(ci: ClassifiedItem<'_>) -> bool {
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

fn render_line_items(line: &[ClassifiedItem<'_>], out: &mut String) {
    emit_line(line, |part| out.push_str(part));
}

fn rendered_line_width(line: &[ClassifiedItem<'_>]) -> usize {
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

fn try_expand_line<'src>(
    line: &[ClassifiedItem<'src>],
    first_code: Option<&ClassifiedItem<'src>>,
    delim_stack: &[DelimFrame],
    prev_line_ended_continuation: bool,
    prev_line_ended_value: bool,
    continuation_base_indent: Option<usize>,
    config: &FormatConfig,
) -> Option<Vec<Vec<ClassifiedItem<'src>>>> {
    let base_indent = current_base_indent(delim_stack);
    let starts_header_cont = first_code.is_some_and(|ci| is_header_continuation(ci.item.kind));
    let starts_chain_cont =
        first_code.is_some_and(|ci| is_leading_continuation(ci, prev_line_ended_value));
    let is_continuation = prev_line_ended_continuation || starts_header_cont || starts_chain_cont;
    let line_indent = if is_continuation {
        continuation_base_indent
            .unwrap_or(base_indent)
            .saturating_add(1)
    } else {
        base_indent
    };
    let rendered_col = line_indent
        .saturating_mul(config.indent_width)
        .saturating_add(rendered_line_width(line));

    let expanded = try_split_if_else_line(
        line,
        delim_stack,
        prev_line_ended_continuation,
        rendered_col,
        config.max_width,
    )
    .or_else(|| try_split_fluent_chain_line(line, rendered_col, config.max_width))?;

    if expanded.len() >= 2
        && expanded
            .iter()
            .all(|s| !s.is_empty() && s.len() < line.len())
    {
        Some(expanded)
    } else {
        None
    }
}

fn is_expr_if_prefix(kind: ItemKind) -> bool {
    matches!(
        kind,
        ItemKind::Kw(Keyword::Return)
            | ItemKind::Punct(
                PunctKind::Eq
                    | PunctKind::FatArrow
                    | PunctKind::LParen
                    | PunctKind::LBracket
                    | PunctKind::Comma
                    | PunctKind::Colon
            )
    )
}

fn try_split_if_else_line<'src>(
    line: &[ClassifiedItem<'src>],
    delim_stack: &[DelimFrame],
    prev_line_ended_continuation: bool,
    rendered_col: usize,
    max_width: usize,
) -> Option<Vec<Vec<ClassifiedItem<'src>>>> {
    let in_grouping_delim = matches!(
        delim_stack.last().map(|f| f.kind),
        Some(DelimKind::Paren | DelimKind::Bracket)
    );

    if line
        .first()
        .is_some_and(|ci| ci.item.kind == ItemKind::Kw(Keyword::If))
    {
        let is_expr_pos = prev_line_ended_continuation || in_grouping_delim;
        if is_expr_pos && rendered_col <= max_width {
            return None;
        }
        let blocks = find_if_else_chain(line, 0, is_expr_pos)?;
        return split_by_brace_blocks(line, &blocks);
    }

    if rendered_col <= max_width {
        return None;
    }

    // Long expression-position `if ... else` immediately following `=`, `return`, `=>`, `(`, `[`, `,`, `:`.
    let mut prev_code_kind: Option<ItemKind> = None;
    for (idx, ci) in line.iter().enumerate() {
        if ci.item.kind == ItemKind::Kw(Keyword::If)
            && prev_code_kind.is_some_and(is_expr_if_prefix)
            && let Some(blocks) = find_if_else_chain(line, idx, true)
        {
            return split_by_brace_blocks(line, &blocks);
        }
        if ci.item.is_code() {
            prev_code_kind = Some(ci.item.kind);
        }
    }

    None
}

fn find_matching_delim(line: &[ClassifiedItem<'_>], open_idx: usize) -> Option<usize> {
    let open_kind = opening_delim_kind(line.get(open_idx)?.item.kind)?;
    let mut stack: Vec<DelimKind> = vec![open_kind];

    for (idx, ci) in line.iter().enumerate().skip(open_idx.saturating_add(1)) {
        if let Some(kind) = opening_delim_kind(ci.item.kind) {
            stack.push(kind);
        } else if let Some(kind) = closing_delim_kind(ci.item.kind) {
            if stack.last().copied() != Some(kind) {
                return None;
            }
            let _ = stack.pop();
            if stack.is_empty() {
                return Some(idx);
            }
        }
    }

    None
}

fn next_code_idx(line: &[ClassifiedItem<'_>], from: usize) -> Option<usize> {
    line.iter()
        .enumerate()
        .skip(from)
        .find_map(|(idx, ci)| ci.item.is_code().then_some(idx))
}

fn find_if_else_chain(
    line: &[ClassifiedItem<'_>],
    if_idx: usize,
    allow_expr_tail: bool,
) -> Option<Vec<(usize, usize)>> {
    let mut pos = if_idx;
    let mut blocks: Vec<(usize, usize)> = Vec::new();
    let mut saw_else = false;
    let chain_end: usize;

    loop {
        if line.get(pos)?.item.kind != ItemKind::Kw(Keyword::If) {
            return None;
        }
        pos = pos.saturating_add(1);

        // Scan the condition until the first `{` at paren/bracket depth 0.
        let mut paren_depth: usize = 0;
        let mut bracket_depth: usize = 0;
        let mut has_cond_token = false;
        let mut then_open: Option<usize> = None;

        while let Some(ci) = line.get(pos) {
            match ci.item.kind {
                ItemKind::Punct(PunctKind::LParen) => {
                    paren_depth = paren_depth.saturating_add(1);
                    has_cond_token = true;
                }
                ItemKind::Punct(PunctKind::RParen) => {
                    paren_depth = paren_depth.checked_sub(1)?;
                    has_cond_token = true;
                }
                ItemKind::Punct(PunctKind::LBracket) => {
                    bracket_depth = bracket_depth.saturating_add(1);
                    has_cond_token = true;
                }
                ItemKind::Punct(PunctKind::RBracket) => {
                    bracket_depth = bracket_depth.checked_sub(1)?;
                    has_cond_token = true;
                }
                ItemKind::Punct(PunctKind::LBrace) if paren_depth == 0 && bracket_depth == 0 => {
                    then_open = Some(pos);
                    break;
                }
                ItemKind::Punct(PunctKind::RBrace) if paren_depth == 0 && bracket_depth == 0 => {
                    return None;
                }
                ItemKind::LineComment | ItemKind::DocComment => return None,
                _ => {
                    if ci.item.is_code() {
                        has_cond_token = true;
                    }
                }
            }
            pos = pos.saturating_add(1);
        }

        let open = then_open?;
        if !has_cond_token {
            return None;
        }
        let close = find_matching_delim(line, open)?;
        blocks.push((open, close));

        let Some(after_close) = next_code_idx(line, close.saturating_add(1)) else {
            chain_end = close;
            break;
        };

        if line.get(after_close)?.item.kind == ItemKind::Kw(Keyword::Else) {
            saw_else = true;
            let after_else = next_code_idx(line, after_close.saturating_add(1))?;
            match line.get(after_else)?.item.kind {
                ItemKind::Kw(Keyword::If) => {
                    pos = after_else;
                }
                ItemKind::Punct(PunctKind::LBrace) => {
                    let else_close = find_matching_delim(line, after_else)?;
                    blocks.push((after_else, else_close));
                    chain_end = else_close;
                    break;
                }
                _ => return None,
            }
        } else {
            chain_end = close;
            break;
        }
    }

    if !saw_else {
        return None;
    }

    // Ensure no unexpected trailing code follows the `if ... else { ... }` chain on this line.
    for ci in line.iter().skip(chain_end.saturating_add(1)) {
        if ci.item.is_comment() {
            continue;
        }
        let ok = if allow_expr_tail {
            matches!(
                ci.item.kind,
                ItemKind::Punct(
                    PunctKind::RParen | PunctKind::RBracket | PunctKind::Comma | PunctKind::Semi
                )
            )
        } else {
            ci.item.kind == ItemKind::Punct(PunctKind::Semi)
        };
        if !ok {
            return None;
        }
    }

    if blocks
        .iter()
        .any(|&(open, close)| open.saturating_add(1) < close)
    {
        Some(blocks)
    } else {
        None
    }
}

fn split_by_brace_blocks<'src>(
    line: &[ClassifiedItem<'src>],
    blocks: &[(usize, usize)],
) -> Option<Vec<Vec<ClassifiedItem<'src>>>> {
    let mut out: Vec<Vec<ClassifiedItem<'src>>> = Vec::new();
    let mut cursor: usize = 0;

    for &(open, close) in blocks {
        if open.saturating_add(1) >= close {
            // Keep empty `{}` blocks attached to their header line.
            continue;
        }
        let header = line.get(cursor..=open)?;
        let body = line.get(open.saturating_add(1)..close)?;
        out.push(header.to_vec());
        out.push(body.to_vec());
        cursor = close;
    }

    let tail = line.get(cursor..)?;
    if !tail.is_empty() {
        out.push(tail.to_vec());
    }

    Some(out)
}

fn has_balanced_delims(line: &[ClassifiedItem<'_>]) -> bool {
    let mut stack: Vec<DelimKind> = Vec::new();
    for ci in line {
        if let Some(kind) = opening_delim_kind(ci.item.kind) {
            stack.push(kind);
        } else if let Some(kind) = closing_delim_kind(ci.item.kind) {
            if stack.last().copied() != Some(kind) {
                return false;
            }
            let _ = stack.pop();
        }
    }
    stack.is_empty()
}

fn skip_generic_args(line: &[ClassifiedItem<'_>], open_idx: usize) -> Option<usize> {
    let first = line.get(open_idx)?;
    if first.item.kind != ItemKind::Punct(PunctKind::Lt)
        || first.angle != Some(AngleRole::GenericOpen)
    {
        return None;
    }
    let mut depth: usize = 1;
    for (idx, ci) in line.iter().enumerate().skip(open_idx.saturating_add(1)) {
        match ci.angle {
            Some(AngleRole::GenericOpen) => depth = depth.saturating_add(1),
            Some(AngleRole::GenericClose) => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(idx);
                }
            }
            Some(AngleRole::GenericDoubleClose) => {
                depth = depth.checked_sub(2)?;
                if depth == 0 {
                    return Some(idx);
                }
            }
            _ => {}
        }
    }
    None
}

fn try_split_fluent_chain_line<'src>(
    line: &[ClassifiedItem<'src>],
    rendered_col: usize,
    max_width: usize,
) -> Option<Vec<Vec<ClassifiedItem<'src>>>> {
    let soft_width = FLUENT_CHAIN_SOFT_WIDTH.min(max_width);
    if rendered_col <= soft_width || !has_balanced_delims(line) {
        return None;
    }

    let mut i: usize = 0;
    while i < line.len() {
        let Some(&ci) = line.get(i) else {
            break;
        };

        // Continuation line starting directly with `.method(...)` or `?.method(...)`.
        if i == 0
            && matches!(
                ci.item.kind,
                ItemKind::Punct(PunctKind::Dot | PunctKind::QuestionDot)
            )
        {
            if let Some(breaks) =
                scan_fluent_chain(line, 0, true, rendered_col, soft_width, max_width)
            {
                return split_at_indices(line, &breaks);
            }
            i = i.saturating_add(1);
            continue;
        }

        let (atom_end, prev_was_call) = if ci.item.kind == ItemKind::Punct(PunctKind::LParen) {
            let Some(close) = find_matching_delim(line, i) else {
                break;
            };
            let is_call = i
                .checked_sub(1)
                .and_then(|p| line.get(p))
                .is_some_and(|prev| {
                    matches!(
                        prev.item.kind,
                        ItemKind::Ident
                            | ItemKind::Kw(Keyword::Init | Keyword::SelfLower | Keyword::SelfUpper)
                            | ItemKind::Punct(PunctKind::RParen)
                    ) || matches!(
                        prev.angle,
                        Some(AngleRole::GenericClose | AngleRole::GenericDoubleClose)
                    )
                });
            (close, is_call)
        } else if matches!(
            ci.item.kind,
            ItemKind::Punct(PunctKind::LBracket | PunctKind::LBrace)
        ) {
            let Some(close) = find_matching_delim(line, i) else {
                break;
            };
            (close, false)
        } else if ci.item.kind == ItemKind::Punct(PunctKind::Lt)
            && ci.angle == Some(AngleRole::GenericOpen)
        {
            if let Some(close) = skip_generic_args(line, i) {
                (close, false)
            } else {
                (i, false)
            }
        } else if is_value_ending(ci) {
            (i, false)
        } else {
            i = i.saturating_add(1);
            continue;
        };

        let next = atom_end.saturating_add(1);
        if line.get(next).is_some_and(|n| {
            matches!(
                n.item.kind,
                ItemKind::Punct(PunctKind::Dot | PunctKind::QuestionDot)
            )
        }) {
            if let Some(breaks) = scan_fluent_chain(
                line,
                next,
                prev_was_call,
                rendered_col,
                soft_width,
                max_width,
            ) {
                return split_at_indices(line, &breaks);
            }
            // Advance past the chain start only; inner atoms are already handled via delim skipping.
            i = next.saturating_add(1);
        } else {
            i = next;
        }
    }

    None
}

fn scan_fluent_chain(
    line: &[ClassifiedItem<'_>],
    start: usize,
    initial_seen_call: bool,
    rendered_col: usize,
    soft_width: usize,
    max_width: usize,
) -> Option<Vec<usize>> {
    let mut pos = start;
    let mut dot_calls: usize = 0;
    let mut seen_call = initial_seen_call;
    let mut breaks: Vec<usize> = Vec::new();

    while let Some(dot) = line.get(pos) {
        if !matches!(
            dot.item.kind,
            ItemKind::Punct(PunctKind::Dot | PunctKind::QuestionDot)
        ) {
            break;
        }
        let dot_idx = pos;
        pos = pos.saturating_add(1);

        let Some(member) = line.get(pos) else {
            break;
        };
        if member.item.kind != ItemKind::Ident {
            break;
        }
        pos = pos.saturating_add(1);

        // Optional generic arguments `<...>`.
        if let Some(after_gen) = line.get(pos)
            && after_gen.item.kind == ItemKind::Punct(PunctKind::Lt)
            && after_gen.angle == Some(AngleRole::GenericOpen)
        {
            let Some(close) = skip_generic_args(line, pos) else {
                break;
            };
            pos = close.saturating_add(1);
        }

        // Optional call arguments `(...)`.
        if line
            .get(pos)
            .is_some_and(|t| t.item.kind == ItemKind::Punct(PunctKind::LParen))
        {
            let Some(close) = find_matching_delim(line, pos) else {
                break;
            };
            pos = close.saturating_add(1);
            dot_calls = dot_calls.saturating_add(1);
            if seen_call && dot_idx > 0 {
                breaks.push(dot_idx);
            }
            seen_call = true;
        }

        // Optional postfix `?` / `!` and subscripts `[...]`.
        while let Some(tok) = line.get(pos) {
            if tok.item.kind == ItemKind::Punct(PunctKind::Question)
                || (tok.item.kind == ItemKind::Punct(PunctKind::Bang)
                    && tok.sign == Some(SignRole::Postfix))
            {
                pos = pos.saturating_add(1);
            } else if tok.item.kind == ItemKind::Punct(PunctKind::LBracket) {
                let Some(close) = find_matching_delim(line, pos) else {
                    break;
                };
                pos = close.saturating_add(1);
            } else {
                break;
            }
        }
    }

    let total_calls = dot_calls.saturating_add(usize::from(initial_seen_call && start > 0));
    let should_split = !breaks.is_empty()
        && dot_calls >= 2
        && ((total_calls >= 3 && rendered_col > soft_width) || rendered_col > max_width);
    should_split.then_some(breaks)
}

fn split_at_indices<'src>(
    line: &[ClassifiedItem<'src>],
    indices: &[usize],
) -> Option<Vec<Vec<ClassifiedItem<'src>>>> {
    let mut parts: Vec<Vec<ClassifiedItem<'src>>> = Vec::new();
    let mut cursor: usize = 0;
    for &idx in indices {
        if idx <= cursor || idx >= line.len() {
            return None;
        }
        parts.push(line.get(cursor..idx)?.to_vec());
        cursor = idx;
    }
    let tail = line.get(cursor..)?;
    if tail.is_empty() {
        return None;
    }
    parts.push(tail.to_vec());
    Some(parts)
}

fn classify_items<'src>(items: &[Item<'src>]) -> Vec<ClassifiedItem<'src>> {
    let mut classified: Vec<ClassifiedItem<'src>> = items
        .iter()
        .copied()
        .map(|item| ClassifiedItem {
            item,
            angle: None,
            sign: None,
            qq: None,
        })
        .collect();

    let code_indices: Vec<usize> = items
        .iter()
        .enumerate()
        .filter_map(|(idx, item)| item.is_code().then_some(idx))
        .collect();

    classify_angles(items, &code_indices, &mut classified);
    classify_qq(items, &code_indices, &mut classified);
    classify_signs(items, &code_indices, &mut classified);

    classified
}

fn classify_angles(
    items: &[Item<'_>],
    code_indices: &[usize],
    classified: &mut [ClassifiedItem<'_>],
) {
    for (ci_pos, &item_idx) in code_indices.iter().enumerate() {
        let Some(entry) = classified.get(item_idx) else {
            continue;
        };
        if entry.angle.is_some() {
            continue;
        }
        if entry.item.kind != ItemKind::Punct(PunctKind::Lt) {
            continue;
        }

        if let Some(decl_or_upper) = generic_opener_context(items, code_indices, ci_pos)
            && let Some(matches) = try_match_generic(items, code_indices, ci_pos, decl_or_upper)
        {
            for (idx, role) in matches {
                if let Some(slot) = classified.get_mut(idx) {
                    slot.angle = Some(role);
                }
            }
        }
    }

    // Any remaining `<`, `>`, or `>>` is a binary operator.
    for entry in classified.iter_mut() {
        if matches!(
            entry.item.kind,
            ItemKind::Punct(PunctKind::Lt | PunctKind::Gt | PunctKind::GtGt)
        ) && entry.angle.is_none()
        {
            entry.angle = Some(AngleRole::Binary);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GenericOpenerKind {
    DeclOrTypeName,
    ImplParams,
    LowerIdentAttached,
}

fn generic_opener_context(
    items: &[Item<'_>],
    code_indices: &[usize],
    lt_code_pos: usize,
) -> Option<GenericOpenerKind> {
    let prev_code_pos = lt_code_pos.checked_sub(1)?;
    let prev_item_idx = *code_indices.get(prev_code_pos)?;
    let prev_item = *items.get(prev_item_idx)?;

    match prev_item.kind {
        ItemKind::Kw(Keyword::Impl) => Some(GenericOpenerKind::ImplParams),
        ItemKind::Kw(Keyword::SelfUpper) => Some(GenericOpenerKind::DeclOrTypeName),
        ItemKind::Ident => {
            if let Some(prev2_pos) = prev_code_pos.checked_sub(1)
                && let Some(&prev2_idx) = code_indices.get(prev2_pos)
                && let Some(prev2) = items.get(prev2_idx)
                && (prev2.text == "actor"
                    || matches!(
                        prev2.kind,
                        ItemKind::Kw(
                            Keyword::Func
                                | Keyword::Struct
                                | Keyword::Class
                                | Keyword::Enum
                                | Keyword::Trait
                                | Keyword::Typealias
                                | Keyword::Impl
                        )
                    ))
            {
                return Some(GenericOpenerKind::DeclOrTypeName);
            }

            if prev_item
                .text
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_uppercase())
            {
                return Some(GenericOpenerKind::DeclOrTypeName);
            }

            let lt_item_idx = *code_indices.get(lt_code_pos)?;
            let immediately_adjacent = prev_item_idx.saturating_add(1) == lt_item_idx;
            if immediately_adjacent {
                Some(GenericOpenerKind::LowerIdentAttached)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn try_match_generic(
    items: &[Item<'_>],
    code_indices: &[usize],
    lt_code_pos: usize,
    opener_kind: GenericOpenerKind,
) -> Option<Vec<(usize, AngleRole)>> {
    let lt_item_idx = *code_indices.get(lt_code_pos)?;
    let mut matches = vec![(lt_item_idx, AngleRole::GenericOpen)];

    let mut angle_depth: usize = 1;
    let mut paren_depth: usize = 0;
    let mut bracket_depth: usize = 0;
    let mut prev_kind: Option<ItemKind> = None;
    let mut count_inside: usize = 0;

    let mut pos = lt_code_pos.saturating_add(1);
    while let Some(&item_idx) = code_indices.get(pos) {
        let item = *items.get(item_idx)?;

        match item.kind {
            ItemKind::Punct(PunctKind::LParen) => {
                paren_depth = paren_depth.saturating_add(1);
            }
            ItemKind::Punct(PunctKind::RParen) => {
                paren_depth = paren_depth.checked_sub(1)?;
            }
            ItemKind::Punct(PunctKind::LBracket) => {
                bracket_depth = bracket_depth.saturating_add(1);
            }
            ItemKind::Punct(PunctKind::RBracket) => {
                bracket_depth = bracket_depth.checked_sub(1)?;
            }
            ItemKind::Punct(PunctKind::Lt) => {
                angle_depth = angle_depth.saturating_add(1);
                matches.push((item_idx, AngleRole::GenericOpen));
            }
            ItemKind::Punct(PunctKind::Gt) => {
                if count_inside == 0 || paren_depth != 0 || bracket_depth != 0 {
                    return None;
                }
                angle_depth = angle_depth.checked_sub(1)?;
                matches.push((item_idx, AngleRole::GenericClose));
                if angle_depth == 0 {
                    if valid_after_generic_close(items, code_indices, pos, opener_kind) {
                        return Some(matches);
                    }
                    return None;
                }
            }
            ItemKind::Punct(PunctKind::GtGt) => {
                if count_inside == 0 || paren_depth != 0 || bracket_depth != 0 || angle_depth < 2 {
                    return None;
                }
                angle_depth = angle_depth.checked_sub(2)?;
                matches.push((item_idx, AngleRole::GenericDoubleClose));
                if angle_depth == 0 {
                    if valid_after_generic_close(items, code_indices, pos, opener_kind) {
                        return Some(matches);
                    }
                    return None;
                }
            }
            kind if is_valid_generic_interior(kind) => {
                if is_type_atom_ident(kind) && prev_kind.is_some_and(is_type_atom_ident) {
                    return None;
                }
            }
            _ => return None,
        }

        prev_kind = Some(item.kind);
        count_inside = count_inside.saturating_add(1);
        pos = pos.saturating_add(1);
    }

    None
}

fn is_valid_generic_interior(kind: ItemKind) -> bool {
    matches!(
        kind,
        ItemKind::Ident
            | ItemKind::Kw(Keyword::SelfUpper | Keyword::Any)
            | ItemKind::Punct(
                PunctKind::Comma
                    | PunctKind::Colon
                    | PunctKind::Amp
                    | PunctKind::Dot
                    | PunctKind::Question
                    | PunctKind::QuestionQuestion
                    | PunctKind::Arrow
            )
    )
}

fn is_type_atom_ident(kind: ItemKind) -> bool {
    matches!(kind, ItemKind::Ident | ItemKind::Kw(Keyword::SelfUpper))
}

fn has_newline_between(items: &[Item<'_>], a_idx: usize, b_idx: usize) -> bool {
    let start = a_idx.saturating_add(1);
    let Some(slice) = items.get(start..b_idx) else {
        return false;
    };
    slice.iter().any(|it| it.kind == ItemKind::Newline)
}

fn valid_after_generic_close(
    items: &[Item<'_>],
    code_indices: &[usize],
    close_code_pos: usize,
    opener_kind: GenericOpenerKind,
) -> bool {
    let Some(&close_item_idx) = code_indices.get(close_code_pos) else {
        return false;
    };
    let Some(&next_item_idx) = code_indices.get(close_code_pos.saturating_add(1)) else {
        return matches!(
            opener_kind,
            GenericOpenerKind::DeclOrTypeName | GenericOpenerKind::ImplParams
        );
    };
    if has_newline_between(items, close_item_idx, next_item_idx) {
        return matches!(
            opener_kind,
            GenericOpenerKind::DeclOrTypeName | GenericOpenerKind::ImplParams
        );
    }
    let Some(next_item) = items.get(next_item_idx) else {
        return false;
    };

    match opener_kind {
        GenericOpenerKind::ImplParams => matches!(
            next_item.kind,
            ItemKind::Ident
                | ItemKind::Kw(Keyword::SelfUpper | Keyword::Any | Keyword::Where | Keyword::For)
                | ItemKind::Punct(PunctKind::LBracket | PunctKind::LParen | PunctKind::LBrace)
        ),
        GenericOpenerKind::DeclOrTypeName => matches!(
            next_item.kind,
            ItemKind::Punct(
                PunctKind::LParen
                    | PunctKind::LBrace
                    | PunctKind::RBrace
                    | PunctKind::RParen
                    | PunctKind::RBracket
                    | PunctKind::Comma
                    | PunctKind::Semi
                    | PunctKind::Dot
                    | PunctKind::QuestionDot
                    | PunctKind::Colon
                    | PunctKind::Eq
                    | PunctKind::Arrow
                    | PunctKind::Question
                    | PunctKind::QuestionQuestion
                    | PunctKind::Gt
                    | PunctKind::GtGt
                    | PunctKind::Amp
                    | PunctKind::EqEq
                    | PunctKind::BangEq
            ) | ItemKind::Kw(Keyword::Where | Keyword::For | Keyword::In | Keyword::Else)
        ),
        GenericOpenerKind::LowerIdentAttached => matches!(
            next_item.kind,
            ItemKind::Punct(
                PunctKind::LParen
                    | PunctKind::LBrace
                    | PunctKind::RBrace
                    | PunctKind::Dot
                    | PunctKind::QuestionDot
                    | PunctKind::RParen
                    | PunctKind::RBracket
                    | PunctKind::Comma
                    | PunctKind::Semi
            )
        ),
    }
}

fn classify_qq(items: &[Item<'_>], code_indices: &[usize], classified: &mut [ClassifiedItem<'_>]) {
    for (ci_pos, &item_idx) in code_indices.iter().enumerate() {
        let Some(entry) = classified.get(item_idx) else {
            continue;
        };
        if entry.item.kind != ItemKind::Punct(PunctKind::QuestionQuestion) {
            continue;
        }

        let role = match code_indices.get(ci_pos.saturating_add(1)) {
            None => QuestionQuestionRole::TypeOptional,
            Some(&next_idx) => {
                if has_newline_between(items, item_idx, next_idx) {
                    let prev_attached = ci_pos
                        .checked_sub(1)
                        .and_then(|p| code_indices.get(p))
                        .is_some_and(|&prev_idx| prev_idx.saturating_add(1) == item_idx);
                    if prev_attached {
                        QuestionQuestionRole::TypeOptional
                    } else {
                        QuestionQuestionRole::BinaryCoalesce
                    }
                } else if let Some(next_item) = items.get(next_idx)
                    && matches!(
                        next_item.kind,
                        ItemKind::Punct(
                            PunctKind::Eq
                                | PunctKind::Comma
                                | PunctKind::RParen
                                | PunctKind::RBracket
                                | PunctKind::Gt
                                | PunctKind::GtGt
                                | PunctKind::LBrace
                                | PunctKind::Arrow
                                | PunctKind::Question
                                | PunctKind::QuestionQuestion
                                | PunctKind::Semi
                        ) | ItemKind::Kw(
                            Keyword::Where | Keyword::Else | Keyword::For | Keyword::In
                        )
                    )
                {
                    QuestionQuestionRole::TypeOptional
                } else {
                    QuestionQuestionRole::BinaryCoalesce
                }
            }
        };

        if let Some(slot) = classified.get_mut(item_idx) {
            slot.qq = Some(role);
        }
    }
}

fn classify_signs(
    items: &[Item<'_>],
    code_indices: &[usize],
    classified: &mut [ClassifiedItem<'_>],
) {
    for (ci_pos, &item_idx) in code_indices.iter().enumerate() {
        let Some(entry) = classified.get(item_idx) else {
            continue;
        };
        let kind = entry.item.kind;
        if !matches!(
            kind,
            ItemKind::Punct(PunctKind::Minus | PunctKind::Plus | PunctKind::Bang)
        ) {
            continue;
        }

        let prev_on_same_line: Option<ClassifiedItem<'_>> = ci_pos
            .checked_sub(1)
            .and_then(|p| code_indices.get(p).copied())
            .filter(|&prev_idx| !has_newline_between(items, prev_idx, item_idx))
            .and_then(|prev_idx| classified.get(prev_idx).copied());

        let after_value = prev_on_same_line.is_some_and(is_value_ending);

        let role = match kind {
            ItemKind::Punct(PunctKind::Bang) => {
                if after_value {
                    SignRole::Postfix
                } else {
                    SignRole::UnaryPrefix
                }
            }
            ItemKind::Punct(PunctKind::Minus | PunctKind::Plus) => {
                if after_value {
                    SignRole::Binary
                } else {
                    SignRole::UnaryPrefix
                }
            }
            _ => SignRole::Binary,
        };

        if let Some(slot) = classified.get_mut(item_idx) {
            slot.sign = Some(role);
        }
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
    match prev.item.kind {
        ItemKind::Ident
        | ItemKind::Number
        | ItemKind::StringLit
        | ItemKind::Kw(
            Keyword::SelfLower | Keyword::SelfUpper | Keyword::True | Keyword::False | Keyword::Nil,
        )
        | ItemKind::Punct(
            PunctKind::LParen
            | PunctKind::LBracket
            | PunctKind::RParen
            | PunctKind::RBracket
            | PunctKind::RBrace
            | PunctKind::Question,
        ) => false,
        ItemKind::Punct(PunctKind::Bang) => prev.sign != Some(SignRole::Postfix),
        ItemKind::Punct(PunctKind::QuestionQuestion) => {
            prev.qq != Some(QuestionQuestionRole::TypeOptional)
        }
        ItemKind::Punct(PunctKind::Gt | PunctKind::GtGt) => !matches!(
            prev.angle,
            Some(AngleRole::GenericClose | AngleRole::GenericDoubleClose)
        ),
        _ => true,
    }
}

fn space_before_lparen(prev: ClassifiedItem<'_>) -> bool {
    match prev.item.kind {
        ItemKind::Ident
        | ItemKind::Number // A tuple projection, as in `pair.0`.
        | ItemKind::Kw(Keyword::Init | Keyword::SelfLower | Keyword::SelfUpper)
        | ItemKind::Punct(
            PunctKind::LParen
            | PunctKind::LBracket
            | PunctKind::RParen
            | PunctKind::RBracket
            | PunctKind::RBrace
            | PunctKind::Question,
        ) => false,
        ItemKind::Punct(PunctKind::Bang) => prev.sign != Some(SignRole::Postfix),
        ItemKind::Punct(PunctKind::Gt | PunctKind::GtGt) => !matches!(
            prev.angle,
            Some(AngleRole::GenericClose | AngleRole::GenericDoubleClose)
        ),
        _ => true,
    }
}

fn space_before_lbracket(prev: ClassifiedItem<'_>) -> bool {
    match prev.item.kind {
        ItemKind::Ident
        | ItemKind::Number // A tuple projection, as in `pair.0`.
        | ItemKind::Kw(Keyword::SelfLower | Keyword::SelfUpper)
        | ItemKind::Punct(
            PunctKind::LParen
            | PunctKind::LBracket
            | PunctKind::RParen
            | PunctKind::RBracket
            | PunctKind::Question,
        ) => false,
        ItemKind::Punct(PunctKind::Bang) => prev.sign != Some(SignRole::Postfix),
        ItemKind::Punct(PunctKind::Gt | PunctKind::GtGt) => !matches!(
            prev.angle,
            Some(AngleRole::GenericClose | AngleRole::GenericDoubleClose)
        ),
        _ => true,
    }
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
