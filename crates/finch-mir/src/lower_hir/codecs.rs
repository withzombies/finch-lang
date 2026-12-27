//! JSON entry points. A user codec can return an error or be cancelled.
//! Its borrowed runtime handle belongs to the root operation in either case.

use finch_abi::prelude_cases::{DecodeErrorCase, EncodeErrorCase, JsonErrorCase, PreludeCase};
use finch_abi::{CODEC_MAX_DEPTH, symbols};
use finch_diagnostics::Span;
use finch_sema::{HirExpr, HirExprKind, Ty, WellKnown};

use crate::ir::{BlockId, EnumId, LocalId, MirType, Operand, Place, Rvalue};

use super::fn_lower::{CleanupFrame, FnLowerer};
use super::types::{RES_ERR_TAG, RES_OK_TAG, well_known};

/// All paths assign the same result slot and continue at the same block.
#[derive(Clone, Copy)]
struct JsonResult {
    slot: LocalId,
    ty: EnumId,
    join: BlockId,
}

const FREE_ENCODER: &str = symbols::RT_CODEC_ENC_FREE;
const FREE_DECODER: &str = symbols::RT_CODEC_DEC_FREE;

impl FnLowerer<'_, '_> {
    pub fn lower_json_quote(&mut self, args: &[HirExpr], span: Span) -> Operand {
        let [value] = args else {
            return self.internal_error_operand(
                "expected one argument to json.quote",
                &Ty::String,
                span,
            );
        };
        let text = self.lower_expr(value);
        if !self.is_live() {
            return Operand::const_void();
        }
        let out = self
            .b
            .new_temp(MirType::String, Some("jq_out".into()), span);
        self.emit_runtime_call(
            symbols::RT_CODEC_JSON_QUOTE,
            vec![text],
            Some(Place::local(out)),
            span,
        );
        Operand::move_local(out)
    }

    pub fn lower_json_encode(
        &mut self,
        args: &[HirExpr],
        type_args: &[Ty],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let ([input, max_depth], [value_ty]) = (args, type_args) else {
            return self.internal_error_operand(
                "expected a checked json.encode<T> call",
                ret_ty,
                span,
            );
        };
        let value = self.lower_expr(input);
        if !self.is_live() {
            return Operand::const_void();
        }
        // An ordinary call names no depth, and its value needs no extra slot.
        let value = if matches!(max_depth.kind, HirExprKind::IntLit { .. }) {
            value
        } else {
            let ty = self.ctx.lower_ty(value_ty);
            Operand::move_local(self.b.save(value, ty, span))
        };
        let max_depth = self.lower_expr(max_depth);
        if !self.is_live() {
            return Operand::const_void();
        }
        let writer_ty = Ty::well_known_opaque(WellKnown::Encoder, vec![]);
        let Some(encode) = self.ctx.resolve_trait_method_func(
            WellKnown::Encode.def_id(),
            WellKnown::EncodeMethod.def_id(),
            value_ty,
            std::slice::from_ref(&writer_ty),
        ) else {
            return self.internal_error_operand(
                "missing Encode witness for json.encode",
                ret_ty,
                span,
            );
        };
        let out = self.json_result(&Ty::String, ret_ty, span);
        let handle_ty = self.ctx.lower_ty(&writer_ty);
        let handle = self.b.new_temp(handle_ty, Some("codec_enc".into()), span);
        self.emit_runtime_call(
            symbols::RT_CODEC_ENC_NEW,
            vec![Operand::const_bool(false), max_depth],
            Some(Place::local(handle)),
            span,
        );

        let error = Ty::well_known_enum(WellKnown::EncodeError, vec![]);
        let result = self.ctx.ensure_result_enum(&Ty::Void, &error);
        let step = self.b.new_temp(MirType::Enum(result), None, span);
        self.cleanup_stack.push(CleanupFrame::RuntimeCall {
            symbol: FREE_ENCODER,
            argument: handle,
        });
        self.call_direct(
            encode,
            vec![value, Operand::copy_local(handle)],
            Some(step),
            span,
        );
        self.cleanup_stack.pop();

        let (ok, failed) = self.branch_on_result(step, span);
        self.b.switch_to_block(failed);
        self.free_codec_handle(FREE_ENCODER, handle, span);
        let error = self.map_codec_error(step, EncodeErrorCase::ALL, None, span);
        self.finish_json(out, RES_ERR_TAG, error, span);

        // Finishing consumes the handle even for an empty string.
        self.b.switch_to_block(ok);
        let encoded = self
            .b
            .new_temp(MirType::String, Some("enc_str".into()), span);
        self.emit_runtime_call(
            symbols::RT_CODEC_ENC_FINISH,
            vec![Operand::copy_local(handle)],
            Some(Place::local(encoded)),
            span,
        );
        self.finish_json(out, RES_OK_TAG, Operand::move_local(encoded), span);
        self.b.switch_to_block(out.join);
        Operand::move_local(out.slot)
    }

