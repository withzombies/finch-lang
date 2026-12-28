//! Codecs for arrays and dictionaries. An array is a list. A dictionary with
//! string keys is a record, so every format that has records can carry one.
//!
//! The type of the encoder or decoder selects the code. The runtime's own pair
//! gets direct calls into its document. Every other format gets the methods of
//! its traits.

use finch_abi::prelude_cases::DecodeErrorCase;
use finch_abi::symbols::*;
use finch_diagnostics::Span;
use finch_sema::{Ty, WellKnown};

use super::LowerCtx;
use super::types::{OPT_NONE_TAG, OPT_SOME_TAG, RES_OK_TAG};
use super::value_codecs::error_ty;
use crate::builder::MirBuilder;
use crate::ir::{BinaryOp, EnumId, LocalId, MirType, Operand};

/// What a dictionary calls its record. `OrderedDict` does the same, so each
/// can read what the other wrote.
const DICTIONARY: &str = "Dictionary";

impl LowerCtx<'_> {
    pub(super) fn encode_collection(
        &mut self,
        b: &mut MirBuilder,
        ty: &Ty,
        encoder_ty: &Ty,
        span: Span,
    ) {
        if encoder_ty.is_well_known(WellKnown::Encoder) {
            self.encode_elements(b, ty, encoder_ty, span);
        } else {
            self.encode_by_methods(b, ty, encoder_ty, span);
        }
    }

    pub(super) fn decode_collection(
        &mut self,
        b: &mut MirBuilder,
        ty: &Ty,
        decoder_ty: &Ty,
        result: EnumId,
        span: Span,
    ) {
        match ty {
            Ty::Array(element) | Ty::Dict(_, element)
                if decoder_ty.is_well_known(WellKnown::Decoder) =>
            {
                self.decode_elements(b, ty, element, decoder_ty, result, span);
            }
            Ty::Array(element) => self.decode_list(b, ty, element, decoder_ty, result, span),
            Ty::Dict(_, element) => {
                self.decode_dictionary(b, ty, element, decoder_ty, result, span);
            }
            _ => self.emit_internal_error("expected a collection to decode", span),
        }
    }

    /// The success of a method that returns a `Result` with `ok` in it. An
    /// error returns early.
    fn codec_step(
        &mut self,
        b: &mut MirBuilder,
        method: (WellKnown, WellKnown),
        (ty, type_args): (&Ty, &[Ty]),
        args: Vec<Operand>,
        ok: &Ty,
        result: EnumId,
    ) -> Operand {
        let span = b.func().span;
        let error = match method.0 {
            WellKnown::Encoder => WellKnown::EncodeError,
            _ => WellKnown::DecodeError,
        };
        let Some(callee) = self.witness(method, ty, type_args) else {
            self.emit_internal_error(format!("missing {:?} implementation", method.1), span);
            return Operand::const_void();
        };
        let part = self.ensure_result_enum(ok, &error_ty(error));
        let out = b.new_temp(MirType::Enum(part), None, span);
        b.call_finch(callee, args, Some(out.into()), None, span);
        self.ok_or_return(b, out, part, result, span)
    }

    fn encode_by_methods(&mut self, b: &mut MirBuilder, ty: &Ty, encoder_ty: &Ty, span: Span) {
        use WellKnown::{
            EncodeError, Encoder, EncoderBeginListMethod, EncoderBeginRecordMethod,
            EncoderEndListMethod, EncoderEndRecordMethod, EncoderFieldMethod, EncoderItemMethod,
        };
        let (Ty::Array(element) | Ty::Dict(_, element)) = ty else {
            self.emit_internal_error("expected elements to encode", span);
            return;
        };
        let encoder = Operand::copy_local(LocalId::new(2));
        let result = self.ensure_result_enum(&Ty::Void, &error_ty(EncodeError));
        let (items, values) = self.snapshot(b, LocalId::new(1).into(), ty, span);
        let count = b.array_length(items.clone(), span);
        let (begin, step, end) = if values.is_some() {
            (
                EncoderBeginRecordMethod,
                EncoderFieldMethod,
                EncoderEndRecordMethod,
            )
        } else {
            (
                EncoderBeginListMethod,
                EncoderItemMethod,
                EncoderEndListMethod,
            )
        };
        let opened = if values.is_some() {
            let name = Operand::const_str(DICTIONARY);
            Operand::move_local(b.save(name, MirType::String, span))
        } else {
            Operand::copy_local(count)
        };
        let args = vec![encoder.clone(), opened];
        self.codec_step(
            b,
            (Encoder, begin),
            (encoder_ty, &[]),
            args,
            &Ty::Void,
            result,
        );

        let scan = b.count(Operand::const_i64(0), count, span);
        let mut args = vec![encoder.clone()];
        let elements = if let Some(values) = values {
            let key = b.array_item(items, scan.index, MirType::String, span);
            args.push(Operand::move_local(key));
            values
        } else {
            items
        };
        let element_ty = self.lower_ty(element);
        let value = b.array_item(elements, scan.index, element_ty, span);
        args.push(Operand::move_local(value));
        let generic = (encoder_ty, std::slice::from_ref(&**element));
        self.codec_step(b, (Encoder, step), generic, args, &Ty::Void, result);
        b.advance(&scan, span);
        b.goto(scan.header, span);
        b.switch_to_block(scan.done);
        self.forward(b, (Encoder, end), encoder_ty, &[], vec![encoder], span);
    }

    /// The type that a decoder returns for a list or a record.
    fn opened(&self, decoder_ty: &Ty, assoc_name: &str) -> Ty {
        let opened = Ty::AssocProj {
            base: Box::new(decoder_ty.clone()),
            trait_def: WellKnown::Decoder.def_id(),
            assoc_name: assoc_name.to_owned(),
        };
        self.resolve_ty(&opened, &std::collections::HashMap::new(), None)
    }

    /// Take items until the list has no more. It says no count, so nothing is
    /// reserved for one that the input only claims.
    fn decode_list(
        &mut self,
        b: &mut MirBuilder,
        ty: &Ty,
        element: &Ty,
        decoder_ty: &Ty,
        result: EnumId,
        span: Span,
    ) {
        use WellKnown::{Decoder, DecoderListMethod, ListDecoder, ListDecoderNextMethod};
        let list_ty = self.opened(decoder_ty, "List");
        let args = vec![Operand::copy_local(LocalId::new(1))];
        let open = (Decoder, DecoderListMethod);
        let ok = &list_ty;
        let list = self.codec_step(b, open, (decoder_ty, &[]), args, ok, result);
        let lowered = self.lower_ty(&list_ty);
        let list = b.save(list, lowered, span);

        let out_ty = self.lower_ty(ty);
        let out = b.new_local(out_ty.clone(), true, None, span);
        b.set(out, Operand::empty(out_ty.clone()), span);
        let header = b.new_block();
        b.goto(header, span);
        b.switch_to_block(header);
        let optional = Ty::Optional(Box::new(element.clone()));
        let args = vec![Operand::copy_local(list)];
        let next = (ListDecoder, ListDecoderNextMethod);
        let ok = &optional;
        let generic = (&list_ty, std::slice::from_ref(element));
        let item = self.codec_step(b, next, generic, args, ok, result);
        let optional = self.lower_ty(&optional);
        let item = b.save(item, optional, span);
        let (done, present) = b.branch_on_tag(item, OPT_NONE_TAG, span);
        b.switch_to_block(present);
        let element = self.lower_ty(element);
        let value = b.save(Operand::payload(item, OPT_SOME_TAG), element, span);
        let args = vec![Operand::copy_local(out), Operand::move_local(value)];
        let longer = b.runtime_value(RT_ARRAY_PUSH, args, out_ty, span);
        b.set(out, Operand::move_local(longer), span);
        b.goto(header, span);
        b.switch_to_block(done);
        b.return_variant(result, RES_OK_TAG, vec![Operand::move_local(out)], span);
    }

    /// Read every key that the record lists. One that it lists twice is an
    /// error.
    fn decode_dictionary(
        &mut self,
        b: &mut MirBuilder,
        ty: &Ty,
        element: &Ty,
        decoder_ty: &Ty,
        result: EnumId,
        span: Span,
    ) {
        use WellKnown::{
            Decoder, DecoderRecordMethod, RecordDecoder, RecordDecoderKeysMethod,
            RecordDecoderRequiredMethod,
        };
        let record_ty = self.opened(decoder_ty, "Record");
        let name = b.save(Operand::const_str(DICTIONARY), MirType::String, span);
        let args = vec![
            Operand::copy_local(LocalId::new(1)),
            Operand::move_local(name),
        ];
        let open = (Decoder, DecoderRecordMethod);
        let ok = &record_ty;
        let record = self.codec_step(b, open, (decoder_ty, &[]), args, ok, result);
        let lowered = self.lower_ty(&record_ty);
        let record = b.save(record, lowered, span);

        let list_keys = (RecordDecoder, RecordDecoderKeysMethod);
        let Some(list_keys) = self.witness(list_keys, &record_ty, &[]) else {
            self.emit_internal_error("missing RecordDecoder.keys implementation", span);
            return;
        };
        let keys = b.new_temp(MirType::array(MirType::String), None, span);
        let args = vec![Operand::copy_local(record)];
        b.call_finch(list_keys, args, Some(keys.into()), None, span);

        let out_ty = self.lower_ty(ty);
        let out = b.new_local(out_ty.clone(), true, None, span);
        b.set(out, Operand::empty(out_ty.clone()), span);
        let count = b.array_length(keys, span);
        let scan = b.count(Operand::const_i64(0), count, span);
        let key = b.array_item(keys, scan.index, MirType::String, span);
        let args = vec![Operand::copy_local(out), Operand::copy_local(key)];
        let known = b.runtime_value(RT_DICT_CONTAINS_KEY, args, MirType::Bool, span);
        let (repeated, fresh) = b.fork(known, span);
        b.switch_to_block(repeated);
        let detail = Operand::copy_local(key);
        self.codec_error(b, DecodeErrorCase::DuplicateKey, detail, span);
        b.switch_to_block(fresh);
        let args = vec![Operand::copy_local(record), Operand::copy_local(key)];
        let read = (RecordDecoder, RecordDecoderRequiredMethod);
        let generic = (&record_ty, std::slice::from_ref(element));
        let value = self.codec_step(b, read, generic, args, element, result);
        let element = self.lower_ty(element);
        let value = b.save(value, element, span);
        let args = vec![
            Operand::copy_local(out),
            Operand::move_local(key),
            Operand::move_local(value),
        ];
        let next = b.runtime_value(RT_DICT_INSERT, args, out_ty, span);
        b.set(out, Operand::move_local(next), span);
        b.advance(&scan, span);
        b.goto(scan.header, span);
        b.switch_to_block(scan.done);
        b.return_variant(result, RES_OK_TAG, vec![Operand::move_local(out)], span);
    }

    /// A list of the items, in no fixed order.
    pub(super) fn encode_set(
        &mut self,
        b: &mut MirBuilder,
        ty: &Ty,
        item: &Ty,
        encoder_ty: &Ty,
        span: Span,
    ) {
        let (items, _) = self.snapshot(b, LocalId::new(1).into(), ty, span);
        let args = vec![Operand::Copy(items), Operand::copy_local(LocalId::new(2))];
        let list = Ty::array(item.clone());
        let encode = (WellKnown::Encode, WellKnown::EncodeMethod);
        self.forward(
            b,
            encode,
            &list,
            std::slice::from_ref(encoder_ty),
            args,
            span,
        );
    }

    /// Read a list. An item that stands there twice is an error, as in
    /// `OrderedSet`.
    pub(super) fn decode_set(
        &mut self,
        b: &mut MirBuilder,
        ty: &Ty,
        item: &Ty,
        decoder_ty: &Ty,
        result: EnumId,
        span: Span,
    ) {
        let list = Ty::array(item.clone());
        let decoder = Operand::copy_local(LocalId::new(1));
        let items = self.decode_part(b, decoder, &list, decoder_ty, result, span);
        let lowered = self.lower_ty(&list);
        let items = b.save(items, lowered, span);
        let count = b.array_length(items, span);
        let set_ty = self.lower_ty(ty);
        let room = vec![Operand::copy_local(count)];
        let out = b.new_local(set_ty.clone(), true, None, span);
        let empty = b.runtime_value(RT_SET_NEW, room, set_ty.clone(), span);
        b.set(out, Operand::move_local(empty), span);
        let scan = b.count(Operand::const_i64(0), count, span);
        let item = self.lower_ty(item);
        let item = b.array_item(items, scan.index, item, span);
        let args = vec![Operand::copy_local(out), Operand::move_local(item)];
        let next = b.runtime_value(RT_SET_INSERT, args, set_ty, span);
        b.set(out, Operand::move_local(next), span);
        b.advance(&scan, span);
        b.goto(scan.header, span);
        b.switch_to_block(scan.done);
        let args = vec![Operand::copy_local(out)];
        let distinct = b.runtime_value(RT_SET_LEN, args, MirType::i64(), span);
        let fewer = b.test(
            BinaryOp::Lt,
            Operand::move_local(distinct),
            Operand::copy_local(count),
            span,
        );
        let (repeated, whole) = b.fork(fewer, span);
        b.switch_to_block(repeated);
        let detail = Operand::const_str("a set with each item once");
        self.codec_error(b, DecodeErrorCase::InvalidValue, detail, span);
        b.switch_to_block(whole);
        b.return_variant(result, RES_OK_TAG, vec![Operand::move_local(out)], span);
    }

    // The runtime's own encoder and decoder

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
        args.push(Operand::move_local(value));
        let next = b.runtime_value(insert, args, out_ty, span);
        b.set(out, Operand::move_local(next), span);
        b.advance(&scan, span);
        b.goto(scan.header, span);
        b.switch_to_block(scan.done);
        b.return_variant(result, RES_OK_TAG, vec![Operand::move_local(out)], span);
    }
}
