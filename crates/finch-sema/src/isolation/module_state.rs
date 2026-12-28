//! What a module-level `let` and a `static let` can hold.

use std::collections::{BTreeMap, HashSet};

use finch_diagnostics::{Diagnostic, DiagnosticBag, codes};

use crate::assoc::WhereEnv;
use crate::collect::{ConstantError, SemaContext, StoredKind};
use crate::hir::HirModule;
use crate::ids::{DefId, ModuleId, WellKnown};
use crate::infer::Cause;
use crate::traits::is_ty_send;
use crate::ty::Ty;

/// Validates module-level state rules (`guide/src/actors-locks-and-cleanup.md#module-level-state-rules`):
/// - Forbids module `var`.
/// - Restricts module `let` to `Send` compile-time constants OR direct `Atomic(...)` / `Service<State>()` constructors.
/// - Rejects module `Mutex`, classes, hidden `Mutex` in structs, and runtime/fallible/spawning initializers!
pub(super) fn check_module_level_state(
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
                    .with_code(codes::E0402)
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
                        .with_code(codes::E0403)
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
                    .with_code(codes::E0404)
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
                    .with_code(codes::E0403)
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

            let (span, reason, cause) = match &info.const_error {
                Some(ConstantError::Reported) => continue,
                Some(ConstantError::Rejected(span, message, cause)) => {
                    (*span, message.as_str(), *cause)
                }
                None => (
                    ml.init.span,
                    "runtime expressions, I/O, fallible setup, and task creation are not allowed in module initializers",
                    Cause::Other,
                ),
            };
            let mut error = Diagnostic::error(if ml.owner.is_some() {
                format!("{shown} must be a compile-time constant")
            } else {
                format!(
                    "{shown} must be a compile-time constant, `Atomic(...)`, or `Service<State>()`"
                )
            })
            .with_code(codes::E0405)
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
            } else if cause == Cause::Other {
                error = error.with_help(
                    "write the value itself, or compute it in a function and call that where you need it",
                );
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
                // A class is a handle: what it stores is not part of this value.
                let parts = ctx.stored_parts(*def).into_iter().flatten();
                let inline = parts.filter(|part| part.kind != StoredKind::ClassField);
                pending.extend(inline.map(|part| part.ty));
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