    /// The checker supplies T for json.decode. json.decodeInt supplies Int.
    pub fn lower_json_decode(
        &mut self,
        args: &[HirExpr],
        type_args: &[Ty],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let ([input, options @ ..], [target]) = (args, type_args) else {
            return self.internal_error_operand(
                "expected a checked json.decode<T> call",
                ret_ty,
                span,
            );
        };
        let text = self.lower_expr(input);
        if !self.is_live() {
            return Operand::const_void();
        }
        // Evaluate all arguments, in order, before parsing or acquiring a
        // decoder handle. An option may itself return or suspend.
        let text = self.b.save(text, MirType::String, span);
        let mut ignore_unknown = Operand::const_bool(false);
        let mut max_depth = Operand::const_i64(CODEC_MAX_DEPTH);
        if let [ignore, depth] = options {
            for (option, ty, value) in [
                (ignore, MirType::Bool, &mut ignore_unknown),
                (depth, MirType::i64(), &mut max_depth),
            ] {
                let given = self.lower_expr(option);
                if !self.is_live() {
                    return Operand::const_void();
                }
                *value = Operand::move_local(self.b.save(given, ty, span));
            }
        }
        let reader = Ty::well_known_opaque(WellKnown::Decoder, vec![]);
        let Some(decode) = self.ctx.resolve_trait_method_func(
            WellKnown::Decode.def_id(),
            WellKnown::DecodeMethod.def_id(),
            target,
            std::slice::from_ref(&reader),
        ) else {
            return self.internal_error_operand(
                "missing Decode witness for json.decode",
                ret_ty,
                span,
            );
        };
        let out = self.json_result(target, ret_ty, span);
        let err = Ty::well_known_enum(WellKnown::JsonError, vec![]);
        let parsed_ty = self.ctx.ensure_result_enum(&reader, &err);
        let parsed = self
            .b
            .new_temp(MirType::Enum(parsed_ty), Some("parse_res".into()), span);
        self.emit_runtime_call(
            symbols::RT_CODEC_PARSE_JSON,
            vec![Operand::copy_local(text), max_depth],
            Some(Place::local(parsed)),
            span,
        );
        let (ready, failed) = self.branch_on_result(parsed, span);
        self.b.switch_to_block(failed);
        let duplicate = (symbols::RT_CODEC_JSON_DUPLICATE_PATH, text);
        self.finish_with_path(out, parsed, JsonErrorCase::DuplicateKey, duplicate, span);
        self.b.switch_to_block(ready);

        let handle_ty = self.ctx.lower_ty(&reader);
        let handle = self.b.save_as(
            "root_dec",
            Operand::payload(parsed, RES_OK_TAG),
            handle_ty,
            span,
        );

        let error = Ty::well_known_enum(WellKnown::DecodeError, vec![]);
        let result = self.ctx.ensure_result_enum(target, &error);
        let decoded = self.b.new_temp(MirType::Enum(result), None, span);
        self.cleanup_stack.push(CleanupFrame::RuntimeCall {
            symbol: FREE_DECODER,
            argument: handle,
        });
        self.call_direct(
            decode,
            vec![Operand::copy_local(handle)],
            Some(decoded),
            span,
        );
        self.cleanup_stack.pop();

        let (ok, failed) = self.branch_on_result(decoded, span);
        self.b.switch_to_block(failed);
        let error = self.map_codec_error(decoded, DecodeErrorCase::ALL, Some(handle), span);
        self.free_codec_handle(FREE_DECODER, handle, span);
        self.finish_json(out, RES_ERR_TAG, error, span);

        // Parsing already checked syntax and duplicates. Only after a
        // successful Decode can a caller skip the unused-field check.
        self.b.switch_to_block(ok);
        let accept = self.b.new_block();
        let strict = self.b.new_block();
        self.b.branch(ignore_unknown, accept, strict, span);
        self.b.switch_to_block(accept);
        self.free_codec_handle(FREE_DECODER, handle, span);
        self.finish_json(out, RES_OK_TAG, Operand::payload(decoded, RES_OK_TAG), span);
        self.b.switch_to_block(strict);
        let check_ty = self.ctx.ensure_result_enum(&Ty::Void, &err);
        let checked = self.b.runtime_value(
            symbols::RT_CODEC_DEC_CHECK_UNKNOWN,
            vec![Operand::copy_local(handle)],
            MirType::Enum(check_ty),
            span,
        );
        let (known, failed) = self.branch_on_result(checked, span);
        self.b.switch_to_block(failed);
        let error = self.b.new_temp(MirType::Enum(out.ty), None, span);
        let step = JsonResult {
            slot: error,
            ty: out.ty,
            join: self.b.new_block(),
        };
        let unknown = (symbols::RT_CODEC_DEC_UNKNOWN_PATH, handle);
        self.finish_with_path(step, checked, JsonErrorCase::UnknownKey, unknown, span);
        self.b.switch_to_block(step.join);
        self.free_codec_handle(FREE_DECODER, handle, span);
        self.b.set(out.slot, Operand::move_local(error), span);
        self.b.goto(out.join, span);
        self.b.switch_to_block(known);
        self.free_codec_handle(FREE_DECODER, handle, span);
        self.finish_json(out, RES_OK_TAG, Operand::payload(decoded, RES_OK_TAG), span);
        self.b.switch_to_block(out.join);
        Operand::move_local(out.slot)
    }

