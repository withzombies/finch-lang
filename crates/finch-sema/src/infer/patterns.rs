//! Qualified patterns select a case of the subject's enum. The subject
//! supplies generic arguments, even when the qualifier is a partial alias.

use super::FnChecker;
use crate::collect::resolve_type_path_def;
use crate::traits::match_conformance_head;
use crate::{Diagnostic, Ty};
use finch_syntax::ast::Path;

impl FnChecker<'_> {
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
