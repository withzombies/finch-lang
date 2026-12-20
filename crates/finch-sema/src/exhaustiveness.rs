//! Maranget pattern usefulness matrix exhaustiveness & reachability checker
//! (`guide/src/enums-and-matching.md`, `guide/src/error-handling.md`, `guide/src/actors-locks-and-cleanup.md#module-level-state-rules`).
//!
//! Handles nested enums (`Result<User?, E>`), 0-case `Never`, tuples, booleans,
//! `|` or-patterns, literals (open domains), guards, and reports concrete missing
//! witness patterns such as `.stale(_, _)` or `.err(.outcomeUnknown)`.

use std::collections::HashMap;

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span};

use crate::collect::SemaContext;
use crate::hir::{HirMatchArm, HirPatLiteral, HirPattern, HirPatternKind};
use crate::ids::{DefId, WellKnown};
use crate::ty::Ty;

/// Constructor in the Maranget pattern space.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Ctor {
    /// Enum case constructor `(enum_def, tag, case_name, arity)`.
    EnumCase {
        enum_def: DefId,
        tag: u32,
        name: String,
        arity: usize,
    },
    /// Tuple constructor of fixed arity.
    Tuple(usize),
    /// Boolean constructor (`true` or `false`).
    Bool(bool),
    /// Open-domain scalar literal (`Int`, `Float64`, `String`).
    Literal(HirPatLiteral),
    /// Placeholder representing an uncovered value in an infinite/open domain.
    OpenWildcard,
}

/// Simplified internal pattern node for matrix operations.
#[derive(Debug, Clone)]
enum Pat {
    Wild,
    Ctor(Ctor, Vec<Pat>),
    Or(Vec<Pat>),
}

/// Checks a typed `match` expression for unreachable arms and missing cases.
pub fn check_match_exhaustiveness(
    ctx: &SemaContext,
    subject_ty: &Ty,
    arms: &[HirMatchArm],
    match_span: Span,
    bag: &mut DiagnosticBag,
) {
    if subject_ty.is_error() {
        return;
    }

    let mut matrix: Vec<Vec<Pat>> = Vec::new();

    for arm in arms {
        let Some(pat) = lower_pat(&arm.pattern, subject_ty, ctx) else {
            return;
        };
        let row = vec![pat.clone()];

        // Check if this arm is reachable given previous unguarded arms.
        if !is_useful(ctx, &matrix, &row, std::slice::from_ref(subject_ty)) {
            bag.emit(
                Diagnostic::error("unreachable match arm")
                    .with_code("E0310")
                    .with_primary_label(
                        arm.span,
                        "this arm can never be matched because earlier arms cover it",
                    ),
            );
        }

        // Guarded arms cannot guarantee coverage because the guard may evaluate to `false`.
        if arm.guard.is_none() {
            push_expanded_rows(&mut matrix, row);
        }
    }

    // Check exhaustiveness by testing whether a wildcard row `_` is still useful!
    if let Some(witnesses) =
        find_witness(ctx, &matrix, &[Pat::Wild], std::slice::from_ref(subject_ty))
    {
        let rendered = witnesses
            .first()
            .map(render_witness)
            .unwrap_or_else(|| "_".to_string());
        bag.emit(
            Diagnostic::error(format!(
                "non-exhaustive `match` on `{}`: missing pattern `{rendered}`",
                ctx.display_ty(subject_ty)
            ))
            .with_code("E0311")
            .with_primary_label(match_span, format!("missing case `{rendered}`")),
        );
    }
}

/// Patterns with arity errors still have HIR so the arm body can be
/// checked. They cannot be compared for coverage: specializing a row must
/// produce exactly one type for every subpattern, including nested ones.
fn lower_pat(p: &HirPattern, ty: &Ty, ctx: &SemaContext) -> Option<Pat> {
    let (ctor, args) = match &p.kind {
        HirPatternKind::Wildcard | HirPatternKind::Binding(_) => return Some(Pat::Wild),
        HirPatternKind::Error => return None,
        HirPatternKind::Or(alts) => {
            let alts = alts
                .iter()
                .map(|a| lower_pat(a, ty, ctx))
                .collect::<Option<_>>()?;
            return Some(Pat::Or(alts));
        }
        HirPatternKind::Tuple(elems) => (Ctor::Tuple(elems.len()), elems),
        HirPatternKind::Literal(lit) => {
            let ctor = match lit {
                HirPatLiteral::Bool(b) => Ctor::Bool(*b),
                // Match uses IEEE equality. Both zeros cover the same inputs,
                // even though the sign bit remains observable on the value.
                HirPatLiteral::FloatBits(bits) if f64::from_bits(*bits) == 0.0 => {
                    Ctor::Literal(HirPatLiteral::FloatBits(0))
                }
                HirPatLiteral::Nil => Ctor::EnumCase {
                    enum_def: WellKnown::Optional.def_id(),
                    tag: 0,
                    name: "none".to_owned(),
                    arity: 0,
                },
                other => Ctor::Literal(other.clone()),
            };
            return Some(Pat::Ctor(ctor, vec![]));
        }
        HirPatternKind::EnumCase {
            enum_def,
            tag,
            case_name,
            args,
        } => (
            Ctor::EnumCase {
                enum_def: *enum_def,
                tag: *tag,
                name: case_name.clone(),
                arity: args.len(),
            },
            args,
        ),
    };
    let fields = ctor_sub_tys(ctx, ty, &ctor);
    if args.len() != fields.len() {
        return None;
    }
    let children = args
        .iter()
        .zip(&fields)
        .map(|(arg, field)| lower_pat(arg, field, ctx))
        .collect::<Option<_>>()?;
    Some(Pat::Ctor(ctor, children))
}

