//! The shape of a function: IDs in range, places with a type, and calls and
//! conversions whose types agree on both sides.

use finch_abi::symbols;

use crate::ir::term::Publication;
use crate::ir::{
    BlockId, LocalId, LocalKind, MirCallee, MirConst, MirFunction, MirModule, MirType, Operand,
    Place, Projection, Rvalue, Statement, StatementKind, Terminator, TerminatorKind,
};
use crate::passes::handoff::Promotion;
use crate::pretty::{format_place, format_type};

use super::{Reporter, calls, closures, compatible_value, promotion, valid_promotion};

/// The function that a call names. An unresolved direct ID is possible when
/// checking an isolated MIR function.
pub(super) fn known_callee<'a>(
    module: &'a MirModule,
    func: &'a MirFunction,
    callee: &MirCallee,
) -> Option<&'a MirFunction> {
    let id = match callee {
        MirCallee::Direct(id) => *id,
        MirCallee::Witness { table, slot } => *module.witness_table(*table)?.methods.get(*slot)?,
        _ => return None,
    };
    if id == func.id {
        Some(func)
    } else {
        module.function(id)
    }
}

/// Find the return type independently of the caller's destination.
/// Dynamic witnesses are checked against their selected requirement below.
fn known_call_result<'a>(
    module: &'a MirModule,
    func: &'a MirFunction,
    callee: &MirCallee,
) -> Option<(&'a str, &'a MirType)> {
    if let MirCallee::Closure(place) | MirCallee::FnPtr(place) = callee {
        return match module.place_ty_ref(func, place)? {
            MirType::Closure { ret, .. } => Some(("closure", ret)),
            MirType::FnPtr { ret, .. } => Some(("function pointer", ret)),
            _ => None,
        };
    }
    let target = known_callee(module, func, callee)?;
    Some((&target.symbol, &target.return_ty))
}

fn check_dynamic_witness(
    module: &MirModule,
    func: &MirFunction,
    args: &[Operand],
    dest: Option<&Place>,
    slot: usize,
    requirement: u32,
) -> Result<(), &'static str> {
    let Some(MirType::Existential { traits, .. }) =
        args.first().and_then(|o| module.operand_ty(func, o))
    else {
        return Err("dynamic witness requires an existential receiver");
    };
    let mut index = slot;
    for bound in traits {
        let methods = module
            .witness_signatures
            .get(&bound)
            .ok_or("unknown existential trait")?;
        let Some(sig) = methods.get(index) else {
            index -= methods.len();
            continue;
        };
        if sig.requirement != requirement {
            return Err("dynamic witness slot selects a different requirement");
        }
        if args.len() != 1 + sig.params.len()
            || !args[1..].iter().zip(&sig.params).all(|(arg, expected)| {
                module
                    .operand_ty(func, arg)
                    .is_some_and(|actual| compatible_value(expected, &actual))
            })
        {
            return Err("dynamic witness argument signature mismatch");
        }
        let result = dest
            .and_then(|p| module.place_ty_ref(func, p))
            .unwrap_or(&MirType::Void);
        if !compatible_value(result, &sig.ret) {
            return Err("dynamic witness return signature mismatch");
        }
        return Ok(());
    }
    Err("dynamic witness slot is out of bounds")
}

