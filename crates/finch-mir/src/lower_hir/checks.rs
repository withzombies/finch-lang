//! `#expect`, `#require` and the call of a test that returns a `Result`.
//!
//! A failed check hands its text to the runtime, which knows the running
//! test. `#require` then leaves like a call in a cancelled task, so every
//! cleanup on the way to the harness runs.

use finch_abi::symbols;
use finch_diagnostics::Span;
use finch_sema::hir::{BinaryOp as AstBinOp, CheckKind, CheckSource};
use finch_sema::{HirExpr, HirExprKind, IntKind, Ty, WellKnown};

use super::fn_lower::FnLowerer;
use super::inspect::Inspected;
use super::types::{OPT_SOME_TAG, RES_ERR_TAG, RES_OK_TAG, int_const};
use crate::ir::{LocalId, MirCallee, MirType, Operand, Place, TrapReason};

/// Both sides of a comparison that did not hold.
struct Compared<'h> {
    label: &'h str,
    op: AstBinOp,
    left: (LocalId, Ty),
    right: (LocalId, Ty),
}

fn is_comparison(op: AstBinOp) -> bool {
    use AstBinOp::*;
    matches!(op, Eq | Ne | Lt | Le | Gt | Ge)
}

impl FnLowerer<'_, '_> {
    pub(super) fn lower_check(
        &mut self,
        kind: CheckKind,
        operand: &HirExpr,
        source: &CheckSource,
        ty: &Ty,
        span: Span,
    ) -> Operand {
        match (kind, self.resolve_ty(&operand.ty)) {
            (CheckKind::TestCall, Ty::Result { err, .. }) => {
                self.lower_test_call(operand, &source.text, &err, span)
            }
            (CheckKind::Require, Ty::Optional(_)) => {
                self.lower_required(operand, None, source, ty, span)
            }
            (CheckKind::Require, Ty::Result { err, .. }) => {
                self.lower_required(operand, Some(&err), source, ty, span)
            }
            _ => self.lower_condition_check(kind, operand, source, span),
        }
    }

    /// The value inside an optional or a `Result`, or the end of the test.
    fn lower_required(
        &mut self,
        operand: &HirExpr,
        error: Option<&Ty>,
        source: &CheckSource,
        ty: &Ty,
        span: Span,
    ) -> Operand {
        let Some(value) = self.inspect(operand, "required") else {
            return Operand::const_void();
        };
        let good = if error.is_some() {
            RES_OK_TAG
        } else {
            OPT_SOME_TAG
        };
        let (pass, fail) = self.b.branch_on_tag(value.place.clone(), good, span);
        self.b.switch_to_block(fail);
        let text = self.start_text(format!("#require({})", source.text), span);
        match error {
            Some(error) => self.append_error(text, &value, error, span),
            None => self
                .ctx
                .append_str_const(&mut self.b, text, "\n  found nil".into(), span),
        }
        self.forget(&value, span);
        self.stop_test(text, span);
        self.b.switch_to_block(pass);
        let ty = self.lower_ty(ty);
        self.take_inspected(&value, good, ty, span)
    }

    fn lower_condition_check(
        &mut self,
        kind: CheckKind,
        condition: &HirExpr,
        source: &CheckSource,
        span: Span,
    ) -> Operand {
        // Only a top-level eager comparison gets snapshots. In particular,
        // evaluating the operands of && or || here would break short-circuiting.
        let mut compared = None;
        let result = if let HirExprKind::Binary { op, lhs, rhs } = &condition.kind
            && is_comparison(*op)
        {
            let Some(left) = self.save_expr(lhs) else {
                return Operand::const_void();
            };
            let Some(right) = self.save_expr(rhs) else {
                return Operand::const_void();
            };
            let sides = [&lhs.ty, &rhs.ty].map(|ty| self.resolve_ty(ty));
            let shown = |ty| self.ctx.concrete_bound(ty, WellKnown::Debug.def_id());
            if sides.iter().all(shown)
                && let Some(label) = source.part(lhs.span)
            {
                let [left_ty, right_ty] = sides;
                compared = Some(Compared {
                    label,
                    op: *op,
                    left: (left, left_ty),
                    right: (right, right_ty),
                });
            }
            self.lower_eager_binary(
                *op,
                (Operand::copy_local(left), lhs.span),
                (Operand::copy_local(right), rhs.span),
                &lhs.ty,
                &condition.ty,
                condition.span,
            )
        } else {
            self.lower_expr(condition)
        };
        if !self.is_live() {
            return Operand::const_void();
        }
        let pass = self.b.new_block();
        let fail = self.b.new_block();
        self.b.branch(result, pass, fail, span);
        self.b.switch_to_block(fail);
        let text = &source.text;
        let first = match kind {
            CheckKind::Require => format!("#require({text})"),
            _ => format!("#expect({text}) failed"),
        };
        let text = self.start_text(first, span);
        if let Some(compared) = compared {
            self.append_comparison(text, compared, span);
        }
        if kind == CheckKind::Require {
            self.stop_test(text, span);
        } else {
            self.stop_program(text, span);
        }
        self.b.switch_to_block(pass);
        Operand::const_void()
    }

