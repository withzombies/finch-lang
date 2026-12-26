//! Take a collection out of a value that nobody reads again.
//!
//! In `let items = self.items.appending(x)` the parameter `self` still holds
//! the array when the append runs, so the array has two owners and is copied.
//! If no path reads `self.items` again, this pass moves the array out of
//! `self` and leaves nothing there. The append then finds the only owner.
//!
//! [`edits`] says where that is worth it. The function has to own a parameter
//! that it takes from, and the caller would otherwise lend it. A wrong answer
//! costs a count. [`reads`] says what is read later. A wrong answer would lose
//! data, so [`crate::verify`] checks the result in its own way.

mod edits;
mod reads;

use std::collections::BTreeSet;

use crate::ir::{
    LocalId, LocalKind, MirFunction, MirModule, Operand, Place, Rvalue, Statement, StatementKind,
};
use edits::Edits;
use reads::reads_after;

/// Take each part at its last read. Returns how many reads became a
/// [`Rvalue::Take`].
pub(super) fn run(module: &MirModule, functions: &mut [MirFunction]) -> usize {
    let edits = Edits::of(module, functions);
    let mut count = 0;
    for func in functions {
        count += take(module, func, &edits);
    }
    count
}

fn take(module: &MirModule, func: &mut MirFunction, edits: &Edits) -> usize {
    let fixed = fixed_locals(func);
    let wanted = |stmt: &Statement, func: &MirFunction| {
        copied_part(&stmt.kind).is_some_and(|(to, from)| {
            edits.reach(func.id, to)
                && !fixed.contains(&from.local)
                && can_take(module, func, to, from)
        })
    };
    let mut sources = BTreeSet::new();
    for stmt in func.blocks.iter().flat_map(|block| &block.statements) {
        if wanted(stmt, func)
            && let Some((_, from)) = copied_part(&stmt.kind)
        {
            sources.insert(from.local);
        }
    }
    if sources.is_empty() {
        return 0;
    }
    let mut count = 0;
    for (index, mut later) in reads_after(func, sources).into_iter().enumerate() {
        let mut found = Vec::new();
        for (at, stmt) in func.blocks[index].statements.iter().enumerate().rev() {
            if wanted(stmt, func)
                && let Some((_, from)) = copied_part(&stmt.kind)
                && !later.contains(from)
            {
                found.push(at);
            }
            later.before_statement(&stmt.kind);
        }
        count += found.len();
        for at in found {
            if let StatementKind::Assign { value, .. } = &mut func.blocks[index].statements[at].kind
                && let Rvalue::Use(Operand::Copy(from)) = value
            {
                *value = Rvalue::Take(from.clone());
            }
        }
    }
    count
}

/// `to = from.part`, where `from` holds the part itself.
fn copied_part(stmt: &StatementKind) -> Option<(LocalId, &Place)> {
    let StatementKind::Assign {
        dest,
        value: Rvalue::Use(Operand::Copy(from)),
    } = stmt
    else {
        return None;
    };
    let to = dest.whole()?;
    (to != from.local && !from.is_local() && from.is_inline()).then_some((to, from))
}

fn can_take(module: &MirModule, func: &MirFunction, to: LocalId, from: &Place) -> bool {
    let source = &func.locals[from.local.index()];
    matches!(
        source.kind,
        LocalKind::Param | LocalKind::User | LocalKind::Temp
    ) && func.owns_claim(module, from.local)
        && func.owns_claim(module, to)
        && module
            .place_ty(func, from)
            .is_some_and(|ty| ty.needs_arc(module) && !module.release_is_visible(&ty))
}

/// Locals that a cleanup, a borrower or another task can read by name.
fn fixed_locals(func: &MirFunction) -> BTreeSet<LocalId> {
    let mut fixed: BTreeSet<_> = func.borrowed_params.iter().copied().collect();
    fixed.extend(func.exit_actions.iter().filter_map(|a| a.resource_local));
    for (_, meta) in func.handoffs() {
        fixed.extend(meta.args.iter().flat_map(|arg| arg.aliases.iter().copied()));
    }
    fixed
}
