//! Finds each `onExit` action, also where a helper forwards `scoped`.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span, codes};

use super::drop_hook::{verify_drop_hook, verify_operator};
use super::effects::Effects;
use super::emit_exit_violation_diag;
use crate::collect::SemaContext;
use crate::hir::{
    CallTarget, HirAssignTarget, HirExpr, HirExprKind, HirFunction, HirModule, HirPatternKind,
    HirStmt, HirStmtKind,
};
use crate::ids::{DefId, LocalId, ModuleId, WellKnown};
use crate::visit;

/// A higher-order helper receives a reference to the prelude's `scoped`.
/// Track the formal parameter by identity, even across another helper.
struct ForwardedScope {
    function: DefId,
    parameter: usize,
    exit_slot: usize,
    origin: Span,
}

pub(super) fn verify_exit_sites(
    ctx: &SemaContext,
    modules: &BTreeMap<ModuleId, HirModule>,
    bag: &mut DiagnosticBag,
) {
    let mut pending = VecDeque::new();
    for function in modules.values().flat_map(HirModule::callables) {
        ExitSites::check(ctx, function, None, &mut pending, bag);
        if ctx.implements(function, WellKnown::DropMethod) {
            verify_drop_hook(ctx, function, bag);
        }
        verify_operator(ctx, function, bag);
    }
    if pending.is_empty() {
        return;
    }
    let functions: HashMap<_, _> = modules
        .values()
        .flat_map(HirModule::callables)
        .map(|f| (f.def_id, f))
        .collect();
    let mut checked = HashSet::new();
    while let Some(ForwardedScope {
        function,
        parameter,
        exit_slot,
        origin,
    }) = pending.pop_front()
    {
        if !checked.insert((function, parameter, exit_slot)) {
            continue;
        }
        if let Some(&helper) = functions.get(&function)
            && helper.body.is_some()
            && let Some(formal) = helper.params.get(parameter)
        {
            ExitSites::check(
                ctx,
                helper,
                Some((formal.local_id, exit_slot)),
                &mut pending,
                bag,
            );
        } else {
            bag.emit(
                Diagnostic::error(format!(
                    "cannot pass prelude `scoped` to `{}` because its body cannot be verified for exit safety",
                    ctx.def_name(function)
                ))
                .with_code(codes::E0430)
                .with_primary_label(origin, "loses `onExit:` obligation"),
            );
        }
    }
}

/// The first walk checks direct uses and aliases of the two prelude functions.
/// A second walk is needed only for a helper receiving one as a parameter.
/// It follows that parameter without rechecking unrelated cleanup sites.
struct ExitSites<'a> {
    function: &'a HirFunction,
    ctx: &'a SemaContext,
    par_locals: HashSet<LocalId>,
    aliases: HashMap<LocalId, usize>,
    direct: bool,
    pending: &'a mut VecDeque<ForwardedScope>,
    bag: &'a mut DiagnosticBag,
}

impl ExitSites<'_> {
    fn check(
        ctx: &SemaContext,
        function: &HirFunction,
        forwarded: Option<(LocalId, usize)>,
        pending: &mut VecDeque<ForwardedScope>,
        bag: &mut DiagnosticBag,
    ) {
        let Some(body) = &function.body else { return };
        let mut sites = ExitSites {
            function,
            ctx,
            pending,
            bag,
            par_locals: function
                .locals
                .iter()
                .filter(|l| l.is_par_let)
                .map(|l| l.id)
                .collect(),
            aliases: forwarded.into_iter().collect(),
            direct: forwarded.is_none(),
        };
        visit::visit_block(body, &mut sites);
    }

    fn alias(&self, value: &HirExpr) -> Option<usize> {
        match &value.kind {
            HirExprKind::FuncRef { def_id, .. } if self.direct => {
                WellKnown::from_def_id(*def_id).and_then(WellKnown::exit_slot)
            }
            HirExprKind::Local(loc) | HirExprKind::Move { local: loc, .. } => {
                self.aliases.get(loc).copied()
            }
            _ => None,
        }
    }

    fn check_callback(&mut self, cb: &HirExpr) {
        let mut effects = Effects::new(self.ctx, self.function, "onExit", Some(&self.par_locals));
        effects.callback(cb);
        let mut callees: Vec<_> = effects.callees.into_iter().collect();
        callees.sort_unstable();
        for callee in callees {
            if let Some(summary) = self.ctx.exit_summaries.get(&callee) {
                effects.sum.merge_from(summary, "onExit");
            }
        }
        if !effects.sum.is_exit_safe() {
            emit_exit_violation_diag("onExit", cb.span, &effects.sum, self.bag);
        }
    }

    fn check_call(&mut self, target: &CallTarget, callee: Option<&HirExpr>, args: &[HirExpr]) {
        if let Some(slot) = callee.and_then(|c| self.alias(c))
            && let Some(callback) = args.get(slot)
        {
            self.check_callback(callback);
        }
        let CallTarget::Direct { def_id, .. } = target else {
            return;
        };
        if self.direct
            && let Some(summaries) = self.ctx.callback_summaries.get(def_id)
        {
            for (param, arg) in summaries.iter().zip(args) {
                if param.forwards_scoped_exit_arg {
                    self.check_callback(arg);
                }
            }
        }
        for (parameter, arg) in args.iter().enumerate() {
            if let Some(exit_slot) = self.alias(arg) {
                self.pending.push_back(ForwardedScope {
                    function: *def_id,
                    parameter,
                    exit_slot,
                    origin: arg.span,
                });
            }
        }
    }
}

impl visit::Visitor<'_> for ExitSites<'_> {
    fn statement(&mut self, statement: &HirStmt) {
        match &statement.kind {
            HirStmtKind::Let {
                pattern,
                init: Some(init),
            }
            | HirStmtKind::Var {
                pattern,
                init: Some(init),
            } => {
                if let HirPatternKind::Binding(local) = pattern.kind
                    && let Some(slot) = self.alias(init)
                {
                    self.aliases.insert(local, slot);
                }
            }
            HirStmtKind::Assign { target, value, .. } => {
                if let Some(slot) = self.alias(value) {
                    if let HirAssignTarget::Local(local) = target {
                        self.aliases.insert(*local, slot);
                    } else {
                        self.bag.emit(
                            Diagnostic::error("cannot store prelude `scoped` into untracked storage where its `onExit:` obligation would be lost")
                                .with_code(codes::E0430)
                                .with_primary_label(value.span, "loses `onExit:` verification obligation"),
                        );
                    }
                }
            }
            _ => {}
        }
    }

    fn expression(&mut self, expr: &HirExpr) -> bool {
        if let HirExprKind::Call {
            callee,
            target,
            args,
            ..
        } = &expr.kind
        {
            self.check_call(target, callee.as_deref(), args);
        }
        true
    }
}
