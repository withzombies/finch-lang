//! Transitive `onExit` (`scoped`, including indirect `scoped(_:onExit:)` function values)
//! and `Drop.drop` verifier (`guide/src/actors-locks-and-cleanup.md#static-checks-on-onexit`, `guide/src/structs-and-classes.md#classes-identity-and-mutable-state`).
//!
//! Rejects parking, blocking FFI, spawning, error propagation `?`, unbounded loops,
//! recursion, open trait calls, unknown callbacks, unverified FFI, implicit drops of
//! dynamically sized collections holding `Drop` elements, reading pending `par let`
//! bindings, and `self` resurrection inside `Drop.drop()`.

use std::cell::OnceCell;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span};

use crate::assoc::WhereEnv;
use crate::closures::align_arg_param_indices;
use crate::collect::SemaContext;
use crate::graph::Dependencies;
use crate::hir::{
    BinaryOp, CallTarget, CheckKind, ExitEffectSummary, ExitViolationKind, ExitViolationReason,
    FuncKind, HirAssignTarget, HirBlock, HirExpr, HirExprKind, HirFunction, HirModule,
    HirPatternKind, HirStmt, HirStmtKind,
};
use crate::ids::{DefId, LocalId, ModuleId, WellKnown};
use crate::isolation::has_unbounded_drop;
use crate::traits::find_conformance;
use crate::ty::Ty;
use crate::visit;

mod locals;

/// Runs fixed-point exit-effect inference across all functions/methods and verifies
/// every `scoped` `onExit:` action (direct, forwarded, and indirect) and every `Drop.drop` hook!
pub fn verify_exit_actions_and_drops(
    ctx: &mut SemaContext,
    hir_modules: &BTreeMap<ModuleId, HirModule>,
    bag: &mut DiagnosticBag,
) {
    // Compute each local effect once and record its direct callees.
    let mut call_graph: HashMap<DefId, HashSet<DefId>> = HashMap::new();

    for f in hir_modules.values().flat_map(HirModule::callables) {
        let (local_sum, callees) = compute_local_exit_effects(ctx, f);
        ctx.exit_summaries.insert(f.def_id, local_sum);
        call_graph.insert(f.def_id, callees);
    }

    let graph = Dependencies::build(call_graph.keys().copied(), |id| {
        call_graph.get(&id).into_iter().flatten().copied()
    });
    for &rdef in graph.cycles.iter().flatten() {
        let rname = ctx.def_name(rdef);
        if let Some(sum) = ctx.exit_summaries.get_mut(&rdef) {
            sum.unbounded_work = true;
            sum.reasons.push(ExitViolationReason {
                kind: ExitViolationKind::Recursion,
                detail: format!("function `{rname}` is recursive without a proven bound"),
                call_chain: vec![rname],
            });
        }
    }

    propagate_exit_effects(ctx, &graph);

    verify_exit_sites(ctx, hir_modules, bag);
}

fn compute_local_exit_effects(
    ctx: &SemaContext,
    func: &HirFunction,
) -> (ExitEffectSummary, HashSet<DefId>) {
    let mut effects = Effects::new(ctx, func, &func.name, None);
    if !func.is_static
        && func.kind != FuncKind::Init
        && func.owner_ty.as_ref().is_some_and(|ty| ctx.is_actor(ty))
    {
        effects.actor_wait();
    }
    if let Some(body) = &func.body {
        visit::visit_block(body, &mut effects);
    }
    (effects.sum, effects.callees)
}

/// The same walk computes a function's summary and checks an inline exit
/// action. Only the latter can join a pending child of the enclosing function.
struct Effects<'a> {
    ctx: &'a SemaContext,
    owner: &'a HirFunction,
    label: &'a str,
    par_locals: Option<&'a HashSet<LocalId>>,
    env: OnceCell<std::borrow::Cow<'a, WhereEnv>>,
    bounded_locals: OnceCell<HashSet<LocalId>>,
    sum: ExitEffectSummary,
    callees: HashSet<DefId>,
    deriving: Vec<(WellKnown, Ty)>,
    derived: HashMap<WellKnown, HashSet<Ty>>,
}

impl<'a> Effects<'a> {
    fn new(
        ctx: &'a SemaContext,
        owner: &'a HirFunction,
        label: &'a str,
        par_locals: Option<&'a HashSet<LocalId>>,
    ) -> Self {
        Self {
            ctx,
            owner,
            label,
            par_locals,
            env: OnceCell::new(),
            bounded_locals: OnceCell::new(),
            sum: ExitEffectSummary::default(),
            callees: HashSet::new(),
            deriving: Vec::new(),
            derived: HashMap::new(),
        }
    }