    fn free_codec_handle(&mut self, symbol: &str, handle: LocalId, span: Span) {
        self.emit_runtime_call(symbol, vec![Operand::copy_local(handle)], None, span);
    }

    fn json_result(&mut self, ok: &Ty, ret: &Ty, span: Span) -> JsonResult {
        let err = Ty::well_known_enum(WellKnown::JsonError, vec![]);
        if self.resolve_ty(ret) != Ty::result(ok.clone(), err.clone()) {
            self.emit_internal_error("inconsistent type arguments for JSON result", span);
        }
        let ty = self.ctx.ensure_result_enum(ok, &err);
        let slot = self
            .b
            .new_temp(MirType::Enum(ty), Some("json_res".into()), span);
        JsonResult {
            slot,
            ty,
            join: self.b.new_block(),
        }
    }

    fn finish_json(&mut self, out: JsonResult, tag: u32, value: Operand, span: Span) {
        self.b.set_variant(out.slot, out.ty, tag, vec![value], span);
        self.b.goto(out.join, span);
    }

    /// Parsing and the final unknown-key check already return JsonError. The
    /// runtime knows the path of an error in one case, and only looks for it
    /// now. Other errors stay as they are.
    fn finish_with_path(
        &mut self,
        out: JsonResult,
        result: LocalId,
        case: JsonErrorCase,
        (path, source): (&str, LocalId),
        span: Span,
    ) {
        let (id, tag) = self.ctx.prelude_case(case);
        let error = Operand::payload(result, RES_ERR_TAG);
        let error = self.b.save(error, MirType::Enum(id), span);
        let (found, other) = self.b.branch_on_tag(error, tag, span);
        self.b.switch_to_block(found);
        let source = vec![Operand::copy_local(source)];
        let path = self.b.runtime_value(path, source, MirType::String, span);
        let operands = vec![Operand::payload(error, tag), Operand::move_local(path)];
        let placed = Rvalue::variant(id, tag, operands);
        let placed = self.b.compute(MirType::Enum(id), placed, span);
        self.finish_json(out, RES_ERR_TAG, Operand::move_local(placed), span);
        self.b.switch_to_block(other);
        self.finish_json(out, RES_ERR_TAG, Operand::move_local(error), span);
    }

