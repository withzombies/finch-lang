//! Where a decoding error happened. A `DecodeError` or `JsonError` that has a
//! payload also holds a place that programs cannot see in a pattern, a
//! constructor or a comparison. Decoding sets it only after a failure.
//!
//! While an error travels outward, the place is the number of a node in the
//! parsed document, so a decoder that tries another type costs nothing extra.
//! It fits beside the tag, so every `Result` stays as small as without it.
//! `json.decode` turns it into a path before it frees the document.

use finch_abi::prelude_cases::{JsonErrorCase, PreludeCase};
use finch_abi::symbols::RT_CODEC_DEC_PLACE;
use finch_diagnostics::Span;
use finch_sema::{DefId, Ty, WellKnown};

use super::LowerCtx;
use super::fn_lower::FnLowerer;
use super::types::{RES_ERR_TAG, RES_OK_TAG};
use crate::builder::MirBuilder;
use crate::ir::{
    AggregateKind, BlockId, EnumId, EnumVariantDef, LocalId, MirConst, MirType, Operand, Place,
    Rvalue, StatementKind,
};

/// The payload field after the declared one.
pub(super) const PLACE: usize = 1;

pub(super) fn place(def: DefId, tag: u32) -> Option<MirType> {
    match WellKnown::from_def_id(def)? {
        WellKnown::DecodeError => Some(MirType::u32()),
        WellKnown::JsonError => match JsonErrorCase::from_tag(tag)? {
            // Neither a syntax error nor an ambiguous null belongs to a value.
            JsonErrorCase::InvalidSyntax | JsonErrorCase::AmbiguousNull => None,
            JsonErrorCase::MissingKey
            | JsonErrorCase::UnknownKey
            | JsonErrorCase::DuplicateKey
            | JsonErrorCase::InvalidValue => Some(MirType::String),
        },
        _ => None,
    }
}

impl LowerCtx<'_> {
    /// A program and most generated code build an error from its declared
    /// payload. Add an unknown place to each of these.
    pub(super) fn fill_places(&mut self) {
        let errors = [WellKnown::DecodeError, WellKnown::JsonError]
            .map(|error| self.enum_cache.get(&(error.def_id(), Vec::new())).copied());
        if errors == [None, None] {
            return;
        }
        let module = &mut self.module;
        let stmts = module
            .functions
            .iter_mut()
            .flat_map(|f| &mut f.blocks)
            .flat_map(|block| &mut block.statements);
        for stmt in stmts {
            let StatementKind::Assign {
                value:
                    Rvalue::Aggregate {
                        kind: AggregateKind::Enum { enum_id, tag },
                        operands,
                    },
                ..
            } = &mut stmt.kind
            else {
                continue;
            };
            if operands.len() != PLACE || !errors.contains(&Some(*enum_id)) {
                continue;
            }
            let case = module.enums[enum_id.index()].variant_by_tag(*tag);
            match case.and_then(|case| case.fields.get(PLACE)) {
                Some(MirType::String) => operands.push(Operand::const_str("")),
                Some(_) => operands.push(Operand::Const(MirConst::Int {
                    value: 0,
                    bits: 32,
                    signed: false,
                })),
                None => {}
            }
        }
    }

    /// Decode the value at `child`. An error returns early with the place of
    /// the innermost value that failed.
    pub(super) fn decode_child(
        &mut self,
        b: &mut MirBuilder,
        child: LocalId,
        ty: &Ty,
        result: EnumId,
        span: Span,
    ) -> Operand {
        let decoder_ty = Ty::well_known_opaque(WellKnown::Decoder, vec![]);
        let decode = (WellKnown::Decode, WellKnown::DecodeMethod);
        let Some(decode) = self.witness(decode, ty, &[decoder_ty]) else {
            self.emit_internal_error("missing Decode implementation", span);
            return Operand::const_void();
        };
        let error_ty = Ty::well_known_enum(WellKnown::DecodeError, vec![]);
        let part = self.ensure_result_enum(ty, &error_ty);
        let error_id = self.ensure_enum(WellKnown::DecodeError.def_id(), &[]);
        let out = b.new_temp(MirType::Enum(part), None, span);
        let args = vec![Operand::copy_local(child)];
        b.call_finch(decode, args, Some(out.into()), None, span);
        let (ok, failed) = b.branch_on_tag(out, RES_OK_TAG, span);
        b.switch_to_block(failed);
        let error = Operand::payload(out, RES_ERR_TAG);
        let error = b.save(error, MirType::Enum(error_id), span);
        for (block, case) in self.enter_cases(b, error, error_id, span) {
            b.switch_to_block(block);
            let field = |at| Place::local(error).variant_payload(case.tag, at);
            let known = Operand::Copy(field(PLACE));
            let args = vec![Operand::copy_local(child), known];
            let place = b.runtime_value(RT_CODEC_DEC_PLACE, args, MirType::u32(), span);
            let payload = vec![Operand::Copy(field(0)), Operand::move_local(place)];
            b.return_nested((result, RES_ERR_TAG), (error_id, case.tag), payload, span);
        }
        b.switch_to_block(ok);
        Operand::payload(out, RES_OK_TAG)
    }

    /// A block for each case of an error, reached from the current one.
    pub(super) fn enter_cases(
        &self,
        b: &mut MirBuilder,
        error: LocalId,
        id: EnumId,
        span: Span,
    ) -> Vec<(BlockId, EnumVariantDef)> {
        let cases = self.module.enum_def(id).map(|e| e.variants.clone());
        let cases = cases.unwrap_or_default();
        let tag = Operand::move_local(b.tag(error, span));
        let blocks = b.switch_cases(tag, cases.iter().map(|case| case.tag), span);
        blocks.into_iter().zip(cases).collect()
    }
}

