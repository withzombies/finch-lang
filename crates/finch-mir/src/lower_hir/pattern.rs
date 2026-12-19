//! Pattern matching lowering (`match`, `if let`, `if case`, `while let`, `guard let`,
//! `let (a, b) = ...`, `for pat in ...`) compiling nested enum/optional/result/tuple/literal
//! patterns into `Discriminant` + `SwitchInt` + `VariantPayload` projections.

use finch_abi::symbols;
use finch_diagnostics::Span;
use finch_sema::hir::{HirCondition, HirPatLiteral};
use finch_sema::{HirMatchArm, HirPattern, HirPatternKind, Ty};

use crate::ir::{BinaryOp, BlockId, MirConst, MirType, Operand, Place, Rvalue, TerminatorKind};

use super::fn_lower::FnLowerer;
use super::types::{OPT_NONE_TAG, OPT_SOME_TAG};

impl<'a, 'pkg> FnLowerer<'a, 'pkg> {
    /// Irrefutably binds `pattern` to `place` (used by `let`, `var`, and `for` loop bindings).
    pub fn bind_irrefutable_pattern(&mut self, pattern: &HirPattern, place: Place) {
        let span = pattern.span;
        match &pattern.kind {
            HirPatternKind::Wildcard | HirPatternKind::Error => {}
            HirPatternKind::Binding(local_id) => {
                let mty = self.lower_ty(&pattern.ty);
                let tmp = self.read_projected_place(place, mty, None, span);
                self.init_local(*local_id, Operand::move_local(tmp), span);
            }
            HirPatternKind::Tuple(sub_pats) => {
                for (i, sub) in sub_pats.iter().enumerate() {
                    self.bind_irrefutable_pattern(sub, place.clone().field(i));
                }
            }
            HirPatternKind::EnumCase { tag, args, .. } => {
                for (i, sub) in args.iter().enumerate() {
                    self.bind_irrefutable_pattern(sub, place.clone().variant_payload(*tag, i));
                }
            }
            HirPatternKind::Literal(_) | HirPatternKind::Or(_) => {
                // Fallback: test refutable pattern and trap on mismatch.
                let bb_ok = self.b.new_block();
                let bb_fail = self.b.new_block();
                self.test_and_bind_pattern(pattern, place, bb_ok, bb_fail);
                self.b.switch_to_block(bb_fail);
                self.b.trap(crate::ir::TrapReason::Unreachable, span);
                self.b.switch_to_block(bb_ok);
            }
        }
    }

    /// Tests whether `place` matches `pattern`; if so, binds all pattern variables and
    /// jumps to `on_match`, otherwise jumps to `on_fail`.
    pub fn test_and_bind_pattern(
        &mut self,
        pattern: &HirPattern,
        place: Place,
        on_match: BlockId,
        on_fail: BlockId,
    ) {
        let span = pattern.span;
        match &pattern.kind {
            HirPatternKind::Wildcard | HirPatternKind::Error => {
                self.b.goto(on_match, span);
            }
            HirPatternKind::Binding(local_id) => {
                let mty = self.lower_ty(&pattern.ty);
                let tmp = self.read_projected_place(place, mty, None, span);
                self.init_local(*local_id, Operand::move_local(tmp), span);
                self.b.goto(on_match, span);
            }
            HirPatternKind::Literal(lit) => {
                self.test_literal_pattern(lit, &pattern.ty, place, on_match, on_fail, span);
            }
            HirPatternKind::Tuple(sub_pats) => {
                for (i, sub) in sub_pats.iter().enumerate() {
                    let next_bb = if i + 1 == sub_pats.len() {
                        on_match
                    } else {
                        self.b.new_block()
                    };
                    self.test_and_bind_pattern(sub, place.clone().field(i), next_bb, on_fail);
                    if i + 1 < sub_pats.len() {
                        self.b.switch_to_block(next_bb);
                    }
                }
                if sub_pats.is_empty() {
                    self.b.goto(on_match, span);
                }
            }
            HirPatternKind::EnumCase { tag, args, .. } => {
                let discr = self
                    .b
                    .new_temp(MirType::i64(), Some("pat_tag".into()), span);
                self.b
                    .assign(discr, Rvalue::Discriminant(place.clone()), span);
                if args.is_empty() {
                    self.b.switch_int(
                        Operand::move_local(discr),
                        vec![(i128::from(*tag), on_match)],
                        on_fail,
                        span,
                    );
                } else {
                    let bb_payload = self.b.new_block();
                    self.b.switch_int(
                        Operand::move_local(discr),
                        vec![(i128::from(*tag), bb_payload)],
                        on_fail,
                        span,
                    );
                    self.b.switch_to_block(bb_payload);
                    for (i, sub) in args.iter().enumerate() {
                        let next_bb = if i + 1 == args.len() {
                            on_match
                        } else {
                            self.b.new_block()
                        };
                        self.test_and_bind_pattern(
                            sub,
                            place.clone().variant_payload(*tag, i),
                            next_bb,
                            on_fail,
                        );
                        if i + 1 < args.len() {
                            self.b.switch_to_block(next_bb);
                        }
                    }
                }
            }
            HirPatternKind::Or(alts) => {
                if alts.is_empty() {
                    self.b.goto(on_fail, span);
                    return;
                }
                for (i, alt) in alts.iter().enumerate() {
                    let next_try = if i + 1 == alts.len() {
                        on_fail
                    } else {
                        self.b.new_block()
                    };
                    self.test_and_bind_pattern(alt, place.clone(), on_match, next_try);
                    if i + 1 < alts.len() {
                        self.b.switch_to_block(next_try);
                    }
                }
            }
        }
    }

