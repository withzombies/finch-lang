//! What is known at one point of a function, and where it came from.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::ir::{BlockId, LocalId, MirFunction, Operand, Place};

use super::{SlotState, grants, join_slots};

/// The flags that describe each slot. One result slot can have both a join
/// flag and an ARC drop flag.
pub(super) type Flags = BTreeMap<LocalId, Vec<LocalId>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ArmState {
    Unarmed,
    Armed,
    MaybeArmed,
}

impl ArmState {
    pub(super) const fn join(self, other: Self) -> Self {
        match (self, other) {
            (Self::Unarmed, Self::Unarmed) => Self::Unarmed,
            (Self::Armed, Self::Armed) => Self::Armed,
            _ => Self::MaybeArmed,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FlushState {
    /// `FlushSuspects` ran on every incoming path with no subsequent suspect-producing effect.
    Clean,
    /// At least one incoming path has not executed `FlushSuspects`.
    NotFlushed,
    /// `FlushSuspects` ran, then a candidate-producing `RcDec` / `PollCheck` intervened.
    DirtyAfterFlush,
}

impl FlushState {
    /// Monotone join: `Clean < NotFlushed < DirtyAfterFlush`.
    pub(super) const fn join(self, other: Self) -> Self {
        match (self, other) {
            (Self::Clean, Self::Clean) => Self::Clean,
            (Self::DirtyAfterFlush, _) | (_, Self::DirtyAfterFlush) => Self::DirtyAfterFlush,
            _ => Self::NotFlushed,
        }
    }
}

/// Abstract state at a CFG point.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct BlockState {
    pub(super) slots: Vec<SlotState>,
    /// A true flag proves initialization. Only a drop flag also proves
    /// that its tracked slot is empty on the false edge.
    pub(super) synced_flags: BTreeSet<LocalId>,
    /// `DropFlag`s cleared to `false` immediately before a block terminator (`Call`)
    /// that moves the tracked local on entry (resynchronized by `apply_operand_move`).
    pub(super) pre_cleared_flags: BTreeSet<LocalId>,
    pub(super) armed_actions: Vec<ArmState>,
    pub(super) active_scopes: BTreeSet<LocalId>,
    pub(super) pending_grants: grants::Pending,
    pub(super) flush_state: FlushState,
    pub(super) cancel_masked: bool,
    pub(super) key_callback: bool,
    /// Maps a temporary local holding a displaced old claim back to the place it came from,
    /// until that place is overwritten.
    pub(super) displaced_from: BTreeMap<LocalId, BTreeSet<Place>>,
}

impl BlockState {
    /// A write to either side of a flag/slot pair invalidates its old proof.
    /// Constant flag assignments can immediately establish a new one.
    pub(super) fn overwrite(&mut self, local: LocalId, value: SlotState, flags: &Flags) {
        self.pending_grants.overwrite(local);
        self.slots[local.index()] = value;
        if !self.synced_flags.is_empty() || !self.pre_cleared_flags.is_empty() {
            self.synced_flags.remove(&local);
            self.pre_cleared_flags.remove(&local);
            if let Some(flags) = flags.get(&local) {
                for flag in flags {
                    self.synced_flags.remove(flag);
                    self.pre_cleared_flags.remove(flag);
                }
            }
        }
    }

    /// Take the value out of a local. Its flags stay in step only if they
    /// were cleared just before.
    pub(super) fn move_out(&mut self, func: &MirFunction, op: &Operand, flags: &Flags) {
        let Some(local) = op.moved() else { return };
        if func.local_decl(local).is_none_or(|d| d.ty.is_void()) {
            return;
        }
        self.slots[local.index()] = SlotState::Moved;
        for &flag in flags.get(&local).into_iter().flatten() {
            if self.pre_cleared_flags.remove(&flag) {
                self.synced_flags.insert(flag);
            } else {
                self.synced_flags.remove(&flag);
            }
        }
    }

    /// A write ends the wait of every old claim that came from this place.
    pub(super) fn finish_write(&mut self, dest: &Place) {
        self.displaced_from.retain(|_, places| {
            places.retain(|place| !dest.is_prefix_of(place));
            !places.is_empty()
        });
    }

    /// An effect that can add suspects undoes the last flush.
    pub(super) fn dirty_flush(&mut self) {
        if self.flush_state == FlushState::Clean {
            self.flush_state = FlushState::DirtyAfterFlush;
        }
    }

    pub(super) fn entry(func: &MirFunction) -> Self {
        let mut slots = vec![SlotState::Uninit; func.locals.len()];
        for &param in &func.params {
            slots[param.index()] = SlotState::Init;
        }
        Self {
            slots,
            synced_flags: BTreeSet::new(),
            pre_cleared_flags: BTreeSet::new(),
            armed_actions: vec![ArmState::Unarmed; func.exit_actions.len()],
            active_scopes: BTreeSet::new(),
            pending_grants: grants::Pending::default(),
            flush_state: FlushState::NotFlushed,
            cancel_masked: func.is_exit_action,
            key_callback: false,
            displaced_from: BTreeMap::new(),
        }
    }

    /// Joins `incoming` into `self`. Returns `true` if `self` changed.
    pub(super) fn join_from(&mut self, incoming: &Self) -> bool {
        let mut changed = join_slots(&mut self.slots, &incoming.slots);

        if !self.pre_cleared_flags.is_empty() {
            self.pre_cleared_flags.clear();
            changed = true;
        }
        let synced_before = self.synced_flags.len();
        self.synced_flags
            .retain(|id| incoming.synced_flags.contains(id));
        changed |= self.synced_flags.len() != synced_before;

        for (arm, &inc) in self.armed_actions.iter_mut().zip(&incoming.armed_actions) {
            let next = arm.join(inc);
            if next != *arm {
                *arm = next;
                changed = true;
            }
        }

        for &sc in &incoming.active_scopes {
            if self.active_scopes.insert(sc) {
                changed = true;
            }
        }

        changed |= self.pending_grants.join_from(&incoming.pending_grants);

        let next_flush = self.flush_state.join(incoming.flush_state);
        if next_flush != self.flush_state {
            self.flush_state = next_flush;
            changed = true;
        }

        if incoming.cancel_masked && !self.cancel_masked {
            self.cancel_masked = true;
            changed = true;
        }
        if incoming.key_callback && !self.key_callback {
            self.key_callback = true;
            changed = true;
        }

        for (tmp, places) in &incoming.displaced_from {
            let entry = self.displaced_from.entry(*tmp).or_default();
            for p in places {
                if entry.insert(p.clone()) {
                    changed = true;
                }
            }
        }

        changed
    }
}

/// Each pending block reads the latest merged input when popped. A second
/// change while it is queued needs no additional visit.
pub(super) struct Dataflow {
    pub(super) entries: Vec<Option<BlockState>>,
    pub(super) queued: Vec<bool>,
    pub(super) worklist: VecDeque<BlockId>,
}

impl Dataflow {
    pub(super) fn new(func: &MirFunction) -> Self {
        let mut entries = vec![None; func.blocks.len()];
        let mut queued = vec![false; func.blocks.len()];
        entries[BlockId::ENTRY.index()] = Some(BlockState::entry(func));
        queued[BlockId::ENTRY.index()] = true;
        Self {
            entries,
            queued,
            worklist: VecDeque::from([BlockId::ENTRY]),
        }
    }

    pub(super) fn propagate(&mut self, target: BlockId, state: &BlockState) {
        let idx = target.index();
        let changed = match &mut self.entries[idx] {
            Some(entry) => entry.join_from(state),
            slot @ None => {
                *slot = Some(state.clone());
                true
            }
        };
        if changed && !self.queued[idx] {
            self.queued[idx] = true;
            self.worklist.push_back(target);
        }
    }
}