impl FnLowerer<'_, '_> {
    /// The number that a `DecodeError` keeps.
    pub(super) fn lower_decode_error_place(&mut self, error: Operand, span: Span) -> Operand {
        let id = self.ctx.ensure_enum(WellKnown::DecodeError.def_id(), &[]);
        let error = self.b.save(error, MirType::Enum(id), span);
        let out = self.b.new_temp(MirType::u32(), None, span);
        let done = self.b.new_block();
        for (block, case) in self.ctx.enter_cases(&mut self.b, error, id, span) {
            self.b.switch_to_block(block);
            let place = Place::local(error).variant_payload(case.tag, PLACE);
            self.b.set(out, Operand::Copy(place), span);
            self.b.goto(done, span);
        }
        self.b.switch_to_block(done);
        Operand::move_local(out)
    }

    /// The same `DecodeError` with another number.
    pub(super) fn lower_decode_error_placed(
        &mut self,
        error: Operand,
        place: Operand,
        span: Span,
    ) -> Operand {
        let id = self.ctx.ensure_enum(WellKnown::DecodeError.def_id(), &[]);
        let error = self.b.save(error, MirType::Enum(id), span);
        let place = self.b.save(place, MirType::u32(), span);
        let out = self.b.new_temp(MirType::Enum(id), None, span);
        let done = self.b.new_block();
        for (block, case) in self.ctx.enter_cases(&mut self.b, error, id, span) {
            self.b.switch_to_block(block);
            let detail = Place::local(error).variant_payload(case.tag, 0);
            let payload = vec![Operand::Copy(detail), Operand::copy_local(place)];
            self.b.set_variant(out, id, case.tag, payload, span);
            self.b.goto(done, span);
        }
        self.b.switch_to_block(done);
        Operand::move_local(out)
    }

    /// The path in a `JsonError`, or no text for a case without one.
    pub(super) fn lower_json_error_place(&mut self, error: Operand, span: Span) -> Operand {
        let id = self.ctx.ensure_enum(WellKnown::JsonError.def_id(), &[]);
        let error = self.b.save(error, MirType::Enum(id), span);
        let out = self.b.new_temp(MirType::String, None, span);
        let done = self.b.new_block();
        for (block, case) in self.ctx.enter_cases(&mut self.b, error, id, span) {
            self.b.switch_to_block(block);
            let place = if case.fields.len() > PLACE {
                Operand::Copy(Place::local(error).variant_payload(case.tag, PLACE))
            } else {
                Operand::const_str("")
            };
            self.b.set(out, place, span);
            self.b.goto(done, span);
        }
        self.b.switch_to_block(done);
        Operand::move_local(out)
    }
}