    /// A test that returns `.err` fails like an expectation. The saved result
    /// is an ordinary local, so the ARC pass releases it.
    fn lower_test_call(
        &mut self,
        call: &HirExpr,
        name: &str,
        error_ty: &Ty,
        span: Span,
    ) -> Operand {
        let Some(result) = self.save_expr(call) else {
            return Operand::const_void();
        };
        let (pass, fail) = self.b.branch_on_tag(result, RES_OK_TAG, span);
        self.b.switch_to_block(fail);
        let text = self.start_text(format!("test {name} returned an error"), span);
        let result = Inspected::stored(Place::local(result));
        self.append_error(text, &result, error_ty, span);
        self.stop_program(text, span);
        self.b.switch_to_block(pass);
        Operand::const_void()
    }

    fn start_text(&mut self, first: String, span: Span) -> LocalId {
        let text = self.b.new_local(MirType::String, true, None, span);
        self.b.set(text, Operand::const_str(first), span);
        text
    }

    /// The error of a failed `Result`, if a program can print its type.
    fn append_error(&mut self, text: LocalId, result: &Inspected, ty: &Ty, span: Span) {
        let printed = [WellKnown::Debug, WellKnown::Display]
            .iter()
            .any(|by| self.ctx.concrete_bound(ty, by.def_id()));
        if printed {
            let error = Operand::Copy(result.place.clone().variant_payload(RES_ERR_TAG, 0));
            let error = self.diagnostic_value(error, ty, span);
            self.append_part(text, "\n  error was ".into(), error, span);
        }
    }

    fn append_comparison(&mut self, text: LocalId, compared: Compared<'_>, span: Span) {
        let (left, right) = (compared.left, compared.right);
        let actual = self.diagnostic_value(Operand::copy_local(left.0), &left.1, span);
        let expected = self.diagnostic_value(Operand::copy_local(right.0), &right.1, span);
        let relation = match compared.op {
            AstBinOp::Ne => "!= ",
            AstBinOp::Lt => "< ",
            AstBinOp::Le => "<= ",
            AstBinOp::Gt => "> ",
            AstBinOp::Ge => ">= ",
            _ => "",
        };
        self.append_part(text, format!("\n  {} was ", compared.label), actual, span);
        self.append_part(text, format!("\n  expected {relation}"), expected, span);
    }

    fn append_part(&mut self, text: LocalId, label: String, value: LocalId, span: Span) {
        self.ctx.append_str_const(&mut self.b, text, label, span);
        self.ctx.append_str_local(&mut self.b, text, value, span);
    }

    /// The text of a failure, and where code generation writes its line.
    fn failure_arguments(text: LocalId, span: Span) -> Vec<Operand> {
        vec![
            Operand::move_local(text),
            Operand::NULL,
            Operand::const_i64(0),
            int_const(IntKind::UInt32, i128::from(span.start.raw())),
        ]
    }

    fn stop_program(&mut self, text: LocalId, span: Span) {
        self.emit_assert_fail_value(symbols::RT_ASSERT_FAIL, text, span);
        self.b.trap(TrapReason::AssertionFailed, span);
    }

    /// Note the failure and leave with every cleanup of this function. The
    /// runtime always answers that the task is cancelled. A function that
    /// holds cancellation back has no such exit, and the runtime says so.
    fn stop_test(&mut self, text: LocalId, span: Span) {
        let cancel = self.cancel_edge(span);
        let never = self.b.new_block();
        self.b.call(
            MirCallee::runtime(symbols::RT_TEST_REQUIRE),
            Self::failure_arguments(text, span),
            None,
            never,
            None,
            cancel,
            false,
            span,
        );
        self.b.switch_to_block(never);
        self.b.trap(TrapReason::Unreachable, span);
    }
}
