//! Integer codec adapters. Finch's public codec traits exchange `Int`.
//! The runtime also accepts an unsigned word, so JSON can preserve every
//! `UInt64` without converting through a floating-point number.

use finch_diagnostics::Span;
use finch_sema::{IntKind, Ty, WellKnown};

use super::LowerCtx;
use super::codec_methods::{call, variant};
use super::numeric::checked_integer_bits;
use super::types::RES_OK_TAG;
use crate::builder::MirBuilder;
use crate::ir::{EnumId, LocalId, MirCallee, MirType, Operand, Place};

impl LowerCtx<'_> {
    pub(super) fn emit_integer_encode(
        &mut self,
        b: &mut MirBuilder,
        kind: IntKind,
        enc_ty: &Ty,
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
            b.switch_to_block(bad);
            self.codec_error(
                b,
                WellKnown::EncodeError,
                "failed",
                Operand::const_str("integer outside Int range"),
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
            b.switch_to_block(bad);
            self.codec_error(
                b,
                WellKnown::DecodeError,
                "invalidValue",
                Operand::const_str(kind.as_str()),
                span,
            );
        }
    }
}
