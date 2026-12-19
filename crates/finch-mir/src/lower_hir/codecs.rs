//! JSON entry points. A user codec can return an error or be cancelled.
//! Its borrowed runtime handle belongs to the root operation in either case.

use finch_diagnostics::Span;
use finch_sema::{HirExpr, Ty, WellKnown};

use crate::ir::{
    AggregateKind, BlockId, EnumId, LocalId, MirType, Operand, Place, Rvalue, TerminatorKind,
};

use super::fn_lower::{CleanupFrame, FnLowerer};
use super::types::{RES_ERR_TAG, RES_OK_TAG};

/// All paths assign the same result slot and continue at the same block.
#[derive(Clone, Copy)]
struct JsonResult {
    slot: LocalId,
    ty: EnumId,
    join: BlockId,
}

const FREE_ENCODER: &str = "rt_codec_enc_free";
const FREE_DECODER: &str = "rt_codec_dec_free";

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
            "rt_codec_json_quote",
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
        let ([input], [value_ty]) = (args, type_args) else {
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
            "rt_codec_enc_new",
            vec![Operand::const_bool(false)],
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
        self.emit_direct_call(
            encode,
            vec![value, Operand::copy_local(handle)],
            Some(Place::local(step)),
            span,
        );
        self.cleanup_stack.pop();

        let (ok, failed) = self.branch_on_result(step, span);
        self.b.switch_to_block(failed);
        self.free_codec_handle(FREE_ENCODER, handle, span);
        self.map_codec_error(out, step, WellKnown::EncodeError, span);

        // Finishing consumes the handle even for an empty string.
        self.b.switch_to_block(ok);
        let encoded = self
            .b
            .new_temp(MirType::String, Some("enc_str".into()), span);
        self.emit_runtime_call(
            "rt_codec_enc_finish",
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
        let ([input, policy @ ..], [target]) = (args, type_args) else {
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
        // Evaluate both arguments, in order, before parsing or acquiring a
        // decoder handle. A policy expression may itself return or suspend.
        let (text, ignore_unknown) = if let [option] = policy {
            let saved = self.b.new_temp(MirType::String, None, span);
            self.b.assign(saved, Rvalue::Use(text), span);
            let flag = self.lower_expr(option);
            if !self.is_live() {
                return Operand::const_void();
            }
            let saved_flag = self.b.new_temp(MirType::Bool, None, span);
            self.b.assign(saved_flag, Rvalue::Use(flag), span);
            (
                Operand::move_local(saved),
                Some(Operand::move_local(saved_flag)),
            )
        } else {
            (text, None)
        };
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
            "rt_codec_parse_json",
            vec![text],
            Some(Place::local(parsed)),
            span,
        );
        self.check_json_step(out, parsed, span);

        let handle_ty = self.ctx.lower_ty(&reader);
        let handle = self.b.new_temp(handle_ty, Some("root_dec".into()), span);
        self.b
            .assign(handle, Rvalue::Use(payload(parsed, RES_OK_TAG)), span);

        let error = Ty::well_known_enum(WellKnown::DecodeError, vec![]);
        let result = self.ctx.ensure_result_enum(target, &error);
        let decoded = self.b.new_temp(MirType::Enum(result), None, span);
        self.cleanup_stack.push(CleanupFrame::RuntimeCall {
            symbol: FREE_DECODER,
            argument: handle,
        });
        self.emit_direct_call(
            decode,
            vec![Operand::copy_local(handle)],
            Some(Place::local(decoded)),
            span,
        );
        self.cleanup_stack.pop();

        let (ok, failed) = self.branch_on_result(decoded, span);
        self.b.switch_to_block(failed);
        self.free_codec_handle(FREE_DECODER, handle, span);
        self.map_codec_error(out, decoded, WellKnown::DecodeError, span);

        // Parsing already checked syntax and duplicates. Only after a
        // successful Decode can a caller skip the unused-field check.
        self.b.switch_to_block(ok);
        if let Some(ignore) = ignore_unknown {
            let accept = self.b.new_block();
            let strict = self.b.new_block();
            self.b.switch_int(ignore, vec![(1, accept)], strict, span);
            self.b.switch_to_block(accept);
            self.free_codec_handle(FREE_DECODER, handle, span);
            self.finish_json(out, RES_OK_TAG, payload(decoded, RES_OK_TAG), span);
            self.b.switch_to_block(strict);
        }
        let check_ty = self.ctx.ensure_result_enum(&Ty::Void, &err);
        let checked = self.b.new_temp(MirType::Enum(check_ty), None, span);
        self.emit_runtime_call(
            "rt_codec_dec_check_unknown",
            vec![Operand::copy_local(handle)],
            Some(Place::local(checked)),
            span,
        );
        self.free_codec_handle(FREE_DECODER, handle, span);
        self.check_json_step(out, checked, span);
        self.finish_json(out, RES_OK_TAG, payload(decoded, RES_OK_TAG), span);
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
        self.b.assign(
            out.slot,
            Rvalue::Aggregate {
                kind: AggregateKind::Enum {
                    enum_id: out.ty,
                    tag,
                },
                operands: vec![value],
            },
            span,
        );
        self.b.goto(out.join, span);
    }

    /// Parsing and the final unknown-key check already return JsonError.
    fn check_json_step(&mut self, out: JsonResult, result: LocalId, span: Span) {
        let (ok, err) = self.branch_on_result(result, span);
        self.b.switch_to_block(err);
        self.finish_json(out, RES_ERR_TAG, payload(result, RES_ERR_TAG), span);
        self.b.switch_to_block(ok);
    }

    /// Map by declared variant and payload type. A changed tag order is
    /// harmless. A new error without a matching representation is diagnosed.
    fn map_codec_error(&mut self, out: JsonResult, result: LocalId, source: WellKnown, span: Span) {
        let src_id = self.ctx.ensure_enum(source.def_id(), &[]);
        let dst_id = self.ctx.ensure_enum(WellKnown::JsonError.def_id(), &[]);
        let Some(cases) = self.codec_error_cases(src_id, dst_id) else {
            self.emit_internal_error("incompatible JSON error variants", span);
            self.b.terminate(TerminatorKind::Unreachable, span);
            return;
        };
        let error = self.b.new_temp(MirType::Enum(src_id), None, span);
        self.b
            .assign(error, Rvalue::Use(payload(result, RES_ERR_TAG)), span);
        let discr = self.b.new_temp(MirType::i64(), None, span);
        self.b
            .assign(discr, Rvalue::Discriminant(Place::local(error)), span);
        let mapped = self.b.new_temp(MirType::Enum(dst_id), None, span);
        let invalid = self.b.new_block();
        let done = self.b.new_block();
        let mut targets = Vec::with_capacity(cases.len());
        let dispatch = self.b.current_block();
        for (src_tag, tag, arity) in cases {
            let branch = self.b.new_block();
            targets.push((i128::from(src_tag), branch));
            self.b.switch_to_block(branch);
            let operands = (0..arity)
                .map(|i| Operand::Copy(Place::local(error).variant_payload(src_tag, i)))
                .collect();
            self.b.assign(
                mapped,
                Rvalue::Aggregate {
                    kind: AggregateKind::Enum {
                        enum_id: dst_id,
                        tag,
                    },
                    operands,
                },
                span,
            );
            self.b.goto(done, span);
        }
        self.b.switch_to_block(dispatch);
        self.b
            .switch_int(Operand::move_local(discr), targets, invalid, span);
        self.b.switch_to_block(invalid);
        self.b.terminate(TerminatorKind::Unreachable, span);
        self.b.switch_to_block(done);
        self.finish_json(out, RES_ERR_TAG, Operand::move_local(mapped), span);
    }

    fn codec_error_cases(&self, src: EnumId, dst: EnumId) -> Option<Vec<(u32, u32, usize)>> {
        let src = self.ctx.module.enum_def(src)?;
        let dst = self.ctx.module.enum_def(dst)?;
        src.variants
            .iter()
            .map(|case| {
                let name = match case.name.as_str() {
                    "failed" | "unsupportedName" => "invalidValue",
                    other => other,
                };
                let target = dst
                    .variants
                    .iter()
                    .find(|v| v.name == name && v.fields == case.fields)?;
                Some((case.tag, target.tag, case.fields.len()))
            })
            .collect()
    }
}

fn payload(result: LocalId, tag: u32) -> Operand {
    Operand::Copy(Place::local(result).variant_payload(tag, 0))
}
