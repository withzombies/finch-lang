//! Keep transfer sites on typed bodies. A caller only needs to know that
//! it must move an argument. Which local claims must end is private to the
//! function containing that move, including its generated child functions.

use std::collections::{BTreeSet, HashMap};

use finch_diagnostics::Span;

use crate::hir::{HirExpr, HirExprKind, HirFunction, HirLocal};
use crate::ids::{ClosureId, LocalId};
use crate::visit::mutable::visit_block;

#[derive(Default)]
pub(super) struct Retirements {
    pub rebindings: HashMap<LocalId, Vec<Span>>,
    pub moves: HashMap<(Span, LocalId), BTreeSet<LocalId>>,
    pub captures: HashMap<(ClosureId, LocalId), BTreeSet<LocalId>>,
}

impl Retirements {
    pub fn is_empty(&self) -> bool {
        self.moves.is_empty() && self.captures.is_empty()
    }

    /// Return whether a capture moved indirectly through a second name.
    pub fn apply(&self, func: &mut HirFunction) -> bool {
        let Some(body) = &mut func.body else {
            return false;
        };
        let mut cells: BTreeSet<_> = self
            .moves
            .keys()
            .map(|(_, id)| *id)
            .chain(self.captures.keys().map(|(_, id)| *id))
            .collect();
        cells.extend(
            self.moves
                .values()
                .chain(self.captures.values())
                .flatten()
                .copied(),
        );
        let mark_cells = |locals: &mut [HirLocal]| {
            for local in locals {
                if local.is_var && cells.contains(&local.id) {
                    local.cell_rebindings =
                        Some(self.rebindings.get(&local.id).cloned().unwrap_or_default());
                }
            }
        };
        mark_cells(&mut func.locals);
        let mut indirect = false;
        visit_block(body, &mut |expr: &mut HirExpr| {
            match &mut expr.kind {
                HirExprKind::Move {
                    local,
                    marker,
                    aliases,
                } => {
                    if let Some(locals) = self.moves.get(&(*marker, *local)) {
                        aliases.extend(locals);
                    }
                }
                HirExprKind::Closure {
                    id,
                    captures,
                    locals,
                    ..
                } => {
                    mark_cells(locals);
                    for capture in captures {
                        if let Some(locals) = self.captures.get(&(*id, capture.local)) {
                            indirect |= !capture.is_consumed;
                            capture.transfer_aliases = Some(locals.iter().copied().collect());
                        }
                    }
                }
                _ => {}
            }
            true
        });
        indirect
    }
}
