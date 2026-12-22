//! Fold constant expressions for module bindings and default arguments.
//! The dependency walk in `bindings` prepares values before they are read.

use std::collections::BTreeMap;

use finch_diagnostics::{Diagnostic, DiagnosticBag};
use finch_syntax::ast::{BinaryOp, Expr, ExprKind, UnaryOp};

use super::{check_standalone_expr, integer_limit};
use crate::collect::SemaContext;
use crate::hir::{ConstValue, FuncKind};
use crate::ids::{DefId, ModuleId, WellKnown};
use crate::resolve::match_call_labels;
use crate::ty::{IntKind, TupleFieldTy, Ty};

mod bindings;
mod equality;

pub(super) fn eval_all_module_lets_and_defaults(
    ctx: &mut SemaContext,
    bag: &mut DiagnosticBag,
) -> BTreeMap<ModuleId, Vec<DefId>> {
    let order = bindings::evaluate(ctx, bag);

    // Check defaults where they are declared, even if no caller omits them.
    let f_ids: Vec<DefId> = ctx
        .funcs
        .values()
        .filter(|f| {
            // The memberwise initializer reuses field expressions. They are
            // checked in the declaring type and evaluated once per instance,
            // including mutable collections such as an actor's empty mailbox.
            f.def_id.raw() >= WellKnown::FIRST_USER_DEF
                && !matches!(
                    f.kind,
                    FuncKind::SynthesizedCopy | FuncKind::SynthesizedInit
                )
        })
        .map(|f| f.def_id)
        .collect();
    for f_id in f_ids {
        let sig = ctx.funcs[&f_id].clone();
        let mut new_consts = Vec::new();
        for (idx, p) in sig.params.iter().enumerate() {
            if let Some(expr) = &p.default_expr {
                match eval_const_expr(ctx, sig.module_id, expr, Some(&p.ty)) {
                    Ok(cv) => {
                        // A constant can still have the wrong type. Check in the
                        // declaring module, before a caller can shadow its names.
                        check_standalone_expr(ctx, sig.module_id, expr, Some(&p.ty), bag);
                        new_consts.push((idx, Some(cv)));
                    }
                    Err(msg) => {
                        bag.emit(
                            Diagnostic::error(format!(
                                "default argument for parameter `{}` must be a compile-time constant: {msg}",
                                p.int_name
                            ))
                            .with_code("E0301")
                            .with_primary_label(expr.span, msg)
                            .with_help("make the parameter required, or add a second function that supplies the value"),
                        );
                        new_consts.push((idx, None));
                    }
                }
            }
        }
        if let Some(fmut) = ctx.funcs.get_mut(&f_id) {
            for (idx, cv) in new_consts {
                fmut.params[idx].default_const = cv;
            }
        }
    }

    // Evaluate field defaults on structs and classes.
    let s_ids: Vec<DefId> = ctx.structs.keys().copied().collect();
    for sid in s_ids {
        let s = ctx.structs[&sid].clone();
        let mut updates = Vec::new();
        for (idx, f) in s.fields.iter().enumerate() {
            if let Some(expr) = &f.default_expr {
                match eval_const_expr(ctx, s.module_id, expr, Some(&f.ty)) {
                    Ok(cv) => updates.push((idx, Some(cv))),
                    Err(msg) => {
                        bag.emit(
                            Diagnostic::error(format!(
                                "default value for field `{}` must be a compile-time constant: {msg}",
                                f.name
                            ))
                            .with_code("E0301")
                            .with_primary_label(expr.span, msg)
                            .with_help("remove the default and pass the value when you build it, for example from a `static func`"),
                        );
                    }
                }
            }
        }
        if let Some(smut) = ctx.structs.get_mut(&sid) {
            for (idx, cv) in updates {
                smut.fields[idx].default_const = cv;
            }
        }
    }
    order
}

