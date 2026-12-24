//! Line expansion rules: single-line `if ... else` statements and long fluent dot chains.

use finch_syntax::lexer::token::Keyword;

use crate::FormatConfig;
use crate::scanner::{ItemKind, PunctKind};

use super::spacing::rendered_line_width;
use super::{
    AngleRole, ClassifiedItem, DelimFrame, DelimKind, SignRole, closing_delim_kind,
    current_base_indent, is_header_continuation, is_leading_continuation, is_value_ending,
    opening_delim_kind,
};

/// Soft column width above which fluent dot-method chains with `>= 3` calls are broken.
const FLUENT_CHAIN_SOFT_WIDTH: usize = 72;

pub(super) fn try_expand_line<'src>(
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
