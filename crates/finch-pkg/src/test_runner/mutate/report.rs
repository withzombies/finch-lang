//! What `finch mutate` prints.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use finch_mutate::{Change, Dropped, Kind};
use finchc::testing::changes::{Fate, Unready};

/// The longest text of a place that an entry shows.
const MOST_TEXT: usize = 70;

/// Shows a file as somebody in the current folder names it.
pub(super) struct Paths(Vec<PathBuf>);

impl Paths {
    pub(super) fn new(cwd: &Path) -> Self {
        Self(cwd.canonicalize().into_iter().chain([cwd.into()]).collect())
    }

    fn show(&self, path: &Path) -> String {
        let mut roots = self.0.iter();
        let short = roots.find_map(|root| path.strip_prefix(root).ok());
        short.unwrap_or(path).display().to_string()
    }

    /// `src/uri/parser.finch:100: `a < b` could be `<=``
    fn entry(&self, change: &Change) -> String {
        let place = &change.place;
        let (path, line) = (self.show(&place.path), place.line);
        let (text, form) = (shorten(&change.text), shorten(&change.form));
        format!("{path}:{line}: `{text}` could be `{form}`")
    }
}

/// One line without the space that aligned it. The end of a long text stays,
/// because two forms often differ only there.
fn shorten(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let length = line.chars().count();
    if length <= MOST_TEXT {
        return line;
    }
    let half = MOST_TEXT / 2;
    let start = line.chars().take(half);
    let end = line.chars().skip(length - half);
    start.chain(" ... ".chars()).chain(end).collect()
}

pub(super) fn list(changes: &[Change], dropped: &[Dropped], paths: &Paths) -> String {
    let mut out = String::new();
    for change in changes {
        let kind = change.place.kind.name();
        let _ = writeln!(out, "{} ({kind})", paths.entry(change));
    }
    for dropped in dropped {
        let entry = paths.entry(&dropped.change);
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
            let _ = writeln!(out, "{}\n    {}", paths.entry(change), why(change, fate));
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

/// Why no test noticed a change.
fn why(change: &Change, fate: &Fate) -> String {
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

pub(super) fn count(number: usize, what: &str) -> String {
    let ending = if number == 1 { "" } else { "s" };
    format!("{number} {what}{ending}")
}
