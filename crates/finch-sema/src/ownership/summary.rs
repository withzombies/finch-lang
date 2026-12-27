//! Interprocedural fixed-point ownership summary inference and the driver of the
//! package's region isolation.

use super::*;
use crate::isolation::can_transfer;

/// Dispatch through a generic bound or an existential can execute any
/// witness for this declaration. Union witness effects in the same fixed
/// point as ordinary calls, including calls back into a forwarding helper.
pub(super) fn trait_witnesses(ctx: &SemaContext, summaries: &mut Summaries) -> Vec<(DefId, DefId)> {
    let mut edges = Vec::new();
    let mut complete = HashMap::new();
    for conformance in &ctx.conformances {
        let Some(tr) = ctx.traits.get(&conformance.trait_def) else {
            continue;
        };
        for &requirement in &tr.methods {
            if WellKnown::from_def_id(requirement).is_some() {
                continue;
            }
            let Some(req) = ctx.funcs.get(&requirement) else {
                continue;
            };
            let method = conformance
                .method_impls
                .get(&req.callable_key)
                .and_then(|id| ctx.funcs.get(id))
                .filter(|m| m.is_static == req.is_static && summaries.contains_key(&m.def_id));
            if tr.vis == Vis::Private {
                *complete.entry(requirement).or_insert(true) &= method.is_some_and(|m| m.has_body);
            }
            if let Some(m) = method
                && m.def_id != requirement
            {
                edges.push((requirement, m.def_id));
            }
        }
    }
    // Private traits cannot gain implementations from client modules. Start
    // known requirements at the same bottom as their selected bodies. A
    // temporary "unknown" would permanently mark callers as retaining aliases.
    // No conformance, an open trait, or a missing body keeps the fallback.
    for (id, known) in complete {
        if known && let Some(req) = ctx.funcs.get(&id) {
            summaries
                .entry(id)
                .or_insert_with(|| OwnershipSummary::empty(req.params.len()));
        }
    }
    edges
}

/// Preserve the source-order sweep and the separate witness phase. When two
/// paths require a move, `merge` keeps the first source span it sees. A reader
/// after the writer therefore runs this round, an earlier reader next round.
/// Keeping old edges is conservative when a later pass takes a different path.
pub(super) fn infer_summaries<E: std::borrow::Borrow<WhereEnv>>(
    ctx: &SemaContext,
    references: &References,
    bodies: &[(&HirFunction, E)],
    summaries: &mut Summaries,
) {
    summaries.extend(
        bodies
            .iter()
            .map(|(f, _)| (f.def_id, OwnershipSummary::empty(f.params.len()))),
    );
    let witnesses = trait_witnesses(ctx, summaries);
    let mut readers = Readers::new();
    let mut pending: BTreeSet<_> = (0..bodies.len()).collect();
    loop {
        let mut next = BTreeSet::new();
        let mut changed = false;
        while let Some(caller) = pending.pop_first() {
            let (func, env) = &bodies[caller];
            let pass = Pass::Infer {
                caller,
                readers: &mut readers,
            };
            let effects = analyze(ctx, references, func, env.borrow(), summaries, pass);
            if let Some(old) = summaries.get_mut(&func.def_id)
                && old.merge(&effects)
            {
                changed = true;
                for &reader in readers.get(&func.def_id).into_iter().flatten() {
                    if reader > caller {
                        pending.insert(reader);
                    } else {
                        next.insert(reader);
                    }
                }
            }
        }
        for &(requirement, method) in &witnesses {
            let Some(implementation) = summaries.get(&method).cloned() else {
                continue;
            };
            // The first resolved witness can replace an unknown call even if
            // its effects are empty. Revisit those readers on the next sweep.
            let missing = !summaries.contains_key(&requirement);
            let requirement_summary = summaries
                .entry(requirement)
                .or_insert_with(|| OwnershipSummary::empty(implementation.params.len()));
            let grew = requirement_summary.merge(&implementation);
            changed |= grew;
            if missing || grew {
                next.extend(readers.get(&requirement).into_iter().flatten().copied());
            }
        }
        if !changed {
            break;
        }
        pending = next;
    }
}