fn check_box(
    module: &MirModule,
    func: &MirFunction,
    dest: &Place,
    operand: &Operand,
    witness: crate::ir::WitnessTableId,
) -> Result<(), &'static str> {
    let table = module
        .witness_table(witness)
        .ok_or("unknown witness table id")?;
    let Some(MirType::Existential { traits, is_send }) = module.place_ty_ref(func, dest) else {
        return Err("BoxExistential requires an existential destination");
    };
    if table.traits != *traits
        || (*is_send && !table.concrete_ty.is_send(module))
        || module.operand_ty(func, operand).as_ref() != Some(&table.concrete_ty)
    {
        return Err("existential witness does not match the payload or destination");
    }
    // Static MIR builders need no dynamic dispatch metadata. For typed
    // modules check each implementation against the unboxing thunk ABI.
    let mut slots = table.methods.iter();
    for bound in traits {
        let Some(requirements) = module.witness_signatures.get(bound) else {
            return Ok(());
        };
        for sig in requirements {
            let method = slots
                .next()
                .and_then(|&id| module.function(id))
                .ok_or("missing existential witness method")?;
            let mut params = method
                .params
                .iter()
                .filter_map(|&id| method.local_decl(id).map(|p| &p.ty));
            if params.next() != Some(&table.concrete_ty)
                || !params.eq(&sig.params)
                || method.return_ty != sig.ret
            {
                return Err("existential witness implementation signature mismatch");
            }
        }
    }
    if slots.next().is_some() {
        return Err("unexpected existential witness method");
    }
    Ok(())
}

/// Raw calls may omit the handoff entirely. Explicit metadata must name
/// each outgoing reference exactly once, including captures of a `par let`.
fn check_publication(
    module: &MirModule,
    func: &MirFunction,
    callee: &MirCallee,
    args: &[Operand],
    site: Option<&crate::ir::HandoffMeta>,
) -> Result<(), String> {
    let Some(publication) = callee.publication() else {
        return Ok(());
    };
    if !publication.accepts(args) {
        return Err(format!("invalid publication argument count for {callee:?}"));
    }
    let payload = publication.payload();
    if publication.is_callback(payload)
        && let Some(MirType::Closure { params, ret, .. }) = args
            .get(payload)
            .and_then(Operand::place)
            .and_then(|p| module.place_ty_ref(func, p))
        && matches!(publication, Publication::Spawn)
        && (!params.is_empty() || !ret.is_void())
    {
        return Err("spawn callback must take no arguments and return Void".into());
    }
    // The parent packs these values using the child's layout. The child
    // reads every declared capture, including ones with no ARC metadata.
    if let (Publication::Spawn, [_, Operand::Const(MirConst::FnPtr(id)), captures @ ..]) =
        (publication, args)
    {
        let thunk = module.function(*id).ok_or("unknown par let child entry")?;
        let Some((&scope, params)) = thunk.params.split_first() else {
            return Err("missing par let scope parameter".into());
        };
        if thunk.local_decl(scope).map(|p| &p.ty) != Some(&MirType::RawPtr) {
            return Err("invalid par let scope parameter".into());
        }
        if captures.len() != params.len() {
            return Err(format!(
                "par let capture count mismatch for {} (expected {}, got {})",
                thunk.symbol,
                params.len(),
                captures.len()
            ));
        }
        for (i, (&param, capture)) in params.iter().zip(captures).enumerate() {
            let expected = thunk.local_decl(param).ok_or("invalid child parameter")?;
            if !module
                .operand_ty(func, capture)
                .is_some_and(|ty| compatible_value(&expected.ty, &ty))
            {
                return Err(format!(
                    "par let capture #{i} for {} must have type {}",
                    thunk.symbol,
                    format_type(module, &expected.ty)
                ));
            }
        }
    }
    let Some(site) = site else { return Ok(()) };
    let mut seen = vec![false; args.len()];
    for arg in &site.args {
        let index = arg.arg_index;
        if index >= args.len() || !publication.contains(index) {
            return Err(format!("argument #{index} is not a payload of {callee:?}"));
        }
        if std::mem::replace(&mut seen[index], true) {
            return Err(format!("duplicate handoff argument #{index}"));
        }
    }
    for (index, operand) in args.iter().enumerate() {
        if publication.contains(index)
            && !seen[index]
            && module
                .operand_ty(func, operand)
                .is_some_and(|ty| ty.needs_arc(module))
        {
            return Err(format!("missing handoff argument #{index} for {callee:?}"));
        }
    }
    Ok(())
}

