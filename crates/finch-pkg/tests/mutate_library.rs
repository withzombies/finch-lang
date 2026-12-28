//! What `finch mutate` promises, tried with modules of the library.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};

use finch_diagnostics::ColorMode;
use finch_mutate::Kind;
use finch_pkg::BuildConfig;
use finch_pkg::test_runner::mutate::{args::MutateArgs, check_every_pair};

fn library() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../stdlib")
}

/// The first run of a test tells which changes it cannot notice, and those runs
/// are left out. Here they are made anyway: each has to pass. That each test
/// passes at all with no change in use is checked on the way.
#[test]
fn a_test_that_met_no_difference_passes_with_the_change() {
    // Tests of the library read files of the repository by a relative path, and
    // no other test is in this process.
    std::env::set_current_dir(library().join("..")).unwrap();
    let names = std::env::var("FINCH_MUTATE_MODULES");
    let names = names.as_deref().unwrap_or("uri path bits");
    let config = BuildConfig {
        release: true,
        verbose: false,
        color: ColorMode::Plain,
        runtime_lib: std::env::var_os("FINCH_RUNTIME_LIB").map(PathBuf::from),
    };
    for name in names.split(' ') {
        let args = MutateArgs {
            path: Some(PathBuf::from(name)),
            kinds: Kind::all().collect(),
            ..MutateArgs::default()
        };
        let outcome = check_every_pair(&args, &library(), &config).unwrap();
        assert_eq!(outcome.unready, [], "{name}");
        assert!(!outcome.changes.is_empty(), "{name}");
        let count = |of: fn(&finchc::testing::changes::Fate) -> usize| -> usize {
            outcome.changes.iter().map(|(_, fate)| of(fate)).sum()
        };
        println!(
            "{name}: {} changes, {} pairs, {} of them left out",
            outcome.changes.len(),
            count(|fate| fate.reached),
            count(|fate| fate.reached - fate.could_notice),
        );
        assert!(count(|fate| fate.reached) > 0, "{name}");
        let wrong = outcome.changes.iter();
        let wrong = wrong.filter(|(_, fate)| !fate.wrongly_left_out.is_empty());
        let wrong: Vec<_> = wrong
            .map(|(change, fate)| format!("{change:?} {:?}", fate.wrongly_left_out))
            .collect();
        assert!(wrong.is_empty(), "{name}:\n{}", wrong.join("\n"));
    }
}