    fn violation(&mut self, kind: ExitViolationKind, detail: impl Into<String>) {
        use ExitViolationKind::*;
        match kind {
            Parks | PendingParLetJoin => self.sum.can_park = true,
            BlocksWorker => self.sum.can_block = true,
            SpawnsChild => self.sum.can_spawn = true,
            PropagatesError => self.sum.can_propagate_error = true,
            UnboundedLoop | Recursion => self.sum.unbounded_work = true,
            UnboundedCollectionDrop => self.sum.unbounded_drop = true,
            OpenTraitCall | UnknownCallback | UnverifiedFfi | DropSelfResurrection => {
                self.sum.unknown_call = true;
            }
        }
        self.sum.reasons.push(ExitViolationReason {
            kind,
            detail: detail.into(),
            call_chain: vec![self.label.to_owned()],
        });
    }

    fn actor_wait(&mut self) {
        self.violation(
            ExitViolationKind::Parks,
            "an actor call may wait for another turn",
        );
    }

    fn callback(&mut self, cb: &HirExpr) {
        match &cb.kind {
            HirExprKind::Closure { body, .. } => visit::visit_block(body, self),
            HirExprKind::FuncRef { def_id, .. } => {
                self.callees.insert(*def_id);
            }
            _ => self.violation(
                ExitViolationKind::UnknownCallback,
                "exit action callback target is unknown at compile time",
            ),
        }
    }

    fn open_trait_call(&mut self, trait_def: DefId, method_def: DefId) {
        self.violation(
            ExitViolationKind::OpenTraitCall,
            format!(
                "call to open trait method `{}.{}` cannot be verified for exit safety",
                self.ctx.def_name(trait_def),
                self.ctx.def_name(method_def)
            ),
        );
    }

    fn call(&mut self, target: &CallTarget, receiver: Option<&Ty>, args: &[HirExpr]) {
        match target {
            CallTarget::Direct {
                def_id, type_args, ..
            }
            | CallTarget::TraitConformance {
                method_def: def_id,
                type_args,
                ..
            } => {
                if let Some(wk) = WellKnown::from_def_id(*def_id) {
                    self.builtin_call(wk, receiver, args);
                    if self
                        .ctx
                        .exit_summaries
                        .get(def_id)
                        .is_some_and(|s| s.audited_safe)
                    {
                        return;
                    }
                }
                // A synthesized method has a declaration but no body for
                // the call graph to inspect. Walk its generated field calls.
                if let Some(sig) = self.ctx.funcs.get(def_id)
                    && sig.kind == FuncKind::SynthesizedTraitMethod
                {
                    let implemented = sig.trait_def.and_then(WellKnown::from_def_id);
                    match (implemented, receiver, type_args.as_slice()) {
                        (Some(WellKnown::Equatable), Some(ty), _) => {
                            return self.witness(ty, WellKnown::EquatableEqualsMethod);
                        }
                        (Some(WellKnown::Hashable), Some(ty), _) => {
                            return self.witness(ty, WellKnown::HashableHashMethod);
                        }
                        (Some(codec), _, [format]) => {
                            return self.codec(codec, &sig.name, format);
                        }
                        _ => {}
                    }
                }
                self.callees.insert(*def_id);
            }
            CallTarget::GenericTrait {
                trait_def,
                method_def,
                ..
            } => {
                // Primitive and container methods share this HIR call shape
                // with open requirements on T. Only the latter are unknown.
                if let Some(ty) = receiver
                    && let Some(
                        method @ (WellKnown::EquatableEqualsMethod
                        | WellKnown::ComparableCompareMethod
                        | WellKnown::HashableHashMethod),
                    ) = WellKnown::from_def_id(*method_def)
                {
                    self.witness(ty, method);
                } else {
                    self.open_trait_call(*trait_def, *method_def);
                }
            }
            CallTarget::ExistentialWitness {
                trait_def,
                method_def,
            } => {
                self.open_trait_call(*trait_def, *method_def);
            }
            CallTarget::Indirect => self.violation(
                ExitViolationKind::UnknownCallback,
                "indirect call to unknown callback cannot be verified for exit safety",
            ),
            CallTarget::ExternalFfi { c_symbol, .. }
                if self
                    .ctx
                    .rust_functions
                    .get(c_symbol)
                    .is_some_and(|call| call.execution.is_async()) =>
            {
                self.violation(
                    ExitViolationKind::Parks,
                    format!(
                        "async Rust call `{c_symbol}` can suspend and is forbidden in exit actions"
                    ),
                )
            }
            CallTarget::ExternalFfi {
                c_symbol,
                is_blocking: true,
                ..
            } => self.violation(
                ExitViolationKind::BlocksWorker,
                format!("blocking foreign call `{c_symbol}` is forbidden in exit actions"),
            ),
            CallTarget::ExternalFfi { c_symbol, .. } => self.violation(
                ExitViolationKind::UnverifiedFfi,
                format!("foreign call `{c_symbol}` lacks an audited exit-safe contract"),
            ),
            CallTarget::NumericConversion(_)
            | CallTarget::StructInit { .. }
            | CallTarget::ClassInit { .. }
            | CallTarget::StructCopy { .. }
            | CallTarget::EnumVariant { .. }
            | CallTarget::Error => {}
        }
    }

