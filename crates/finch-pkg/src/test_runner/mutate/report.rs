//! What `finch mutate` prints.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;
use std::time::Duration;

use finch_mutate::{Change, Dropped, Kind};
use finchc::testing::changes::{Fate, Unready};

use super::super::text::{Paths, count, shorten};

/// The longest text of a place that an entry shows.
const MOST_TEXT: usize = 70;

/// `src/uri/parser.finch:100: `a < b` could be `<=``
fn entry(change: &Change, paths: &Paths) -> String {
    let place = &change.place;
    let (path, line) = (paths.show(&place.path), place.line);
    let short = |text| shorten(text, MOST_TEXT);
    let (text, form) = (short(&change.text), short(&change.form));
    if form.is_empty() {
        return format!("{path}:{line}: `{text}` could be left out");
    }
    format!("{path}:{line}: `{text}` could be `{form}`")
}

pub(super) fn list(changes: &[Change], dropped: &[Dropped], paths: &Paths) -> String {
    let mut out = String::new();
    for change in changes {
        let kind = change.place.kind.name();
        let _ = writeln!(out, "{} ({kind})", entry(change, paths));
    }
    for dropped in dropped {
        let entry = entry(&dropped.change, paths);
        let _ = writeln!(out, "{entry}, which is no program\n    {}", dropped.reason);
    }
    let _ = write!(out, "{}", count(changes.len(), "change"));
    if !dropped.is_empty() {
        let _ = write!(out, ", and {} left out", dropped.len());
    }
    out.push('\n');
    out
}

pub(super) fn unready(tests: &[Unready]) -> String {
    let mut out = String::from("These tests fail without a change, so nothing is measured:\n");
    for test in tests {
        let _ = writeln!(out, "\ntest {}", test.test);
        for line in test.reasons.iter().flat_map(|reason| reason.lines()) {
            let _ = writeln!(out, "  {line}");
        }
        for line in test.output.lines() {
            let _ = writeln!(out, "  | {line}");
        }
    }
    out
}

pub(super) fn report(
    changes: &[(Change, Fate)],
    all: bool,
    time: Duration,
    paths: &Paths,
) -> String {
    let mut lines: BTreeMap<(&Path, u32), Vec<&(Change, Fate)>> = BTreeMap::new();
    for found in changes.iter().filter(|(_, fate)| !fate.is_noticed) {
        let place = &found.0.place;
        let line = lines.entry((&place.path, place.line)).or_default();
        line.push(found);
    }
    let mut out = String::new();
    let missed: usize = lines.values().map(Vec::len).sum();
    let mut shown = 0;
    for mut line in lines.into_values() {
        // The order of the catalog says which question comes first.
        line.sort_by_key(|(change, _)| (change.place.kind, change.place.start));
        let most = if all { line.len() } else { 1 };
        for (change, fate) in line.into_iter().take(most) {
            shown += 1;
            let _ = writeln!(out, "{}\n    {}", entry(change, paths), why(change, fate));
        }
    }
    if shown < missed {
        let rest = missed - shown;
        let these = if rest == 1 { "it" } else { "them" };
        let _ = writeln!(out, "{rest} more in these lines. `--all` shows {these}");
    }
    let total = count(changes.len(), "change");
    let noticed = changes.len() - missed;
    let seconds = time.as_secs_f64();
    let _ = writeln!(
        out,
        "{total}: {noticed} noticed, {missed} not. {seconds:.1} s"
    );
    out
}

/// Why no test noticed a change, and what a test could try.
fn why(change: &Change, fate: &Fate) -> String {
    let reason = reason(change, fate);
    match &change.question {
        Some(question) => format!("{reason}. {question}"),
        None => reason,
    }
}

fn reason(change: &Change, fate: &Fate) -> String {
    let come = match fate.reached {
        0 => return "no test comes here".to_owned(),
        1 => "1 test comes here".to_owned(),
        many => format!("{many} tests come here"),
    };
    if fate.could_notice == 0 {
        let kind: Kind = change.place.kind;
        return format!("{come}, and {}", kind.unseen(&change.form));
    }
    let pass = if fate.reached == 1 {
        "it passes"
    } else {
        "all of them pass"
    };
    format!("{come}, and {pass} with the change")
}
