//! `finch fuzz`: search for values with which the drawing tests of a package fail.
//! The search itself is in [`finchc::testing::fuzz`].

pub mod args;

use std::collections::BTreeSet;
use std::hash::{BuildHasher as _, RandomState};
use std::io;
use std::path::Path;
use std::time::Duration;

use finch_abi::draws::DEFAULT_SEED;
use finch_abi::test_case::limit_text;
use finchc::DriverError;
use finchc::live::ScopedDir;
use finchc::testing::fuzz::{End, Event, Found, FuzzOptions, Fuzzed, Progress, Target, fuzz};
use finchc::testing::{Outcome, RunOptions, Tally, TestCase, run_cases};

use super::project::{Named, Project};
use super::suites::{BuiltSuite, Suites};
use super::text::count;
use super::{TestRunOptions, find_suites, saved};
use crate::linker::fingerprint::Extra;
use crate::linker::{BuildConfig, BuildError};
use args::FuzzArgs;

/// A drawing test of a suite.
struct Drawing<'a> {
    suite: &'a BuiltSuite,
    case: &'a TestCase,
}

/// What a command works with. The programs are there as long as this is.
struct Search<'a> {
    project: &'a Project,
    suites: Vec<BuiltSuite>,
}

/// Run the command. The result says whether no test failed.
pub fn run(args: &FuzzArgs, cwd: &Path, config: &BuildConfig) -> Result<bool, BuildError> {
    let options = options(args, args.seed.unwrap_or_else(new_seed));
    with_programs(args, cwd, config, |search| search.run(args, &options))
}

/// Run each test with the search and then by chance alone, for the comparison that
/// decides whether the search is worth its code. Nothing is stored.
pub fn compare(
    args: &FuzzArgs,
    cwd: &Path,
    config: &BuildConfig,
) -> Result<Vec<(String, [Fuzzed; 2])>, BuildError> {
    let options = options(args, args.seed.unwrap_or(DEFAULT_SEED));
    with_programs(args, cwd, config, |search| {
        let drawing = search.drawing();
        let folder = ScopedDir::create()?;
        let targets = search.targets(&drawing, false);
        let run = |is_guided| {
            let options = FuzzOptions {
                is_guided,
                ..options.clone()
            };
            fuzz(&targets, &folder, &options, |_| Ok(()))
                .map_err(DriverError::io("run the tests in", folder.path()))
        };
        let both = run(true)?.into_iter().zip(run(false)?);
        let names = drawing.iter().map(|test| test.case.name.clone());
        Ok(names.zip(both.map(|(a, b)| [a, b])).collect())
    })
}

fn options(args: &FuzzArgs, seed: u64) -> FuzzOptions {
    FuzzOptions {
        time: args.time,
        tries: args.tries,
        seed,
        limit: args.limit,
        memory: args.memory,
        jobs: args.jobs,
        is_guided: true,
    }
}

/// A seed that somebody can type.
fn new_seed() -> u64 {
    RandomState::new().hash_one(()) >> 32
}