    fn builtin_call(&mut self, method: WellKnown, receiver: Option<&Ty>, args: &[HirExpr]) {
        use WellKnown::*;
        let can_spawn = self
            .ctx
            .exit_summaries
            .get(&method.def_id())
            .is_some_and(|s| s.can_spawn);
        if !can_spawn
            && args.iter().any(|arg| matches!(arg.ty, Ty::Fn { .. }))
            && receiver.is_some_and(|ty| {
                matches!(
                    ty,
                    Ty::Array(_)
                        | Ty::Dict(..)
                        | Ty::Set(_)
                        | Ty::Optional(_)
                        | Ty::Result { .. }
                        | Ty::String
                ) || ty.nominal_def() == Some(Utf8View.def_id())
            })
        {
            self.collection_callbacks(method.def_id(), args);
        }
        match (method, receiver, args) {
            (HasherCombineMethod, _, [value]) => self.witness(&value.ty, HashableHashMethod),
            (SetFromMethod, _, [array]) => {
                if let Ty::Array(key) = &array.ty {
                    let count = match &array.kind {
                        HirExprKind::ArrayLit(items) => Some(items.len()),
                        _ => None,
                    };
                    self.insert_keys(key, count);
                }
            }
            // mapValues and filter insert retained keys into a fresh table.
            (
                DictContainsKeyMethod
                | DictGetDefaultMethod
                | DictRemovingMethod
                | DictInsertingForKeyMethod
                | DictMergingMethod
                | DictMergingCombineMethod
                | DictMapValuesMethod
                | DictFilterMethod,
                Some(Ty::Dict(key, _)),
                _,
            ) => {
                self.lookup(key);
            }
            (
                SetContainsMethod
                | SetInsertingMethod
                | SetRemovingMethod
                | SetUnionMethod
                | SetIntersectionMethod
                | SetSubtractingMethod
                | SetSymmetricDifferenceMethod
                | SetIsSubsetOfMethod
                | SetIsSupersetOfMethod
                | SetIsDisjointWithMethod
                | SetFilterMethod,
                Some(Ty::Set(key)),
                _,
            ) => {
                self.lookup(key);
            }
            (RangeContainsMethod | ClosedRangeContainsMethod, _, [value]) => {
                self.witness(&value.ty, ComparableCompareMethod);
            }
            (ArraySortedMethod | ArrayMinMethod | ArrayMaxMethod, Some(Ty::Array(item)), _) => {
                self.witness(item, ComparableCompareMethod)
            }
            (ArraySumMethod, Some(Ty::Array(item)), _) => {
                self.operator_method(ZeroZeroMethod, item);
                self.operator_method(AddableAddingMethod, item);
            }
            (ArraySortedByKeyMethod, _, [key]) => {
                if let Ty::Fn { ret, .. } = &key.ty {
                    self.witness(ret, ComparableCompareMethod);
                }
            }
            (
                ArrayContainsMethod
                | ArrayFirstIndexOfMethod
                | ArrayFirstIndexOfInMethod
                | ArrayLastIndexOfMethod
                | ArrayLastIndexOfInMethod
                | ArrayHasPrefixMethod
                | ArrayHasSuffixMethod
                | ArraySplitOnceMethod
                | ArraySplitLastMethod,
                Some(Ty::Array(item)),
                _,
            ) => self.witness(item, EquatableEqualsMethod),
            _ => {}
        }
    }

    /// A lookup hashes the key and may compare it with a matching candidate.
    fn lookup(&mut self, key: &Ty) {
        self.witness(key, WellKnown::HashableHashMethod);
        self.witness(key, WellKnown::EquatableEqualsMethod);
    }

