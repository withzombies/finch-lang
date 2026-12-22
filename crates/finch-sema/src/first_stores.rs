//! The first assignment to a `var` declared without a value. A variable
//! that a closure shares lives in a heap cell. An initial value creates the
//! cell at the declaration. Otherwise the first assignment has to.

use std::collections::{BTreeMap, HashMap};

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span};

use crate::hir::{CaptureMode, HirExpr, HirExprKind, HirFunction, HirLocal, HirModule};
use crate::ids::{LocalId, ModuleId};
use crate::visit::{mutable, visit_block};

/// An assignment that can run while its variable has no value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FirstStore {
    pub span: Span,
    /// The variable has no value on every path that reaches the assignment.
    pub certain: bool,
}

/// First assignments found while following each path through a function.
#[derive(Debug, Default)]
pub(crate) struct FirstStores(HashMap<LocalId, Vec<FirstStore>>);

impl FirstStores {
    /// Record one visit. A loop visits an assignment again with the state
    /// left by its previous turn, so a later visit can withdraw certainty.
    pub fn record(&mut self, id: LocalId, span: Span, empty: bool, unknown: bool) {
        let stores = self.0.entry(id).or_default();
        if let Some(store) = stores.iter_mut().find(|store| store.span == span) {
            store.certain &= empty;
        } else if empty || unknown {
            stores.push(FirstStore {
                span,
                certain: empty,
            });
        }
    }

    /// A closure keeps its own copy of the variables declared inside it.
    pub fn apply(&self, func: &mut HirFunction) {
        let mark = |locals: &mut [HirLocal]| {
            for local in locals {
                if let Some(stores) = self.0.get(&local.id) {
                    local.first_stores.clone_from(stores);
                }
            }
        };
        mark(&mut func.locals);
        if let Some(body) = &mut func.body {
            mutable::visit_block(body, &mut |expr: &mut HirExpr| {
                if let HirExprKind::Closure { locals, .. } = &mut expr.kind {
                    mark(locals);
                }
                true
            });
        }
    }
}

/// Reject a shared variable when an assignment might be either its first or
/// a later one. Creating a cell there could separate an earlier closure from
/// the variable. This runs after ownership analysis, because a closure that
/// takes the variable over needs no cell.
pub(crate) fn check(modules: &BTreeMap<ModuleId, HirModule>, bag: &mut DiagnosticBag) {
    for func in modules.values().flat_map(HirModule::callables) {
        let Some(body) = &func.body else { continue };
        let mut unclear: HashMap<_, _> = func
            .locals
            .iter()
            .filter_map(|local| {
                let store = local.first_stores.iter().find(|store| !store.certain)?;
                Some((local.id, (local, store.span)))
            })
            .collect();
        if unclear.is_empty() {
            continue;
        }
        visit_block(body, &mut |expr: &HirExpr| {
            if let HirExprKind::Closure { captures, .. } = &expr.kind {
                for capture in captures {
                    if capture.mode == CaptureMode::SharedMutableBox
                        && capture.transfer_aliases.is_none()
                        && let Some((local, store)) = unclear.remove(&capture.local)
                    {
                        report(local, store, capture.span, bag);
                    }
                }
            }
            true
        });
    }
}

fn report(local: &HirLocal, store: Span, capture: Span, bag: &mut DiagnosticBag) {
    let name = &local.name;
    bag.emit(
        Diagnostic::error(format!(
            "`{name}` needs an initial value because a closure shares it"
        ))
        .with_code("E0381")
        .with_primary_label(
            store,
            format!("`{name}` may or may not have a value before this assignment"),
        )
        .with_secondary_label(capture, "shared with this closure")
        .with_help(format!("give `{name}` a value where it is declared")),
    );
}
