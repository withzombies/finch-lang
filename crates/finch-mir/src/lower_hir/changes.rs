//! What a program that holds changes of itself asks the runtime about them.

use finch_abi::changes::ChangeNote;
use finch_abi::symbols;
use finch_diagnostics::Span;
use finch_sema::hir::ChangeStep;

use super::fn_lower::FnLowerer;
use crate::ir::{MirCallee, MirType, Operand};

impl FnLowerer<'_, '_> {
    pub(super) fn lower_change(&mut self, number: u32, step: ChangeStep, span: Span) -> Operand {
        let number = Operand::const_i64(i64::from(number));
        let note = match step {
            ChangeStep::IsOn => {
                let symbol = symbols::RT_CHANGE_IS_ON;
                let answer = self
                    .b
                    .runtime_value(symbol, vec![number], MirType::Bool, span);
                return Operand::copy_local(answer);
            }
            ChangeStep::RunsOther => ChangeNote::RunsOther,
            ChangeStep::HasOtherValue => ChangeNote::HasOtherValue,
        };
        let args = vec![number, Operand::const_i64(note as i64)];
        self.b.call_next(
            MirCallee::runtime(symbols::RT_CHANGE_NOTE),
            args,
            None,
            span,
        );
        Operand::const_void()
    }
}
