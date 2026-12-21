//! Keep the acquisition site for diagnostics and the value its cleanup must adopt.
//! Lowering gives each scoped result its own local, including a Void result.
//! An actor turn instead borrows the receiver and has a distinguished guard.

use finch_abi::symbols;

use crate::ir::{BlockId, ExitActionId, LocalId, MirCallee, Operand, Place};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Target {
    Scoped(Option<LocalId>),
    Actor(LocalId),
    /// No cleanup can adopt a value that has already been overwritten.
    Lost,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Pending {
    sites: Vec<(BlockId, Target)>,
    // Unlike a scoped result, the receiver is initialized even on denial.
    // The guard may only release a turn granted on every incoming path.
    has_turn: bool,
}

impl Pending {
    /// Only the success edge commits. Multiple grants can coexist as long as
    /// every one is adopted before the next cancellation or suspension point.
    pub(crate) fn commit(
        &mut self,
        block: BlockId,
        runtime: Option<&str>,
        args: &[Operand],
        dest: Option<&Place>,
    ) {
        let target = if runtime == Some(symbols::RT_ACTOR_ENTER) {
            self.has_turn = true;
            match args.first().and_then(Operand::place) {
                Some(p) if p.is_local() => Target::Actor(p.local),
                _ => Target::Lost,
            }
        } else {
            match dest {
                None => Target::Scoped(None),
                Some(p) if p.is_local() => Target::Scoped(Some(p.local)),
                Some(_) => Target::Lost,
            }
        };
        // A second acquisition of the same target needs its own cleanup.
        // One arm cannot discharge both, even for a discarded Void result.
        for (_, prior) in &mut self.sites {
            if *prior == target {
                *prior = Target::Lost;
            }
        }
        self.sites.push((block, target));
    }

    pub(crate) fn overwrite(&mut self, local: LocalId) {
        for (_, target) in &mut self.sites {
            if matches!(*target, Target::Actor(id) | Target::Scoped(Some(id)) if id == local) {
                *target = Target::Lost;
            }
        }
    }

    /// Returns false if this arm would release a turn that may have been denied.
    pub(crate) fn arm(
        &mut self,
        action: ExitActionId,
        resource: Option<LocalId>,
        actor_guard: Option<ExitActionId>,
    ) -> bool {
        let (adopted, allowed) = if actor_guard == Some(action) {
            let Some(receiver) = resource else {
                return false;
            };
            (Target::Actor(receiver), std::mem::take(&mut self.has_turn))
        } else {
            (Target::Scoped(resource), true)
        };
        self.sites.retain(|&(_, target)| target != adopted);
        allowed
    }

    /// Keep every possible obligation. Different paths may return into the
    /// same slot and share an arm. Unrelated slots still need separate arms.
    pub(crate) fn join_from(&mut self, incoming: &Self) -> bool {
        let before = self.sites.len();
        for grant in &incoming.sites {
            if !self.sites.contains(grant) {
                self.sites.push(*grant);
            }
        }
        let lost_turn = self.has_turn && !incoming.has_turn;
        self.has_turn &= incoming.has_turn;
        lost_turn || self.sites.len() != before
    }

    pub(crate) fn first(&self) -> Option<BlockId> {
        self.sites.iter().map(|&(block, _)| block).min()
    }

    pub(crate) fn before_call(
        &self,
        callee: &MirCallee,
        cancel: Option<BlockId>,
    ) -> Option<BlockId> {
        let block = self.first()?;
        (cancel.is_some() || callee.may_block_or_suspend()).then_some(block)
    }
}
