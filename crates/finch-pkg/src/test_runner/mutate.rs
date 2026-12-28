//! `finch mutate`: which changes of a package do its tests notice?
//!
//! Each test program holds all changes of the code that it tests, and one process
//! uses one of them. So a package is compiled once for all of its changes.

pub mod args;
mod report;

use std::collections::BTreeMap;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use finch_mutate::{Change, ChangePlace, Dropped, Selection};
use finchc::DriverError;
use finchc::live::ScopedDir;
use finchc::testing::changes::{ChangedProgram, Check, Fate, Progress, Unready, notice};

use super::suites::{BuiltSuite, Suites};
use super::text::{Paths, count};
use super::{TestRunOptions, changed_lines, find_suites};
use crate::linker::fingerprint::{Extra, Mutants};
use crate::linker::{BuildConfig, BuildError};
use crate::manifest::MANIFEST_FILE_NAME;
use crate::sources::SourceAccess;
use crate::workspace::Workspace;
use args::MutateArgs;

/// What `finch mutate` found.
#[derive(Debug, Default)]
pub struct Outcome {
    /// Every change of the packages, in the order of the source.
    pub changes: Vec<(Change, Fate)>,
    /// Tests that fail without a change. Then there are no changes.
    pub unready: Vec<Unready>,
}

/// The project that the arguments name, and the part of it that changes.
struct Project {
    ws: Workspace,
    packages: Vec<String>,
    within: Option<PathBuf>,
    /// Holds what is built for a folder without a manifest.
    _output: Option<ScopedDir>,
}

/// Run the command. The result says whether it is a success.
pub fn run(args: &MutateArgs, cwd: &Path, config: &BuildConfig) -> Result<bool, BuildError> {
    let start = Instant::now();
    let project = project(args, cwd)?;
    let paths = Paths::new(cwd);
    let mut out = io::stdout().lock();
    let print = |out: &mut io::StdoutLock<'_>, text: &str| {
        out.write_all(text.as_bytes())
            .map_err(DriverError::io("write the report to", Path::new("stdout")))
    };
    if args.list {
        let (changes, dropped) = list(args, &project, config)?;
        print(&mut out, &report::list(&changes, &dropped, &paths))?;
        return Ok(true);
    }
    let outcome = measure(args, &project, config, Check::Changes)?;
    if !outcome.unready.is_empty() {
        print(&mut out, &report::unready(&outcome.unready))?;
        return Ok(false);
    }
    let text = report::report(&outcome.changes, args.all, start.elapsed(), &paths);
    print(&mut out, &text)?;
    let is_missed = |(_, fate): &(Change, Fate)| !fate.is_noticed;
    Ok(!(args.deny_missed && outcome.changes.iter().any(is_missed)))
}

/// Run every test with every change that it reaches, also where the first run
/// told that this is of no use. For the tests of this command.
pub fn check_every_pair(
    args: &MutateArgs,
    cwd: &Path,
    config: &BuildConfig,
) -> Result<Outcome, BuildError> {
    measure(args, &project(args, cwd)?, config, Check::EveryPair)
}

fn project(args: &MutateArgs, cwd: &Path) -> Result<Project, BuildError> {
    let target = args.target.as_deref();
    let access = if args.offline {
        SourceAccess::Offline
    } else {
        SourceAccess::Download
    };
    let mut manifest = args.manifest_path.clone();
    let mut within = None;
    if let Some(path) = &args.path {
        let path = cwd.join(path);
        let path = path
            .canonicalize()
            .map_err(DriverError::io("open", &path))?;
        let is_manifest = path.ends_with(MANIFEST_FILE_NAME);
        if is_manifest || path.join(MANIFEST_FILE_NAME).is_file() {
            manifest = Some(path);
        } else if let Some(package) = package_of(&path) {
            manifest = Some(package);
            within = Some(path);
        } else {
            let output = ScopedDir::create()?;
            let ws = Workspace::of_folder(&path, output.path(), target)?;
            return Ok(Project {
                packages: ws.members.clone(),
                ws,
                within: None,
                _output: Some(output),
            });
        }
    }
    let ws = Workspace::discover(cwd, manifest.as_deref(), target, access)?;
    let packages = ws.select_packages(args.package.as_deref(), args.workspace)?;
    Ok(Project {
        ws: ws.with_dev_dependencies(&packages)?,
        packages,
        within,
        _output: None,
    })
}

/// The manifest of the package that has `path` in its `src`.
fn package_of(path: &Path) -> Option<PathBuf> {
    let mut folders = path.ancestors();
    let package = folders.find(|folder| folder.join(MANIFEST_FILE_NAME).is_file())?;
    let is_source = path.starts_with(package.join("src"));
    is_source.then(|| package.join(MANIFEST_FILE_NAME))
}

