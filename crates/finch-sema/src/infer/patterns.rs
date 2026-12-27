//! Enum patterns select a case of the subject's enum. The subject
//! supplies generic arguments, even when the qualifier is a partial alias.

use super::*;
use crate::collect::resolve_type_path_def;
use crate::traits::match_conformance_head;
use crate::{Diagnostic, Ty};
use finch_diagnostics::{Span, codes};
use finch_syntax::ast::{Path, Pattern, PatternKind};
use finch_syntax::lexer::float_literal_value;

impl FnChecker<'_> {
    /// A case can have several payloads or one payload that is itself a
    /// tuple. Recover the intended binding types when parentheses are missing
    /// so the guard and the arm body don't produce unrelated type errors.
    pub(super) fn pattern_payload_types(
        &mut self,
        name: &str,
        span: Span,
        args: &[Pattern],
        payload: Vec<Ty>,
    ) -> Vec<Ty> {
        if payload.len() == args.len() {
            return payload;
        }
        let suffix = if payload.len() == 1 { "" } else { "s" };
        let mut error = Diagnostic::error(format!(
            "enum case `.{name}` expects {} payload argument{suffix}, found {}",
            payload.len(),
            args.len()
        ))
        .with_code(codes::E0345)
        .with_primary_label(span, "wrong number of payload patterns");
        if let [ty] = payload.as_slice()
            && args.len() > 1
            && let Ty::Tuple(fields) = self.where_env.normalize(self.ctx, ty)
            && fields.len() == args.len()
        {
            let bindings = args
                .iter()
                .map(|a| match &a.kind {
                    PatternKind::Binding { name, .. } => Some(name.name.as_str()),
                    PatternKind::Wildcard => Some("_"),
                    _ => None,
                })
                .collect::<Option<Vec<_>>>();
            error = if let Some(names) = bindings {
                error.with_help(format!(
                    "match the single tuple payload with `.{name}(({}))`",
                    names.join(", ")
                ))
            } else {
                error.with_help(
                    "wrap the patterns in a second pair of parentheses to match a single tuple",
                )
            };
            self.bag.emit(error);
            return fields.into_iter().map(|field| field.ty).collect();
        }
        self.bag.emit(error);
        payload
    }

    pub(super) fn check_pattern_qualifier(&mut self, path: &Path, subject: &Ty) {
        let Some(def) = resolve_type_path_def(self.ctx, self.module_id, path, self.bag) else {
            return;
        };
        if subject.nominal_def() == Some(def) {
            return;
        }

        // Checking just the enum's DefId here would let a pattern for
        // Result<Int, E> match a subject of type Result<String, E>.
        if let Some(alias) = self.ctx.type_aliases.get(&def)
            && alias.target.nominal_def() == subject.nominal_def()
            && let Some(subst) = match_conformance_head(&alias.target, subject)
        {
            let bindings = alias
                .generics
                .iter()
                .filter_map(|param| subst.get(&param.id).map(|ty| (param, ty)));
            self.ctx.check_type_arguments(
                &alias.name,
                bindings,
                &self.where_env,
                path.span,
                self.bag,
            );
            return;
        }

        let qualifier = path.dotted();
        self.bag.emit(
            Diagnostic::error(format!(
                "pattern qualifier `{qualifier}` does not match `{}`",
                self.ctx.display_ty(subject)
            ))
            .with_code(codes::E0346)
            .with_primary_label(path.span, "the case must belong to the matched enum")
            .with_help("use the matching enum name or omit the qualifier and start with `.`"),
        );
    }
}

