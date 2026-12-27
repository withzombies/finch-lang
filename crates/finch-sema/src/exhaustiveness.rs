//! Maranget pattern usefulness matrix exhaustiveness & reachability checker
//! (`guide/src/enums-and-matching.md`, `guide/src/error-handling.md`, `guide/src/actors-locks-and-cleanup.md#module-level-state-rules`).
//!
//! Handles nested enums (`Result<User?, E>`), 0-case `Never`, tuples, booleans,
//! `|` or-patterns, literals (open domains), guards, and reports concrete missing
//! witness patterns such as `.stale(_, _)` or `.err(.outcomeUnknown)`.

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span};

use crate::assoc::WhereEnv;
use crate::collect::SemaContext;
use crate::hir::{HirEnumCase, HirMatchArm, HirPatLiteral, HirPattern, HirPatternKind};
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

/// A case of an enum type and the types of its payload.
type CaseOf<'a> = (&'a HirEnumCase, Vec<Ty>);

/// The declarations and the `where` clauses in force at the pattern. Every
/// type the check derives goes through `normal`, because the payload of a
/// case can be declared as an associated type (`case one(S.Item)`) and only
/// the enum behind that name has cases to count.
#[derive(Clone, Copy)]
struct Space<'a> {
    ctx: &'a SemaContext,
    env: &'a WhereEnv,
}

impl<'a> Space<'a> {
    fn normal(&self, ty: &Ty) -> Ty {
        self.env.normalize(self.ctx, ty)
    }

    /// The enum of a type that is already normal, and each of its cases
    /// with its payload types, normal like every type in the check.
    fn enum_cases(&self, ty: &Ty) -> Option<(DefId, Vec<CaseOf<'a>>)> {
        let cases = self.ctx.enum_cases(ty)?;
        let normal = |c| {
            let payload = cases.payload(c);
            (c, payload.iter().map(|ty| self.normal(ty)).collect())
        };
        Some((cases.def, cases.iter().map(normal).collect()))
    }
}

/// Why a pattern has no place in the matrix.
enum NotLowered {
    /// The pattern or its type has an error that is already reported.
    Reported,
    /// A case pattern whose type shows no such enum, with nothing reported.
    /// No program should reach this. Coverage is then unknown, and the
    /// callers refuse the pattern instead of taking it as total.
    Unknown,
}

/// Checks a typed `match` expression for unreachable arms and missing cases.
/// `env` holds the `where` clauses of the enclosing function.
pub fn check_match_exhaustiveness(
    ctx: &SemaContext,
    env: &WhereEnv,
    subject_ty: &Ty,
    arms: &[HirMatchArm],
    match_span: Span,
    bag: &mut DiagnosticBag,
) {
    let ctx = Space { ctx, env };
    let subject_ty = &ctx.normal(subject_ty);
    if subject_ty.is_error() {
        return;
    }

    let mut matrix: Vec<Vec<Pat>> = Vec::new();

    for arm in arms {
        let pat = match lower_pat(&arm.pattern, subject_ty, ctx) {
            Ok(pat) => pat,
            Err(NotLowered::Reported) => return,
            Err(NotLowered::Unknown) => {
                bag.emit(
                    Diagnostic::error(format!(
                        "cannot tell which values of `{}` this pattern matches",
                        ctx.ctx.display_ty(subject_ty)
                    ))
                    .with_code("E0311")
                    .with_primary_label(arm.pattern.span, "the cases of its type are not known"),
                );
                return;
            }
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
                ctx.ctx.display_ty(subject_ty)
            ))
            .with_code("E0311")
            .with_primary_label(match_span, format!("missing case `{rendered}`")),
        );
    }
}

