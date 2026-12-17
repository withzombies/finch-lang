//! Derived `Send` facts, Tarjan SCC cycle reachability (`can_cycle` / `reaches_cycle`),
//! module-level state validation (`guide/src/actors-locks-and-cleanup.md#module-level-state-rules`), and region-based CFG isolation
//! dataflow for `sending T` transfers (`guide/src/isolation-and-sending.md`, `guide/src/isolation-and-sending.md#value-sharing-with-send`, `guide/src/structs-and-classes.md#breaking-reference-cycles-with-weak-var`).

use std::collections::{BTreeMap, HashMap, HashSet};

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span};

use crate::assoc::WhereEnv;
use crate::collect::SemaContext;
use crate::hir::{
    CallTarget, HirAssignTarget, HirBlock, HirCondition, HirExpr, HirExprKind, HirFunction,
    HirModule, HirPattern, HirPatternKind, HirStmt, HirStmtKind, TypeFacts,
};
use crate::ids::{DefId, LocalId, ModuleId, WellKnown};
use crate::traits::is_ty_send;
use crate::ty::Ty;

// ============================================================================
// Part 1: Derived `Send`, Tarjan SCC Cycle Facts, `Drop` Acyclicity & Module State
// ============================================================================

/// Computes `TypeFacts` (`is_send`, `can_cycle`, `reaches_cycle`, `has_drop`) for all
/// nominal user types via Tarjan SCC over strong storage edges (excluding `weak var`),
/// validates `Drop` acyclicity, and checks module-level state rules (`guide/src/actors-locks-and-cleanup.md#module-level-state-rules`).
pub fn derive_type_facts_and_check_module_state(
    ctx: &mut SemaContext,
    hir_modules: &BTreeMap<ModuleId, HirModule>,
    bag: &mut DiagnosticBag,
) {
    // 1. Collect all user nominal types (structs, classes, enums).
    let mut nodes: Vec<DefId> = Vec::new();
    nodes.extend(ctx.structs.keys().copied());
    nodes.extend(ctx.classes.keys().copied());
    for &eid in ctx.enums.keys() {
        if eid.raw() >= WellKnown::FIRST_USER_DEF {
            nodes.push(eid);
        }
    }
    nodes.sort();
    nodes.dedup();
    let node_set: HashSet<DefId> = nodes.iter().copied().collect();

    // 2. Build strong storage edge graph: DefId -> Vec<(Option<DefId>, field_label, conservative_cycle)>
    // `weak var` edges are EXCLUDED from strong cycles (`guide/src/structs-and-classes.md#breaking-reference-cycles-with-weak-var`).
    let mut strong_edges: HashMap<DefId, Vec<(DefId, String)>> = HashMap::new();
    let mut direct_opaque_cycle: HashMap<DefId, Vec<String>> = HashMap::new();

    for &def in &nodes {
        let mut edges = Vec::new();
        let mut opaque_reasons = Vec::new();
        if let Some(s) = ctx.structs.get(&def) {
            for f in &s.fields {
                if !f.is_weak {
                    collect_strong_ty_edges(
                        &f.ty,
                        &f.name,
                        &node_set,
                        &mut edges,
                        &mut opaque_reasons,
                    );
                }
            }
        } else if let Some(c) = ctx.classes.get(&def) {
            for f in &c.fields {
                if !f.is_weak {
                    collect_strong_ty_edges(
                        &f.ty,
                        &f.name,
                        &node_set,
                        &mut edges,
                        &mut opaque_reasons,
                    );
                }
            }
        } else if let Some(e) = ctx.enums.get(&def) {
            for case in &e.cases {
                for pty in &case.payload {
                    collect_strong_ty_edges(
                        pty,
                        &case.name,
                        &node_set,
                        &mut edges,
                        &mut opaque_reasons,
                    );
                }
            }
        }
        strong_edges.insert(def, edges);
        if !opaque_reasons.is_empty() {
            direct_opaque_cycle.insert(def, opaque_reasons);
        }
    }

    // 3. Run Tarjan's SCC algorithm to compute `can_cycle`.
    let sccs = tarjan_scc(&nodes, &strong_edges);
    let mut can_cycle: HashMap<DefId, bool> = HashMap::new();
    for scc in &sccs {
        let is_cyclic = if scc.len() > 1 {
            true
        } else {
            let u = scc[0];
            strong_edges
                .get(&u)
                .is_some_and(|es| es.iter().any(|(v, _)| *v == u))
        };
        for &u in scc {
            // Only cycles involving at least one class (reference type) or recursive heap node
            // can form a runtime reference cycle; record `can_cycle` for all SCC members.
            let has_class = scc.iter().any(|d| ctx.classes.contains_key(d));
            can_cycle.insert(u, is_cyclic && has_class);
        }
    }

    // 4. Compute `reaches_cycle` and witness `cycle_path` via DFS/fixed-point.
    let mut reaches_cycle: HashMap<DefId, bool> = HashMap::new();
    let mut cycle_path: HashMap<DefId, Vec<String>> = HashMap::new();
    for &u in &nodes {
        if can_cycle.get(&u).copied().unwrap_or(false) {
            reaches_cycle.insert(u, true);
            cycle_path.insert(u, vec![ctx.def_name(u)]);
        } else if let Some(reasons) = direct_opaque_cycle.get(&u) {
            reaches_cycle.insert(u, true);
            cycle_path.insert(u, reasons.clone());
        } else {
            reaches_cycle.insert(u, false);
        }
    }
    loop {
        let mut changed = false;
        for &u in &nodes {
            if reaches_cycle[&u] {
                continue;
            }
            if let Some(es) = strong_edges.get(&u) {
                for (v, field_name) in es {
                    if reaches_cycle.get(v).copied().unwrap_or(false) {
                        reaches_cycle.insert(u, true);
                        let mut p = vec![format!("{}.{field_name}", ctx.def_name(u))];
                        if let Some(vp) = cycle_path.get(v) {
                            p.extend(vp.iter().cloned());
                        }
                        cycle_path.insert(u, p);
                        changed = true;
                        break;
                    }
                }
            }
        }
        if !changed {
            break;
        }
    }

    // 5. Identify which classes implement `WellKnown::Drop`.
    let drop_classes: HashSet<DefId> = ctx
        .conformances
        .iter()
        .filter(|c| c.trait_def == WellKnown::Drop.def_id())
        .filter_map(|c| c.target_ty.nominal_def())
        .collect();

    // 6. Derive `Send` for every user nominal type (`guide/src/isolation-and-sending.md#value-sharing-with-send`).
    let mut is_send_map: HashMap<DefId, bool> = HashMap::new();
    let mut send_cond_map: HashMap<DefId, Vec<usize>> = HashMap::new();
    let mut non_send_reason: HashMap<DefId, Option<String>> = HashMap::new();

    // Seed: classes are NEVER `Send`; structs & enums start optimistically `true` for fixed-point.
    for &u in &nodes {
        if ctx.classes.contains_key(&u) {
            is_send_map.insert(u, false);
            non_send_reason.insert(
                u,
                Some(format!(
                    "class `{}` is task-local and never `Send`",
                    ctx.def_name(u)
                )),
            );
        } else {
            is_send_map.insert(u, true);
            non_send_reason.insert(u, None);
        }
    }

    loop {
        let mut changed = false;
        for &u in &nodes {
            if !is_send_map[&u] {
                continue;
            }
            let (ok, conds, reason) = eval_nominal_send(ctx, u, &is_send_map);
            if !ok {
                is_send_map.insert(u, false);
                non_send_reason.insert(u, reason);
                changed = true;
            } else {
                send_cond_map.insert(u, conds);
            }
        }
        if !changed {
            break;
        }
    }

    // 7. Store finalized `TypeFacts` in `ctx.type_facts`.
    for &u in &nodes {
        ctx.type_facts.insert(
            u,
            TypeFacts {
                is_send: is_send_map.get(&u).copied().unwrap_or(false),
                send_conditional_params: send_cond_map.remove(&u).unwrap_or_default(),
                can_cycle: can_cycle.get(&u).copied().unwrap_or(false),
                reaches_cycle: reaches_cycle.get(&u).copied().unwrap_or(false),
                has_drop: drop_classes.contains(&u),
                non_send_reason: non_send_reason.remove(&u).flatten(),
                cycle_path: cycle_path.remove(&u).unwrap_or_default(),
            },
        );
    }

    // 8. Validate `Drop` acyclicity requirement (`guide/src/structs-and-classes.md#deterministic-final-cleanup-with-drop`):
    // `reaches_cycle` MUST be `false` for every class implementing `Drop`!
    for conf in &ctx.conformances {
        if conf.trait_def == WellKnown::Drop.def_id()
            && let Some(cdef) = conf.target_ty.nominal_def()
            && let Some(facts) = ctx.type_facts.get(&cdef)
            && facts.reaches_cycle
        {
            let path_str = if facts.cycle_path.is_empty() {
                ctx.def_name(cdef)
            } else {
                facts.cycle_path.join(" -> ")
            };
            bag.emit(
                Diagnostic::error(format!(
                    "cannot implement `Drop` for class `{}` because its storage can reach a strong reference cycle",
                    ctx.def_name(cdef)
                ))
                .with_code("E0401")
                .with_primary_label(conf.span, "`Drop` requires `reaches_cycle == false`")
                .with_note(format!("possible cycle path: {path_str}")),
            );
        }
    }

    // 9. Validate module-level state rules (`guide/src/actors-locks-and-cleanup.md#module-level-state-rules`)!
    check_module_level_state(ctx, hir_modules, bag);
}

