//! Facts about what a type stores: whether it is `Send` or can change owners, and whether
//! it can be part of a strong reference cycle (`guide/src/isolation-and-sending.md#value-sharing-with-send`,
//! `guide/src/structs-and-classes.md#breaking-reference-cycles-with-weak-var`). `ownership` follows
//! the values themselves through `move`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use finch_diagnostics::DiagnosticBag;

use crate::assoc::WhereEnv;
use crate::collect::{FieldInfo, SemaContext, StoredKind};
use crate::hir::{HirGenericParam, HirModule, SendCondition, TypeFacts};
use crate::ids::{DefId, ModuleId, WellKnown};
use crate::traits::is_ty_send;
use crate::ty::Ty;
use module_state::check_module_level_state;

mod cycles;
mod module_state;
mod storage;
pub use cycles::StorageCycles;
pub(crate) use storage::{StoredFields, has_unbounded_drop, ty_has_drop};

/// Computes `TypeFacts` (when it is `Send`, `can_cycle`, `reaches_cycle`, `has_drop`) for all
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
    // An isolated handle stops the walk. All other references require
    // immutable storage and shareable contents.
    let not_send = nodes.iter().filter_map(|&u| {
        let class = ctx.classes.get(&u)?;
        let reason = match class_sharing(ctx, class) {
            ReferenceSharing::Mutable(field) => mutable_field_reason(&class.name, field),
            ReferenceSharing::Cursor => "a traversal cursor is task-local".to_string(),
            ReferenceSharing::Isolated | ReferenceSharing::CheckFields => return None,
        };
        Some((u, reason))
    });
    let send = Derivation::run(ctx, &nodes, not_send.collect(), None);

    // Derive structural per-def transferability (`can_transfer`) and non-phantom
    // parameter indices (`transfer_conditional_params`): a private class with mutable
    // fields can transfer under exclusive `move` unless the nominal definition itself
    // implements `Cursor` or embeds non-transferable storage, treating its own stored
    // generic parameters as conditionally transferable.
    let cursors = nodes.iter().filter(|&&u| ctx.implements_cursor(u));
    let cursors = cursors.map(|&u| (u, "a traversal cursor is task-local".to_string()));
    let transfer = Derivation::run(ctx, &nodes, cursors.collect(), Some(&send));

    let Derivation {
        refused: not_transferable,
        params: transfer_params,
        ..
    } = transfer;
    let Derivation {
        refused: mut not_send,
        params: mut send_params,
        ..
    } = send;
    ctx.transfer_conditional_params.extend(transfer_params);

    // 7. Store finalized `TypeFacts` in `ctx`.
    for &u in &nodes {
        let non_send_reason = not_send.remove(&u);
        let mut facts = TypeFacts::new(if non_send_reason.is_some() {
            SendCondition::Never
        } else {
            SendCondition::if_arguments(send_params.remove(&u).unwrap_or_default())
        });
        facts.can_transfer = !not_transferable.contains_key(&u);
        facts.can_cycle = cycles.can_cycle(u);
        facts.reaches_cycle = cycles.reaches_cycle(u);
        facts.has_drop = drop_classes.contains(&u);
        facts.non_send_reason = non_send_reason;
        facts.cycle_path = cycle_path(ctx, u);
        ctx.type_facts.insert(u, facts);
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
    class: &'a crate::collect::RecordInfo,
) -> ReferenceSharing<'a> {
    reference_sharing(
        class.is_actor(),
        class
            .fields
            .iter()
            .map(|f| (f.name.as_str(), f.is_var, f.is_weak)),
        || ctx.implements_cursor(class.def_id),
    )
}

pub(crate) fn mutable_field_reason(class: &str, field: &str) -> String {
    format!("class `{class}` has mutable field `{field}`")
}