/// Compute ownership effects before diagnosing calls, independent of source
/// order and module boundaries. Every update adds facts to a finite lattice.
pub fn check_region_isolation(
    ctx: &mut SemaContext,
    modules: &mut BTreeMap<ModuleId, HirModule>,
    bag: &mut DiagnosticBag,
) {
    // Actor state crosses tasks with the actor, even if constructed from
    // defaults. No task-bound resource can be hidden inside that state.
    for actor in ctx.classes.values().filter(|c| c.is_actor()) {
        let env = WhereEnv::build(
            ctx,
            &actor.generics,
            &actor.where_predicates,
            actor.span,
            bag,
        );
        for field in &actor.fields {
            if !can_transfer(ctx, &env, &field.ty) {
                bag.emit(
                    Diagnostic::error(format!("actor field `{}` cannot change tasks", field.name))
                        .with_code(codes::E0418)
                        .with_primary_label(
                            field.span,
                            "actor state cannot contain a task-local resource",
                        ),
                );
            }
        }
    }
    // Keep getters after *all* ordinary bodies, even across modules. An
    // earlier alias can change which move site becomes a caller's witness.
    let mut summaries = std::mem::take(&mut ctx.ownership_summaries);
    let bodies: Vec<_> = modules
        .values()
        .flat_map(HirModule::functions_and_methods)
        .chain(modules.values().flat_map(HirModule::getters))
        .filter(|f| f.body.is_some())
        .map(|f| (f, ctx.where_env_for(f)))
        .collect();
    let references = References::new(ctx);
    infer_summaries(ctx, &references, &bodies, &mut summaries);
    // Diagnose all bodies exactly once, in declaration order, after convergence.
    let mut retirements = HashMap::new();
    for (func, env) in &bodies {
        let mut sites = Retirements::default();
        analyze(
            ctx,
            &references,
            func,
            env,
            &summaries,
            Pass::Diagnose(bag, &mut sites),
        );
        if !sites.is_empty() {
            retirements.insert(func.def_id, sites);
        }
    }
    drop(bodies);
    for module in modules.values_mut() {
        for f in module.callables_mut() {
            if let Some(sites) = retirements.remove(&f.def_id) {
                sites.apply(f);
            }
            let Some(effects) = summaries.get(&f.def_id) else {
                continue;
            };
            let actor_boundary = !f.is_static
                && f.kind != FuncKind::Init
                && f.owner_ty.as_ref().is_some_and(|ty| ctx.is_actor(ty));
            let env = actor_boundary.then(|| ctx.where_env_for(f).into_owned());
            for (i, (p, effect)) in f.params.iter_mut().zip(&effects.params).enumerate() {
                let actor_input = env
                    .as_ref()
                    .is_some_and(|env| p.ty.is_noncopyable() || !is_ty_send(ctx, &p.ty, env));
                if let Some(span) = effect.required.or_else(|| actor_input.then_some(p.span)) {
                    p.move_origin = Some(span);
                    p.is_sending = true;
                    if let Some(l) = f.locals.get_mut(p.local_id.index()) {
                        l.is_sending = true;
                    }
                    if let Some(arg) = ctx
                        .funcs
                        .get_mut(&f.def_id)
                        .and_then(|sig| sig.params.get_mut(i))
                    {
                        arg.is_sending = true;
                    }
                    if matches!(f.kind, FuncKind::TraitImplMethod | FuncKind::TraitDefault) {
                        bag.emit(
                            Diagnostic::error(
                                "a trait method cannot require ownership of a borrowed parameter",
                            )
                            .with_code(codes::E0417)
                            .with_primary_label(
                                span,
                                "this move would be hidden by the trait signature",
                            )
                            .with_secondary_label(p.span, "callers can supply a borrowed argument"),
                        );
                    }
                }
            }
        }
    }
    // Persist the alias and lifetime facts, with no dependency on source
    // positions. `HirParam::is_sending` carries required transfers in .meta.
    for summary in summaries.values_mut() {
        for param in &mut summary.params {
            param.required = None;
        }
    }
    ctx.ownership_summaries = summaries;
}
