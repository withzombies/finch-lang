//! The places as an LCOV file, which editors and services read.
//!
//! The field for how often a line ran holds how many tests came there. `FN` is the
//! form that every version of `lcov` reads.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;

use finch_syntax::places::PlaceKind;

use super::{FileCoverage, PackageCoverage};

/// All files of `packages`, with their paths from `root` on.
pub(super) fn text(packages: &[PackageCoverage], root: &Path) -> String {
    let mut out = String::new();
    // Two packages of a workspace have no file in common.
    for (path, file) in packages.iter().flat_map(|package| &package.files) {
        let path = path.strip_prefix(root).unwrap_or(path);
        let _ = writeln!(out, "TN:\nSF:{}", path.display());
        functions(&mut out, file);
        branches(&mut out, file);
        lines(&mut out, file);
        out.push_str("end_of_record\n");
    }
    out
}

/// How many there are, and to how many of them some test came.
fn totals(out: &mut String, name: &str, tests: &[u32]) {
    let reached = tests.iter().filter(|tests| **tests > 0).count();
    let _ = writeln!(out, "{name}F:{}\n{name}H:{reached}", tests.len());
}

fn functions(out: &mut String, file: &FileCoverage) {
    let places = file.places.iter().zip(&file.tests);
    let functions = places.filter(|(place, _)| place.kind == PlaceKind::Function);
    let mut names = BTreeSet::new();
    let mut rows = Vec::new();
    for (place, tests) in functions {
        let line = place.decided.0;
        let mut name = place.text.split_whitespace().collect::<Vec<_>>().join(" ");
        // Labels tell two functions of one name apart, and here the line does.
        if !names.insert(name.clone()) {
            let _ = write!(name, " in line {line}");
        }
        let _ = writeln!(out, "FN:{line},{name}");
        rows.push((name, *tests));
    }
    for (name, tests) in &rows {
        let _ = writeln!(out, "FNDA:{tests},{name}");
    }
    let tests: Vec<_> = rows.into_iter().map(|(_, tests)| tests).collect();
    totals(out, "FN", &tests);
}

fn branches(out: &mut String, file: &FileCoverage) {
    let mut known = BTreeMap::new();
    let mut all = Vec::new();
    for (place, tests) in file.places.iter().zip(&file.tests) {
        if !place.kind.is_branch() {
            continue;
        }
        let number = known.entry(place.decision).or_insert(0);
        let (line, decision) = (place.decided.0, place.decision);
        let _ = write!(out, "BRDA:{line},{decision},{number},");
        *number += 1;
        // A decision that nobody made says nothing about its ways.
        let around = place.around.map_or(0, |around| file.tests[around as usize]);
        let _ = match (around, tests) {
            (0, 0) => writeln!(out, "-"),
            _ => writeln!(out, "{tests}"),
        };
        all.push(*tests);
    }
    totals(out, "BR", &all);
}

/// Several places can share a line. Then it ran if one of them did, and the
/// branches tell the rest.
fn lines(out: &mut String, file: &FileCoverage) {
    let mut lines: BTreeMap<u32, u32> = BTreeMap::new();
    for (place, tests) in file.places.iter().zip(&file.tests) {
        for line in &place.lines {
            let most = lines.entry(*line).or_default();
            *most = (*most).max(*tests);
        }
    }
    for (line, tests) in &lines {
        let _ = writeln!(out, "DA:{line},{tests}");
    }
    totals(out, "L", &lines.into_values().collect::<Vec<_>>());
}