/// Checks that the pattern of a `let`, `var` or `for` matches every value of
/// `ty`. These statements bind without a test and have no other branch to
/// take, so a pattern that can fail is refused here. `keyword` names the
/// statement in the message and `env` holds the `where` clauses of the
/// enclosing function.
pub fn check_irrefutable_pattern(
    ctx: &SemaContext,
    env: &WhereEnv,
    ty: &Ty,
    pattern: &HirPattern,
    keyword: &str,
    bag: &mut DiagnosticBag,
) {
    let Some(unmatched) = unmatched_value(ctx, env, ty, pattern) else {
        return;
    };
    // An open type such as `Int` has no case to name, and neither has a
    // tuple of them: `(_, _)` would read as a pattern that matches.
    let names_a_case = unmatched.chars().any(|c| !"(_, )".contains(c));
    let (message, label) = if !names_a_case {
        (
            format!(
                "`{keyword}` pattern does not match every `{}`",
                ctx.display_ty(ty)
            ),
            "this pattern can fail".to_string(),
        )
    } else {
        (
            format!("`{keyword}` pattern does not match `{unmatched}`"),
            format!("missing case `{unmatched}`"),
        )
    };
    let help = if keyword == "for" {
        "`for` binds every item without a test. Name the item and test it in the body \
         with `guard let`, `if case let` or `match`"
            .to_string()
    } else {
        format!(
            "`{keyword}` binds without a test. Use `guard let` or `if let` for an optional, \
             `guard case let` for one case, or `match`"
        )
    };
    bag.emit(
        Diagnostic::error(message)
            .with_code("E0312")
            .with_primary_label(pattern.span, label)
            .with_help(help),
    );
}

/// A value of `ty` that `pattern` does not match, written as a pattern, or
/// `None` if the pattern matches every value. A pattern or type that already
/// has an error gives `None`. A pattern whose coverage cannot be decided
/// gives `_`: it is not known to match everything.
pub fn unmatched_value(
    ctx: &SemaContext,
    env: &WhereEnv,
    ty: &Ty,
    pattern: &HirPattern,
) -> Option<String> {
    let ctx = Space { ctx, env };
    let ty = &ctx.normal(ty);
    if ty.is_error() {
        return None;
    }
    let pat = match lower_pat(pattern, ty, ctx) {
        Ok(pat) => pat,
        Err(NotLowered::Reported) => return None,
        Err(NotLowered::Unknown) => return Some("_".to_string()),
    };
    let mut matrix = Vec::new();
    push_expanded_rows(&mut matrix, vec![pat]);
    let witness = find_witness(ctx, &matrix, &[Pat::Wild], std::slice::from_ref(ty))?;
    Some(
        witness
            .first()
            .map_or_else(|| "_".to_string(), render_witness),
    )
}