fn collect_strong_ty_edges(
    ty: &Ty,
    label: &str,
    node_set: &HashSet<DefId>,
    edges: &mut Vec<(DefId, String)>,
    opaque_reasons: &mut Vec<String>,
) {
    match ty {
        Ty::Struct { def, args } | Ty::Class { def, args } | Ty::Enum { def, args } => {
            if node_set.contains(def) {
                edges.push((*def, label.to_string()));
            }
            for a in args {
                collect_strong_ty_edges(a, label, node_set, edges, opaque_reasons);
            }
        }
        Ty::Opaque { args, .. } => {
            for a in args {
                collect_strong_ty_edges(a, label, node_set, edges, opaque_reasons);
            }
        }
        Ty::Array(i) | Ty::Set(i) | Ty::Optional(i) => {
            collect_strong_ty_edges(i, label, node_set, edges, opaque_reasons);
        }
        Ty::Dict(k, v) => {
            collect_strong_ty_edges(k, label, node_set, edges, opaque_reasons);
            collect_strong_ty_edges(v, label, node_set, edges, opaque_reasons);
        }
        Ty::Result { ok, err } => {
            collect_strong_ty_edges(ok, label, node_set, edges, opaque_reasons);
            collect_strong_ty_edges(err, label, node_set, edges, opaque_reasons);
        }
        Ty::Tuple(fields) => {
            for f in fields {
                collect_strong_ty_edges(&f.ty, label, node_set, edges, opaque_reasons);
            }
        }
        // Existentials & closures may conceal cyclic objects conservatively (`guide/src/isolation-and-sending.md#value-sharing-with-send`).
        Ty::Existential { .. } => {
            opaque_reasons.push(format!("{label} (erased existential `any`)"));
        }
        Ty::Fn { .. } => {
            opaque_reasons.push(format!("{label} (closure value)"));
        }
        _ => {}
    }
}

fn tarjan_scc(nodes: &[DefId], edges: &HashMap<DefId, Vec<(DefId, String)>>) -> Vec<Vec<DefId>> {
    struct State {
        index: usize,
        indices: HashMap<DefId, usize>,
        lowlink: HashMap<DefId, usize>,
        on_stack: HashSet<DefId>,
        stack: Vec<DefId>,
        sccs: Vec<Vec<DefId>>,
    }

    fn strongconnect(v: DefId, edges: &HashMap<DefId, Vec<(DefId, String)>>, st: &mut State) {
        st.indices.insert(v, st.index);
        st.lowlink.insert(v, st.index);
        st.index += 1;
        st.stack.push(v);
        st.on_stack.insert(v);

        if let Some(neighs) = edges.get(&v) {
            for &(w, _) in neighs {
                if !st.indices.contains_key(&w) {
                    strongconnect(w, edges, st);
                    let lw = st.lowlink[&w];
                    let lv = st.lowlink[&v];
                    st.lowlink.insert(v, lv.min(lw));
                } else if st.on_stack.contains(&w) {
                    let iw = st.indices[&w];
                    let lv = st.lowlink[&v];
                    st.lowlink.insert(v, lv.min(iw));
                }
            }
        }

        if st.lowlink[&v] == st.indices[&v] {
            let mut scc = Vec::new();
            while let Some(w) = st.stack.pop() {
                st.on_stack.remove(&w);
                scc.push(w);
                if w == v {
                    break;
                }
            }
            st.sccs.push(scc);
        }
    }

    let mut st = State {
        index: 0,
        indices: HashMap::new(),
        lowlink: HashMap::new(),
        on_stack: HashSet::new(),
        stack: Vec::new(),
        sccs: Vec::new(),
    };

    for &n in nodes {
        if !st.indices.contains_key(&n) {
            strongconnect(n, edges, &mut st);
        }
    }
    st.sccs
}