    /// In a new table the first key has nothing to collide with.
    fn insert_keys(&mut self, key: &Ty, count: Option<usize>) {
        match count {
            Some(0) => {}
            Some(1) => self.witness(key, WellKnown::HashableHashMethod),
            _ => self.lookup(key),
        }
    }

    fn write_target(&mut self, target: &HirAssignTarget, ty: &Ty) {
        match target {
            HirAssignTarget::Index {
                receiver,
                is_dict: true,
                ..
            } => {
                if let Ty::Dict(key, _) = &receiver.ty {
                    self.lookup(key);
                }
            }
            HirAssignTarget::Tuple(parts) => {
                if let Ty::Tuple(fields) = ty {
                    for (part, field) in parts.iter().zip(fields) {
                        self.write_target(part, &field.ty);
                    }
                }
                return;
            }
            HirAssignTarget::Wildcard | HirAssignTarget::Field { is_weak: true, .. } => return,
            _ => {}
        }
        if self.is_unbounded_drop_collection(target, ty) {
            self.violation(
                ExitViolationKind::UnboundedCollectionDrop,
                format!(
                    "overwriting `{}` can release an unbounded number of `Drop` elements",
                    self.ctx.display_ty(ty)
                ),
            );
        }
    }

    /// The declared parameter type identifies which arguments to call.
    /// Appending a closure or using one as a reducer seed only stores it.
    fn collection_callbacks(&mut self, def: DefId, args: &[HirExpr]) {
        let Some(sig) = self.ctx.funcs.get(&def) else {
            return;
        };
        let mapping = align_arg_param_indices(self.ctx, Some(def), args, sig.params.len());
        for (i, arg) in args.iter().enumerate() {
            let slot = mapping
                .as_ref()
                .and_then(|m| m.get(i))
                .copied()
                .unwrap_or(i);
            if sig
                .params
                .get(slot)
                .is_some_and(|p| matches!(p.ty, Ty::Fn { .. }))
            {
                self.callback(arg);
            }
        }
    }

    /// A synthesized codec calls the encoder, decoder or visitor that it is
    /// given. What that does with a field, its own body says.
    fn codec(&mut self, codec: WellKnown, method: &str, format: &Ty) {
        use WellKnown::*;
        let calls: &[WellKnown] = match (codec, method) {
            (Encode, _) => &[
                EncoderBeginRecordMethod,
                EncoderFieldMethod,
                EncoderEndRecordMethod,
            ],
            (Decode, "visitFields") => &[FieldVisitorFieldMethod],
            (Decode, _) => {
                let record = Ty::AssocProj {
                    base: Box::new(format.clone()),
                    trait_def: Decoder.def_id(),
                    assoc_name: "Record".to_owned(),
                };
                self.resolve_witness(&record, RecordDecoderFieldMethod);
                &[DecoderRecordMethod]
            }
            _ => &[],
        };
        for &call in calls {
            self.resolve_witness(format, call);
        }
    }

    /// Binary operators and collection operations acquire their implicit
    /// callees during MIR lowering. Follow the same concrete witnesses here.
    /// An operator on a struct runs the method of its standard trait.
    fn operator(&mut self, op: BinaryOp, ty: &Ty) {
        if let Some((_, method)) = crate::operators::binary(op) {
            self.operator_method(method, ty);
        }
    }

    fn operator_method(&mut self, method: WellKnown, ty: &Ty) {
        // Growing an array is `appending`, which is always bounded.
        if !matches!(
            ty,
            Ty::Int(_) | Ty::Float64 | Ty::String | Ty::Array(_) | Ty::Error
        ) {
            self.resolve_witness(ty, method);
        }
    }

    fn witness(&mut self, ty: &Ty, method: WellKnown) {
        match ty {
            Ty::Void | Ty::Never | Ty::String | Ty::Error => {}
            _ if ty.has_scalar_equality() => {}
            // Table equality looks up each key in the other table. Hashing
            // a set just hashes its elements. Values are never used as keys.
            Ty::Set(key) if method == WellKnown::EquatableEqualsMethod => self.lookup(key),
            Ty::Dict(key, value) if method == WellKnown::EquatableEqualsMethod => {
                self.lookup(key);
                self.witness(value, method);
            }
            Ty::Optional(inner) | Ty::Array(inner) | Ty::Set(inner) => self.witness(inner, method),
            Ty::Result { ok: k, err: v } => {
                self.witness(k, method);
                self.witness(v, method);
            }
            Ty::Tuple(fields) => {
                for field in fields {
                    self.witness(&field.ty, method);
                }
            }
            Ty::Enum { args, .. } if ty.is_prelude_enum() => {
                for arg in args {
                    self.witness(arg, method);
                }
            }
            _ => self.resolve_witness(ty, method),
        }
    }

