//! Values of enum cases, with a written type or from the context.

use finch_diagnostics::{Diagnostic, Span, codes};
use finch_syntax::ast::{self, CallArg};

use super::{FnChecker, constants};
use crate::collect::Reported;
use crate::hints;
use crate::hir::{CallTarget, HirEnumCase, HirExpr, bind_generics};
use crate::ids::DefId;
use crate::resolve::{LabelSlot, match_arguments};
use crate::ty::Ty;

/// How a leading dot writes a case: `.none` or `.some(value)`.
#[derive(Clone, Copy)]
pub(super) enum CaseForm {
    Unit,
    Call,
}

impl FnChecker<'_> {
    /// A bare case (`None`) must be a unit variant. Parenthesized payloads
    /// have the same arity and label rules with or without a type qualifier.
    pub(super) fn check_enum_unit(&mut self, case: &HirEnumCase, span: Span) {
        let count = case.payload.len();
        if count == 0 {
            return;
        }
        let mut error = Diagnostic::error(format!(
            "enum case `.{}` requires {count} payload argument(s)",
            case.name
        ))
        .with_code(codes::E0351)
        .with_primary_label(span, "missing payload arguments");
        if (0..count).all(|i| case.default_at(i).is_some()) {
            error = error.with_help(format!(
                "write `.{}()` to use the defaults of its values",
                case.name
            ));
        }
        self.bag.emit(error);
    }

    /// The value that each argument gives. After an error, the arguments
    /// keep their places, so that their types can still be checked.
    pub(super) fn match_enum_arguments(
        &mut self,
        case: &HirEnumCase,
        args: &[CallArg],
        span: Span,
    ) -> Vec<usize> {
        let labels: Vec<_> = args
            .iter()
            .map(|a| a.label.as_ref().map(|l| l.name.clone()))
            .collect();
        let count = case.payload.len();
        let matched = match_arguments(
            count,
            |i| LabelSlot {
                label: case.labels.get(i).and_then(Option::as_deref),
                optional: case.default_at(i).is_some(),
                variadic: false,
            },
            |i| matches!(case.payload[i], Ty::Fn { .. }),
            &labels,
            args,
        );
        if let Some(mapping) = matched {
            return mapping;
        }
        let required = (0..count).filter(|&i| case.default_at(i).is_none()).count();
        if !(required..=count).contains(&args.len()) {
            let expected = if required == count {
                count.to_string()
            } else {
                format!("{required} to {count}")
            };
            self.bag.emit(
                Diagnostic::error(format!(
                    "enum case `.{}` expects {expected} argument(s), found {}",
                    case.name,
                    args.len()
                ))
                .with_code(codes::E0351)
                .with_primary_label(span, "wrong number of payload arguments"),
            );
        }
        if required == count {
            self.check_enum_labels(&case.labels, args);
        } else if (required..=count).contains(&args.len()) {
            let shown: Vec<String> = (0..count)
                .map(|i| {
                    let label = case.labels.get(i).and_then(Option::as_deref);
                    let label = label.map_or_else(String::new, |l| format!("{l}: "));
                    let ty = self.ctx.display_ty(&case.payload[i]);
                    let default = case.default_at(i).map_or("", |_| " = ...");
                    format!("{label}{ty}{default}")
                })
                .collect();
            self.bag.emit(
                Diagnostic::error(format!(
                    "these arguments do not fit enum case `.{}`",
                    case.name
                ))
                .with_code(codes::E0236)
                .with_primary_label(
                    span,
                    format!("expected `.{}({})`", case.name, shown.join(", ")),
                ),
            );
        }
        (0..args.len()).collect()
    }

    pub(super) fn check_enum_labels(&mut self, labels: &[Option<String>], args: &[CallArg]) {
        for (i, arg) in args.iter().enumerate() {
            let expected = labels.get(i).and_then(Option::as_deref);
            let actual = arg.label.as_ref().map(|l| l.name.as_str());
            if expected == actual {
                continue;
            }
            let message = match expected {
                Some(name) => format!("expected argument label `{name}:` on enum case payload"),
                None => format!(
                    "unexpected argument label `{}:` on enum case payload",
                    actual.unwrap_or_default()
                ),
            };
            self.bag.emit(
                Diagnostic::error(message)
                    .with_code(codes::E0236)
                    .with_primary_label(
                        arg.label.as_ref().map_or(arg.span, |l| l.span),
                        format!("incorrect label for argument {}", i + 1),
                    ),
            );
        }
    }

    /// Put the given values in their places and add the defaults. `types`
    /// are those of this use of the enum.
    pub(super) fn complete_payload(
        &self,
        case: &HirEnumCase,
        types: &[Ty],
        mapping: &[usize],
        given: Vec<HirExpr>,
        span: Span,
    ) -> Vec<HirExpr> {
        if given.len() >= types.len() {
            return given;
        }
        let mut given = mapping.iter().copied().zip(given).peekable();
        types
            .iter()
            .enumerate()
            .map(|(i, ty)| match given.next_if(|(at, _)| *at == i) {
                Some((_, value)) => value,
                None => match case.default_at(i).and_then(|d| d.value.as_ref()) {
                    Some(value) => HirExpr::from_const(value, ty.clone(), span),
                    // Constants are checked before any default has a value.
                    // Their evaluation replaces this.
                    None => constants::missing_payload(ty.clone(), span),
                },
            })
            .collect()
    }

    /// The case that a leading dot names in the expected type: its enum, its
    /// tag and the type arguments that the context gives the enum. An
    /// argument that the context leaves open is still `Infer`.
    pub(super) fn contextual_case(
        &mut self,
        expected: Option<&Ty>,
        member: &ast::Ident,
        span: Span,
        form: CaseForm,
    ) -> Result<(DefId, u32, Vec<Ty>), Reported> {
        let name = &member.name;
        let Some(exp) = expected.filter(|ty| self.has_hint(ty)) else {
            // The broken return type already has its own error.
            if self.ret_ty.is_error() && expected.is_some() {
                return Err(Reported);
            }
            let (message, label) = match form {
                CaseForm::Unit => (
                    format!("cannot infer enum type for `.{name}` without contextual type"),
                    "add a type annotation or qualify the enum type".to_string(),
                ),
                CaseForm::Call => (
                    format!("cannot infer enum type for `.{name}(...)` without a contextual type"),
                    format!(
                        "type context required to resolve `.{name}` (e.g. `let x: Result<Int, Never> = .ok(42)`)"
                    ),
                ),
            };
            self.bag.emit(
                Diagnostic::error(message)
                    .with_code(codes::E0350)
                    .with_primary_label(span, label),
            );
            return Err(Reported);
        };
        if exp.is_error() {
            return Err(Reported);
        }
        let norm = self.where_env.normalize(self.ctx, exp);
        if let Some(cases) = self.ctx.enum_cases(&norm)
            && let Some(case) = cases.iter().find(|c| c.name == *name)
        {
            return Ok((cases.def, case.tag, norm.nominal_args()));
        }

        let shown = self.ctx.display_ty(exp);
        let mut error = hints::no_such_case(&shown, name, span);
        if let Some(fix) = self.wrap_case(exp, member, span) {
            error = error.with_suggestion(fix);
        }
        // A leading dot selects only cases, so name the type instead.
        if let Some(def) = exp.nominal_def() {
            if let Some(help) = self.constant_help(def, name) {
                error = error.with_help(help);
            }
            let is_static = self.ctx.inherent_methods.get(&def).is_some_and(|methods| {
                methods.iter().any(|method| {
                    let sig = &self.ctx.funcs[method];
                    sig.is_static && sig.name == *name
                })
            });
            if is_static {
                error = error.with_help(format!(
                    "`{name}` is a static function; write `{shown}.{name}(...)`"
                ));
            }
        }
        self.bag.emit(error);
        Err(Reported)
    }

    /// `.case(...)` infers the type arguments that the context leaves open
    /// from its payload, as the qualified form does. It reports no bound.
    pub(super) fn check_contextual_enum_call(
        &mut self,
        member: &ast::Ident,
        args: &[CallArg],
        expected: Option<&Ty>,
        span: Span,
    ) -> HirExpr {
        if let Some(exp) = expected
            && let Some(start) = self.new_draw(exp)
        {
            return HirExpr::call(CallTarget::direct(start, vec![]), vec![], exp.clone(), span);
        }
        let Ok((def, tag, types)) = self.contextual_case(expected, member, span, CaseForm::Call)
        else {
            return HirExpr::error(span);
        };
        let Some(info) = self.ctx.enums.get(&def).cloned() else {
            return HirExpr::error(span);
        };
        let Some(case) = info.cases.iter().find(|c| c.tag == tag) else {
            return HirExpr::error(span);
        };
        let mapping = self.match_enum_arguments(case, args, span);
        let subst = bind_generics(&info.generics, &types);
        // The context names the type, so the context checks its bounds: the
        // annotation, or the call whose result this case completes.
        self.enum_arguments(&info, case, subst, args, &mapping, span)
    }

    pub(super) fn enum_case(&self, enum_def: DefId, tag: u32) -> Option<HirEnumCase> {
        let info = self.ctx.enums.get(&enum_def)?;
        info.cases.iter().find(|c| c.tag == tag).cloned()
    }
}
