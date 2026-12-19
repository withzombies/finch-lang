//! Integer codec adapters. Finch's public codec traits exchange `Int`.
//! The runtime also accepts an unsigned word, so JSON can preserve every
//! `UInt64` without converting through a floating-point number.

use finch_diagnostics::Span;
use finch_sema::{IntKind, Ty, WellKnown};

use super::LowerCtx;
use super::numeric::checked_integer_bits;
use super::types::{RES_ERR_TAG, RES_OK_TAG};
use crate::builder::MirBuilder;
use crate::ir::{
    AggregateKind, BlockId, EnumId, LocalId, MirCallee, MirType, Operand, Place, Rvalue,
};

fn variant(enum_id: EnumId, tag: u32, payload: Operand) -> Rvalue {
    Rvalue::Aggregate {
        kind: AggregateKind::Enum { enum_id, tag },
        operands: vec![payload],
    }
}

/// Rust entry points complete synchronously. A Finch implementation of a
/// codec trait can suspend or propagate cancellation.
fn call(b: &mut MirBuilder, target: MirCallee, args: Vec<Operand>, dest: LocalId, span: Span) {
    let next = b.new_block();
    let cancel = matches!(target, MirCallee::Direct(_)).then(|| b.new_block());
    b.call(
        target,
        args,
        Some(Place::local(dest)),
        next,
        None,
        cancel,
        false,
        span,
    );
    if let Some(block) = cancel {
        b.switch_to_block(block);
        b.propagate_cancel(span);
    }
    b.switch_to_block(next);
}

impl LowerCtx<'_> {
    pub(super) fn emit_integer_encode(
        &mut self,
        b: &mut MirBuilder,
        kind: IntKind,
        enc_ty: &Ty,
        result: EnumId,
        span: Span,
    ) {
        let runtime =
            matches!(enc_ty, Ty::Opaque { def, .. } if *def == WellKnown::Encoder.def_id());
        let (word, callee) = if runtime && !kind.is_signed() {
            (IntKind::UInt, MirCallee::runtime("rt_codec_enc_unsigned"))
        } else {
            let Some(id) = self.resolve_trait_method_func(
                WellKnown::Encoder.def_id(),
                WellKnown::EncoderIntegerMethod.def_id(),
                enc_ty,
                &[],
            ) else {
                self.emit_internal_error("missing Encoder.integer implementation", span);
                return;
            };
            (IntKind::Int, MirCallee::Direct(id))
        };
        let (value, failure) =
            checked_integer_bits(b, Operand::copy_local(LocalId::new(1)), kind, word, span);
        call(
            b,
            callee,
            vec![Operand::copy_local(LocalId::new(2)), value],
            LocalId::RETURN_PLACE,
            span,
        );
        b.ret(span);
        if let Some(bad) = failure {
            self.integer_codec_error(
                b,
                bad,
                result,
                WellKnown::EncodeError,
                "integer outside Int range",
                span,
            );
        }
    }

    pub(super) fn emit_integer_decode(
        &mut self,
        b: &mut MirBuilder,
        kind: IntKind,
        dec_ty: &Ty,
        result: EnumId,
        span: Span,
    ) {
        let runtime =
            matches!(dec_ty, Ty::Opaque { def, .. } if *def == WellKnown::Decoder.def_id());
        let (word, callee) = if runtime && !kind.is_signed() {
            (IntKind::UInt, MirCallee::runtime("rt_codec_dec_unsigned"))
        } else {
            let Some(id) = self.resolve_trait_method_func(
                WellKnown::Decoder.def_id(),
                WellKnown::DecoderIntegerMethod.def_id(),
                dec_ty,
                &[],
            ) else {
                self.emit_internal_error("missing Decoder.integer implementation", span);
                return;
            };
            (IntKind::Int, MirCallee::Direct(id))
        };
        let args = vec![Operand::copy_local(LocalId::new(1))];
        if kind == word {
            call(b, callee, args, LocalId::RETURN_PLACE, span);
            b.ret(span);
            return;
        }
        let source = self.ensure_result_enum(
            &Ty::Int(word),
            &Ty::well_known_enum(WellKnown::DecodeError, vec![]),
        );
        let tmp = b.new_temp(MirType::Enum(source), None, span);
        call(b, callee, args, tmp, span);
        self.check_res_or_return_err_into(b, tmp, source, result, span);
        let payload = Operand::Copy(Place::local(tmp).variant_payload(RES_OK_TAG, 0));
        let (value, failure) = checked_integer_bits(b, payload, word, kind, span);
        b.assign(
            LocalId::RETURN_PLACE,
            variant(result, RES_OK_TAG, value),
            span,
        );
        b.ret(span);
        if let Some(bad) = failure {
            self.integer_codec_error(b, bad, result, WellKnown::DecodeError, kind.as_str(), span);
        }
    }

    fn integer_codec_error(
        &mut self,
        b: &mut MirBuilder,
        block: BlockId,
        result: EnumId,
        error: WellKnown,
        message: &str,
        span: Span,
    ) {
        b.switch_to_block(block);
        let id = self.ensure_enum(error.def_id(), &[]);
        let name = if error == WellKnown::EncodeError {
            "failed"
        } else {
            "invalidValue"
        };
        let Some(tag) = self.required_tag(id, name, span) else {
            return;
        };
        let reason = b.new_temp(MirType::Enum(id), None, span);
        b.assign(reason, variant(id, tag, Operand::const_str(message)), span);
        b.assign(
            LocalId::RETURN_PLACE,
            variant(result, RES_ERR_TAG, Operand::move_local(reason)),
            span,
        );
        b.ret(span);
    }
}
