//! Dispatch and error paths shared by synthesized codecs. A Finch reader or
//! writer inherits typed defaults for the prelude's optional methods. The
//! runtime implements its methods separately on its opaque handles.

use finch_abi::prelude_cases::{DecodeErrorCase, EncodeErrorCase, FieldCase, PreludeCase};
use finch_diagnostics::Span;
use finch_sema::{DefId, Ty, WellKnown};

use super::LowerCtx;
use super::types::{RES_ERR_TAG, RES_OK_TAG};
use crate::builder::MirBuilder;
use crate::ir::{LocalId, MirCallee, MirType, Operand, Place};

pub(super) enum DefaultMethod {
    UnsupportedEncoding(&'static str),
    UnsupportedDecoding(&'static str),
    RequiredField,
    NoFieldList,
}

/// The traits of a format. The runtime has a handle for each of them.
pub(super) fn is_format(known: WellKnown) -> bool {
    use WellKnown::{Decoder, Encoder, ListDecoder, RecordDecoder};
    matches!(known, Encoder | Decoder | RecordDecoder | ListDecoder)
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
        WellKnown::DecodeVisitFieldsMethod => DefaultMethod::NoFieldList,
        _ => return None,
    })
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
    let dest = Some(Place::local(dest));
    if matches!(target, MirCallee::Direct(_)) {
        b.call_finch(target, args, dest, None, span);
    } else {
        b.call_next(target, args, dest, span);
    }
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
                let detail = Operand::const_str(kind);
                self.codec_error(b, DecodeErrorCase::InvalidValue, detail, span);
            }
            (Some(DefaultMethod::RequiredField), [inner]) => {
                self.emit_required_field(b, target, inner, span);
            }
            // A type with its own `decode` has no list unless it writes one.
            (Some(DefaultMethod::NoFieldList), [_visitor]) => {
                b.return_value(Operand::const_bool(false), span);
            }
            _ => self.emit_internal_error("invalid codec default method", span),
        }
    }

    pub(super) fn reject_encoding(&mut self, b: &mut MirBuilder, kind: &str, span: Span) {
        let detail = Operand::const_str(format!("encoder does not support {kind}"));
        self.codec_error(b, EncodeErrorCase::Failed, detail, span);
    }

    /// Return `.err` of a case of `EncodeError` or `DecodeError`, with the
    /// detail of a case that carries one.
    pub(super) fn codec_error(
        &mut self,
        b: &mut MirBuilder,
        case: impl PreludeCase,
        detail: impl Into<Option<Operand>>,
        span: Span,
    ) {
        let MirType::Enum(result) = b.func().return_ty else {
            self.emit_internal_error("codec method must return a Result", span);
            return;
        };
        let error = self.prelude_case(case);
        let detail = detail.into().into_iter().collect();
        b.return_nested((result, RES_ERR_TAG), error, detail, span);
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
        let present = FieldCase::Present.tag();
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
        self.ok_or_return(b, response, source, result, span);

        let value = Place::local(response).variant_payload(RES_OK_TAG, 0);
        let tag = b.tag(value.clone(), span);
        let found = b.new_block();
        let missing = b.new_block();
        b.switch_int(
            Operand::move_local(tag),
            vec![(i128::from(present), found)],
            missing,
            span,
        );
        b.switch_to_block(missing);
        let name = Operand::copy_local(name);
        self.codec_error(b, DecodeErrorCase::MissingKey, name, span);
        b.switch_to_block(found);
        let value = Operand::Copy(value.variant_payload(present, 0));
        b.return_variant(result, RES_OK_TAG, vec![value], span);
    }
}
