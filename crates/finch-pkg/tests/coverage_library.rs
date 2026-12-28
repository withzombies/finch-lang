//! What `finch test --coverage` promises, tried with modules of the library.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use finch_diagnostics::ColorMode;
use finch_pkg::test_runner::coverage::{self, CoverageOptions};
use finch_pkg::{BuildConfig, TestRunOptions};
use finchc::testing::RunOptions;

/// The number of jobs and the profile decide nothing. Whatever comes to a place
/// also comes to the one around it. With `FINCH_COVERAGE_MODULES` the test takes
/// other modules, and `--nocapture` shows their lists.
#[test]
fn every_run_of_a_module_comes_to_the_same_places() {
    let library = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../stdlib");
    let library = library.canonicalize().unwrap();
    // Tests of the library read files of the repository by a relative path, and
    // no other test is in this process.
    std::env::set_current_dir(library.join("..")).unwrap();
    let names = std::env::var("FINCH_COVERAGE_MODULES");
    let names = names.as_deref().unwrap_or("uri path bits");
    let run = |name: &str, jobs, release| {
        let options = CoverageOptions {
            cwd: library.clone(),
            shares: true,
            ..CoverageOptions::default()
        };
        let list = options.clone();
        let options = TestRunOptions {
            run: RunOptions {
                jobs,
                ..RunOptions::default()
            },
            coverage: Some(options),
            ..TestRunOptions::default()
        };
        let config = BuildConfig {
            release,
            verbose: false,
            color: ColorMode::Plain,
            runtime_lib: std::env::var_os("FINCH_RUNTIME_LIB").map(PathBuf::from),
        };
        let (tally, packages) =
            coverage::of_folder(&library.join(name), &options, &config).unwrap();
        assert_eq!(tally.failed(), 0, "{name}");
        let text = coverage::list(&packages, &list, 0);
        let files = packages.into_iter().flat_map(|package| package.files);
        (text, files.collect::<BTreeMap<_, _>>())
    };
    for name in names.split(' ') {
        let (text, files) = run(name, None, true);
        println!("{text}");
        assert!(!files.is_empty());
        for (path, file) in &files {
            for (place, tests) in file.places.iter().zip(&file.tests) {
                let around = place.parent.map(|parent| file.tests[parent as usize]);
                assert!(
                    around.is_none_or(|around| around >= *tests),
                    "{path:?}: {place:?}"
                );
            }
        }
        for (jobs, release) in [(Some(1), true), (None, false)] {
            let (_, again) = run(name, jobs, release);
            for (path, file) in &files {
                let numbered = file.places.iter().zip(&file.tests);
                let other = again[path].tests.iter();
                for ((place, tests), other) in numbered.zip(other) {
                    assert_eq!(tests, other, "{path:?}: {place:?}");
                }
            }
        }
    }
}
