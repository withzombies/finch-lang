//! Enum patterns select a case of the subject's enum. The subject
//! supplies generic arguments, even when the qualifier is a partial alias.

use super::FnChecker;
use crate::collect::resolve_type_path_def;
use crate::traits::match_conformance_head;
use crate::{Diagnostic, Ty};
use finch_diagnostics::Span;
use finch_syntax::ast::{Path, Pattern, PatternKind};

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
        .with_code("E0345")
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

        let qualifier = path
            .segments
            .iter()
            .map(|segment| segment.name.as_str())
            .collect::<Vec<_>>()
            .join(".");
        self.bag.emit(
            Diagnostic::error(format!(
                "pattern qualifier `{qualifier}` does not match `{}`",
                self.ctx.display_ty(subject)
            ))
            .with_code("E0346")
            .with_primary_label(path.span, "the case must belong to the matched enum")
            .with_help("use the matching enum name or omit the qualifier and start with `.`"),
        );
    }
}
