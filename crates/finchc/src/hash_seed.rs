//! The hash seed of a debug or test build. It decides the order of
//! dictionaries and sets in the executable.

use finch_abi::SupportedTarget;
use finch_abi::hash_seed::{HASH_SEED_ENV, from_env};
use finch_diagnostics::SourceMap;

use crate::backend::Product;

/// Makes the seed from the program, its product, profile and target. An edit
/// anywhere or another profile gives another order, and the same build always
/// the same one. The names of the files stay out, because they can contain
/// the folder in which somebody happens to build.
pub(crate) fn of_build(
    sources: &SourceMap,
    product: Product,
    target: SupportedTarget,
    release: bool,
) -> u64 {
    let files = sources.files().iter();
    let mut files: Vec<_> = files
        .map(|file| *blake3::hash(file.source().as_bytes()).as_bytes())
        .collect();
    files.sort_unstable();
    let build = format!("{product:?} {} {release}", target.canonical_triple());
    let mut hash = blake3::Hasher::new();
    hash.update(build.as_bytes()).update(files.as_flattened());
    let mut seed = [0; 8];
    hash.finalize_xof().fill(&mut seed);
    u64::from_le_bytes(seed)
}

/// Tells the reader of a failed test how to get the same order again, also
/// after an edit. `build` is the seed inside the executable.
pub fn how_to_repeat(build: Option<u64>) -> Option<String> {
    let seed = from_env().ok()?.or(build)?;
    Some(format!(
        "note: {HASH_SEED_ENV}={seed} repeats the order that dictionaries and sets had in this run"
    ))
}

#[test]
fn every_part_of_a_build_changes_its_seed() {
    let sources = |texts: &[&str]| {
        let mut map = SourceMap::new();
        for (index, text) in texts.iter().enumerate() {
            map.add_file(format!("/home/{}/{index}.finch", texts.len()), *text);
        }
        map
    };
    let [arm, x64] = [SupportedTarget::LinuxArm64, SupportedTarget::LinuxX64];
    let seed = of_build(&sources(&["a", "b"]), Product::Tests, arm, false);
    assert_eq!(
        seed,
        of_build(&sources(&["b", "a"]), Product::Tests, arm, false),
        "the order in which files are loaded does not count"
    );
    for (texts, product, target, release) in [
        (&["a", "c"][..], Product::Tests, arm, false),
        (&["ab"], Product::Tests, arm, false),
        (&["a", "b"], Product::Binary, arm, false),
        (&["a", "b"], Product::Tests, x64, false),
        (&["a", "b"], Product::Tests, arm, true),
    ] {
        assert_ne!(seed, of_build(&sources(texts), product, target, release));
    }
}
