//! Constructors of the types that the runtime implements.

use finch_diagnostics::{Diagnostic, Span, codes};
use finch_syntax::ast::CallArg;

use super::FnChecker;
use crate::hir::{CallTarget, HirExpr};
use crate::ids::WellKnown;
use crate::traits::satisfies_trait;
use crate::ty::Ty;

impl FnChecker<'_> {
    pub(super) fn check_builtin_opaque_ctor(
        &mut self,
        wk: WellKnown,
        type_args: &[Ty],
        args: &[CallArg],
        span: Span,
    ) -> HirExpr {
        // Most handles infer their payload from the initial value. A
        // service has no such argument and needs a type or an outer hint.
        if let Some(handle) = self.ctx.opaques.get(&wk.def_id())
            && (!type_args.is_empty() || wk == WellKnown::Service)
            && !crate::collect::check_type_arity(
                &handle.name,
                handle.generics.len(),
                type_args.len(),
                span,
                self.bag,
            )
        {
            return HirExpr::error(span);
        }
        if !crate::collect::check_atomic_argument(wk.def_id(), type_args, span, self.bag) {
            return HirExpr::error(span);
        }

        // Type-check the argument at the boundary. Lowering must never guess an
        // initial value or silently discard extra arguments and their effects.
        let mut inputs = Vec::new();
        let mut constructor = wk;
        let generics = match wk {
            WellKnown::Atomic | WellKnown::Semaphore | WellKnown::Pool => {
                let label = if wk == WellKnown::Pool {
                    Some("limit")
                } else {
                    None
                };
                let [arg] = args else {
                    return self.invalid_int_handle(wk, span);
                };
                if arg.label.as_ref().map(|l| l.name.as_str()) != label {
                    return self.invalid_int_handle(wk, span);
                }
                let value = self.check_call_arg(arg, Some(&Ty::int()));
                self.check_assignable(&Ty::int(), &value.ty, arg.span, "initial value");
                inputs.push(value);
                if wk == WellKnown::Pool {
                    constructor = WellKnown::PoolCtor;
                }
                if wk == WellKnown::Atomic {
                    vec![Ty::int()]
                } else {
                    vec![]
                }
            }
            WellKnown::Mutex => {
                let [CallArg { label: None, .. }] = args else {
                    return self.invalid_constructor(
                        span,
                        "`Mutex` requires one initial value",
                        "expected `Mutex(value)`",
                    );
                };
                let value = self.check_call_arg(&args[0], type_args.first());
                let ty = value.ty.clone();
                if let Some(expected) = type_args.first() {
                    self.check_assignable(expected, &ty, value.span, "Mutex initial value");
                }
                if !ty.is_error()
                    && !satisfies_trait(self.ctx, &ty, WellKnown::Send.def_id(), &self.where_env)
                {
                    self.bag.emit(
                        Diagnostic::error(format!(
                            "`Mutex` payload type `{}` must conform to `Send`",
                            self.ctx.display_ty(&ty)
                        ))
                        .with_code(codes::E0370)
                        .with_primary_label(value.span, "not `Send`"),
                    );
                }
                inputs.push(value);
                vec![ty]
            }
            WellKnown::Service | WellKnown::Cancellation | WellKnown::Hasher => {
                if !args.is_empty() {
                    return self.invalid_constructor(
                        span,
                        format!("`{wk:?}()` takes no arguments"),
                        "expected 0 arguments",
                    );
                }
                if wk == WellKnown::Service {
                    vec![type_args.first().cloned().unwrap_or(Ty::Error)]
                } else {
                    vec![]
                }
            }
            _ => {
                return self.invalid_constructor(
                    span,
                    "this type cannot be constructed directly",
                    "use a factory function",
                );
            }
        };
        let ty = Ty::well_known_opaque(wk, generics.clone());
        HirExpr::call(
            CallTarget::direct(constructor.def_id(), generics),
            inputs,
            ty,
            span,
        )
    }

    pub(super) fn invalid_int_handle(&mut self, wk: WellKnown, span: Span) -> HirExpr {
        match wk {
            WellKnown::Pool => self.invalid_constructor(
                span,
                "`tasks.Pool` requires a single `limit: Int` argument",
                "expected `tasks.Pool(limit: 64)`",
            ),
            WellKnown::Atomic => self.invalid_constructor(
                span,
                "`Atomic` requires 1 initial `Int` argument",
                "expected `Atomic(0)`",
            ),
            _ => self.invalid_constructor(
                span,
                "`Semaphore` requires one permit count",
                "expected `Semaphore(permits)`",
            ),
        }
    }

    pub(super) fn check_set_ctor(
        &mut self,
        type_args: &[Ty],
        args: &[CallArg],
        expected: Option<&Ty>,
        span: Span,
    ) -> HirExpr {
        if !args.is_empty() {
            self.bag.emit(
                Diagnostic::error(
                    "`Set()` takes no arguments; use `Set.from([...])` to build from an array",
                )
                .with_code(codes::E0236)
                .with_primary_label(span, "expected 0 arguments"),
            );
        }
        let elem_ty = type_args
            .first()
            .cloned()
            .or_else(|| match self.concrete_hint(expected) {
                Some(Ty::Set(inner)) => Some((**inner).clone()),
                _ => None,
            })
            .unwrap_or_else(|| {
                self.bag.emit(
                    Diagnostic::error("cannot infer element type of empty `Set()`")
                        .with_code(codes::E0367)
                        .with_primary_label(
                            span,
                            "add a type annotation such as `Set<Int>` or write `Set<Int>()`",
                        ),
                );
                Ty::Error
            });
        HirExpr::call(
            CallTarget::direct(WellKnown::SetCtor.def_id(), vec![elem_ty.clone()]),
            vec![],
            Ty::set(elem_ty),
            span,
        )
    }
}
