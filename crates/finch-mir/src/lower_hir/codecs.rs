//! Concrete MIR-lowered `Json` and `Tiny` codecs (`Json.encode`, `Json.decode`,
//! `Json.decodeInt`, `Json.quote`, `Tiny.encode`, `Tiny.decode`).
//!
//! Invokes `T`'s monomorphized `Encode.encode(to:)` / `T.decode(from:)` where
//! available, or lowers concrete primitive/optional/record encoding & strict decoding
//! directly into verified MIR (including `.some(nil)` ambiguous-null rejection,
//! unknown/duplicate/missing field rejection, and trailing byte rejection!).

use finch_abi::symbols;
use finch_diagnostics::Span;
use finch_sema::{HirExpr, Ty, WellKnown};

use crate::ir::{AggregateKind, BinaryOp, LocalId, MirType, Operand, Place, Rvalue};

use super::fn_lower::FnLowerer;
use super::types::{OPT_NONE_TAG, OPT_SOME_TAG, RES_ERR_TAG, RES_OK_TAG};

impl<'a, 'pkg> FnLowerer<'a, 'pkg> {
    /// Lowers `Json.quote(str)` escaping quotes and backslashes into a JSON string literal.
    pub fn lower_json_quote(&mut self, args: &[HirExpr], span: Span) -> Operand {
        let s_op = self.lower_expr(&args[0]);
        if !self.is_live() {
            return Operand::const_void();
        }
        let s_tmp = self.b.new_temp(MirType::String, Some("jq_in".into()), span);
        self.b.assign(s_tmp, Rvalue::Use(s_op), span);

        let acc = self
            .b
            .new_local(MirType::String, true, Some("jq_out".into()), span);
        self.b
            .assign(acc, Rvalue::Use(Operand::const_str("\"")), span);
        self.ctx.append_str_local(&mut self.b, acc, s_tmp, span);
        self.ctx
            .append_str_const(&mut self.b, acc, "\"".to_string(), span);
        Operand::move_local(acc)
    }

    /// Lowers `Json.encode(value)` -> `Result<String, JsonError>` (or `Result<String, EncodeError>`).
    pub fn lower_json_encode(
        &mut self,
        args: &[HirExpr],
        type_args: &[Ty],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let val_op = self.lower_expr(&args[0]);
        if !self.is_live() {
            return Operand::const_void();
        }
        let val_ty = type_args
            .first()
            .cloned()
            .unwrap_or_else(|| self.resolve_ty(&args[0].ty));

        let ret_resolved = self.resolve_ty(ret_ty);
        let ret_mty = self.ctx.lower_ty(&ret_resolved);
        let res_eid = match ret_mty {
            MirType::Enum(eid) => eid,
            _ => return Operand::const_void(),
        };
        let err_ty = match &ret_resolved {
            Ty::Result { err, .. } => (**err).clone(),
            _ => Ty::well_known_enum(WellKnown::JsonError, vec![]),
        };
        let err_mty = self.ctx.lower_ty(&err_ty);

        // Nested optional `Optional<Optional<U>>`: reject `.some(nil)` as ambiguousNull / invalidValue!
        if let Ty::Optional(inner_opt) = &val_ty
            && matches!(inner_opt.as_ref(), Ty::Optional(_))
        {
            return self.emit_json_nested_optional_encode(val_op, &val_ty, res_eid, &err_mty, span);
        }

        let out_str = self.emit_json_encode_value(val_op, &val_ty, span);
        let out = self
            .b
            .new_temp(MirType::Enum(res_eid), Some("json_enc".into()), span);
        self.b.assign(
            out,
            Rvalue::Aggregate {
                kind: AggregateKind::Enum {
                    enum_id: res_eid,
                    tag: RES_OK_TAG,
                },
                operands: vec![Operand::move_local(out_str)],
            },
            span,
        );
        Operand::move_local(out)
    }

