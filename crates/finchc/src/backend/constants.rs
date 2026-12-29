//! The constants of a program for `finch fuzz`. A place behind `if key == "nan"` is
//! hard to reach by chance, and easy with this text.

use std::collections::BTreeSet;

use finch_diagnostics::FileId;
use finch_mir::{
    BinaryOp, MirConst, MirFunction, MirModule, Operand, Rvalue, StatementKind, TerminatorKind,
};

use crate::testing::fuzz::Constants;

/// A longer text is more often a message than something to compare with.
const LONGEST_TEXT: usize = 64;

/// Numbers come from comparisons and the arms of a `match`. Texts can come from
/// anywhere, because a call compares them.
pub(super) fn constants(module: &MirModule, files: &BTreeSet<FileId>) -> Constants {
    let mut texts = BTreeSet::new();
    let mut numbers = BTreeSet::new();
    let wanted = module.functions.iter();
    for function in wanted.filter(|function| files.contains(&function.span.file)) {
        add_texts(function, &mut texts);
        add_numbers(function, &mut numbers);
    }
    Constants {
        texts: texts.into_iter().map(str::to_owned).collect(),
        numbers: numbers
            .into_iter()
            .filter_map(|number| i64::try_from(number).ok())
            .collect(),
    }
}

fn add_texts<'a>(function: &'a MirFunction, texts: &mut BTreeSet<&'a str>) {
    let mut add = |operand: &'a Operand| {
        if let Operand::Const(MirConst::String(text)) = operand
            && (1..=LONGEST_TEXT).contains(&text.len())
        {
            texts.insert(text.as_str());
        }
    };
    for block in &function.blocks {
        for statement in &block.statements {
            if let StatementKind::Assign { value, .. } = &statement.kind {
                value.for_each_operand(&mut add);
            }
        }
        if let Some(terminator) = &block.terminator {
            terminator.kind.for_each_operand(&mut add);
        }
    }
}

fn add_numbers(function: &MirFunction, numbers: &mut BTreeSet<i128>) {
    for block in &function.blocks {
        for statement in &block.statements {
            let StatementKind::Assign { value, .. } = &statement.kind else {
                continue;
            };
            let Rvalue::BinaryOp { op, lhs, rhs } = value else {
                continue;
            };
            use BinaryOp::{Eq, Ge, Gt, Le, Lt, Ne};
            if matches!(op, Eq | Ne | Lt | Le | Gt | Ge) {
                for operand in [lhs, rhs] {
                    if let Operand::Const(MirConst::Int { value, .. }) = operand {
                        numbers.insert(*value);
                    }
                }
            }
        }
        if let Some(terminator) = &block.terminator
            && let TerminatorKind::SwitchInt { targets, .. } = &terminator.kind
        {
            numbers.extend(targets.iter().map(|(value, _)| *value));
        }
    }
}
