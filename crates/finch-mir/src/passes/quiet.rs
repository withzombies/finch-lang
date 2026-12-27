//! What runs while storage in an object has no value.
//!
//! In `self.page = self.page.adding(x)` the field can only give up its value
//! if nothing finds it empty before the new one is there. Lowering puts a
//! branch on [`MirConst::IsQuiet`] where the field would give it up, and one
//! after the store. This pass follows the ways between them. The answer is yes
//! if everything on these ways
//!
//! - comes back: it does not wait, fail or stop with a cancellation,
//! - is known: no closure, trait object or foreign function whose body the
//!   compiler does not see here,
//! - does not look at that field, in any object of the class.
//!
//! This includes the functions that it calls, the closures that it gets, the
//! `==` and `hash` of keys and each `drop` method that a release can run. The
//! branches then go one way. If the answer is no, the code is as it would be
//! without the question, and the change copies.
//!
//! The verifier checks the result with a search of its own.

use std::collections::BTreeSet;

use finch_diagnostics::Span;

use crate::ir::{
    BasicBlock, BlockId, FuncId, MirConst, MirFunction, MirModule, Operand, Place, Statement,
    StatementKind, Terminator, TerminatorKind, TrapReason,
};

mod closures;
mod facts;

use facts::{Facts, Field, Gather, Program};

/// Why storage keeps its value during a call, so that the change copies it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Noise {
    /// Something waits or starts a task.
    Waits,
    /// A closure that comes from elsewhere.
    Closure,
    /// A method of a trait object.
    TraitObject,
    /// A native function of a library.
    Foreign,
    /// The runtime can report an error.
    Fails,
    /// A cleanup runs program code.
    Cleanup,
    /// The new value may never be stored.
    Leaves,
    /// Something looks at the field.
    Reads,
}

/// A field that keeps its value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeptValue {
    /// The function with the assignment.
    pub function: FuncId,
    /// The assignment or the call in it.
    pub span: Span,
    /// What is in the way.
    pub noise: Noise,
    /// Where that happens.
    pub at: Span,
}

pub(super) fn run(module: &mut MirModule) {
    let asking: Vec<_> = module
        .functions
        .iter()
        .filter(|func| func.blocks.iter().any(|block| question(block).is_some()))
        .map(|func| func.id)
        .collect();
    if asking.is_empty() {
        return;
    }
    let program = Program::of(module);
    let mut answers = Vec::new();
    for id in asking {
        let Some(func) = module.function(id) else {
            continue;
        };
        let asked: BTreeSet<_> = func.blocks.iter().filter_map(question).collect();
        for number in asked {
            let region = Region::of(module, &program, func, number);
            let blocks = region.blocks.clone();
            let answer = if region.fields.is_empty() {
                Answer::NothingToGive
            } else {
                region.noise(&program).map_or(Answer::Quiet, Answer::Noise)
            };
            answers.push((id, number, blocks, answer));
        }
    }
    for (id, number, region, answer) in answers {
        let Some(func) = module.functions.get_mut(id.index()) else {
            continue;
        };
        if let Answer::Noise((noise, at)) = answer {
            let asks = func.blocks.iter().find(|b| question(b) == Some(number));
            let span = asks.and_then(|b| b.terminator.as_ref()).map(|t| t.span);
            module.kept_values.push(KeptValue {
                function: id,
                span: span.unwrap_or(at),
                noise,
                at,
            });
        }
        let is_quiet = matches!(answer, Answer::Quiet);
        if is_quiet {
            forbid_cancellation(func, &region);
        }
        for block in &mut func.blocks {
            if question(block) == Some(number)
                && let Some(term) = &mut block.terminator
                && let Some((yes, no)) = branches(&term.kind)
            {
                term.kind = TerminatorKind::Goto(if is_quiet { yes } else { no });
            }
        }
    }
}

enum Answer {
    Quiet,
    Noise((Noise, Span)),
    /// The assignment has no collection to give, or gives it up without asking.
    NothingToGive,
}

/// The question that a block ends with.
fn question(block: &BasicBlock) -> Option<u32> {
    match &block.terminator.as_ref()?.kind {
        TerminatorKind::SwitchInt {
            discr: Operand::Const(MirConst::IsQuiet(question)),
            ..
        } => Some(*question),
        _ => None,
    }
}

fn branches(term: &TerminatorKind) -> Option<(BlockId, BlockId)> {
    match term {
        TerminatorKind::SwitchInt {
            targets, otherwise, ..
        } => Some((targets.first()?.1, *otherwise)),
        _ => None,
    }
}

