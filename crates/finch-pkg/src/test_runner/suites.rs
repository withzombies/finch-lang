//! Build the test programs of a package, several at the same time.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use std::{fs, thread};

use finch_diagnostics::{ColorMode, FileId};
use finch_mutate::{Change, Dropped, Scope, check_changed};
use finch_sema::hir::is_selected;
use finch_sema::module_loader::is_test_file;
use finch_sema::{ImportGraph, PackageInput, SemaConfig, SemaOutput, check_loaded_package_for};
use finch_syntax::places::{self, FilePlaces, MarkUse, Marks};
use finchc::DriverError;
use finchc::backend::Product as BackendProduct;
use finchc::driver::{render_warnings, require_ok};
use finchc::live::ScopedDir;
use finchc::testing::TestCase;
use finchc::testing::fuzz::Constants;
use serde::{Deserialize, Serialize};

use super::{Suite, saved};
use crate::linker::fingerprint::{self, Extra, Mutants};
use crate::linker::program::{Compiled, Plan, Programs, Progress};
use crate::linker::{
    BuildConfig, BuildError, ResolvedRustBinding, assemble_binary_package_input,
    assemble_integration_test_input, assemble_library_package_input, run_sema_checked,
};
use crate::test_support;
use crate::workspace::{PackageInfo, Workspace};

/// The most suites that are built at the same time. A small one takes 200 MB of
/// memory and one with 500 tests 650 MB. Four were hardly faster than two in
/// a package where the largest suite takes most of the time.
const MOST_BUILDS: usize = 4;

/// A suite before it is built.
struct SuitePlan {
    input: PackageInput,
    bindings: Vec<ResolvedRustBinding>,
    /// The program with all tests.
    full: Product,
    /// The one with the tests that a name selects, if there are names.
    selected: Option<Product>,
    graph: ImportGraph,
    is_integration: bool,
    package: String,
    /// The folder of its saved failures.
    failures: PathBuf,
    /// Names the suite after `Running`, and in the list of failures.
    label: String,
    /// Names it after `Compiling`.
    described: String,
}

struct Product {
    executable: String,
    source_key: String,
}

/// A suite that can run.
pub(super) struct BuiltSuite {
    pub(super) label: String,
    pub(super) package: String,
    /// The folder of its saved failures.
    pub(super) failures: PathBuf,
    /// Absent if no test in it matches the filter.
    pub(super) program: Option<PathBuf>,
    pub(super) about: About,
}

/// What the runner needs besides the program. It is stored beside it.
#[derive(Serialize, Deserialize)]
pub(super) struct About {
    pub(super) tests: Vec<TestCase>,
    pub(super) hash_seed: Option<u64>,
    /// Each run shows them, also one that compiles nothing.
    warnings: Warnings,
    /// What the program holds of itself, in the order of the numbers.
    pub(super) changes: Vec<Change>,
    /// The places of the package. A mark has the position of its place among
    /// those of all files.
    pub(super) places: Vec<FilePlaces>,
    /// How many places a program with counters has.
    pub(super) counted: u32,
    pub(super) constants: Constants,
}

/// The warnings of a suite as text. The next run may print to a pipe instead of
/// a terminal, so both forms are kept.
#[derive(Default, Serialize, Deserialize)]
struct Warnings {
    plain: String,
    ansi: String,
}

impl Warnings {
    fn new(checked: &SemaOutput) -> Self {
        Self {
            plain: render_warnings(checked, ColorMode::Plain),
            ansi: render_warnings(checked, ColorMode::Ansi),
        }
    }

    fn text(&self, color: ColorMode) -> &str {
        match color {
            ColorMode::Plain => &self.plain,
            ColorMode::Ansi => &self.ansi,
        }
    }
}

/// What all suites of one command share.
pub(super) struct Suites<'a> {
    ws: &'a Workspace,
    config: &'a BuildConfig,
    name_filters: &'a [String],
    extra: Extra<'a>,
    jobs: usize,
    rust_cache: BTreeMap<String, ResolvedRustBinding>,
    programs: Programs<'a>,
    /// Holds the programs that this command runs. It lies beside them, so that
    /// a link is enough.
    folder: ScopedDir,
}

impl<'a> Suites<'a> {
    pub(super) fn new(
        ws: &'a Workspace,
        config: &'a BuildConfig,
        name_filters: &'a [String],
        jobs: Option<usize>,
    ) -> Result<Self, BuildError> {
        let cores = || thread::available_parallelism().map_or(1, usize::from);
        let programs = Programs::new(ws, config);
        Ok(Self {
            ws,
            config,
            name_filters,
            extra: Extra::default(),
            jobs: jobs.unwrap_or_else(cores).min(MOST_BUILDS),
            rust_cache: BTreeMap::new(),
            folder: ScopedDir::create_in(programs.deps_dir(), ".finch-test-")?,
            programs,
        })
    }