    pub(super) fn test_literal_pattern(
        &mut self,
        lit: &HirPatLiteral,
        pat_ty: &Ty,
        place: Place,
        on_match: BlockId,
        on_fail: BlockId,
        span: Span,
    ) {
        match lit {
            HirPatLiteral::Int(val) => {
                self.b
                    .switch_int(Operand::Copy(place), vec![(*val, on_match)], on_fail, span);
            }
            HirPatLiteral::Bool(b) => {
                self.b.switch_int(
                    Operand::Copy(place),
                    vec![(i128::from(u8::from(*b)), on_match)],
                    on_fail,
                    span,
                );
            }
            HirPatLiteral::FloatBits(bits) => {
                let cmp = self.b.new_temp(MirType::Bool, None, span);
                self.b.assign(
                    cmp,
                    Rvalue::BinaryOp {
                        op: BinaryOp::Eq,
                        lhs: Operand::Copy(place),
                        rhs: Operand::Const(MirConst::Float64(*bits)),
                    },
                    span,
                );
                self.b
                    .switch_int(Operand::move_local(cmp), vec![(1, on_match)], on_fail, span);
            }
            HirPatLiteral::String(s) => {
                let lit_tmp = self.b.new_temp(MirType::String, None, span);
                self.b
                    .assign(lit_tmp, Rvalue::Use(Operand::const_str(s.clone())), span);
                let eq = self.b.new_temp(MirType::Bool, None, span);
                self.emit_runtime_call(
                    symbols::RT_STRING_EQ,
                    vec![Operand::Copy(place), Operand::move_local(lit_tmp)],
                    Some(Place::local(eq)),
                    span,
                );
                self.b
                    .switch_int(Operand::move_local(eq), vec![(1, on_match)], on_fail, span);
            }
            HirPatLiteral::Nil => {
                let _ = pat_ty;
                let discr = self.b.new_temp(MirType::i64(), None, span);
                self.b.assign(discr, Rvalue::Discriminant(place), span);
                self.b.switch_int(
                    Operand::move_local(discr),
                    vec![(i128::from(OPT_NONE_TAG), on_match)],
                    on_fail,
                    span,
                );
            }
        }
    }

    /// Evaluates a list of `if` / `guard` / `while` conditions sequentially,
    /// jumping to `on_all_true` if every condition succeeds, or `on_fail` on the first failure.
    pub fn lower_conditions(
        &mut self,
        conditions: &[HirCondition],
        on_all_true: BlockId,
        on_fail: BlockId,
        span: Span,
    ) {
        if conditions.is_empty() {
            self.b.goto(on_all_true, span);
            return;
        }
        for (i, cond) in conditions.iter().enumerate() {
            if !self.is_live() {
                return;
            }
            let next_bb = if i + 1 == conditions.len() {
                on_all_true
            } else {
                self.b.new_block()
            };
            match cond {
                HirCondition::Expr(e) => {
                    let val = self.lower_expr(e);
                    if self.is_live() {
                        self.b.switch_int(val, vec![(1, next_bb)], on_fail, e.span);
                    }
                }
                HirCondition::Let { local, value } => {
                    let opt_val = self.lower_expr(value);
                    if !self.is_live() {
                        return;
                    }
                    let opt_mty = self.lower_ty(&value.ty);
                    let opt_tmp =
                        self.b
                            .new_temp(opt_mty.clone(), Some("cond_opt".into()), value.span);
                    self.b.assign(opt_tmp, Rvalue::Use(opt_val), value.span);
                    let discr = self.b.new_temp(MirType::i64(), None, value.span);
                    self.b.assign(
                        discr,
                        Rvalue::Discriminant(Place::local(opt_tmp)),
                        value.span,
                    );
                    let bb_some = self.b.new_block();
                    let bb_none = if opt_mty.needs_arc(&self.ctx.module) {
                        self.b.new_block()
                    } else {
                        on_fail
                    };
                    self.b.switch_int(
                        Operand::move_local(discr),
                        vec![(i128::from(OPT_SOME_TAG), bb_some)],
                        bb_none,
                        value.span,
                    );
                    if bb_none != on_fail {
                        self.b.switch_to_block(bb_none);
                        self.release_snapshot(opt_tmp, &opt_mty, value.span);
                        self.b.goto(on_fail, value.span);
                    }
                    self.b.switch_to_block(bb_some);
                    let inner_ty = match self.resolve_ty(&value.ty) {
                        Ty::Optional(inner) => *inner,
                        other => other,
                    };
                    let inner_mty = self.ctx.lower_ty(&inner_ty);
                    let mut payload =
                        self.take_payload(opt_tmp, OPT_SOME_TAG, inner_mty, value.span);
                    if let Some(expected @ Ty::Existential { .. }) =
                        self.local_tys.get(local).cloned()
                    {
                        payload =
                            self.coerce_to_expected(payload, &inner_ty, &expected, value.span);
                    }
                    self.init_local(*local, payload, value.span);
                    self.b.goto(next_bb, value.span);
                }
                HirCondition::Case { pattern, value } => {
                    let subj_val = self.lower_expr(value);
                    if !self.is_live() {
                        return;
                    }
                    let subj_mty = self.lower_ty(&value.ty);
                    let managed = subj_mty.needs_arc(&self.ctx.module);
                    let subj_tmp = self
                        .b
                        .new_temp(subj_mty, Some("case_subj".into()), value.span);
                    self.b.assign(subj_tmp, Rvalue::Use(subj_val), value.span);
                    // Only the bindings escape a successful guard, never
                    // the whole subject (which can own ignored fields).
                    if managed {
                        let matched = self.b.new_block();
                        let failed = self.b.new_block();
                        self.test_and_bind_pattern(
                            pattern,
                            Place::local(subj_tmp),
                            matched,
                            failed,
                        );
                        for (edge, target) in [(matched, next_bb), (failed, on_fail)] {
                            self.b.switch_to_block(edge);
                            self.b.storage_dead(subj_tmp, value.span);
                            self.b.goto(target, value.span);
                        }
                    } else {
                        self.test_and_bind_pattern(
                            pattern,
                            Place::local(subj_tmp),
                            next_bb,
                            on_fail,
                        );
                    }
                }
            }
            if i + 1 < conditions.len() {
                self.b.switch_to_block(next_bb);
            }
        }
    }