/// Check everything that the dataflow analysis takes for granted.
pub(super) fn check(module: &MirModule, func: &MirFunction, report: &mut Reporter<'_>) {
    if module.entry_fn == Some(func.id) && !func.params.is_empty() {
        report.invalid("the process entry point must take no arguments");
    }
    let Some(result) = func.locals.first() else {
        report.invalid("function is missing reserved return slot `_0`");
        return;
    };
    report.at(BlockId::ENTRY, None, result.span);
    if result.kind != LocalKind::Return {
        report.invalid("local `_0` must have `LocalKind::Return`");
    }
    if result.ty != func.return_ty {
        report.invalid("local `_0` type does not match `MirFunction::return_ty`");
    }
    report.at(BlockId::ENTRY, None, func.span);
    if func.blocks.is_empty() {
        report.invalid("function has no entry basic block `bb0`");
        return;
    }
    if func.scopes.is_empty() {
        report.invalid("function has no root scope `scope#0`");
    }
    for &param in &func.params {
        if func.local_decl(param).is_none() || param == LocalId::RETURN_PLACE {
            report.invalid(format!("invalid parameter local {param}"));
        }
    }

    // These local IDs are consumed by dataflow even though they never occur
    // as ordinary operand places. Diagnose them before indexing the state.
    for local in &func.locals {
        if let Some(tracked) = local.kind.tracked_slot()
            && func.local_decl(tracked).is_none()
        {
            report.at(BlockId::ENTRY, None, local.span);
            report.invalid(format!("flag tracks out-of-bounds local {tracked}"));
        }
    }
    for action in &func.exit_actions {
        if let Some(resource) = action.resource_local
            && func.local_decl(resource).is_none()
        {
            report.at(BlockId::ENTRY, None, action.span);
            report.invalid(format!(
                "exit action {} refers to out-of-bounds local {resource}",
                action.id
            ));
        }
    }

    for (index, block) in func.blocks.iter().enumerate() {
        let bb = BlockId::new(index as u32);
        if block.id != bb {
            report.at(bb, None, func.span);
            report.invalid(format!(
                "block at index {index} has mismatched id {}",
                block.id
            ));
        }
        for (index, stmt) in block.statements.iter().enumerate() {
            report.at(bb, Some(index), stmt.span);
            stmt.kind
                .for_each_place(|place| check_place(module, func, place, report));
            check_statement(module, func, stmt, &block.statements[..index], report);
        }
        if let Some(term) = &block.terminator {
            report.at(bb, None, term.span);
            check_terminator(module, func, term, report);
        } else {
            report.at(bb, None, func.span);
            report.invalid(format!("basic block {bb} is missing a terminator"));
        }
    }
}

fn check_place(module: &MirModule, func: &MirFunction, place: &Place, report: &mut Reporter<'_>) {
    if func.local_decl(place.local).is_none() {
        report.invalid(format!("out-of-bounds local {} in place", place.local));
        return;
    }
    for step in &place.projections {
        if let Projection::Index(index) = step
            && func.local_decl(*index).is_none()
        {
            report.invalid(format!("out-of-bounds index local {index}"));
        }
    }
    if !place.is_local() && module.place_ty_ref(func, place).is_none() {
        report.invalid(format!(
            "invalid projection on place `{}`",
            format_place(place)
        ));
    }
}

