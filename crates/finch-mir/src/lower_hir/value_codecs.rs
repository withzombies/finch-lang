//! Codecs for built-in types and the methods of the runtime's own encoder and
//! decoder. Records and enums have theirs in `records`.

use finch_abi::symbols::*;
use finch_diagnostics::Span;
use finch_sema::{DefId, Ty, WellKnown};

use super::LowerCtx;
use super::types::{OPT_NONE_TAG, OPT_SOME_TAG, RES_ERR_TAG, RES_OK_TAG};
use crate::builder::MirBuilder;
use crate::ir::{BinaryOp, EnumId, LocalId, MirType, Operand, Place};

const ENCODE: (WellKnown, WellKnown) = (WellKnown::Encode, WellKnown::EncodeMethod);
const DECODE: (WellKnown, WellKnown) = (WellKnown::Decode, WellKnown::DecodeMethod);

fn error_ty(error: WellKnown) -> Ty {
    Ty::well_known_enum(error, vec![])
}

fn is_handle(ty: &Ty, handle: WellKnown) -> bool {
    matches!(ty, Ty::Opaque { def, .. } if *def == handle.def_id())
}

impl LowerCtx<'_> {
    /// Unwrap a success, or return the error as the function's own result.
    pub(super) fn ok_or_return(
        &self,
        b: &mut MirBuilder,
        value: LocalId,
        from: EnumId,
        into: EnumId,
        span: Span,
    ) -> Operand {
        let (ok, failed) = b.branch_on_tag(value, RES_OK_TAG, span);
        b.switch_to_block(failed);
        let error = self
            .module
            .enum_def(from)
            .and_then(|e| e.variant_by_tag(RES_ERR_TAG))
            .and_then(|v| v.fields.first())
            .cloned()
            .unwrap_or(MirType::Void);
        let error = b.save(Operand::payload(value, RES_ERR_TAG), error, span);
        b.return_variant(into, RES_ERR_TAG, vec![Operand::move_local(error)], span);
        b.switch_to_block(ok);
        Operand::payload(value, RES_OK_TAG)
    }

    /// Return whatever a method of `ty` returns.
    fn forward(
        &mut self,
        b: &mut MirBuilder,
        method: (WellKnown, WellKnown),
        ty: &Ty,
        type_args: &[Ty],
        args: Vec<Operand>,
        span: Span,
    ) {
        let Some(callee) = self.witness(method, ty, type_args) else {
            self.emit_internal_error(format!("missing {:?} implementation", method.1), span);
            return;
        };
        let dest = Some(Place::local(LocalId::RETURN_PLACE));
        b.call_finch(callee, args, dest, None, span);
        b.ret(span);
    }

    /// Encode a nested value and return early if that fails.
    fn encode_part(
        &mut self,
        b: &mut MirBuilder,
        value: Operand,
        ty: &Ty,
        (encoder, encoder_ty): (LocalId, &Ty),
        result: EnumId,
        span: Span,
    ) {
        let Some(encode) = self.witness(ENCODE, ty, std::slice::from_ref(encoder_ty)) else {
            self.emit_internal_error("missing Encode implementation", span);
            return;
        };
        let out = b.new_temp(MirType::Enum(result), None, span);
        let args = vec![value, Operand::copy_local(encoder)];
        b.call_finch(encode, args, Some(out.into()), None, span);
        self.ok_or_return(b, out, result, result, span);
    }

    /// Decode a nested value and return early if that fails.
    fn decode_part(
        &mut self,
        b: &mut MirBuilder,
        decoder: Operand,
        ty: &Ty,
        decoder_ty: &Ty,
        result: EnumId,
        span: Span,
    ) -> Operand {
        let Some(decode) = self.witness(DECODE, ty, std::slice::from_ref(decoder_ty)) else {
            self.emit_internal_error("missing Decode implementation", span);
            return Operand::const_void();
        };
        let part = self.ensure_result_enum(ty, &error_ty(WellKnown::DecodeError));
        let out = b.new_temp(MirType::Enum(part), None, span);
        b.call_finch(decode, vec![decoder], Some(out.into()), None, span);
        self.ok_or_return(b, out, part, result, span)
    }

    pub(super) fn emit_synth_encode(
        &mut self,
        b: &mut MirBuilder,
        ty: &Ty,
        encoder_ty: &Ty,
        span: Span,
    ) {
        let runtime = is_handle(encoder_ty, WellKnown::Encoder);
        let method = match ty {
            Ty::Int(kind) => return self.emit_integer_encode(b, *kind, encoder_ty, span),
            Ty::String => WellKnown::EncoderStringMethod,
            Ty::Bool => WellKnown::EncoderBooleanMethod,
            Ty::Float64 => WellKnown::EncoderFloatMethod,
            Ty::Array(_) if runtime => return self.encode_elements(b, ty, encoder_ty, span),
            Ty::Dict(key, _) if runtime && **key == Ty::String => {
                return self.encode_elements(b, ty, encoder_ty, span);
            }
            Ty::Optional(some) => return self.encode_optional(b, some, encoder_ty, span),
            // The public Encoder trait has no operations for these shapes.
            // Succeeding without writing a value would corrupt the enclosing record.
            Ty::Array(_) => return self.reject_encoding(b, "array", span),
            Ty::Dict(_, _) => return self.reject_encoding(b, "dictionary", span),
            _ => return self.reject_encoding(b, "value", span),
        };
        let args = [2, 1].map(|arg| Operand::copy_local(LocalId::new(arg)));
        self.forward(
            b,
            (WellKnown::Encoder, method),
            encoder_ty,
            &[],
            args.into(),
            span,
        );
    }

    /// An array as a list, or a dictionary with string keys as a record.
    fn encode_elements(&mut self, b: &mut MirBuilder, ty: &Ty, encoder_ty: &Ty, span: Span) {
        let encoder = LocalId::new(2);
        let result = self.ensure_result_enum(&Ty::Void, &error_ty(WellKnown::EncodeError));
        let mut args = vec![Operand::copy_local(encoder)];
        let (begin, end) = if matches!(ty, Ty::Array(_)) {
            (RT_CODEC_ENC_BEGIN_LIST, RT_CODEC_ENC_END_LIST)
        } else {
            let name = b.save(Operand::const_str("Map"), MirType::String, span);
            args.push(Operand::move_local(name));
            (RT_CODEC_ENC_BEGIN_RECORD, RT_CODEC_ENC_END_RECORD)
        };
        let begun = b.runtime_value(begin, args, MirType::Enum(result), span);
        self.ok_or_return(b, begun, result, result, span);

        let (items, values) = self.snapshot(b, LocalId::new(1).into(), ty, span);
        let count = b.array_length(items.clone(), span);
        let scan = b.count(Operand::const_i64(0), count, span);
        let array = if let Some(values) = &values {
            let key = b.array_item(items, scan.index, MirType::String, span);
            let args = vec![Operand::copy_local(encoder), Operand::move_local(key)];
            let named = b.runtime_value(RT_CODEC_ENC_FIELD_KEY, args, MirType::Enum(result), span);
            self.ok_or_return(b, named, result, result, span);
            values.clone()
        } else {
            b.runtime_call(RT_CODEC_ENC_LIST_ELEM, &[encoder], None, span);
            items
        };
        let (Ty::Array(element) | Ty::Dict(_, element)) = ty else {
            self.emit_internal_error("expected elements to encode", span);
            return;
        };
        let item = b.array_item(array, scan.index, self.lower_ty(element), span);
        let item = Operand::move_local(item);
        self.encode_part(b, item, element, (encoder, encoder_ty), result, span);
        if values.is_some() {
            b.runtime_call(RT_CODEC_ENC_FIELD_END, &[encoder], None, span);
        }
        b.advance(&scan, span);
        b.goto(scan.header, span);
        b.switch_to_block(scan.done);
        b.runtime_call(end, &[encoder], Some(LocalId::RETURN_PLACE), span);
        b.ret(span);
    }

    /// `null` or the value. An optional optional has no encoding for
    /// `.some(nil)`.
    fn encode_optional(&mut self, b: &mut MirBuilder, some: &Ty, encoder_ty: &Ty, span: Span) {
        let encoder = Operand::copy_local(LocalId::new(2));
        let (absent, present) = b.branch_on_tag(LocalId::new(1), OPT_NONE_TAG, span);
        b.switch_to_block(absent);
        let null = (WellKnown::Encoder, WellKnown::EncoderNullMethod);
        self.forward(b, null, encoder_ty, &[], vec![encoder.clone()], span);
        b.switch_to_block(present);
        let value = Operand::payload(LocalId::new(1), OPT_SOME_TAG);
        let mut value = b.save(value, self.lower_ty(some), span);
        let mut ty = some;
        if let Ty::Optional(leaf) = some {
            let (ambiguous, present) = b.branch_on_tag(value, OPT_NONE_TAG, span);
            b.switch_to_block(ambiguous);
            let result = self.ensure_result_enum(&Ty::Void, &error_ty(WellKnown::EncodeError));
            let error = self.ensure_enum(WellKnown::EncodeError.def_id(), &[]);
            let Some(tag) = self.required_tag(error, "ambiguousNull", span) else {
                return;
            };
            b.return_nested((result, RES_ERR_TAG), (error, tag), Vec::new(), span);
            b.switch_to_block(present);
            let inner = Operand::payload(value, OPT_SOME_TAG);
            value = b.save(inner, self.lower_ty(leaf), span);
            ty = leaf;
        }
        let args = vec![Operand::move_local(value), encoder];
        self.forward(b, ENCODE, ty, std::slice::from_ref(encoder_ty), args, span);
    }

    pub(super) fn emit_synth_decode(
        &mut self,
        b: &mut MirBuilder,
        ty: &Ty,
        decoder_ty: &Ty,
        span: Span,
    ) {
        let runtime = is_handle(decoder_ty, WellKnown::Decoder);
        let result = self.ensure_result_enum(ty, &error_ty(WellKnown::DecodeError));
        let mut type_args = Vec::new();
        let method = match ty {
            Ty::Int(kind) => return self.emit_integer_decode(b, *kind, decoder_ty, result, span),
            Ty::String => WellKnown::DecoderStringMethod,
            Ty::Bool => WellKnown::DecoderBooleanMethod,
            Ty::Float64 => WellKnown::DecoderFloatMethod,
            Ty::Array(element) if runtime => {
                return self.decode_elements(b, ty, element, decoder_ty, result, span);
            }
            Ty::Dict(key, element) if runtime && **key == Ty::String => {
                return self.decode_elements(b, ty, element, decoder_ty, result, span);
            }
            Ty::Optional(some) => {
                type_args.push((**some).clone());
                WellKnown::DecoderOptionalMethod
            }
            _ => {
                let detail = Operand::const_str("cannot decode value");
                let error = WellKnown::DecodeError;
                return self.codec_error(b, error, "invalidValue", detail, span);
            }
        };
        let args = vec![Operand::copy_local(LocalId::new(1))];
        let method = (WellKnown::Decoder, method);
        self.forward(b, method, decoder_ty, &type_args, args, span);
    }

    /// The reverse of [`Self::encode_elements`].
    fn decode_elements(
        &mut self,
        b: &mut MirBuilder,
        ty: &Ty,
        element: &Ty,
        decoder_ty: &Ty,
        result: EnumId,
        span: Span,
    ) {
        let decoder = LocalId::new(1);
        let is_map = matches!(ty, Ty::Dict(..));
        let (length, child, insert) = if is_map {
            (RT_CODEC_DEC_MAP_LEN, RT_CODEC_DEC_MAP_VAL, RT_DICT_INSERT)
        } else {
            (RT_CODEC_DEC_LIST_LEN, RT_CODEC_DEC_LIST_ELEM, RT_ARRAY_PUSH)
        };
        let counted = self.ensure_result_enum(&Ty::int(), &error_ty(WellKnown::DecodeError));
        let args = vec![Operand::copy_local(decoder)];
        let count = b.runtime_value(length, args, MirType::Enum(counted), span);
        let count = self.ok_or_return(b, count, counted, result, span);
        let count = b.save(count, MirType::i64(), span);
        let out_ty = self.lower_ty(ty);
        let out = b.new_local(out_ty.clone(), true, None, span);
        b.set(out, Operand::empty(out_ty.clone()), span);
        let alloc = if is_map { RT_DICT_NEW } else { RT_ARRAY_NEW };
        let positive = b.test(
            BinaryOp::Gt,
            Operand::copy_local(count),
            Operand::const_i64(0),
            span,
        );
        let (reserve, body) = b.fork(positive, span);
        b.switch_to_block(reserve);
        let made = b.runtime_value(
            alloc,
            vec![Operand::copy_local(count)],
            out_ty.clone(),
            span,
        );
        b.set(out, Operand::move_local(made), span);
        b.goto(body, span);
        b.switch_to_block(body);
        let scan = b.count(Operand::const_i64(0), count, span);
        let position = vec![
            Operand::copy_local(decoder),
            Operand::copy_local(scan.index),
        ];
        let mut args = vec![Operand::copy_local(out)];
        if is_map {
            let key = position.clone();
            let key = b.runtime_value(RT_CODEC_DEC_MAP_KEY, key, MirType::String, span);
            args.push(Operand::move_local(key));
        }
        let child = b.runtime_value(child, position, self.lower_ty(decoder_ty), span);
        let value = self.decode_child(b, child, element, result, span);
        let value = b.save(value, self.lower_ty(element), span);
        args.extend([Operand::move_local(value), Operand::NULL]);
        let next = b.runtime_value(insert, args, out_ty, span);
        b.set(out, Operand::move_local(next), span);
        b.advance(&scan, span);
        b.goto(scan.header, span);
        b.switch_to_block(scan.done);
        b.return_variant(result, RES_OK_TAG, vec![Operand::move_local(out)], span);
    }

    /// Methods of the runtime's encoder, decoder and record decoder.
    pub(super) fn emit_runtime_codec_method(
        &mut self,
        b: &mut MirBuilder,
        method: DefId,
        type_args: &[Ty],
        span: Span,
    ) {
        use WellKnown::*;
        let method = WellKnown::from_def_id(method);
        let symbol = match (method, type_args) {
            (Some(EncoderBeginRecordMethod), _) => RT_CODEC_ENC_BEGIN_RECORD,
            (Some(EncoderEndRecordMethod), _) => RT_CODEC_ENC_END_RECORD,
            (Some(EncoderIntegerMethod), _) => RT_CODEC_ENC_INTEGER,
            (Some(EncoderStringMethod), _) => RT_CODEC_ENC_STRING,
            (Some(EncoderFloatMethod), _) => RT_CODEC_ENC_FLOAT,
            (Some(EncoderBooleanMethod), _) => RT_CODEC_ENC_BOOLEAN,
            (Some(EncoderNullMethod), _) => RT_CODEC_ENC_NULL,
            (Some(DecoderRecordMethod), _) => RT_CODEC_DEC_RECORD,
            (Some(DecoderIntegerMethod), _) => RT_CODEC_DEC_INTEGER,
            (Some(DecoderStringMethod), _) => RT_CODEC_DEC_STRING,
            (Some(DecoderFloatMethod), _) => RT_CODEC_DEC_FLOAT,
            (Some(DecoderBooleanMethod), _) => RT_CODEC_DEC_BOOLEAN,
            (Some(RecordDecoderKeysMethod), _) => RT_CODEC_REC_KEYS,
            (Some(EncoderFieldMethod), [ty]) => return self.encode_field(b, ty, span),
            (Some(DecoderOptionalMethod), [ty]) => return self.decode_optional(b, ty, span),
            (Some(RecordDecoderRequiredMethod), [ty]) => {
                return self.decode_field(b, ty, true, span);
            }
            (Some(RecordDecoderFieldMethod), [ty]) => {
                return self.decode_field(b, ty, false, span);
            }
            _ => {
                self.emit_internal_error(format!("no runtime codec method {method:?}"), span);
                return;
            }
        };
        let args = b.func().params.clone();
        b.runtime_call(symbol, &args, Some(LocalId::RETURN_PLACE), span);
        b.ret(span);
    }

    fn encode_field(&mut self, b: &mut MirBuilder, ty: &Ty, span: Span) {
        let [encoder, name, value] = [1, 2, 3].map(LocalId::new);
        let result = self.ensure_result_enum(&Ty::Void, &error_ty(WellKnown::EncodeError));
        let args = vec![Operand::copy_local(encoder), Operand::copy_local(name)];
        let named = b.runtime_value(RT_CODEC_ENC_FIELD_KEY, args, MirType::Enum(result), span);
        self.ok_or_return(b, named, result, result, span);
        let encoder_ty = Ty::well_known_opaque(WellKnown::Encoder, vec![]);
        let value = Operand::copy_local(value);
        self.encode_part(b, value, ty, (encoder, &encoder_ty), result, span);
        b.runtime_call(RT_CODEC_ENC_FIELD_END, &[encoder], None, span);
        b.return_variant(result, RES_OK_TAG, vec![Operand::const_void()], span);
    }

    fn decode_optional(&mut self, b: &mut MirBuilder, ty: &Ty, span: Span) {
        let decoder = Operand::copy_local(LocalId::new(1));
        let decoder_ty = Ty::well_known_opaque(WellKnown::Decoder, vec![]);
        let optional = self.ensure_optional_enum(ty);
        let result = self.ensure_result_enum(
            &Ty::Optional(Box::new(ty.clone())),
            &error_ty(WellKnown::DecodeError),
        );
        let ok = (result, RES_OK_TAG);
        let null = b.runtime_value(
            RT_CODEC_DEC_IS_NULL,
            vec![decoder.clone()],
            MirType::Bool,
            span,
        );
        let (null, present) = b.fork(null, span);
        b.switch_to_block(null);
        b.return_nested(ok, (optional, OPT_NONE_TAG), Vec::new(), span);
        b.switch_to_block(present);
        let value = self.decode_part(b, decoder, ty, &decoder_ty, result, span);
        b.return_nested(ok, (optional, OPT_SOME_TAG), vec![value], span);
    }

    /// `required<T>(name)` or `field<T>(name)` of a record.
    fn decode_field(&mut self, b: &mut MirBuilder, ty: &Ty, required: bool, span: Span) {
        let [record, name] = [1, 2].map(|arg| Operand::copy_local(LocalId::new(arg)));
        let decoder_ty = Ty::well_known_opaque(WellKnown::Decoder, vec![]);
        let child = b.runtime_value(
            RT_CODEC_REC_FIELD_DECODER,
            vec![record, name.clone()],
            self.lower_ty(&decoder_ty),
            span,
        );
        let absent = b.test(
            BinaryOp::Eq,
            Operand::copy_local(child),
            Operand::NULL,
            span,
        );
        let (absent, present) = b.fork(absent, span);
        if required {
            b.switch_to_block(absent);
            self.codec_error(b, WellKnown::DecodeError, "missingKey", name, span);
            b.switch_to_block(present);
            let result = self.ensure_result_enum(ty, &error_ty(WellKnown::DecodeError));
            let value = self.decode_child(b, child, ty, result, span);
            b.return_variant(result, RES_OK_TAG, vec![value], span);
            return;
        }
        let field_ty = Ty::well_known_enum(WellKnown::Field, vec![ty.clone()]);
        let field = self.ensure_enum(WellKnown::Field.def_id(), std::slice::from_ref(ty));
        let result = self.ensure_result_enum(&field_ty, &error_ty(WellKnown::DecodeError));
        let ok = (result, RES_OK_TAG);
        let (Some(missing_tag), Some(present_tag)) = (
            self.required_tag(field, "missing", span),
            self.required_tag(field, "present", span),
        ) else {
            return;
        };
        b.switch_to_block(absent);
        b.return_nested(ok, (field, missing_tag), Vec::new(), span);
        b.switch_to_block(present);
        let value = self.decode_child(b, child, ty, result, span);
        b.return_nested(ok, (field, present_tag), vec![value], span);
    }
}