fn eval_nominal_send(
    ctx: &SemaContext,
    def: DefId,
    current_send: &HashMap<DefId, bool>,
) -> (bool, Vec<usize>, Option<String>) {
    let mut cond_params = Vec::new();
    if let Some(s) = ctx.structs.get(&def) {
        let tp_indices: HashMap<crate::ids::TypeParamId, usize> = s
            .generics
            .iter()
            .enumerate()
            .map(|(i, g)| (g.id, i))
            .collect();
        for f in &s.fields {
            if let Err(reason) =
                check_field_ty_send(ctx, &f.ty, &tp_indices, current_send, &mut cond_params)
            {
                return (
                    false,
                    vec![],
                    Some(format!("field `{}.{}`: {reason}", s.name, f.name)),
                );
            }
        }
        cond_params.sort();
        cond_params.dedup();
        return (true, cond_params, None);
    }
    if let Some(e) = ctx.enums.get(&def) {
        let tp_indices: HashMap<crate::ids::TypeParamId, usize> = e
            .generics
            .iter()
            .enumerate()
            .map(|(i, g)| (g.id, i))
            .collect();
        for c in &e.cases {
            for pty in &c.payload {
                if let Err(reason) =
                    check_field_ty_send(ctx, pty, &tp_indices, current_send, &mut cond_params)
                {
                    return (
                        false,
                        vec![],
                        Some(format!("enum case `{}.{}`: {reason}", e.name, c.name)),
                    );
                }
            }
        }
        cond_params.sort();
        cond_params.dedup();
        return (true, cond_params, None);
    }
    (false, vec![], None)
}

fn check_field_ty_send(
    ctx: &SemaContext,
    ty: &Ty,
    tp_indices: &HashMap<crate::ids::TypeParamId, usize>,
    current_send: &HashMap<DefId, bool>,
    cond_params: &mut Vec<usize>,
) -> Result<(), String> {
    match ty {
        Ty::Error | Ty::Void | Ty::Never | Ty::Bool | Ty::Int(_) | Ty::Float64 | Ty::String => {
            Ok(())
        }
        Ty::Param { id, .. } => {
            if let Some(&idx) = tp_indices.get(id) {
                cond_params.push(idx);
                Ok(())
            } else {
                Err("unbounded generic type parameter".to_string())
            }
        }
        Ty::Fn { .. } => Err("unrestricted function type admits mutable captures".to_string()),
        Ty::Class { def, .. } => Err(format!("class `{}` is task-local", ctx.def_name(*def))),
        Ty::Existential { is_send, .. } => {
            if *is_send {
                Ok(())
            } else {
                Err("erased existential lacks `& Send`".to_string())
            }
        }
        Ty::Array(i) | Ty::Set(i) | Ty::Optional(i) => {
            check_field_ty_send(ctx, i, tp_indices, current_send, cond_params)
        }
        Ty::Dict(k, v) => {
            check_field_ty_send(ctx, k, tp_indices, current_send, cond_params)?;
            check_field_ty_send(ctx, v, tp_indices, current_send, cond_params)
        }
        Ty::Result { ok, err } => {
            check_field_ty_send(ctx, ok, tp_indices, current_send, cond_params)?;
            check_field_ty_send(ctx, err, tp_indices, current_send, cond_params)
        }
        Ty::Tuple(fields) => {
            for f in fields {
                check_field_ty_send(ctx, &f.ty, tp_indices, current_send, cond_params)?;
            }
            Ok(())
        }
        Ty::Struct { def, args } | Ty::Enum { def, args } => {
            if let Some(&ok) = current_send.get(def) {
                if !ok {
                    return Err(format!("`{}` is not `Send`", ctx.def_name(*def)));
                }
            } else if let Some(facts) = ctx.type_facts.get(def)
                && !facts.is_send
            {
                return Err(format!("`{}` is not `Send`", ctx.def_name(*def)));
            }
            for a in args {
                check_field_ty_send(ctx, a, tp_indices, current_send, cond_params)?;
            }
            Ok(())
        }
        Ty::Opaque { def, args } => {
            if let Some(o) = ctx.opaques.get(def) {
                if !o.facts.is_send {
                    return Err(format!("`{}` is not `Send`", o.name));
                }
                for &idx in &o.facts.send_conditional_params {
                    if let Some(a) = args.get(idx) {
                        check_field_ty_send(ctx, a, tp_indices, current_send, cond_params)?;
                    }
                }
                Ok(())
            } else {
                Err(format!(
                    "opaque type `{}` is not `Send`",
                    ctx.def_name(*def)
                ))
            }
        }
        _ => Err("cannot prove `Send`".to_string()),
    }
}

