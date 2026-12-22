//! Formal dataflow MIR verifier (`guide/src/isolation-and-sending.md`,
//! `guide/src/actors-locks-and-cleanup.md#scoped-cleanup-with-scoped--onexit`,
//! `guide/src/structs-and-classes.md#deterministic-final-cleanup-with-drop`;
//! internal verifier invariants in historical design archive `book/mir.md`,
//! `book/memory.md`, `book/handoff.md`, `book/plan.md`).
//!
//! Runs structural and forward abstract-interpretation checks over the CFG
//! before Cranelift lowering, rejecting:
//! - Closure entries, arguments and call edges with incompatible calling conventions.
//! - A call that writes its result into a slot with an incompatible type.
//! - Uninitialized or post-move reads (`Use`, `Copy`, `Move`, `RcInc`, `RcDec`).
//! - Live owned ARC slots leaked at `Return`, `PropagateError`, `PropagateCancel`,
//!   or discarded by `StorageDead`.
//! - Unconsumed armed `ExitAction`s, double-arming, or double-consumption.
//! - Undrained runtime child scopes (`rt_scope_begin` without `rt_scope_drain`).
//! - Scheduler calls that discard cancellation or continue down the success edge.
//! - `PollCheck`, parking calls, or exits placed between a `commits_grant: true`
//!   acquisition call and `ArmExitAction` (`guide/src/actors-locks-and-cleanup.md#scoped-cleanup-with-scoped--onexit`; historical design archive: `book/plan.md`).
//! - Displaced `RcDec` executed before destination writes complete
//!   (`guide/src/structs-and-classes.md#deterministic-final-cleanup-with-drop`; historical design archive: `book/memory.md#what-cleanup-sees-during-assignment`).
//! - Missing `FlushSuspects` before cross-task publication of a `reaches_cycle`
//!   or `relies_on_drain` payload, candidate-producing `RcDec` after
//!   `FlushSuspects`, or live sender-side aliases at handoff (`guide/src/isolation-and-sending.md#exclusive-ownership-transfer-with-sending`; historical design archive: `book/handoff.md`).

mod closures;
pub(crate) mod grants;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;

use finch_abi::symbols;
use finch_diagnostics::{Diagnostic, DiagnosticBag, Span};

use crate::ir::term::Publication;
use crate::ir::{
    BlockId, ExitActionId, LocalId, LocalKind, MirCallee, MirConst, MirFunction, MirModule,
    MirType, Operand, Place, Projection, Rvalue, Statement, StatementKind, Terminator,
    TerminatorKind,
};
use crate::passes::handoff::{Promotion, promotion_for};
use crate::pretty::{format_place, format_type};

/// Specific MIR invariant violated during verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerifyErrorKind {
    /// Structural CFG, ID, or type-layout mismatch.
    InvalidStructure(String),
    /// Read, retain, or release of an uninitialized or conditionally initialized local.
    UninitializedRead {
        /// Offending local slot.
        local: LocalId,
    },
    /// Read, move, retain, or release of a local whose value was already moved out.
    PostMoveUse {
        /// Offending local slot.
        local: LocalId,
    },
    /// Owned ARC local still live at function exit or `StorageDead`.
    LeakedArcLocal {
        /// Leaked local slot.
        local: LocalId,
    },
    /// Function returned normally with a non-`Void` return slot `_0` uninitialized.
    UninitializedReturnSlot,
    /// Function exited while a `scoped` `onExit` action was still armed.
    UnconsumedExitAction {
        /// Unconsumed action ID.
        action: ExitActionId,
    },
    /// `ArmExitAction` executed for an action that is already armed on an incoming path.
    DoubleArmExitAction {
        /// Already-armed action ID.
        action: ExitActionId,
    },
    /// `ConsumeExitAction` executed when the action is not definitely armed.
    ConsumeUnarmedExitAction {
        /// Unarmed action ID.
        action: ExitActionId,
    },
    /// Function exited while a runtime child scope (`rt_scope_begin`) remained undrained.
    UndrainedChildScope {
        /// Scope handle local that was never drained.
        scope_local: LocalId,
    },
    /// `PollCheck`, parking/cancellable call, or exit occurred between a
    /// `commits_grant: true` call and `ArmExitAction`.
    PollBeforeArmingGrant {
        /// Block containing the `commits_grant: true` acquisition call.
        grant_block: BlockId,
    },
    /// Displaced `RcDec` executed before destination write(s) completed
    /// (`guide/src/structs-and-classes.md#deterministic-final-cleanup-with-drop`; historical design archive: `book/memory.md#what-cleanup-sees-during-assignment`).
    DisplacedRcDecBeforeWriteComplete {
        /// Destination place whose write had not finished when `RcDec` ran.
        place: Place,
    },
    /// Cross-task publication of a `reaches_cycle` or `relies_on_drain` payload
    /// lacks a dominating `FlushSuspects`.
    MissingFlushSuspects {
        /// Argument index in `Call::args`.
        arg_index: usize,
    },
    /// Candidate-producing `RcDec { cyclic: true }` or `PollCheck` intervened
    /// after `FlushSuspects` and before the consuming publication call.
    EffectAfterFlushSuspects,
    /// A sender-side alias of a transferred (`sending`) argument is still live
    /// at the cross-task publication call.
    LiveAliasAtHandoff {
        /// Still-live sender alias local.
        alias: LocalId,
    },
    /// Function exited with cancellation masking still active (`SetCancelMask(true)`).
    UnbalancedCancelMask,
    /// A borrowed mutex or counter escaped or lost its owner.
    InvalidStorageBorrow { local: LocalId },
}

impl VerifyErrorKind {
    /// Stable diagnostic code (`MIR001`..`MIR016`).
    pub const fn code(&self) -> &'static str {
        match self {
            Self::InvalidStructure(_) => "MIR001",
            Self::UninitializedRead { .. } => "MIR002",
            Self::PostMoveUse { .. } => "MIR003",
            Self::LeakedArcLocal { .. } => "MIR004",
            Self::UninitializedReturnSlot => "MIR005",
            Self::UnconsumedExitAction { .. } => "MIR006",
            Self::DoubleArmExitAction { .. } => "MIR007",
            Self::ConsumeUnarmedExitAction { .. } => "MIR008",
            Self::UndrainedChildScope { .. } => "MIR009",
            Self::PollBeforeArmingGrant { .. } => "MIR010",
            Self::DisplacedRcDecBeforeWriteComplete { .. } => "MIR011",
            Self::MissingFlushSuspects { .. } => "MIR012",
            Self::EffectAfterFlushSuspects => "MIR013",
            Self::LiveAliasAtHandoff { .. } => "MIR014",
            Self::UnbalancedCancelMask => "MIR015",
            Self::InvalidStorageBorrow { .. } => "MIR016",
        }
    }
}

/// Structured MIR verification error with block location and source span.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyError {
    /// Function symbol where verification failed.
    pub function: String,
    /// Basic block where the violation was observed.
    pub block: BlockId,
    /// Statement index inside `block` (`None` if terminator or function-level).
    pub stmt_index: Option<usize>,
    /// Violation kind.
    pub kind: VerifyErrorKind,
    /// Source span for diagnostics.
    pub span: Span,
    /// Human-readable explanation.
    pub message: String,
}

impl VerifyError {
    /// Converts this verification error into a [`Diagnostic`].
    pub fn to_diagnostic(&self) -> Diagnostic {
        let mut diag = Diagnostic::error(format!(
            "MIR verification failed in `{}` at {}: {}",
            self.function, self.block, self.message
        ))
        .with_code(self.kind.code());
        if !self.span.is_dummy() {
            diag = diag.with_primary_label(self.span, self.message.clone());
        }
        diag
    }
}

impl fmt::Display for VerifyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "[{}] {} ({}",
            self.kind.code(),
            self.function,
            self.block
        )?;
        if let Some(idx) = self.stmt_index {
            write!(f, " stmt #{idx}")?;
        }
        write!(f, "): {}", self.message)
    }
}

impl std::error::Error for VerifyError {}