/// The arguments of a nominal type that have to be `Send`, or transferable,
/// for the whole to be: the ones it stores. `derived` are their indices for a
/// type of this package. An imported type records them in its facts if it is
/// `Send`. Without either, all arguments count.
pub(crate) fn deciding_args<'t>(
    args: &'t [Ty],
    derived: Option<&'t Vec<usize>>,
    facts: Option<&'t TypeFacts>,
) -> impl Iterator<Item = &'t Ty> {
    let recorded = match facts.map(TypeFacts::send_condition) {
        Some(SendCondition::Always) => Some(&[][..]),
        Some(SendCondition::IfArguments(stored)) => Some(stored.as_slice()),
        Some(SendCondition::Never) | None => None,
    };
    let stored = derived.map(Vec::as_slice).or(recorded);
    let args = args.iter().enumerate();
    args.filter(move |(index, _)| stored.is_none_or(|stored| stored.contains(index)))
        .map(|(_, arg)| arg)
}

/// Whether the types of this package are `Send`, or can change owners when
/// they are private, from everything they store.
///
/// The derivation starts with every type allowed and no parameter counted. An
/// answer only gets stricter in later rounds, so neither recursion nor the
/// order of the declarations changes the result.
struct Derivation<'a> {
    ctx: &'a SemaContext,
    /// The `Send` answers, when the question is whether a value can change
    /// owners. A value that is always `Send` can.
    send: Option<&'a Derivation<'a>>,
    /// The types that are not allowed. The reasons are worded for `Send`, and
    /// nothing reads those of the other question.
    refused: HashMap<DefId, String>,
    /// The parameters that a type stores, in ascending order. Each type of
    /// this package has an entry.
    params: HashMap<DefId, Vec<usize>>,
}

impl<'a> Derivation<'a> {
    fn run(
        ctx: &'a SemaContext,
        nodes: &[DefId],
        refused: HashMap<DefId, String>,
        send: Option<&'a Derivation<'a>>,
    ) -> Self {
        let mut found = Self {
            ctx,
            send,
            refused,
            params: nodes.iter().map(|&def| (def, Vec::new())).collect(),
        };
        loop {
            let mut changed = false;
            for &def in nodes {
                if found.refused.contains_key(&def) {
                    continue;
                }
                let params = found.stored_params(def).unwrap_or_else(|reason| {
                    changed = true;
                    found.refused.insert(def, reason);
                    Vec::new()
                });
                changed |= found.params.get(&def) != Some(&params);
                found.params.insert(def, params);
            }
            if !changed {
                return found;
            }
        }
    }

    /// The parameters that `def` stores, or the first value that refuses.
    fn stored_params(&self, def: DefId) -> Result<Vec<usize>, String> {
        let mut params = BTreeSet::new();
        if self.ctx.classes.get(&def).is_some_and(|c| c.is_actor()) {
            return Ok(Vec::new());
        }
        let generics = self.ctx.nominal_generics(def);
        for part in self.ctx.stored_parts(def).into_iter().flatten() {
            self.check(part.ty, generics, &mut params)
                .map_err(|reason| {
                    let place = match part.kind {
                        StoredKind::StructField | StoredKind::ClassField => "field",
                        StoredKind::Payload => "enum case",
                    };
                    let owner = self.ctx.def_name(def);
                    format!("{place} `{owner}.{}`: {reason}", part.name)
                })?;
        }
        Ok(params.into_iter().collect())
    }

