//! Is `finch fuzz` worth its code? The same number of tries on the same parsers of
//! the library, once with the search and once by chance.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use finch_diagnostics::ColorMode;
use finch_pkg::BuildConfig;
use finch_pkg::test_runner::fuzz::{args::FuzzArgs, compare};

fn number(name: &str, usual: u64) -> u64 {
    std::env::var(name).map_or(usual, |number| number.parse().unwrap())
}

/// `FINCH_FUZZ_TESTS="toml:accepted uri:address"`, `FINCH_FUZZ_TRIES` and
/// `FINCH_FUZZ_SEEDS` make other comparisons, and `--nocapture` shows the numbers.
#[test]
fn a_search_reaches_more_than_chance_with_as_many_tries() {
    let library = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../stdlib");
    let wanted = std::env::var("FINCH_FUZZ_TESTS");
    let wanted = wanted.as_deref().unwrap_or("toml:anAcceptedDocument");
    let config = BuildConfig {
        release: true,
        verbose: false,
        color: ColorMode::Plain,
        runtime_lib: std::env::var_os("FINCH_RUNTIME_LIB").map(PathBuf::from),
    };
    let tries = number("FINCH_FUZZ_TRIES", 20_000);
    for wanted in wanted.split(' ') {
        let (module, name) = wanted.split_once(':').unwrap();
        let mut sums = [0, 0];
        for seed in 1..=number("FINCH_FUZZ_SEEDS", 1) {
            let args = FuzzArgs {
                names: vec![name.to_owned()],
                path: Some(PathBuf::from(module)),
                time: Duration::from_secs(3600),
                tries: Some(tries),
                seed: Some(seed),
                // Only the counts of the tries matter, on a machine that is busy.
                limit: Duration::from_secs(20),
                ..FuzzArgs::default()
            };
            for (test, [guided, by_chance]) in compare(&args, &library, &config).unwrap() {
                assert_eq!((guided.tries, by_chance.tries), (tries, tries), "{test}");
                assert_eq!((&guided.end, &by_chance.end), (&None, &None), "{test}");
                let (more, less) = (guided.reached, by_chance.reached);
                println!("{module} {test}, seed {seed}: guided {more}, by chance {less}");
                sums = [sums[0] + more, sums[1] + less];
            }
        }
        // One search can have bad luck.
        assert!(sums[0] > sums[1], "{wanted}: {sums:?}");
    }
}