fn push_expanded_rows(matrix: &mut Vec<Vec<Pat>>, row: Vec<Pat>) {
    if let Some((first, rest)) = row.split_first()
        && let Pat::Or(alts) = first
    {
        for alt in alts {
            let mut r = Vec::with_capacity(row.len());
            r.push(alt.clone());
            r.extend_from_slice(rest);
            push_expanded_rows(matrix, r);
        }
        return;
    }
    matrix.push(row);
}

/// Returns all constructors of a closed type `ty`, or `None` if `ty` is an open domain.
fn all_constructors(ctx: &SemaContext, ty: &Ty) -> Option<Vec<(Ctor, Vec<Ty>)>> {
    match ty {
        Ty::Never => Some(Vec::new()), // 0-case empty enum!
        Ty::Void => Some(vec![(Ctor::Tuple(0), vec![])]),
        Ty::Bool => Some(vec![
            (Ctor::Bool(true), vec![]),
            (Ctor::Bool(false), vec![]),
        ]),
        Ty::Tuple(fields) => Some(vec![(
            Ctor::Tuple(fields.len()),
            fields.iter().map(|f| f.ty.clone()).collect(),
        )]),
        Ty::Optional(inner) => Some(vec![
            (
                Ctor::EnumCase {
                    enum_def: WellKnown::Optional.def_id(),
                    tag: 0,
                    name: "none".to_string(),
                    arity: 0,
                },
                vec![],
            ),
            (
                Ctor::EnumCase {
                    enum_def: WellKnown::Optional.def_id(),
                    tag: 1,
                    name: "some".to_string(),
                    arity: 1,
                },
                vec![(**inner).clone()],
            ),
        ]),
        Ty::Result { ok, err } => Some(vec![
            (
                Ctor::EnumCase {
                    enum_def: WellKnown::Result.def_id(),
                    tag: 0,
                    name: "ok".to_string(),
                    arity: 1,
                },
                vec![(**ok).clone()],
            ),
            (
                Ctor::EnumCase {
                    enum_def: WellKnown::Result.def_id(),
                    tag: 1,
                    name: "err".to_string(),
                    arity: 1,
                },
                vec![(**err).clone()],
            ),
        ]),
        Ty::Enum { def, args } => {
            let einfo = ctx.enums.get(def)?;
            let mut subst = HashMap::new();
            for (gp, arg) in einfo.generics.iter().zip(args.iter()) {
                subst.insert(gp.id, arg.clone());
            }
            let ctors = einfo
                .cases
                .iter()
                .map(|c| {
                    let payload: Vec<Ty> = c
                        .payload
                        .iter()
                        .map(|p| p.substitute(&subst, None))
                        .collect();
                    (
                        Ctor::EnumCase {
                            enum_def: *def,
                            tag: c.tag,
                            name: c.name.clone(),
                            arity: payload.len(),
                        },
                        payload,
                    )
                })
                .collect();
            Some(ctors)
        }
        // Structs, classes, ints, floats, strings, arrays, dicts, etc. are open domains for match.
        _ => None,
    }
}

fn enum_case_payload_tys(ctx: &SemaContext, ty: &Ty, enum_def: DefId, tag: u32) -> Vec<Ty> {
    if let Some(ctors) = all_constructors(ctx, ty) {
        for (c, payload) in ctors {
            if let Ctor::EnumCase {
                enum_def: d,
                tag: t,
                ..
            } = c
                && d == enum_def
                && t == tag
            {
                return payload;
            }
        }
    }
    Vec::new()
}

fn ctor_arity(c: &Ctor) -> usize {
    match c {
        Ctor::EnumCase { arity, .. } => *arity,
        Ctor::Tuple(n) => *n,
        Ctor::Bool(_) | Ctor::Literal(_) | Ctor::OpenWildcard => 0,
    }
}

