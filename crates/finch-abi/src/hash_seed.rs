//! `FINCH_HASH_SEED`, which repeats the order of dictionaries and sets. The
//! runtime obeys it, and the test runners name it in the report of a failure.

use core::fmt;

/// Fixes the hash seed for one run.
pub const HASH_SEED_ENV: &str = "FINCH_HASH_SEED";

/// The variable is set to something else than a number. The message leaves
/// the text out, because it may be a secret with a typing error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidHashSeed;

impl fmt::Display for InvalidHashSeed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{HASH_SEED_ENV} must be a whole number from 0 to {}, such as {HASH_SEED_ENV}=17",
            u64::MAX
        )
    }
}

impl std::error::Error for InvalidHashSeed {}

/// The seed that the environment asks for, or `None` if it does not.
pub fn from_env() -> Result<Option<u64>, InvalidHashSeed> {
    std::env::var_os(HASH_SEED_ENV)
        .map(|text| text.to_str().and_then(parse).ok_or(InvalidHashSeed))
        .transpose()
}

/// Digits only. `u64::from_str` would also accept a plus sign.
fn parse(text: &str) -> Option<u64> {
    text.bytes()
        .all(|byte| byte.is_ascii_digit())
        .then(|| text.parse().ok())
        .flatten()
}

#[test]
fn only_whole_numbers_that_fit_are_seeds() {
    for (text, seed) in [("0", 0), ("17", 17), ("18446744073709551615", u64::MAX)] {
        assert_eq!(parse(text), Some(seed));
    }
    for text in [
        "",
        " 17",
        "+17",
        "-1",
        "0x11",
        "1.5",
        "18446744073709551616",
        "random",
    ] {
        assert_eq!(parse(text), None, "{text:?}");
    }
}
