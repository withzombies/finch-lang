//! Lines of some files, such as those that differ from another version.

use std::collections::BTreeMap;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};

/// The first line of a file is 1.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileLines(BTreeMap<PathBuf, Vec<RangeInclusive<u32>>>);

impl FileLines {
    pub fn add(&mut self, path: PathBuf, lines: RangeInclusive<u32>) {
        self.0.entry(path).or_default().push(lines);
    }

    pub fn add_file(&mut self, path: PathBuf) {
        self.add(path, 1..=u32::MAX);
    }

    /// Whether one of the lines from `first` to `last` is among these.
    pub fn has(&self, path: &Path, first: u32, last: u32) -> bool {
        let ranges = self.0.get(path).into_iter().flatten();
        let mut ranges = ranges.filter(|range| *range.start() <= last && first <= *range.end());
        ranges.next().is_some()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&Path, &[RangeInclusive<u32>])> {
        let files = self.0.iter();
        files.map(|(path, ranges)| (path.as_path(), ranges.as_slice()))
    }
}
