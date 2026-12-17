//! Concrete MIR-lowered `Json` and `Tiny` codecs (`Json.encode`, `Json.decode`,
//! `Json.decodeInt`, `Json.quote`, `Tiny.encode`, `Tiny.decode`).
//!
//! Dispatches genuinely through `T`'s monomorphized `Encode.encode(to:)` and
//! `Decode.decode(from:)` against the runtime `Encoder` / `Decoder` / `RecordDecoder`
//! handles in `crates/finch-rt/src/codec.rs`, ensuring both synthesized and handwritten
//! conformances (e.g. secret redaction, `Port` validation, `ProfilePatch` `Field<String?>`,
//! `Tiny` identifier validation, nested-optional `.ambiguousNull`, duplicate/unknown/missing
//! key rejection, and trailing byte rejection) execute faithfully.

use finch_diagnostics::Span;
use finch_sema::{HirExpr, Ty, WellKnown};

use crate::ir::{AggregateKind, EnumId, LocalId, MirType, Operand, Place, Rvalue};

use super::fn_lower::FnLowerer;
use super::types::{RES_ERR_TAG, RES_OK_TAG};

impl<'a, 'pkg> FnLowerer<'a, 'pkg> {
    /// Lowers `Json.quote(str)` escaping quotes, backslashes, and control characters
    /// via `rt_codec_json_quote`.
    pub fn lower_json_quote(&mut self, args: &[HirExpr], span: Span) -> Operand {
        let s_op = self.lower_expr(&args[0]);
        if !self.is_live() {
            return Operand::const_void();
        }
        let out = self
            .b
            .new_temp(MirType::String, Some("jq_out".into()), span);
        self.emit_runtime_call(
            "rt_codec_json_quote",
            vec![s_op],
            Some(Place::local(out)),
            span,
        );
        Operand::move_local(out)
    }

    /// Lowers `Json.encode(value)` -> `Result<String, JsonError>` (or `Result<String, EncodeError>`).
    pub fn lower_json_encode(
        &mut self,
        args: &[HirExpr],
        type_args: &[Ty],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        self.lower_encode_with_format(args, type_args, ret_ty, false, span)
    }

    /// Lowers `Tiny.encode(val)` -> `Result<String, EncodeError>` (`Name{field=val;}` format).
    pub fn lower_tiny_encode(
        &mut self,
        args: &[HirExpr],
        type_args: &[Ty],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        self.lower_encode_with_format(args, type_args, ret_ty, true, span)
    }

