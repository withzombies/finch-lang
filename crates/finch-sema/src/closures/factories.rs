//! Sharing proofs for functions that return closures. A proof is valid for
//! every caller. An unrestricted callback parameter therefore stays unknown.
//! Collect only values that actually reach a return, then propagate those
//! facts along resolved forwarding calls, independent of declaration order.

use std::collections::{BTreeMap, HashMap, VecDeque};

use super::ValueShareProof;
use crate::assoc::WhereEnv;
use crate::collect::SemaContext;
use crate::graph::Dependencies;
use crate::hir::{
    CallTarget, HirAssignTarget, HirBlock, HirClosureCapture, HirExpr, HirExprKind, HirFunction,
    HirModule, HirPatternKind, HirStmt, HirStmtKind,
};
use crate::ids::{DefId, LocalId, ModuleId};
use crate::traits::is_ty_send;
use crate::ty::Ty;
use crate::visit::{Visitor, visit_block};

#[derive(Clone)]
enum Origin {
    Known(ValueShareProof),
    Forward(DefId),
}

struct Origins<'a> {
    ctx: &'a SemaContext,
    function: &'a HirFunction,
    env: &'a WhereEnv,
    aliases: HashMap<LocalId, Origin>,
}

impl<'a> Origins<'a> {
    fn new(ctx: &'a SemaContext, function: &'a HirFunction, env: &'a WhereEnv) -> Self {
        Self {
            ctx,
            function,
            env,
            aliases: HashMap::new(),
        }
    }

    fn remember_alias(&mut self, stmt: &HirStmt) {
        if let HirStmtKind::Let {
            pattern,
            init: Some(expr),
        } = &stmt.kind
            && matches!(expr.ty, Ty::Fn { .. })
            && let HirPatternKind::Binding(id) = pattern.kind
        {
            self.aliases.insert(id, self.origin(expr));
        }
    }

    fn capture(&self, cap: &HirClosureCapture) -> ValueShareProof {
        let Some(local) = self.function.locals.get(cap.local.index()) else {
            return ValueShareProof::Unknown;
        };
        if cap.is_consumed {
            ValueShareProof::consumed_capture(cap)
        } else if cap.is_mutated || local.is_var {
            ValueShareProof::mutable_capture(cap)
        } else if is_ty_send(self.ctx, &cap.ty, self.env) {
            ValueShareProof::ProvenShareable
        } else if matches!(cap.ty, Ty::Fn { .. }) {
            ValueShareProof::Unknown
        } else {
            ValueShareProof::task_local_capture(self.ctx, cap)
        }
    }

    fn origin(&self, expr: &HirExpr) -> Origin {
        if expr.ty.function_is_send() == Some(true) {
            return Origin::Known(ValueShareProof::ProvenShareable);
        }
        match &expr.kind {
            // Only a sendable closure loses its promise here.
            HirExprKind::ConvertFunction(_) => Origin::Known(ValueShareProof::ProvenShareable),
            HirExprKind::Closure { captures, .. } => Origin::Known(
                captures
                    .iter()
                    .fold(ValueShareProof::ProvenShareable, |proof, cap| {
                        proof.join(&self.capture(cap))
                    }),
            ),
            HirExprKind::Local(id) => self
                .aliases
                .get(id)
                .cloned()
                .unwrap_or(Origin::Known(ValueShareProof::Unknown)),
            HirExprKind::FuncRef { receiver: None, .. } => {
                Origin::Known(ValueShareProof::ProvenShareable)
            }
            HirExprKind::Call {
                target: CallTarget::Direct { def_id, .. },
                ..
            }
            | HirExprKind::ComputedPropAccess {
                prop_def: def_id, ..
            } => Origin::Forward(*def_id),
            _ => Origin::Known(ValueShareProof::Unknown),
        }
    }
}

struct Returns<'a> {
    origins: Origins<'a>,
    values: Vec<Origin>,
}

impl Visitor<'_> for Returns<'_> {
    fn statement(&mut self, statement: &HirStmt) {
        self.origins.remember_alias(statement);
        if let HirStmtKind::Return(Some(expr)) = &statement.kind {
            self.values.push(self.origins.origin(expr));
        }
    }

    fn expression(&mut self, expr: &HirExpr) -> bool {
        // Returns in a nested closure belong to that closure.
        !matches!(expr.kind, HirExprKind::Closure { .. })
    }
}

