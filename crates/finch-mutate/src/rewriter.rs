//! Walks the typed bodies of a package and puts the other forms beside each
//! place.

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};

use finch_diagnostics::lines::FileLines;
use finch_diagnostics::{BytePos, FileId, SourceMap, Span};
use finch_sema::module_loader::LoadedPackage;
use finch_sema::rewrite::{RewriteBodies, Tools, Written};
use finch_sema::visit::mutable::visit_block;
use finch_syntax::allow_comments::AllowMap;

use crate::catalog::Kind;
use crate::change::{Change, ChangePlace, Scope, Selection};
use crate::interface::{Form, Make, Place};
use crate::neighbors::Known;
use crate::places::Body;
use crate::unchanged::UNCHANGED_TRAITS;
use crate::written::WrittenNodes;

/// Changes the code of one package. Each check of a program needs a new one.
pub(crate) struct Mutator {
    scope: Scope,
    selection: Selection,
    /// The forms that this check may make.
    wanted: Wanted,
    state: Mutex<State>,
}

#[derive(Clone)]
pub(crate) enum Wanted {
    AllBut(BTreeSet<ChangePlace>),
    Only(BTreeSet<ChangePlace>),
}

impl Wanted {
    fn has(&self, place: &ChangePlace) -> bool {
        match self {
            Self::AllBut(places) => !places.contains(place),
            Self::Only(places) => places.contains(place),
        }
    }
}

/// What one check has made so far.
#[derive(Default)]
struct State {
    files: HashMap<FileId, File>,
    allowed: Option<AllowMap<Kind>>,
    sources: SourceMap,
    found: Found,
    known: Option<Known>,
}

struct File {
    path: PathBuf,
}

/// The changes of a program. The number of a change is its position plus one,
/// since zero stands for none.
#[derive(Default)]
struct Found {
    changes: Vec<Change>,
    numbers: HashMap<ChangePlace, u32>,
}

impl Mutator {
    pub(crate) fn new(scope: Scope, selection: Selection, wanted: Wanted) -> Self {
        Self {
            scope,
            selection,
            wanted,
            state: Mutex::default(),
        }
    }

    pub(crate) fn changes(&self) -> Vec<Change> {
        std::mem::take(&mut self.state().found.changes)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl RewriteBodies for Mutator {
    fn begin(&self, loaded: &LoadedPackage) {
        let mut asts = std::collections::BTreeMap::new();
        let mut files = HashMap::new();
        for file in loaded.written_files(&self.scope.package) {
            let id = file.span.file;
            if let Some(source) = loaded.source_map.get(id) {
                let path = PathBuf::from(source.name());
                let within = self.scope.within.as_ref();
                if within.is_some_and(|within| !path.starts_with(within)) {
                    continue;
                }
                files.insert(id, File { path });
                asts.insert(id, file);
            }
        }
        *self.state() = State {
            allowed: Some(AllowMap::build(&loaded.source_map, &asts)),
            files,
            sources: loaded.source_map.clone(),
            found: Found::default(),
            known: None,
        };
    }

    fn rewrite(&self, written: Written<'_>, tools: &mut dyn Tools) {
        let state = &mut *self.state();
        let Some(file) = state.files.get(&written.syntax.span.file) else {
            return;
        };
        let is_text = |def| UNCHANGED_TRAITS.iter().any(|known| known.def_id() == def);
        if written.trait_def.is_some_and(is_text) {
            return;
        }
        let known = state.known.get_or_insert_with(|| Known::of(tools));
        let nodes = WrittenNodes::of(written.syntax);
        let mut forms = Forms {
            path: &file.path,
            lines: self.scope.lines.as_ref(),
            selection: &self.selection,
            wanted: &self.wanted,
            allowed: state.allowed.as_ref(),
            sources: &state.sources,
            found: &mut state.found,
        };
        let mut body = Body::new(
            written.module,
            written.kind,
            written.trait_def,
            nodes,
            known,
            &mut forms,
            tools,
        );
        visit_block(written.body, &mut body);
    }
}

/// Asks the catalog about a place and gives each form its number.
pub(crate) struct Forms<'a> {
    path: &'a PathBuf,
    lines: Option<&'a FileLines>,
    selection: &'a Selection,
    wanted: &'a Wanted,
    allowed: Option<&'a AllowMap<Kind>>,
    sources: &'a SourceMap,
    found: &'a mut Found,
}

impl Forms<'_> {
    /// The source of `span`.
    pub(crate) fn text(&self, span: Span) -> String {
        let source = self.sources.get(span.file).map(|file| file.source());
        let text = source.and_then(|text| text.get(span.start.to_usize()..span.end.to_usize()));
        text.unwrap_or_default().to_owned()
    }

    /// Every form of `place` that `fits`, with its number. `show` gives its text.
    pub(crate) fn of(
        &mut self,
        span: Span,
        place: Place<'_>,
        fits: impl Fn(Form) -> bool,
        show: impl Fn(Form) -> String,
    ) -> Vec<(u32, Form)> {
        let mut numbered = Vec::new();
        let (first, last) = (
            self.line(span.file, span.start),
            self.line(span.file, span.end),
        );
        let is_elsewhere = |lines: &FileLines| !lines.has(self.path, first, last);
        if self.lines.is_some_and(is_elsewhere) {
            return numbered;
        }
        for kind in self.selection.iter() {
            let is_allowed = |map: &AllowMap<Kind>| map.is_allowed(self.sources, span, kind);
            if self.allowed.is_some_and(is_allowed) {
                continue;
            }
            let mut said = Vec::new();
            kind.forms(
                place,
                &mut Make {
                    add: &mut |form| said.push(form),
                },
            );
            for (index, form) in (0..).zip(said) {
                if !fits(form) {
                    continue;
                }
                let change = ChangePlace {
                    path: self.path.clone(),
                    start: span.start.raw(),
                    end: span.end.raw(),
                    kind,
                    form: index,
                    line: first,
                };
                if !self.wanted.has(&change) {
                    continue;
                }
                let number = self.found.number(change, place.text(), form, || show(form));
                numbered.push((number, form));
            }
        }
        numbered
    }

    fn line(&self, file: FileId, position: BytePos) -> u32 {
        let file = self.sources.get(file);
        let line = file.map_or(0, |file| file.line_index(position) + 1);
        u32::try_from(line).unwrap_or(u32::MAX)
    }
}

impl Found {
    /// The compiler can put one place of the source into a program twice. Both
    /// have the same number.
    fn number(
        &mut self,
        place: ChangePlace,
        text: &str,
        form: Form,
        show: impl FnOnce() -> String,
    ) -> u32 {
        if let Some(number) = self.numbers.get(&place) {
            return *number;
        }
        self.changes.push(Change {
            place: place.clone(),
            text: text.to_owned(),
            form: show(),
            question: match form {
                Form::Neighbor(neighbor) => Some(neighbor.question.to_owned()),
                _ => None,
            },
        });
        let number = u32::try_from(self.changes.len()).unwrap_or(u32::MAX);
        self.numbers.insert(place, number);
        number
    }
}
