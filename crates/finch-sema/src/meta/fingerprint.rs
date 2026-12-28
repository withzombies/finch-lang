//! A stable hash of the body of a generic function.
//!
//! A summary carries the template of such a function to other packages, so a
//! change of its body must reach them. Every statement, expression, pattern
//! and call target has a fixed tag byte that does not depend on the order of
//! the variants. Fields are taken apart by name and only spans are left out.
//! A new HIR node therefore does not compile until this file covers it.

use core::hash::{Hash, Hasher};

use finch_abi::fnv::{FNV1A64_BASIS, fnv1a64};
use finch_syntax::ast::{FormatConversion, FormatField, FormatSpec, Interpolation};

use crate::hir::{
    CallTarget, HirAssignTarget, HirBlock, HirClosureCapture, HirCondition, HirExpr, HirExprKind,
    HirFunction, HirLocal, HirMatchArm, HirParam, HirPattern, HirPatternKind, HirStmt, HirStmtKind,
    NumericConversion,
};

pub(super) struct Fnv1aHasher(u64);

impl Default for Fnv1aHasher {
    fn default() -> Self {
        Self(FNV1A64_BASIS)
    }
}

impl Hasher for Fnv1aHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        self.0 = fnv1a64(self.0, bytes);
    }

    fn write_u16(&mut self, i: u16) {
        self.write(&i.to_le_bytes());
    }

    fn write_u32(&mut self, i: u32) {
        self.write(&i.to_le_bytes());
    }

    fn write_u64(&mut self, i: u64) {
        self.write(&i.to_le_bytes());
    }

    fn write_u128(&mut self, i: u128) {
        self.write(&i.to_le_bytes());
    }

    fn write_usize(&mut self, i: usize) {
        self.write(&(i as u64).to_le_bytes());
    }

    fn write_i16(&mut self, i: i16) {
        self.write(&i.to_le_bytes());
    }

    fn write_i32(&mut self, i: i32) {
        self.write(&i.to_le_bytes());
    }

    fn write_i64(&mut self, i: i64) {
        self.write(&i.to_le_bytes());
    }

    fn write_i128(&mut self, i: i128) {
        self.write(&i.to_le_bytes());
    }

    fn write_isize(&mut self, i: isize) {
        self.write(&(i as i64).to_le_bytes());
    }
}

impl std::io::Write for Fnv1aHasher {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        Hasher::write(self, buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(super) fn fingerprint_func_body(f: &HirFunction) -> u64 {
    let mut h = Fnv1aHasher::default();
    hash_locals(&f.locals, &mut h);
    match &f.body {
        Some(body) => {
            1u8.hash(&mut h);
            hash_block(body, &[&f.locals], &mut h);
        }
        None => 0u8.hash(&mut h),
    }
    h.finish()
}

fn find_local<'a>(scopes: &[&'a [HirLocal]], id: crate::ids::LocalId) -> Option<&'a HirLocal> {
    scopes
        .iter()
        .rev()
        .find_map(|locals| locals.iter().find(|l| l.id == id))
}

fn hash_locals(locals: &[HirLocal], h: &mut Fnv1aHasher) {
    locals.len().hash(h);
    for l in locals {
        let HirLocal {
            id,
            is_temporary,
            name,
            ty,
            is_var,
            is_param,
            is_self,
            is_sending,
            is_par_let,
            par_let_propagates,
            needs_mutable_box,
            cell_rebindings,
            first_stores,
            span: _,
        } = l;
        id.hash(h);
        is_temporary.hash(h);
        name.hash(h);
        ty.hash(h);
        is_var.hash(h);
        is_param.hash(h);
        is_self.hash(h);
        is_sending.hash(h);
        is_par_let.hash(h);
        par_let_propagates.hash(h);
        needs_mutable_box.hash(h);
        cell_rebindings.as_ref().map(Vec::len).hash(h);
        first_stores.len().hash(h);
        for fs in first_stores {
            fs.certain.hash(h);
        }
    }
}

fn hash_params(params: &[HirParam], h: &mut Fnv1aHasher) {
    params.len().hash(h);
    for p in params {
        let HirParam {
            local_id,
            ext_label,
            int_name,
            ty,
            is_sending,
            move_origin,
            is_variadic,
            has_default,
            default_const,
            span: _,
        } = p;
        local_id.hash(h);
        ext_label.hash(h);
        int_name.hash(h);
        ty.hash(h);
        is_sending.hash(h);
        move_origin.is_some().hash(h);
        is_variadic.hash(h);
        has_default.hash(h);
        default_const.hash(h);
    }
}