    fn lower_encode_with_format(
        &mut self,
        args: &[HirExpr],
        type_args: &[Ty],
        ret_ty: &Ty,
        is_tiny: bool,
        span: Span,
    ) -> Operand {
        let val_op = self.lower_expr(&args[0]);
        if !self.is_live() {
            return Operand::const_void();
        }
        let val_ty = type_args
            .first()
            .map(|t| self.resolve_ty(t))
            .unwrap_or_else(|| self.resolve_ty(&args[0].ty));

        let ret_resolved = self.resolve_ty(ret_ty);
        let ret_mty = self.ctx.lower_ty(&ret_resolved);
        let res_eid = match ret_mty {
            MirType::Enum(eid) => eid,
            _ => return Operand::const_void(),
        };
        let err_ty = match &ret_resolved {
            Ty::Result { err, .. } => (**err).clone(),
            _ => Ty::well_known_enum(
                if is_tiny {
                    WellKnown::EncodeError
                } else {
                    WellKnown::JsonError
                },
                vec![],
            ),
        };
        let err_mty = self.ctx.lower_ty(&err_ty);

        let rt_enc_ty = Ty::well_known_opaque(WellKnown::Encoder, vec![]);
        let rt_enc_mty = self.ctx.lower_ty(&rt_enc_ty);
        let enc_handle = self.b.new_temp(rt_enc_mty, Some("codec_enc".into()), span);
        self.emit_runtime_call(
            "rt_codec_enc_new",
            vec![Operand::const_bool(is_tiny)],
            Some(Place::local(enc_handle)),
            span,
        );

        let out = self
            .b
            .new_temp(MirType::Enum(res_eid), Some("enc_res".into()), span);

        if let Some(enc_fid) = self.ctx.resolve_trait_method_func(
            WellKnown::Encode.def_id(),
            WellKnown::EncodeMethod.def_id(),
            &val_ty,
            &[rt_enc_ty],
        ) {
            let enc_err_ty = Ty::well_known_enum(WellKnown::EncodeError, vec![]);
            let step_res_eid = self.ctx.ensure_result_enum(&Ty::Void, &enc_err_ty);
            let step_res = self.b.new_temp(MirType::Enum(step_res_eid), None, span);
            self.emit_direct_call(
                enc_fid,
                vec![val_op, Operand::copy_local(enc_handle)],
                Some(Place::local(step_res)),
                span,
            );

            let stag = self.b.new_temp(MirType::i64(), None, span);
            self.b
                .assign(stag, Rvalue::Discriminant(Place::local(step_res)), span);
            let bb_ok = self.b.new_block();
            let bb_err = self.b.new_block();
            let bb_join = self.b.new_block();
            self.b.switch_int(
                Operand::move_local(stag),
                vec![(i128::from(RES_OK_TAG), bb_ok)],
                bb_err,
                span,
            );

            self.b.switch_to_block(bb_ok);
            let encoded_str = self
                .b
                .new_temp(MirType::String, Some("enc_str".into()), span);
            self.emit_runtime_call(
                "rt_codec_enc_finish",
                vec![Operand::copy_local(enc_handle)],
                Some(Place::local(encoded_str)),
                span,
            );
            self.b.assign(
                out,
                Rvalue::Aggregate {
                    kind: AggregateKind::Enum {
                        enum_id: res_eid,
                        tag: RES_OK_TAG,
                    },
                    operands: vec![Operand::move_local(encoded_str)],
                },
                span,
            );
            self.b.goto(bb_join, span);

            self.b.switch_to_block(bb_err);
            self.emit_runtime_call(
                "rt_codec_enc_free",
                vec![Operand::copy_local(enc_handle)],
                None,
                span,
            );
            let enc_err_eid = self.ctx.ensure_enum(WellKnown::EncodeError.def_id(), &[]);
            let enc_err_val = self.b.new_temp(MirType::Enum(enc_err_eid), None, span);
            self.b.assign(
                enc_err_val,
                Rvalue::Use(Operand::Copy(
                    Place::local(step_res).variant_payload(RES_ERR_TAG, 0),
                )),
                span,
            );
            let mapped = self.map_encode_error(enc_err_val, enc_err_eid, &err_mty, span);
            self.b.assign(
                out,
                Rvalue::Aggregate {
                    kind: AggregateKind::Enum {
                        enum_id: res_eid,
                        tag: RES_ERR_TAG,
                    },
                    operands: vec![mapped],
                },
                span,
            );
            self.b.goto(bb_join, span);

            self.b.switch_to_block(bb_join);
            Operand::move_local(out)
        } else {
            self.emit_runtime_call(
                "rt_codec_enc_free",
                vec![Operand::copy_local(enc_handle)],
                None,
                span,
            );
            let err_val = self.build_codec_error(
                &err_mty,
                &["invalidValue", "failed"],
                "type does not conform to Encode",
                span,
            );
            self.b.assign(
                out,
                Rvalue::Aggregate {
                    kind: AggregateKind::Enum {
                        enum_id: res_eid,
                        tag: RES_ERR_TAG,
                    },
                    operands: vec![err_val],
                },
                span,
            );
            Operand::move_local(out)
        }
    }