/// Patterns with arity errors still have HIR so the arm body can be
/// checked. They cannot be compared for coverage: specializing a row must
/// produce exactly one type for every subpattern, including nested ones.
/// `ty` is normal, and so is the type of every subpattern.
fn lower_pat(p: &HirPattern, ty: &Ty, ctx: Space<'_>) -> Result<Pat, NotLowered> {
    let (ctor, args) = match &p.kind {
        HirPatternKind::Wildcard | HirPatternKind::Binding(_) => return Ok(Pat::Wild),
        HirPatternKind::Error => return Err(NotLowered::Reported),
        HirPatternKind::Or(alts) => {
            let alts = alts
                .iter()
                .map(|a| lower_pat(a, ty, ctx))
                .collect::<Result<_, _>>()?;
            return Ok(Pat::Or(alts));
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
                HirPatLiteral::Nil => {
                    let def = WellKnown::Optional.def_id();
                    let none = ctx.ctx.enums.get(&def).and_then(|e| e.cases.first());
                    enum_ctor(def, none.ok_or(NotLowered::Unknown)?)
                }
                other => Ctor::Literal(other.clone()),
            };
            return Ok(Pat::Ctor(ctor, vec![]));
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
    if ty.is_error() {
        return Err(NotLowered::Reported);
    }
    if let Ctor::EnumCase { enum_def, tag, .. } = &ctor
        && declared_case(ctx, ty, *enum_def, *tag).is_none()
    {
        return Err(NotLowered::Unknown);
    }
    let fields = ctor_sub_tys(ctx, ty, &ctor);
    if args.len() != fields.len() {
        // The wrong number of payload patterns is reported with the pattern.
        return Err(NotLowered::Reported);
    }
    let children = args
        .iter()
        .zip(&fields)
        .map(|(arg, field)| lower_pat(arg, field, ctx))
        .collect::<Result<_, _>>()?;
    Ok(Pat::Ctor(ctor, children))
}

/// The payload types of the case `tag` of `enum_def`, if `ty` is that enum.
fn declared_case(ctx: Space<'_>, ty: &Ty, enum_def: DefId, tag: u32) -> Option<Vec<Ty>> {
    let (def, cases) = ctx.enum_cases(ty)?;
    if def != enum_def {
        return None;
    }
    let (_, payload) = cases.into_iter().find(|(c, _)| c.tag == tag)?;
    Some(payload)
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
fn all_constructors(ctx: Space<'_>, ty: &Ty) -> Option<Vec<(Ctor, Vec<Ty>)>> {
    match ty {
        Ty::Void => Some(vec![(Ctor::Tuple(0), vec![])]),
        Ty::Bool => Some(vec![
            (Ctor::Bool(true), vec![]),
            (Ctor::Bool(false), vec![]),
        ]),
        Ty::Tuple(fields) => Some(vec![(
            Ctor::Tuple(fields.len()),
            fields.iter().map(|f| f.ty.clone()).collect(),
        )]),
        // An enum is closed, including `Never` with no case. Structs, classes,
        // ints, floats, strings, arrays, dicts, etc. are open domains for match.
        _ => {
            let (def, cases) = ctx.enum_cases(ty)?;
            let ctors = cases
                .into_iter()
                .map(|(c, payload)| (enum_ctor(def, c), payload));
            Some(ctors.collect())
        }
    }
}

fn enum_ctor(enum_def: DefId, case: &HirEnumCase) -> Ctor {
    Ctor::EnumCase {
        enum_def,
        tag: case.tag,
        name: case.name.clone(),
        arity: case.payload.len(),
    }
}

fn ctor_arity(c: &Ctor) -> usize {
    match c {
        Ctor::EnumCase { arity, .. } => *arity,
        Ctor::Tuple(n) => *n,
        Ctor::Bool(_) | Ctor::Literal(_) | Ctor::OpenWildcard => 0,
    }
}

fn ctor_sub_tys(ctx: Space<'_>, ty: &Ty, c: &Ctor) -> Vec<Ty> {
    match c {
        Ctor::EnumCase { enum_def, tag, .. } => {
            declared_case(ctx, ty, *enum_def, *tag).unwrap_or_default()
        }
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

fn is_useful(ctx: Space<'_>, matrix: &[Vec<Pat>], row: &[Pat], tys: &[Ty]) -> bool {
    find_witness(ctx, matrix, row, tys).is_some()
}

fn is_uninhabited(ctx: Space<'_>, ty: &Ty, depth: usize) -> bool {
    if depth > 12 {
        return false;
    }
    match ty {
        Ty::Tuple(fields) => fields.iter().any(|f| is_uninhabited(ctx, &f.ty, depth + 1)),
        // An enum has a value only if some case has one for every payload.
        // `Never` has no case and `.none` has no payload.
        _ => ctx.enum_cases(ty).is_some_and(|(_, cases)| {
            cases
                .iter()
                .all(|(_, payload)| payload.iter().any(|p| is_uninhabited(ctx, p, depth + 1)))
        }),
    }
}

/// Maranget's `U_rec`: returns `Some(witness_row)` if `row` matches at least one
/// value not matched by `matrix`, or `None` if `row` is completely covered.
fn find_witness(ctx: Space<'_>, matrix: &[Vec<Pat>], row: &[Pat], tys: &[Ty]) -> Option<Vec<Pat>> {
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
