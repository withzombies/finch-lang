//! A lent argument must not live much longer than an owned one.
//!
//! A function that owns a parameter ends it where it passes it on for the
//! last time, or with the variable that took it over. A lent one stays until
//! the function returns. So nothing that takes time or memory may follow
//! there: no call, no allocation and no loop. This walks forward from every
//! such place in the finished function. [`crate::passes::borrow`] decides from
//! the other direction, before any reference is counted.

use super::structure::known_callee;
use super::{Reporter, VerifyErrorKind};
use crate::ir::{
    LocalId, MirFunction, MirModule, Operand, Place, Rvalue, StatementKind, TerminatorKind,
};

/// A block and one of its instructions. The terminator comes after the last
/// statement.
type Point = (usize, usize);

pub(super) fn check_ends(module: &MirModule, func: &MirFunction, report: &mut Reporter<'_>) {
    let mut rest = None;
    for &param in &func.params {
        if !func.is_borrowed(param) {
            continue;
        }
        let rest = rest.get_or_insert_with(|| Rest::of(func));
        if let Some((block, at)) = early_end(module, func, rest, param) {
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
fn early_end(
    module: &MirModule,
    func: &MirFunction,
    rest: &Rest<'_>,
    param: LocalId,
) -> Option<Point> {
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
                            && !rest.reads_after((b, s), name)
                        {
                            names.push(to);
                        }
                    }
                    StatementKind::StorageDead(local)
                        if *local == name && rest.works_after((b, s)) =>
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
            if lent && rest.works_after(point) && !rest.reads_after(point, name) {
                return Some(point);
            }
        }
    }
    None
}

/// Precomputed CFG reachability facts for answering what can run after an
/// instruction without repeated per-block cycle searches.
struct Rest<'a> {
    func: &'a MirFunction,
    work_after: Vec<bool>,
    succs: Vec<Vec<usize>>,
}

impl<'a> Rest<'a> {
    fn of(func: &'a MirFunction) -> Self {
        let succs = func
            .blocks
            .iter()
            .map(|b| {
                b.terminator
                    .as_ref()
                    .map(|term| {
                        term.kind
                            .successors()
                            .into_iter()
                            .map(|id| id.index())
                            .collect()
                    })
                    .unwrap_or_default()
            })
            .collect();
        Self {
            func,
            work_after: func.work_after(),
            succs,
        }
    }

    /// Can a call, an allocation, a non-empty string literal, or a loop run
    /// strictly after `(block, at)`?
    fn works_after(&self, (block, at): Point) -> bool {
        if self.work_after.get(block).copied().unwrap_or(false) {
            return true;
        }
        let Some(block) = self.func.blocks.get(block) else {
            return false;
        };
        if block
            .statements
            .iter()
            .skip(at + 1)
            .any(|s| s.kind.does_work())
        {
            return true;
        }
        block
            .terminator
            .as_ref()
            .is_some_and(|term| at < block.statements.len() && term.kind.does_work())
    }

    /// Can any instruction strictly after `(block, at)` read `local`?
    fn reads_after(&self, (block, at): Point, local: LocalId) -> bool {
        if self.block_reads_from(block, at + 1, local) {
            return true;
        }
        let mut seen = vec![false; self.func.blocks.len()];
        let mut pending = self.succs.get(block).cloned().unwrap_or_default();
        while let Some(b) = pending.pop() {
            let Some(visited) = seen.get_mut(b) else {
                continue;
            };
            if *visited {
                continue;
            }
            *visited = true;
            if self.block_reads_from(b, 0, local) {
                return true;
            }
            if let Some(next) = self.succs.get(b) {
                pending.extend(next);
            }
        }
        false
    }

    fn block_reads_from(&self, block: usize, from: usize, local: LocalId) -> bool {
        let Some(block) = self.func.blocks.get(block) else {
            return false;
        };
        let mut reads = false;
        for stmt in block.statements.iter().skip(from) {
            stmt.kind
                .for_each_place(|place| reads |= place.local == local);
            if reads {
                return true;
            }
        }
        if let Some(term) = &block.terminator
            && from <= block.statements.len()
        {
            term.kind
                .for_each_place(|place| reads |= place.local == local);
        }
        reads
    }
}