    /// Lowers `Json.decode(from:)` -> `Result<T, JsonError>` (or `Result<T, DecodeError>`).
    pub fn lower_json_decode(
        &mut self,
        args: &[HirExpr],
        type_args: &[Ty],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        self.lower_decode_with_format(args, type_args, ret_ty, "rt_codec_parse_json", span)
    }

    /// Lowers `Json.decodeInt(str)` -> `Result<Int, JsonError>`.
    pub fn lower_json_decode_int(&mut self, args: &[HirExpr], ret_ty: &Ty, span: Span) -> Operand {
        self.lower_decode_with_format(args, &[Ty::int()], ret_ty, "rt_codec_parse_json", span)
    }

    /// Lowers `Tiny.decode(from:)` -> `Result<T, DecodeError>`.
    pub fn lower_tiny_decode(
        &mut self,
        args: &[HirExpr],
        type_args: &[Ty],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        self.lower_decode_with_format(args, type_args, ret_ty, "rt_codec_parse_tiny", span)
    }

    fn lower_decode_with_format(
        &mut self,
        args: &[HirExpr],
        type_args: &[Ty],
        ret_ty: &Ty,
        parse_sym: &str,
        span: Span,
    ) -> Operand {
        let input_op = self.lower_expr(&args[0]);
        if !self.is_live() {
            return Operand::const_void();
        }
        let ret_resolved = self.resolve_ty(ret_ty);
        let ret_mty = self.ctx.lower_ty(&ret_resolved);
        let res_eid = match ret_mty {
            MirType::Enum(eid) => eid,
            _ => return Operand::const_void(),
        };
        let (target_ty, err_ty) = match &ret_resolved {
            Ty::Result { ok, err } => ((**ok).clone(), (**err).clone()),
            _ => (
                type_args
                    .first()
                    .map(|t| self.resolve_ty(t))
                    .unwrap_or(Ty::Void),
                Ty::well_known_enum(WellKnown::JsonError, vec![]),
            ),
        };
        let err_mty = self.ctx.lower_ty(&err_ty);

        let rt_dec_ty = Ty::well_known_opaque(WellKnown::Decoder, vec![]);
        let parse_res_eid = self.ctx.ensure_result_enum(&rt_dec_ty, &err_ty);
        let parse_res =
            self.b
                .new_temp(MirType::Enum(parse_res_eid), Some("parse_res".into()), span);
        self.emit_runtime_call(
            parse_sym,
            vec![input_op],
            Some(Place::local(parse_res)),
            span,
        );

        let out = self
            .b
            .new_temp(MirType::Enum(res_eid), Some("dec_res".into()), span);

        let ptag = self.b.new_temp(MirType::i64(), None, span);
        self.b
            .assign(ptag, Rvalue::Discriminant(Place::local(parse_res)), span);
        let bb_parse_ok = self.b.new_block();
        let bb_parse_err = self.b.new_block();
        let bb_join = self.b.new_block();
        self.b.switch_int(
            Operand::move_local(ptag),
            vec![(i128::from(RES_OK_TAG), bb_parse_ok)],
            bb_parse_err,
            span,
        );

        // Parse error -> propagate error directly.
        self.b.switch_to_block(bb_parse_err);
        self.b.assign(
            out,
            Rvalue::Aggregate {
                kind: AggregateKind::Enum {
                    enum_id: res_eid,
                    tag: RES_ERR_TAG,
                },
                operands: vec![Operand::Copy(
                    Place::local(parse_res).variant_payload(RES_ERR_TAG, 0),
                )],
            },
            span,
        );
        self.b.goto(bb_join, span);

        // Parse succeeded -> invoke `T.decode<RtDecoder>(from: root_dec)`.
        self.b.switch_to_block(bb_parse_ok);
        let rt_dec_mty = self.ctx.lower_ty(&rt_dec_ty);
        let root_dec = self.b.new_temp(rt_dec_mty, Some("root_dec".into()), span);
        self.b.assign(
            root_dec,
            Rvalue::Use(Operand::Copy(
                Place::local(parse_res).variant_payload(RES_OK_TAG, 0),
            )),
            span,
        );

        if let Some(dec_fid) = self.ctx.resolve_trait_method_func(
            WellKnown::Decode.def_id(),
            WellKnown::DecodeMethod.def_id(),
            &target_ty,
            &[rt_dec_ty],
        ) {
            let dec_err_ty = Ty::well_known_enum(WellKnown::DecodeError, vec![]);
            let dec_res_eid = self.ctx.ensure_result_enum(&target_ty, &dec_err_ty);
            let dec_res = self.b.new_temp(MirType::Enum(dec_res_eid), None, span);
            self.emit_direct_call(
                dec_fid,
                vec![Operand::copy_local(root_dec)],
                Some(Place::local(dec_res)),
                span,
            );

            let dtag = self.b.new_temp(MirType::i64(), None, span);
            self.b
                .assign(dtag, Rvalue::Discriminant(Place::local(dec_res)), span);
            let bb_dec_ok = self.b.new_block();
            let bb_dec_err = self.b.new_block();
            self.b.switch_int(
                Operand::move_local(dtag),
                vec![(i128::from(RES_OK_TAG), bb_dec_ok)],
                bb_dec_err,
                span,
            );

            // Decode ok -> check for any unvisited unknown keys across opened records!
            self.b.switch_to_block(bb_dec_ok);
            let unk_res_eid = self.ctx.ensure_result_enum(&Ty::Void, &err_ty);
            let unk_res = self.b.new_temp(MirType::Enum(unk_res_eid), None, span);
            self.emit_runtime_call(
                "rt_codec_dec_check_unknown",
                vec![Operand::copy_local(root_dec)],
                Some(Place::local(unk_res)),
                span,
            );
            self.emit_runtime_call(
                "rt_codec_dec_free",
                vec![Operand::copy_local(root_dec)],
                None,
                span,
            );

            let utag = self.b.new_temp(MirType::i64(), None, span);
            self.b
                .assign(utag, Rvalue::Discriminant(Place::local(unk_res)), span);
            let bb_unk_ok = self.b.new_block();
            let bb_unk_err = self.b.new_block();
            self.b.switch_int(
                Operand::move_local(utag),
                vec![(i128::from(RES_OK_TAG), bb_unk_ok)],
                bb_unk_err,
                span,
            );

            self.b.switch_to_block(bb_unk_ok);
            self.b.assign(
                out,
                Rvalue::Aggregate {
                    kind: AggregateKind::Enum {
                        enum_id: res_eid,
                        tag: RES_OK_TAG,
                    },
                    operands: vec![Operand::Copy(
                        Place::local(dec_res).variant_payload(RES_OK_TAG, 0),
                    )],
                },
                span,
            );
            self.b.goto(bb_join, span);

            self.b.switch_to_block(bb_unk_err);
            self.b.assign(
                out,
                Rvalue::Aggregate {
                    kind: AggregateKind::Enum {
                        enum_id: res_eid,
                        tag: RES_ERR_TAG,
                    },
                    operands: vec![Operand::Copy(
                        Place::local(unk_res).variant_payload(RES_ERR_TAG, 0),
                    )],
                },
                span,
            );
            self.b.goto(bb_join, span);

            // Decode failed -> free root decoder & map DecodeError -> target error enum.
            self.b.switch_to_block(bb_dec_err);
            self.emit_runtime_call(
                "rt_codec_dec_free",
                vec![Operand::copy_local(root_dec)],
                None,
                span,
            );
            let dec_err_eid = self.ctx.ensure_enum(WellKnown::DecodeError.def_id(), &[]);
            let dec_err_val = self.b.new_temp(MirType::Enum(dec_err_eid), None, span);
            self.b.assign(
                dec_err_val,
                Rvalue::Use(Operand::Copy(
                    Place::local(dec_res).variant_payload(RES_ERR_TAG, 0),
                )),
                span,
            );
            let mapped = self.map_decode_error(dec_err_val, dec_err_eid, &err_mty, span);
            self.b.assign(
                out,
                Rvalue::Aggregate {
                    kind: AggregateKind::Enum {
                        enum_id: res_eid,
                        tag: RES_ERR_TAG,
                    },
                    operands: vec![mapped],
                },
                span,
            );
            self.b.goto(bb_join, span);
        } else {
            self.emit_runtime_call(
                "rt_codec_dec_free",
                vec![Operand::copy_local(root_dec)],
                None,
                span,
            );
            let err_val = self.build_codec_error(
                &err_mty,
                &["invalidValue", "invalidSyntax"],
                "type does not conform to Decode",
                span,
            );
            self.b.assign(
                out,
                Rvalue::Aggregate {
                    kind: AggregateKind::Enum {
                        enum_id: res_eid,
                        tag: RES_ERR_TAG,
                    },
                    operands: vec![err_val],
                },
                span,
            );
            self.b.goto(bb_join, span);
        }

        self.b.switch_to_block(bb_join);
        Operand::move_local(out)
    }