    fn check(
        &self,
        ty: &Ty,
        generics: &[HirGenericParam],
        params: &mut BTreeSet<usize>,
    ) -> Result<(), String> {
        let ctx = self.ctx;
        match ty {
            Ty::Error | Ty::Void | Ty::Never | Ty::Bool | Ty::Int(_) | Ty::Float64 | Ty::String => {
                Ok(())
            }
            Ty::Param { id, .. } => {
                let index = generics.iter().position(|param| param.id == *id);
                params.insert(index.ok_or("unbounded generic type parameter")?);
                Ok(())
            }
            Ty::Fn { is_send: true, .. } | Ty::Existential { is_send: true, .. } => Ok(()),
            Ty::Fn { .. } => Err("unrestricted function type admits mutable captures".to_string()),
            Ty::Existential { .. } => Err("erased existential lacks `& Send`".to_string()),
            Ty::Class { .. } if ctx.is_actor(ty) => Ok(()),
            Ty::Array(_)
            | Ty::Set(_)
            | Ty::Optional(_)
            | Ty::Dict(..)
            | Ty::Result { .. }
            | Ty::Tuple(_) => {
                let mut result = Ok(());
                ty.all_children(|part| {
                    result = self.check(part, generics, params);
                    result.is_ok()
                });
                result
            }
            Ty::Class { def, args }
            | Ty::Struct { def, args }
            | Ty::Enum { def, args }
            | Ty::Opaque { def, args } => {
                let derived = self.params.get(def);
                let opaque = ctx.opaques.get(def).map(|opaque| &opaque.facts);
                let facts = opaque.or_else(|| ctx.type_facts.get(def));
                if self.is_always_send(*def) {
                    return Ok(());
                }
                // Whether some arguments make it `Send`. Which ones follows below.
                let can_be_send =
                    |facts: &TypeFacts| *facts.send_condition() != SendCondition::Never;
                let allowed = match (derived, facts, self.send) {
                    (Some(_), ..) => !self.refused.contains_key(def),
                    (None, Some(facts), None) => can_be_send(facts),
                    (None, Some(facts), Some(_)) => {
                        facts.can_transfer || opaque.is_some_and(can_be_send)
                    }
                    (None, None, send) => send.is_none() && !matches!(ty, Ty::Opaque { .. }),
                };
                if !allowed {
                    return Err(format!("`{}` is not `Send`", ctx.def_name(*def)));
                }
                for arg in deciding_args(args, derived, facts) {
                    self.check(arg, generics, params)?;
                }
                Ok(())
            }
            Ty::AssocProj { assoc_name, .. } => {
                // The trait's own declaration holds for every implementation.
                let env = WhereEnv::default();
                match env.normalize(ctx, ty) {
                    known if !matches!(known, Ty::AssocProj { .. }) => {
                        self.check(&known, generics, params)
                    }
                    open if env.has_bound(ctx, &open, WellKnown::Send.def_id()) => Ok(()),
                    _ => Err(format!(
                        "associated type `{assoc_name}` is not declared `Send`"
                    )),
                }
            }
            Ty::SelfTy | Ty::Infer(_) => Err("cannot prove `Send`".to_string()),
        }
    }

    /// Whether the finished `Send` answers allow `def` with any arguments.
    fn is_always_send(&self, def: DefId) -> bool {
        self.send.is_some_and(|send| {
            !send.refused.contains_key(&def) && send.params.get(&def).is_some_and(Vec::is_empty)
        })
    }
}

/// Moving permits an ordinary private object graph to change owners. The object
/// can still embed a task-affine resource, cursor, scope or unknown callback.
pub(crate) fn can_transfer(ctx: &SemaContext, env: &WhereEnv, ty: &Ty) -> bool {
    can_transfer_in(ctx, env, ty, &mut StoredFields::default())
}

fn can_transfer_in(
    ctx: &SemaContext,
    env: &WhereEnv,
    ty: &Ty,
    visiting: &mut StoredFields,
) -> bool {
    let norm = env.normalize(ctx, ty);
    if is_ty_send(ctx, &norm, env) {
        return true;
    }
    match &norm {
        Ty::Class { def, args }
        | Ty::Struct { def, args }
        | Ty::Enum { def, args }
        | Ty::Opaque { def, args } => {
            // Imported Rust/Finch types and cached nominal definitions record
            // whether the nominal definition itself blocks transfer (e.g. via
            // `Cursor` conformance or concrete non-transferable storage) while
            // treating its type parameters as conditionally transferable.
            if let Some(facts) = ctx
                .opaques
                .get(def)
                .map(|o| &o.facts)
                .or_else(|| ctx.type_facts.get(def))
            {
                let derived = ctx.transfer_conditional_params.get(def);
                return facts.can_transfer
                    && deciding_args(args, derived, Some(facts))
                        .all(|arg| can_transfer_in(ctx, env, arg, visiting));
            }
            if ctx.implements_cursor(*def) {
                return false;
            }
            visiting.all(ctx, &norm, |field, path| {
                can_transfer_in(ctx, env, field, path)
            })
        }
        Ty::Array(_)
        | Ty::Set(_)
        | Ty::Optional(_)
        | Ty::Dict(..)
        | Ty::Result { .. }
        | Ty::Tuple(_) => norm.all_children(|part| can_transfer_in(ctx, env, part, visiting)),
        _ => false,
    }
}
