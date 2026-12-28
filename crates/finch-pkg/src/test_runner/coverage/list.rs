//! The list that `finch test --coverage` prints.

use std::fmt::Write as _;

use super::super::text::{Paths, count};
use super::{FileCoverage, PackageCoverage, State, named};

pub(super) fn text(
    packages: &[PackageCoverage],
    paths: &Paths,
    shares: bool,
    failed: usize,
) -> String {
    let mut out = String::new();
    for package in packages {
        let mut is_empty = true;
        for (path, file) in &package.files {
            let entries = entries(file);
            if entries.is_empty() && !shares {
                continue;
            }
            is_empty = false;
            out.push_str(&paths.show(path));
            if shares {
                let reached = file.tests.iter().filter(|tests| **tests > 0).count();
                let _ = write!(out, ": {reached} of {}", file.places.len());
            }
            out.push('\n');
            out.push_str(&entries);
        }
        if !is_empty {
            out.push('\n');
        }
        out.push_str(&total(package));
        out.push('\n');
    }
    if failed > 0 {
        let failed = count(failed, "test");
        let _ = writeln!(
            out,
            "{failed} failed and may have stopped early, so the list can have too many entries"
        );
    }
    out
}

/// `  171-173  func isAsciiDigit   no test calls it`
fn entries(file: &FileCoverage) -> String {
    let places = file.places.iter().zip(file.states());
    let untested = places.filter(|(_, state)| *state == State::Untested);
    let mut untested: Vec<_> = untested.map(|(place, _)| place).collect();
    untested.sort_by_key(|place| (place.first, place.last));
    let rows: Vec<_> = untested
        .into_iter()
        .map(|place| {
            let lines = match (place.first, place.last) {
                (first, last) if first == last => first.to_string(),
                (first, last) => format!("{first}-{last}"),
            };
            (lines, named(place), place.kind.unreached())
        })
        .collect();
    let width = |of: fn(&(String, String, &str)) -> usize| rows.iter().map(of).max().unwrap_or(0);
    let lines = width(|row| row.0.len());
    let names = width(|row| row.1.chars().count());
    let mut out = String::new();
    for (line, name, why) in &rows {
        let _ = writeln!(out, "  {line:<lines$}  {name:<names$}  {why}");
    }
    out
}

/// `uri: 5 places that no test reaches, of 214, and 2 allowed`
fn total(package: &PackageCoverage) -> String {
    let name = &package.name;
    let all: usize = package.files.values().map(|file| file.places.len()).sum();
    let allowed = package.files.values().flat_map(FileCoverage::states);
    let allowed = allowed.filter(|state| *state == State::Allowed).count();
    let untested = package.untested();
    let these = if untested == 1 { "place" } else { "places" };
    let mut out = match untested {
        _ if all == 0 => format!("{name}: no code that a test could reach"),
        0 if allowed == 0 => format!("{name}: tests reach all of {}", count(all, "place")),
        _ => format!("{name}: {untested} {these} that no test reaches, of {all}"),
    };
    if allowed > 0 {
        let _ = write!(out, ", and {allowed} allowed");
    }
    out
}
