//! One change, as the report and the runner see it.

use std::collections::BTreeSet;
use std::path::PathBuf;

use finch_diagnostics::lines::FileLines;
use serde::{Deserialize, Serialize};

use crate::catalog::Kind;

/// Another form at one place of a program.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    pub place: ChangePlace,
    /// The source of the place.
    pub text: String,
    /// The source of what could stand there, or only its operator.
    pub form: String,
    /// What a test could try, if the library knows it.
    pub question: Option<String>,
}

/// What makes a change the same one in two programs. A package has one program
/// for each of its suites, and each program has numbers of its own.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ChangePlace {
    pub path: PathBuf,
    pub start: u32,
    pub end: u32,
    pub kind: Kind,
    /// Its place among the forms that the kind has there.
    pub form: u32,
    /// The line of `start`, from one on.
    pub line: u32,
}

/// A form that the checks after the types refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dropped {
    pub change: Change,
    pub reason: String,
}

/// Which kinds a run makes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selection(BTreeSet<Kind>);

impl Default for Selection {
    fn default() -> Self {
        Self::of(Kind::default_set())
    }
}

impl Selection {
    pub fn of(kinds: impl IntoIterator<Item = Kind>) -> Self {
        Self(kinds.into_iter().collect())
    }

    pub fn contains(&self, kind: Kind) -> bool {
        self.0.contains(&kind)
    }

    pub fn iter(&self) -> impl Iterator<Item = Kind> {
        self.0.iter().copied()
    }
}

/// Whose code changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope {
    /// The name of the package. No other one changes, and no test.
    pub package: String,
    /// Only this file, or the files in this folder.
    pub within: Option<PathBuf>,
    /// Only code on these lines.
    pub lines: Option<FileLines>,
}
