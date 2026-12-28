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
            let counts = package.counts(path, file);
            let entries = entries(file, &package.states(path, file));
            let is_named = shares && counts.contains(&true);
            if entries.is_empty() && !is_named {
                continue;
            }
            is_empty = false;
            out.push_str(&paths.show(path));
            if shares {
                let all = counts.iter().filter(|counts| **counts).count();
                let reached = file.tests.iter().zip(&counts);
                let reached = reached.filter(|(tests, counts)| **tests > 0 && **counts);
                let _ = write!(out, ": {} of {all}", reached.count());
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
fn entries(file: &FileCoverage, states: &[State]) -> String {
    let places = file.places.iter().zip(states);
    let untested = places.filter(|(_, state)| **state == State::Untested);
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
    let files = package.files.iter();
    let all = files.flat_map(|(path, file)| package.counts(path, file));
    let all = all.filter(|counts| *counts).count();
    let allowed = package.number(State::Allowed);
    let untested = package.number(State::Untested);
    let these = if untested == 1 { "place" } else { "places" };
    let (lines, no_code) = match package.changed {
        Some(_) => (" on changed lines", "no changed line has code"),
        None => ("", "no code"),
    };
    let mut out = match untested {
        _ if all == 0 => format!("{name}: {no_code} that a test could reach"),
        0 if allowed == 0 => {
            let all = count(all, "place");
            format!("{name}: tests reach all of {all}{lines}")
        }
        _ => format!("{name}: {untested} {these} that no test reaches, of {all}{lines}"),
    };
    if allowed > 0 {
        let _ = write!(out, ", and {allowed} allowed");
    }
    out
}