/// Build the suites, always with optimizations: more tries find more.
fn with_programs<T>(
    args: &FuzzArgs,
    cwd: &Path,
    config: &BuildConfig,
    use_them: impl FnOnce(Search<'_>) -> Result<T, BuildError>,
) -> Result<T, BuildError> {
    let named = Named {
        path: args.path.as_deref(),
        manifest: args.manifest_path.as_deref(),
        package: args.package.as_deref(),
        workspace: args.workspace,
        target: args.target.as_deref(),
        offline: args.offline,
    };
    let project = Project::find(&named, cwd)?;
    let wanted = TestRunOptions {
        lib_only: args.lib,
        specific_integration_test: args.test.clone(),
        ..TestRunOptions::default()
    };
    let config = BuildConfig {
        release: true,
        ..config.clone()
    };
    let builds = Suites::new(&project.ws, &config, &args.names, args.jobs)?;
    let mut builds = builds.with(Extra::Counters);
    let mut suites = Vec::new();
    for (pkg, wanted) in find_suites(&project.ws, &project.packages, &wanted)? {
        suites.extend(builds.build(pkg, &wanted)?);
    }
    use_them(Search {
        project: &project,
        suites,
    })
}

impl Search<'_> {
    fn run(&self, args: &FuzzArgs, options: &FuzzOptions) -> Result<bool, BuildError> {
        let mut drawing = self.drawing();
        if drawing.is_empty() {
            return Err(BuildError::NothingToFuzz {
                names: args.names.clone(),
            });
        }
        let folder = ScopedDir::create()?;
        let failing = self.run_saved(&folder, args.jobs)?;
        let still_fails = |test: &Drawing<'_>| {
            let test = (test.suite.label.clone(), test.case.name.clone());
            failing.contains(&test)
        };
        drawing.retain(|test| !still_fails(test));
        if drawing.is_empty() {
            return Ok(false);
        }
        let tests = count(drawing.len(), "test");
        let time = limit_text(milliseconds(options.time));
        eprintln!(
            "     Fuzzing {tests} for {time} with --seed {}",
            options.seed
        );
        let targets = self.targets(&drawing, self.project.has_target());
        // An error in here is about a file and not about the tests.
        let mut wrong = None;
        let fuzzed = fuzz(&targets, &folder, options, |event| {
            match event {
                Event::Progress(progress) => {
                    let Progress { tries, reached, .. } = progress;
                    eprintln!("     Made {tries} tries, {reached} places reached");
                }
                Event::Found {
                    index,
                    tries,
                    found,
                } => {
                    if let Err(error) = report(&drawing[index], tries, found) {
                        wrong = Some(error);
                        return Err(io::ErrorKind::Other.into());
                    }
                }
            }
            Ok(())
        });
        if let Some(error) = wrong {
            return Err(error);
        }
        let fuzzed = fuzzed.map_err(DriverError::io("run the tests in", folder.path()))?;
        let mut is_ok = failing.is_empty();
        for (test, fuzzed) in drawing.iter().zip(&fuzzed) {
            let end = match &fuzzed.end {
                None => "nothing found",
                Some(End::Skipped(why)) => &format!("skipped: {why}"),
                Some(End::Found(_)) => {
                    is_ok = false;
                    "FAILED"
                }
            };
            println!(
                "test {} ... {end}. {} tries, {} reached",
                test.case.name,
                fuzzed.tries,
                count(fuzzed.reached, "place"),
            );
        }
        Ok(is_ok)
    }

    fn drawing(&self) -> Vec<Drawing<'_>> {
        let suites = self.suites.iter();
        let tests = suites.flat_map(|suite| {
            let tests = suite.about.tests.iter();
            let tests = tests.filter(|case| case.options.tries.is_some() && case.saved.is_none());
            tests.map(move |case| Drawing { suite, case })
        });
        tests.collect()
    }

    /// Run what was found before. A test that still fails with it has to be repaired
    /// first, or the search would find the same again. Returns the suite and the name
    /// of those tests.
    fn run_saved(
        &self,
        folder: &ScopedDir,
        jobs: Option<usize>,
    ) -> Result<BTreeSet<(String, String)>, BuildError> {
        let options = RunOptions {
            jobs,
            ..RunOptions::default()
        };
        let mut tally = Tally::default();
        let mut failing = BTreeSet::new();
        for suite in &self.suites {
            let saved = suite.about.tests.iter();
            let saved: Vec<_> = saved.filter(|case| case.saved.is_some()).cloned().collect();
            if saved.is_empty() {
                continue;
            }
            let program = suite.program.as_deref().unwrap_or(Path::new(""));
            run_cases(program, folder, &saved, &options, |case| {
                if matches!(case.outcome, Outcome::Failed(_))
                    && let Some((test, _)) = case.name.split_once(' ')
                {
                    failing.insert((suite.label.clone(), test.to_owned()));
                }
                tally.report(Some(&suite.label), case)
            })
            .map_err(DriverError::io("execute test binary", program))?;
        }
        Ok(failing)
    }

    fn targets<'a>(&'a self, drawing: &[Drawing<'a>], is_stored: bool) -> Vec<Target<'a>> {
        let lists = self.project.ws.target_dir.join("fuzz");
        let targets = drawing.iter().filter_map(|test| {
            let suite = test.suite.failures.file_name()?;
            Some(Target {
                program: test.suite.program.as_deref()?,
                case: test.case,
                places: test.suite.about.counted,
                constants: &test.suite.about.constants,
                cache: is_stored.then(|| {
                    lists
                        .join(&test.suite.package)
                        .join(suite)
                        .join(&test.case.name)
                }),
            })
        });
        targets.collect()
    }
}

/// Save the values of a failure and tell about it.
fn report(test: &Drawing<'_>, tries: u64, found: &Found) -> Result<(), BuildError> {
    let name = &test.case.name;
    let saved = match &found.choices {
        Some(choices) => {
            let file = saved::write(&test.suite.failures, name, choices)?;
            format!("Saved as {file}")
        }
        None => "Not saved, because it passes alone".to_owned(),
    };
    println!("found: {name}, after {tries} tries{}. {saved}", found.how);
    for line in found.reasons.iter().flat_map(|reason| reason.lines()) {
        println!("  {line}");
    }
    Ok(())
}

fn milliseconds(time: Duration) -> u64 {
    u64::try_from(time.as_millis()).unwrap_or(u64::MAX)
}