    /// Put more into the test programs.
    pub(super) fn with(mut self, extra: Extra<'a>) -> Self {
        self.extra = extra;
        self
    }

    /// Build all suites of `pkg`. What this prints is the same for any number
    /// of jobs, and so is the error if several suites have one.
    pub(super) fn build(
        &mut self,
        pkg: &PackageInfo,
        suites: &[Suite<'_>],
    ) -> Result<Vec<BuiltSuite>, BuildError> {
        let plans = suites.iter().map(|suite| self.plan(pkg, suite));
        let plans = plans.collect::<Result<Vec<_>, _>>()?;
        let this = &*self;
        let next = AtomicUsize::new(0);
        let has_failed = AtomicBool::new(false);
        let speaker = Speaker::new(plans.len());
        let results = Mutex::new(plans.iter().map(|_| None).collect::<Vec<_>>());
        let work = || {
            // Suites start in their order. So all before a failed one have a
            // result, and the first error is the one that a single job finds.
            while !has_failed.load(Ordering::Relaxed) {
                let index = next.fetch_add(1, Ordering::Relaxed);
                let Some(plan) = plans.get(index) else { break };
                let result = this.build_one(plan, &|text| speaker.say(index, text));
                match &result {
                    Ok(_) => speaker.finish(index),
                    Err(_) => has_failed.store(true, Ordering::Relaxed),
                }
                results.lock().unwrap_or_else(PoisonError::into_inner)[index] = Some(result);
            }
        };
        thread::scope(|scope| {
            for _ in 0..this.jobs.min(plans.len()) {
                // As large as that of the main thread, which compiles elsewhere.
                let builder = thread::Builder::new().stack_size(8 << 20);
                if let Err(error) = builder.spawn_scoped(scope, work) {
                    has_failed.store(true, Ordering::Relaxed);
                    return Err(DriverError::io("start a thread for", this.folder.path())(
                        error,
                    ));
                }
            }
            Ok(())
        })?;
        let results = results.into_inner().unwrap_or_else(PoisonError::into_inner);
        results.into_iter().flatten().collect()
    }

    fn plan(&mut self, pkg: &PackageInfo, suite: &Suite<'_>) -> Result<SuitePlan, BuildError> {
        let (ws, name) = (self.ws, &pkg.name);
        let cache = &mut self.rust_cache;
        let (described, executable, graph, (input, bindings)) = match suite {
            Suite::Library => (
                "unittests src/lib.finch".to_owned(),
                format!("{name}_unittests_lib"),
                ImportGraph::Tests,
                assemble_library_package_input(ws, pkg, cache, ImportGraph::Tests)?,
            ),
            Suite::Binary(bin) => {
                let (described, executable, graph) =
                    if pkg.targets.lib.is_none() && bin.is_default_main {
                        (
                            "unittests src/main.finch".to_owned(),
                            format!("{name}_unittests_main"),
                            ImportGraph::Tests,
                        )
                    } else {
                        (
                            format!("unittests bin `{}`", bin.name),
                            format!("{name}_unittests_bin_{}", bin.name),
                            // The library's own suite runs its tests.
                            ImportGraph::RootModuleTests,
                        )
                    };
                let input = assemble_binary_package_input(ws, pkg, bin, cache, graph)?;
                (described, executable, graph, input)
            }
            Suite::Integration(test) => (
                format!("tests/{}.finch", test.name),
                format!("{name}_itest_{}", test.name),
                ImportGraph::Tests,
                assemble_integration_test_input(ws, pkg, test, cache)?,
            ),
        };
        let executable = executable + self.extra.suffix();
        let product = |executable: String, name_filters| {
            let suite = fingerprint::Suite {
                name: &executable,
                graph,
                name_filters,
                extra: self.extra,
            };
            let source_key = fingerprint::compute(
                pkg,
                fingerprint::Product::Tests(suite),
                &input,
                ws.target,
                self.config,
                // The input holds the sources of every library that the suite uses.
                &BTreeMap::new(),
                &bindings,
            )?;
            Ok::<_, BuildError>(Product {
                executable,
                source_key,
            })
        };
        // One test by its name must not replace the program with all of them.
        let selected = match self.name_filters {
            [] => None,
            names => Some(product(format!("{executable}--selected"), names)?),
        };
        Ok(SuitePlan {
            package: name.clone(),
            failures: saved::folder(&pkg.manifest_dir, suite),
            label: format!("{described} ({name})"),
            described: format!("{name} ({described})"),
            graph,
            is_integration: matches!(suite, Suite::Integration(_)),
            full: product(executable, &[])?,
            selected,
            input,
            bindings,
        })
    }

    fn program<'p>(&self, plan: &'p SuitePlan, product: &'p Product) -> Plan<'p> {
        Plan {
            name: &product.executable,
            output: self.programs.deps_dir().join(&product.executable),
            input: &plan.input,
            bindings: &plan.bindings,
            source_key: &product.source_key,
        }
    }

    fn build_one(&self, plan: &SuitePlan, say: &dyn Fn(&str)) -> Result<BuiltSuite, BuildError> {
        let described = &plan.described;
        let progress = |progress| match progress {
            Progress::Fresh if self.config.verbose => say(&format!("       Fresh {described}\n")),
            Progress::Linking => say(&format!("     Linking {described}\n")),
            Progress::Compiling => say(&format!("   Compiling {described}\n")),
            // Nobody gets this program, so what is in it needs no notice.
            Progress::Fresh | Progress::Packing(_) => {}
        };
        let mut program = self.program(plan, &plan.full);
        let mut found = None;
        if let Some(selected) = &plan.selected {
            // The program with all tests has the selected ones. To compile it for
            // them can take twenty times as long as to compile only those.
            found = self.programs.find::<About>(&program)?;
            match &mut found {
                Some(full) => {
                    progress(Progress::Fresh);
                    let names = self.name_filters;
                    full.about
                        .tests
                        .retain(|test| is_selected(&test.name, names));
                }
                None => program = self.program(plan, selected),
            }
        }
        let mut has_warned = false;
        let built = match found {
            Some(full) => full,
            None => self.programs.build(&program, &progress, || {
                has_warned = true;
                self.compile(plan, say)
            })?,
        };
        if !has_warned {
            say(built.about.warnings.text(self.config.color));
        }
        let program = if built.has_program && !built.about.tests.is_empty() {
            Some(self.hold(&program)?)
        } else {
            None
        };
        let mut about = built.about;
        about.tests = saved::with_failures(about.tests, &plan.failures, self.name_filters)?;
        Ok(BuiltSuite {
            label: plan.label.clone(),
            package: plan.package.clone(),
            failures: plan.failures.clone(),
            program,
            about,
        })
    }

    /// Check every test of the suite, then generate code for the selected ones.
    fn compile(&self, plan: &SuitePlan, say: &dyn Fn(&str)) -> Result<Compiled<About>, BuildError> {
        let target = self.ws.target;
        let mut marks = Marks::default();
        let (mut changes, mut places) = (Vec::new(), Vec::new());
        let mut searched = BTreeSet::new();
        let mut constants = Constants::default();
        let mut sema = match self.extra {
            Extra::Nothing => run_sema_checked(&plan.input, target, plan.graph)?,
            Extra::Mutants(mutants) => {
                let (sema, found, _) = self.change(plan, mutants)?;
                changes = found;
                sema
            }
            Extra::Marks => {
                let (sema, found) = self.mark(plan, &mut marks)?;
                places = found;
                sema
            }
            Extra::Counters => {
                let (sema, files) = self.count(plan, &mut marks)?;
                searched = files;
                sema
            }
        };
        let warnings = match self.extra {
            // A change can be worth a warning, and nobody wrote it.
            Extra::Mutants(_) => Warnings::default(),
            Extra::Nothing | Extra::Marks | Extra::Counters => Warnings::new(&sema),
        };
        say(warnings.text(self.config.color));
        if plan.is_integration {
            test_support::refuse_tests(&sema)?;
        }
        sema.package.filter_tests(self.name_filters);
        let tests = TestCase::of_program(sema.package.test_cases());
        let object = if tests.is_empty() {
            None
        } else {
            let release = self.config.release;
            let program = match self.extra {
                Extra::Nothing => BackendProduct::Tests.lower(sema, target, release)?,
                Extra::Mutants(_) => BackendProduct::lower_changed_tests(sema, target, release)?,
                Extra::Marks | Extra::Counters => {
                    BackendProduct::lower_marked_tests(sema, target, release, &marks)?
                }
            };
            constants = program.constants(&searched);
            Some(program.emit()?)
        };
        let hash_seed = object.as_ref().and_then(|object| object.hash_seed);
        Ok(Compiled {
            object: object.map(|object| object.object_bytes),
            about: About {
                tests,
                hash_seed,
                warnings,
                changes,
                places,
                counted: match marks.mark_use {
                    MarkUse::Tell => 0,
                    MarkUse::Count => marks.count(),
                },
                constants,
            },
        })
    }

    /// Check a suite and find the places of its package.
    fn mark(
        &self,
        plan: &SuitePlan,
        marks: &mut Marks,
    ) -> Result<(SemaOutput, Vec<FilePlaces>), BuildError> {
        let config = SemaConfig {
            target: self.ws.target,
        };
        let (loaded, package, diagnostics) =
            check_loaded_package_for(&plan.input, config, plan.graph);
        let mut found = Vec::new();
        for file in loaded.written_files(&plan.package) {
            if let Some((places, anchors)) = places::find(&loaded.source_map, file, marks.mark_use)
            {
                marks.add(&places, &anchors);
                found.push(places);
            }
        }
        let sema = SemaOutput {
            package,
            source_map: loaded.source_map,
            diagnostics,
        };
        Ok((require_ok(sema)?, found))
    }

    /// Check a suite and mark all places that a search should come to, for counters.
    /// Also returns the files whose constants can help.
    fn count(
        &self,
        plan: &SuitePlan,
        marks: &mut Marks,
    ) -> Result<(SemaOutput, BTreeSet<FileId>), BuildError> {
        let config = SemaConfig {
            target: self.ws.target,
        };
        let (loaded, package, diagnostics) =
            check_loaded_package_for(&plan.input, config, plan.graph);
        marks.mark_use = MarkUse::Count;
        let mut files = BTreeSet::new();
        for file in loaded.counted_files(&plan.package) {
            if let Some((places, anchors)) = places::find(&loaded.source_map, file, marks.mark_use)
            {
                marks.add(&places, &anchors);
                // The texts in tests are many, and say little about the code.
                if !is_test_file(&places.path.to_string_lossy()) {
                    files.insert(file.span.file);
                }
            }
        }
        let sema = SemaOutput {
            package,
            source_map: loaded.source_map,
            diagnostics,
        };
        Ok((require_ok(sema)?, files))
    }

    /// Check a suite with all changes of its package.
    fn change(
        &self,
        plan: &SuitePlan,
        mutants: &Mutants,
    ) -> Result<(SemaOutput, Vec<Change>, Vec<Dropped>), BuildError> {
        let config = SemaConfig {
            target: self.ws.target,
        };
        let scope = Scope {
            package: plan.package.clone(),
            within: mutants.within.clone(),
            lines: mutants
                .lines
                .as_ref()
                .map(|lines| lines.get(&plan.package).cloned().unwrap_or_default()),
        };
        let changed = check_changed(&plan.input, config, plan.graph, &scope, &mutants.selection);
        Ok((require_ok(changed.sema)?, changed.changes, changed.dropped))
    }

    /// The changes that the suites of `pkg` would hold, and those that are no
    /// program. Nothing is built.
    pub(super) fn list(
        &mut self,
        pkg: &PackageInfo,
        suites: &[Suite<'_>],
        mutants: &Mutants,
    ) -> Result<(Vec<Change>, Vec<Dropped>), BuildError> {
        let (mut changes, mut dropped) = (Vec::new(), Vec::new());
        for suite in suites {
            let plan = self.plan(pkg, suite)?;
            let (_, more, refused) = self.change(&plan, mutants)?;
            changes.extend(more);
            dropped.extend(refused);
        }
        Ok((changes, dropped))
    }

    /// Give this command its own name for the program. Another command can
    /// then build the suite again while the cases of this one still start.
    fn hold(&self, program: &Plan<'_>) -> Result<PathBuf, BuildError> {
        let held = self.folder.path().join(program.name);
        // Some file systems have no such links.
        fs::hard_link(&program.output, &held)
            .or_else(|_| fs::copy(&program.output, &held).map(drop))
            .map_err(DriverError::io("make a link for the test program", &held))?;
        Ok(held)
    }
}

/// Prints what the suites say, suite after suite. The first one that has not
/// ended speaks at once, and the others when it is their turn.
struct Speaker(Mutex<Turns>);

struct Turns {
    current: usize,
    waiting: Vec<(String, bool)>,
}

impl Speaker {
    fn new(suites: usize) -> Self {
        Self(Mutex::new(Turns {
            current: 0,
            waiting: vec![(String::new(), false); suites],
        }))
    }

    fn say(&self, suite: usize, text: &str) {
        let mut turns = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if suite == turns.current {
            eprint!("{text}");
        } else {
            turns.waiting[suite].0.push_str(text);
        }
    }

    /// Nobody speaks after a suite that failed, because it never ends here.
    fn finish(&self, suite: usize) {
        let mut turns = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        turns.waiting[suite].1 = true;
        while turns.waiting.get(turns.current).is_some_and(|turn| turn.1) {
            turns.current += 1;
            if let Some((text, _)) = turns.waiting.get(turns.current) {
                eprint!("{text}");
            }
        }
    }
}
