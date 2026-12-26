//! The secret start value of every hash in this process.
//!
//! It decides the order of dictionaries and sets, and it keeps a client from
//! choosing keys that all fall into one place. It is chosen once, before the
//! program can hash anything. No function gives it to a program, no message
//! contains it, and [`rt_hash_word`] returns only what cannot be turned back.

use std::sync::OnceLock;

use finch_abi::hash_seed::{self, InvalidHashSeed};

use super::string::siphash_1_3;

static SEEDS: OnceLock<[u64; 2]> = OnceLock::new();

/// Chooses the seed before the program starts. `build` is the one that the
/// compiler stored in a debug or test build. The environment comes first, and
/// without either the operating system supplies a random one.
pub(crate) fn start(build: Option<u64>) -> Result<(), InvalidHashSeed> {
    let seeds = choose(hash_seed::from_env()?.or(build));
    // A Rust test can start a second runtime in one process. The first one
    // may have left tables behind, so its choice stays.
    SEEDS.get_or_init(|| seeds);
    Ok(())
}

/// Turns the number of a repeatable run into two seeds.
fn choose(number: Option<u64>) -> [u64; 2] {
    match number {
        Some(number) => [0, 1].map(|part| siphash_1_3(&number.to_le_bytes(), part, 0)),
        None => random(),
    }
}

/// The standard library takes its keys from the operating system without
/// waiting for it at boot, and needs no file for that. A keyed hash does not
/// reveal its key, so the two results are as secret as the key itself.
#[cfg(not(kani))]
fn random() -> [u64; 2] {
    use std::hash::{BuildHasher, RandomState};
    let state = RandomState::new();
    [0_u64, 1].map(|part| state.hash_one(part))
}

#[cfg(kani)]
fn random() -> [u64; 2] {
    [0x0706_0504_0302_0100, 0x0f0e_0d0c_0b0a_0908]
}

/// The seeds of this process. Rust code without a Finch `main`, such as a
/// unit test of the runtime, gets them at the first use.
#[cfg(not(kani))]
pub(crate) fn program() -> [u64; 2] {
    *SEEDS.get_or_init(|| match hash_seed::from_env() {
        Ok(number) => choose(number),
        Err(error) => {
            eprintln!("finch runtime error: {error}");
            std::process::abort();
        }
    })
}

// A bounded proof cannot ask the system or read the environment.
#[cfg(kani)]
pub(crate) fn program() -> [u64; 2] {
    random()
}

/// The seeds of a table with `cap` buckets.
///
/// The capacity takes part, so that tables of two sizes order the same keys
/// in unrelated ways. Otherwise the keys of a large table, added one by one to
/// a small one, would crowd into a part of it.
pub(crate) fn for_table(cap: usize) -> [u64; 2] {
    let [first, second] = program();
    [first ^ cap as u64, second]
}

/// Hashes one word with the seeds of this process. A `Hasher` that a program
/// makes starts and ends with this, so its result differs from run to run and
/// tells nothing about the seed or about the state inside.
#[unsafe(no_mangle)]
pub extern "C" fn rt_hash_word(word: u64) -> u64 {
    let [first, second] = program();
    siphash_1_3(&word.to_le_bytes(), first, second)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_number_repeats_its_seeds_and_two_numbers_differ() {
        assert_eq!(choose(Some(17)), choose(Some(17)));
        let [first, second] = choose(Some(17));
        assert_ne!(first, second);
        assert_ne!(choose(Some(17)), choose(Some(18)));
        assert_ne!(choose(Some(0)), [0, 0]);
    }

    #[test]
    fn without_a_number_each_choice_is_new() {
        assert_ne!(choose(None), choose(None));
    }

    #[test]
    fn the_first_choice_stays() {
        let before = program();
        assert!(start(Some(3)).is_ok());
        assert_eq!(program(), before);
        assert_ne!(for_table(8), for_table(16));
    }
}
