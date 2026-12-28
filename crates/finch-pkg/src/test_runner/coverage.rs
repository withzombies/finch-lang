//! `finch test --coverage`: which places of a package does no test come to?
//!
//! The test programs note each place once in every process. Here is one number for
//! each place: how many tests came to it.

mod list;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use finch_diagnostics::{DiagnosticBag, SourceMap};
use finch_sema::target_env_for;
use finch_syntax::parse_with_target;
use finch_syntax::places::{self, FilePlaces, Place, PlaceKind};
use finchc::live::ScopedDir;
use finchc::testing::Tally;

use super::text::Paths;
use super::{TestRunOptions, run_suites};
use crate::linker::{BuildConfig, BuildError, read_source};
use crate::workspace::{PackageInfo, Workspace};

/// What `finch test --coverage` shows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CoverageOptions {
    /// Files are shown as somebody in this folder names them.
    pub cwd: PathBuf,
    /// Also show the share of each file.
    pub shares: bool,
}

/// The places of one package.
pub struct PackageCoverage {
    pub name: String,
    pub files: BTreeMap<PathBuf, FileCoverage>,
}

/// The places of one file.
pub struct FileCoverage {
    pub places: Vec<Place>,
    /// How many tests came to each of them.
    pub tests: Vec<u32>,
}

/// What the list says of a place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Reached,
    Untested,
    /// Somebody wrote that it needs no test.
    Allowed,
    /// Nothing comes to the place around it, which has an entry already.
    Inside,
}

impl PackageCoverage {
    pub(super) fn new(name: String) -> Self {
        Self {
            name,
            files: BTreeMap::new(),
        }
    }

    /// Know the places of `files`, also if no test comes to them. Several test
    /// programs of a package hold the same library.
    pub(super) fn hold(&mut self, files: &[FilePlaces]) {
        for file in files {
            if !self.files.contains_key(&file.path) {
                let places = file.places.clone();
                let tests = vec![0; places.len()];
                self.files
                    .insert(file.path.clone(), FileCoverage { places, tests });
            }
        }
    }

    /// One test of a program with `files` came to the places with these numbers.
    pub(super) fn count(&mut self, files: &[FilePlaces], reached: &BTreeSet<u32>) {
        let mut first = 0;
        for file in files {
            let end = first + u32::try_from(file.places.len()).unwrap_or(u32::MAX);
            if let Some(known) = self.files.get_mut(&file.path) {
                for number in reached.range(first..end) {
                    known.tests[(number - first) as usize] += 1;
                }
            }
            first = end;
        }
    }

    /// Most binaries have no tests and so no test program. Then nothing comes to
    /// their places.
    pub(super) fn hold_binaries(
        &mut self,
        ws: &Workspace,
        pkg: &PackageInfo,
    ) -> Result<(), BuildError> {
        for bin in &pkg.targets.bins {
            let mut sources = SourceMap::new();
            let source = read_source(&bin.path, "read binary source")?;
            let file = sources.add_file(bin.path.display().to_string(), source.clone());
            // The programs name a file in the same way.
            let mut ignored = DiagnosticBag::new();
            let target = target_env_for(ws.target);
            let ast = parse_with_target(file, &source, target, &mut ignored);
            if let Some((places, _)) = places::find(&sources, &ast) {
                self.hold(&[places]);
            }
        }
        Ok(())
    }

    /// How many entries the list has.
    fn untested(&self) -> usize {
        let states = self.files.values().flat_map(FileCoverage::states);
        states.filter(|state| *state == State::Untested).count()
    }
}

impl FileCoverage {
    fn states(&self) -> Vec<State> {
        let mut states: Vec<State> = Vec::with_capacity(self.places.len());
        for (place, tests) in self.places.iter().zip(&self.tests) {
            let around = place.parent.map(|parent| states[parent as usize]);
            states.push(match around {
                _ if *tests > 0 => State::Reached,
                Some(State::Untested | State::Allowed | State::Inside) => State::Inside,
                Some(State::Reached) | None if place.is_allowed => State::Allowed,
                Some(State::Reached) | None => State::Untested,
            });
        }
        states
    }
}

/// The list of all packages. `failed` tests may have stopped before they came to
/// all of their places.
pub fn list(packages: &[PackageCoverage], options: &CoverageOptions, failed: usize) -> String {
    let paths = Paths::new(&options.cwd);
    list::text(packages, &paths, options.shares, failed)
}

/// Run the tests of a folder without a manifest, such as a module of the library.
/// For the tests of this command.
pub fn of_folder(
    folder: &Path,
    options: &TestRunOptions,
    config: &BuildConfig,
) -> Result<(Tally, Vec<PackageCoverage>), BuildError> {
    let output = ScopedDir::create()?;
    let ws = Workspace::of_folder(folder, output.path(), None)?;
    run_suites(&ws, &ws.members, options, config)
}

/// Names a place in an entry.
fn named(place: &Place) -> String {
    let text = super::text::shorten(&place.text, 44);
    match place.kind {
        PlaceKind::Function => text,
        PlaceKind::Closure => format!("closure `{text}`"),
        PlaceKind::Else => format!("else of `{text}`"),
        PlaceKind::Rest => format!("code after `{text}`"),
        PlaceKind::AfterAnd | PlaceKind::AfterOr | PlaceKind::AfterNil => {
            format!("`{text} ...`")
        }
        PlaceKind::Then
        | PlaceKind::PastIf
        | PlaceKind::Arm
        | PlaceKind::Loop
        | PlaceKind::Chain
        | PlaceKind::PastChain
        | PlaceKind::Error => format!("`{text}`"),
    }
}