fn ctor_sub_tys(ctx: &SemaContext, ty: &Ty, c: &Ctor) -> Vec<Ty> {
    match c {
        Ctor::EnumCase { enum_def, tag, .. } => enum_case_payload_tys(ctx, ty, *enum_def, *tag),
        Ctor::Tuple(n) => match ty {
            Ty::Tuple(fields) => fields.iter().map(|f| f.ty.clone()).collect(),
            _ => vec![Ty::Error; *n],
        },
        Ctor::Bool(_) | Ctor::Literal(_) | Ctor::OpenWildcard => vec![],
    }
}

fn specialize_row(row: &[Pat], c: &Ctor) -> Vec<Vec<Pat>> {
    let arity = ctor_arity(c);
    let Some((first, rest)) = row.split_first() else {
        return vec![];
    };
    match first {
        Pat::Wild => {
            let mut r = vec![Pat::Wild; arity];
            r.extend_from_slice(rest);
            vec![r]
        }
        Pat::Ctor(rc, sub) if rc == c => {
            let mut r = sub.clone();
            r.extend_from_slice(rest);
            vec![r]
        }
        Pat::Or(alts) => {
            let mut out = Vec::new();
            for alt in alts {
                let mut expanded = vec![alt.clone()];
                expanded.extend_from_slice(rest);
                out.extend(specialize_row(&expanded, c));
            }
            out
        }
        _ => vec![],
    }
}

fn specialize_matrix(matrix: &[Vec<Pat>], c: &Ctor) -> Vec<Vec<Pat>> {
    let mut out = Vec::new();
    for row in matrix {
        out.extend(specialize_row(row, c));
    }
    out
}

fn default_matrix(matrix: &[Vec<Pat>]) -> Vec<Vec<Pat>> {
    let mut out = Vec::new();
    for row in matrix {
        let Some((first, rest)) = row.split_first() else {
            continue;
        };
        match first {
            Pat::Wild => out.push(rest.to_vec()),
            Pat::Or(alts) => {
                for alt in alts {
                    if matches!(alt, Pat::Wild) {
                        out.push(rest.to_vec());
                        break;
                    }
                }
            }
            Pat::Ctor(_, _) => {}
        }
    }
    out
}

fn is_useful(ctx: &SemaContext, matrix: &[Vec<Pat>], row: &[Pat], tys: &[Ty]) -> bool {
    find_witness(ctx, matrix, row, tys).is_some()
}

fn is_uninhabited(ctx: &SemaContext, ty: &Ty, depth: usize) -> bool {
    if depth > 12 {
        return false;
    }
    match ty {
        Ty::Never => true,
        Ty::Tuple(fields) => fields.iter().any(|f| is_uninhabited(ctx, &f.ty, depth + 1)),
        Ty::Result { ok, err } => {
            is_uninhabited(ctx, ok, depth + 1) && is_uninhabited(ctx, err, depth + 1)
        }
        Ty::Enum { def, args } => {
            let Some(einfo) = ctx.enums.get(def) else {
                return false;
            };
            if einfo.cases.is_empty() {
                return true;
            }
            let mut subst = HashMap::new();
            for (gp, arg) in einfo.generics.iter().zip(args.iter()) {
                subst.insert(gp.id, arg.clone());
            }
            einfo.cases.iter().all(|c| {
                c.payload
                    .iter()
                    .any(|p| is_uninhabited(ctx, &p.substitute(&subst, None), depth + 1))
            })
        }
        _ => false,
    }
}

