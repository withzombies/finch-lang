//! What the commands that run tests print about places in the source.

use std::path::{Path, PathBuf};

/// Shows a file as somebody in the current folder names it.
pub(super) struct Paths(Vec<PathBuf>);

impl Paths {
    pub(super) fn new(cwd: &Path) -> Self {
        Self(cwd.canonicalize().into_iter().chain([cwd.into()]).collect())
    }

    pub(super) fn show(&self, path: &Path) -> String {
        let mut roots = self.0.iter();
        let short = roots.find_map(|root| path.strip_prefix(root).ok());
        short.unwrap_or(path).display().to_string()
    }
}

/// One line without the space that aligned it. The end of a long text stays,
/// because two forms often differ only there.
pub(super) fn shorten(text: &str, most: usize) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let length = line.chars().count();
    if length <= most {
        return line;
    }
    let half = most / 2;
    let start = line.chars().take(half);
    let end = line.chars().skip(length - half);
    start.chain(" ... ".chars()).chain(end).collect()
}

pub(super) fn count(number: usize, what: &str) -> String {
    let ending = if number == 1 { "" } else { "s" };
    format!("{number} {what}{ending}")
}
