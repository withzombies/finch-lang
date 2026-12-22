//! Raw mutex and atomic storage has one owner for its whole lifetime.

use crate::ir::{
    LocalId, LocalKind, MirFunction, MirModule, Operand, Rvalue, StatementKind, TerminatorKind,
};

use super::{Reporter, VerifyError, VerifyErrorKind};

/// Raw storage may have compiler-generated lifetime pins while a helper
/// parks. None of those pins is a source-level owner. Check before ARC can
/// fold a last-use copy into a move, then again on the executable MIR.
pub(crate) fn check_storage_borrows(module: &MirModule, func: &MirFunction) -> Vec<VerifyError> {
    let mut report = Reporter::new(&func.symbol, func.span);
    let params = &func.borrowed_params;
    if params.is_empty() {
        return report.errors;
    }
    let reject = |report: &mut Reporter<'_>, local: LocalId, detail: &str| {
        report.error(
            VerifyErrorKind::InvalidStorageBorrow { local },
            format!("invalid storage borrow of {local}: {detail}"),
        );
    };
    for &id in params {
        if !func.params.contains(&id)
            || !func.local_decl(id).is_some_and(|d| d.ty.is_storage(module))
        {
            reject(&mut report, id, "expected a mutex or atomic parameter");
        }
    }
    // Projected fields reached through a borrow (e.g. the protected
    // Int) are ordinary values. Only follow the raw storage itself.
    let aliases = func.with_copies(params.iter().copied());
    let borrowed = |op: &Operand| op.place()?.whole().filter(|id| aliases.contains(id));
    let moves_param = |op: &Operand| op.moved().filter(|id| params.contains(id));
    for block in &func.blocks {
        for (index, stmt) in block.statements.iter().enumerate() {
            report.at(block.id, Some(index), stmt.span);
            match &stmt.kind {
                StatementKind::Assign { dest, value } => {
                    if let Some(id) = dest.whole().filter(|id| params.contains(id)) {
                        reject(&mut report, id, "replacing a borrowed parameter");
                    }
                    let escapes = match value {
                        Rvalue::AllocClass { .. }
                        | Rvalue::Aggregate { .. }
                        | Rvalue::BoxExistential { .. } => true,
                        Rvalue::Use(_) => dest.whole().is_none_or(|id| {
                            id == LocalId::RETURN_PLACE
                                || func
                                    .local_decl(id)
                                    .is_some_and(|d| d.kind == LocalKind::User)
                        }),
                        _ => false,
                    };
                    value.for_each_operand(|op| {
                        if let Some(id) = moves_param(op) {
                            reject(&mut report, id, "moving the caller's storage");
                        } else if escapes && let Some(id) = borrowed(op) {
                            reject(&mut report, id, "returning or storing a borrowed handle");
                        }
                    });
                }
                StatementKind::RcDec { place, .. } => {
                    if let Some(id) = place.whole().filter(|id| params.contains(id)) {
                        reject(&mut report, id, "releasing the caller's claim");
                    }
                }
                StatementKind::StorageDead(id) if params.contains(id) => {
                    reject(&mut report, *id, "ending the caller's storage lifetime");
                }
                _ => {}
            }
        }
        if let Some(term) = &block.terminator
            && let TerminatorKind::Call { args, .. } = &term.kind
        {
            report.at(block.id, None, term.span);
            for id in args.iter().filter_map(moves_param) {
                reject(&mut report, id, "transferring the caller's storage");
            }
        }
    }
    report.errors
}
