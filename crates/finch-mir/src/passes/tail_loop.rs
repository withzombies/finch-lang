//! Turn a function's calls to itself into a loop when nothing follows them.
//!
//! The caller of a tail call only hands the result on, so its frame can hold
//! the next call's arguments instead. This runs on MIR without ownership
//! operations. [`super::arc_elaborate`] then releases the old arguments where
//! the loop overwrites them, as it does for any variable.
//!
//! A pending cleanup, an actor turn, a live child or any other work after the
//! call leaves a statement on its success or cancellation path, so the call
//! stays. Locals live until the function returns, but the loop releases them
//! earlier. A function that holds a value whose release a program can observe
//! keeps its calls too. That includes every closure, which could otherwise
//! point into a frame that the next turn reuses.

use std::collections::BTreeMap;

use finch_abi::symbols;

use crate::ir::{
    AggregateKind, BasicBlock, BlockId, LocalId, LocalKind, MirCallee, MirConst, MirFunction,
    MirModule, MirType, Operand, Place, Projection, Rvalue, ScopeId, Statement, StatementKind,
    Terminator, TerminatorKind,
};

/// Rewrite every direct tail call in `func` and return how many there were.
pub fn run_tail_loops(module: &MirModule, func: &mut MirFunction) -> usize {
    let calls: Vec<_> = (0..func.blocks.len() as u32)
        .map(BlockId::new)
        .filter(|&bb| is_tail_call(func, bb))
        .collect();
    if calls.is_empty() || !can_reuse_frame(module, func) {
        return 0;
    }

    // Ownership elaboration initializes its flags in the entry block, so the
    // loop needs a separate header.
    let header = BlockId::new(func.blocks.len() as u32);
    let first = std::mem::replace(
        &mut func.blocks[BlockId::ENTRY.index()],
        BasicBlock {
            id: BlockId::ENTRY,
            statements: Vec::new(),
            terminator: Some(Terminator {
                kind: TerminatorKind::Goto(header),
                span: func.span,
            }),
        },
    );
    func.blocks.push(BasicBlock {
        id: header,
        ..first
    });
    for &bb in &calls {
        let bb = if bb == BlockId::ENTRY { header } else { bb };
        rewrite(func, bb, header);
    }
    calls.len()
}

fn can_reuse_frame(module: &MirModule, func: &MirFunction) -> bool {
    func.borrowed_params.is_empty()
        && func.actor_guard.is_none()
        && !func.is_exit_action
        && !func
            .locals
            .iter()
            .any(|local| local.ty.release_is_observable(module))
}

fn is_tail_call(func: &MirFunction, bb: BlockId) -> bool {
    let Some(Terminator {
        kind:
            TerminatorKind::Call {
                callee: MirCallee::Direct(callee),
                args,
                dest,
                ok,
                err: None,
                cancel,
                commits_grant: false,
                handoff: None,
            },
        ..
    }) = &func.blocks[bb.index()].terminator
    else {
        return false;
    };
    let result = match dest {
        Some(place) if place.is_local() => Some(place.local),
        Some(_) => return false,
        None => None,
    };
    *callee == func.id
        && args.len() == func.params.len()
        && cancel.is_none_or(|edge| only_cancels(func, edge))
        && Forward::new(func, result).returns(*ok, None)
}

fn only_cancels(func: &MirFunction, bb: BlockId) -> bool {
    let block = &func.blocks[bb.index()];
    block.statements.iter().all(|s| is_storage(&s.kind))
        && matches!(
            block.terminator.as_ref().map(|t| &t.kind),
            Some(TerminatorKind::PropagateCancel)
        )
}

fn is_storage(kind: &StatementKind) -> bool {
    matches!(
        kind,
        StatementKind::StorageLive(_) | StatementKind::StorageDead(_)
    )
}

fn rewrite(func: &mut MirFunction, bb: BlockId, header: BlockId) {
    let Some(Terminator {
        kind: TerminatorKind::Call { args, cancel, .. },
        span,
    }) = func.blocks[bb.index()].terminator.take()
    else {
        return;
    };
    let scope = ScopeId::ROOT;
    let mut values = Vec::with_capacity(args.len());
    // Read every argument before writing any parameter, since `f(b, a)` swaps.
    for (param, arg) in func.params.clone().into_iter().zip(args) {
        let unchanged = arg
            .place()
            .is_some_and(|p| p.is_local() && p.local == param);
        if unchanged {
            continue;
        }
        let ty = func.locals[param.index()].ty.clone();
        let value = func.add_local(ty, LocalKind::Temp, true, None, span, scope);
        let place = Place::local(value);
        func.blocks[bb.index()]
            .statements
            .push(Statement::assign(place, Rvalue::Use(arg), span));
        values.push((param, value));
    }
    for (param, value) in values {
        func.blocks[bb.index()].statements.push(Statement::assign(
            Place::local(param),
            Rvalue::Use(Operand::move_local(value)),
            span,
        ));
    }
    // An endless loop must still observe cancellation and yield.
    let kind = match cancel.filter(|_| func.is_cancellable) {
        None => TerminatorKind::Goto(header),
        Some(cancel) => TerminatorKind::Call {
            callee: MirCallee::runtime(symbols::RT_POLL_CHECK),
            args: vec![Operand::Const(MirConst::NullPtr)],
            dest: None,
            ok: header,
            err: None,
            cancel: Some(cancel),
            commits_grant: false,
            handoff: None,
        },
    };
    func.blocks[bb.index()].terminator = Some(Terminator { kind, span });
}

