//! Context-sensitive token classification for `<`/`>`/`>>`, `??`, and `+`/`-`/`!`.

use finch_syntax::lexer::token::Keyword;

use crate::scanner::{Item, ItemKind, PunctKind};

use super::{AngleRole, ClassifiedItem, QuestionQuestionRole, SignRole, is_value_ending};

/// The braces of `#{1, 2}` get the kinds of square brackets, so every later rule
/// treats a set literal like an array literal. The text of an item stays.
fn with_set_brackets<'src>(items: &[Item<'src>]) -> Vec<Item<'src>> {
    let mut items = items.to_vec();
    // The kind that closes each open brace.
    let mut closing = Vec::new();
    let mut previous = None;
    for item in items.iter_mut().filter(|item| item.is_code()) {
        let kind = item.kind;
        match kind {
            ItemKind::Punct(PunctKind::LBrace) => {
                let is_set = previous == Some(ItemKind::Punct(PunctKind::Hash));
                closing.push(if is_set {
                    PunctKind::RBracket
                } else {
                    PunctKind::RBrace
                });
                if is_set {
                    item.kind = ItemKind::Punct(PunctKind::LBracket);
                }
            }
            ItemKind::Punct(PunctKind::RBrace) => {
                item.kind = ItemKind::Punct(closing.pop().unwrap_or(PunctKind::RBrace));
            }
            _ => {}
        }
        previous = Some(kind);
    }
    items
}

pub(super) fn classify_items<'src>(items: &[Item<'src>]) -> Vec<ClassifiedItem<'src>> {
    let items = &with_set_brackets(items);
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
