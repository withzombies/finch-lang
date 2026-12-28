//! What ordinary code can see while tests are loaded.
//!
//! A test graph holds the declarations of `@Test` functions, `@Test import`
//! and whole `*_tests.finch` files beside the ordinary ones. The tables of
//! [`SemaContext`] contain all of them. For each module with tests, and for
//! the implementations, this file keeps a second set without them. A pass
//! calls [`SemaContext::look_from`] before it resolves a declaration, so that
//! ordinary code finds the same names in `finch test` as in `finch build`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::{Deref, DerefMut};

use finch_diagnostics::{Diagnostic, DiagnosticBag, FileId, Span, codes};
use finch_syntax::ast::DeclKind;

use super::{ConformanceIndex, ModuleScope, SemaContext};
use crate::ids::{CallableKey, DefId, ModuleId};

/// Everything that a name can mean in a module, apart from the prelude.
#[derive(Debug, Clone, Default)]
pub struct ModuleNames {
    pub imports: Vec<ModuleId>,
    pub imported_names: HashMap<String, ModuleId>,
    /// Type/trait/alias definitions in this module by simple name.
    pub types: HashMap<String, DefId>,
    /// Module-level `let` bindings by name.
    pub values: HashMap<String, DefId>,
    /// Free functions in this module grouped by canonical `(base_name, labels)`.
    pub funcs: HashMap<CallableKey, Vec<DefId>>,
    /// Free functions indexed by base name for diagnostics & suggestions.
    pub funcs_by_base: HashMap<String, Vec<DefId>>,
}

/// Members and conformances that `impl` blocks add to types.
#[derive(Debug, Default)]
struct Implementations {
    inherent_methods: BTreeMap<DefId, Vec<DefId>>,
    static_lets: BTreeMap<DefId, Vec<DefId>>,
    /// The ids stay those of the complete list.
    conformances: ConformanceIndex,
}

/// Which declarations belong to the tests, and what is hidden at the moment.
#[derive(Debug, Default)]
pub(crate) struct TestDeclarations {
    files: HashSet<FileId>,
    /// The modules with a second set of names.
    modules: Vec<ModuleId>,
    /// The tables of ordinary code, or the complete ones while `hidden` is set.
    implementations: Option<Implementations>,
    hidden: bool,
}

impl Deref for ModuleScope {
    type Target = ModuleNames;

    fn deref(&self) -> &ModuleNames {
        &self.names
    }
}

impl DerefMut for ModuleScope {
    fn deref_mut(&mut self) -> &mut ModuleNames {
        &mut self.names
    }
}

impl ModuleScope {
    /// The names at a place in this module after analysis. Tests see them all.
    pub fn names(&self, in_test: bool) -> &ModuleNames {
        match &self.ordinary {
            Some(ordinary) if !in_test => ordinary,
            _ => &self.names,
        }
    }
}

impl SemaContext {
    pub(super) fn add_test_files(&mut self, files: impl IntoIterator<Item = FileId>) {
        self.tests.files.extend(files);
    }

    /// Does `span` lie in a file that belongs to the tests?
    pub fn in_test_file(&self, span: Span) -> bool {
        self.tests.files.contains(&span.file)
    }

    /// Can the code that is being resolved use a declaration at `span`?
    pub(super) fn sees(&self, span: Span) -> bool {
        !self.tests.hidden || !self.in_test_file(span)
    }

    pub(crate) fn test_files_of(&self, module: &ModuleScope) -> Vec<FileId> {
        let files = module.files.iter().copied();
        files.filter(|f| self.tests.files.contains(f)).collect()
    }

    fn is_test_def(&self, id: DefId) -> bool {
        self.funcs.get(&id).is_some_and(|f| f.is_test)
            || self
                .defs
                .get(&id)
                .is_some_and(|def| self.in_test_file(def.span))
    }

    /// Collect the names of ordinary code again, after more declarations.
    pub(super) fn separate_test_names(&mut self) {
        self.show_tests();
        let mut separated = Vec::new();
        for (&id, scope) in &self.modules {
            let has_tests = !scope.test_imports.is_empty()
                || !self.test_files_of(scope).is_empty()
                || scope
                    .funcs_by_base
                    .values()
                    .flatten()
                    .any(|&id| self.is_test_def(id));
            if !has_tests {
                continue;
            }
            // The first call adds the imports of tests to the complete set.
            let before = scope.ordinary.as_ref().unwrap_or(&scope.names);
            let one = |table: &HashMap<String, DefId>| {
                let ordinary = table.iter().filter(|(_, id)| !self.is_test_def(**id));
                ordinary.map(|(name, id)| (name.clone(), *id)).collect()
            };
            separated.push((
                id,
                ModuleNames {
                    imports: before.imports.clone(),
                    imported_names: before.imported_names.clone(),
                    types: one(&scope.types),
                    values: one(&scope.values),
                    funcs: self.ordinary_groups(&scope.funcs),
                    funcs_by_base: self.ordinary_groups(&scope.funcs_by_base),
                },
            ));
        }
        for (id, ordinary) in separated {
            let Some(scope) = self.modules.get_mut(&id) else {
                continue;
            };
            if scope.ordinary.replace(ordinary).is_none() {
                self.tests.modules.push(id);
                scope.names.imports.extend_from_slice(&scope.test_imports);
                let names = scope.test_imported_names.clone();
                scope.names.imported_names.extend(names);
            }
        }
    }