/// A cancellation from outside waits, and nothing in the region can cancel
/// itself. Going on with an empty field would be worse than stopping.
fn forbid_cancellation(func: &mut MirFunction, region: &BTreeSet<BlockId>) {
    let mut stop = None;
    for &at in region {
        let Some(Terminator {
            kind: TerminatorKind::Call { cancel, .. },
            span,
        }) = &func.blocks[at.index()].terminator
        else {
            continue;
        };
        if cancel.is_none() {
            continue;
        }
        let span = *span;
        let stop = *stop.get_or_insert_with(|| {
            let block = func.add_block();
            let reason = "a call was cancelled while its field had no value";
            let reason = TrapReason::Custom(reason.into());
            let trap = TerminatorKind::Trap { reason };
            func.blocks[block.index()].terminator = Some(Terminator::new(trap, span));
            block
        });
        if let Some(term) = &mut func.blocks[at.index()].terminator
            && let TerminatorKind::Call { cancel, .. } = &mut term.kind
        {
            *cancel = Some(stop);
        }
    }
}

/// The code of a function between the first and the last branch on a question.
struct Region<'a> {
    blocks: BTreeSet<BlockId>,
    /// The fields that give up their value.
    fields: BTreeSet<Field>,
    gather: Gather<'a>,
    made: Facts,
}

impl<'a> Region<'a> {
    fn of(
        module: &'a MirModule,
        program: &'a Program<'a>,
        func: &'a MirFunction,
        number: u32,
    ) -> Self {
        let mut region = Self {
            blocks: BTreeSet::new(),
            fields: BTreeSet::new(),
            gather: Gather::of(module, program, func),
            made: Gather::made(module, program, func),
        };
        let holds = |block: BlockId, begins: bool| {
            let mut statements = func.block(block).into_iter().flat_map(|b| &b.statements);
            statements.any(|stmt| stmt.kind == StatementKind::SetKeyCallback(begins))
        };
        let asks = func.blocks.iter().filter(|b| question(b) == Some(number));
        let mut pending: Vec<_> = asks
            .filter_map(|block| branches(&block.terminator.as_ref()?.kind))
            .filter(|(yes, _)| holds(*yes, true))
            .map(|(yes, _)| (yes, BTreeSet::new()))
            .collect();
        let mut seen = BTreeSet::new();
        while let Some((at, mut empty)) = pending.pop() {
            if !seen.insert((at, empty.clone())) {
                continue;
            }
            let Some(block) = func.block(at) else {
                continue;
            };
            let Some(term) = &block.terminator else {
                continue;
            };
            region.blocks.insert(at);
            for stmt in &block.statements {
                region.statement(module, func, stmt, &mut empty);
            }
            region.gather.terminator(term, !empty.is_empty());
            match (question(block), branches(&term.kind)) {
                (Some(asked), Some((yes, _))) if asked == number => {
                    if !holds(yes, false) {
                        pending.push((yes, empty));
                    }
                }
                (Some(_), _) => region.gather.noise(Noise::Leaves, term.span),
                _ if facts::leaves(&term.kind) => region.gather.noise(Noise::Leaves, term.span),
                _ => {
                    let exits = facts::ordinary_exits(&term.kind).into_iter();
                    pending.extend(exits.map(|next| (next, empty.clone())));
                }
            }
        }
        region
    }

    /// `empty` is the storage in objects that has no value here. Emptying it
    /// and storing the new value are no reads that somebody else makes.
    fn statement(
        &mut self,
        module: &MirModule,
        func: &MirFunction,
        stmt: &Statement,
        empty: &mut BTreeSet<Place>,
    ) {
        match &stmt.kind {
            StatementKind::Vacated(place) if place.is_in_object() => {
                self.fields.extend(facts::field(module, func, place));
                empty.insert(place.clone());
            }
            StatementKind::Filled(place) => _ = empty.remove(place),
            StatementKind::Assign { dest, value } if empty.contains(dest) => {
                value.for_each_place(|place| self.gather.read(place, stmt.span));
                self.gather.value(value, stmt.span);
                empty.remove(dest);
            }
            _ => self.gather.statement(stmt, !empty.is_empty()),
        }
    }

    fn noise(self, program: &Program<'_>) -> Option<(Noise, Span)> {
        program.search(&self.gather.finish(), &self.made, &self.fields)
    }
}
