//! Checks what a closure captures against where the closure goes.

use finch_diagnostics::{Diagnostic, codes};

use super::enforce::{ClosureEnforcer, admit_checked_parameters};
use super::{ValueShareProof, child_scope_error};
use crate::collect::SemaContext;
use crate::hir::{CaptureMode, HirClosureCapture, HirExprKind, MaxInvocations};
use crate::traits::is_ty_send;
use crate::ty::Ty;

/// A closure that runs on another task captures a value that is not `Send`.
fn non_send_capture(ctx: &SemaContext, cap: &HirClosureCapture, label: &str) -> Diagnostic {
    Diagnostic::error(format!(
        "cannot capture non-`Send` variable `{}` (`{}`) across tasks",
        cap.name,
        ctx.display_ty(&cap.ty)
    ))
    .with_code(codes::E0423)
    .with_primary_label(cap.span, label)
}

impl ClosureEnforcer<'_> {
    /// Checks the body of a closure and each of its captures. The proof of the
    /// closure covers every value that it keeps.
    pub(super) fn check_closure(
        &mut self,
        closure: &mut HirExprKind,
        ctx_escapes: bool,
        ctx_crosses_task: bool,
        ctx_max_inv: MaxInvocations,
        in_loop: bool,
    ) -> ValueShareProof {
        let HirExprKind::Closure {
            id,
            params,
            captures,
            body,
            escapes,
            crosses_task,
            forced_par_joins,
            ..
        } = closure
        else {
            return ValueShareProof::Unknown;
        };
        *escapes = ctx_escapes;
        *crosses_task = ctx_crosses_task;
        forced_par_joins.clear();
        if let Some(summaries) = self.calls.literal(*id) {
            admit_checked_parameters(
                &mut self.value_share,
                &mut self.reducer_params,
                params,
                summaries,
            );
        }

        // Track `Scope` param inside `withScope { scope in ... }`!
        for p in params.iter() {
            if p.ty.is_scope() {
                self.scope_locals.insert(p.local_id);
            }
        }

        // Check inner body of closure on its own task (fresh allocations inside
        // the closure belong to that task; only captured outer locals cross the boundary!).
        self.check_block(body, false, in_loop);
        self.capture_errors = self.bag.len();

        // Analyze every capture on this closure!
        let mut share_proof = ValueShareProof::ProvenShareable;

        // Inference records moves on every enclosing capture frame,
        // including moves inside condition guards and nested calls.
        for cap in captures.iter_mut() {
            if cap.is_consumed && !cap.is_mutated && !cap.ty.is_scope() {
                if ctx_max_inv == MaxInvocations::ZeroOrOne && !in_loop {
                    cap.mode = CaptureMode::ConsumingSend;
                }
                share_proof = ValueShareProof::consumed_capture(cap);
                continue;
            }

            // 1. Pending `par let` capture: force join before scope escape or cross-task handoff!
            if self.par_let_locals.contains(&cap.local) && (ctx_escapes || ctx_crosses_task) {
                forced_par_joins.push(cap.local);
            }

            // Report the scope rule once, before generic Send checks.
            if cap.ty.is_scope() && ctx_crosses_task {
                self.bag.emit(child_scope_error(cap.span));
                share_proof = share_proof.join(&ValueShareProof::task_local_capture(self.ctx, cap));
                continue;
            }
            if cap.ty.is_scope() && ctx_escapes {
                self.bag.emit(
                    Diagnostic::error("`Scope` cannot be captured by an escaping closure")
                        .with_code(codes::E0420)
                        .with_primary_label(cap.span, "cannot capture parent `Scope` here"),
                );
            }

            let is_var_local = self.locals.get(cap.local.index()).is_some_and(|l| l.is_var);
            if ctx_crosses_task {
                if cap.is_mutated {
                    self.bag.emit(
                                Diagnostic::error(format!(
                                    "cannot write to captured `var {}` from a closure that runs on another task",
                                    cap.name
                                ))
                                .with_code(codes::E0422)
                                .with_primary_label(
                                    cap.span,
                                    format!("mutation of `{}` is forbidden across task boundaries", cap.name),
                                )
                                .with_help("return values from parallel work or use an `Atomic` / `Mutex` / `Service`"),
                            );
                } else if is_var_local {
                    // Direct read of shareable `var` snapshots at admission (`guide/src/functions-and-closures.md#closures`)!
                    cap.mode = CaptureMode::ByValueSnapshot;
                    if !is_ty_send(self.ctx, &cap.ty, &self.where_env) {
                        self.bag.emit(non_send_capture(
                            self.ctx,
                            cap,
                            "not safe to share across tasks",
                        ));
                    }
                }
            } else if cap.is_mutated || is_var_local {
                // A same-task reader observes writes by its creator
                // and by sibling closures, even when it never writes.
                cap.mode = CaptureMode::SharedMutableBox;
                if ctx_escapes {
                    self.locals[cap.local.index()].needs_mutable_box = true;
                }
            }
            if cap.is_mutated || (is_var_local && !ctx_crosses_task) {
                share_proof = ValueShareProof::mutable_capture(cap);
            }

            // An immutable callback carries its environment proof into
            // a wrapper just as it does when passed to spawn directly.
            // The function type alone can never establish this.
            let captured = self.value_share.get(&cap.local);
            if !is_var_local
                && matches!(cap.ty, Ty::Fn { .. })
                && matches!(captured, Some(ValueShareProof::ProvenShareable))
            {
                continue;
            }
            if let Some(p) = captured
                && !matches!(p, ValueShareProof::ProvenShareable)
            {
                share_proof = share_proof.join(p);
                if ctx_crosses_task && let ValueShareProof::HiddenByTrait(param) = p {
                    self.report_unshareable(param.error(cap.span));
                } else if ctx_crosses_task {
                    let (detail, label) = match (&cap.ty, p) {
                        (Ty::Class { .. }, _)
                            if !is_ty_send(self.ctx, &cap.ty, &self.where_env) =>
                        {
                            (
                                format!(
                                    "task-local class `{}` does not conform to `Send`",
                                    self.ctx.display_ty(&cap.ty)
                                ),
                                "capture a shareable value instead of this class instance",
                            )
                        }
                        (_, ValueShareProof::UnsafeToShare { reason, .. }) => (
                            reason.clone(),
                            "pre-existing non-shareable closure cannot cross tasks",
                        ),
                        _ => (
                            format!("`{}` has an unproven closure environment", cap.name),
                            "pre-existing non-shareable closure cannot cross tasks",
                        ),
                    };
                    self.report_unshareable(
                        Diagnostic::error(format!(
                            "cannot share `{}` across tasks: {detail}",
                            cap.name
                        ))
                        .with_primary_label(cap.span, label),
                    );
                }
            } else if !is_ty_send(self.ctx, &cap.ty, &self.where_env) {
                if cap.is_consumed && ctx_max_inv == MaxInvocations::ZeroOrOne && !in_loop {
                    cap.mode = CaptureMode::ConsumingSend;
                } else if ctx_crosses_task {
                    self.bag.emit(non_send_capture(
                        self.ctx,
                        cap,
                        "task-local class/value cannot be shared across tasks",
                    ));
                }
                share_proof = ValueShareProof::task_local_capture(self.ctx, cap);
            }
        }

        share_proof
    }
}