    fn is_unbounded_drop_collection(&self, target: &HirAssignTarget, ty: &Ty) -> bool {
        if matches!(
            ty,
            Ty::Void | Ty::Never | Ty::Bool | Ty::Int(_) | Ty::Float64 | Ty::String | Ty::Error
        ) {
            return false;
        }
        let env = self.env.get_or_init(|| self.ctx.where_env_for(self.owner));
        if let HirAssignTarget::Local(id) = target
            && locals::hides_owners(ty)
            && self
                .bounded_locals
                .get_or_init(|| locals::bounded_locals(self.ctx, env, self.owner))
                .contains(id)
        {
            return false;
        }
        has_unbounded_drop(self.ctx, env, ty)
    }

    fn resolve_witness(&mut self, ty: &Ty, method: WellKnown) {
        let ctx = self.ctx;
        if self
            .derived
            .get(&method)
            .is_some_and(|types| types.contains(ty))
        {
            return;
        }
        let Some(requirement) = ctx.funcs.get(&method.def_id()) else {
            self.violation(
                ExitViolationKind::OpenTraitCall,
                "unknown trait requirement",
            );
            return;
        };
        let Some(trait_def) = requirement.trait_def else {
            self.violation(
                ExitViolationKind::OpenTraitCall,
                "unknown trait for implicit call",
            );
            return;
        };
        let env = self.env.get_or_init(|| ctx.where_env_for(self.owner));
        if matches!(ty, Ty::AssocProj { .. }) {
            let concrete = env.normalize(ctx, ty);
            // Normalization can leave a cyclic projection inside a container.
            // Reopening it must not restart the same walk indefinitely.
            if concrete == *ty
                || self
                    .deriving
                    .iter()
                    .any(|(m, active)| *m == method && active == ty)
            {
                self.open_trait_call(trait_def, method.def_id());
            } else {
                self.deriving.push((method, ty.clone()));
                self.witness(&concrete, method);
                self.deriving.pop();
            }
            return;
        }
        let Some((conf, subst)) = find_conformance(ctx, ty, trait_def, env) else {
            self.open_trait_call(trait_def, method.def_id());
            return;
        };
        if !conf.is_synthesized {
            if let Some(&target) = conf.method_impls.get(&requirement.callable_key) {
                self.callees.insert(target);
            } else {
                self.open_trait_call(trait_def, method.def_id());
            }
            return;
        }

        // A recursive payload can trigger an unbounded walk, even if each
        // layer changes the type arguments. Box<Box<Int>> -> Box<Int> is
        // finite because the second specialization is a strict subterm.
        if self
            .deriving
            .iter()
            .rev()
            .find(|(m, outer)| *m == method && outer.nominal_def() == ty.nominal_def())
            .is_some_and(|(_, outer)| !contains_type_argument(outer, ty))
        {
            self.violation(
                ExitViolationKind::Recursion,
                format!(
                    "`{}` for `{}` is recursive without a proven bound",
                    requirement.name,
                    ctx.display_ty(ty)
                ),
            );
            return;
        }
        self.deriving.push((method, ty.clone()));
        if let Some(s) = ty.nominal_def().and_then(|def| ctx.structs.get(&def)) {
            for field in &s.fields {
                self.witness(&field.ty.substitute(&subst, Some(ty)), method);
            }
        } else if let Some(e) = ty.nominal_def().and_then(|def| ctx.enums.get(&def)) {
            for payload in e.cases.iter().flat_map(|case| &case.payload) {
                self.witness(&payload.substitute(&subst, Some(ty)), method);
            }
        } else {
            self.open_trait_call(trait_def, method.def_id());
        }
        self.deriving.pop();
        self.derived.entry(method).or_default().insert(ty.clone());
    }
}

fn contains_type_argument(ty: &Ty, target: &Ty) -> bool {
    let contains = |inner: &Ty| inner == target || contains_type_argument(inner, target);
    match ty {
        Ty::Struct { args, .. }
        | Ty::Class { args, .. }
        | Ty::Enum { args, .. }
        | Ty::Opaque { args, .. } => args.iter().any(contains),
        Ty::Array(inner) | Ty::Set(inner) | Ty::Optional(inner) => contains(inner),
        Ty::Dict(k, v) | Ty::Result { ok: k, err: v } => contains(k) || contains(v),
        Ty::Tuple(fields) => fields.iter().any(|f| contains(&f.ty)),
        _ => false,
    }
}