fn const_val_ty(cv: &ConstValue) -> Ty {
    match cv {
        ConstValue::Void => Ty::Void,
        ConstValue::Bool(_) => Ty::Bool,
        ConstValue::Int { kind, .. } => Ty::Int(*kind),
        ConstValue::FloatBits(_) => Ty::Float64,
        ConstValue::String(_) => Ty::String,
        ConstValue::Tuple(elems) => Ty::Tuple(
            elems
                .iter()
                .map(|e| TupleFieldTy {
                    label: None,
                    ty: const_val_ty(e),
                })
                .collect(),
        ),
        ConstValue::Nil => Ty::optional(Ty::Error),
        ConstValue::OptionalSome(value) => Ty::optional(const_val_ty(value)),
        ConstValue::EmptyArray => Ty::Array(Box::new(Ty::Error)),
        ConstValue::EmptyDict => Ty::Dict(Box::new(Ty::Error), Box::new(Ty::Error)),
        ConstValue::EnumUnit { enum_def, .. } => Ty::Enum {
            def: *enum_def,
            args: vec![],
        },
        ConstValue::ModuleAtomic { .. } => {
            Ty::well_known_opaque(WellKnown::Atomic, vec![Ty::int()])
        }
        ConstValue::ModuleService { state_ty } => {
            Ty::well_known_opaque(WellKnown::Service, vec![state_ty.clone()])
        }
    }
}

pub(super) fn integer_literal(
    kind: IntKind,
    magnitude: u128,
    negative: bool,
) -> Result<i128, String> {
    kind.literal_value(magnitude, negative).ok_or_else(|| {
        let sign = if negative { "-" } else { "" };
        format!("integer literal `{sign}{magnitude}` overflows `{kind}`")
    })
}

