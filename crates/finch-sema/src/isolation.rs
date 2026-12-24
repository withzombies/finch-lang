//! Derived `Send` facts, strong reference cycle reachability (`can_cycle` / `reaches_cycle`),
//! module-level state validation (`guide/src/actors-locks-and-cleanup.md#module-level-state-rules`), and region-based CFG isolation
//! dataflow for caller-side `move` transfers (`guide/src/isolation-and-sending.md`, `guide/src/isolation-and-sending.md#value-sharing-with-send`, `guide/src/structs-and-classes.md#breaking-reference-cycles-with-weak-var`).

use std::collections::{BTreeMap, HashMap, HashSet};

use finch_diagnostics::{Diagnostic, DiagnosticBag};

use crate::assoc::WhereEnv;
use crate::collect::{ConstantError, FieldInfo, SemaContext};
use crate::hir::{HirModule, TypeFacts};
use crate::ids::{DefId, ModuleId, WellKnown};
use crate::traits::is_ty_send;
use crate::ty::Ty;

mod cycles;
mod storage;
pub use cycles::StorageCycles;
pub(crate) use storage::{StoredFields, has_unbounded_drop, ty_has_drop};

// ============================================================================
// Part 1: Derived `Send`, Cycle Facts, `Drop` Acyclicity & Module State
// ============================================================================