fn hash_block(blk: &HirBlock, scopes: &[&[HirLocal]], h: &mut Fnv1aHasher) {
    let HirBlock {
        stmts,
        tail_expr,
        ty,
        span: _,
    } = blk;
    ty.hash(h);
    stmts.len().hash(h);
    for stmt in stmts {
        hash_stmt(stmt, scopes, h);
    }
    match tail_expr {
        Some(tail) => {
            1u8.hash(h);
            hash_expr(tail, scopes, h);
        }
        None => 0u8.hash(h),
    }
}

fn hash_stmt(stmt: &HirStmt, scopes: &[&[HirLocal]], h: &mut Fnv1aHasher) {
    let HirStmt { kind, span } = stmt;
    match kind {
        HirStmtKind::Let { pattern, init } => {
            0u8.hash(h);
            hash_pattern(pattern, h);
            hash_opt_expr(init.as_ref(), scopes, h);
        }
        HirStmtKind::Var { pattern, init } => {
            1u8.hash(h);
            hash_pattern(pattern, h);
            hash_opt_expr(init.as_ref(), scopes, h);
        }
        HirStmtKind::ParLet {
            local,
            init,
            propagates,
            propagate_span: _,
        } => {
            2u8.hash(h);
            local.hash(h);
            hash_expr(init, scopes, h);
            propagates.hash(h);
        }
        HirStmtKind::Assign { target, op, value } => {
            3u8.hash(h);
            hash_assign_target(target, *span, scopes, h);
            op.hash(h);
            hash_expr(value, scopes, h);
        }
        HirStmtKind::Return(opt) => {
            4u8.hash(h);
            hash_opt_expr(opt.as_ref(), scopes, h);
        }
        HirStmtKind::Guard {
            conditions,
            else_body,
        } => {
            5u8.hash(h);
            hash_conditions(conditions, scopes, h);
            hash_block(else_body, scopes, h);
        }
        HirStmtKind::While { conditions, body } => {
            6u8.hash(h);
            hash_conditions(conditions, scopes, h);
            hash_block(body, scopes, h);
        }
        HirStmtKind::For {
            pattern,
            iterable,
            iterable_conformance,
            cursor_ty,
            item_ty,
            body,
        } => {
            7u8.hash(h);
            hash_pattern(pattern, h);
            hash_expr(iterable, scopes, h);
            iterable_conformance.hash(h);
            cursor_ty.hash(h);
            item_ty.hash(h);
            hash_block(body, scopes, h);
        }
        HirStmtKind::Break => 8u8.hash(h),
        HirStmtKind::Continue => 9u8.hash(h),
        HirStmtKind::Expr(e) => {
            10u8.hash(h);
            hash_expr(e, scopes, h);
        }
    }
}

fn hash_assign_target(
    target: &HirAssignTarget,
    stmt_span: finch_diagnostics::Span,
    scopes: &[&[HirLocal]],
    h: &mut Fnv1aHasher,
) {
    match target {
        HirAssignTarget::Local(id) => {
            0u8.hash(h);
            id.hash(h);
            if let Some(loc) = find_local(scopes, *id) {
                loc.needs_new_cell(stmt_span).hash(h);
                loc.first_stores
                    .iter()
                    .find(|fs| fs.span == stmt_span)
                    .map(|fs| fs.certain)
                    .hash(h);
            }
        }
        HirAssignTarget::Field {
            receiver,
            field_index,
            field_name,
            name_span: _,
            is_class_field,
            is_weak,
        } => {
            1u8.hash(h);
            hash_expr(receiver, scopes, h);
            field_index.hash(h);
            field_name.hash(h);
            is_class_field.hash(h);
            is_weak.hash(h);
        }
        HirAssignTarget::Index {
            receiver,
            index,
            is_dict,
        } => {
            2u8.hash(h);
            hash_expr(receiver, scopes, h);
            hash_expr(index, scopes, h);
            is_dict.hash(h);
        }
        HirAssignTarget::Wildcard => 3u8.hash(h),
        HirAssignTarget::Tuple(parts) => {
            4u8.hash(h);
            parts.len().hash(h);
            for p in parts {
                hash_assign_target(p, stmt_span, scopes, h);
            }
        }
    }
}