fn check_statement(
    module: &MirModule,
    func: &MirFunction,
    stmt: &Statement,
    before: &[Statement],
    report: &mut Reporter<'_>,
) {
    let (dest, value) = match &stmt.kind {
        StatementKind::Assign { dest, value } => (dest, value),
        StatementKind::ArmExitAction(id) | StatementKind::ConsumeExitAction(id) => {
            if id.index() >= func.exit_actions.len() {
                report.invalid(format!("out-of-bounds exit action {id}"));
            }
            return;
        }
        StatementKind::StorageLive(local) | StatementKind::StorageDead(local) => {
            if func.local_decl(*local).is_none() {
                report.invalid(format!("out-of-bounds local {local}"));
            }
            return;
        }
        StatementKind::Vacated(place) | StatementKind::Filled(place) => {
            if !can_vacate(module, func, place) {
                let place = format_place(place);
                report.invalid(format!("`{place}` cannot give up its value to a call"));
            }
            return;
        }
        // The program has one byte for each mark.
        StatementKind::Mark(number) => {
            if *number >= module.marks {
                report.invalid(format!("no place has the number {number}"));
            }
            return;
        }
        _ => return,
    };
    let promoted = matches!(value, Rvalue::Use(Operand::Move(source))
    if valid_promotion(
        before.iter().rev().map(promotion),
        Some(source),
        Some(Promotion::Whole),
    ));
    if let Err(message) = closures::assignment(module, func, dest, value, promoted) {
        report.invalid(message);
    }
    match value {
        Rvalue::SameBuffer(a, b) => {
            let ty = module.place_ty_ref(func, a);
            // Subscripts produce owned copies, not borrowed handles.
            let mut steps = a.projections.iter().chain(&b.projections);
            if !matches!(
                ty,
                Some(MirType::Array(_) | MirType::Dict(..) | MirType::Set(_) | MirType::String)
            ) || ty != module.place_ty_ref(func, b)
                || !matches!(module.place_ty_ref(func, dest), Some(MirType::Bool))
                || steps.any(|p| matches!(p, Projection::Index(_)))
            {
                report.invalid("SameBuffer requires two borrowable collections or strings of the same type and a Bool destination");
            }
        }
        Rvalue::AllocClass { class_id, .. } if module.class_def(*class_id).is_none() => {
            report.invalid(format!("unknown class id {class_id}"));
        }
        Rvalue::Use(op) => {
            if let Some(MirType::Void) = module.place_ty_ref(func, dest)
                && let Some(actual) = module.operand_ty(func, op)
                && actual.needs_arc(module)
            {
                report.invalid(format!(
                    "a slot of type `Void` would lose a value of type `{}`",
                    format_type(module, &actual)
                ));
            }
            if let Some(expected @ (MirType::Existential { .. } | MirType::Class(_))) =
                module.place_ty_ref(func, dest)
                && let Some(actual) = module.operand_ty(func, op)
                && !compatible_value(expected, &actual)
            {
                report.invalid(if matches!(expected, MirType::Existential { .. }) {
                    "existential assignment requires a compatible boxed value".to_owned()
                } else {
                    format!(
                        "cannot assign `{}` to class slot of type `{}`",
                        format_type(module, &actual),
                        format_type(module, expected)
                    )
                });
            }
        }
        Rvalue::BoxExistential { operand, witness } => {
            if let Err(message) = check_box(module, func, dest, operand, *witness) {
                report.invalid(format!("{message} ({witness})"));
            }
        }
        Rvalue::Take(from) => {
            if let Err(message) = check_take(module, func, dest, from) {
                report.invalid(format!("cannot take `{}`: {message}", format_place(from)));
            }
        }
        _ => {}
    }
}

/// A part of a local, a field of an object, or what a mutex holds that the
/// caller locked.
fn can_vacate(module: &MirModule, func: &MirFunction, place: &Place) -> bool {
    let root = Place::local(place.local);
    match place.projections.as_slice() {
        [Projection::ClassField(0)]
            if module
                .place_ty_ref(func, &root)
                .is_some_and(|ty| ty.is_storage(module)) =>
        {
            func.params.contains(&place.local)
        }
        steps => {
            let is_plain = |step: &Projection| {
                matches!(step, Projection::Field(_) | Projection::ClassField(_))
            };
            steps.iter().all(is_plain) && module.place_ty_ref(func, place).is_some()
        }
    }
}

