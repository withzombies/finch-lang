//! `#expect`, `#require`, the call of a test that returns a `Result` and the
//! values that a test draws.
//!
//! A failed check hands its text to the runtime, which knows the running
//! test. `#require` then leaves like a call in a cancelled task, so every
//! cleanup on the way to the harness runs.

use finch_abi::builtins::BuiltinId;
use finch_abi::symbols;
use finch_diagnostics::Span;
use finch_sema::hir::{CheckKind, CheckSource};
use finch_sema::{HirExpr, IntKind, Ty, WellKnown};

use super::fn_lower::FnLowerer;
use super::inspect::Inspected;
use super::types::{OPT_SOME_TAG, RES_ERR_TAG, RES_OK_TAG, int_const};
use crate::ir::{BinaryOp, LocalId, MirCallee, MirType, Operand, Place, Rvalue, TrapReason};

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
            (CheckKind::Drawn, drawn) => self.lower_drawn(operand, &drawn, span),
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
        let evidence = self.watch_condition(operand, source, span);
        let value = self.inspect(operand, "required");
        let Some(value) = value else {
            self.stop_watching(&evidence);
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
        self.append_evidence(text, &evidence, span);
        self.forget(&value, span);
        self.forget_parts(&evidence, span);
        self.stop_test(text, span);
        self.b.switch_to_block(pass);
        self.forget_parts(&evidence, span);
        self.stop_watching(&evidence);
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
        let evidence = self.watch_condition(condition, source, span);
        let result = self.lower_expr(condition);
        if !self.is_live() {
            self.stop_watching(&evidence);
            return Operand::const_void();
        }
        let pass = self.b.new_block();
        let fail = self.b.new_block();
        self.b.branch(result, pass, fail, span);
        self.b.switch_to_block(fail);
        let name = if kind == CheckKind::Require {
            "require"
        } else {
            "expect"
        };
        let text = self.start_text(format!("#{name}({})", source.text), span);
        self.append_evidence(text, &evidence, span);
        self.forget_parts(&evidence, span);
        let next = self.b.new_block();
        if kind == CheckKind::Require {
            self.stop_test(text, span);
        } else {
            self.note_failure(text, span);
            self.b.goto(next, span);
        }
        self.b.switch_to_block(pass);
        self.forget_parts(&evidence, span);
        self.b.goto(next, span);
        self.b.switch_to_block(next);
        self.stop_watching(&evidence);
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
        self.note_failure(text, span);
        self.b.goto(pass, span);
        self.b.switch_to_block(pass);
        Operand::const_void()
    }

    /// The value of a call that draws. If there will be a report, the runtime
    /// gets the text of the value. It takes the place of what the call showed.
    fn lower_drawn(&mut self, call: &HirExpr, ty: &Ty, span: Span) -> Operand {
        if !self.is_printable(ty) {
            return self.lower_expr(call);
        }
        let shown = MirCallee::Builtin(BuiltinId::rt_draw_shown);
        let first = self.b.call_value(shown, Vec::new(), MirType::i64(), span);
        let Some(value) = self.save_expr(call) else {
            return Operand::const_void();
        };
        let is_shown = Rvalue::binary(
            BinaryOp::Ge,
            Operand::copy_local(first),
            Operand::const_i64(0),
        );
        let is_shown = self.b.compute(MirType::Bool, is_shown, span);
        let [show, next] = [self.b.new_block(), self.b.new_block()];
        self.b
            .branch(Operand::move_local(is_shown), show, next, span);
        self.b.switch_to_block(show);
        let text = self.emit_debug_string(Operand::copy_local(value), ty, span);
        self.b.call_value(
            MirCallee::Builtin(BuiltinId::rt_draw_show),
            vec![Operand::copy_local(first), Operand::move_local(text)],
            MirType::i64(),
            span,
        );
        self.b.goto(next, span);
        self.b.switch_to_block(next);
        Operand::move_local(value)
    }

    /// Whether a program can print a value of this type.
    fn is_printable(&self, ty: &Ty) -> bool {
        [WellKnown::Debug, WellKnown::Display]
            .iter()
            .any(|by| self.ctx.concrete_bound(ty, by.def_id()))
    }

    fn start_text(&mut self, first: String, span: Span) -> LocalId {
        let text = self.b.new_local(MirType::String, true, None, span);
        self.b.set(text, Operand::const_str(first), span);
        text
    }

    /// The error of a failed `Result`, if a program can print its type.
    fn append_error(&mut self, text: LocalId, result: &Inspected, ty: &Ty, span: Span) {
        if self.is_printable(ty) {
            let error = Operand::Copy(result.place.clone().variant_payload(RES_ERR_TAG, 0));
            let error = self.diagnostic_value(error, ty, span);
            self.append_part(text, "\n  error was ".into(), error, span);
        }
    }

    pub(super) fn append_part(&mut self, text: LocalId, label: String, value: LocalId, span: Span) {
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

    /// Note the failure and go on. A program that is not a test stops here.
    fn note_failure(&mut self, text: LocalId, span: Span) {
        let args = Self::failure_arguments(text, span);
        self.b
            .call_next(MirCallee::runtime(symbols::RT_TEST_NOTE), args, None, span);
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