    /// Maps `EncodeError` (`0=failed(String), 1=ambiguousNull, 2=unsupportedName(String)`)
    /// into `dst_err_mty` (`EncodeError` identity or `JsonError`).
    fn map_encode_error(
        &mut self,
        src_err: LocalId,
        src_eid: EnumId,
        dst_err_mty: &MirType,
        span: Span,
    ) -> Operand {
        let MirType::Enum(dst_eid) = *dst_err_mty else {
            return self.ctx.default_const_operand(dst_err_mty);
        };
        if dst_eid == src_eid {
            return Operand::move_local(src_err);
        }
        let ambig_dst = self
            .ctx
            .find_enum_tag(dst_eid, &["ambiguousNull", "invalidValue"], 5);
        let inv_dst = self
            .ctx
            .find_enum_tag(dst_eid, &["invalidValue", "failed"], 4);

        let mapped = self.b.new_temp(MirType::Enum(dst_eid), None, span);
        let tag = self.b.new_temp(MirType::i64(), None, span);
        self.b
            .assign(tag, Rvalue::Discriminant(Place::local(src_err)), span);
        let bb_failed = self.b.new_block();
        let bb_ambig = self.b.new_block();
        let bb_unsup = self.b.new_block();
        let bb_done = self.b.new_block();
        self.b.switch_int(
            Operand::move_local(tag),
            vec![(0, bb_failed), (1, bb_ambig)],
            bb_unsup,
            span,
        );

        self.b.switch_to_block(bb_failed);
        self.b.assign(
            mapped,
            Rvalue::Aggregate {
                kind: AggregateKind::Enum {
                    enum_id: dst_eid,
                    tag: inv_dst,
                },
                operands: vec![Operand::Copy(Place::local(src_err).variant_payload(0, 0))],
            },
            span,
        );
        self.b.goto(bb_done, span);

        self.b.switch_to_block(bb_ambig);
        let ambig_needs_payload = self
            .ctx
            .module
            .enum_def(dst_eid)
            .and_then(|e| e.variant_by_tag(ambig_dst))
            .is_some_and(|v| !v.fields.is_empty());
        let mut ambig_ops = Vec::new();
        if ambig_needs_payload {
            let m = self.b.new_temp(MirType::String, None, span);
            self.b
                .assign(m, Rvalue::Use(Operand::const_str("ambiguous null")), span);
            ambig_ops.push(Operand::move_local(m));
        }
        self.b.assign(
            mapped,
            Rvalue::Aggregate {
                kind: AggregateKind::Enum {
                    enum_id: dst_eid,
                    tag: ambig_dst,
                },
                operands: ambig_ops,
            },
            span,
        );
        self.b.goto(bb_done, span);

        self.b.switch_to_block(bb_unsup);
        self.b.assign(
            mapped,
            Rvalue::Aggregate {
                kind: AggregateKind::Enum {
                    enum_id: dst_eid,
                    tag: inv_dst,
                },
                operands: vec![Operand::Copy(Place::local(src_err).variant_payload(2, 0))],
            },
            span,
        );
        self.b.goto(bb_done, span);

        self.b.switch_to_block(bb_done);
        Operand::move_local(mapped)
    }