/// Validates module-level state rules (`guide/src/actors-locks-and-cleanup.md#module-level-state-rules`):
/// - Forbids module `var`.
/// - Restricts module `let` to `Send` compile-time constants OR direct `Atomic(...)` / `Service<State>()` constructors.
/// - Rejects module `Mutex`, classes, hidden `Mutex` in structs, and runtime/fallible/spawning initializers!
fn check_module_level_state(
    ctx: &SemaContext,
    hir_modules: &BTreeMap<ModuleId, HirModule>,
    bag: &mut DiagnosticBag,
) {
    let empty_where = WhereEnv::default();
    for hmod in hir_modules.values() {
        for ml in &hmod.module_lets {
            let info = &ctx.module_lets[&ml.def_id];
            if info.is_var {
                bag.emit(
                    Diagnostic::error(format!(
                        "module-level `var {}` is forbidden in Finch",
                        ml.name
                    ))
                    .with_code("E0402")
                    .with_primary_label(ml.span, "mutable module `var` is not allowed")
                    .with_help("use `let` with `Atomic(0)` or `Service<State>()`, or pass state explicitly"),
                );
                continue;
            }

            // Allowed form 1: direct `Atomic(const)` or `Service<State>()` constructor (`guide/src/actors-locks-and-cleanup.md#module-level-state-rules`)
            if is_direct_allowed_module_handle(&ml.init) {
                continue;
            }

            // Allowed form 2: `Send` compile-time constant expression!
            if ml.const_val.is_some() {
                if !ml.ty.is_error() && !is_ty_send(ctx, &ml.ty, &empty_where) {
                    bag.emit(
                        Diagnostic::error(format!(
                            "module-level `let {}` must be `Send`, found `{}`",
                            ml.name,
                            ctx.display_ty(&ml.ty)
                        ))
                        .with_code("E0403")
                        .with_primary_label(
                            ml.span,
                            "module bindings must be shareable across tasks",
                        ),
                    );
                }
                continue;
            }

            // Specific diagnostic for module `Mutex` or `Mutex` hidden in a struct!
            if ty_contains_def(ctx, &ml.ty, WellKnown::Mutex.def_id()) {
                bag.emit(
                    Diagnostic::error(format!(
                        "module-level `let {}` cannot store a `Mutex` (pass mutexes explicitly instead)",
                        ml.name
                    ))
                    .with_code("E0404")
                    .with_primary_label(ml.span, "module-scope `Mutex` is forbidden, even inside a struct")
                    .with_help("create the `Mutex` at startup and pass it explicitly, or use `Service<State>()`"),
                );
                continue;
            }

            if !ml.ty.is_error() && !is_ty_send(ctx, &ml.ty, &empty_where) {
                bag.emit(
                    Diagnostic::error(format!(
                        "module-level `let {}` cannot store task-local type `{}`",
                        ml.name,
                        ctx.display_ty(&ml.ty)
                    ))
                    .with_code("E0403")
                    .with_primary_label(
                        ml.span,
                        "classes and task-local values cannot live in module bindings",
                    )
                    .with_help(
                        "use `let handle = Service<State>()` and start the owner in `withScope`",
                    ),
                );
                continue;
            }

            // Otherwise initializer is a runtime call / non-constant expression -> reject!
            bag.emit(
                Diagnostic::error(format!(
                    "module-level `let {}` must be a compile-time constant, `Atomic(...)`, or `Service<State>()`",
                    ml.name
                ))
                .with_code("E0405")
                .with_primary_label(
                    ml.init.span,
                    "runtime expressions, I/O, fallible setup, and task creation are not allowed in module initializers",
                ),
            );
        }
    }
}

fn is_direct_allowed_module_handle(expr: &HirExpr) -> bool {
    match &expr.kind {
        HirExprKind::Call {
            target: CallTarget::Direct { def_id, .. },
            args,
            ..
        } => {
            if *def_id == WellKnown::Service.def_id() {
                return true;
            }
            if *def_id == WellKnown::Atomic.def_id() {
                return args.len() == 1
                    && matches!(
                        args[0].kind,
                        HirExprKind::IntLit { .. } | HirExprKind::Unary { .. }
                    );
            }
            false
        }
        _ => false,
    }
}

fn ty_contains_def(ctx: &SemaContext, ty: &Ty, target: DefId) -> bool {
    match ty {
        Ty::Opaque { def, args } => {
            *def == target || args.iter().any(|a| ty_contains_def(ctx, a, target))
        }
        Ty::Struct { def, args } => {
            *def == target
                || args.iter().any(|a| ty_contains_def(ctx, a, target))
                || ctx
                    .structs
                    .get(def)
                    .is_some_and(|s| s.fields.iter().any(|f| ty_contains_def(ctx, &f.ty, target)))
        }
        Ty::Enum { def, args } => {
            *def == target
                || args.iter().any(|a| ty_contains_def(ctx, a, target))
                || ctx.enums.get(def).is_some_and(|e| {
                    e.cases
                        .iter()
                        .any(|c| c.payload.iter().any(|p| ty_contains_def(ctx, p, target)))
                })
        }
        Ty::Array(i) | Ty::Set(i) | Ty::Optional(i) => ty_contains_def(ctx, i, target),
        Ty::Dict(k, v) => ty_contains_def(ctx, k, target) || ty_contains_def(ctx, v, target),
        Ty::Result { ok, err } => {
            ty_contains_def(ctx, ok, target) || ty_contains_def(ctx, err, target)
        }
        Ty::Tuple(fields) => fields.iter().any(|f| ty_contains_def(ctx, &f.ty, target)),
        _ => false,
    }
}

// ============================================================================
// Part 2: Region-Based CFG Isolation Dataflow (`guide/src/isolation-and-sending.md`, `guide/src/structs-and-classes.md#breaking-reference-cycles-with-weak-var`)
// ============================================================================

/// Region state at a program point for one function body.
#[derive(Debug, Clone, Default)]
struct RegionState {
    /// Union-find parent map over locals participating in non-Send regions.
    parent: HashMap<LocalId, LocalId>,
    /// Regions attached to caller / external task-local state (cannot be transferred).
    caller_attached: HashSet<LocalId>,
    /// Locals whose region has been transferred (`sending`) and are now unavailable:
    /// maps local -> (transfer_span, description_of_transfer).
    transferred: HashMap<LocalId, (Span, String)>,
    /// Active `onExit` captured locals that MUST remain alive through enclosing `scoped` cleanup!
    active_on_exit_locals: HashSet<LocalId>,
}

impl RegionState {
    fn find(&mut self, x: LocalId) -> LocalId {
        let Some(&p) = self.parent.get(&x) else {
            self.parent.insert(x, x);
            return x;
        };
        if p == x {
            return x;
        }
        let root = self.find(p);
        self.parent.insert(x, root);
        root
    }

    fn find_immut(&self, mut x: LocalId) -> LocalId {
        while let Some(&p) = self.parent.get(&x) {
            if p == x {
                break;
            }
            x = p;
        }
        x
    }

    fn merge(&mut self, a: LocalId, b: LocalId) {
        let ra = self.find(a);
        let rb = self.find(b);
        if ra == rb {
            return;
        }
        self.parent.insert(rb, ra);
        if self.caller_attached.remove(&rb) {
            self.caller_attached.insert(ra);
        }
    }