impl visit::Visitor<'_> for Effects<'_> {
    fn statement(&mut self, statement: &HirStmt) {
        match &statement.kind {
            HirStmtKind::ParLet { .. } => self.violation(
                ExitViolationKind::SpawnsChild,
                "`par let` starts a child task",
            ),
            HirStmtKind::While { .. } => self.violation(
                ExitViolationKind::UnboundedLoop,
                "`while` loop has no proven iteration bound",
            ),
            HirStmtKind::For { .. } => self.violation(
                ExitViolationKind::UnboundedLoop,
                "`for` loop has no proven constant iteration bound",
            ),
            HirStmtKind::Assign { target, op, value } => {
                if let Some(binary) = op.binary() {
                    self.operator(binary, &value.ty);
                }
                self.write_target(target, &value.ty);
            }
            _ => {}
        }
    }

    fn expression(&mut self, expr: &HirExpr) -> bool {
        match &expr.kind {
            // Creating a closure doesn't run its body. Invoked callbacks
            // are analyzed at their call site.
            HirExprKind::Closure { .. } => return false,
            HirExprKind::Local(loc) | HirExprKind::Move { local: loc, .. }
                if self.par_locals.is_some_and(|pending| pending.contains(loc)) =>
            {
                self.violation(
                    ExitViolationKind::PendingParLetJoin,
                    "reading a pending `par let` binding can park waiting for the child to join",
                );
            }
            HirExprKind::Propagate(_) => self.violation(
                ExitViolationKind::PropagatesError,
                "exit action cannot propagate errors with `?`",
            ),
            HirExprKind::Check {
                kind: CheckKind::Require,
                ..
            } => self.violation(
                ExitViolationKind::Parks,
                "`#require` ends the test, so no exit action can contain it. Use `#expect`",
            ),
            HirExprKind::ComputedPropAccess {
                receiver, prop_def, ..
            } => {
                self.callees.insert(*prop_def);
                if self.ctx.is_actor(&receiver.ty) {
                    self.actor_wait();
                }
            }
            HirExprKind::Call {
                receiver,
                target,
                args,
                ..
            } => {
                self.call(target, receiver.as_ref().map(|r| &r.ty), args);
            }
            HirExprKind::DictLit(entries) => {
                if let Ty::Dict(key, _) = &expr.ty {
                    self.insert_keys(key, Some(entries.len()));
                }
            }
            HirExprKind::Index {
                receiver,
                is_dict: true,
                ..
            } => {
                if let Ty::Dict(key, _) = &receiver.ty {
                    self.lookup(key);
                }
            }
            HirExprKind::Binary { op, lhs, .. } => match op {
                BinaryOp::Eq | BinaryOp::Ne => {
                    self.witness(&lhs.ty, WellKnown::EquatableEqualsMethod)
                }
                BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge => {
                    self.witness(&lhs.ty, WellKnown::ComparableCompareMethod);
                }
                _ => self.operator(*op, &lhs.ty),
            },
            HirExprKind::Unary {
                op: crate::hir::UnaryOp::Neg,
                operand,
            } => self.operator_method(crate::operators::NEGATION.1, &operand.ty),
            _ => {}
        }
        true
    }
}

/// Notify only callers whose callee gained a fact. Recursion is already
/// marked, so a self-edge cannot add anything to its own summary.
fn propagate_exit_effects(ctx: &mut SemaContext, graph: &Dependencies) {
    let mut queue: VecDeque<_> = ctx
        .exit_summaries
        .iter()
        .filter(|(id, sum)| !sum.is_exit_safe() && !graph.users(**id).is_empty())
        .map(|(&id, _)| id)
        .collect();
    queue.make_contiguous().sort_unstable();
    let mut queued: HashSet<_> = queue.iter().copied().collect();

    while let Some(callee) = queue.pop_front() {
        queued.remove(&callee);
        for &caller in graph.users(callee) {
            if caller == callee {
                continue;
            }
            let [Some(dest), Some(source)] =
                ctx.exit_summaries.get_disjoint_mut([&caller, &callee])
            else {
                continue;
            };
            let name = ctx
                .defs
                .get(&caller)
                .map_or("<function>", |d| d.name.as_str());
            if dest.merge_from(source, name) && queued.insert(caller) {
                queue.push_back(caller);
            }
        }
    }
}