    /// Maps `DecodeError` (`0=missingKey, 1=unknownKey, 2=duplicateKey, 3=invalidValue`)
    /// into `dst_err_mty` (`DecodeError` identity or `JsonError`).
    fn map_decode_error(
        &mut self,
        src_err: LocalId,
        src_eid: EnumId,
        dst_err_mty: &MirType,
        span: Span,
    ) -> Operand {
        let MirType::Enum(dst_eid) = *dst_err_mty else {
            return self.ctx.default_const_operand(dst_err_mty);
        };
        if dst_eid == src_eid {
            return Operand::move_local(src_err);
        }
        let miss_dst = self.ctx.find_enum_tag(dst_eid, &["missingKey"], 1);
        let unk_dst = self.ctx.find_enum_tag(dst_eid, &["unknownKey"], 2);
        let dup_dst = self.ctx.find_enum_tag(dst_eid, &["duplicateKey"], 3);
        let inv_dst = self.ctx.find_enum_tag(dst_eid, &["invalidValue"], 4);

        let mapped = self.b.new_temp(MirType::Enum(dst_eid), None, span);
        let tag = self.b.new_temp(MirType::i64(), None, span);
        self.b
            .assign(tag, Rvalue::Discriminant(Place::local(src_err)), span);
        let bb_miss = self.b.new_block();
        let bb_unk = self.b.new_block();
        let bb_dup = self.b.new_block();
        let bb_inv = self.b.new_block();
        let bb_done = self.b.new_block();
        self.b.switch_int(
            Operand::move_local(tag),
            vec![(0, bb_miss), (1, bb_unk), (2, bb_dup)],
            bb_inv,
            span,
        );

        for (bb, src_tag, dst_tag) in [
            (bb_miss, 0u32, miss_dst),
            (bb_unk, 1u32, unk_dst),
            (bb_dup, 2u32, dup_dst),
            (bb_inv, 3u32, inv_dst),
        ] {
            self.b.switch_to_block(bb);
            self.b.assign(
                mapped,
                Rvalue::Aggregate {
                    kind: AggregateKind::Enum {
                        enum_id: dst_eid,
                        tag: dst_tag,
                    },
                    operands: vec![Operand::Copy(
                        Place::local(src_err).variant_payload(src_tag, 0),
                    )],
                },
                span,
            );
            self.b.goto(bb_done, span);
        }

        self.b.switch_to_block(bb_done);
        Operand::move_local(mapped)
    }

    fn build_codec_error(
        &mut self,
        err_mty: &MirType,
        candidates: &[&str],
        msg: &str,
        span: Span,
    ) -> Operand {
        if let MirType::Enum(eid) = *err_mty {
            let tag = self.ctx.find_enum_tag(eid, candidates, 0);
            let needs_payload = self
                .ctx
                .module
                .enum_def(eid)
                .and_then(|e| e.variant_by_tag(tag))
                .is_some_and(|v| !v.fields.is_empty());
            let mut ops = Vec::new();
            if needs_payload {
                let m = self.b.new_temp(MirType::String, None, span);
                self.b.assign(m, Rvalue::Use(Operand::const_str(msg)), span);
                ops.push(Operand::move_local(m));
            }
            let ev = self.b.new_temp(MirType::Enum(eid), None, span);
            self.b.assign(
                ev,
                Rvalue::Aggregate {
                    kind: AggregateKind::Enum { enum_id: eid, tag },
                    operands: ops,
                },
                span,
            );
            Operand::move_local(ev)
        } else {
            self.ctx.default_const_operand(err_mty)
        }
    }
}