    fn all_in_region(&self, target: LocalId) -> Vec<LocalId> {
        let root = self.find_immut(target);
        let mut out: Vec<LocalId> = self
            .parent
            .keys()
            .copied()
            .filter(|&k| self.find_immut(k) == root)
            .collect();
        if !out.contains(&target) {
            out.push(target);
        }
        out
    }

    fn is_caller_attached(&self, x: LocalId) -> bool {
        let root = self.find_immut(x);
        self.caller_attached.contains(&root)
    }

    /// Rebinds `slot` to a fresh disconnected region (without reviving stale aliases!).
    fn reset_local_fresh(&mut self, slot: LocalId) {
        // Detach `slot` from old equivalence class by remapping any children of `slot`.
        let old_members = self.all_in_region(slot);
        let others: Vec<LocalId> = old_members.into_iter().filter(|&m| m != slot).collect();
        if let Some(&new_root) = others.first() {
            let was_attached = self.is_caller_attached(slot);
            for m in &others {
                self.parent.insert(*m, new_root);
            }
            if was_attached {
                self.caller_attached.insert(new_root);
            }
        }
        self.parent.insert(slot, slot);
        self.caller_attached.remove(&slot);
        self.transferred.remove(&slot);
    }

    /// Control-flow join: transitive closure of alias partitions + union of transferred sets!
    fn join(a: &Self, b: &Self) -> Self {
        let mut out = a.clone();
        // Merge every pair of locals in the same region in `b`.
        let mut b_groups: HashMap<LocalId, Vec<LocalId>> = HashMap::new();
        for &loc in b.parent.keys() {
            let root = b.find_immut(loc);
            b_groups.entry(root).or_default().push(loc);
        }
        for (root, members) in b_groups {
            let b_att = b.caller_attached.contains(&root);
            if let Some(&first) = members.first() {
                for &m in &members[1..] {
                    out.merge(first, m);
                }
                if b_att {
                    let r = out.find(first);
                    out.caller_attached.insert(r);
                }
            }
        }
        for (&loc, info) in &b.transferred {
            out.transferred.entry(loc).or_insert_with(|| info.clone());
        }
        out.active_on_exit_locals
            .extend(b.active_on_exit_locals.iter().copied());
        out
    }
}

/// Runs region-based isolation checking on every function body in `hir_modules`.
pub fn check_region_isolation(
    ctx: &SemaContext,
    hir_modules: &BTreeMap<ModuleId, HirModule>,
    bag: &mut DiagnosticBag,
) {
    for hmod in hir_modules.values() {
        for f in &hmod.functions {
            check_fn_isolation(ctx, f, bag);
        }
        for imp in &hmod.impls {
            for m in &imp.methods {
                check_fn_isolation(ctx, m, bag);
            }
        }
        for tr in &hmod.traits {
            for m in &tr.methods {
                check_fn_isolation(ctx, m, bag);
            }
        }
    }
}

fn check_fn_isolation(ctx: &SemaContext, func: &HirFunction, bag: &mut DiagnosticBag) {
    let Some(body) = &func.body else {
        return;
    };
    let where_env = WhereEnv::build(
        ctx,
        &func.generics,
        &func.where_predicates,
        func.span,
        &mut DiagnosticBag::new(),
    );
    let mut state = RegionState::default();

    // Parameters:
    // - `sending` parameters start DISCONNECTED (`!caller_attached`).
    // - Ordinary non-`Send` parameters start ATTACHED to caller (`caller_attached = true`).
    for loc in &func.locals {
        if (loc.is_param || loc.is_self) && !is_ty_send(ctx, &loc.ty, &where_env) {
            state.parent.insert(loc.id, loc.id);
            if !loc.is_sending {
                state.caller_attached.insert(loc.id);
            }
        }
    }

    let mut checker = RegionChecker {
        ctx,
        func,
        where_env,
        bag,
    };
    let tail_roots = checker.check_block(body, &mut state);
    if func.ret_sending
        && let Some(tail) = &body.tail_expr
        && checker.is_non_send(&tail.ty)
    {
        checker.transfer_roots(
            &tail_roots,
            tail.span,
            "returning `sending` value",
            &mut state,
        );
    }
}

struct RegionChecker<'a> {
    ctx: &'a SemaContext,
    func: &'a HirFunction,
    where_env: WhereEnv,
    bag: &'a mut DiagnosticBag,
}

impl<'a> RegionChecker<'a> {
    fn is_non_send(&self, ty: &Ty) -> bool {
        !ty.is_error() && !is_ty_send(self.ctx, ty, &self.where_env)
    }

    fn local_name(&self, loc: LocalId) -> String {
        self.func
            .locals
            .get(loc.index())
            .map(|l| l.name.clone())
            .unwrap_or_else(|| format!("{loc}"))
    }

    fn check_block(&mut self, blk: &HirBlock, state: &mut RegionState) -> Vec<LocalId> {
        for stmt in &blk.stmts {
            self.check_stmt(stmt, state);
        }
        if let Some(tail) = &blk.tail_expr {
            self.check_expr(tail, state)
        } else {
            vec![]
        }
    }

