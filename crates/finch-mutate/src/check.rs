//! Type check a package with all of its changes and leave out those that do not
//! pass.

use std::collections::BTreeSet;
use std::sync::Arc;

use finch_diagnostics::{DiagnosticBag, Severity};
use finch_sema::rewrite::check_package_changed;
use finch_sema::{ImportGraph, PackageInput, SemaConfig, SemaOutput, check_package_for};

use crate::change::{Change, ChangePlace, Dropped, Selection};
use crate::rewriter::{Mutator, Wanted};

/// A checked package that holds changes of itself.
pub struct Changed {
    pub sema: SemaOutput,
    /// The change with the number `n` is at `n - 1`.
    pub changes: Vec<Change>,
    /// Forms that are no Finch program, with the reason.
    pub dropped: Vec<Dropped>,
}

/// Check `input` with other forms of the code in `package`. A package with a
/// mistake of its own comes back as it is, with its diagnostics and no change.
pub fn check_changed(
    input: &PackageInput,
    config: SemaConfig,
    graph: ImportGraph,
    package: &str,
    selection: &Selection,
) -> Changed {
    let mut search = Search {
        check: &|wanted| {
            let mutator = Mutator::new(package.to_owned(), selection.clone(), wanted);
            let mutator = Arc::new(mutator);
            let sema = check_package_changed(input, config, graph, mutator.clone());
            (sema, mutator.changes())
        },
        refused: BTreeSet::new(),
        dropped: Vec::new(),
    };
    let (sema, changes) = (search.check)(Wanted::AllBut(BTreeSet::new()));
    if !sema.diagnostics.has_errors() {
        return Changed {
            sema,
            changes,
            dropped: Vec::new(),
        };
    }
    let plain = check_package_for(input, config, graph);
    if plain.diagnostics.has_errors() {
        return Changed {
            sema: plain,
            changes: Vec::new(),
            dropped: Vec::new(),
        };
    }
    // An error in one body can keep the checker from the ones after it, so the
    // program without the refused forms can still have more of them.
    let mut changes = changes;
    loop {
        search.refuse(&changes);
        let (sema, found) = (search.check)(Wanted::AllBut(search.refused.clone()));
        if !sema.diagnostics.has_errors() {
            return Changed {
                sema,
                changes: found,
                dropped: search.dropped,
            };
        }
        changes = found;
    }
}

struct Search<'a> {
    check: &'a dyn Fn(Wanted) -> (SemaOutput, Vec<Change>),
    refused: BTreeSet<ChangePlace>,
    dropped: Vec<Dropped>,
}

impl Search<'_> {
    /// Find one form among `changes` that the checks refuse, by halves. A check
    /// that stops early never told what comes later, so each check makes only
    /// forms that are known.
    fn refuse(&mut self, changes: &[Change]) {
        // The first `good` changes pass together, and the first `bad` do not.
        let (mut good, mut bad) = (0, changes.len());
        let mut reason = None;
        while reason.is_none() || bad - good > 1 {
            let middle = match reason {
                None => bad,
                Some(_) => good + (bad - good) / 2,
            };
            let places = changes.iter().take(middle);
            let places = places.map(|change| change.place.clone()).collect();
            let (sema, _) = (self.check)(Wanted::Only(places));
            match first_error(&sema.diagnostics) {
                Some(error) => (bad, reason) = (middle, Some(error)),
                None if middle == bad => break,
                None => good = middle,
            }
        }
        if let Some(change) = bad.checked_sub(1).and_then(|last| changes.get(last)) {
            self.refused.insert(change.place.clone());
            self.dropped.push(Dropped {
                change: change.clone(),
                reason: reason.unwrap_or_default(),
            });
        }
    }
}

/// The first error, or `None` if there is none.
fn first_error(diagnostics: &DiagnosticBag) -> Option<String> {
    let mut all = diagnostics.diagnostics().iter();
    let error = all.find(|diagnostic| diagnostic.severity == Severity::Error);
    error.map(|error| match error.code {
        Some(code) => format!("{code}: {}", error.message),
        None => error.message.clone(),
    })
}
