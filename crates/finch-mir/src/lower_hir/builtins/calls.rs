//! Operations that are one runtime call.
//!
//! The declaration in `finch-sema` names the runtime function. The receiver
//! and the arguments are passed in source order. The return type of the
//! declaration is the type of the result, and a call that can park the task
//! has a cancellation edge.

use finch_abi::symbols::lookup_runtime_symbol;
use finch_diagnostics::Span;
use finch_sema::{HirExpr, Ty, WellKnown};

use super::super::fn_lower::FnLowerer;
use crate::ir::{MirCallee, Operand, Place};

impl FnLowerer<'_, '_> {
    /// Evaluate an expression. `None` means that it diverged.
    pub(in crate::lower_hir) fn eval(&mut self, expr: &HirExpr) -> Option<Operand> {
        let value = self.lower_expr(expr);
        self.is_live().then_some(value)
    }

    /// Append the values of `args` in source order.
    pub(in crate::lower_hir) fn eval_all(
        &mut self,
        mut operands: Vec<Operand>,
        args: &[HirExpr],
    ) -> Option<Vec<Operand>> {
        for (i, arg) in args.iter().enumerate() {
            operands.push(self.eval_before(arg, &args[i + 1..])?);
        }
        Some(operands)
    }

    /// [`Self::eval_all`] converting `time.Duration` parameters to milliseconds.
    pub(super) fn eval_call(
        &mut self,
        wk: WellKnown,
        receiver: Vec<Operand>,
        args: &[HirExpr],
    ) -> Option<Vec<Operand>> {
        let receivers = receiver.len();
        let mut operands = self.eval_all(receiver, args)?;
        for (index, arg) in args.iter().enumerate() {
            if let Some(operand) = operands.get_mut(receivers + index) {
                *operand = self.milliseconds(wk, index, operand.clone(), arg);
            }
        }
        Some(operands)
    }

    /// The runtime counts time in milliseconds, the only field of a
    /// `Duration`. `value` is argument `index` of the built-in `wk`, whose
    /// arguments come in the order of its parameters. It stays as it is
    /// unless that parameter is declared as a `time.Duration`.
    pub(super) fn milliseconds(
        &mut self,
        wk: WellKnown,
        index: usize,
        value: Operand,
        arg: &HirExpr,
    ) -> Operand {
        let duration = Some(WellKnown::Duration.def_id());
        let declared = self.ctx.package.builtin_signatures.get(&wk.def_id());
        let declared = declared.and_then(|signature| signature.params.get(index));
        if declared.is_none_or(|(_, ty)| ty.nominal_def() != duration) {
            return value;
        }
        let ty = self.lower_ty(&arg.ty);
        let duration = self.b.save(value, ty, arg.span);
        Operand::Copy(Place::local(duration).field(0))
    }
    /// Call a runtime function and return its result.
    pub(super) fn call_runtime(
        &mut self,
        symbol: &str,
        operands: Vec<Operand>,
        result: &Ty,
        span: Span,
    ) -> Operand {
        let ty = self.lower_ty(result);
        let out = self.result_slot(ty, None, span);
        let cancels =
            lookup_runtime_symbol(symbol).is_some_and(|symbol| symbol.parks && !symbol.refuses);
        let cancel = |this: &mut Self, span| cancels.then(|| this.cancel_edge(span)).flatten();
        self.call_into(MirCallee::runtime(symbol), operands, out, cancel, span)
    }
}