    fn check_stmt(&mut self, stmt: &HirStmt, state: &mut RegionState) {
        match &stmt.kind {
            HirStmtKind::Let { pattern, init } | HirStmtKind::Var { pattern, init } => {
                let rhs_roots = init
                    .as_ref()
                    .map(|e| self.check_expr(e, state))
                    .unwrap_or_default();
                let mut bound_locals = Vec::new();
                collect_pattern_locals(pattern, &mut bound_locals);
                for loc in bound_locals {
                    if self.is_non_send(&self.func.locals[loc.index()].ty) {
                        state.parent.insert(loc, loc);
                        for &r in &rhs_roots {
                            state.merge(loc, r);
                        }
                    }
                }
            }
            HirStmtKind::ParLet { local, init, .. } => {
                // `par let` child expression runs on a new task:
                // check its arguments and reject non-Send unless transferred via `sending`!
                let roots = self.check_expr(init, state);
                let init_ty = &self.func.locals[local.index()].ty;
                if self.is_non_send(init_ty) {
                    state.parent.insert(*local, *local);
                    for &r in &roots {
                        state.merge(*local, r);
                    }
                }
            }
            HirStmtKind::Assign { target, value, .. } => {
                let rhs_roots = self.check_expr(value, state);
                match target {
                    HirAssignTarget::Local(loc) => {
                        if self.is_non_send(&self.func.locals[loc.index()].ty) {
                            state.reset_local_fresh(*loc);
                            for &r in &rhs_roots {
                                state.merge(*loc, r);
                            }
                        }
                    }
                    HirAssignTarget::Field { receiver, .. } => {
                        // Storing into a field (including `weak var`! `guide/src/structs-and-classes.md#breaking-reference-cycles-with-weak-var`) merges
                        // the receiver's region with the stored value's region!
                        let rec_roots = self.check_expr(receiver, state);
                        for &rr in &rec_roots {
                            for &vr in &rhs_roots {
                                state.merge(rr, vr);
                            }
                        }
                    }
                    HirAssignTarget::Index {
                        receiver, index, ..
                    } => {
                        let rec_roots = self.check_expr(receiver, state);
                        let _ = self.check_expr(index, state);
                        for &rr in &rec_roots {
                            for &vr in &rhs_roots {
                                state.merge(rr, vr);
                            }
                        }
                    }
                    HirAssignTarget::Tuple(elems) => {
                        for e in elems {
                            if let HirAssignTarget::Local(loc) = e {
                                state.reset_local_fresh(*loc);
                                for &r in &rhs_roots {
                                    state.merge(*loc, r);
                                }
                            }
                        }
                    }
                    HirAssignTarget::Wildcard => {}
                }
            }
            HirStmtKind::Return(opt_expr) => {
                if let Some(expr) = opt_expr {
                    let roots = self.check_expr(expr, state);
                    if self.func.ret_sending && self.is_non_send(&expr.ty) {
                        self.transfer_roots(&roots, expr.span, "returning `sending` value", state);
                    }
                }
            }
            HirStmtKind::Guard {
                conditions,
                else_body,
            } => {
                let mut else_state = state.clone();
                for cond in conditions {
                    self.check_condition(cond, state);
                }
                self.check_block(else_body, &mut else_state);
            }
            HirStmtKind::While { conditions, body } => {
                // Iterate loop body twice to catch sending the same object across iterations (`guide/src/isolation-and-sending.md`)!
                let mut loop_state = state.clone();
                for _ in 0..2 {
                    let mut iter_state = loop_state.clone();
                    for cond in conditions {
                        self.check_condition(cond, &mut iter_state);
                    }
                    self.check_block(body, &mut iter_state);
                    let joined = RegionState::join(&loop_state, &iter_state);
                    if joined.transferred.len() == loop_state.transferred.len()
                        && joined.parent == loop_state.parent
                    {
                        loop_state = joined;
                        break;
                    }
                    loop_state = joined;
                }
                *state = loop_state;
            }
            HirStmtKind::For {
                pattern,
                iterable,
                body,
                ..
            } => {
                let _ = self.check_expr(iterable, state);
                let mut loop_state = state.clone();
                let mut bound = Vec::new();
                collect_pattern_locals(pattern, &mut bound);
                for _ in 0..2 {
                    let mut iter_state = loop_state.clone();
                    for &loc in &bound {
                        iter_state.reset_local_fresh(loc);
                    }
                    self.check_block(body, &mut iter_state);
                    let joined = RegionState::join(&loop_state, &iter_state);
                    if joined.transferred.len() == loop_state.transferred.len()
                        && joined.parent == loop_state.parent
                    {
                        loop_state = joined;
                        break;
                    }
                    loop_state = joined;
                }
                *state = loop_state;
            }
            HirStmtKind::Expr(expr) => {
                let _ = self.check_expr(expr, state);
            }
            HirStmtKind::Break | HirStmtKind::Continue => {}
        }
    }

    fn check_condition(&mut self, cond: &HirCondition, state: &mut RegionState) {
        match cond {
            HirCondition::Expr(e) => {
                let _ = self.check_expr(e, state);
            }
            HirCondition::Let { local, value } => {
                let roots = self.check_expr(value, state);
                if self.is_non_send(&self.func.locals[local.index()].ty) {
                    state.parent.insert(*local, *local);
                    for &r in &roots {
                        state.merge(*local, r);
                    }
                }
            }
            HirCondition::Case { pattern, value } => {
                let roots = self.check_expr(value, state);
                let mut bound = Vec::new();
                collect_pattern_locals(pattern, &mut bound);
                for loc in bound {
                    if self.is_non_send(&self.func.locals[loc.index()].ty) {
                        state.parent.insert(loc, loc);
                        for &r in &roots {
                            state.merge(loc, r);
                        }
                    }
                }
            }
        }
    }

