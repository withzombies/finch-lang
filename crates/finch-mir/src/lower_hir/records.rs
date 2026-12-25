//! Derive record codecs using ordinary Encoder and Decoder methods. A struct
//! contributes its fields in declaration order. An enum contributes a case
//! name followed by the active payload only. Numeric tags stay inside MIR.

use finch_diagnostics::Span;
use finch_sema::hir::{ConstParts, ConstValue, HirField, HirPatLiteral, Vis};
use finch_sema::{DefId, Ty, WellKnown};

use super::fn_lower::FnLowerer;
use super::types::RES_OK_TAG;
use crate::ir::{AggregateKind, LocalId, MirType, Operand, Place, Rvalue};

enum WriteStep<'a> {
    Begin(&'a str),
    Field(&'a str, Ty, Operand),
    End,
}

struct Record {
    reader: LocalId,
    ty: Ty,
}

const CASE: &str = "case";
const DATA: &str = "data";

impl FnLowerer<'_, '_> {
    pub(super) fn encode_record(&mut self, target: &Ty, writer: &Ty, span: Span) {
        let value = Place::local(LocalId::new(1));
        match target {
            Ty::Struct { def, .. } => {
                let Some(record) = self.ctx.structs.get(def).copied() else {
                    self.emit_internal_error("missing struct for Encode", span);
                    return;
                };
                self.write_record_step(writer, WriteStep::Begin(&record.name), record.span);
                for (index, field) in record.fields.iter().enumerate() {
                    let ty = self.resolve_ty(&field.ty);
                    let op = Operand::Copy(value.clone().field(index));
                    self.write_record_step(
                        writer,
                        WriteStep::Field(&field.name, ty, op),
                        field.span,
                    );
                }
            }
            Ty::Enum { def, args } => {
                let Some(record) = self.ctx.enums.get(def).copied() else {
                    self.emit_internal_error("missing enum for Encode", span);
                    return;
                };
                self.write_record_step(writer, WriteStep::Begin(&record.name), record.span);
                let tag = self.b.tag(value.clone(), span);
                let done = self.b.new_block();
                for arm in self.ctx.case_arms(&mut self.b, target, tag, span) {
                    self.b.switch_to_block(arm.block);
                    let case = arm.case;
                    let name = self.codec_string(&case.name, case.span);
                    self.write_record_step(
                        writer,
                        WriteStep::Field(CASE, Ty::String, name),
                        case.span,
                    );
                    if !arm.payload.is_empty() {
                        let Some(def) = case.data_record else {
                            self.emit_internal_error(
                                "missing synthesized enum data record",
                                case.span,
                            );
                            return;
                        };
                        let sid = self.ctx.ensure_struct(def, args);
                        let data = self.b.new_temp(MirType::Struct(sid), None, case.span);
                        let operands = (0..arm.payload.len())
                            .map(|index| {
                                Operand::Copy(value.clone().variant_payload(case.tag, index))
                            })
                            .collect();
                        self.b.assign(
                            data,
                            Rvalue::Aggregate {
                                kind: AggregateKind::Struct(sid),
                                operands,
                            },
                            case.span,
                        );
                        let ty = Ty::Struct {
                            def,
                            args: args.clone(),
                        };
                        self.write_record_step(
                            writer,
                            WriteStep::Field(DATA, ty, Operand::move_local(data)),
                            case.span,
                        );
                    }
                    self.b.goto(done, case.span);
                }
                self.b.switch_to_block(done);
            }
            _ => {
                self.emit_internal_error("expected a record type for Encode", span);
                return;
            }
        }
        self.write_record_step(writer, WriteStep::End, span);
    }

    /// Begin and field calls propagate errors through the same path as
    /// postfix question mark. The final call already returns the right type.
    fn write_record_step(&mut self, writer: &Ty, step: WriteStep<'_>, span: Span) {
        let mut args = vec![Operand::copy_local(LocalId::new(2))];
        let (method, generic) = match step {
            WriteStep::Begin(name) => {
                args.push(self.codec_string(name, span));
                (WellKnown::EncoderBeginRecordMethod, None)
            }
            WriteStep::Field(name, ty, value) => {
                args.push(self.codec_string(name, span));
                args.push(value);
                (WellKnown::EncoderFieldMethod, Some(ty))
            }
            WriteStep::End => (WellKnown::EncoderEndRecordMethod, None),
        };
        let Some(fid) = self.ctx.resolve_trait_method_func(
            WellKnown::Encoder.def_id(),
            method.def_id(),
            writer,
            generic.as_slice(),
        ) else {
            self.emit_internal_error(format!("missing Encoder method {method:?}"), span);
            return;
        };
        if method == WellKnown::EncoderEndRecordMethod {
            self.call_direct(fid, args, Some(LocalId::RETURN_PLACE), span);
            self.b.ret(span);
        } else {
            let ty = self.ret_ty.clone();
            let mty = self.lower_ty(&ty);
            let dest = self.b.new_temp(mty, None, span);
            self.call_direct(fid, args, Some(dest), span);
            self.propagate_result(dest, &ty, &Ty::Void, span);
        }
    }

    pub(super) fn decode_record(&mut self, target: &Ty, decoder: &Ty, span: Span) {
        let rec_ty = match decoder {
            Ty::Opaque { def, .. } if *def == WellKnown::Decoder.def_id() => {
                Some(Ty::well_known_opaque(WellKnown::RecordDecoder, vec![]))
            }
            _ => self
                .ctx
                .find_conformance(decoder, WellKnown::Decoder.def_id())
                .and_then(|(c, subst)| {
                    c.assoc_bindings
                        .get("Record")
                        .map(|ty| ty.substitute(&subst, Some(decoder)))
                }),
        };
        let (Some(rec_ty), Some(def)) = (rec_ty, target.nominal_def()) else {
            self.emit_internal_error("missing Decoder.Record type", span);
            return;
        };
        let name = self.ctx.package.def_name(def);
        let reader = self.read_record_step(decoder, LocalId::new(1), &name, &rec_ty, None, span);
        let rec = Record { reader, ty: rec_ty };
        match target {
            Ty::Struct { def, args } => {
                let Some(record) = self.ctx.structs.get(def).copied() else {
                    self.emit_internal_error("missing struct for Decode", span);
                    return;
                };
                let mut operands = Vec::with_capacity(record.fields.len());
                for field in &record.fields {
                    let ty = self.resolve_ty(&field.ty);
                    operands.push(Operand::move_local(self.decode_field_local(
                        &rec,
                        &field.name,
                        &ty,
                        Some(field),
                        field.span,
                    )));
                }
                let sid = self.ctx.ensure_struct(*def, args);
                self.return_record(
                    MirType::Struct(sid),
                    AggregateKind::Struct(sid),
                    operands,
                    record.span,
                );
            }
            Ty::Enum { def, args } => {
                let Some(record) = self.ctx.enums.get(def).copied() else {
                    self.emit_internal_error("missing enum for Decode", span);
                    return;
                };
                let enum_id = self.ctx.ensure_enum(*def, args);
                let tag = self.decode_field_local(&rec, CASE, &Ty::String, None, record.span);

                for case in &record.cases {
                    let selected = self.b.new_block();
                    let next = self.b.new_block();
                    self.test_literal_pattern(
                        &HirPatLiteral::String(case.name.clone()),
                        &Ty::String,
                        Place::local(tag),
                        selected,
                        next,
                        case.span,
                    );
                    self.b.switch_to_block(selected);
                    let mut operands = Vec::with_capacity(case.payload.len());
                    if !case.payload.is_empty() {
                        let Some(def) = case.data_record else {
                            self.emit_internal_error(
                                "missing synthesized enum data record",
                                case.span,
                            );
                            return;
                        };
                        let ty = Ty::Struct {
                            def,
                            args: args.clone(),
                        };
                        let default = self.default_data(def, &ty, case.span);
                        let data =
                            self.decode_field_local(&rec, DATA, &ty, default.as_ref(), case.span);
                        for index in 0..case.payload.len() {
                            operands.push(Operand::field(data, index));
                        }
                    }
                    let kind = AggregateKind::Enum {
                        enum_id,
                        tag: case.tag,
                    };
                    self.return_record(MirType::Enum(enum_id), kind, operands, case.span);
                    self.b.switch_to_block(next);
                }
                self.record_error("invalidValue", CASE, record.span);
            }
            _ => self.emit_internal_error("expected a record type for Decode", span),
        }
    }

    /// Tell the visitor in the first argument about every field that
    /// [`Self::decode_record`] reads. An enum has cases and no fields.
    pub(super) fn visit_fields(&mut self, target: &Ty, visitor: &Ty, span: Span) {
        let record = match target {
            Ty::Struct { def, .. } => self.ctx.structs.get(def).copied(),
            _ => None,
        };
        for field in record.iter().flat_map(|record| &record.fields) {
            let ty = self.resolve_ty(&field.ty);
            let Some(visit) = self.ctx.resolve_trait_method_func(
                WellKnown::FieldVisitor.def_id(),
                WellKnown::FieldVisitorFieldMethod.def_id(),
                visitor,
                std::slice::from_ref(&ty),
            ) else {
                self.emit_internal_error("missing FieldVisitor.field", span);
                return;
            };
            let args = vec![
                Operand::copy_local(LocalId::new(1)),
                self.codec_string(&field.name, field.span),
                Operand::const_bool(field.has_default),
            ];
            self.call_direct(visit, args, None, field.span);
        }
        self.b
            .return_value(Operand::const_bool(record.is_some()), span);
    }

    /// If every value of a case has a default, `data` can be missing too.
    /// Old messages stay readable when a case gets its first value.
    fn default_data(&self, record: DefId, ty: &Ty, span: Span) -> Option<HirField> {
        let declared = self.ctx.structs.get(&record).copied()?;
        let values = declared
            .fields
            .iter()
            .map(|f| Some((f.ty.clone(), f.default_const.clone()?)));
        let parts = ConstParts {
            params: declared.generics.iter().map(|g| g.id).collect(),
            values: values.collect::<Option<_>>()?,
        };
        Some(HirField {
            index: 0,
            name: DATA.to_string(),
            vis: Vis::Private,
            is_var: false,
            is_weak: false,
            ty: ty.clone(),
            has_default: true,
            default_const: Some(ConstValue::Struct {
                struct_def: record,
                parts,
            }),
            default_expr: None,
            span,
        })
    }

    fn codec_string(&mut self, name: &str, span: Span) -> Operand {
        let key = self.b.save(Operand::const_str(name), MirType::String, span);
        Operand::move_local(key)
    }

    fn read_record_step(
        &mut self,
        source: &Ty,
        receiver: LocalId,
        key: &str,
        ok_ty: &Ty,
        field_ty: Option<&Ty>,
        span: Span,
    ) -> LocalId {
        let (bound, method) = if field_ty.is_some() {
            (
                WellKnown::RecordDecoder,
                WellKnown::RecordDecoderFieldMethod,
            )
        } else {
            (WellKnown::Decoder, WellKnown::DecoderRecordMethod)
        };
        let ty = self.lower_ty(ok_ty);
        let local = self.b.new_temp(ty, None, span);
        let Some(read) = self.ctx.resolve_trait_method_func(
            bound.def_id(),
            method.def_id(),
            source,
            field_ty.map_or(&[][..], std::slice::from_ref),
        ) else {
            self.emit_internal_error(format!("missing decoder method {method:?}"), span);
            return local;
        };
        let result = Ty::result(
            ok_ty.clone(),
            Ty::well_known_enum(WellKnown::DecodeError, vec![]),
        );
        let result_ty = self.lower_ty(&result);
        let dest = self.b.new_temp(result_ty, None, span);
        let key_op = self.codec_string(key, span);
        self.call_direct(
            read,
            vec![Operand::copy_local(receiver), key_op],
            Some(dest),
            span,
        );
        let op = self.propagate_result(dest, &result, ok_ty, span);
        self.b.set(local, op, span);
        local
    }

    /// An absent key takes the declaration default. An explicit null or
    /// malformed value goes through the field codec and never reaches it.
    fn decode_field_local(
        &mut self,
        record: &Record,
        key: &str,
        ty: &Ty,
        field: Option<&HirField>,
        span: Span,
    ) -> LocalId {
        let wrapped = Ty::well_known_enum(WellKnown::Field, vec![ty.clone()]);
        let result =
            self.read_record_step(&record.ty, record.reader, key, &wrapped, Some(ty), span);
        let ty = self.lower_ty(ty);
        let out = self.b.new_temp(ty, Some(format!("field_{key}")), span);
        let tag = self.b.tag(result, span);
        let missing = self.b.new_block();
        let present = self.b.new_block();
        let done = self.b.new_block();
        self.b
            .switch_int(Operand::move_local(tag), vec![(0, missing)], present, span);

        self.b.switch_to_block(present);
        self.b.set(out, Operand::payload(result, 1), span);
        self.b.goto(done, span);

        self.b.switch_to_block(missing);
        if let Some(default) = field.and_then(|f| self.declared_default(f)) {
            if self.is_live() {
                self.b.set(out, default, span);
                self.b.goto(done, span);
            }
        } else {
            self.record_error("missingKey", key, span);
        }
        self.b.switch_to_block(done);
        out
    }

    fn record_error(&mut self, reason: &str, key: &str, span: Span) {
        let enum_id = self.ctx.ensure_enum(WellKnown::DecodeError.def_id(), &[]);
        let Some(tag) = self.ctx.required_tag(enum_id, reason, span) else {
            return;
        };
        let name = self.codec_string(key, span);
        let error = self.b.compute(
            MirType::Enum(enum_id),
            Rvalue::variant(enum_id, tag, vec![name]),
            span,
        );
        self.emit_propagate_result_err(Operand::move_local(error), span);
    }

    fn return_record(
        &mut self,
        ty: MirType,
        kind: AggregateKind,
        operands: Vec<Operand>,
        span: Span,
    ) {
        let value = self
            .b
            .compute(ty, Rvalue::Aggregate { kind, operands }, span);
        let Some((enum_id, _)) = self.result_return_err_info() else {
            self.emit_internal_error("record decoder must return Result", span);
            return;
        };
        self.b
            .return_variant(enum_id, RES_OK_TAG, vec![Operand::move_local(value)], span);
    }
}