impl FnChecker<'_> {
    pub(super) fn check_subpattern(
        &mut self,
        pat: &Pattern,
        expected_ty: &Ty,
        bindings: &mut or_patterns::Bindings,
    ) -> HirPattern {
        let norm_ty = self.where_env.normalize(self.ctx, expected_ty);
        let kind = match &pat.kind {
            PatternKind::Wildcard => HirPatternKind::Wildcard,
            PatternKind::Binding { name, .. } => {
                HirPatternKind::Binding(self.pattern_binding(name, &norm_ty, bindings))
            }
            PatternKind::Literal(lit) => {
                let (hlit, lit_ty) = match lit {
                    PatLiteral::Int { value, negated, .. } => {
                        let (kind, Some(value)) =
                            self.check_integer_literal(*value, *negated, Some(&norm_ty), pat.span)
                        else {
                            return HirPattern {
                                kind: HirPatternKind::Error,
                                ty: norm_ty,
                                span: pat.span,
                            };
                        };
                        (HirPatLiteral::Int(value), Ty::Int(kind))
                    }
                    PatLiteral::Float { raw, negated } => {
                        let mut v = float_literal_value(raw).unwrap_or(0.0);
                        if *negated {
                            v = -v;
                        }
                        (HirPatLiteral::FloatBits(v.to_bits()), Ty::Float64)
                    }
                    PatLiteral::Bool(b) => (HirPatLiteral::Bool(*b), Ty::Bool),
                    PatLiteral::String(s) => (HirPatLiteral::String(s.clone()), Ty::String),
                    // `nil` is the `.none` of an optional under its other name.
                    PatLiteral::Nil => {
                        let none = matches!(norm_ty, Ty::Optional(_))
                            .then(|| self.resolve_enum_case(&norm_ty, "none"))
                            .flatten();
                        let kind = match none {
                            Some((enum_def, tag, _)) => HirPatternKind::EnumCase {
                                enum_def,
                                tag,
                                case_name: "none".to_string(),
                                name_span: Span::DUMMY,
                                args: Vec::new(),
                            },
                            None => {
                                if !norm_ty.is_error() {
                                    self.bag.emit(
                                        Diagnostic::error(format!(
                                            "`nil` pattern requires an optional type, found `{}`",
                                            self.ctx.display_ty(&norm_ty)
                                        ))
                                        .with_code(codes::E0343)
                                        .with_primary_label(pat.span, "not an optional type"),
                                    );
                                }
                                HirPatternKind::Error
                            }
                        };
                        return HirPattern {
                            kind,
                            ty: norm_ty,
                            span: pat.span,
                        };
                    }
                };
                if !norm_ty.is_error() && lit_ty != norm_ty {
                    self.bag.emit(
                        Diagnostic::error(format!(
                            "pattern literal of type `{}` does not match `{}`",
                            self.ctx.display_ty(&lit_ty),
                            self.ctx.display_ty(&norm_ty)
                        ))
                        .with_code(codes::E0343)
                        .with_primary_label(pat.span, "mismatched pattern type"),
                    );
                }
                HirPatternKind::Literal(hlit)
            }
            PatternKind::Tuple(elems) => {
                let elem_tys: Vec<Ty> = match &norm_ty {
                    Ty::Tuple(fields) => {
                        if fields.len() != elems.len() {
                            self.bag.emit(
                                Diagnostic::error(format!(
                                    "tuple pattern has {} elements, expected {}",
                                    elems.len(),
                                    fields.len()
                                ))
                                .with_code(codes::E0344)
                                .with_primary_label(pat.span, "tuple arity mismatch"),
                            );
                        }
                        fields.iter().map(|f| f.ty.clone()).collect()
                    }
                    Ty::Error => vec![Ty::Error; elems.len()],
                    _ => {
                        self.bag.emit(
                            Diagnostic::error(format!(
                                "tuple pattern cannot match type `{}`",
                                self.ctx.display_ty(&norm_ty)
                            ))
                            .with_code(codes::E0344)
                            .with_primary_label(pat.span, "not a tuple type"),
                        );
                        vec![Ty::Error; elems.len()]
                    }
                };
                let subs = elems
                    .iter()
                    .enumerate()
                    .map(|(i, p)| {
                        self.check_subpattern(p, elem_tys.get(i).unwrap_or(&Ty::Error), bindings)
                    })
                    .collect();
                HirPatternKind::Tuple(subs)
            }
            PatternKind::EnumCase {
                path,
                case_name,
                args,
                ..
            } => {
                if let Some((enum_def, tag, payload_tys)) =
                    self.resolve_enum_case(&norm_ty, &case_name.name)
                {
                    if let Some(path) = path {
                        self.check_pattern_qualifier(path, &norm_ty);
                    }
                    let payload_tys =
                        self.pattern_payload_types(&case_name.name, pat.span, args, payload_tys);
                    let hargs = args
                        .iter()
                        .enumerate()
                        .map(|(i, a)| {
                            self.check_subpattern(
                                a,
                                payload_tys.get(i).unwrap_or(&Ty::Error),
                                bindings,
                            )
                        })
                        .collect();
                    HirPatternKind::EnumCase {
                        enum_def,
                        tag,
                        case_name: case_name.name.clone(),
                        name_span: case_name.span,
                        args: hargs,
                    }
                } else {
                    if !norm_ty.is_error() {
                        self.bag.emit(
                            Diagnostic::error(format!(
                                "type `{}` has no enum case `.{}`",
                                self.ctx.display_ty(&norm_ty),
                                case_name.name
                            ))
                            .with_code(codes::E0346)
                            .with_primary_label(case_name.span, "unknown enum case"),
                        );
                    }
                    HirPatternKind::Error
                }
            }
            PatternKind::Or(alts) => self.check_alternatives(alts, &norm_ty, bindings),
            PatternKind::Error => HirPatternKind::Error,
        };

        HirPattern {
            kind,
            ty: norm_ty,
            span: pat.span,
        }
    }

    pub(super) fn resolve_enum_case(
        &self,
        ty: &Ty,
        case_name: &str,
    ) -> Option<(DefId, u32, Vec<Ty>)> {
        let norm = self.where_env.normalize(self.ctx, ty);
        let cases = self.ctx.enum_cases(&norm)?;
        let case = cases.iter().find(|c| c.name == case_name)?;
        Some((cases.def, case.tag, cases.payload(case)))
    }
}
