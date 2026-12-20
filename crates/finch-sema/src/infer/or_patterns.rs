//! One local per name across the alternatives of a single pattern. The
//! guard and body read that same local whichever alternative matched.

use std::collections::{BTreeMap, BTreeSet};

use super::{Diagnostic, FnChecker, HirPattern, HirPatternKind, LocalId, Pattern, Ty, ast};

#[derive(Default)]
pub(super) struct Bindings {
    is_var: bool,
    // Shared by all alternatives, including nested ones.
    locals: BTreeMap<String, LocalId>,
    // Names assigned on the current path through the pattern.
    assigned: BTreeSet<LocalId>,
}

impl FnChecker<'_> {
    pub(super) fn check_pattern(&mut self, pat: &Pattern, ty: &Ty, is_var: bool) -> HirPattern {
        // Ordinary let and var declarations need no sets or alternative checks.
        if let ast::PatternKind::Binding { name, .. } = &pat.kind {
            let ty = self.where_env.normalize(self.ctx, ty);
            let id = self.new_pattern_local(name, &ty, is_var);
            self.bind_local(&name.name, id);
            return HirPattern {
                kind: HirPatternKind::Binding(id),
                ty,
                span: pat.span,
            };
        }
        let mut bindings = Bindings {
            is_var,
            ..Default::default()
        };
        let pattern = self.check_subpattern(pat, ty, &mut bindings);
        if let Some(scope) = self.scopes.last_mut() {
            scope.extend(bindings.locals);
        }
        pattern
    }

    fn new_pattern_local(&mut self, name: &ast::Ident, ty: &Ty, is_var: bool) -> LocalId {
        self.alloc_local(
            name.name.clone(),
            ty.clone(),
            is_var,
            false,
            false,
            false,
            false,
            false,
            name.span,
        )
    }

    pub(super) fn pattern_binding(
        &mut self,
        name: &ast::Ident,
        ty: &Ty,
        bindings: &mut Bindings,
    ) -> LocalId {
        let id = *bindings
            .locals
            .entry(name.name.clone())
            .or_insert_with(|| self.new_pattern_local(name, ty, bindings.is_var));
        let first = &self.locals[id.index()];
        if !bindings.assigned.insert(id) {
            self.bag.emit(
                Diagnostic::error(format!("pattern binds `{}` more than once", name.name))
                    .with_code("E0373")
                    .with_primary_label(name.span, "duplicate binding")
                    .with_secondary_label(first.span, "first bound here"),
            );
        } else if first.ty != *ty && !first.ty.is_error() && !ty.is_error() {
            self.bag.emit(
                Diagnostic::error(format!(
                    "pattern alternatives bind `{}` with different types",
                    name.name
                ))
                .with_code("E0373")
                .with_primary_label(name.span, format!("found `{}`", self.ctx.display_ty(ty)))
                .with_secondary_label(
                    first.span,
                    format!("first bound as `{}`", self.ctx.display_ty(&first.ty)),
                ),
            );
        }
        id
    }

    pub(super) fn check_alternatives(
        &mut self,
        alts: &[Pattern],
        ty: &Ty,
        bindings: &mut Bindings,
    ) -> HirPatternKind {
        let Some((first, rest)) = alts.split_first() else {
            return HirPatternKind::Error;
        };
        // Each alternative starts with the bindings of the enclosing tuple or
        // enum. Compare sets, since payloads can bind names in different orders.
        let before = bindings.assigned.clone();
        let mut patterns = vec![self.check_subpattern(first, ty, bindings)];
        let expected = bindings.assigned.clone();
        for alt in rest {
            bindings.assigned.clone_from(&before);
            patterns.push(self.check_subpattern(alt, ty, bindings));
            if let Some(id) = expected.symmetric_difference(&bindings.assigned).next() {
                let name = &self.locals[id.index()].name;
                let (missing, present) = if expected.contains(id) {
                    (alt.span, first.span)
                } else {
                    (first.span, alt.span)
                };
                self.bag.emit(
                    Diagnostic::error("pattern alternatives must bind the same names")
                        .with_code("E0373")
                        .with_primary_label(
                            missing,
                            format!("this alternative does not bind `{name}`"),
                        )
                        .with_secondary_label(present, format!("`{name}` bound here")),
                );
            }
        }
        bindings.assigned = expected;
        HirPatternKind::Or(patterns)
    }
}
