//! Changes of a small program, as short texts.
#![allow(dead_code)]

use finch_mutate::{Changed, Kind, Scope, Selection, check_changed};
use finch_sema::{ImportGraph, PackageInput, SemaConfig};

pub fn changes(source: &str, kinds: impl IntoIterator<Item = Kind>) -> Changed {
    let input = PackageInput::single_file("app.finch".to_owned(), source.to_owned());
    let scope = Scope {
        package: input.package_name.clone(),
        within: None,
        lines: None,
    };
    let kinds = Selection::of(kinds);
    let config = SemaConfig::default();
    check_changed(&input, config, ImportGraph::Tests, &scope, &kinds)
}

/// Each change as `text: form`, in the order of the source.
fn texts(source: &str, kinds: impl IntoIterator<Item = Kind>) -> Vec<String> {
    let mut changed = changes(source, kinds);
    let diagnostics = &changed.sema.diagnostics;
    assert!(!diagnostics.has_errors(), "{diagnostics:?}");
    assert_eq!(changed.dropped, []);
    changed.changes.sort_by_key(|change| {
        let place = &change.place;
        (
            place.start,
            std::cmp::Reverse(place.end),
            place.kind,
            place.form,
        )
    });
    let changes = changed.changes.iter();
    changes
        .map(|change| format!("{}: {}", change.text, change.form))
        .collect()
}

/// The changes of one kind.
pub fn of(kind: Kind, source: &str) -> Vec<String> {
    texts(source, [kind])
}

/// The changes that run without being asked for.
pub fn all(source: &str) -> Vec<String> {
    texts(source, Kind::default_set())
}
