//! The list that `finch test --coverage` prints.

use std::fmt::Write as _;

use std::collections::BTreeMap;

use finch_syntax::places::{Place, PlaceKind};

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
            let entries = entries(file, &package.states(path, file), shares);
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
        out.push_str(&never_missing(package, shares));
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
fn entries(file: &FileCoverage, states: &[State], each: bool) -> String {
    let mut groups = groups(file, states, each);
    groups.sort_by_key(|group| (group.first(), group.last()));
    let rows: Vec<_> = groups
        .iter()
        .map(|group| {
            let lines = match (group.first(), group.last()) {
                (first, last) if first == last => first.to_string(),
                (first, last) => format!("{first}-{last}"),
            };
            let (name, why) = group.text(file);
            (lines, name, why)
        })
        .collect();
    let width = |of: fn(&(String, String, String)) -> usize| rows.iter().map(of).max().unwrap_or(0);
    let lines = width(|row| row.0.len());
    let names = width(|row| row.1.chars().count());
    let mut out = String::new();
    for (line, name, why) in &rows {
        let _ = writeln!(out, "  {line:<lines$}  {name:<names$}  {why}");
    }
    out
}

/// The places that share one line of the list, in the order of the walk.
struct Group<'a>(Vec<&'a Place>);

impl Group<'_> {
    fn first(&self) -> u32 {
        self.0.iter().map(|place| place.first).min().unwrap_or(0)
    }

    fn last(&self) -> u32 {
        self.0.iter().map(|place| place.last).max().unwrap_or(0)
    }

    /// What it is, and why it is in the list.
    fn text(&self, file: &FileCoverage) -> (String, String) {
        let count = self.0.len();
        match self.0.as_slice() {
            [first, .., last] if first.kind == PlaceKind::Arm => (
                format!("{} to {}", named(first), named(last)),
                format!("{count} cases never run"),
            ),
            [first, _, ..] => {
                let function = file.function_of(first).map_or(String::new(), named);
                (function, format!("{count} calls never fail"))
            }
            [only] => (named(only), only.kind.unreached().to_owned()),
            [] => (String::new(), String::new()),
        }
    }
}

/// What shares a line, unless `each` place gets its own: neighbours of one
/// `match`, because these are often a table, and the calls of one function that
/// never fail, because one test with a broken connection reaches many of them.
fn groups<'a>(file: &'a FileCoverage, states: &[State], each: bool) -> Vec<Group<'a>> {
    let mut groups: Vec<Group<'a>> = Vec::new();
    // The group that the next arm of a decision can join.
    let mut arms = BTreeMap::new();
    let mut calls = BTreeMap::new();
    for (place, state) in file.places.iter().zip(states) {
        let is_arm = place.kind == PlaceKind::Arm;
        if *state != State::Untested && !(each && *state == State::NeverMissing) {
            if is_arm {
                arms.remove(&place.decision);
            }
            continue;
        }
        let own = groups.len();
        let group = match place.kind {
            _ if each => own,
            PlaceKind::Arm => *arms.entry(place.decision).or_insert(own),
            PlaceKind::Error | PlaceKind::MapError => {
                let function = file.function_of(place).map(|function| function.decision);
                *calls.entry(function).or_insert(own)
            }
            _ => own,
        };
        match groups.get_mut(group) {
            Some(group) => group.0.push(place),
            None => groups.push(Group(vec![place])),
        }
    }
    groups
}

/// `uri: 5 places that no test reaches, of 214, and 2 allowed`
fn total(package: &PackageCoverage) -> String {
    let name = &package.name;
    let files = package.files.iter();
    let all = files.flat_map(|(path, file)| package.counts(path, file));
    let all = all.filter(|counts| *counts).count();
    let allowed = package.number(State::Allowed);
    let untested = package.number(State::Untested);
    let is_all = untested + allowed + package.number(State::NeverMissing) == 0;
    let these = if untested == 1 { "place" } else { "places" };
    let (lines, no_code) = match package.changed {
        Some(_) => (" on changed lines", "no changed line has code"),
        None => ("", "no code"),
    };
    let mut out = match untested {
        _ if all == 0 => format!("{name}: {no_code} that a test could reach"),
        _ if is_all => {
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

/// `uri: in 2 more places a value is never missing, listed with -v`
fn never_missing(package: &PackageCoverage, is_listed: bool) -> String {
    let places = match package.number(State::NeverMissing) {
        0 => return String::new(),
        1 => "1 more place".to_owned(),
        number => format!("{number} more places"),
    };
    let how = if is_listed { "" } else { ", listed with -v" };
    format!(
        "{}: in {places} a value is never missing{how}\n",
        package.name
    )
}