/// Verifies every function in `module`, returning all verification errors found.
pub fn verify_module(module: &MirModule) -> Result<(), Vec<VerifyError>> {
    let mut errors = Vec::new();
    if let Some(entry) = module.entry_fn
        && module.function(entry).map(|f| f.id) != Some(entry)
    {
        let message = "process entry point does not reference a function in this module".to_owned();
        errors.push(VerifyError {
            function: module.name.clone(),
            block: BlockId::ENTRY,
            stmt_index: None,
            kind: VerifyErrorKind::InvalidStructure(message.clone()),
            span: Span::DUMMY,
            message,
        });
    }
    for func in &module.functions {
        if let Err(mut fn_errors) = verify_function(module, func) {
            errors.append(&mut fn_errors);
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// Verifies a single [`MirFunction`] against `module` and emits any failures into `bag`.
pub fn verify_function_diagnostics(
    module: &MirModule,
    func: &MirFunction,
    bag: &mut DiagnosticBag,
) -> bool {
    match verify_function(module, func) {
        Ok(()) => true,
        Err(errs) => {
            for e in errs {
                bag.emit(e.to_diagnostic());
            }
            false
        }
    }
}

/// Verifies structural and dataflow invariants for a single [`MirFunction`].
pub fn verify_function(module: &MirModule, func: &MirFunction) -> Result<(), Vec<VerifyError>> {
    let mut errors = Vec::new();
    check_structure(module, func, &mut errors);
    errors.extend(check_storage_borrows(module, func));
    if !errors.is_empty() {
        return Err(errors);
    }

    run_dataflow_verification(module, func, &mut errors);
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

// ---------------------------------------------------------------------------
// Structural Verification
// ---------------------------------------------------------------------------

/// Raw storage may have compiler-generated lifetime pins while a helper
/// parks. None of those pins is a source-level owner. Check before ARC can
/// fold a last-use copy into a move, then again on the executable MIR.
pub(crate) fn check_storage_borrows(module: &MirModule, func: &MirFunction) -> Vec<VerifyError> {
    let mut errors = Vec::new();
    if func.borrowed_params.is_empty() {
        return errors;
    }
    let mut report = |local: LocalId, block, idx, span, detail: &str| {
        errors.push(VerifyError {
            function: func.symbol.clone(),
            block,
            stmt_index: idx,
            kind: VerifyErrorKind::InvalidStorageBorrow { local },
            span,
            message: format!("invalid storage borrow of {local}: {detail}"),
        });
    };
    for &id in &func.borrowed_params {
        if !func.params.contains(&id)
            || !func.local_decl(id).is_some_and(|d| d.ty.is_storage(module))
        {
            report(
                id,
                BlockId::ENTRY,
                None,
                func.span,
                "expected a mutex or atomic parameter",
            );
        }
    }
    // Projected fields reached through a borrow (e.g. the protected
    // Int) are ordinary values. Only follow the raw storage itself.
    let mut aliases = func.borrowed_params.clone();
    loop {
        let size = aliases.len();
        for block in &func.blocks {
            for stmt in &block.statements {
                if let StatementKind::Assign {
                    dest,
                    value: Rvalue::Use(op),
                } = &stmt.kind
                    && dest.is_local()
                    && op
                        .place()
                        .is_some_and(|p| p.is_local() && aliases.contains(&p.local))
                {
                    aliases.insert(dest.local);
                }
            }
        }
        if aliases.len() == size {
            break;
        }
    }
    let borrowed = |op: &Operand| {
        op.place()
            .filter(|p| p.is_local() && aliases.contains(&p.local))
            .map(|p| p.local)
    };
    for block in &func.blocks {
        for (idx, stmt) in block.statements.iter().enumerate() {
            let mut reject = |local, why| report(local, block.id, Some(idx), stmt.span, why);
            match &stmt.kind {
                StatementKind::Assign { dest, value } => {
                    if dest.is_local() && func.borrowed_params.contains(&dest.local) {
                        reject(dest.local, "replacing a borrowed parameter");
                    }
                    value.for_each_operand(|op| {
                        let Some(id) = borrowed(op) else { return };
                        if matches!(op, Operand::Move(_)) && func.borrowed_params.contains(&id) {
                            reject(id, "moving the caller's storage");
                        } else if matches!(
                            value,
                            Rvalue::AllocClass { .. }
                                | Rvalue::Aggregate { .. }
                                | Rvalue::BoxExistential { .. }
                        ) || matches!(value, Rvalue::Use(_))
                            && (!dest.is_local()
                                || dest.local == LocalId::RETURN_PLACE
                                || func
                                    .local_decl(dest.local)
                                    .is_some_and(|d| d.kind == LocalKind::User))
                        {
                            reject(id, "returning or storing a borrowed handle");
                        }
                    });
                }
                StatementKind::RcDec { place, .. }
                    if place.is_local() && func.borrowed_params.contains(&place.local) =>
                {
                    reject(place.local, "releasing the caller's claim");
                }
                StatementKind::StorageDead(id) if func.borrowed_params.contains(id) => {
                    reject(*id, "ending the caller's storage lifetime");
                }
                _ => {}
            }
        }
        if let Some(term) = &block.terminator
            && let TerminatorKind::Call { args, .. } = &term.kind
        {
            for arg in args {
                if matches!(arg, Operand::Move(_))
                    && let Some(id) = borrowed(arg)
                    && func.borrowed_params.contains(&id)
                {
                    report(
                        id,
                        block.id,
                        None,
                        term.span,
                        "transferring the caller's storage",
                    );
                }
            }
        }
    }
    errors
}

/// A closure can drop its Send guarantee. A boxed value can drop that or trailing bounds without
/// changing its slot layout. Other conversions must explicitly box again.
pub(crate) fn compatible_value(expected: &MirType, actual: &MirType) -> bool {
    match (expected, actual) {
        (
            MirType::Existential { traits, is_send },
            MirType::Existential {
                traits: source,
                is_send: send,
            },
        ) => (!is_send || *send) && source.starts_with(traits),
        (
            MirType::Closure {
                abi,
                params,
                ret,
                is_send,
            },
            MirType::Closure {
                abi: source_abi,
                params: source_params,
                ret: source_ret,
                is_send: send,
            },
        ) => {
            (!is_send || *send) && abi == source_abi && params == source_params && ret == source_ret
        }
        _ => expected == actual,
    }
}

/// Find the return type independently of the caller's destination. An
/// unresolved direct ID is possible when checking an isolated MIR function.
/// Dynamic witnesses are checked against their selected requirement below.
fn known_call_result<'a>(
    module: &'a MirModule,
    func: &'a MirFunction,
    callee: &MirCallee,
) -> Option<(&'a str, &'a MirType)> {
    let id = match callee {
        MirCallee::Direct(id) => *id,
        MirCallee::Witness { table, slot } => *module.witness_table(*table)?.methods.get(*slot)?,
        MirCallee::Closure(place) | MirCallee::FnPtr(place) => {
            return match module.place_ty_ref(func, place)? {
                MirType::Closure { ret, .. } => Some(("closure", ret)),
                MirType::FnPtr { ret, .. } => Some(("function pointer", ret)),
                _ => None,
            };
        }
        MirCallee::DynamicWitness { .. }
        | MirCallee::Runtime(_)
        | MirCallee::Builtin(_)
        | MirCallee::Foreign(_) => return None,
    };
    let target = if id == func.id {
        func
    } else {
        module.function(id)?
    };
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
        && let Some(MirType::Closure {
            abi, params, ret, ..
        }) = args
            .get(payload)
            .and_then(Operand::place)
            .and_then(|p| module.place_ty_ref(func, p))
    {
        if !matches!(abi, crate::ClosureAbi::Outcome(None)) {
            return Err(
                "runtime callback requires a cancellable closure without a separate error payload"
                    .into(),
            );
        }
        if matches!(publication, Publication::Spawn) && (!params.is_empty() || !ret.is_void()) {
            return Err("spawn callback must take no arguments and return Void".into());
        }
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

fn check_structure(module: &MirModule, func: &MirFunction, errors: &mut Vec<VerifyError>) {
    let push_struct_err = |errors: &mut Vec<VerifyError>,
                           block: BlockId,
                           stmt: Option<usize>,
                           span: Span,
                           msg: String| {
        errors.push(VerifyError {
            function: func.symbol.clone(),
            block,
            stmt_index: stmt,
            kind: VerifyErrorKind::InvalidStructure(msg.clone()),
            span,
            message: msg,
        });
    };

    if module.entry_fn == Some(func.id) && !func.params.is_empty() {
        push_struct_err(
            errors,
            BlockId::ENTRY,
            None,
            func.span,
            "the process entry point must take no arguments".to_owned(),
        );
    }

    if func.locals.is_empty() {
        push_struct_err(
            errors,
            BlockId::ENTRY,
            None,
            func.span,
            "function is missing reserved return slot `_0`".to_owned(),
        );
        return;
    }

    if func.locals[0].kind != LocalKind::Return {
        push_struct_err(
            errors,
            BlockId::ENTRY,
            None,
            func.locals[0].span,
            "local `_0` must have `LocalKind::Return`".to_owned(),
        );
    }

    if func.locals[0].ty != func.return_ty {
        push_struct_err(
            errors,
            BlockId::ENTRY,
            None,
            func.locals[0].span,
            "local `_0` type does not match `MirFunction::return_ty`".to_owned(),
        );
    }

    if func.blocks.is_empty() {
        push_struct_err(
            errors,
            BlockId::ENTRY,
            None,
            func.span,
            "function has no entry basic block `bb0`".to_owned(),
        );
        return;
    }

    if func.scopes.is_empty() {
        push_struct_err(
            errors,
            BlockId::ENTRY,
            None,
            func.span,
            "function has no root scope `scope#0`".to_owned(),
        );
    }

    for &param_id in &func.params {
        if param_id.index() >= func.locals.len() || param_id == LocalId::RETURN_PLACE {
            push_struct_err(
                errors,
                BlockId::ENTRY,
                None,
                func.span,
                format!("invalid parameter local {param_id}"),
            );
        }
    }

    // These local IDs are consumed by dataflow even though they never occur
    // as ordinary operand places. Diagnose them before indexing the state.
    for local in &func.locals {
        if let Some(tracked) = local.kind.tracked_slot()
            && func.local_decl(tracked).is_none()
        {
            push_struct_err(
                errors,
                BlockId::ENTRY,
                None,
                local.span,
                format!("flag tracks out-of-bounds local {tracked}"),
            );
        }
    }
    for action in &func.exit_actions {
        if let Some(resource) = action.resource_local
            && func.local_decl(resource).is_none()
        {
            push_struct_err(
                errors,
                BlockId::ENTRY,
                None,
                action.span,
                format!(
                    "exit action {} refers to out-of-bounds local {resource}",
                    action.id
                ),
            );
        }
    }
    let check_place = |place: &Place,
                       bb: BlockId,
                       stmt_idx: Option<usize>,
                       span: Span,
                       errors: &mut Vec<VerifyError>| {
        if place.local.index() >= func.locals.len() {
            push_struct_err(
                errors,
                bb,
                stmt_idx,
                span,
                format!("out-of-bounds local {} in place", place.local),
            );
            return;
        }
        for proj in &place.projections {
            if let Projection::Index(idx_local) = proj
                && idx_local.index() >= func.locals.len()
            {
                push_struct_err(
                    errors,
                    bb,
                    stmt_idx,
                    span,
                    format!("out-of-bounds index local {idx_local}"),
                );
            }
        }
        if !place.is_local() && module.place_ty_ref(func, place).is_none() {
            push_struct_err(
                errors,
                bb,
                stmt_idx,
                span,
                format!("invalid projection on place `{}`", format_place(place)),
            );
        }
    };

    for (b_idx, block) in func.blocks.iter().enumerate() {
        let bb = BlockId::new(b_idx as u32);
        if block.id != bb {
            push_struct_err(
                errors,
                bb,
                None,
                func.span,
                format!("block at index {b_idx} has mismatched id {}", block.id),
            );
        }

        for (s_idx, stmt) in block.statements.iter().enumerate() {
            match &stmt.kind {
                StatementKind::Assign { dest, value } => {
                    check_place(dest, bb, Some(s_idx), stmt.span, errors);
                    value.for_each_place(|p| check_place(p, bb, Some(s_idx), stmt.span, errors));
                    let promoted = matches!(value, Rvalue::Use(Operand::Move(source))
                    if valid_promotion(
                        block.statements[..s_idx].iter().rev().map(promotion),
                        Some(source),
                        Some(Promotion::Whole),
                    ));
                    if let Err(message) = closures::assignment(module, func, dest, value, promoted)
                    {
                        push_struct_err(errors, bb, Some(s_idx), stmt.span, message.into());
                    }
                    match value {
                        Rvalue::SameBuffer(a, b) => {
                            let ty = module.place_ty_ref(func, a);
                            // Subscripts produce owned copies, not borrowed handles.
                            if !matches!(
                                ty,
                                Some(
                                    MirType::Array(_)
                                        | MirType::Dict(..)
                                        | MirType::Set(_)
                                        | MirType::String
                                )
                            ) || ty != module.place_ty_ref(func, b)
                                || !matches!(module.place_ty_ref(func, dest), Some(MirType::Bool))
                                || a.projections
                                    .iter()
                                    .chain(&b.projections)
                                    .any(|p| matches!(p, Projection::Index(_)))
                            {
                                push_struct_err(errors, bb, Some(s_idx), stmt.span,
                                    "SameBuffer requires two borrowable collections or strings of the same type and a Bool destination".to_owned());
                            }
                        }
                        Rvalue::AllocClass { class_id, .. }
                            if module.class_def(*class_id).is_none() =>
                        {
                            push_struct_err(
                                errors,
                                bb,
                                Some(s_idx),
                                stmt.span,
                                format!("unknown class id {class_id}"),
                            );
                        }
                        Rvalue::Use(op) => {
                            if let Some(
                                expected @ (MirType::Existential { .. } | MirType::Class(_)),
                            ) = module.place_ty_ref(func, dest)
                                && let Some(actual) = module.operand_ty(func, op)
                                && !compatible_value(expected, &actual)
                            {
                                push_struct_err(
                                    errors,
                                    bb,
                                    Some(s_idx),
                                    stmt.span,
                                    if matches!(expected, MirType::Existential { .. }) {
                                        "existential assignment requires a compatible boxed value"
                                            .to_owned()
                                    } else {
                                        format!(
                                            "cannot assign `{}` to class slot of type `{}`",
                                            format_type(module, &actual),
                                            format_type(module, expected)
                                        )
                                    },
                                );
                            }
                        }
                        Rvalue::BoxExistential { operand, witness } => {
                            if let Err(message) = check_box(module, func, dest, operand, *witness) {
                                push_struct_err(
                                    errors,
                                    bb,
                                    Some(s_idx),
                                    stmt.span,
                                    format!("{message} ({witness})"),
                                );
                            }
                        }
                        _ => {}
                    }
                }
                StatementKind::WeakStore { dest, value } => {
                    check_place(dest, bb, Some(s_idx), stmt.span, errors);
                    if let Some(p) = value.place() {
                        check_place(p, bb, Some(s_idx), stmt.span, errors);
                    }
                }
                StatementKind::WeakClear(p)
                | StatementKind::RcInc(p)
                | StatementKind::RcDec { place: p, .. }
                | StatementKind::MakeShared(p)
                | StatementKind::MakeSharedLeaves(p) => {
                    check_place(p, bb, Some(s_idx), stmt.span, errors);
                }
                StatementKind::ArmExitAction(id) | StatementKind::ConsumeExitAction(id) => {
                    if id.index() >= func.exit_actions.len() {
                        push_struct_err(
                            errors,
                            bb,
                            Some(s_idx),
                            stmt.span,
                            format!("out-of-bounds exit action {id}"),
                        );
                    }
                }
                StatementKind::StorageLive(local) | StatementKind::StorageDead(local) => {
                    if local.index() >= func.locals.len() {
                        push_struct_err(
                            errors,
                            bb,
                            Some(s_idx),
                            stmt.span,
                            format!("out-of-bounds local {local}"),
                        );
                    }
                }
                StatementKind::FlushSuspects
                | StatementKind::SetCancelMask(_)
                | StatementKind::PollCheck => {}
            }
        }

        match &block.terminator {
            None => {
                push_struct_err(
                    errors,
                    bb,
                    None,
                    func.span,
                    format!("basic block {bb} is missing a terminator"),
                );
            }
            Some(term) => {
                for succ in term.kind.successors() {
                    if succ.index() >= func.blocks.len() {
                        push_struct_err(
                            errors,
                            bb,
                            None,
                            term.span,
                            format!("terminator targets out-of-bounds block {succ}"),
                        );
                    }
                }
                term.kind.for_each_operand(|op| {
                    if let Some(p) = op.place() {
                        check_place(p, bb, None, term.span, errors);
                    }
                });
                // An outcome's payload space is determined by the declared
                // signature, even when the closure is passed through a helper.
                if let TerminatorKind::PropagateError { error: Some(op) } = &term.kind
                    && let Some(actual) = module.operand_ty(func, op)
                    && !compatible_value(func.error_ty.as_ref().unwrap_or(&MirType::Void), &actual)
                {
                    push_struct_err(
                        errors,
                        bb,
                        None,
                        term.span,
                        "error payload does not match the declared error type".into(),
                    );
                }
                if let TerminatorKind::Call {
                    dest,
                    callee,
                    args,
                    handoff,
                    ok,
                    err,
                    cancel,
                    ..
                } = &term.kind
                {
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
                        push_struct_err(
                            errors,
                            bb,
                            None,
                            term.span,
                            format!(
                                "{symbol} requires a cancellation edge distinct from normal return"
                            ),
                        );
                    }
                    if let Err(message) = closures::call(
                        module,
                        func,
                        callee,
                        args,
                        err.is_some() || cancel.is_some(),
                    ) {
                        push_struct_err(errors, bb, None, term.span, message.into());
                    }
                    if let MirCallee::DynamicWitness { slot, requirement } = callee
                        && let Err(message) = check_dynamic_witness(
                            module,
                            func,
                            args,
                            dest.as_ref(),
                            *slot,
                            *requirement,
                        )
                    {
                        push_struct_err(
                            errors,
                            bb,
                            None,
                            term.span,
                            format!("{message} (slot {slot})"),
                        );
                    }
                    if let Err(message) =
                        check_publication(module, func, callee, args, handoff.as_deref())
                    {
                        push_struct_err(errors, bb, None, term.span, message);
                    }
                    if let Some(site) = handoff {
                        for arg in &site.args {
                            if arg.arg_index >= args.len() {
                                push_struct_err(
                                    errors,
                                    bb,
                                    None,
                                    term.span,
                                    format!("out-of-bounds handoff argument #{}", arg.arg_index),
                                );
                            }
                            for &alias in &arg.aliases {
                                if func.local_decl(alias).is_none() {
                                    push_struct_err(
                                        errors,
                                        bb,
                                        None,
                                        term.span,
                                        format!("out-of-bounds handoff alias {alias}"),
                                    );
                                }
                            }
                        }
                    }
                    if let Some(p) = dest {
                        check_place(p, bb, None, term.span, errors);
                        // None discards a result. An explicit Void slot still
                        // has a type and cannot hold a returned value.
                        if let Some((name, actual)) = known_call_result(module, func, callee)
                            && let Some(expected) = module.place_ty_ref(func, p)
                            && !compatible_value(expected, actual)
                        {
                            push_struct_err(
                                errors,
                                bb,
                                None,
                                term.span,
                                format!(
                                    "call to `{name}` returns `{}` but destination `{}` has type `{}`",
                                    format_type(module, actual),
                                    format_place(p),
                                    format_type(module, expected)
                                ),
                            );
                        }
                    }
                    if let MirCallee::Closure(cp) | MirCallee::FnPtr(cp) = callee {
                        check_place(cp, bb, None, term.span, errors);
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Forward Dataflow Lattice & Abstract Interpretation
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(kani, derive(kani::Arbitrary))]
enum SlotState {
    Uninit,
    Moved,
    Init,
    MaybeInit,
}

#[cfg(any(kani, test))]
mod slot_contracts;

impl SlotState {
    /// A slot is readable only if every path initialized it. Even a single
    /// initialized path leaves a possible ARC obligation. With no live claim,
    /// a move on either path takes precedence over an uninitialized diagnostic.
    #[cfg_attr(kani, kani::ensures(|result| slot_contracts::valid(self, other, *result)))]
    fn join(self, other: Self) -> Self {
        match (self, other) {
            (Self::Uninit, Self::Uninit) => Self::Uninit,
            (Self::Moved, Self::Moved)
            | (Self::Uninit, Self::Moved)
            | (Self::Moved, Self::Uninit) => Self::Moved,
            (Self::Init, Self::Init) => Self::Init,
            _ => Self::MaybeInit,
        }
    }

    const fn is_live(self) -> bool {
        matches!(self, Self::Init | Self::MaybeInit)
    }
}

/// Update every local before asking the worklist to revisit this block.
/// Both predecessors describe the same function's local table.
fn join_slots(slots: &mut [SlotState], incoming: &[SlotState]) -> bool {
    let mut changed = false;
    for (slot, &inc) in slots.iter_mut().zip(incoming) {
        let next = slot.join(inc);
        if next != *slot {
            *slot = next;
            changed = true;
        }
    }
    changed
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArmState {
    Unarmed,
    Armed,
    MaybeArmed,
}

impl ArmState {
    const fn join(self, other: Self) -> Self {
        match (self, other) {
            (Self::Unarmed, Self::Unarmed) => Self::Unarmed,
            (Self::Armed, Self::Armed) => Self::Armed,
            _ => Self::MaybeArmed,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FlushState {
    /// `FlushSuspects` ran on every incoming path with no subsequent suspect-producing effect.
    Clean,
    /// At least one incoming path has not executed `FlushSuspects`.
    NotFlushed,
    /// `FlushSuspects` ran, then a candidate-producing `RcDec` / `PollCheck` intervened.
    DirtyAfterFlush,
}

impl FlushState {
    /// Monotone join: `Clean < NotFlushed < DirtyAfterFlush`.
    const fn join(self, other: Self) -> Self {
        match (self, other) {
            (Self::Clean, Self::Clean) => Self::Clean,
            (Self::DirtyAfterFlush, _) | (_, Self::DirtyAfterFlush) => Self::DirtyAfterFlush,
            _ => Self::NotFlushed,
        }
    }
}

/// Abstract state at a CFG point.
#[derive(Debug, Clone, PartialEq, Eq)]
struct BlockState {
    slots: Vec<SlotState>,
    /// A true flag proves initialization. Only a drop flag also proves
    /// that its tracked slot is empty on the false edge.
    synced_flags: BTreeSet<LocalId>,
    /// `DropFlag`s cleared to `false` immediately before a block terminator (`Call`)
    /// that moves the tracked local on entry (resynchronized by `apply_operand_move`).
    pre_cleared_flags: BTreeSet<LocalId>,
    armed_actions: Vec<ArmState>,
    active_scopes: BTreeSet<LocalId>,
    pending_grants: grants::Pending,
    flush_state: FlushState,
    cancel_masked: bool,
    /// Maps a temporary local holding a displaced old claim back to the place it came from,
    /// until that place is overwritten.
    displaced_from: BTreeMap<LocalId, BTreeSet<Place>>,
}

impl BlockState {
    /// A write to either side of a flag/slot pair invalidates its old proof.
    /// Constant flag assignments can immediately establish a new one.
    fn overwrite(
        &mut self,
        local: LocalId,
        value: SlotState,
        tracked_to_flags: &BTreeMap<LocalId, Vec<LocalId>>,
    ) {
        self.pending_grants.overwrite(local);
        self.slots[local.index()] = value;
        if !self.synced_flags.is_empty() || !self.pre_cleared_flags.is_empty() {
            self.synced_flags.remove(&local);
            self.pre_cleared_flags.remove(&local);
            if let Some(flags) = tracked_to_flags.get(&local) {
                for flag in flags {
                    self.synced_flags.remove(flag);
                    self.pre_cleared_flags.remove(flag);
                }
            }
        }
    }

    fn entry(func: &MirFunction) -> Self {
        let mut slots = vec![SlotState::Uninit; func.locals.len()];
        for &param in &func.params {
            slots[param.index()] = SlotState::Init;
        }
        Self {
            slots,
            synced_flags: BTreeSet::new(),
            pre_cleared_flags: BTreeSet::new(),
            armed_actions: vec![ArmState::Unarmed; func.exit_actions.len()],
            active_scopes: BTreeSet::new(),
            pending_grants: grants::Pending::default(),
            flush_state: FlushState::NotFlushed,
            cancel_masked: func.is_exit_action,
            displaced_from: BTreeMap::new(),
        }
    }

    /// Joins `incoming` into `self`. Returns `true` if `self` changed.
    fn join_from(&mut self, incoming: &Self) -> bool {
        let mut changed = join_slots(&mut self.slots, &incoming.slots);

        if !self.pre_cleared_flags.is_empty() {
            self.pre_cleared_flags.clear();
            changed = true;
        }
        let synced_before = self.synced_flags.len();
        self.synced_flags
            .retain(|id| incoming.synced_flags.contains(id));
        changed |= self.synced_flags.len() != synced_before;

        for (arm, &inc) in self.armed_actions.iter_mut().zip(&incoming.armed_actions) {
            let next = arm.join(inc);
            if next != *arm {
                *arm = next;
                changed = true;
            }
        }

        for &sc in &incoming.active_scopes {
            if self.active_scopes.insert(sc) {
                changed = true;
            }
        }

        changed |= self.pending_grants.join_from(&incoming.pending_grants);

        let next_flush = self.flush_state.join(incoming.flush_state);
        if next_flush != self.flush_state {
            self.flush_state = next_flush;
            changed = true;
        }

        if incoming.cancel_masked && !self.cancel_masked {
            self.cancel_masked = true;
            changed = true;
        }

        for (tmp, places) in &incoming.displaced_from {
            let entry = self.displaced_from.entry(*tmp).or_default();
            for p in places {
                if entry.insert(p.clone()) {
                    changed = true;
                }
            }
        }

        changed
    }
}

fn run_dataflow_verification(
    module: &MirModule,
    func: &MirFunction,
    errors: &mut Vec<VerifyError>,
) {
    // One result slot can have both a join flag and an ARC drop flag.
    let mut tracked_to_flags: BTreeMap<LocalId, Vec<LocalId>> = BTreeMap::new();
    for (idx, decl) in func.locals.iter().enumerate() {
        if let Some(tracked) = decl.kind.tracked_slot() {
            tracked_to_flags
                .entry(tracked)
                .or_default()
                .push(LocalId::new(idx as u32));
        }
    }

    let mut flow = Dataflow::new(func);
    while let Some(bb) = flow.worklist.pop_front() {
        flow.queued[bb.index()] = false;
        let Some(mut state) = flow.entries[bb.index()].clone() else {
            continue;
        };
        transfer_block(
            module,
            func,
            &func.blocks[bb.index()],
            &tracked_to_flags,
            &mut state,
            errors,
            Some(&mut flow),
        );
    }

    // Report in source block order, even when loops needed repeated visits.
    // The fixed point is final. Consume each input and skip all edge updates.
    for (block, entry) in func.blocks.iter().zip(flow.entries) {
        if let Some(mut state) = entry {
            transfer_block(
                module,
                func,
                block,
                &tracked_to_flags,
                &mut state,
                errors,
                None,
            );
        }
    }
}

/// Each pending block reads the latest merged input when popped. A second
/// change while it is queued needs no additional visit.
struct Dataflow {
    entries: Vec<Option<BlockState>>,
    queued: Vec<bool>,
    worklist: VecDeque<BlockId>,
}

impl Dataflow {
    fn new(func: &MirFunction) -> Self {
        let mut entries = vec![None; func.blocks.len()];
        let mut queued = vec![false; func.blocks.len()];
        entries[BlockId::ENTRY.index()] = Some(BlockState::entry(func));
        queued[BlockId::ENTRY.index()] = true;
        Self {
            entries,
            queued,
            worklist: VecDeque::from([BlockId::ENTRY]),
        }
    }

    fn propagate(&mut self, target: BlockId, state: &BlockState) {
        let idx = target.index();
        let changed = match &mut self.entries[idx] {
            Some(entry) => entry.join_from(state),
            slot @ None => {
                *slot = Some(state.clone());
                true
            }
        };
        if changed && !self.queued[idx] {
            self.queued[idx] = true;
            self.worklist.push_back(target);
        }
    }
}

fn transfer_block(
    module: &MirModule,
    func: &MirFunction,
    block: &crate::ir::BasicBlock,
    tracked_to_flags: &BTreeMap<LocalId, Vec<LocalId>>,
    state: &mut BlockState,
    errors: &mut Vec<VerifyError>,
    flow: Option<&mut Dataflow>,
) {
    let emit_errors = flow.is_none();
    // Only diagnostic replay needs the order of writes and releases.
    // 1. Direct `RcDec(P)` followed by `Assign(P, ...)` in the same block without an
    //    intervening write to `P` (or `StorageDead`) is a release-before-install bug!
    let mut rc_dec_places_in_block: BTreeMap<Place, (usize, Span)> = BTreeMap::new();
    // 2. Partial field writes to a base place `B` (e.g. `B.f0 = ...`): if `RcDec`
    //    releases a claim displaced from `B` (or a sibling field of `B`) before
    //    a subsequent write `B.f1 = ...`, flag interleaved replacement!
    let mut partial_writes_before_rc_dec: Vec<(Place, usize)> = Vec::new();
    let mut rc_dec_displaced_parents: Vec<(Place, usize, Span)> = Vec::new();
    let mut recent_rc_inc_places: BTreeSet<Place> = BTreeSet::new();

    for (s_idx, stmt) in block.statements.iter().enumerate() {
        transfer_statement(
            module,
            func,
            block.id,
            s_idx,
            stmt,
            tracked_to_flags,
            state,
            &mut rc_dec_places_in_block,
            &mut partial_writes_before_rc_dec,
            &mut rc_dec_displaced_parents,
            &mut recent_rc_inc_places,
            errors,
            emit_errors,
        );
    }

    let Some(term) = &block.terminator else {
        return;
    };

    transfer_terminator(
        module,
        func,
        block.id,
        term,
        tracked_to_flags,
        state,
        errors,
        flow,
    );
}

#[allow(clippy::too_many_arguments)]
fn transfer_statement(
    module: &MirModule,
    func: &MirFunction,
    bb: BlockId,
    s_idx: usize,
    stmt: &Statement,
    tracked_to_flags: &BTreeMap<LocalId, Vec<LocalId>>,
    state: &mut BlockState,
    rc_dec_places_in_block: &mut BTreeMap<Place, (usize, Span)>,
    partial_writes_before_rc_dec: &mut Vec<(Place, usize)>,
    rc_dec_displaced_parents: &mut Vec<(Place, usize, Span)>,
    recent_rc_inc_places: &mut BTreeSet<Place>,
    errors: &mut Vec<VerifyError>,
    emit_errors: bool,
) {
    match &stmt.kind {
        StatementKind::Assign { dest, value } => {
            // 1. Check all operand reads in RHS before updating destination.
            check_rvalue_reads(
                func,
                bb,
                s_idx,
                stmt.span,
                value,
                state,
                errors,
                emit_errors,
            );

            // Detect stashing a displaced old claim into a temporary local:
            // `_old = Move(P)` or `_old = Copy(P)` where `P` is a projected/ARC place
            // and `P` was NOT just explicitly retained via `RcInc(P)` for a fresh copy.
            let mut stashed_source: Option<Place> = None;
            if dest.is_local()
                && let Rvalue::Use(Operand::Move(src) | Operand::Copy(src)) = value
            {
                let was_fresh_copy = matches!(value, Rvalue::Use(Operand::Copy(_)))
                    && (src.is_array_element() || recent_rc_inc_places.remove(src));
                let src_needs_arc = module
                    .place_ty(func, src)
                    .is_some_and(|ty| ty.needs_arc(module));
                if src_needs_arc && !was_fresh_copy {
                    // Only treat whole-local Move as displacement if the source is an ARC place
                    // that might be overwritten (or any projected place like `screen.state` or
                    // `screen.state.token`).
                    if !src.is_local() || matches!(value, Rvalue::Use(Operand::Move(_))) {
                        stashed_source = Some(src.clone());
                    }
                }
            }
            recent_rc_inc_places.clear();

            // Apply moves in RHS operands.
            apply_rvalue_moves(func, value, tracked_to_flags, state);

            // 2. Check base local of projected destination (must be initialized!).
            if !dest.is_local() {
                check_place_read(
                    func,
                    bb,
                    Some(s_idx),
                    stmt.span,
                    dest,
                    state,
                    errors,
                    emit_errors,
                );
            }

            if emit_errors {
                if let Some((dec_idx, dec_span)) = rc_dec_places_in_block.remove(dest) {
                    errors.push(VerifyError {
                        function: func.symbol.clone(),
                        block: bb,
                        stmt_index: Some(dec_idx),
                        kind: VerifyErrorKind::DisplacedRcDecBeforeWriteComplete {
                            place: dest.clone(),
                        },
                        span: dec_span,
                        message: format!(
                            "displaced `RcDec({})` executed before destination write completed",
                            format_place(dest)
                        ),
                    });
                }

                // A release between two sibling writes splits one replacement.
                if let Some(parent) = dest.parent() {
                    for (origin, dec_idx, dec_span) in rc_dec_displaced_parents.iter() {
                        if !parent.is_prefix_of(origin) {
                            continue;
                        }
                        let had_sibling_write =
                            partial_writes_before_rc_dec.iter().any(|(w, idx)| {
                                *idx < *dec_idx
                                    && w != dest
                                    && w.projections.len() == dest.projections.len()
                                    && parent.is_prefix_of(w)
                            });
                        if had_sibling_write {
                            errors.push(VerifyError {
                                function: func.symbol.clone(),
                                block: bb,
                                stmt_index: Some(*dec_idx),
                                kind: VerifyErrorKind::DisplacedRcDecBeforeWriteComplete {
                                    place: parent.clone(),
                                },
                                span: *dec_span,
                                message: format!(
                                    "displaced `RcDec` for `{}` ran between field writes of `{}`",
                                    format_place(origin),
                                    format_place(&parent)
                                ),
                            });
                        }
                    }
                    partial_writes_before_rc_dec.push((dest.clone(), s_idx));
                }
            }

            // 4. Clear any pending displaced claims whose source place is now overwritten by `dest`.
            for places in state.displaced_from.values_mut() {
                places.retain(|p| !dest.is_prefix_of(p));
            }
            state.displaced_from.retain(|_, places| !places.is_empty());

            // Record newly stashed displaced claim (if RHS moved/copied an ARC place into temp).
            if let Some(src) = stashed_source {
                // Only record as pending displacement if `src` is a projected place (class/struct
                // field) OR `src` was moved out of a mutable local that could be overwritten.
                let track_displacement = !src.is_local()
                    || func
                        .local_decl(src.local)
                        .is_some_and(|d| d.is_mutable && d.kind != LocalKind::Temp);
                if track_displacement {
                    state
                        .displaced_from
                        .entry(dest.local)
                        .or_default()
                        .insert(src);
                }
            }

            // 5. Update destination local initialization state & drop-flag sync.
            if dest.is_local() {
                let local = dest.local;
                state.overwrite(local, SlotState::Init, tracked_to_flags);
                if let Some(decl) = func.local_decl(local)
                    && let Some(tracked) = decl.kind.tracked_slot()
                    && let Rvalue::Use(Operand::Const(crate::ir::MirConst::Bool(val))) = value
                {
                    let tracked_state = state.slots[tracked.index()];
                    let join = matches!(decl.kind, LocalKind::JoinFlag { .. });
                    if (*val && tracked_state == SlotState::Init)
                        || (!*val && (join || !tracked_state.is_live()))
                    {
                        state.synced_flags.insert(local);
                    } else if !*val && tracked_state == SlotState::Init {
                        state.pre_cleared_flags.insert(local);
                    }
                }
            }
        }
        StatementKind::WeakStore { dest, value } => {
            check_place_read(
                func,
                bb,
                Some(s_idx),
                stmt.span,
                dest,
                state,
                errors,
                emit_errors,
            );
            check_operand_read(
                func,
                bb,
                Some(s_idx),
                stmt.span,
                value,
                state,
                errors,
                emit_errors,
            );
            apply_operand_move(func, value, tracked_to_flags, state);
        }
        StatementKind::WeakClear(place) => {
            check_place_read(
                func,
                bb,
                Some(s_idx),
                stmt.span,
                place,
                state,
                errors,
                emit_errors,
            );
        }
        StatementKind::RcInc(place) => {
            check_place_read(
                func,
                bb,
                Some(s_idx),
                stmt.span,
                place,
                state,
                errors,
                emit_errors,
            );
            // An explicit `RcInc` on a local means this local holds an independent
            // copied retain rather than an unretained displaced claim awaiting an
            // overwrite of its source place.
            if place.is_local() {
                state.displaced_from.remove(&place.local);
            }
            recent_rc_inc_places.insert(place.clone());
        }
        StatementKind::RcDec { place, cyclic } => {
            check_place_read(
                func,
                bb,
                Some(s_idx),
                stmt.span,
                place,
                state,
                errors,
                emit_errors,
            );

            // Replacement-order check:
            // If `place` is a temporary holding a displaced claim from a projected place `P`
            // (e.g. `screen.state` or `screen.state.token`) that has NOT YET been overwritten,
            // then releasing it now violates replacement ordering!
            if place.is_local()
                && let Some(origin_places) = state.displaced_from.remove(&place.local)
                && emit_errors
            {
                for origin in origin_places {
                    if !origin.is_local() {
                        // Projected place `origin` has not been overwritten yet!
                        errors.push(VerifyError {
                            function: func.symbol.clone(),
                            block: bb,
                            stmt_index: Some(s_idx),
                            kind: VerifyErrorKind::DisplacedRcDecBeforeWriteComplete {
                                place: origin.clone(),
                            },
                            span: stmt.span,
                            message: format!(
                                "displaced `RcDec({})` (from `{}`) ran before `{}` was overwritten",
                                format_place(place),
                                format_place(&origin),
                                format_place(&origin)
                            ),
                        });
                        rc_dec_displaced_parents.push((origin, s_idx, stmt.span));
                    } else {
                        // Whole local `origin` was moved into `place` and released; if `origin`
                        // is still uninitialized and overwritten later in this block, catch it!
                        rc_dec_places_in_block.insert(origin, (s_idx, stmt.span));
                    }
                }
            } else if emit_errors && !place.is_local() {
                // Direct `RcDec` of a projected field (e.g. `screen.state.token`):
                // record it so if `place` is subsequently overwritten in this block, we reject it!
                rc_dec_places_in_block.insert(place.clone(), (s_idx, stmt.span));
                rc_dec_displaced_parents.push((place.clone(), s_idx, stmt.span));
            }

            // Releasing a whole local releases its owned claim.
            if place.is_local() {
                state.overwrite(place.local, SlotState::Uninit, tracked_to_flags);
            }

            // A cyclic `RcDec` can repopulate the local collector's suspect list!
            if *cyclic && state.flush_state == FlushState::Clean {
                state.flush_state = FlushState::DirtyAfterFlush;
            }
        }
        StatementKind::MakeShared(place) | StatementKind::MakeSharedLeaves(place) => {
            check_place_read(
                func,
                bb,
                Some(s_idx),
                stmt.span,
                place,
                state,
                errors,
                emit_errors,
            );
        }
        StatementKind::FlushSuspects => {
            state.flush_state = FlushState::Clean;
        }
        StatementKind::ArmExitAction(id) => {
            let cur = state.armed_actions[id.index()];
            if cur != ArmState::Unarmed && emit_errors {
                errors.push(VerifyError {
                    function: func.symbol.clone(),
                    block: bb,
                    stmt_index: Some(s_idx),
                    kind: VerifyErrorKind::DoubleArmExitAction { action: *id },
                    span: stmt.span,
                    message: format!("exit action {id} is already armed on an incoming path"),
                });
            }
            state.armed_actions[id.index()] = ArmState::Armed;
            let resource = func.exit_actions[id.index()].resource_local;
            if emit_errors && let Some(local) = resource {
                check_local_initialized(func, bb, Some(s_idx), stmt.span, local, state, errors);
            }
            let allowed = state.pending_grants.arm(*id, resource, func.actor_guard);
            if !allowed && cur == ArmState::Unarmed && emit_errors {
                let message = "actor cleanup requires a granted turn on every incoming path";
                errors.push(VerifyError {
                    function: func.symbol.clone(),
                    block: bb,
                    stmt_index: Some(s_idx),
                    kind: VerifyErrorKind::InvalidStructure(message.into()),
                    span: stmt.span,
                    message: message.into(),
                });
            }
        }
        StatementKind::ConsumeExitAction(id) => {
            let cur = state.armed_actions[id.index()];
            if cur != ArmState::Armed && emit_errors {
                errors.push(VerifyError {
                    function: func.symbol.clone(),
                    block: bb,
                    stmt_index: Some(s_idx),
                    kind: VerifyErrorKind::ConsumeUnarmedExitAction { action: *id },
                    span: stmt.span,
                    message: format!(
                        "cannot consume exit action {id}: action is not definitely armed"
                    ),
                });
            }
            state.armed_actions[id.index()] = ArmState::Unarmed;
        }
        StatementKind::SetCancelMask(masked) => {
            state.cancel_masked = *masked;
        }
        StatementKind::StorageLive(local) => {
            // Starting a fresh storage lifetime resets the slot to Uninit.
            if state.slots[local.index()].is_live()
                && local_needs_arc(module, func, *local)
                && emit_errors
            {
                errors.push(VerifyError {
                    function: func.symbol.clone(),
                    block: bb,
                    stmt_index: Some(s_idx),
                    kind: VerifyErrorKind::LeakedArcLocal { local: *local },
                    span: stmt.span,
                    message: format!(
                        "`StorageLive({local})` overwrites a live owned ARC slot without releasing it"
                    ),
                });
            }
            state.overwrite(*local, SlotState::Uninit, tracked_to_flags);
            rc_dec_places_in_block.remove(&Place::local(*local));
        }
        StatementKind::StorageDead(local) => {
            // `StorageDead` is strictly a lifetime assertion and never releases a claim.
            if state.slots[local.index()].is_live()
                && local_needs_arc(module, func, *local)
                && emit_errors
            {
                errors.push(VerifyError {
                    function: func.symbol.clone(),
                    block: bb,
                    stmt_index: Some(s_idx),
                    kind: VerifyErrorKind::LeakedArcLocal { local: *local },
                    span: stmt.span,
                    message: format!(
                        "`StorageDead({local})` reached while owned ARC slot is still live"
                    ),
                });
            }
            state.overwrite(*local, SlotState::Uninit, tracked_to_flags);
            state.displaced_from.remove(local);
            rc_dec_places_in_block.remove(&Place::local(*local));
        }
        StatementKind::PollCheck => {
            if emit_errors && let Some(grant_block) = state.pending_grants.first() {
                errors.push(VerifyError {
                    function: func.symbol.clone(),
                    block: bb,
                    stmt_index: Some(s_idx),
                    kind: VerifyErrorKind::PollBeforeArmingGrant { grant_block },
                    span: stmt.span,
                    message: format!(
                        "`PollCheck` placed between committed grant from {grant_block} and `ArmExitAction`"
                    ),
                });
            }
            if state.flush_state == FlushState::Clean {
                state.flush_state = FlushState::DirtyAfterFlush;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn transfer_terminator(
    module: &MirModule,
    func: &MirFunction,
    bb: BlockId,
    term: &Terminator,
    tracked_to_flags: &BTreeMap<LocalId, Vec<LocalId>>,
    state: &mut BlockState,
    errors: &mut Vec<VerifyError>,
    flow: Option<&mut Dataflow>,
) {
    let emit_errors = flow.is_none();
    match &term.kind {
        TerminatorKind::Goto(target) => {
            if let Some(flow) = flow {
                flow.propagate(*target, state);
            }
        }
        TerminatorKind::SwitchInt {
            discr,
            targets,
            otherwise,
        } => {
            check_operand_read(func, bb, None, term.span, discr, state, errors, emit_errors);

            let Some(flow) = flow else { return };
            // A fresh join may still replace an owned result from a prior
            // iteration. Only the drop flag can rule out that old claim.
            let tracked = discr.place().and_then(|p| {
                if !p.is_local() || !state.synced_flags.contains(&p.local) {
                    return None;
                }
                let kind = func.local_decl(p.local)?.kind;
                let index = kind.tracked_slot()?.index();
                let on_false = match kind {
                    LocalKind::DropFlag { .. } => SlotState::Uninit,
                    _ => state.slots[index],
                };
                Some((index, on_false))
            });

            apply_operand_move(func, discr, tracked_to_flags, state);
            let refinement = tracked.map(|(idx, on_false)| (idx, state.slots[idx], on_false));
            let mut has_true_arm = false;
            let mut has_false_arm = false;
            for &(val, target) in targets {
                if let Some((idx, old, on_false)) = refinement {
                    state.slots[idx] = match val {
                        1 => {
                            has_true_arm = true;
                            SlotState::Init
                        }
                        0 => {
                            has_false_arm = true;
                            on_false
                        }
                        _ => old,
                    };
                }
                flow.propagate(target, state);
            }
            if let Some((idx, old, on_false)) = refinement {
                state.slots[idx] = match (has_true_arm, has_false_arm) {
                    (true, false) => on_false,
                    (false, true) => SlotState::Init,
                    _ => old,
                };
            }
            flow.propagate(*otherwise, state);
        }
        TerminatorKind::Return => {
            check_exit_invariants(
                module,
                func,
                bb,
                term.span,
                state,
                true,
                None,
                errors,
                emit_errors,
            );
        }
        TerminatorKind::PropagateError { error } => {
            let moved_error_local = if let Some(op) = error {
                check_operand_read(func, bb, None, term.span, op, state, errors, emit_errors);
                apply_operand_move(func, op, tracked_to_flags, state);
                op.place().and_then(|p| p.is_local().then_some(p.local))
            } else {
                None
            };
            check_exit_invariants(
                module,
                func,
                bb,
                term.span,
                state,
                false,
                moved_error_local,
                errors,
                emit_errors,
            );
        }
        TerminatorKind::PropagateCancel => {
            check_exit_invariants(
                module,
                func,
                bb,
                term.span,
                state,
                false,
                None,
                errors,
                emit_errors,
            );
        }
        TerminatorKind::Trap { .. } | TerminatorKind::Unreachable => {}
        TerminatorKind::Call {
            callee,
            args,
            dest,
            ok,
            err,
            cancel,
            commits_grant,
            handoff,
        } => {
            // Check closure/fnptr callee place if indirect.
            if let MirCallee::Closure(cp) | MirCallee::FnPtr(cp) = callee {
                check_place_read(func, bb, None, term.span, cp, state, errors, emit_errors);
            }

            // A runtime call may park even if it has no cancellation edge.
            if emit_errors
                && let Some(grant_block) = state.pending_grants.before_call(callee, *cancel)
            {
                errors.push(VerifyError {
                    function: func.symbol.clone(),
                    block: bb,
                    stmt_index: None,
                    kind: VerifyErrorKind::PollBeforeArmingGrant { grant_block },
                    span: term.span,
                    message: format!(
                        "cancellable/parking call placed between committed grant from {grant_block} and `ArmExitAction`"
                    ),
                });
            }

            // Check all arguments are initialized.
            for arg in args {
                check_operand_read(func, bb, None, term.span, arg, state, errors, emit_errors);
            }

            // Cross-task handoff barrier verification (`guide/src/isolation-and-sending.md#exclusive-ownership-transfer-with-sending`; historical design archive: `book/handoff.md`).
            check_handoff_barriers(
                module,
                func,
                bb,
                term.span,
                callee,
                args,
                handoff.as_deref(),
                state,
                errors,
                emit_errors,
            );

            // Apply consumed argument moves (ownership transfers on entry across ALL edges!).
            for arg in args {
                apply_operand_move(func, arg, tracked_to_flags, state);
            }

            // Track runtime scope lifecycle (`rt_scope_begin` / `rt_scope_drain`).
            let runtime_name = callee.runtime_name();
            if runtime_name == Some(symbols::RT_SCOPE_DRAIN)
                && let Some(first_arg) = args.first().and_then(Operand::place)
                && first_arg.is_local()
            {
                state.active_scopes.remove(&first_arg.local);
            }

            // Non-promotion calls invalidate `FlushState::Clean`.
            let preserves_flush = matches!(
                runtime_name,
                Some(
                    symbols::RT_MAKE_SHARED
                        | symbols::RT_MAKE_SHARED_LEAVES
                        | symbols::RT_FLUSH_SUSPECTS
                )
            );
            if !preserves_flush && state.flush_state == FlushState::Clean {
                state.flush_state = FlushState::DirtyAfterFlush;
            }

            // Check destination base if projected.
            if let Some(dest_place) = dest
                && !dest_place.is_local()
            {
                check_place_read(
                    func,
                    bb,
                    None,
                    term.span,
                    dest_place,
                    state,
                    errors,
                    emit_errors,
                );
            }

            let Some(flow) = flow else { return };

            // `ok` edge: initializes `dest`, registers scope if `rt_scope_begin`, sets pending grant if `commits_grant`.
            // Failure edges still need the state after argument consumption.
            // Single-successor calls can update this block's scratch in place.
            let failure = (err.is_some() || cancel.is_some()).then(|| state.clone());
            if let Some(dest_place) = dest {
                if dest_place.is_local() {
                    state.overwrite(dest_place.local, SlotState::Init, tracked_to_flags);
                    if runtime_name == Some(symbols::RT_SCOPE_BEGIN) {
                        state.active_scopes.insert(dest_place.local);
                    }
                }
                for places in state.displaced_from.values_mut() {
                    places.retain(|p| !dest_place.is_prefix_of(p));
                }
                state.displaced_from.retain(|_, places| !places.is_empty());
            }
            if *commits_grant {
                state
                    .pending_grants
                    .commit(bb, runtime_name, args, dest.as_ref());
            }
            flow.propagate(*ok, state);
            if let Some(failure) = failure {
                for target in err.iter().chain(cancel) {
                    flow.propagate(*target, &failure);
                }
            }
        }
    }
}

fn promotion(stmt: &Statement) -> Option<(&Place, Promotion)> {
    match &stmt.kind {
        StatementKind::MakeShared(place) => Some((place, Promotion::Whole)),
        StatementKind::MakeSharedLeaves(place) => Some((place, Promotion::Leaves)),
        _ => None,
    }
}

/// Scan backwards through the final group of promotions. A collector drain,
/// release or write can invalidate an earlier promotion's guarantee.
pub(crate) fn valid_promotion<'a>(
    reversed: impl Iterator<Item = Option<(&'a Place, Promotion)>>,
    target: Option<&Place>,
    expected: Option<Promotion>,
) -> bool {
    let mut found = false;
    for item in reversed {
        let Some((place, kind)) = item else { break };
        if target == Some(place) {
            if Some(kind) != expected {
                // A leaf promotion cannot undo an earlier root promotion.
                return false;
            }
            found = true;
        }
    }
    found == expected.is_some()
}

#[allow(clippy::too_many_arguments)]
fn check_handoff_barriers(
    module: &MirModule,
    func: &MirFunction,
    bb: BlockId,
    span: Span,
    callee: &MirCallee,
    args: &[Operand],
    meta: Option<&crate::ir::HandoffMeta>,
    state: &BlockState,
    errors: &mut Vec<VerifyError>,
    emit_errors: bool,
) {
    if !emit_errors {
        return;
    }
    let mut report = |kind, message| {
        errors.push(VerifyError {
            function: func.symbol.clone(),
            block: bb,
            stmt_index: None,
            kind,
            span,
            message,
        });
    };
    let outgoing = callee.handoff_args(module, func, args, meta);
    for arg in outgoing.iter() {
        let mut needs_flush = arg.relies_on_drain;
        for &alias in &arg.aliases {
            // The alias can be a cyclic owner of an acyclic buffer.
            if let Some(decl) = func.local_decl(alias) {
                needs_flush |= decl.ty.reaches_cycle(module) || decl.ty.can_cycle(module);
            }
            if state
                .slots
                .get(alias.index())
                .is_some_and(|slot| slot.is_live())
            {
                report(
                    VerifyErrorKind::LiveAliasAtHandoff { alias },
                    format!(
                        "transferred alias `{alias}` is still live at cross-task handoff (must be `RcDec` + `StorageDead` before `FlushSuspects`)"
                    ),
                );
            }
        }
        let index = arg.arg_index;
        if let Some(op) = args.get(index)
            && let Some(ty) = module.operand_ty(func, op)
        {
            needs_flush |= ty.reaches_cycle(module);
            let expected = promotion_for(
                callee.publication(),
                arg,
                || ty.needs_arc(module),
                || ty.has_shareable_leaves(module),
            );
            let statements = &func.blocks[bb.index()].statements;
            if !valid_promotion(statements.iter().rev().map(promotion), op.place(), expected) {
                let operation = match expected {
                    Some(Promotion::Whole) => "`MakeShared`",
                    Some(Promotion::Leaves) => "`MakeSharedLeaves`",
                    None => "no promotion",
                };
                let message = format!(
                    "argument #{index} requires {operation} in the final promotion group before handoff"
                );
                report(VerifyErrorKind::InvalidStructure(message.clone()), message);
            }
        }
        if !needs_flush {
            continue;
        }
        match state.flush_state {
            FlushState::NotFlushed => report(
                VerifyErrorKind::MissingFlushSuspects { arg_index: index },
                format!("cross-task publication of argument #{index} requires `FlushSuspects` before handoff"),
            ),
            FlushState::DirtyAfterFlush => report(
                VerifyErrorKind::EffectAfterFlushSuspects,
                "candidate-producing `RcDec` or `PollCheck` intervened after `FlushSuspects` before cross-task handoff".into(),
            ),
            FlushState::Clean => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn check_exit_invariants(
    module: &MirModule,
    func: &MirFunction,
    bb: BlockId,
    span: Span,
    state: &BlockState,
    is_normal_return: bool,
    moved_error_local: Option<LocalId>,
    errors: &mut Vec<VerifyError>,
    emit_errors: bool,
) {
    if !emit_errors {
        return;
    }

    if let Some(grant_block) = state.pending_grants.first() {
        errors.push(VerifyError {
            function: func.symbol.clone(),
            block: bb,
            stmt_index: None,
            kind: VerifyErrorKind::PollBeforeArmingGrant { grant_block },
            span,
            message: format!(
                "function exits while committed grant from {grant_block} has not been armed with `ArmExitAction`"
            ),
        });
    }

    if is_normal_return
        && !func.return_ty.is_void()
        && state.slots[LocalId::RETURN_PLACE.index()] != SlotState::Init
    {
        errors.push(VerifyError {
            function: func.symbol.clone(),
            block: bb,
            stmt_index: None,
            kind: VerifyErrorKind::UninitializedReturnSlot,
            span,
            message: "function returns normally without definitely initializing `_0`".to_owned(),
        });
    }

    // Check for leaked live ARC locals.
    for (idx, decl) in func.locals.iter().enumerate() {
        let local = LocalId::new(idx as u32);
        if is_normal_return && local == LocalId::RETURN_PLACE {
            continue;
        }
        if moved_error_local == Some(local) || func.borrowed_params.contains(&local) {
            continue;
        }
        if !decl.is_weak && decl.ty.needs_arc(module) && state.slots[idx].is_live() {
            errors.push(VerifyError {
                function: func.symbol.clone(),
                block: bb,
                stmt_index: None,
                kind: VerifyErrorKind::LeakedArcLocal { local },
                span,
                message: format!("owned ARC local `{local}` is still live at function exit"),
            });
        }
    }

    // Check for unconsumed armed exit actions.
    for (idx, &arm) in state.armed_actions.iter().enumerate() {
        if arm != ArmState::Unarmed {
            let action = ExitActionId::new(idx as u32);
            errors.push(VerifyError {
                function: func.symbol.clone(),
                block: bb,
                stmt_index: None,
                kind: VerifyErrorKind::UnconsumedExitAction { action },
                span,
                message: format!("armed exit action {action} was not consumed before exit"),
            });
        }
    }

    // Check for undrained runtime child scopes.
    for &scope_local in &state.active_scopes {
        errors.push(VerifyError {
            function: func.symbol.clone(),
            block: bb,
            stmt_index: None,
            kind: VerifyErrorKind::UndrainedChildScope { scope_local },
            span,
            message: format!(
                "child scope `{scope_local}` was started with `rt_scope_begin` but not drained before exit"
            ),
        });
    }

    // Check balanced cancel masking (normal functions must restore mask to false).
    if !func.is_exit_action && state.cancel_masked {
        errors.push(VerifyError {
            function: func.symbol.clone(),
            block: bb,
            stmt_index: None,
            kind: VerifyErrorKind::UnbalancedCancelMask,
            span,
            message: "function exited with cancellation mask still active (`SetCancelMask(true)`)"
                .to_owned(),
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn check_rvalue_reads(
    func: &MirFunction,
    bb: BlockId,
    s_idx: usize,
    span: Span,
    rv: &Rvalue,
    state: &BlockState,
    errors: &mut Vec<VerifyError>,
    emit_errors: bool,
) {
    rv.for_each_place(|p| {
        check_place_read(func, bb, Some(s_idx), span, p, state, errors, emit_errors);
    });
}

fn apply_rvalue_moves(
    func: &MirFunction,
    rv: &Rvalue,
    tracked_to_flags: &BTreeMap<LocalId, Vec<LocalId>>,
    state: &mut BlockState,
) {
    rv.for_each_operand(|op| apply_operand_move(func, op, tracked_to_flags, state));
}

#[allow(clippy::too_many_arguments)]
fn check_operand_read(
    func: &MirFunction,
    bb: BlockId,
    stmt_idx: Option<usize>,
    span: Span,
    op: &Operand,
    state: &BlockState,
    errors: &mut Vec<VerifyError>,
    emit_errors: bool,
) {
    if let Some(place) = op.place() {
        check_place_read(func, bb, stmt_idx, span, place, state, errors, emit_errors);
    }
}

#[allow(clippy::too_many_arguments)]
fn check_place_read(
    func: &MirFunction,
    bb: BlockId,
    stmt_idx: Option<usize>,
    span: Span,
    place: &Place,
    state: &BlockState,
    errors: &mut Vec<VerifyError>,
    emit_errors: bool,
) {
    if !emit_errors {
        return;
    }
    // Ordinary Void reads carry no data. An explicit resource local at
    // ArmExitAction still needs a successful acquisition, even for Void.
    let mut check = |local| {
        if !func.local_decl(local).is_some_and(|d| d.ty.is_void()) {
            check_local_initialized(func, bb, stmt_idx, span, local, state, errors);
        }
    };
    check(place.local);
    for proj in &place.projections {
        if let Projection::Index(idx_local) = proj {
            check(*idx_local);
        }
    }
}

fn check_local_initialized(
    func: &MirFunction,
    bb: BlockId,
    stmt_idx: Option<usize>,
    span: Span,
    local: LocalId,
    state: &BlockState,
    errors: &mut Vec<VerifyError>,
) {
    match state.slots[local.index()] {
        SlotState::Init => {}
        SlotState::Moved => {
            errors.push(VerifyError {
                function: func.symbol.clone(),
                block: bb,
                stmt_index: stmt_idx,
                kind: VerifyErrorKind::PostMoveUse { local },
                span,
                message: format!("use of local `{local}` after its value was moved"),
            });
        }
        SlotState::Uninit | SlotState::MaybeInit => {
            errors.push(VerifyError {
                function: func.symbol.clone(),
                block: bb,
                stmt_index: stmt_idx,
                kind: VerifyErrorKind::UninitializedRead { local },
                span,
                message: format!(
                    "read of uninitialized or conditionally initialized local `{local}`"
                ),
            });
        }
    }
}

fn apply_operand_move(
    func: &MirFunction,
    op: &Operand,
    tracked_to_flags: &BTreeMap<LocalId, Vec<LocalId>>,
    state: &mut BlockState,
) {
    let Operand::Move(place) = op else {
        return;
    };
    if place.is_local() {
        let local = place.local;
        if func.local_decl(local).is_some_and(|d| !d.ty.is_void()) {
            state.slots[local.index()] = SlotState::Moved;
            if let Some(flags) = tracked_to_flags.get(&local) {
                for &f in flags {
                    if state.pre_cleared_flags.remove(&f) {
                        state.synced_flags.insert(f);
                    } else {
                        state.synced_flags.remove(&f);
                    }
                }
            }
        }
    }
}

fn local_needs_arc(module: &MirModule, func: &MirFunction, local: LocalId) -> bool {
    func.local_decl(local)
        .is_some_and(|d| !d.is_weak && d.ty.needs_arc(module))
}
