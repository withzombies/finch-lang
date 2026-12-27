//! Repair errors before the rules run. Only an edit that the compiler marked
//! as safe counts, and only after a second check shows that its error is gone
//! and that nothing new is wrong at the same place. The other errors stay.

use std::collections::{BTreeMap, BTreeSet};

use finch_diagnostics::{Diagnostic, DiagnosticBag, SourceMap, Span, TextEdit};
use finch_sema::{PackageInput, SemaConfig, SemaOutput, check_package};

use super::{FixPlan, check_overlay, render};
use crate::LintConfig;

type Target<'a> = (&'a PackageInput, &'a BTreeSet<String>);

/// A diagnostic with its place, by file name. Two targets can share a file.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) struct Problem {
    file: String,
    start: usize,
    end: usize,
    pub(super) code: &'static str,
    message: String,
}

impl Problem {
    fn new(map: &SourceMap, error: &Diagnostic) -> Option<Self> {
        let span = error.primary_span()?;
        Some(Self {
            file: map.get(span.file)?.name().to_string(),
            start: span.start.to_usize(),
            end: span.end.to_usize(),
            code: error.code.map_or("", |code| code.as_str()),
            message: error.message.clone(),
        })
    }
}

fn problems(outputs: &[SemaOutput]) -> BTreeSet<Problem> {
    outputs
        .iter()
        .flat_map(|output| {
            let errors = output.diagnostics.diagnostics().iter();
            errors
                .filter(|d| d.is_error())
                .filter_map(|d| Problem::new(&output.source_map, d))
        })
        .collect()
}

/// The safe edits of an error or a lint warning, applied together.
#[derive(Clone, Debug)]
pub(super) struct Repair {
    pub(super) problem: Problem,
    /// From the first change to the last one.
    pub(super) cover: Span,
    edits: Vec<TextEdit>,
}

impl Repair {
    pub(super) fn new(map: &SourceMap, error: &Diagnostic) -> Option<Self> {
        let edits = error.safe_edits()?;
        let (first, last) = (edits.first()?.span, edits.last()?.span);
        let ordered = edits.is_sorted_by(|a, b| a.span.end <= b.span.start);
        if !ordered || edits.iter().any(|edit| edit.span.file != first.file) {
            return None;
        }
        Some(Self {
            problem: Problem::new(map, error)?,
            cover: Span::new(first.file, first.start, last.end),
            edits: edits.to_vec(),
        })
        .filter(|repair| {
            map.get(first.file)
                .is_some_and(|file| file.name() == repair.problem.file)
        })
    }

    /// `cover` with its new text.
    pub(super) fn edit(&self, source: &str) -> Option<(Span, String)> {
        let mut text = String::new();
        let mut at = self.cover.start.to_usize();
        for edit in &self.edits {
            text.push_str(source.get(at..edit.span.start.to_usize())?);
            text.push_str(&edit.text);
            at = edit.span.end.to_usize();
        }
        Some((self.cover, text))
    }
}

/// Where a place of the old text is after a batch of repairs.
struct Moves(BTreeMap<String, Vec<(usize, usize, usize)>>);

impl Moves {
    fn new(batch: &[Repair]) -> Self {
        let mut files = BTreeMap::<String, Vec<_>>::new();
        for repair in batch {
            let moves = files.entry(repair.problem.file.clone()).or_default();
            for edit in &repair.edits {
                let range = edit.span.range();
                moves.push((range.start, range.end, edit.text.len()));
            }
        }
        Self(files)
    }

    /// `after` says on which side of new text a place at its edge belongs.
    fn place(&self, file: &str, old: usize, after: bool) -> usize {
        let (mut added, mut removed) = (0, 0);
        for &(start, end, length) in self.0.get(file).into_iter().flatten() {
            if end < old || (end == old && after) {
                added += length;
                removed += end - start;
            }
        }
        old + added - removed
    }

    /// A problem that lies inside a repaired expression.
    fn inner(&self, problem: &Problem) -> Problem {
        Problem {
            start: self.place(&problem.file, problem.start, true),
            end: self.place(&problem.file, problem.end, false),
            ..problem.clone()
        }
    }

    /// The whole range, with new text at its edges.
    fn outer(&self, file: &str, start: usize, end: usize) -> (usize, usize) {
        (self.place(file, start, false), self.place(file, end, true))
    }
}

/// Did the repair remove its error, and add none inside its range?
fn holds(
    repair: &Repair,
    moves: &Moves,
    before: &BTreeSet<Problem>,
    after: &BTreeSet<Problem>,
) -> bool {
    let own = &repair.problem;
    let same = moves.outer(&own.file, own.start, own.end);
    let cover = repair.cover.range();
    let (start, end) = moves.outer(&own.file, cover.start, cover.end);
    let known: BTreeSet<_> = before
        .iter()
        .filter(|problem| *problem != own)
        .map(|problem| moves.inner(problem))
        .collect();
    after.iter().filter(|p| p.file == own.file).all(|problem| {
        let again = problem.code == own.code && (problem.start, problem.end) == same;
        let inside = start <= problem.start && problem.end <= end;
        !again && (!inside || known.contains(problem))
    })
}

