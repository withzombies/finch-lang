//! Checks what a closure captures against where the closure goes.

use finch_diagnostics::{Diagnostic, codes};

use super::enforce::{ClosureEnforcer, admit_checked_parameters};
use super::{ValueShareProof, child_scope_error};
use crate::collect::SemaContext;
use crate::hir::{CaptureMode, HirClosureCapture, HirExprKind, MaxInvocations};
use crate::isolation::StoredFields;
use crate::ownership::holds_callback;
use crate::traits::is_ty_send;
use crate::ty::Ty;

const TASK_LOCAL: &str = "task-local class/value cannot be shared across tasks";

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
    /// The error for a capture whose value has no sharing proof. A note keeps
    /// what is known about the closures in it, which its type does not show.
    fn unproven_capture(&self, cap: &HirClosureCapture, proof: &ValueShareProof) -> Diagnostic {
        let sendable = is_ty_send(self.ctx, &cap.ty, &self.where_env);
        let refused = |label| non_send_capture(self.ctx, cap, label);
        let closure = "pre-existing non-shareable closure cannot cross tasks";
        match proof {
            ValueShareProof::HiddenByTrait(param) => param
                .explain(refused(TASK_LOCAL))
                .with_note(param.refusal()),
            _ if matches!(cap.ty, Ty::Class { .. }) && !sendable => {
                refused("capture a shareable value instead of this class instance")
            }
            ValueShareProof::UnsafeToShare { reason, .. } => {
                refused(closure).with_note(reason.clone())
            }
            _ if sendable || holds_callback(self.ctx, &cap.ty, &mut StoredFields::default()) => {
                refused(closure).with_note(format!(
                    "`{}` has an unproven closure environment",
                    cap.name
                ))
            }
            _ => refused(TASK_LOCAL),
        }
    }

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
                self.ctx,
                &self.where_env,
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
                    // The checks below report a value that is not `Send`.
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
                && let Some(proof) = captured
                && proof.is_proven()
            {
                share_proof = share_proof.join(proof);
                continue;
            }
            if let Some(p) = captured
                && !p.is_proven()
            {
                share_proof = share_proof.join(p);
                if ctx_crosses_task {
                    let error = self.unproven_capture(cap, p);
                    self.unshareable_reports += 1;
                    self.bag.emit(error);
                }
            } else if !is_ty_send(self.ctx, &cap.ty, &self.where_env) {
                if cap.is_consumed && ctx_max_inv == MaxInvocations::ZeroOrOne && !in_loop {
                    cap.mode = CaptureMode::ConsumingSend;
                } else if ctx_crosses_task {
                    self.bag.emit(non_send_capture(self.ctx, cap, TASK_LOCAL));
                }
                share_proof = ValueShareProof::task_local_capture(self.ctx, cap);
            }
        }

        share_proof
    }
}