    /// Map by case and payload type. A new error without a matching
    /// representation is diagnosed. With a decoder, turn the place of the
    /// error into a path.
    fn map_codec_error<C: JsonCase>(
        &mut self,
        result: LocalId,
        source: &[C],
        decoder: Option<LocalId>,
        span: Span,
    ) -> Operand {
        let src_id = self.ctx.ensure_enum(well_known(C::OWNER).def_id(), &[]);
        let dst_id = self.ctx.ensure_enum(WellKnown::JsonError.def_id(), &[]);
        let Some(cases) = self.codec_error_cases(source, src_id, dst_id) else {
            self.emit_internal_error("incompatible JSON error variants", span);
            return Operand::const_void();
        };
        let error = self.b.save(
            Operand::payload(result, RES_ERR_TAG),
            MirType::Enum(src_id),
            span,
        );
        let discr = Operand::move_local(self.b.tag(error, span));
        let mapped = self.b.new_temp(MirType::Enum(dst_id), None, span);
        let tags = cases.iter().map(|(src_tag, ..)| *src_tag);
        let blocks = self.b.switch_cases(discr, tags, span);
        let done = self.b.new_block();
        for (branch, (src_tag, tag, arity)) in blocks.into_iter().zip(cases) {
            self.b.switch_to_block(branch);
            let field = |i| Operand::Copy(Place::local(error).variant_payload(src_tag, i));
            let mut operands: Vec<_> = (0..arity).map(field).collect();
            if let Some(decoder) = decoder {
                let args = vec![Operand::copy_local(decoder), field(arity)];
                let symbol = symbols::RT_CODEC_DEC_PATH;
                let path = self.b.runtime_value(symbol, args, MirType::String, span);
                operands.push(Operand::move_local(path));
            }
            self.b.set_variant(mapped, dst_id, tag, operands, span);
            self.b.goto(done, span);
        }
        self.b.switch_to_block(done);
        Operand::move_local(mapped)
    }

    /// Match the declared payloads, of which a case has at most one.
    fn codec_error_cases<C: JsonCase>(
        &self,
        source: &[C],
        src: EnumId,
        dst: EnumId,
    ) -> Option<Vec<(u32, u32, usize)>> {
        let src = self.ctx.module.enum_def(src)?;
        let dst = self.ctx.module.enum_def(dst)?;
        let mapped = source.iter().map(|case| {
            let from = src.variant_by_tag(case.tag())?;
            let to = dst.variant_by_tag(case.in_json().tag())?;
            let same = to.fields.first() == from.fields.first();
            same.then(|| (from.tag, to.tag, from.fields.len().min(1)))
        });
        mapped.collect()
    }
}

/// A case of a codec error that `json.encode` or `json.decode` reports as a
/// case of `JsonError`.
trait JsonCase: PreludeCase {
    fn in_json(self) -> JsonErrorCase;
}

impl JsonCase for EncodeErrorCase {
    fn in_json(self) -> JsonErrorCase {
        match self {
            // JSON has no case of its own for either.
            Self::Failed | Self::UnsupportedName => JsonErrorCase::InvalidValue,
            Self::AmbiguousNull => JsonErrorCase::AmbiguousNull,
        }
    }
}

impl JsonCase for DecodeErrorCase {
    fn in_json(self) -> JsonErrorCase {
        match self {
            Self::MissingKey => JsonErrorCase::MissingKey,
            Self::UnknownKey => JsonErrorCase::UnknownKey,
            Self::DuplicateKey => JsonErrorCase::DuplicateKey,
            Self::InvalidValue => JsonErrorCase::InvalidValue,
        }
    }
}