    /// Evaluates `expr`, checking that no transferred (unavailable) local is read,
    /// performing any `sending` transfers, and returning the set of non-Send region roots
    /// reachable from the result value!
    fn check_expr(&mut self, expr: &HirExpr, state: &mut RegionState) -> Vec<LocalId> {
        match &expr.kind {
            HirExprKind::Local(loc) => {
                if let Some((t_span, t_desc)) = state.transferred.get(loc).cloned() {
                    let name = self.local_name(*loc);
                    self.bag.emit(
                        Diagnostic::error(format!(
                            "cannot use `{name}` after its region was transferred via `sending`"
                        ))
                        .with_code("E0410")
                        .with_primary_label(
                            expr.span,
                            format!("use of `{name}` after exclusive transfer"),
                        )
                        .with_secondary_label(
                            t_span,
                            format!("region transferred here ({t_desc})"),
                        ),
                    );
                }
                if self.is_non_send(&expr.ty) {
                    vec![*loc]
                } else {
                    vec![]
                }
            }
            HirExprKind::FieldAccess { receiver, .. }
            | HirExprKind::ComputedPropAccess { receiver, .. }
            | HirExprKind::TupleIndex { receiver, .. }
            | HirExprKind::OptionalChainField { receiver, .. }
            | HirExprKind::OptionalChainTupleIndex { receiver, .. }
            | HirExprKind::Unary {
                operand: receiver, ..
            }
            | HirExprKind::Propagate(receiver)
            | HirExprKind::ForceUnwrap(receiver)
            | HirExprKind::Expect { expr: receiver, .. }
            | HirExprKind::BoxExistential {
                inner: receiver, ..
            } => {
                let roots = self.check_expr(receiver, state);
                if self.is_non_send(&expr.ty) {
                    roots
                } else {
                    vec![]
                }
            }
            HirExprKind::Binary { lhs, rhs, .. } => {
                let mut roots = self.check_expr(lhs, state);
                roots.extend(self.check_expr(rhs, state));
                if self.is_non_send(&expr.ty) {
                    roots
                } else {
                    vec![]
                }
            }
            HirExprKind::Index {
                receiver, index, ..
            } => {
                let roots = self.check_expr(receiver, state);
                let _ = self.check_expr(index, state);
                if self.is_non_send(&expr.ty) {
                    roots
                } else {
                    vec![]
                }
            }
            HirExprKind::Tuple(elems) | HirExprKind::ArrayLit(elems) => {
                let mut roots = Vec::new();
                for e in elems {
                    roots.extend(self.check_expr(e, state));
                }
                merge_root_slice(&roots, state);
                if self.is_non_send(&expr.ty) {
                    roots
                } else {
                    vec![]
                }
            }
            HirExprKind::DictLit(pairs) => {
                let mut roots = Vec::new();
                for (k, v) in pairs {
                    roots.extend(self.check_expr(k, state));
                    roots.extend(self.check_expr(v, state));
                }
                merge_root_slice(&roots, state);
                if self.is_non_send(&expr.ty) {
                    roots
                } else {
                    vec![]
                }
            }
            HirExprKind::InterpolatedString(parts) => {
                for p in parts {
                    if let crate::hir::HirStringPart::Expr(e) = p {
                        let _ = self.check_expr(e, state);
                    }
                }
                vec![]
            }
            HirExprKind::FuncRef { receiver, .. } => {
                if let Some(r) = receiver {
                    self.check_expr(r, state)
                } else {
                    vec![]
                }
            }
            HirExprKind::Call {
                callee,
                receiver,
                target,
                args,
            } => {
                // Special handling for prelude `scoped` so `onExit:` captures are protected
                // against `sending` transfers inside the `scoped` body (`guide/src/functions-and-closures.md#closures`, `guide/src/isolation-and-sending.md`)!
                let is_prelude_scoped = matches!(
                    target,
                    CallTarget::Direct { def_id, .. }
                        if *def_id == WellKnown::Scoped.def_id()
                            || *def_id == WellKnown::ScopedAcquire.def_id()
                );
                if is_prelude_scoped
                    && args.len() >= 2
                    && let Some(on_exit_arg) = args.last()
                {
                    let mut protected = Vec::new();
                    if let HirExprKind::Closure { captures, .. } = &on_exit_arg.kind {
                        for cap in captures {
                            if self.is_non_send(&cap.ty) {
                                protected.push(cap.local);
                            }
                        }
                    }
                    let prev_active = state.active_on_exit_locals.clone();
                    state.active_on_exit_locals.extend(protected);
                    let mut roots = Vec::new();
                    for a in args {
                        roots.extend(self.check_expr(a, state));
                    }
                    state.active_on_exit_locals = prev_active;
                    return if self.is_non_send(&expr.ty) {
                        roots
                    } else {
                        vec![]
                    };
                }

                let mut all_arg_roots = Vec::new();
                let mut non_sending_with_spans: Vec<(LocalId, Span)> = Vec::new();
                if let Some(c) = callee {
                    let c_roots = self.check_expr(c, state);
                    for &root in &c_roots {
                        non_sending_with_spans.push((root, c.span));
                    }
                    all_arg_roots.extend(c_roots);
                }
                if let Some(r) = receiver {
                    let r_roots = self.check_expr(r, state);
                    for &root in &r_roots {
                        non_sending_with_spans.push((root, r.span));
                    }
                    all_arg_roots.extend(r_roots);
                }

                // Determine which parameter indices are `sending`!
                let sending_flags: Vec<bool> = match target {
                    CallTarget::Direct { def_id, .. }
                    | CallTarget::TraitConformance {
                        method_def: def_id, ..
                    }
                    | CallTarget::GenericTrait {
                        method_def: def_id, ..
                    }
                    | CallTarget::ExistentialWitness {
                        method_def: def_id, ..
                    } => self
                        .ctx
                        .funcs
                        .get(def_id)
                        .map(|f| f.params.iter().map(|p| p.is_sending).collect())
                        .unwrap_or_default(),
                    CallTarget::Indirect => callee
                        .as_ref()
                        .and_then(|c| match &c.ty {
                            Ty::Fn { param_sending, .. } => Some(param_sending.clone()),
                            _ => None,
                        })
                        .unwrap_or_default(),
                    _ => Vec::new(),
                };

                let mut per_arg_roots = Vec::with_capacity(args.len());
                for a in args {
                    per_arg_roots.push(self.check_expr(a, state));
                }

                // Check for overlapping arguments when one or more is `sending`!
                let mut sent_regions: HashSet<LocalId> = HashSet::new();
                for (i, roots) in per_arg_roots.iter().enumerate() {
                    let is_sending = sending_flags.get(i).copied().unwrap_or(false);
                    if is_sending && self.is_non_send(&args[i].ty) {
                        for &r in roots {
                            let rep = state.find(r);
                            if !sent_regions.insert(rep) {
                                self.bag.emit(
                                    Diagnostic::error(
                                        "overlapping arguments cannot transfer the same region twice in one call",
                                    )
                                    .with_code("E0411")
                                    .with_primary_label(args[i].span, "aliases an already-transferred argument in this call"),
                                );
                            }
                        }
                        self.transfer_roots(
                            roots,
                            args[i].span,
                            "passed to `sending` parameter",
                            state,
                        );
                    } else {
                        for &r in roots {
                            non_sending_with_spans.push((r, args[i].span));
                        }
                        all_arg_roots.extend(roots.iter().copied());
                    }
                }

                // Also reject overlap between any `sending` argument and any non-`sending` argument
                // or receiver in the same call (`guide/src/isolation-and-sending.md#reading-compiler-isolation-diagnostics`)!
                if !sent_regions.is_empty() {
                    let mut reported_overlap = HashSet::new();
                    for (r, arg_span) in non_sending_with_spans {
                        let rep = state.find(r);
                        if sent_regions.contains(&rep) && reported_overlap.insert((rep, arg_span)) {
                            self.bag.emit(
                                Diagnostic::error(
                                    "overlapping arguments cannot access an alias of a region being transferred via `sending` in the same call",
                                )
                                .with_code("E0411")
                                .with_primary_label(
                                    arg_span,
                                    "aliases a `sending` argument in this call",
                                ),
                            );
                        }
                    }
                }

                // Merge regions of aggregate constructors (`StructInit`, `ClassInit`, `EnumVariant`, `StructCopy`)
                // and conservatively connect non-`sending` non-Send arguments to opaque call results.
                merge_root_slice(&all_arg_roots, state);

                if self.is_non_send(&expr.ty) {
                    all_arg_roots
                } else {
                    vec![]
                }
            }
            HirExprKind::OptionalChainCall { receiver, args, .. } => {
                let mut roots = self.check_expr(receiver, state);
                for a in args {
                    roots.extend(self.check_expr(a, state));
                }
                if self.is_non_send(&expr.ty) {
                    roots
                } else {
                    vec![]
                }
            }
            HirExprKind::Closure { captures, body, .. } => {
                let mut cap_roots = Vec::new();
                for cap in captures {
                    if let Some((t_span, t_desc)) = state.transferred.get(&cap.local).cloned() {
                        self.bag.emit(
                            Diagnostic::error(format!(
                                "closure captures `{}` after its region was transferred via `sending`",
                                cap.name
                            ))
                            .with_code("E0410")
                            .with_primary_label(cap.span, "captured after transfer")
                            .with_secondary_label(t_span, format!("transferred here ({t_desc})")),
                        );
                    }
                    if self.is_non_send(&cap.ty) {
                        cap_roots.push(cap.local);
                    }
                }
                merge_root_slice(&cap_roots, state);
                // Check closure body on a forked state; if closure transfers a captured outer local,
                // propagate that transfer back to the enclosing state!
                let mut inner_state = state.clone();
                self.check_block(body, &mut inner_state);
                for cap in captures {
                    if let Some(info) = inner_state.transferred.get(&cap.local) {
                        for alias in state.all_in_region(cap.local) {
                            state.transferred.insert(alias, info.clone());
                        }
                    }
                }
                cap_roots
            }
            HirExprKind::Block(b) => {
                let roots = self.check_block(b, state);
                if self.is_non_send(&expr.ty) {
                    roots
                } else {
                    vec![]
                }
            }
            HirExprKind::If {
                conditions,
                then_branch,
                else_branch,
            } => {
                let mut then_state = state.clone();
                let mut else_state = state.clone();
                for c in conditions {
                    self.check_condition(c, &mut then_state);
                    if let HirCondition::Expr(e) = c {
                        let _ = self.check_expr(e, &mut else_state);
                    }
                }
                let mut roots = self.check_block(then_branch, &mut then_state);
                if let Some(eb) = else_branch {
                    roots.extend(self.check_expr(eb, &mut else_state));
                }
                *state = RegionState::join(&then_state, &else_state);
                if self.is_non_send(&expr.ty) {
                    roots
                } else {
                    vec![]
                }
            }
            HirExprKind::Match { subject, arms } => {
                let subj_roots = self.check_expr(subject, state);
                let mut joined: Option<RegionState> = None;
                let mut out_roots = Vec::new();
                for arm in arms {
                    let mut arm_state = state.clone();
                    let mut bound = Vec::new();
                    collect_pattern_locals(&arm.pattern, &mut bound);
                    for loc in bound {
                        if self.is_non_send(&self.func.locals[loc.index()].ty) {
                            arm_state.parent.insert(loc, loc);
                            for &r in &subj_roots {
                                arm_state.merge(loc, r);
                            }
                        }
                    }
                    if let Some(g) = &arm.guard {
                        let _ = self.check_expr(g, &mut arm_state);
                    }
                    out_roots.extend(self.check_expr(&arm.body, &mut arm_state));
                    joined = Some(match joined {
                        None => arm_state,
                        Some(prev) => RegionState::join(&prev, &arm_state),
                    });
                }
                if let Some(j) = joined {
                    *state = j;
                }
                if self.is_non_send(&expr.ty) {
                    out_roots
                } else {
                    vec![]
                }
            }
            HirExprKind::IntLit { .. }
            | HirExprKind::FloatLit(_)
            | HirExprKind::BoolLit(_)
            | HirExprKind::NilLit
            | HirExprKind::StringLit(_)
            | HirExprKind::ModuleLet(_)
            | HirExprKind::EnumUnit { .. }
            | HirExprKind::Error => vec![],
        }
    }