fn parses(source: &str) -> bool {
    let mut bag = DiagnosticBag::new();
    finch_syntax::parse_source(finch_diagnostics::FileId::new(0), source, &mut bag);
    !bag.has_errors()
}

impl FixPlan {
    pub(super) fn check(&self, input: &PackageInput, config: &LintConfig) -> SemaOutput {
        if self.files.is_empty() {
            check_package(
                input,
                SemaConfig {
                    target: config.target,
                },
            )
        } else {
            check_overlay(input, config)
        }
    }

    fn check_targets(&self, targets: &[Target<'_>], config: &LintConfig) -> Vec<SemaOutput> {
        targets
            .iter()
            .map(|&(original, _)| {
                let mut input = original.clone();
                self.overlay(&mut input);
                self.check(&input, config)
            })
            .collect()
    }

    /// Apply safe repairs until none is left. An outer one waits for the
    /// inner one, and another error can appear only after a repair, so check
    /// again after each batch. Return the errors that remain.
    pub(super) fn repair(
        &mut self,
        targets: &[Target<'_>],
        config: &LintConfig,
        passes: usize,
    ) -> Result<Option<String>, String> {
        let mut refused = BTreeSet::<Problem>::new();
        let mut outputs = self.check_targets(targets, config);
        let mut one_by_one = false;
        // A batch that fails is tried again without its bad repairs.
        for _ in 0..passes * 2 {
            let mut batch = collect(targets, &outputs, &refused);
            if one_by_one {
                batch.truncate(1);
            }
            if batch.is_empty() {
                break;
            }
            let candidate = self.with(&outputs, &batch)?;
            let checked = candidate.check_targets(targets, config);
            let moves = Moves::new(&batch);
            let (before, after) = (problems(&outputs), problems(&checked));
            let unread = batch.iter().any(|repair| {
                let file = &repair.problem.file;
                let edited = candidate.files.get(file).map(|change| &change.edited);
                edited.is_some_and(|text| !parses(text))
                    && source_of(&outputs, file).is_some_and(parses)
            });
            let bad: Vec<_> = batch
                .iter()
                .filter(|repair| {
                    (unread && batch.len() == 1) || !holds(repair, &moves, &before, &after)
                })
                .map(|repair| repair.problem.clone())
                .collect();
            if !bad.is_empty() {
                refused.extend(bad);
            } else if unread {
                one_by_one = true;
            } else {
                refused = refused.iter().map(|problem| moves.inner(problem)).collect();
                *self = candidate;
                outputs = checked;
            }
        }
        let Some(failed) = outputs.iter().find(|output| !output.is_ok()) else {
            return Ok(None);
        };
        let details = render(failed);
        if self.count == 0 {
            return Err(format!(
                "{details}No fixes written. The input failed to type-check."
            ));
        }
        Ok(Some(details))
    }

    /// This plan with a batch of repairs on top.
    fn with(&self, outputs: &[SemaOutput], batch: &[Repair]) -> Result<Self, String> {
        let mut plan = self.clone();
        let mut files = BTreeMap::<&str, Vec<_>>::new();
        for repair in batch {
            files.entry(&repair.problem.file).or_default().push(repair);
        }
        for (name, repairs) in files {
            let source = source_of(outputs, name).unwrap_or_default();
            let edits = repairs
                .into_iter()
                .filter_map(|repair| repair.edit(source))
                .collect();
            plan.rewrite(name.to_string(), source.to_string(), edits)?;
        }
        Ok(plan)
    }
}

fn source_of<'a>(outputs: &'a [SemaOutput], name: &str) -> Option<&'a str> {
    outputs.iter().find_map(|output| {
        let mut files = output.source_map.files().iter();
        Some(files.find(|file| file.name() == name)?.source())
    })
}

/// The repairs of the selected files that do not overlap, inner ones first.
fn collect(
    targets: &[Target<'_>],
    outputs: &[SemaOutput],
    refused: &BTreeSet<Problem>,
) -> Vec<Repair> {
    let mut found = Vec::<Repair>::new();
    for (&(_, selected), output) in targets.iter().zip(outputs) {
        for error in output.diagnostics.diagnostics() {
            if let Some(repair) = Repair::new(&output.source_map, error)
                && selected.contains(&repair.problem.file)
                && repair.problem.file.ends_with(".finch")
                && !refused.contains(&repair.problem)
                && !found.iter().any(|other| other.problem == repair.problem)
            {
                found.push(repair);
            }
        }
    }
    let place = |repair: &Repair| {
        let cover = repair.cover.range();
        (
            repair.problem.file.clone(),
            cover.end,
            std::cmp::Reverse(cover.start),
        )
    };
    found.sort_by_key(place);
    let mut batch = Vec::<Repair>::new();
    for repair in found {
        let free = batch.last().is_none_or(|last| {
            last.problem.file != repair.problem.file || last.cover.end <= repair.cover.start
        });
        if free {
            batch.push(repair);
        }
    }
    batch
}