/// Evaluate a constant using previously resolved module bindings.
/// A use of a binding never re-enters evaluation of its initializer.
pub fn eval_const_expr(
    ctx: &mut SemaContext,
    mid: ModuleId,
    expr: &Expr,
    expected: Option<&Ty>,
) -> Result<ConstValue, String> {
    let target_int_kind = match expected {
        Some(Ty::Int(k)) => *k,
        _ => IntKind::Int,
    };

    match &expr.kind {
        ExprKind::Grouped(inner) => eval_const_expr(ctx, mid, inner, expected),
        ExprKind::FieldAccess { receiver, field } => {
            let (kind, value) = integer_limit(ctx, mid, receiver, field)
                .ok_or_else(|| "expression is not a compile-time constant".to_string())?;
            Ok(ConstValue::Int { kind, value })
        }
        ExprKind::IntLit { value, .. } => Ok(ConstValue::Int {
            kind: target_int_kind,
            value: integer_literal(target_int_kind, *value, false)?,
        }),
        ExprKind::FloatLit { raw } => {
            let clean = raw.replace('_', "");
            let val: f64 = clean
                .parse()
                .map_err(|_| format!("invalid float literal `{raw}`"))?;
            Ok(ConstValue::FloatBits(val.to_bits()))
        }
        ExprKind::BoolLit(b) => Ok(ConstValue::Bool(*b)),
        ExprKind::StringLit(s) => Ok(ConstValue::String(s.clone())),
        ExprKind::ArrayLit(elements)
            if elements.is_empty() && matches!(expected, Some(Ty::Array(_))) =>
        {
            Ok(ConstValue::EmptyArray)
        }
        ExprKind::DictLit(entries)
            if entries.is_empty() && matches!(expected, Some(Ty::Dict(..))) =>
        {
            Ok(ConstValue::EmptyDict)
        }
        ExprKind::NilLit => Ok(ConstValue::Nil),
        ExprKind::Tuple(elems) => {
            if elems.is_empty() {
                return Ok(ConstValue::Void);
            }
            let mut vals = Vec::with_capacity(elems.len());
            for (index, e) in elems.iter().enumerate() {
                let elem_ty = match expected {
                    Some(Ty::Tuple(fields)) => fields.get(index).map(|field| &field.ty),
                    _ => None,
                };
                vals.push(eval_const_expr(ctx, mid, &e.value, elem_ty)?);
            }
            Ok(ConstValue::Tuple(vals))
        }
        ExprKind::Ident(ident) => {
            let info = ctx
                .modules
                .get(&mid)
                .and_then(|m| m.values.get(&ident.name))
                .and_then(|id| ctx.module_lets.get(id))
                .ok_or_else(|| format!("non-constant identifier `{}`", ident.name))?;
            if info.is_var {
                return Err(format!(
                    "cannot reference mutable binding `{}` in a constant expression",
                    ident.name
                ));
            }
            info.const_val.clone().ok_or_else(|| {
                format!(
                    "binding `{}` does not have a compile-time constant value",
                    ident.name
                )
            })
        }
        ExprKind::Unary { op, operand } => {
            if *op == UnaryOp::Neg
                && let ExprKind::IntLit { value, .. } = operand.kind
            {
                let value = integer_literal(target_int_kind, value, true)?;
                return Ok(ConstValue::Int {
                    kind: target_int_kind,
                    value,
                });
            }
            let v = eval_const_expr(ctx, mid, operand, expected)?;
            match (op, v) {
                (UnaryOp::Neg, ConstValue::Int { kind, value }) => {
                    let neg = value.checked_neg().ok_or("integer overflow in negation")?;
                    if !kind.fits_i128(neg) {
                        return Err(format!("negation overflows `{kind}`"));
                    }
                    Ok(ConstValue::Int { kind, value: neg })
                }
                (UnaryOp::Neg, ConstValue::FloatBits(bits)) => {
                    Ok(ConstValue::FloatBits((-f64::from_bits(bits)).to_bits()))
                }
                (UnaryOp::Not, ConstValue::Bool(b)) => Ok(ConstValue::Bool(!b)),
                _ => Err("unsupported unary operator in constant expression".to_string()),
            }
        }
        ExprKind::Binary { op, lhs, rhs } => {
            let lv = eval_const_expr(ctx, mid, lhs, expected)?;
            // Mirror check_binary and check_comparison. The result of a
            // comparison is Bool, but its operands may be e.g. UInt8.
            let lhs_ty = const_val_ty(&lv);
            let rv = eval_const_expr(ctx, mid, rhs, Some(&lhs_ty))?;
            match (op, lv, rv) {
                (
                    BinaryOp::Add,
                    ConstValue::Int { kind, value: a },
                    ConstValue::Int { value: b, .. },
                ) => {
                    let sum = a.checked_add(b).ok_or("integer overflow in addition")?;
                    if !kind.fits_i128(sum) {
                        return Err(format!("constant addition overflows `{kind}`"));
                    }
                    Ok(ConstValue::Int { kind, value: sum })
                }
                (
                    BinaryOp::Sub,
                    ConstValue::Int { kind, value: a },
                    ConstValue::Int { value: b, .. },
                ) => {
                    let diff = a.checked_sub(b).ok_or("integer overflow in subtraction")?;
                    if !kind.fits_i128(diff) {
                        return Err(format!("constant subtraction overflows `{kind}`"));
                    }
                    Ok(ConstValue::Int { kind, value: diff })
                }
                (
                    BinaryOp::Mul,
                    ConstValue::Int { kind, value: a },
                    ConstValue::Int { value: b, .. },
                ) => {
                    let prod = a
                        .checked_mul(b)
                        .ok_or("integer overflow in multiplication")?;
                    if !kind.fits_i128(prod) {
                        return Err(format!("constant multiplication overflows `{kind}`"));
                    }
                    Ok(ConstValue::Int { kind, value: prod })
                }
                (
                    BinaryOp::Div,
                    ConstValue::Int { kind, value: a },
                    ConstValue::Int { value: b, .. },
                ) => {
                    if b == 0 {
                        return Err("division by zero in constant expression".to_string());
                    }
                    let q = a.checked_div(b).ok_or("integer overflow in division")?;
                    if !kind.fits_i128(q) {
                        return Err(format!("constant division overflows `{kind}`"));
                    }
                    Ok(ConstValue::Int { kind, value: q })
                }
                (
                    BinaryOp::Rem,
                    ConstValue::Int { kind, value: a },
                    ConstValue::Int { value: b, .. },
                ) => {
                    if b == 0 {
                        return Err("remainder by zero in constant expression".to_string());
                    }
                    // Finch checks the quotient for both / and %. It can
                    // overflow the operand width even when a % b is zero.
                    if kind.is_signed() && a == kind.min_i128() && b == -1 {
                        return Err(format!("constant remainder overflows `{kind}`"));
                    }
                    let r = a.checked_rem(b).ok_or("integer overflow in remainder")?;
                    Ok(ConstValue::Int { kind, value: r })
                }
                (
                    BinaryOp::WrapAdd,
                    ConstValue::Int { kind, value: a },
                    ConstValue::Int { value: b, .. },
                ) => Ok(ConstValue::Int {
                    kind,
                    value: kind.wrap_i128(a.wrapping_add(b)),
                }),
                (
                    BinaryOp::WrapSub,
                    ConstValue::Int { kind, value: a },
                    ConstValue::Int { value: b, .. },
                ) => Ok(ConstValue::Int {
                    kind,
                    value: kind.wrap_i128(a.wrapping_sub(b)),
                }),
                (
                    BinaryOp::WrapMul,
                    ConstValue::Int { kind, value: a },
                    ConstValue::Int { value: b, .. },
                ) => Ok(ConstValue::Int {
                    kind,
                    value: kind.wrap_i128(a.wrapping_mul(b)),
                }),
                (BinaryOp::And, ConstValue::Bool(a), ConstValue::Bool(b)) => {
                    Ok(ConstValue::Bool(a && b))
                }
                (BinaryOp::Or, ConstValue::Bool(a), ConstValue::Bool(b)) => {
                    Ok(ConstValue::Bool(a || b))
                }
                (BinaryOp::Eq | BinaryOp::Ne, a, b) => {
                    let same = equality::equals(ctx, &a, &b)?;
                    let result = if *op == BinaryOp::Eq { same } else { !same };
                    Ok(ConstValue::Bool(result))
                }
                _ => Err("unsupported binary operation in constant expression".to_string()),
            }
        }
        ExprKind::Call { callee, args, .. } => {
            if let ExprKind::Ident(name) = &callee.kind
                && let Some(kind) = IntKind::from_name(&name.name)
                && let [arg] = args.as_slice()
                && arg.label.is_none()
                && arg.move_span.is_none()
            {
                // An explicit conversion checks the result of its argument.
                // Its target must not narrow the arithmetic inside the call.
                let ConstValue::Int { value, .. } = eval_const_expr(ctx, mid, &arg.value, None)?
                else {
                    return Err("expected an integer constant".into());
                };
                if !kind.fits_i128(value) {
                    return Err(format!("integer conversion overflows `{kind}`"));
                }
                return Ok(ConstValue::Int { kind, value });
            }
            if let ExprKind::FieldAccess { receiver, field } = &callee.kind {
                let labels = args
                    .iter()
                    .map(|a| a.label.as_ref().map(|l| l.name.clone()))
                    .collect::<Vec<_>>();
                let op = ctx
                    .builtin_methods
                    .get("Int")
                    .into_iter()
                    .flatten()
                    .find_map(|id| {
                        let sig = ctx.funcs.get(id)?;
                        if field.name != sig.name || match_call_labels(sig, &labels).is_none() {
                            return None;
                        }
                        WellKnown::from_def_id(*id)
                    })
                    .ok_or("no matching constant integer method")?;
                let ConstValue::Int { kind, value } = eval_const_expr(ctx, mid, receiver, None)?
                else {
                    return Err("expected an integer receiver".into());
                };
                let argument = if let Some(arg) = args.first() {
                    let arg_kind = if op == WellKnown::IntSatPowMethod {
                        IntKind::UInt
                    } else {
                        kind
                    };
                    let ConstValue::Int {
                        kind: actual,
                        value,
                    } = eval_const_expr(ctx, mid, &arg.value, Some(&Ty::Int(arg_kind)))?
                    else {
                        return Err("expected an integer argument".into());
                    };
                    if actual != arg_kind || arg.move_span.is_some() {
                        return Err(format!("expected a constant `{arg_kind}` argument"));
                    }
                    value
                } else {
                    0
                };
                let value = crate::saturation::fold(op, kind, value, argument)?;
                return Ok(ConstValue::Int { kind, value });
            }
            // Permit `.some(const)` in optional defaults (e.g. `let label: String? = .some("guest")`)!
            if let ExprKind::ImplicitMember(m) = &callee.kind
                && m.name == "some"
                && args.len() == 1
            {
                let inner_exp = match expected {
                    Some(Ty::Optional(inner)) => Some(inner.as_ref()),
                    _ => None,
                };
                let value = eval_const_expr(ctx, mid, &args[0].value, inner_exp)?;
                return Ok(ConstValue::OptionalSome(Box::new(value)));
            }
            Err(
                "runtime function calls are not allowed in compile-time constant expressions"
                    .to_string(),
            )
        }
        ExprKind::ImplicitMember(m) if matches!(expected, Some(Ty::Enum { .. })) => {
            let Some(Ty::Enum { def, .. }) = expected else {
                return Err("a case needs a declared enum type".into());
            };
            let case = ctx
                .enums
                .get(def)
                .and_then(|info| info.cases.iter().find(|case| case.name == m.name))
                .ok_or_else(|| format!("no case {0} in {1}", m.name, ctx.def_name(*def)))?;
            if !case.payload.is_empty() {
                return Err(format!("case {} needs a payload", m.name));
            }
            Ok(ConstValue::EnumUnit {
                enum_def: *def,
                tag: case.tag,
            })
        }
        ExprKind::ImplicitMember(m) if m.name == "none" => Ok(ConstValue::Nil),
        _ => Err("expression is not a compile-time constant".to_string()),
    }
}