    /// Lowers a `match subject { arms... }` expression into a decision chain of
    /// `Discriminant` + `SwitchInt` + `VariantPayload` projections.
    pub fn lower_match(
        &mut self,
        subject: &finch_sema::HirExpr,
        arms: &[HirMatchArm],
        result_ty: &Ty,
        span: Span,
    ) -> Operand {
        let subj_op = self.lower_expr(subject);
        if !self.is_live() {
            return Operand::const_void();
        }
        let subj_resolved = self.resolve_ty(&subject.ty);
        let subj_mty = self.ctx.lower_ty(&subj_resolved);
        let subj_local = self
            .b
            .new_temp(subj_mty, Some("match_subj".into()), subject.span);
        self.b
            .assign(subj_local, Rvalue::Use(subj_op), subject.span);

        // Matching an uninhabited `Never` with 0 arms is statically unreachable.
        if arms.is_empty() || subj_resolved.is_never() {
            self.b.terminate(TerminatorKind::Unreachable, span);
            return Operand::const_void();
        }

        let res_mty = self.lower_ty(result_ty);
        let res_local = if res_mty.is_void() {
            None
        } else {
            Some(self.b.new_temp(res_mty, Some("match_res".into()), span))
        };

        let bb_join = self.b.new_block();
        let mut any_reaches_join = false;

        let match_depth = self.binding_depth();
        self.track_binding(subj_local);
        let arm_depth = self.binding_depth();
        for (i, arm) in arms.iter().enumerate() {
            let bb_arm_body = self.b.new_block();
            let bb_next_arm = self.b.new_block();

            self.test_and_bind_pattern(
                &arm.pattern,
                Place::local(subj_local),
                bb_arm_body,
                bb_next_arm,
            );

            self.b.switch_to_block(bb_arm_body);
            if let Some(guard) = &arm.guard {
                let gval = self.lower_expr(guard);
                if self.is_live() {
                    let bb_guarded = self.b.new_block();
                    self.b
                        .switch_int(gval, vec![(1, bb_guarded)], bb_next_arm, guard.span);
                    self.b.switch_to_block(bb_guarded);
                }
            }

            if self.is_live() {
                let body_val = self.lower_expr(&arm.body);
                if self.is_live() {
                    if let Some(rl) = res_local {
                        self.b.assign(rl, Rvalue::Use(body_val), arm.span);
                    }
                    self.end_bindings_on_edge(arm_depth, arm.span);
                    self.b.goto(bb_join, arm.span);
                    any_reaches_join = true;
                }
            }

            self.b.switch_to_block(bb_next_arm);
            self.leave_bindings(arm_depth, arm.span);
            if i + 1 == arms.len() {
                // Exhaustive match fallback (statistically unreachable per exhaustiveness checker).
                self.b.terminate(TerminatorKind::Unreachable, span);
            }
        }

        self.b.switch_to_block(bb_join);
        self.leave_bindings(match_depth, span);
        if !any_reaches_join {
            self.b.terminate(TerminatorKind::Unreachable, span);
            return Operand::const_void();
        }

        match res_local {
            Some(rl) => Operand::move_local(rl),
            None => Operand::const_void(),
        }
    }
}