/// Computes `TypeFacts` (`is_send`, `can_cycle`, `reaches_cycle`, `has_drop`) for all
/// nominal user types via strongly connected components over strong storage edges (excluding `weak var`),
/// validates `Drop` acyclicity, and checks module-level state rules (`guide/src/actors-locks-and-cleanup.md#module-level-state-rules`).
pub fn derive_type_facts_and_check_module_state(
    ctx: &mut SemaContext,
    hir_modules: &BTreeMap<ModuleId, HirModule>,
    bag: &mut DiagnosticBag,
) {
    // 1. Collect all source nominal types (structs, classes, enums).
    // External `.meta` types already carry precomputed `TypeFacts` in `ctx.type_facts`.
    let mut nodes: Vec<DefId> = Vec::new();
    for (&sid, s) in &ctx.structs {
        if !ctx.external_module_ids.contains(&s.module_id) {
            nodes.push(sid);
        }
    }
    for (&cid, c) in &ctx.classes {
        if !ctx.external_module_ids.contains(&c.module_id) {
            nodes.push(cid);
        }
    }
    for (&eid, e) in &ctx.enums {
        if eid.raw() >= WellKnown::FIRST_USER_DEF && !ctx.external_module_ids.contains(&e.module_id)
        {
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
        for f in strong_fields(ctx.stored_fields(def)) {
            collect_strong_ty_edges(
                ctx,
                &f.ty,
                &f.name,
                &node_set,
                &mut edges,
                &mut opaque_reasons,
            );
        }
        if let Some(e) = ctx.enums.get(&def) {
            for case in &e.cases {
                for pty in &case.payload {
                    collect_strong_ty_edges(
                        ctx,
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

    // 3. Find both explicit cycles and possible erased back-edges.
    let cycles = StorageCycles::analyze(
        &nodes,
        |id| strong_edges[&id].iter().map(|(child, _)| *child),
        |id| ctx.classes.contains_key(&id),
        |id| direct_opaque_cycle.contains_key(&id),
    );

    // 4. Preserve the shortest diagnostic path, including its field labels.
    let cycle_path = |ctx: &SemaContext, mut id| {
        let mut path = Vec::new();
        if cycles.reaches_cycle(id) {
            while let Some(child) = cycles.next(id) {
                if let Some((_, field)) = strong_edges[&id].iter().find(|(to, _)| *to == child) {
                    path.push(format!("{}.{field}", ctx.def_name(id)));
                }
                id = child;
            }
            if let Some(reasons) = direct_opaque_cycle.get(&id) {
                path.extend(reasons.iter().cloned());
            } else {
                path.push(ctx.def_name(id));
            }
        }
        path
    };

    // 5. Identify which classes implement `WellKnown::Drop`.
    let drop_classes: HashSet<DefId> = ctx
        .conformances
        .iter()
        .filter(|c| c.trait_def == WellKnown::Drop.def_id())
        .filter_map(|c| c.target_ty.nominal_def())
        .collect();

    // 6. Derive `Send` for every user nominal type (`guide/src/isolation-and-sending.md#value-sharing-with-send`).
    let cursor_nominals: HashSet<DefId> = ctx
        .impls
        .values()
        .filter(|imp| imp.trait_def == Some(WellKnown::Cursor.def_id()))
        .filter_map(|imp| imp.target_nominal)
        .collect();

    let mut is_send_map: HashMap<DefId, bool> = HashMap::new();
    let mut send_cond_map: HashMap<DefId, Vec<usize>> = HashMap::new();
    let mut non_send_reason: HashMap<DefId, Option<String>> = HashMap::new();

    // Sharing is a greatest fixed point. An isolated handle stops the walk.
    // All other references require immutable storage and shareable contents.
    for &u in &nodes {
        let reason = ctx.classes.get(&u).and_then(|class| {
            match reference_sharing(
                class.is_actor,
                class
                    .fields
                    .iter()
                    .map(|f| (f.name.as_str(), f.is_var, f.is_weak)),
                || cursor_nominals.contains(&class.def_id),
            ) {
                ReferenceSharing::Mutable(field) => Some(format!(
                    "class `{}` has mutable field `{}`",
                    class.name, field
                )),
                ReferenceSharing::Cursor => Some("a traversal cursor is task-local".to_string()),
                ReferenceSharing::Isolated | ReferenceSharing::CheckFields => None,
            }
        });
        is_send_map.insert(u, reason.is_none());
        non_send_reason.insert(u, reason);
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

    // Derive structural per-def transferability (`can_transfer`) and non-phantom
    // parameter indices (`transfer_conditional_params`): a private class with mutable
    // fields can transfer under exclusive `move` unless the nominal definition itself
    // implements `Cursor` or embeds non-transferable storage, treating its own stored
    // generic parameters as conditionally transferable.
    let mut can_transfer_map: HashMap<DefId, bool> = nodes
        .iter()
        .map(|&u| (u, !cursor_nominals.contains(&u)))
        .collect();
    let mut transfer_cond_map: HashMap<DefId, Vec<usize>> = nodes
        .iter()
        .map(|&u| (u, (0..ctx.nominal_generics(u).len()).collect()))
        .collect();
    loop {
        let mut changed = false;
        for &u in &nodes {
            if !can_transfer_map.get(&u).copied().unwrap_or(false) {
                continue;
            }
            let (ok, conds) = eval_nominal_transfer(
                ctx,
                u,
                &can_transfer_map,
                &transfer_cond_map,
                &is_send_map,
                &send_cond_map,
            );
            if !ok {
                can_transfer_map.insert(u, false);
                transfer_cond_map.remove(&u);
                changed = true;
            } else if transfer_cond_map.get(&u) != Some(&conds) {
                transfer_cond_map.insert(u, conds);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    // 7. Store finalized `TypeFacts` and transfer parameter indices in `ctx`.
    for &u in &nodes {
        if let Some(conds) = transfer_cond_map.remove(&u) {
            ctx.transfer_conditional_params.insert(u, conds);
        }
        ctx.type_facts.insert(
            u,
            TypeFacts {
                is_actor: ctx.classes.get(&u).is_some_and(|c| c.is_actor),
                can_transfer: can_transfer_map.get(&u).copied().unwrap_or(false),
                is_send: is_send_map.get(&u).copied().unwrap_or(false),
                send_conditional_params: send_cond_map.remove(&u).unwrap_or_default(),
                can_cycle: cycles.can_cycle(u),
                reaches_cycle: cycles.reaches_cycle(u),
                has_drop: drop_classes.contains(&u),
                non_send_reason: non_send_reason.remove(&u).flatten(),
                cycle_path: cycle_path(ctx, u),
            },
        );
    }

    // 8. The nominal graph alone cannot prove a specialized Drop impl safe.
    storage::check_drop_acyclicity(ctx, bag);

    // 9. Validate module-level state rules (`guide/src/actors-locks-and-cleanup.md#module-level-state-rules`)!
    check_module_level_state(ctx, hir_modules, bag);
}

/// The nominal cycle graph and the specialized Drop walk must agree on
/// which fields keep their targets alive. A mutable field can still be strong.
pub(crate) fn strong_fields(fields: &[FieldInfo]) -> impl Iterator<Item = &FieldInfo> {
    fields.iter().filter(|field| !field.is_weak)
}

fn collect_strong_ty_edges(
    ctx: &SemaContext,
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
            } else if ctx.type_facts.get(def).is_some_and(|f| f.reaches_cycle) {
                opaque_reasons.push(format!("{label} ({})", ctx.def_name(*def)));
            }
            for a in args {
                collect_strong_ty_edges(ctx, a, label, node_set, edges, opaque_reasons);
            }
        }
        Ty::Opaque { def, args } => {
            if ctx.type_facts.get(def).is_some_and(|f| f.reaches_cycle) {
                opaque_reasons.push(format!("{label} ({})", ctx.def_name(*def)));
            }
            for a in args {
                collect_strong_ty_edges(ctx, a, label, node_set, edges, opaque_reasons);
            }
        }
        Ty::Array(i) | Ty::Set(i) | Ty::Optional(i) => {
            collect_strong_ty_edges(ctx, i, label, node_set, edges, opaque_reasons);
        }
        Ty::Dict(k, v) => {
            collect_strong_ty_edges(ctx, k, label, node_set, edges, opaque_reasons);
            collect_strong_ty_edges(ctx, v, label, node_set, edges, opaque_reasons);
        }
        Ty::Result { ok, err } => {
            collect_strong_ty_edges(ctx, ok, label, node_set, edges, opaque_reasons);
            collect_strong_ty_edges(ctx, err, label, node_set, edges, opaque_reasons);
        }
        Ty::Tuple(fields) => {
            for f in fields {
                collect_strong_ty_edges(ctx, &f.ty, label, node_set, edges, opaque_reasons);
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

/// Both early trait checks and the fixed point use the same storage rule.
/// Only an ordinary class with fixed fields needs a recursive payload check.
pub(crate) enum ReferenceSharing<'a> {
    Isolated,
    CheckFields,
    Mutable(&'a str),
    Cursor,
}

impl ReferenceSharing<'_> {
    pub(crate) fn allows(self, fields_are_send: impl FnOnce() -> bool) -> bool {
        match self {
            Self::Isolated => true,
            Self::CheckFields => fields_are_send(),
            Self::Mutable(_) | Self::Cursor => false,
        }
    }
}

pub(crate) fn reference_sharing<'a>(
    is_actor: bool,
    fields: impl IntoIterator<Item = (&'a str, bool, bool)>,
    is_cursor: impl FnOnce() -> bool,
) -> ReferenceSharing<'a> {
    if is_actor {
        return ReferenceSharing::Isolated;
    }
    for (name, is_var, is_weak) in fields {
        if is_var || is_weak {
            return ReferenceSharing::Mutable(name);
        }
    }
    if is_cursor() {
        ReferenceSharing::Cursor
    } else {
        ReferenceSharing::CheckFields
    }
}

pub(crate) fn class_sharing<'a>(
    ctx: &SemaContext,
    class: &'a crate::collect::ClassInfo,
) -> ReferenceSharing<'a> {
    reference_sharing(
        class.is_actor,
        class
            .fields
            .iter()
            .map(|f| (f.name.as_str(), f.is_var, f.is_weak)),
        || {
            ctx.impls.values().any(|imp| {
                imp.trait_def == Some(WellKnown::Cursor.def_id())
                    && imp.target_nominal == Some(class.def_id)
            })
        },
    )
}

fn eval_nominal_send(
    ctx: &SemaContext,
    def: DefId,
    current_send: &HashMap<DefId, bool>,
) -> (bool, Vec<usize>, Option<String>) {
    let mut cond_params = Vec::new();
    let storage = if let Some(c) = ctx.classes.get(&def) {
        if c.is_actor {
            return (true, vec![], None);
        }
        Some((&c.name, &c.generics, &c.fields))
    } else {
        ctx.structs
            .get(&def)
            .map(|s| (&s.name, &s.generics, &s.fields))
    };
    if let Some((name, generics, fields)) = storage {
        let tp_indices: HashMap<crate::ids::TypeParamId, usize> = generics
            .iter()
            .enumerate()
            .map(|(i, g)| (g.id, i))
            .collect();
        for f in fields {
            if let Err(reason) =
                check_field_ty_send(ctx, &f.ty, &tp_indices, current_send, &mut cond_params)
            {
                return (
                    false,
                    vec![],
                    Some(format!("field `{name}.{}`: {reason}", f.name)),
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
        Ty::Fn { is_send: true, .. } => Ok(()),
        Ty::Fn { .. } => Err("unrestricted function type admits mutable captures".to_string()),
        Ty::Class { .. } if ctx.is_actor(ty) => Ok(()),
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
        Ty::Class { def, args } | Ty::Struct { def, args } | Ty::Enum { def, args } => {
            if let Some(&ok) = current_send.get(def) {
                if !ok {
                    return Err(format!("`{}` is not `Send`", ctx.def_name(*def)));
                }
                for a in args {
                    check_field_ty_send(ctx, a, tp_indices, current_send, cond_params)?;
                }
            } else if let Some(facts) = ctx.type_facts.get(def) {
                if !facts.is_send {
                    return Err(format!("`{}` is not `Send`", ctx.def_name(*def)));
                }
                for &idx in &facts.send_conditional_params {
                    if let Some(a) = args.get(idx) {
                        check_field_ty_send(ctx, a, tp_indices, current_send, cond_params)?;
                    }
                }
            } else {
                for a in args {
                    check_field_ty_send(ctx, a, tp_indices, current_send, cond_params)?;
                }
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
        Ty::AssocProj { assoc_name, .. } => {
            // The trait's own declaration holds for every implementation.
            let env = WhereEnv::default();
            match env.normalize(ctx, ty) {
                known if !matches!(known, Ty::AssocProj { .. }) => {
                    check_field_ty_send(ctx, &known, tp_indices, current_send, cond_params)
                }
                open if env.has_bound(ctx, &open, WellKnown::Send.def_id()) => Ok(()),
                _ => Err(format!(
                    "associated type `{assoc_name}` is not declared `Send`"
                )),
            }
        }
        _ => Err("cannot prove `Send`".to_string()),
    }
}

struct TransferEvalEnv<'a> {
    ctx: &'a SemaContext,
    tp_indices: HashMap<crate::ids::TypeParamId, usize>,
    current_transfer: &'a HashMap<DefId, bool>,
    transfer_cond_map: &'a HashMap<DefId, Vec<usize>>,
    is_send_map: &'a HashMap<DefId, bool>,
    send_cond_map: &'a HashMap<DefId, Vec<usize>>,
}

fn eval_nominal_transfer(
    ctx: &SemaContext,
    def: DefId,
    current_transfer: &HashMap<DefId, bool>,
    transfer_cond_map: &HashMap<DefId, Vec<usize>>,
    is_send_map: &HashMap<DefId, bool>,
    send_cond_map: &HashMap<DefId, Vec<usize>>,
) -> (bool, Vec<usize>) {
    let mut cond_params = Vec::new();
    let storage = if let Some(c) = ctx.classes.get(&def) {
        if c.is_actor {
            return (true, vec![]);
        }
        Some((&c.generics, &c.fields))
    } else {
        ctx.structs.get(&def).map(|s| (&s.generics, &s.fields))
    };
    if let Some((generics, fields)) = storage {
        let env = TransferEvalEnv {
            ctx,
            tp_indices: generics
                .iter()
                .enumerate()
                .map(|(i, g)| (g.id, i))
                .collect(),
            current_transfer,
            transfer_cond_map,
            is_send_map,
            send_cond_map,
        };
        for f in fields {
            if !check_field_ty_transfer(&env, &f.ty, &mut cond_params) {
                return (false, vec![]);
            }
        }
        cond_params.sort_unstable();
        cond_params.dedup();
        return (true, cond_params);
    }
    if let Some(e) = ctx.enums.get(&def) {
        let env = TransferEvalEnv {
            ctx,
            tp_indices: e
                .generics
                .iter()
                .enumerate()
                .map(|(i, g)| (g.id, i))
                .collect(),
            current_transfer,
            transfer_cond_map,
            is_send_map,
            send_cond_map,
        };
        for c in &e.cases {
            for pty in &c.payload {
                if !check_field_ty_transfer(&env, pty, &mut cond_params) {
                    return (false, vec![]);
                }
            }
        }
        cond_params.sort_unstable();
        cond_params.dedup();
        return (true, cond_params);
    }
    (false, vec![])
}

fn check_field_ty_transfer(
    env: &TransferEvalEnv<'_>,
    ty: &Ty,
    cond_params: &mut Vec<usize>,
) -> bool {
    let ctx = env.ctx;
    match ty {
        Ty::Error | Ty::Void | Ty::Never | Ty::Bool | Ty::Int(_) | Ty::Float64 | Ty::String => true,
        Ty::Param { id, .. } => {
            if let Some(&idx) = env.tp_indices.get(id) {
                cond_params.push(idx);
                true
            } else {
                false
            }
        }
        Ty::Fn { is_send, .. } | Ty::Existential { is_send, .. } => *is_send,
        Ty::Class { .. } if ctx.is_actor(ty) => true,
        Ty::Array(i) | Ty::Set(i) | Ty::Optional(i) => check_field_ty_transfer(env, i, cond_params),
        Ty::Dict(k, v) | Ty::Result { ok: k, err: v } => {
            check_field_ty_transfer(env, k, cond_params)
                && check_field_ty_transfer(env, v, cond_params)
        }
        Ty::Tuple(fields) => fields
            .iter()
            .all(|f| check_field_ty_transfer(env, &f.ty, cond_params)),
        Ty::Class { def, args } | Ty::Struct { def, args } | Ty::Enum { def, args } => {
            if env.is_send_map.get(def).copied().unwrap_or(false)
                && env.send_cond_map.get(def).is_some_and(Vec::is_empty)
            {
                return true;
            }
            let def_ok = env
                .current_transfer
                .get(def)
                .copied()
                .or_else(|| ctx.type_facts.get(def).map(|f| f.can_transfer))
                .unwrap_or(false);
            if !def_ok {
                return false;
            }
            if let Some(indices) = env.transfer_cond_map.get(def) {
                indices.iter().all(|&idx| {
                    args.get(idx)
                        .is_none_or(|a| check_field_ty_transfer(env, a, cond_params))
                })
            } else if let Some(facts) = ctx.type_facts.get(def)
                && facts.is_send
            {
                facts.send_conditional_params.iter().all(|&idx| {
                    args.get(idx)
                        .is_none_or(|a| check_field_ty_transfer(env, a, cond_params))
                })
            } else {
                args.iter()
                    .all(|a| check_field_ty_transfer(env, a, cond_params))
            }
        }
        Ty::Opaque { def, args } => ctx.opaques.get(def).is_some_and(|o| {
            if o.facts.is_send {
                return o.facts.send_conditional_params.iter().all(|&idx| {
                    args.get(idx)
                        .is_none_or(|a| check_field_ty_transfer(env, a, cond_params))
                });
            }
            o.facts.can_transfer
                && args
                    .iter()
                    .all(|a| check_field_ty_transfer(env, a, cond_params))
        }),
        Ty::AssocProj { .. } => {
            let where_env = WhereEnv::default();
            match where_env.normalize(ctx, ty) {
                known if !matches!(known, Ty::AssocProj { .. }) => {
                    check_field_ty_transfer(env, &known, cond_params)
                }
                open => where_env.has_bound(ctx, &open, WellKnown::Send.def_id()),
            }
        }
        _ => false,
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

            let shown = if ml.owner.is_some() {
                format!("`static let {}`", ml.name)
            } else {
                format!("module-level `let {}`", ml.name)
            };

            let owner = info.owner.and_then(|o| ctx.impls.get(&o.impl_id));
            let bounds =
                owner.map(|o| WhereEnv::build(ctx, &o.generics, &o.where_predicates, o.span, bag));
            let bounds = bounds.as_ref().unwrap_or(&empty_where);

            // Allowed form 1: direct `Atomic(const)` or `Service<State>()` constructor (`guide/src/actors-locks-and-cleanup.md#module-level-state-rules`)
            if matches!(
                ml.const_val,
                Some(
                    crate::hir::ConstValue::ModuleAtomic { .. }
                        | crate::hir::ConstValue::ModuleService { .. }
                )
            ) {
                continue;
            }

            // Allowed form 2: `Send` compile-time constant expression!
            if ml.const_val.is_some() && info.const_error.is_none() {
                if !ml.ty.is_error() && !is_ty_send(ctx, &ml.ty, bounds) {
                    bag.emit(
                        Diagnostic::error(format!(
                            "{shown} must be `Send`, found `{}`",
                            ctx.display_ty(&ml.ty)
                        ))
                        .with_code("E0403")
                        .with_primary_label(ml.span, "a constant must be shareable across tasks"),
                    );
                }
                continue;
            }

            // Specific diagnostic for module `Mutex` or `Mutex` hidden in a struct!
            if ty_contains_def(ctx, &ml.ty, WellKnown::Mutex.def_id()) {
                bag.emit(
                    Diagnostic::error(format!(
                        "{shown} cannot store a `Mutex` (pass mutexes explicitly instead)"
                    ))
                    .with_code("E0404")
                    .with_primary_label(ml.span, "module-scope `Mutex` is forbidden, even inside a struct")
                    .with_help("create the `Mutex` at startup and pass it explicitly, or use `Service<State>()`"),
                );
                continue;
            }

            if !ml.ty.is_error() && !is_ty_send(ctx, &ml.ty, bounds) {
                bag.emit(
                    Diagnostic::error(format!(
                        "{shown} cannot store task-local type `{}`",
                        ctx.display_ty(&ml.ty)
                    ))
                    .with_code("E0403")
                    .with_primary_label(
                        ml.span,
                        "classes and task-local values cannot live in a constant",
                    )
                    .with_help(if ml.owner.is_some() {
                        "use a module-level `let handle = Service<State>()` and start the owner in `withScope`"
                    } else {
                        "use `let handle = Service<State>()` and start the owner in `withScope`"
                    }),
                );
                continue;
            }

            // A failed initializer already has a source error. Advice about
            // runtime calls would obscure e.g. an out-of-range literal.
            if matches!(ml.init.kind, crate::hir::HirExprKind::Error)
                && bag.diagnostics().iter().any(|d| {
                    d.is_error()
                        && d.primary_span()
                            .is_some_and(|s| ml.init.span.contains_span(s))
                })
            {
                continue;
            }

            let (span, reason) = match &info.const_error {
                Some(ConstantError::Reported) => continue,
                Some(ConstantError::Rejected(span, message)) => (*span, message.as_str()),
                None => (
                    ml.init.span,
                    "runtime expressions, I/O, fallible setup, and task creation are not allowed in module initializers",
                ),
            };
            let mut error = Diagnostic::error(if ml.owner.is_some() {
                format!("{shown} must be a compile-time constant")
            } else {
                format!(
                    "{shown} must be a compile-time constant, `Atomic(...)`, or `Service<State>()`"
                )
            })
            .with_code("E0405")
            .with_primary_label(span, reason);
            if ml.owner.is_some()
                && let Some(kind @ (WellKnown::Atomic | WellKnown::Service)) =
                    ml.ty.nominal_def().and_then(WellKnown::from_def_id)
            {
                let kind = if kind == WellKnown::Atomic {
                    "atomic"
                } else {
                    "service"
                };
                error = error.with_help(format!("declare the {kind} with a module-level `let`"));
            }
            bag.emit(error);
        }
    }
}

fn ty_contains_def(ctx: &SemaContext, ty: &Ty, target: DefId) -> bool {
    let mut pending = vec![ty];
    let mut expanded = HashSet::new();
    while let Some(ty) = pending.pop() {
        match ty {
            Ty::Opaque { def, args } | Ty::Struct { def, args } | Ty::Enum { def, args } => {
                if *def == target {
                    return true;
                }
                // Check every use, since Box<Int> and Box<Mutex<Int>> have
                // different arguments. The declared fields and payloads are
                // unchanged across uses and can lead back to this definition.
                pending.extend(args);
                if !expanded.insert(*def) {
                    continue;
                }
                if let Some(s) = ctx.structs.get(def) {
                    pending.extend(s.fields.iter().map(|field| &field.ty));
                } else if let Some(e) = ctx.enums.get(def) {
                    pending.extend(e.cases.iter().flat_map(|case| &case.payload));
                }
            }
            Ty::Array(item) | Ty::Set(item) | Ty::Optional(item) => pending.push(item),
            Ty::Dict(k, v) | Ty::Result { ok: k, err: v } => {
                pending.push(k);
                pending.push(v);
            }
            Ty::Tuple(fields) => pending.extend(fields.iter().map(|field| &field.ty)),
            _ => {}
        }
    }
    false
}

pub use crate::ownership::check_region_isolation;
