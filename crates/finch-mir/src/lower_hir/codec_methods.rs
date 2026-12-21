//! Dispatch and error paths shared by synthesized codecs. A Finch reader or
//! writer inherits typed defaults for the prelude's optional methods. The
//! runtime implements its methods separately on its opaque handles.

use finch_diagnostics::Span;
use finch_sema::{DefId, Ty, WellKnown};

use super::LowerCtx;
use super::types::{RES_ERR_TAG, RES_OK_TAG};
use crate::builder::MirBuilder;
use crate::ir::{AggregateKind, EnumId, LocalId, MirCallee, MirType, Operand, Place, Rvalue};

pub(super) enum DefaultMethod {
    UnsupportedEncoding(&'static str),
    UnsupportedDecoding(&'static str),
    RequiredField,
}

pub(super) fn default_method(method: DefId) -> Option<DefaultMethod> {
    Some(match WellKnown::from_def_id(method)? {
        WellKnown::EncoderStringMethod => DefaultMethod::UnsupportedEncoding("String"),
        WellKnown::EncoderBooleanMethod => DefaultMethod::UnsupportedEncoding("Bool"),
        WellKnown::EncoderNullMethod => DefaultMethod::UnsupportedEncoding("null"),
        WellKnown::EncoderFloatMethod => DefaultMethod::UnsupportedEncoding("Float64"),
        WellKnown::DecoderBooleanMethod => DefaultMethod::UnsupportedDecoding("Bool"),
        WellKnown::DecoderFloatMethod => DefaultMethod::UnsupportedDecoding("Float64"),
        WellKnown::RecordDecoderRequiredMethod => DefaultMethod::RequiredField,
        _ => return None,
    })
}

pub(super) fn variant(enum_id: EnumId, tag: u32, payload: Operand) -> Rvalue {
    Rvalue::Aggregate {
        kind: AggregateKind::Enum { enum_id, tag },
        operands: vec![payload],
    }
}

/// Rust entry points complete synchronously. A Finch implementation of a
/// codec trait can suspend or propagate cancellation.
pub(super) fn call(
    b: &mut MirBuilder,
    target: MirCallee,
    args: Vec<Operand>,
    dest: LocalId,
    span: Span,
) {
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
    pub(super) fn emit_codec_default(
        &mut self,
        b: &mut MirBuilder,
        target: &Ty,
        method: DefId,
        args: &[Ty],
        span: Span,
    ) {
        match (default_method(method), args) {
            (Some(DefaultMethod::UnsupportedEncoding(kind)), []) => {
                self.reject_encoding(b, kind, span);
            }
            (Some(DefaultMethod::UnsupportedDecoding(kind)), []) => {
                self.codec_error(
                    b,
                    WellKnown::DecodeError,
                    "invalidValue",
                    Operand::const_str(kind),
                    span,
                );
            }
            (Some(DefaultMethod::RequiredField), [inner]) => {
                self.emit_required_field(b, target, inner, span);
            }
            _ => self.emit_internal_error("invalid codec default method", span),
        }
    }

    pub(super) fn reject_encoding(&mut self, b: &mut MirBuilder, kind: &str, span: Span) {
        self.codec_error(
            b,
            WellKnown::EncodeError,
            "failed",
            Operand::const_str(format!("encoder does not support {kind}")),
            span,
        );
    }

    pub(super) fn codec_error(
        &mut self,
        b: &mut MirBuilder,
        error: WellKnown,
        case: &str,
        detail: Operand,
        span: Span,
    ) {
        let MirType::Enum(result) = b.func().return_ty else {
            self.emit_internal_error("codec method must return a Result", span);
            return;
        };
        let id = self.ensure_enum(error.def_id(), &[]);
        let Some(tag) = self.required_tag(id, case, span) else {
            return;
        };
        let reason = b.new_temp(MirType::Enum(id), None, span);
        b.assign(reason, variant(id, tag, detail), span);
        b.assign(
            LocalId::RETURN_PLACE,
            variant(result, RES_ERR_TAG, Operand::move_local(reason)),
            span,
        );
        b.ret(span);
    }

    /// `required<T>(name)` calls `field<T>(name)?` once. Only `.missing`
    /// becomes a new error. In particular `.present(nil)` is a value.
    fn emit_required_field(&mut self, b: &mut MirBuilder, reader: &Ty, inner: &Ty, span: Span) {
        let args = std::slice::from_ref(inner);
        let Some(read) = self.resolve_trait_method_func(
            WellKnown::RecordDecoder.def_id(),
            WellKnown::RecordDecoderFieldMethod.def_id(),
            reader,
            args,
        ) else {
            self.emit_internal_error("missing RecordDecoder.field implementation", span);
            return;
        };
        let field_id = self.ensure_enum(WellKnown::Field.def_id(), args);
        let Some(present) = self.required_tag(field_id, "present", span) else {
            return;
        };
        let field = Ty::well_known_enum(WellKnown::Field, vec![inner.clone()]);
        let error = Ty::well_known_enum(WellKnown::DecodeError, vec![]);
        let source = self.ensure_result_enum(&field, &error);
        let result = self.ensure_result_enum(inner, &error);
        let response = b.new_temp(MirType::Enum(source), None, span);
        let name = LocalId::new(2);
        call(
            b,
            MirCallee::Direct(read),
            vec![
                Operand::copy_local(LocalId::new(1)),
                Operand::copy_local(name),
            ],
            response,
            span,
        );
        self.check_res_or_return_err_into(b, response, source, result, span);

        let value = Place::local(response).variant_payload(RES_OK_TAG, 0);
        let tag = b.new_temp(MirType::i64(), None, span);
        b.assign(tag, Rvalue::Discriminant(value.clone()), span);
        let found = b.new_block();
        let missing = b.new_block();
        b.switch_int(
            Operand::move_local(tag),
            vec![(i128::from(present), found)],
            missing,
            span,
        );
        b.switch_to_block(missing);
        self.codec_error(
            b,
            WellKnown::DecodeError,
            "missingKey",
            Operand::copy_local(name),
            span,
        );
        b.switch_to_block(found);
        b.assign(
            LocalId::RETURN_PLACE,
            variant(
                result,
                RES_OK_TAG,
                Operand::Copy(value.variant_payload(present, 0)),
            ),
            span,
        );
        b.ret(span);
    }
}