fn hash_conditions(conds: &[HirCondition], scopes: &[&[HirLocal]], h: &mut Fnv1aHasher) {
    conds.len().hash(h);
    for c in conds {
        match c {
            HirCondition::Expr(_) => 0u8.hash(h),
            HirCondition::Case { pattern, .. } => {
                2u8.hash(h);
                hash_pattern(pattern, h);
            }
        }
        hash_expr(c.value(), scopes, h);
    }
}

fn hash_pattern(pat: &HirPattern, h: &mut Fnv1aHasher) {
    let HirPattern { kind, ty, span: _ } = pat;
    ty.hash(h);
    match kind {
        HirPatternKind::Wildcard => 0u8.hash(h),
        HirPatternKind::Binding(id) => {
            1u8.hash(h);
            id.hash(h);
        }
        HirPatternKind::Literal(lit) => {
            2u8.hash(h);
            lit.hash(h);
        }
        HirPatternKind::Tuple(parts) => {
            3u8.hash(h);
            parts.len().hash(h);
        }
        HirPatternKind::EnumCase {
            enum_def,
            tag,
            case_name,
            name_span: _,
            args,
        } => {
            4u8.hash(h);
            enum_def.hash(h);
            tag.hash(h);
            case_name.hash(h);
            args.len().hash(h);
        }
        HirPatternKind::Or(parts) => {
            5u8.hash(h);
            parts.len().hash(h);
        }
        HirPatternKind::Error => 6u8.hash(h),
    }
    // Each kind with parts has hashed its tag and their number above.
    for part in pat.children() {
        hash_pattern(part, h);
    }
}

fn hash_opt_expr(opt: Option<&HirExpr>, scopes: &[&[HirLocal]], h: &mut Fnv1aHasher) {
    match opt {
        Some(e) => {
            1u8.hash(h);
            hash_expr(e, scopes, h);
        }
        None => 0u8.hash(h),
    }
}

fn hash_call_target(target: &CallTarget, h: &mut Fnv1aHasher) {
    match target {
        CallTarget::Direct {
            def_id,
            static_receiver,
            type_args,
        } => {
            0u8.hash(h);
            def_id.hash(h);
            static_receiver.hash(h);
            type_args.hash(h);
        }
        CallTarget::TraitConformance {
            conformance,
            trait_def,
            method_def,
            static_receiver,
            type_args,
        } => {
            1u8.hash(h);
            conformance.hash(h);
            trait_def.hash(h);
            method_def.hash(h);
            static_receiver.hash(h);
            type_args.hash(h);
        }
        CallTarget::GenericTrait {
            trait_def,
            method_def,
            static_receiver,
            type_args,
        } => {
            2u8.hash(h);
            trait_def.hash(h);
            method_def.hash(h);
            static_receiver.hash(h);
            type_args.hash(h);
        }
        CallTarget::ExistentialWitness {
            trait_def,
            method_def,
        } => {
            3u8.hash(h);
            trait_def.hash(h);
            method_def.hash(h);
        }
        CallTarget::StructInit {
            struct_def,
            type_args,
            supplied_fields,
        } => {
            4u8.hash(h);
            struct_def.hash(h);
            type_args.hash(h);
            supplied_fields.hash(h);
        }
        CallTarget::ClassInit {
            class_def,
            type_args,
            supplied_fields,
        } => {
            5u8.hash(h);
            class_def.hash(h);
            type_args.hash(h);
            supplied_fields.hash(h);
        }
        CallTarget::StructCopy {
            struct_def,
            supplied_fields,
        } => {
            6u8.hash(h);
            struct_def.hash(h);
            supplied_fields.hash(h);
        }
        CallTarget::EnumVariant { enum_def, tag } => {
            7u8.hash(h);
            enum_def.hash(h);
            tag.hash(h);
        }
        CallTarget::NumericConversion(policy) => {
            8u8.hash(h);
            match policy {
                NumericConversion::Checked => 0u8.hash(h),
                NumericConversion::Exact => 1u8.hash(h),
                NumericConversion::Truncating => 2u8.hash(h),
            }
        }
        CallTarget::Indirect => 9u8.hash(h),
        CallTarget::ExternalFfi {
            module_id,
            c_symbol,
            is_blocking,
        } => {
            10u8.hash(h);
            module_id.hash(h);
            c_symbol.hash(h);
            is_blocking.hash(h);
        }
        CallTarget::Error => 11u8.hash(h),
    }
}