pub(super) fn infer(
    ctx: &SemaContext,
    modules: &BTreeMap<ModuleId, HirModule>,
) -> BTreeMap<DefId, ValueShareProof> {
    let mut proofs = BTreeMap::new();
    let mut calls = BTreeMap::new();
    for function in modules.values().flat_map(HirModule::callables) {
        if !matches!(function.ret_ty, Ty::Fn { .. }) {
            continue;
        }
        let Some(body) = &function.body else { continue };
        let env = WhereEnv::for_function(ctx, function);
        let mut returns = Returns {
            origins: Origins::new(ctx, function, &env),
            values: Vec::new(),
        };
        visit_block(body, &mut returns);
        if let Some(tail) = &body.tail_expr {
            returns.values.push(returns.origins.origin(tail));
        }
        let mut proof = if returns.values.is_empty() {
            ValueShareProof::Unknown
        } else {
            ValueShareProof::ProvenShareable
        };
        let mut callees = Vec::new();
        for value in returns.values {
            match value {
                Origin::Known(p) => proof = proof.join(&p),
                Origin::Forward(def) => callees.push(def),
            }
        }
        proofs.insert(function.def_id, proof);
        calls.insert(function.def_id, callees);
    }

    // An external or recursive factory has no unconditional proof. A single
    // unknown or unsafe return prevents every forwarding wrapper from sharing.
    let graph = Dependencies::build(calls.keys().copied(), |def| {
        calls.get(&def).into_iter().flatten().copied()
    });
    for &callee in calls.values().flatten() {
        proofs.entry(callee).or_insert(ValueShareProof::Unknown);
    }
    for &id in graph.cycles.iter().flatten() {
        proofs.insert(id, ValueShareProof::Unknown);
    }
    // Seed each non-shareable source once, even with many callers.
    let mut pending: VecDeque<_> = proofs
        .iter()
        .filter_map(|(&id, proof)| (*proof != ValueShareProof::ProvenShareable).then_some(id))
        .collect();
    while let Some(id) = pending.pop_front() {
        let Some(cause) = proofs.get(&id).cloned() else {
            continue;
        };
        for &user in graph.users(id) {
            if let Some(old) = proofs.get_mut(&user) {
                let next = old.join(&cause);
                if next != *old {
                    *old = next;
                    pending.push_back(user);
                }
            }
        }
    }
    proofs
}

/// A write in a loop can reach an earlier read on the next iteration. A
/// write in a stored closure can run later, repeatedly, or never. Collect
/// possible values *before* checking uses. No write erases a prior origin.
pub(super) fn possible_writes(
    ctx: &SemaContext,
    function: &HirFunction,
    env: &WhereEnv,
    body: &HirBlock,
    factories: &BTreeMap<DefId, ValueShareProof>,
) -> HashMap<LocalId, ValueShareProof> {
    let mut writes = Writes {
        origins: Origins::new(ctx, function, env),
        factories,
        values: HashMap::new(),
    };
    // An incoming callback is safe for a write only when this function's
    // contract makes callers prove that environment at every call site.
    // This fact is local to the body, never an unconditional factory proof.
    if let Some(summaries) = ctx.callback_summaries.get(&function.def_id) {
        for (param, summary) in function.params.iter().zip(summaries) {
            if matches!(param.ty, Ty::Fn { .. }) && summary.requires_shared_value() {
                writes.origins.aliases.insert(
                    param.local_id,
                    Origin::Known(ValueShareProof::ProvenShareable),
                );
            }
        }
    }
    visit_block(body, &mut writes);
    writes.values
}

struct Writes<'a> {
    origins: Origins<'a>,
    factories: &'a BTreeMap<DefId, ValueShareProof>,
    values: HashMap<LocalId, ValueShareProof>,
}

impl Visitor<'_> for Writes<'_> {
    fn statement(&mut self, statement: &HirStmt) {
        self.origins.remember_alias(statement);
        if let HirStmtKind::Assign { target, value, .. } = &statement.kind {
            self.record(target, value);
        }
    }
}

impl Writes<'_> {
    fn record(&mut self, target: &HirAssignTarget, value: &HirExpr) {
        let local = match target {
            HirAssignTarget::Local(local) => Some(*local),
            HirAssignTarget::Field { receiver, .. } | HirAssignTarget::Index { receiver, .. } => {
                super::assigned_local(receiver)
            }
            HirAssignTarget::Tuple(items) => {
                for item in items {
                    self.record(item, value);
                }
                return;
            }
            HirAssignTarget::Wildcard => None,
        };
        let Some(id) = local else { return };
        // A Send type already covers all possible values, including writes.
        if is_ty_send(self.origins.ctx, &value.ty, self.origins.env) {
            return;
        }
        let proof = match self.origins.origin(value) {
            Origin::Known(proof) => proof,
            Origin::Forward(def) => self
                .factories
                .get(&def)
                .cloned()
                .unwrap_or(ValueShareProof::Unknown),
        };
        self.values
            .entry(id)
            .and_modify(|previous| *previous = previous.join(&proof))
            .or_insert(proof);
    }
}
