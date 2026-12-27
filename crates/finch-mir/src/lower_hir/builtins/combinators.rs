//! `map`, `andThen`, `unwrapOr` and the like on Optional and Result.
//!
//! Both are enums where the operation reads the payload of one case and the
//! other case passes through.

use finch_diagnostics::Span;
use finch_sema::{HirExpr, Ty, WellKnown};

use super::super::fn_lower::FnLowerer;
use super::super::types::{OPT_NONE_TAG, OPT_SOME_TAG, RES_ERR_TAG, RES_OK_TAG};
use crate::ir::{MirType, Operand, Rvalue};

impl FnLowerer<'_, '_> {
    pub(super) fn lower_combinator(
        &mut self,
        wk: WellKnown,
        (value, ty): (Operand, Ty),
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Option<Operand> {
        use WellKnown::*;
        let (tag, other, payload) = match (&ty, wk) {
            (Ty::Optional(some), _) => (OPT_SOME_TAG, OPT_NONE_TAG, some),
            (Ty::Result { err, .. }, ResultMapErrorMethod | ResultErrMethod) => {
                (RES_ERR_TAG, RES_OK_TAG, err)
            }
            (Ty::Result { ok, .. }, _) => (RES_OK_TAG, RES_ERR_TAG, ok),
            _ => {
                self.emit_internal_error(format!("wrong receiver for {wk:?}"), span);
                return None;
            }
        };
        let payload_ty = self.ctx.lower_ty(payload);
        let source_ty = self.ctx.lower_ty(&ty);
        let source = self.b.save(value, source_ty, span);
        let payload = Operand::payload(source, tag);
        // A fallback value is evaluated even if it is not needed.
        let argument = match args {
            [argument] => Some(self.save_expr(argument)?),
            _ => None,
        };
        let out_ty = self.lower_ty(ret_ty);
        let name = match ty {
            Ty::Optional(_) => "opt_comb",
            _ => "res_comb",
        };
        let out = self.b.new_temp(out_ty.clone(), Some(name.into()), span);
        let hand = self.hand_for_closure(ret_ty, span);
        let blocks = self.b.branch_on_tag(source, tag, span);
        if let (OptionalUnwrapOrMethod | ResultUnwrapOrMethod, Some(fallback)) = (wk, argument) {
            let fallback = Rvalue::Use(Operand::copy_local(fallback));
            self.b
                .choose(out, blocks, (Rvalue::Use(payload), fallback), span);
            return Some(Operand::move_local(out));
        }
        let MirType::Enum(out_id) = out_ty else {
            self.emit_internal_error(format!("wrong result for {wk:?}"), span);
            return None;
        };
        let Some(callback) = argument else {
            // Result.ok and Result.err
            let some = if payload_ty.is_void() {
                Vec::new()
            } else {
                vec![payload]
            };
            let values = (
                Rvalue::variant(out_id, OPT_SOME_TAG, some),
                Rvalue::variant(out_id, OPT_NONE_TAG, Vec::new()),
            );
            self.b.choose(out, blocks, values, span);
            return Some(Operand::move_local(out));
        };

        let done = self.b.new_block();
        self.b.switch_to_block(blocks.1);
        let kept = match ty {
            Ty::Optional(_) => Vec::new(),
            _ => vec![Operand::payload(source, other)],
        };
        self.b.set_variant(out, out_id, other, kept, span);
        self.b.goto(done, span);

        self.b.switch_to_block(blocks.0);
        if let Some(hand) = &hand {
            self.hand_to_closure(hand, source, span);
        }
        let input = self.b.save(payload, payload_ty, span);
        // The closure is the only one that needs the payload now.
        self.b.storage_dead(source, span);
        let result = self.call_closure(callback, vec![Operand::move_local(input)], span)?;
        let result = Operand::move_local(result);
        if matches!(wk, OptionalAndThenMethod | ResultAndThenMethod) {
            self.b.set(out, result, span);
        } else {
            self.b.set_variant(out, out_id, tag, vec![result], span);
        }
        self.b.goto(done, span);
        self.b.switch_to_block(done);
        Some(Operand::move_local(out))
    }
}