fn hash_format_spec(spec: &FormatSpec, h: &mut Fnv1aHasher) {
    let FormatSpec {
        colon,
        fill,
        align,
        sign,
        alternate,
        zero,
        group,
        decimal_point,
        kind,
    } = spec;
    colon.is_some().hash(h);
    fill.as_ref().map(|(s, _)| s.as_str()).hash(h);
    align.map(|(c, _)| c).hash(h);
    sign.map(|(c, _)| c).hash(h);
    alternate.is_some().hash(h);
    zero.is_some().hash(h);
    group.map(|(c, _)| c).hash(h);
    decimal_point.is_some().hash(h);
    kind.map(|(c, _)| c).hash(h);
}

fn hash_expr(expr: &HirExpr, scopes: &[&[HirLocal]], h: &mut Fnv1aHasher) {
    let HirExpr { kind, ty, span: _ } = expr;
    ty.hash(h);
    match kind {
        HirExprKind::IntLit { value, kind } => {
            0u8.hash(h);
            value.hash(h);
            kind.hash(h);
        }
        HirExprKind::FloatLit(v) => {
            1u8.hash(h);
            v.to_bits().hash(h);
        }
        HirExprKind::BoolLit(b) => {
            2u8.hash(h);
            b.hash(h);
        }
        HirExprKind::IsQuiet(_) => 32u8.hash(h),
        HirExprKind::Change { number, step } => {
            33u8.hash(h);
            (number, step).hash(h);
        }
        HirExprKind::NilLit => 3u8.hash(h),
        HirExprKind::Constant(value) => {
            31u8.hash(h);
            value.hash(h);
        }
        HirExprKind::StringLit(s) => {
            4u8.hash(h);
            s.hash(h);
        }
        HirExprKind::InterpolatedString(parts) => {
            5u8.hash(h);
            parts.len().hash(h);
            for p in parts {
                match p {
                    Interpolation::Literal(s) => {
                        0u8.hash(h);
                        s.hash(h);
                    }
                    Interpolation::Formatted(field) => {
                        1u8.hash(h);
                        let FormatField {
                            span: _,
                            value,
                            label,
                            conversion,
                            spec,
                            width,
                            precision,
                        } = field.as_ref();
                        hash_expr(value, scopes, h);
                        label.as_ref().map(|(s, _)| s.as_str()).hash(h);
                        match conversion.map(|(c, _)| c) {
                            None => 0u8.hash(h),
                            Some(FormatConversion::Display) => 1u8.hash(h),
                            Some(FormatConversion::Debug) => 2u8.hash(h),
                        }
                        hash_format_spec(spec, h);
                        hash_opt_expr(width.as_deref(), scopes, h);
                        hash_opt_expr(precision.as_deref(), scopes, h);
                    }
                }
            }
        }
        HirExprKind::Local(id) => {
            6u8.hash(h);
            id.hash(h);
        }
        HirExprKind::Move {
            local,
            marker: _,
            aliases,
        } => {
            7u8.hash(h);
            local.hash(h);
            aliases.hash(h);
        }
        HirExprKind::ModuleLet(def) => {
            8u8.hash(h);
            def.hash(h);
        }
        HirExprKind::FuncRef {
            def_id,
            receiver,
            type_args,
        } => {
            9u8.hash(h);
            def_id.hash(h);
            hash_opt_expr(receiver.as_deref(), scopes, h);
            type_args.hash(h);
        }
        HirExprKind::Tuple(items) => {
            10u8.hash(h);
            items.len().hash(h);
            for item in items {
                hash_expr(item, scopes, h);
            }
        }
        HirExprKind::ArrayLit(items) => {
            11u8.hash(h);
            items.len().hash(h);
            for item in items {
                hash_expr(item, scopes, h);
            }
        }
        HirExprKind::DictLit(entries) => {
            12u8.hash(h);
            entries.len().hash(h);
            for (k, v) in entries {
                hash_expr(k, scopes, h);
                hash_expr(v, scopes, h);
            }
        }
        HirExprKind::Unary { op, operand } => {
            13u8.hash(h);
            op.hash(h);
            hash_expr(operand, scopes, h);
        }
        HirExprKind::Binary { op, lhs, rhs } => {
            14u8.hash(h);
            op.hash(h);
            hash_expr(lhs, scopes, h);
            hash_expr(rhs, scopes, h);
        }
        HirExprKind::FieldAccess {
            receiver,
            field_index,
            field_name,
            name_span: _,
            builtin,
            is_class_field,
            is_weak,
        } => {
            15u8.hash(h);
            hash_expr(receiver, scopes, h);
            field_index.hash(h);
            field_name.hash(h);
            builtin.hash(h);
            is_class_field.hash(h);
            is_weak.hash(h);
        }
        HirExprKind::ComputedPropAccess {
            receiver,
            prop_def,
            name_span: _,
        } => {
            16u8.hash(h);
            hash_expr(receiver, scopes, h);
            prop_def.hash(h);
        }
        HirExprKind::TupleIndex { receiver, index } => {
            17u8.hash(h);
            hash_expr(receiver, scopes, h);
            index.hash(h);
        }
        HirExprKind::Call {
            callee,
            receiver,
            target,
            args,
            names: _,
        } => {
            18u8.hash(h);
            hash_opt_expr(callee.as_deref(), scopes, h);
            hash_opt_expr(receiver.as_deref(), scopes, h);
            hash_call_target(target, h);
            args.len().hash(h);
            for a in args {
                hash_expr(a, scopes, h);
            }
        }
        HirExprKind::Index {
            receiver,
            index,
            is_dict,
        } => {
            19u8.hash(h);
            hash_expr(receiver, scopes, h);
            hash_expr(index, scopes, h);
            is_dict.hash(h);
        }
        HirExprKind::Propagate(inner) => {
            20u8.hash(h);
            hash_expr(inner, scopes, h);
        }
        HirExprKind::ForceUnwrap(inner) => {
            21u8.hash(h);
            hash_expr(inner, scopes, h);
        }
        HirExprKind::EnumUnit {
            enum_def,
            tag,
            name_span: _,
        } => {
            22u8.hash(h);
            enum_def.hash(h);
            tag.hash(h);
        }
        HirExprKind::ConvertFunction(inner) => {
            23u8.hash(h);
            hash_expr(inner, scopes, h);
        }
        HirExprKind::BoxExistential { inner, conformance } => {
            24u8.hash(h);
            hash_expr(inner, scopes, h);
            conformance.hash(h);
        }
        HirExprKind::Closure {
            id,
            params,
            ret_ty,
            locals,
            captures,
            body,
            escapes,
            crosses_task,
            forced_par_joins,
        } => {
            25u8.hash(h);
            id.hash(h);
            hash_params(params, h);
            ret_ty.hash(h);
            hash_locals(locals, h);
            captures.len().hash(h);
            for cap in captures {
                let HirClosureCapture {
                    local,
                    name,
                    ty,
                    mode,
                    is_mutated,
                    is_consumed,
                    transfer_aliases,
                    span: _,
                } = cap;
                local.hash(h);
                name.hash(h);
                ty.hash(h);
                mode.hash(h);
                is_mutated.hash(h);
                is_consumed.hash(h);
                transfer_aliases.hash(h);
            }
            let mut nested_scopes = Vec::with_capacity(scopes.len() + 1);
            nested_scopes.extend_from_slice(scopes);
            nested_scopes.push(locals.as_slice());
            hash_block(body, &nested_scopes, h);
            escapes.hash(h);
            crosses_task.hash(h);
            forced_par_joins.hash(h);
        }
        HirExprKind::Block(blk) => {
            26u8.hash(h);
            hash_block(blk, scopes, h);
        }
        HirExprKind::If {
            conditions,
            then_branch,
            else_branch,
        } => {
            27u8.hash(h);
            hash_conditions(conditions, scopes, h);
            hash_block(then_branch, scopes, h);
            hash_opt_expr(else_branch.as_deref(), scopes, h);
        }
        HirExprKind::Match { subject, arms } => {
            28u8.hash(h);
            hash_expr(subject, scopes, h);
            arms.len().hash(h);
            for arm in arms {
                let HirMatchArm {
                    pattern,
                    guard,
                    body,
                    span: _,
                } = arm;
                hash_pattern(pattern, h);
                hash_opt_expr(guard.as_ref(), scopes, h);
                hash_expr(body, scopes, h);
            }
        }
        HirExprKind::Check { kind, expr, source } => {
            29u8.hash(h);
            kind.hash(h);
            hash_expr(expr, scopes, h);
            source.text.hash(h);
        }
        HirExprKind::Error => 30u8.hash(h),
    }
}
