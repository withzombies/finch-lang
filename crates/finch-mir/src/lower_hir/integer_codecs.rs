//! Integer codec adapters. Finch's public codec traits exchange `Int`.
//! The runtime also accepts an unsigned word, so JSON can preserve every
//! `UInt64` without converting through a floating-point number.

use finch_abi::prelude_cases::{DecodeErrorCase, EncodeErrorCase};
use finch_abi::symbols;
use finch_diagnostics::Span;
use finch_sema::{IntKind, Ty, WellKnown};

use super::LowerCtx;
use super::codec_methods::call;
use super::numeric::checked_integer_bits;
use super::types::RES_OK_TAG;
use super::value_codecs::is_handle;
use crate::builder::MirBuilder;
use crate::ir::{EnumId, LocalId, MirCallee, MirType, Operand};

impl LowerCtx<'_> {
    /// The word a writer or reader exchanges for an integer of `kind`, and
    /// the function that does it. Only the runtime's own handle has an
    /// `unsigned` entry. Every other format goes through its `integer`.
    fn integer_callee(
        &mut self,
        (handle, method): (WellKnown, WellKnown),
        unsigned: &'static str,
        kind: IntKind,
        format: &Ty,
        span: Span,
    ) -> Option<(IntKind, MirCallee)> {
        if is_handle(format, handle) && !kind.is_signed() {
            return Some((IntKind::UInt, MirCallee::runtime(unsigned)));
        }
        let found = self.resolve_trait_method_func(handle.def_id(), method.def_id(), format, &[]);
        let Some(id) = found else {
            self.emit_internal_error(format!("missing {handle:?}.integer implementation"), span);
            return None;
        };
        Some((IntKind::Int, MirCallee::Direct(id)))
    }

    pub(super) fn emit_integer_encode(
        &mut self,
        b: &mut MirBuilder,
        kind: IntKind,
        enc_ty: &Ty,
        span: Span,
    ) {
        let method = (WellKnown::Encoder, WellKnown::EncoderIntegerMethod);
        let unsigned = symbols::RT_CODEC_ENC_UNSIGNED;
        let Some((word, callee)) = self.integer_callee(method, unsigned, kind, enc_ty, span) else {
            return;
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
            let detail = Operand::const_str("integer outside Int range");
            self.codec_error(b, EncodeErrorCase::Failed, detail, span);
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
        let method = (WellKnown::Decoder, WellKnown::DecoderIntegerMethod);
        let unsigned = symbols::RT_CODEC_DEC_UNSIGNED;
        let Some((word, callee)) = self.integer_callee(method, unsigned, kind, dec_ty, span) else {
            return;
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
        let payload = self.ok_or_return(b, tmp, source, result, span);
        let (value, failure) = checked_integer_bits(b, payload, word, kind, span);
        b.return_variant(result, RES_OK_TAG, vec![value], span);
        if let Some(bad) = failure {
            b.switch_to_block(bad);
            let detail = Operand::const_str(kind.as_str());
            self.codec_error(b, DecodeErrorCase::InvalidValue, detail, span);
        }
    }
}