/// What a local holds, described by the result of the call.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Part {
    /// The result, or an enum value rebuilt from all of its parts.
    Whole,
    Tag,
    Payload {
        tag: u32,
        field: usize,
    },
    Void,
}

/// Follow the success path and check that it returns the result unchanged.
/// `let r = f()?` followed by `return .ok(r)` takes the value apart and puts
/// it together again, once for each case.
struct Forward<'a> {
    func: &'a MirFunction,
    parts: BTreeMap<LocalId, Part>,
    steps: usize,
}

impl<'a> Forward<'a> {
    /// Enough for a few nested blocks around the return.
    const STEPS: usize = 16;

    fn new(func: &'a MirFunction, result: Option<LocalId>) -> Self {
        Self {
            func,
            parts: result.into_iter().map(|id| (id, Part::Whole)).collect(),
            steps: 0,
        }
    }

    fn returns(&mut self, bb: BlockId, tag: Option<u32>) -> bool {
        self.steps += 1;
        if self.steps > Self::STEPS {
            return false;
        }
        let block = &self.func.blocks[bb.index()];
        for statement in &block.statements {
            match &statement.kind {
                StatementKind::Assign { dest, value } if dest.is_local() => {
                    let Some(part) = self.part(value, tag) else {
                        return false;
                    };
                    self.parts.insert(dest.local, part);
                }
                kind if is_storage(kind) => {}
                _ => return false,
            }
        }
        match block.terminator.as_ref().map(|t| &t.kind) {
            Some(TerminatorKind::Goto(next)) => self.returns(*next, tag),
            Some(TerminatorKind::Return) => {
                self.func.return_ty == MirType::Void
                    || self.parts.get(&LocalId::RETURN_PLACE) == Some(&Part::Whole)
            }
            Some(TerminatorKind::SwitchInt {
                discr,
                targets,
                otherwise,
            }) if self.operand(discr) == Some(Part::Tag) => {
                let before = self.parts.clone();
                let mut arm = |next, tag| {
                    self.parts.clone_from(&before);
                    self.returns(next, tag)
                };
                targets
                    .iter()
                    .all(|(value, next)| arm(*next, u32::try_from(*value).ok()))
                    && (self.is_unreachable(*otherwise) || {
                        self.parts = before;
                        self.returns(*otherwise, None)
                    })
            }
            _ => false,
        }
    }

    fn is_unreachable(&self, bb: BlockId) -> bool {
        let block = &self.func.blocks[bb.index()];
        block.statements.is_empty()
            && matches!(
                block.terminator.as_ref().map(|t| &t.kind),
                Some(TerminatorKind::Unreachable)
            )
    }

    fn operand(&self, operand: &Operand) -> Option<Part> {
        match operand {
            Operand::Const(MirConst::Void) => Some(Part::Void),
            Operand::Const(_) => None,
            Operand::Copy(place) | Operand::Move(place) => {
                let part = *self.parts.get(&place.local)?;
                match (part, place.projections.as_slice()) {
                    (part, []) => Some(part),
                    (Part::Whole, &[Projection::VariantPayload { tag, field }]) => {
                        Some(Part::Payload { tag, field })
                    }
                    _ => None,
                }
            }
        }
    }

    fn part(&self, value: &Rvalue, known: Option<u32>) -> Option<Part> {
        match value {
            Rvalue::Use(operand) => self.operand(operand),
            Rvalue::Discriminant(place) => (place.is_local()
                && self.parts.get(&place.local) == Some(&Part::Whole))
            .then_some(Part::Tag),
            Rvalue::Aggregate {
                kind: AggregateKind::Enum { enum_id, tag },
                operands,
            } => {
                // The rebuilt value must have the result's exact type.
                if self.func.return_ty != MirType::Enum(*enum_id) {
                    return None;
                }
                let payload = operands.iter().enumerate().all(|(field, operand)| {
                    let part = self.operand(operand);
                    part == Some(Part::Payload { tag: *tag, field })
                        || (part == Some(Part::Void) && known == Some(*tag))
                });
                let proven = !operands.is_empty() || known == Some(*tag);
                (payload && proven).then_some(Part::Whole)
            }
            _ => None,
        }
    }
}