    /// The groups of declarations without those of tests.
    fn ordinary_groups<'g, K: Clone + 'g, Groups: FromIterator<(K, Vec<DefId>)>>(
        &self,
        groups: impl IntoIterator<Item = (&'g K, &'g Vec<DefId>)>,
    ) -> Groups {
        let ordinary = groups.into_iter().filter_map(|(key, ids)| {
            let ids: Vec<_> = ids
                .iter()
                .copied()
                .filter(|&id| !self.is_test_def(id))
                .collect();
            (!ids.is_empty()).then(|| (key.clone(), ids))
        });
        ordinary.collect()
    }

    /// Call this once all conformances are known.
    pub(crate) fn separate_test_implementations(&mut self) {
        self.show_tests();
        let in_tests = |span| self.in_test_file(span);
        if !self.impls.values().any(|i| in_tests(i.span))
            && !self.conformances.iter().any(|c| in_tests(c.span))
        {
            return;
        }
        let mut ordinary = ConformanceIndex::default();
        for conf in self.conformances.iter().filter(|c| !in_tests(c.span)) {
            ordinary.add(conf);
        }
        self.tests.implementations = Some(Implementations {
            conformances: ordinary,
            inherent_methods: self.ordinary_groups(&self.inherent_methods),
            static_lets: self.ordinary_groups(&self.static_lets),
        });
    }

    /// Resolve what follows as a declaration at `span` does.
    pub(crate) fn look_from(&mut self, span: Span, is_test: bool) {
        if is_test || self.in_test_file(span) {
            self.show_tests();
        } else {
            self.hide_tests();
        }
    }

    /// Every table is complete again.
    pub(crate) fn show_tests(&mut self) {
        if self.tests.hidden {
            self.swap_tables();
        }
    }

    pub(crate) fn hide_tests(&mut self) {
        if !self.tests.hidden {
            self.swap_tables();
        }
    }

    fn swap_tables(&mut self) {
        self.tests.hidden = !self.tests.hidden;
        for id in &self.tests.modules {
            if let Some(scope) = self.modules.get_mut(id)
                && let Some(other) = &mut scope.ordinary
            {
                std::mem::swap(&mut scope.names, other);
            }
        }
        if let Some(other) = &mut self.tests.implementations {
            std::mem::swap(&mut self.inherent_methods, &mut other.inherent_methods);
            std::mem::swap(&mut self.static_lets, &mut other.static_lets);
            std::mem::swap(&mut self.conformance_index, &mut other.conformances);
        }
    }

    /// Explain a name that ordinary code could only find in a test file of
    /// `module`. An ordinary build does not load these files, so read them again here.
    pub(crate) fn test_file_item_error(
        &self,
        module: ModuleId,
        name: &str,
        span: Span,
    ) -> Option<Diagnostic> {
        if self.in_test_file(span) {
            return None;
        }
        let sources = &self.modules.get(&module)?.test_sources;
        let (file, _) = sources.iter().find(|(_, text)| declares(text, name))?;
        let file = std::path::Path::new(file).file_name()?.to_str()?;
        Some(
            Diagnostic::error(format!("`{name}` exists only for tests"))
                .with_code(codes::E0207)
                .with_primary_label(span, "used by ordinary code")
                .with_note(format!(
                    "it is declared in `{file}`, and files with this ending belong to the tests"
                ))
                .with_help("move it to a file without `_tests` in its name"),
        )
    }

    /// A test file can add to a type, but not change how ordinary code makes
    /// or releases its values.
    pub(super) fn check_test_impl(
        &self,
        target: DefId,
        span: Span,
        what: &str,
        bag: &mut DiagnosticBag,
    ) {
        if self.in_test_file(span) && !self.is_test_def(target) {
            let name = self.def_name(target);
            bag.emit(
                Diagnostic::error(format!("a test file cannot give `{name}` {what}"))
                    .with_code(codes::E0208)
                    .with_primary_label(span, "this would change the type for ordinary code too")
                    .with_help(format!(
                        "move it beside `{name}`, or write a helper function"
                    )),
            );
        }
    }
}

fn declares(source: &str, name: &str) -> bool {
    let mut ignored = DiagnosticBag::new();
    let file = finch_syntax::parse_source(FileId::new(0), source, &mut ignored);
    file.decls.iter().any(|decl| {
        let found = match &decl.kind {
            DeclKind::ModuleLet(binding) => Some(&binding.name),
            other => other.name(),
        };
        found.is_some_and(|found| found.name == name)
    })
}
