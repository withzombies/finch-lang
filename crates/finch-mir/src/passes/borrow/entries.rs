//! Second entries for methods that are called through a trait table.

use std::collections::{BTreeMap, BTreeSet};

use super::BorrowStats;
use crate::ir::{
    BlockId, FuncId, LocalDecl, LocalId, MirCallee, MirFunction, MirModule, Operand, TerminatorKind,
};

/// Is a parameter lent to a function that is called through a trait table or
/// a closure? Only the receiver and the environment are.
pub(super) fn lends_unnamed(module: &MirModule, index: usize) -> bool {
    module.lends_receivers && index == 0
}

/// Give each method in a trait table that decided something else about its
/// parameters a small second one that adapts. The code of a closure needs none.
/// Nothing calls it by name, so it owns its arguments, and it only reads fields
/// of its environment.
pub(super) fn add_entries(
    module: &mut MirModule,
    functions: &mut Vec<MirFunction>,
    stats: &mut BorrowStats,
) {
    let tables = module.witness_tables.iter();
    let methods: BTreeSet<FuncId> = tables.flat_map(|table| &table.methods).copied().collect();
    let mut entries = BTreeMap::new();
    for method in methods {
        let Some(func) = functions.get(method.index()) else {
            continue;
        };
        let mut lent = Vec::with_capacity(func.params.len());
        let mut differs = false;
        for (index, &param) in func.params.iter().enumerate() {
            let counted = func.is_borrowed(param)
                || func.owns_claim(module, param) && !func.borrowed_params.contains(&param);
            let wanted = counted && lends_unnamed(module, index);
            differs |= wanted != func.is_borrowed(param);
            lent.push(wanted);
        }
        if differs {
            let id = FuncId::new(functions.len() as u32);
            let mut entry = adapting_entry(func, id);
            for (&param, lent) in entry.params.iter().zip(lent) {
                entry.locals[param.index()].is_borrowed = lent;
            }
            functions.push(entry);
            entries.insert(method, id);
        }
    }
    stats.entries += entries.len();
    let methods = module.witness_tables.iter_mut();
    for method in methods.flat_map(|table| &mut table.methods) {
        if let Some(&entry) = entries.get(method) {
            *method = entry;
        }
    }
}

/// `fn(a, b) { return method(a, b) }`
fn adapting_entry(method: &MirFunction, id: FuncId) -> MirFunction {
    let span = method.span;
    let decl = |&param: &LocalId| {
        let LocalDecl { name, ty, span, .. } = &method.locals[param.index()];
        (name.clone(), ty.clone(), *span)
    };
    let params = method.params.iter().map(decl).collect();
    let symbol = format!("{}$entry", method.symbol);
    let mut entry = MirFunction::new(id, symbol, params, method.return_ty.clone(), span);
    entry.error_ty.clone_from(&method.error_ty);
    entry.is_cancellable = method.is_cancellable;
    entry.is_exit_action = method.is_exit_action;
    let mut leave = |kind| {
        let block = entry.add_block();
        entry.terminate(block, kind, span);
        block
    };
    let ok = leave(TerminatorKind::Return);
    let err = method
        .error_ty
        .is_some()
        .then(|| leave(TerminatorKind::PropagateError { error: None }));
    let cancel = method
        .is_cancellable
        .then(|| leave(TerminatorKind::PropagateCancel));
    let call = TerminatorKind::Call {
        callee: MirCallee::Direct(method.id),
        args: entry
            .params
            .iter()
            .copied()
            .map(Operand::copy_local)
            .collect(),
        dest: (!method.return_ty.is_void()).then(|| LocalId::RETURN_PLACE.into()),
        ok,
        err,
        cancel,
        commits_grant: false,
        handoff: None,
    };
    entry.terminate(BlockId::ENTRY, call, span);
    entry
}
