//! A lent argument must not live much longer than an owned one.
//!
//! A function that owns a parameter ends it where it passes it on for the
//! last time, or with the variable that took it over. A lent one stays until
//! the function returns. So nothing that takes time or memory may follow
//! there: no call, no allocation and no loop. This walks forward from every
//! such place in the finished function. [`crate::passes::borrow`] decides from
//! the other direction, before any reference is counted.

use std::collections::BTreeSet;

use super::structure::known_callee;
use super::{Reporter, VerifyErrorKind};
use crate::ir::{
    AggregateKind, LocalId, MirConst, MirFunction, MirModule, Operand, Place, Rvalue,
    StatementKind, TerminatorKind,
};

/// A block and one of its instructions. The terminator comes after the last
/// statement.
type Point = (usize, usize);

pub(super) fn check_ends(module: &MirModule, func: &MirFunction, report: &mut Reporter<'_>) {
    for &param in &func.params {
        if func.is_borrowed(param)
            && let Some((block, at)) = early_end(module, func, param)
        {
            let block = &func.blocks[block];
            let span = block.statements.get(at).map_or_else(
                || block.terminator.as_ref().map_or(func.span, |t| t.span),
                |stmt| stmt.span,
            );
            report.at(block.id, (at < block.statements.len()).then_some(at), span);
            report.error(
                VerifyErrorKind::InvalidBorrow { local: param },
                format!(
                    "`{}` borrows {param}, but goes on working after its last use",
                    func.symbol
                ),
            );
        }
    }
}

/// The place where an owned parameter would end, if work can follow it.
fn early_end(module: &MirModule, func: &MirFunction, param: LocalId) -> Option<Point> {
    let mut names = vec![param];
    let mut next = 0;
    while let Some(&name) = names.get(next) {
        next += 1;
        for (b, block) in func.blocks.iter().enumerate() {
            for (s, stmt) in block.statements.iter().enumerate() {
                match &stmt.kind {
                    StatementKind::Assign {
                        dest,
                        value: Rvalue::Use(Operand::Copy(from)),
                    } if from.whole() == Some(name) => {
                        if let Some(to) = dest.whole()
                            && !names.contains(&to)
                            && to != LocalId::RETURN_PLACE
                            && !Rest::of(func, (b, s), name).reads
                        {
                            names.push(to);
                        }
                    }
                    StatementKind::StorageDead(local)
                        if *local == name && Rest::of(func, (b, s), name).works =>
                    {
                        return Some((b, s));
                    }
                    _ => {}
                }
            }
            let Some(TerminatorKind::Call { callee, args, .. }) =
                block.terminator.as_ref().map(|term| &term.kind)
            else {
                continue;
            };
            let target = known_callee(module, func, callee);
            let lent = args.iter().enumerate().any(|(index, arg)| {
                arg.place().and_then(Place::whole) == Some(name)
                    && target
                        .and_then(|f| f.params.get(index).map(|&p| f.is_borrowed(p)))
                        .unwrap_or(false)
            });
            let point = (b, block.statements.len());
            if lent {
                let rest = Rest::of(func, point, name);
                if rest.works && !rest.reads {
                    return Some(point);
                }
            }
        }
    }
    None
}

/// What can run after an instruction.
#[derive(Default)]
struct Rest {
    /// Something reads the local again.
    reads: bool,
    /// There is a call, an allocation or a loop.
    works: bool,
}

impl Rest {
    fn of(func: &MirFunction, (block, at): Point, local: LocalId) -> Self {
        let mut rest = Self::default();
        rest.block(func, block, at + 1, local);
        let mut seen = BTreeSet::new();
        let mut pending = successors(func, block);
        while let Some(b) = pending.pop() {
            if seen.insert(b) {
                rest.block(func, b, 0, local);
                rest.works |= is_in_loop(func, b);
                pending.extend(successors(func, b));
            }
        }
        rest
    }

    fn block(&mut self, func: &MirFunction, block: usize, from: usize, local: LocalId) {
        let Some(block) = func.blocks.get(block) else {
            return;
        };
        for stmt in block.statements.iter().skip(from) {
            stmt.kind
                .for_each_place(|place| self.reads |= place.local == local);
            stmt.kind.for_each_operand(|op| self.operand(op));
            self.works |= match &stmt.kind {
                StatementKind::Assign { value, .. } => match value {
                    Rvalue::AllocClass { .. }
                    | Rvalue::AllocClosure { .. }
                    | Rvalue::BoxExistential { .. } => true,
                    Rvalue::Aggregate { kind, .. } => matches!(kind, AggregateKind::Array(_)),
                    _ => false,
                },
                _ => false,
            };
        }
        if let Some(term) = &block.terminator
            && from <= block.statements.len()
        {
            term.kind
                .for_each_place(|place| self.reads |= place.local == local);
            term.kind.for_each_operand(|op| self.operand(op));
            self.works |= matches!(term.kind, TerminatorKind::Call { .. });
        }
    }

    /// A text literal is made where it is used.
    fn operand(&mut self, op: &Operand) {
        self.works |= matches!(op, Operand::Const(MirConst::String(text)) if !text.is_empty());
    }
}

fn successors(func: &MirFunction, block: usize) -> Vec<usize> {
    let term = func.blocks.get(block).and_then(|b| b.terminator.as_ref());
    let next = term.map(|term| term.kind.successors()).unwrap_or_default();
    next.iter().map(|id| id.index()).collect()
}

fn is_in_loop(func: &MirFunction, block: usize) -> bool {
    let mut seen = BTreeSet::new();
    let mut pending = successors(func, block);
    while let Some(b) = pending.pop() {
        if b == block {
            return true;
        }
        if seen.insert(b) {
            pending.extend(successors(func, b));
        }
    }
    false
}