    fn transfer_roots(
        &mut self,
        roots: &[LocalId],
        span: Span,
        desc: &str,
        state: &mut RegionState,
    ) {
        for &r in roots {
            if state.is_caller_attached(r) {
                let name = self.local_name(r);
                self.bag.emit(
                    Diagnostic::error(format!(
                        "cannot transfer `{name}` via `sending`: region is attached to caller or external aliases"
                    ))
                    .with_code("E0412")
                    .with_primary_label(span, "transfer requires a disconnected region")
                    .with_help("mark the incoming parameter as `sending` or construct a fresh disconnected value"),
                );
            }
            let aliases = state.all_in_region(r);
            for &alias in &aliases {
                if state.active_on_exit_locals.contains(&alias) {
                    let aname = self.local_name(alias);
                    self.bag.emit(
                        Diagnostic::error(format!(
                            "cannot transfer `{aname}` via `sending` while an enclosing `onExit:` action still needs it"
                        ))
                        .with_code("E0413")
                        .with_primary_label(span, "transferred while still captured by `onExit:`"),
                    );
                }
                state.transferred.insert(alias, (span, desc.to_string()));
            }
        }
    }
}

fn merge_root_slice(roots: &[LocalId], state: &mut RegionState) {
    if let Some(&first) = roots.first() {
        for &r in &roots[1..] {
            state.merge(first, r);
        }
    }
}

fn collect_pattern_locals(pat: &HirPattern, out: &mut Vec<LocalId>) {
    match &pat.kind {
        HirPatternKind::Binding(loc) => out.push(*loc),
        HirPatternKind::Tuple(elems)
        | HirPatternKind::EnumCase { args: elems, .. }
        | HirPatternKind::Or(elems) => {
            for e in elems {
                collect_pattern_locals(e, out);
            }
        }
        HirPatternKind::Wildcard | HirPatternKind::Literal(_) | HirPatternKind::Error => {}
    }
}