// ============================================================================
// Verification of `scoped` `onExit` sites (direct, forwarded, and indirect!)
// ============================================================================

/// A higher-order helper receives a reference to the prelude's `scoped`.
/// Track the formal parameter by identity, even across another helper.
struct ForwardedScope {
    function: DefId,
    parameter: usize,
    exit_slot: usize,
    origin: Span,
}

fn verify_exit_sites(
    ctx: &SemaContext,
    modules: &BTreeMap<ModuleId, HirModule>,
    bag: &mut DiagnosticBag,
) {
    let mut pending = VecDeque::new();
    for function in modules.values().flat_map(HirModule::callables) {
        ExitSites::check(ctx, function, None, &mut pending, bag);
        if function.trait_def == Some(WellKnown::Drop.def_id()) && function.name == "drop" {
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
                .with_code("E0430")
                .with_primary_label(origin, "loses `onExit:` obligation"),
            );
        }
    }
}

fn exit_slot(def: DefId) -> Option<usize> {
    match WellKnown::from_def_id(def) {
        Some(WellKnown::Scoped) => Some(1),
        Some(WellKnown::ScopedAcquire) => Some(2),
        _ => None,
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
            HirExprKind::FuncRef { def_id, .. } if self.direct => exit_slot(*def_id),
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
        if self.direct {
            if let Some(slot) = exit_slot(*def_id) {
                if let Some(callback) = args.get(slot) {
                    self.check_callback(callback);
                }
            } else if let Some(summaries) = self.ctx.callback_summaries.get(def_id) {
                for (param, arg) in summaries.iter().zip(args) {
                    if param.forwards_scoped_exit_arg {
                        self.check_callback(arg);
                    }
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
                                .with_code("E0430")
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

/// A sign must not hide a wait: the method behind an operator cannot
/// suspend, block a worker or start a task. It may allocate and may trap.
fn verify_operator(ctx: &SemaContext, method: &HirFunction, bag: &mut DiagnosticBag) {
    use ExitViolationKind::{BlocksWorker, Parks, PendingParLetJoin, SpawnsChild};
    let Some(required) = method
        .trait_def
        .filter(|&def| crate::operators::TRAITS.iter().any(|wk| wk.def_id() == def))
    else {
        return;
    };
    let Some(sum) = ctx.exit_summaries.get(&method.def_id) else {
        return;
    };
    let does = if sum.can_park {
        "can suspend"
    } else if sum.can_block {
        "can block a worker thread"
    } else if sum.can_spawn {
        "can start a task"
    } else {
        return;
    };
    let mut error = Diagnostic::error(format!(
        "`{}.{}` {does}",
        ctx.def_name(required),
        method.name
    ))
    .with_code("E0446")
    .with_primary_label(
        method.span,
        "the method behind an operator must not wait, block or start a task",
    );
    for reason in &sum.reasons {
        if matches!(
            reason.kind,
            Parks | PendingParLetJoin | BlocksWorker | SpawnsChild
        ) {
            let chain = reason.call_chain.join(" -> ");
            error = error.with_note(if reason.call_chain.len() > 1 {
                format!("{} ({chain})", reason.detail)
            } else {
                reason.detail.clone()
            });
        }
    }
    bag.emit(error);
}

/// Verifies `impl Drop for Class` `drop()` hook:
/// 1. Full `onExit` exit-safety checks (`ctx.exit_summaries[m.def_id].is_exit_safe()`).
/// 2. Prevents `self` resurrection (`guide/src/structs-and-classes.md#deterministic-final-cleanup-with-drop`):
///    allows `self.field` reads/calls, rejects passing/storing/returning/capturing bare `self`!
fn verify_drop_hook(ctx: &SemaContext, m: &HirFunction, bag: &mut DiagnosticBag) {
    if let Some(sum) = ctx.exit_summaries.get(&m.def_id)
        && !sum.is_exit_safe()
    {
        emit_exit_violation_diag("Drop.drop", m.span, sum, bag);
    }

    let Some(body) = &m.body else {
        return;
    };
    let Some(self_loc) = m.locals.iter().find(|l| l.is_self).map(|l| l.id) else {
        return;
    };
    check_no_self_resurrection_block(body, self_loc, bag);
}

fn check_no_self_resurrection_block(blk: &HirBlock, self_loc: LocalId, bag: &mut DiagnosticBag) {
    let mut checker = SelfResurrectionChecker {
        self_loc,
        allowed_field_receivers: HashSet::new(),
        bag,
    };
    visit::visit_block(blk, &mut checker);
}

struct SelfResurrectionChecker<'a> {
    self_loc: LocalId,
    /// Expression pointers of `self` receivers that belong directly to a stored
    /// field assignment target (`self.field = ...`), exempted when `visit_stmt`
    /// walks `HirAssignTarget::Field`.
    allowed_field_receivers: HashSet<usize>,
    bag: &'a mut DiagnosticBag,
}

impl SelfResurrectionChecker<'_> {
    fn allow_direct_self_field_targets(&mut self, target: &HirAssignTarget) {
        match target {
            HirAssignTarget::Field { receiver, .. } => {
                if matches!(receiver.kind, HirExprKind::Local(loc) if loc == self.self_loc) {
                    self.allowed_field_receivers
                        .insert(std::ptr::from_ref(receiver.as_ref()) as usize);
                }
            }
            HirAssignTarget::Tuple(parts) => {
                for part in parts {
                    self.allow_direct_self_field_targets(part);
                }
            }
            HirAssignTarget::Index { .. }
            | HirAssignTarget::Local(_)
            | HirAssignTarget::Wildcard => {}
        }
    }

    fn emit_resurrection(&mut self, span: Span) {
        self.bag.emit(
            Diagnostic::error("cannot retain, return, pass, or capture `self` inside `Drop.drop()`")
                .with_code("E0431")
                .with_primary_label(span, "resurrection of dying `self` is forbidden")
                .with_help(
                    "access initialized fields directly (e.g. `self.slot.disable()`) instead of passing `self`",
                ),
        );
    }
}

impl visit::Visitor<'_> for SelfResurrectionChecker<'_> {
    fn statement(&mut self, stmt: &HirStmt) {
        if let HirStmtKind::Assign { target, .. } = &stmt.kind {
            self.allow_direct_self_field_targets(target);
        }
    }

    fn expression(&mut self, expr: &HirExpr) -> bool {
        match &expr.kind {
            HirExprKind::FieldAccess { receiver, .. } if matches!(receiver.kind, HirExprKind::Local(loc) if loc == self.self_loc) =>
            {
                // Direct stored field access `self.field` is legal; skip walking the bare `self` local.
                false
            }
            HirExprKind::Local(loc) if *loc == self.self_loc => {
                let addr = std::ptr::from_ref(expr) as usize;
                if !self.allowed_field_receivers.remove(&addr) {
                    self.emit_resurrection(expr.span);
                }
                false
            }
            HirExprKind::Move { local, .. } if *local == self.self_loc => {
                self.emit_resurrection(expr.span);
                false
            }
            HirExprKind::Closure { captures, .. } => {
                let mut captured_self = false;
                for cap in captures {
                    if cap.local == self.self_loc {
                        captured_self = true;
                        self.bag.emit(
                            Diagnostic::error(
                                "cannot capture `self` in a closure inside `Drop.drop()`",
                            )
                            .with_code("E0431")
                            .with_primary_label(
                                cap.span,
                                "capturing `self` could resurrect the dying instance",
                            ),
                        );
                    }
                }
                !captured_self
            }
            _ => true,
        }
    }
}

fn emit_exit_violation_diag(
    context_label: &str,
    span: Span,
    sum: &ExitEffectSummary,
    bag: &mut DiagnosticBag,
) {
    let headline = if sum.can_park {
        format!("{context_label} action can suspend/park")
    } else if sum.can_block {
        format!("{context_label} action can block a worker thread")
    } else if sum.can_spawn {
        format!("{context_label} action cannot spawn child tasks")
    } else if sum.can_propagate_error {
        format!("{context_label} action cannot propagate errors with `?`")
    } else if sum.unbounded_drop {
        format!("{context_label} action can trigger unbounded `Drop` teardown")
    } else if sum.unbounded_work {
        format!("{context_label} action performs work without a proven bound")
    } else {
        format!("{context_label} action calls an unverified target")
    };

    let mut diag = Diagnostic::error(headline)
        .with_code("E0432")
        .with_primary_label(
            span,
            "exit actions must be bounded, infallible, non-suspending, and non-spawning",
        );

    for reason in &sum.reasons {
        let trace = if reason.call_chain.len() > 1 {
            format!("{} ({})", reason.detail, reason.call_chain.join(" -> "))
        } else {
            reason.detail.clone()
        };
        diag = diag.with_note(trace);
    }

    bag.emit(diag);
}