/// Only code that names the local may be able to look at the part, and the
/// value has to get a new owner at once.
fn check_take(
    module: &MirModule,
    func: &MirFunction,
    dest: &Place,
    from: &Place,
) -> Result<(), &'static str> {
    let owns = |local| func.owns_claim(module, local);
    if from.is_local() || !from.is_held() {
        return Err("it is not a part that a local holds itself");
    }
    if !dest.whole().is_some_and(|to| to != from.local && owns(to)) {
        return Err("another local has to own the value");
    }
    if !owns(from.local) {
        return Err("its local does not own the value");
    }
    let mut resources = func.exit_actions.iter().map(|action| action.resource_local);
    let mut aliases = func.handoffs().flat_map(|(_, meta)| &meta.args);
    if func.borrowed_params.contains(&from.local)
        || resources.any(|local| local == Some(from.local))
        || aliases.any(|arg| arg.aliases.contains(&from.local))
    {
        return Err("others can read its local");
    }
    if module.place_ty_ref(func, dest) != module.place_ty_ref(func, from) {
        return Err("the destination has another type");
    }
    Ok(())
}

fn check_terminator(
    module: &MirModule,
    func: &MirFunction,
    term: &Terminator,
    report: &mut Reporter<'_>,
) {
    for target in term.kind.successors() {
        if func.block(target).is_none() {
            report.invalid(format!("terminator targets out-of-bounds block {target}"));
        }
    }
    term.kind
        .for_each_place(|place| check_place(module, func, place, report));
    // An outcome's payload space is determined by the declared
    // signature, even when the closure is passed through a helper.
    if let TerminatorKind::PropagateError { error: Some(op) } = &term.kind
        && let Some(actual) = module.operand_ty(func, op)
        && !compatible_value(func.error_ty.as_ref().unwrap_or(&MirType::Void), &actual)
    {
        report.invalid("error payload does not match the declared error type");
    }
    let TerminatorKind::Call {
        dest,
        callee,
        args,
        handoff,
        ok,
        err,
        cancel,
        ..
    } = &term.kind
    else {
        return;
    };
    // These scheduler calls return a status even without a
    // result slot. A missing edge silently discards a stop.
    // The grant handoff uses a separate PollCheck statement
    // followed by an explicit test after cleanup is armed.
    if let Some(
        symbol @ (symbols::RT_POLL_CHECK
        | symbols::RT_SCOPE_SPAWN
        | symbols::RT_YIELD_NOW
        | symbols::RT_SLEEP_MS),
    ) = callee.runtime_name()
        && cancel.is_none_or(|target| target == *ok)
    {
        report.invalid(format!(
            "{symbol} requires a cancellation edge distinct from normal return"
        ));
    }
    let has_outcome_edge = err.is_some() || cancel.is_some();
    if let Err(message) = closures::call(module, func, callee, args, has_outcome_edge) {
        report.invalid(message);
    }
    if let Err(message) = calls::check(module, func, callee, args, dest.as_ref(), has_outcome_edge)
    {
        report.invalid(message);
    }
    if let MirCallee::DynamicWitness { slot, requirement } = callee
        && let Err(message) =
            check_dynamic_witness(module, func, args, dest.as_ref(), *slot, *requirement)
    {
        report.invalid(format!("{message} (slot {slot})"));
    }
    if let Err(message) = check_publication(module, func, callee, args, handoff.as_deref()) {
        report.invalid(message);
    }
    for arg in handoff.iter().flat_map(|site| &site.args) {
        if arg.arg_index >= args.len() {
            report.invalid(format!("out-of-bounds handoff argument #{}", arg.arg_index));
        }
        for &alias in &arg.aliases {
            if func.local_decl(alias).is_none() {
                report.invalid(format!("out-of-bounds handoff alias {alias}"));
            }
        }
    }
    // None discards a result. An explicit Void slot still
    // has a type and cannot hold a returned value.
    if let Some(dest) = dest
        && let Some((name, actual)) = known_call_result(module, func, callee)
        && let Some(expected) = module.place_ty_ref(func, dest)
        && !compatible_value(expected, actual)
    {
        report.invalid(format!(
            "call to `{name}` returns `{}` but destination `{}` has type `{}`",
            format_type(module, actual),
            format_place(dest),
            format_type(module, expected)
        ));
    }
}
