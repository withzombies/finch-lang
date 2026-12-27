//! Where an initializer makes the object or the struct value that `self`
//! names. Before that, each field has a slot of its own. A class must be made
//! once on each path, since a second object would have another identity. The
//! statement that sets the last field is the only place that every later use
//! of `self` passes. An initializer that never uses the whole `self` does
//! not need one: its `return` puts the fields together.

use std::collections::{BTreeMap, BTreeSet};

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span, codes};

/// The statements that can have set the last field on the paths to a place.
/// Empty if a field may still be missing.
pub(crate) type Completions = BTreeSet<Span>;

#[derive(Debug, Default)]
pub(crate) struct SelfBuilds {
    /// Completions that a use of `self` relies on, with the first such use.
    used: BTreeMap<Span, Span>,
    /// Completions that meet. The code after them needs one answer to
    /// whether `self` exists.
    joined: Vec<Completions>,
    /// Completions on a path that meets another where a field is missing.
    lost: Completions,
}

impl SelfBuilds {
    pub fn record_use(&mut self, completions: &Completions, span: Span) {
        for &completion in completions {
            self.used.entry(completion).or_insert(span);
        }
    }

    pub fn join(&mut self, a: &Completions, b: &Completions) -> Completions {
        if a.is_empty() || b.is_empty() {
            self.leave(a);
            self.leave(b);
            return Completions::new();
        }
        let both: Completions = a | b;
        if a != b && !self.joined.contains(&both) {
            self.joined.push(both.clone());
        }
        both
    }

    /// The path goes on to a place that others reach without every field.
    pub fn leave(&mut self, completions: &Completions) {
        self.lost.extend(completions);
    }

    /// The statements after which `self` has to exist.
    pub fn finish(mut self, bag: &mut DiagnosticBag) -> Vec<Span> {
        loop {
            let before = self.used.len();
            for group in &self.joined {
                if let Some(&span) = group.iter().find_map(|c| self.used.get(c)) {
                    for &completion in group {
                        self.used.entry(completion).or_insert(span);
                    }
                }
            }
            if self.used.len() == before {
                break;
            }
        }
        let early: BTreeSet<Span> = self
            .used
            .iter()
            .filter(|(completion, _)| self.lost.contains(completion))
            .map(|(_, &span)| span)
            .collect();
        for span in early {
            bag.emit(
                Diagnostic::error(
                    "cannot use `self` in a branch or loop if other paths set its fields later",
                )
                .with_code(codes::E0326)
                .with_primary_label(span, "only this path has set every field")
                .with_help("set every field before the branch or loop, or use `self` after it"),
            );
        }
        self.used.into_keys().collect()
    }
}