/// Maranget's `U_rec`: returns `Some(witness_row)` if `row` matches at least one
/// value not matched by `matrix`, or `None` if `row` is completely covered.
fn find_witness(
    ctx: &SemaContext,
    matrix: &[Vec<Pat>],
    row: &[Pat],
    tys: &[Ty],
) -> Option<Vec<Pat>> {
    if row.is_empty() {
        return if matrix.is_empty() {
            Some(Vec::new())
        } else {
            None
        };
    }

    let (first, rest) = row.split_first()?;
    let (head_ty, rest_tys) = tys.split_first()?;

    match first {
        Pat::Or(alts) => {
            for alt in alts {
                let mut sub_row = vec![alt.clone()];
                sub_row.extend_from_slice(rest);
                if let Some(w) = find_witness(ctx, matrix, &sub_row, tys) {
                    return Some(w);
                }
            }
            None
        }
        Pat::Ctor(c, sub_pats) => {
            let spec_mat = specialize_matrix(matrix, c);
            let mut spec_row = sub_pats.clone();
            spec_row.extend_from_slice(rest);
            let mut spec_tys = ctor_sub_tys(ctx, head_ty, c);
            spec_tys.extend_from_slice(rest_tys);
            let arity = ctor_arity(c);
            let mut w = find_witness(ctx, &spec_mat, &spec_row, &spec_tys)?;
            let tail = w.split_off(arity);
            let mut result = vec![Pat::Ctor(c.clone(), w)];
            result.extend(tail);
            Some(result)
        }
        Pat::Wild => {
            // Check if `head_ty` has a closed finite signature of constructors.
            if let Some(raw_ctors) = all_constructors(ctx, head_ty) {
                // Exclude variants whose payload contains an uninhabited type (e.g. `Never`,
                // `StartupError<Never>.initialization(Never)`, `Result<T, Never>.err(Never)`).
                let all_ctors: Vec<_> = raw_ctors
                    .into_iter()
                    .filter(|(_, sub_tys)| !sub_tys.iter().any(|t| is_uninhabited(ctx, t, 0)))
                    .collect();

                // Collect constructors that appear in column 0 of `matrix`.
                let mut present = Vec::new();
                for mrow in matrix {
                    collect_head_ctors(&mrow[0], &mut present);
                }

                // If `head_ty` is uninhabited (`Never` or all variants uninhabited), no witness exists.
                if all_ctors.is_empty() {
                    return None;
                }

                let complete = all_ctors.iter().all(|(c, _)| present.contains(c));
                if complete {
                    // Check each constructor in signature order.
                    for (c, sub_tys) in &all_ctors {
                        let arity = ctor_arity(c);
                        let spec_mat = specialize_matrix(matrix, c);
                        let mut spec_row = vec![Pat::Wild; arity];
                        spec_row.extend_from_slice(rest);
                        let mut spec_tys = sub_tys.clone();
                        spec_tys.extend_from_slice(rest_tys);
                        if let Some(mut w) = find_witness(ctx, &spec_mat, &spec_row, &spec_tys) {
                            let tail = w.split_off(arity);
                            let mut result = vec![Pat::Ctor(c.clone(), w)];
                            result.extend(tail);
                            return Some(result);
                        }
                    }
                    None
                } else {
                    // At least one constructor is missing from column 0.
                    let def_mat = default_matrix(matrix);
                    let tail = find_witness(ctx, &def_mat, rest, rest_tys)?;
                    // Find the first missing constructor to synthesize a concrete readable witness!
                    let witness_head = if present.is_empty() && all_ctors.len() > 3 {
                        // Still show the first concrete missing case for closed enums!
                        let (c, _) = &all_ctors[0];
                        Pat::Ctor(c.clone(), vec![Pat::Wild; ctor_arity(c)])
                    } else if let Some((c, _)) =
                        all_ctors.iter().find(|(c, _)| !present.contains(c))
                    {
                        Pat::Ctor(c.clone(), vec![Pat::Wild; ctor_arity(c)])
                    } else {
                        Pat::Wild
                    };
                    let mut result = vec![witness_head];
                    result.extend(tail);
                    Some(result)
                }
            } else {
                // Open domain (Int, String, Float64, struct, class, etc.): signature is never complete.
                let def_mat = default_matrix(matrix);
                let tail = find_witness(ctx, &def_mat, rest, rest_tys)?;
                let mut result = vec![Pat::Ctor(Ctor::OpenWildcard, vec![])];
                result.extend(tail);
                Some(result)
            }
        }
    }
}

fn collect_head_ctors(pat: &Pat, out: &mut Vec<Ctor>) {
    match pat {
        Pat::Wild => {}
        Pat::Ctor(c, _) => {
            if !out.contains(c) {
                out.push(c.clone());
            }
        }
        Pat::Or(alts) => {
            for a in alts {
                collect_head_ctors(a, out);
            }
        }
    }
}

fn render_witness(pat: &Pat) -> String {
    match pat {
        Pat::Wild | Pat::Ctor(Ctor::OpenWildcard, _) => "_".to_string(),
        Pat::Ctor(Ctor::Bool(b), _) => b.to_string(),
        Pat::Ctor(Ctor::Tuple(0), _) => "()".to_string(),
        Pat::Ctor(Ctor::Tuple(_), args) => {
            let inner: Vec<String> = args.iter().map(render_witness).collect();
            format!("({})", inner.join(", "))
        }
        Pat::Ctor(Ctor::EnumCase { name, .. }, args) => {
            if args.is_empty() {
                format!(".{name}")
            } else {
                let inner: Vec<String> = args.iter().map(render_witness).collect();
                format!(".{name}({})", inner.join(", "))
            }
        }
        Pat::Ctor(Ctor::Literal(lit), _) => match lit {
            HirPatLiteral::Int(v) => v.to_string(),
            HirPatLiteral::Bool(b) => b.to_string(),
            HirPatLiteral::String(s) => format!("{s:?}"),
            HirPatLiteral::Nil => "nil".to_string(),
            HirPatLiteral::FloatBits(b) => format!("{}", f64::from_bits(*b)),
        },
        Pat::Or(alts) => alts
            .first()
            .map(render_witness)
            .unwrap_or_else(|| "_".to_string()),
    }
}