fn suites_wanted(args: &MutateArgs) -> TestRunOptions {
    TestRunOptions {
        lib_only: args.lib,
        specific_integration_test: args.test.clone(),
        ..TestRunOptions::default()
    }
}

fn mutants(args: &MutateArgs, project: &Project) -> Result<Mutants, BuildError> {
    let lines = args.changed.as_deref().map(|branch| {
        let packages = project.packages.iter();
        packages
            .map(|name| {
                let folder = &project.ws.package(name)?.manifest_dir;
                Ok((name.clone(), changed_lines::since(branch, folder)?))
            })
            .collect::<Result<_, BuildError>>()
    });
    Ok(Mutants {
        selection: Selection::of(args.kinds.iter().copied()),
        within: project.within.clone(),
        lines: lines.transpose()?,
    })
}

fn list(
    args: &MutateArgs,
    project: &Project,
    config: &BuildConfig,
) -> Result<(Vec<Change>, Vec<Dropped>), BuildError> {
    let mutants = mutants(args, project)?;
    let mut suites = Suites::new(&project.ws, config, &[], args.jobs)?;
    let mut changes = BTreeMap::new();
    let mut dropped = BTreeMap::new();
    for (pkg, wanted) in find_suites(&project.ws, &project.packages, &suites_wanted(args))? {
        let (more, refused) = suites.list(pkg, &wanted, &mutants)?;
        changes.extend(
            more.into_iter()
                .map(|change| (change.place.clone(), change)),
        );
        let refused = refused.into_iter();
        dropped.extend(refused.map(|dropped| (dropped.change.place.clone(), dropped)));
    }
    Ok((
        changes.into_values().collect(),
        dropped.into_values().collect(),
    ))
}

fn measure(
    args: &MutateArgs,
    project: &Project,
    config: &BuildConfig,
    check: Check,
) -> Result<Outcome, BuildError> {
    let mutants = mutants(args, project)?;
    let suites = Suites::new(&project.ws, config, &[], args.jobs)?;
    let mut suites = suites.with(Extra::Mutants(&mutants));
    let folder = ScopedDir::create()?;
    let mut outcome = Outcome::default();
    for (pkg, wanted) in find_suites(&project.ws, &project.packages, &suites_wanted(args))? {
        let built = suites.build(pkg, &wanted)?;
        let (changes, programs) = numbered(&built);
        let programs: Vec<_> = programs
            .iter()
            .map(|(path, suite, numbers)| ChangedProgram {
                path,
                tests: &suite.about.tests,
                changes: numbers,
            })
            .collect();
        let tests: usize = programs.iter().map(|program| program.tests.len()).sum();
        let (tests, all) = (count(tests, "test"), count(changes.len(), "change"));
        eprintln!("     Running {tests} with {all}");
        let tell = progress();
        match notice(&programs, changes.len(), &folder, args.jobs, check, tell)
            .map_err(DriverError::io("run the tests in", folder.path()))?
        {
            Ok(fates) => outcome.changes.extend(changes.into_iter().zip(fates)),
            Err(unready) => outcome.unready.extend(unready),
        }
    }
    if !outcome.unready.is_empty() {
        outcome.changes.clear();
    }
    Ok(outcome)
}

/// Prints how far the runs are, every ten seconds.
fn progress() -> impl FnMut(Progress) {
    let mut last = Instant::now();
    move |progress| {
        if last.elapsed() < Duration::from_secs(10) {
            return;
        }
        last = Instant::now();
        match progress {
            Progress::Tests(ran, all) => {
                eprintln!("     Ran {ran} of {all} tests without a change")
            }
            Progress::Changes(tried, all) => eprintln!("     Tried {tried} of {all} changes"),
        }
    }
}

type Numbered<'a> = (Vec<Change>, Vec<(&'a Path, &'a BuiltSuite, Vec<usize>)>);

/// All changes of a package in the order of the source, and for each program the
/// places of its own among them.
fn numbered(built: &[BuiltSuite]) -> Numbered<'_> {
    let all = built.iter().flat_map(|suite| &suite.about.changes);
    let all: BTreeMap<&ChangePlace, &Change> = all.map(|change| (&change.place, change)).collect();
    let places: BTreeMap<_, _> = all.keys().zip(0..).collect();
    let programs = built.iter().filter_map(|suite| {
        let changes = suite.about.changes.iter();
        let numbers = changes.filter_map(|change| places.get(&&change.place).copied());
        Some((suite.program.as_deref()?, suite, numbers.collect()))
    });
    let programs = programs.collect();
    (all.into_values().cloned().collect(), programs)
}