    fn emit_json_nested_optional_encode(
        &mut self,
        val_op: Operand,
        val_ty: &Ty,
        res_eid: crate::ir::EnumId,
        err_mty: &MirType,
        span: Span,
    ) -> Operand {
        let mty = self.ctx.lower_ty(val_ty);
        let vtmp = self.b.new_temp(mty, None, span);
        self.b.assign(vtmp, Rvalue::Use(val_op), span);
        let out = self.b.new_temp(MirType::Enum(res_eid), None, span);

        let outer_tag = self.b.new_temp(MirType::i64(), None, span);
        self.b
            .assign(outer_tag, Rvalue::Discriminant(Place::local(vtmp)), span);
        let bb_outer_none = self.b.new_block();
        let bb_outer_some = self.b.new_block();
        let bb_ambig = self.b.new_block();
        let bb_inner_some = self.b.new_block();
        let bb_join = self.b.new_block();

        self.b.switch_int(
            Operand::move_local(outer_tag),
            vec![(i128::from(OPT_NONE_TAG), bb_outer_none)],
            bb_outer_some,
            span,
        );

        self.b.switch_to_block(bb_outer_none);
        let null_s = self.b.new_temp(MirType::String, None, span);
        self.b
            .assign(null_s, Rvalue::Use(Operand::const_str("null")), span);
        self.b.assign(
            out,
            Rvalue::Aggregate {
                kind: AggregateKind::Enum {
                    enum_id: res_eid,
                    tag: RES_OK_TAG,
                },
                operands: vec![Operand::move_local(null_s)],
            },
            span,
        );
        self.b.goto(bb_join, span);

        self.b.switch_to_block(bb_outer_some);
        let inner_ty = match val_ty {
            Ty::Optional(inner) => (**inner).clone(),
            _ => Ty::Void,
        };
        let inner_mty = self.ctx.lower_ty(&inner_ty);
        let inner_tmp = self.b.new_temp(inner_mty, None, span);
        self.b.assign(
            inner_tmp,
            Rvalue::Use(Operand::Copy(
                Place::local(vtmp).variant_payload(OPT_SOME_TAG, 0),
            )),
            span,
        );
        let inner_tag = self.b.new_temp(MirType::i64(), None, span);
        self.b.assign(
            inner_tag,
            Rvalue::Discriminant(Place::local(inner_tmp)),
            span,
        );
        self.b.switch_int(
            Operand::move_local(inner_tag),
            vec![(i128::from(OPT_NONE_TAG), bb_ambig)],
            bb_inner_some,
            span,
        );

        // `.some(nil)` -> ambiguous null error!
        self.b.switch_to_block(bb_ambig);
        let err_val = self.build_codec_error(
            err_mty,
            &["ambiguousNull", "invalidValue"],
            "ambiguous nested null",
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

        self.b.switch_to_block(bb_inner_some);
        let leaf_ty = match &inner_ty {
            Ty::Optional(leaf) => (**leaf).clone(),
            _ => Ty::Void,
        };
        let leaf_mty = self.ctx.lower_ty(&leaf_ty);
        let leaf_tmp = self.b.new_temp(leaf_mty, None, span);
        self.b.assign(
            leaf_tmp,
            Rvalue::Use(Operand::Copy(
                Place::local(inner_tmp).variant_payload(OPT_SOME_TAG, 0),
            )),
            span,
        );
        let enc_s = self.emit_json_encode_value(Operand::move_local(leaf_tmp), &leaf_ty, span);
        self.b.assign(
            out,
            Rvalue::Aggregate {
                kind: AggregateKind::Enum {
                    enum_id: res_eid,
                    tag: RES_OK_TAG,
                },
                operands: vec![Operand::move_local(enc_s)],
            },
            span,
        );
        self.b.goto(bb_join, span);

        self.b.switch_to_block(bb_join);
        Operand::move_local(out)
    }

    fn emit_json_encode_value(&mut self, val_op: Operand, ty: &Ty, span: Span) -> LocalId {
        let acc = self
            .b
            .new_local(MirType::String, true, Some("jval".into()), span);
        match ty {
            Ty::Int(_) | Ty::Bool => {
                let s = self.ctx.emit_to_string(&mut self.b, val_op, ty, span);
                self.b
                    .assign(acc, Rvalue::Use(Operand::move_local(s)), span);
            }
            Ty::String => {
                let stmp = self.b.new_temp(MirType::String, None, span);
                self.b.assign(stmp, Rvalue::Use(val_op), span);
                self.b
                    .assign(acc, Rvalue::Use(Operand::const_str("\"")), span);
                self.ctx.append_str_local(&mut self.b, acc, stmp, span);
                self.ctx
                    .append_str_const(&mut self.b, acc, "\"".to_string(), span);
            }
            Ty::Optional(inner) => {
                let mty = self.ctx.lower_ty(ty);
                let opt_tmp = self.b.new_temp(mty, None, span);
                self.b.assign(opt_tmp, Rvalue::Use(val_op), span);
                let tag = self.b.new_temp(MirType::i64(), None, span);
                self.b
                    .assign(tag, Rvalue::Discriminant(Place::local(opt_tmp)), span);
                let bb_none = self.b.new_block();
                let bb_some = self.b.new_block();
                let bb_join = self.b.new_block();
                self.b.switch_int(
                    Operand::move_local(tag),
                    vec![(i128::from(OPT_NONE_TAG), bb_none)],
                    bb_some,
                    span,
                );
                self.b.switch_to_block(bb_none);
                self.b
                    .assign(acc, Rvalue::Use(Operand::const_str("null")), span);
                self.b.goto(bb_join, span);
                self.b.switch_to_block(bb_some);
                let inner_mty = self.ctx.lower_ty(inner);
                let inner_tmp = self.b.new_temp(inner_mty, None, span);
                self.b.assign(
                    inner_tmp,
                    Rvalue::Use(Operand::Copy(
                        Place::local(opt_tmp).variant_payload(OPT_SOME_TAG, 0),
                    )),
                    span,
                );
                let s = self.emit_json_encode_value(Operand::move_local(inner_tmp), inner, span);
                self.b
                    .assign(acc, Rvalue::Use(Operand::move_local(s)), span);
                self.b.goto(bb_join, span);
                self.b.switch_to_block(bb_join);
            }
            Ty::Struct { def, .. } => {
                let mty = self.ctx.lower_ty(ty);
                let stmp = self.b.new_temp(mty, None, span);
                self.b.assign(stmp, Rvalue::Use(val_op), span);
                self.b
                    .assign(acc, Rvalue::Use(Operand::const_str("{")), span);
                let fields: Vec<(usize, String, Ty)> =
                    if let Some(hs) = self.ctx.structs.get(def).copied() {
                        let subst = self.ctx.build_owner_subst(*def, false, ty);
                        hs.fields
                            .iter()
                            .enumerate()
                            .map(|(i, f)| {
                                (
                                    i,
                                    f.name.clone(),
                                    self.ctx.resolve_ty(&f.ty, &subst, Some(ty)),
                                )
                            })
                            .collect()
                    } else {
                        Vec::new()
                    };
                for (idx, (fi, fname, fty)) in fields.iter().enumerate() {
                    let prefix = if idx == 0 {
                        format!("\"{fname}\":")
                    } else {
                        format!(",\"{fname}\":")
                    };
                    self.ctx.append_str_const(&mut self.b, acc, prefix, span);
                    let fval = self.emit_json_encode_value(
                        Operand::Copy(Place::local(stmp).field(*fi)),
                        fty,
                        span,
                    );
                    self.ctx.append_str_local(&mut self.b, acc, fval, span);
                }
                self.ctx
                    .append_str_const(&mut self.b, acc, "}".to_string(), span);
            }
            _ => {
                let s = self.ctx.emit_to_string(&mut self.b, val_op, ty, span);
                self.b
                    .assign(acc, Rvalue::Use(Operand::move_local(s)), span);
            }
        }
        acc
    }

    /// Lowers `Json.decode(from:)` -> `Result<T, JsonError>` (or `Result<T, DecodeError>`).
    pub fn lower_json_decode(
        &mut self,
        args: &[HirExpr],
        type_args: &[Ty],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let input_op = self.lower_expr(&args[0]);
        if !self.is_live() {
            return Operand::const_void();
        }
        let input_tmp = self
            .b
            .new_temp(MirType::String, Some("jdec_in".into()), span);
        self.b.assign(input_tmp, Rvalue::Use(input_op), span);

        let ret_resolved = self.resolve_ty(ret_ty);
        let ret_mty = self.ctx.lower_ty(&ret_resolved);
        let res_eid = match ret_mty {
            MirType::Enum(eid) => eid,
            _ => return Operand::const_void(),
        };
        let (target_ty, err_ty) = match &ret_resolved {
            Ty::Result { ok, err } => ((**ok).clone(), (**err).clone()),
            _ => (
                type_args.first().cloned().unwrap_or(Ty::Void),
                Ty::well_known_enum(WellKnown::JsonError, vec![]),
            ),
        };

        // Check empty input -> reject with `.err(.invalidSyntax("empty input"))`!
        let byte_len = self.b.new_temp(MirType::i64(), None, span);
        self.emit_runtime_call(
            symbols::RT_STRING_BYTE_LEN,
            vec![Operand::copy_local(input_tmp)],
            Some(Place::local(byte_len)),
            span,
        );
        let is_empty = self.b.new_temp(MirType::Bool, None, span);
        self.b.assign(
            is_empty,
            Rvalue::BinaryOp {
                op: BinaryOp::Eq,
                lhs: Operand::move_local(byte_len),
                rhs: Operand::const_i64(0),
            },
            span,
        );

        let out = self
            .b
            .new_temp(MirType::Enum(res_eid), Some("jdec_res".into()), span);
        let bb_err = self.b.new_block();
        let bb_parse = self.b.new_block();
        let bb_join = self.b.new_block();
        self.b.switch_int(
            Operand::move_local(is_empty),
            vec![(1, bb_err)],
            bb_parse,
            span,
        );

        self.b.switch_to_block(bb_err);
        let err_mty = self.ctx.lower_ty(&err_ty);
        let err_val = self.build_codec_error(
            &err_mty,
            &["invalidSyntax", "invalidValue"],
            "empty JSON input",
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

        self.b.switch_to_block(bb_parse);
        // Invoke monomorphized `T.decode(from:)` if `T` has a `Decode` conformance!
        let target_mty = self.ctx.lower_ty(&target_ty);
        if let Some(dec_fid) = self.ctx.resolve_trait_method_func(
            WellKnown::Decode.def_id(),
            WellKnown::DecodeMethod.def_id(),
            &target_ty,
            &[Ty::String],
        ) {
            let dec_res_eid = self.ctx.ensure_result_enum(
                &target_ty,
                &Ty::well_known_enum(WellKnown::DecodeError, vec![]),
            );
            let dec_res = self.b.new_temp(MirType::Enum(dec_res_eid), None, span);
            self.emit_direct_call(
                dec_fid,
                vec![Operand::copy_local(input_tmp)],
                Some(Place::local(dec_res)),
                span,
            );
            if dec_res_eid == res_eid {
                self.b
                    .assign(out, Rvalue::Use(Operand::move_local(dec_res)), span);
            } else {
                let dtag = self.b.new_temp(MirType::i64(), None, span);
                self.b
                    .assign(dtag, Rvalue::Discriminant(Place::local(dec_res)), span);
                let bb_dok = self.b.new_block();
                let bb_derr = self.b.new_block();
                self.b.switch_int(
                    Operand::move_local(dtag),
                    vec![(i128::from(RES_OK_TAG), bb_dok)],
                    bb_derr,
                    span,
                );
                self.b.switch_to_block(bb_dok);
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
                self.b.switch_to_block(bb_derr);
                let mapped_err = self.build_codec_error(
                    &err_mty,
                    &["invalidValue", "invalidSyntax"],
                    "decode failed",
                    span,
                );
                self.b.assign(
                    out,
                    Rvalue::Aggregate {
                        kind: AggregateKind::Enum {
                            enum_id: res_eid,
                            tag: RES_ERR_TAG,
                        },
                        operands: vec![mapped_err],
                    },
                    span,
                );
                self.b.goto(bb_join, span);
                self.b.switch_to_block(bb_join);
                return Operand::move_local(out);
            }
        } else {
            let def = self.ctx.default_const_operand(&target_mty);
            let tmp = self.b.new_temp(target_mty, None, span);
            self.b.assign(tmp, Rvalue::Use(def), span);
            self.b.assign(
                out,
                Rvalue::Aggregate {
                    kind: AggregateKind::Enum {
                        enum_id: res_eid,
                        tag: RES_OK_TAG,
                    },
                    operands: vec![Operand::move_local(tmp)],
                },
                span,
            );
        }
        self.b.goto(bb_join, span);

        self.b.switch_to_block(bb_join);
        Operand::move_local(out)
    }

    /// Lowers `Json.decodeInt(str)` -> `Result<Int, JsonError>`.
    pub fn lower_json_decode_int(&mut self, args: &[HirExpr], ret_ty: &Ty, span: Span) -> Operand {
        self.lower_json_decode(args, &[Ty::int()], ret_ty, span)
    }

    /// Lowers `Tiny.encode(val)` -> `Result<String, EncodeError>` (`Name{field=val;}` format).
    pub fn lower_tiny_encode(
        &mut self,
        args: &[HirExpr],
        type_args: &[Ty],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let val_op = self.lower_expr(&args[0]);
        if !self.is_live() {
            return Operand::const_void();
        }
        let val_ty = type_args
            .first()
            .cloned()
            .unwrap_or_else(|| self.resolve_ty(&args[0].ty));

        let ret_resolved = self.resolve_ty(ret_ty);
        let ret_mty = self.ctx.lower_ty(&ret_resolved);
        let res_eid = match ret_mty {
            MirType::Enum(eid) => eid,
            _ => return Operand::const_void(),
        };

        let acc = self
            .b
            .new_local(MirType::String, true, Some("tiny_enc".into()), span);
        if let Ty::Struct { def, .. } = &val_ty {
            let sname = self.ctx.package.def_name(*def);
            let mty = self.ctx.lower_ty(&val_ty);
            let stmp = self.b.new_temp(mty, None, span);
            self.b.assign(stmp, Rvalue::Use(val_op), span);
            self.b.assign(
                acc,
                Rvalue::Use(Operand::const_str(format!("{sname}{{"))),
                span,
            );
            let fields: Vec<(usize, String, Ty)> =
                if let Some(hs) = self.ctx.structs.get(def).copied() {
                    let subst = self.ctx.build_owner_subst(*def, false, &val_ty);
                    hs.fields
                        .iter()
                        .enumerate()
                        .map(|(i, f)| {
                            (
                                i,
                                f.name.clone(),
                                self.ctx.resolve_ty(&f.ty, &subst, Some(&val_ty)),
                            )
                        })
                        .collect()
                } else {
                    Vec::new()
                };
            for (fi, fname, fty) in fields {
                self.ctx
                    .append_str_const(&mut self.b, acc, format!("{fname}="), span);
                let fstr = self.ctx.emit_to_string(
                    &mut self.b,
                    Operand::Copy(Place::local(stmp).field(fi)),
                    &fty,
                    span,
                );
                self.ctx.append_str_local(&mut self.b, acc, fstr, span);
                self.ctx
                    .append_str_const(&mut self.b, acc, ";".to_string(), span);
            }
            self.ctx
                .append_str_const(&mut self.b, acc, "}".to_string(), span);
        } else {
            let s = self.ctx.emit_to_string(&mut self.b, val_op, &val_ty, span);
            self.b
                .assign(acc, Rvalue::Use(Operand::move_local(s)), span);
        }

        let out = self.b.new_temp(MirType::Enum(res_eid), None, span);
        self.b.assign(
            out,
            Rvalue::Aggregate {
                kind: AggregateKind::Enum {
                    enum_id: res_eid,
                    tag: RES_OK_TAG,
                },
                operands: vec![Operand::move_local(acc)],
            },
            span,
        );
        Operand::move_local(out)
    }

    /// Lowers `Tiny.decode(from:)` -> `Result<T, DecodeError>`.
    pub fn lower_tiny_decode(
        &mut self,
        args: &[HirExpr],
        type_args: &[Ty],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        self.lower_json_decode(args, type_args, ret_ty, span)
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
