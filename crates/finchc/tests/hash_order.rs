//! Dictionaries and sets have no order that a program can rely on, and a run
//! can still be repeated. See `guide/src/strings-and-collections.md`.

#[allow(dead_code, clippy::expect_used, clippy::panic)]
mod common;

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use common::{PROGRAM_LIMIT, build_finch_profile, run_bounded, runtime_lib};

const SEED: &str = "FINCH_HASH_SEED";

/// Shows the order of a set, of a dictionary with keys of its own type, of a
/// constant and of JSON, and then the result of a `Hasher`.
const SHOW: &str = r#"
import json

struct Seat: Equatable, Hashable, Debug {
    let row: String
    let place: Int
}

let known = [
    "a": 1, "b": 2, "c": 3, "d": 4, "e": 5, "f": 6, "g": 7, "h": 8, "i": 9,
    "j": 10, "k": 11, "l": 12, "m": 13, "n": 14, "o": 15, "p": 16, "q": 17, "r": 18,
    "s": 19, "t": 20, "u": 21, "v": 22, "w": 23, "x": 24, "y": 25, "z": 26,
]

func main() {
    let numbers = Set.from((0..<40).stream().toArray())
    print(f"{numbers.toArray()!r}")
    var seats: [Seat: Int] = [:]
    for n in 0..<40 { seats[Seat(row: "A", place: n)] = n }
    print(f"{seats.values()!r}")
    print(f"{known!r}")
    print(json.encode(known).unwrapOr(""))
    let hasher = Hasher()
    hasher.combine("wren")
    print(hasher.finish())
}
"#;

fn run(program: &Path, seed: Option<&str>) -> Output {
    let mut command = Command::new(program);
    command.env_remove(SEED);
    if let Some(seed) = seed {
        command.env(SEED, seed);
    }
    run_bounded(&mut command, PROGRAM_LIMIT)
}

fn shown(program: &Path, seed: Option<&str>) -> Vec<String> {
    let out = run(program, seed);
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<_> = text.lines().map(str::to_owned).collect();
    assert_eq!(lines.len(), 5, "{text}");
    lines
}

/// Every line shows an order, and with this many entries no two orders of
/// different seeds agree by chance. Seven entries did, once in 300 runs.
fn assert_all_differ(left: &[String], right: &[String]) {
    for (left, right) in left.iter().zip(right) {
        assert_ne!(left, right);
    }
}

#[test]
fn the_order_changes_with_the_build_and_a_seed_repeats_it() {
    let (_debug, debug) = build_finch_profile("show", SHOW, false);
    let (_release, release) = build_finch_profile("show", SHOW, true);
    let edited = SHOW.replace("func main()", "// An edit.\nfunc main()");
    let (_edited, edited) = build_finch_profile("show", &edited, false);

    let first = shown(&debug, None);
    assert_eq!(first, shown(&debug, None), "a debug build repeats itself");
    assert_all_differ(&first, &shown(&edited, None));
    let started = shown(&release, None);
    assert_all_differ(&first, &started);
    assert_all_differ(&started, &shown(&release, None));

    let fixed = shown(&debug, Some("17"));
    assert_all_differ(&first, &fixed);
    for program in [&debug, &release, &edited] {
        assert_eq!(fixed, shown(program, Some("17")));
        assert_all_differ(&fixed, &shown(program, Some("18")));
    }
}

#[test]
fn an_invalid_seed_stops_the_program_before_main() {
    let source = r#"func main() { print("started") }"#;
    for release in [false, true] {
        let (_dir, program) = build_finch_profile("seed", source, release);
        for seed in ["", "seventeen", "-1", "17 ", "18446744073709551616"] {
            let out = run(&program, Some(seed));
            assert_eq!(out.status.code(), Some(2), "{seed:?}: {out:?}");
            assert_eq!(out.stdout, b"");
            assert_eq!(
                String::from_utf8_lossy(&out.stderr),
                "finch runtime error: FINCH_HASH_SEED must be a whole number from 0 to \
                 18446744073709551615, such as FINCH_HASH_SEED=17\n"
            );
        }
        assert_eq!(
            run(&program, Some("18446744073709551615")).stdout,
            b"started\n"
        );
    }
}

#[test]
fn the_same_source_gives_the_same_binary() {
    let dir = tempfile::tempdir().expect("create build directory");
    let source = dir.path().join("show.finch");
    let program = dir.path().join("show");
    fs::write(&source, SHOW).expect("write source");
    let build = || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_finchc"));
        command.args(["build", "--no-cache", "--runtime-lib"]);
        command
            .arg(runtime_lib())
            .arg(&source)
            .arg("-o")
            .arg(&program);
        let out = run_bounded(&mut command, PROGRAM_LIMIT);
        assert!(out.status.success(), "{out:?}");
        fs::read(&program).expect("read program")
    };
    assert!(build() == build(), "two builds of one source differ");
}

#[test]
fn a_failed_test_says_how_to_repeat_its_order() {
    let source = r#"
@Test
func showsAnOrder() {
    let numbers = Set.from((0..<40).stream().toArray())
    print(f"order {numbers.toArray()!r}")
    #expect(numbers.isEmpty)
}

@Test
func passes() { #expect(true) }
"#;
    let dir = tempfile::tempdir().expect("create test directory");
    let file = dir.path().join("order.finch");
    let test = |source: &str, seed: Option<&str>, arguments: &[&str]| {
        fs::write(&file, source).expect("write source");
        let mut command = Command::new(env!("CARGO_BIN_EXE_finchc"));
        command.args(["test", "--no-cache", "--runtime-lib"]);
        command
            .arg(runtime_lib())
            .arg(&file)
            .args(arguments)
            .env_remove(SEED);
        command.envs(seed.map(|seed| (SEED, seed)));
        let out = run_bounded(&mut command, PROGRAM_LIMIT);
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
        (text(&out.stdout), text(&out.stderr))
    };
    let order = |text: &str| {
        let line = text.lines().find(|line| line.starts_with("order "));
        line.expect("the test printed its order").to_owned()
    };
    for profile in [&[][..], &["--release"]] {
        let (printed, errors) = test(source, None, profile);
        let note = errors
            .lines()
            .find_map(|line| line.strip_prefix("note: FINCH_HASH_SEED="));
        let (seed, note) = note.and_then(|note| note.split_once(' ')).expect("a note");
        assert_eq!(
            note,
            "repeats the order that dictionaries and sets had in this run"
        );

        let edited = source.replace(
            "#expect(numbers",
            "let more = 1\n    print(more)\n    #expect(numbers",
        );
        assert_ne!(order(&printed), order(&test(&edited, None, profile).0));
        let (again, errors) = test(&edited, Some(seed), profile);
        assert_eq!(order(&printed), order(&again));
        assert!(
            errors.contains(&format!("FINCH_HASH_SEED={seed} ")),
            "{errors}"
        );
    }
    let (_, errors) = test(source, None, &["--filter", "passes"]);
    assert!(
        !errors.contains(SEED),
        "only a failure needs the note: {errors}"
    );
}

/// Keys that would all collide if a word changed only the higher bits of the
/// state of a hash, or if two changes could cancel out with every seed.
#[test]
fn chosen_keys_do_not_collide() {
    let source = r#"
import sync

let compared = sync.Atomic(0)

struct Number: Hashable {
    let value: Int
}

impl Equatable for Number {
    func equals(_ other: Number) -> Bool {
        _ = compared.add(1)
        return self.value == other.value
    }
}

struct Digits: Hashable {
    let values: [Int]
}

impl Equatable for Digits {
    func equals(_ other: Digits) -> Bool {
        _ = compared.add(1)
        return self.values == other.values
    }
}

func check(_ name: String, _ count: Int) {
    let total = compared.read()
    _ = compared.add(-total)
    let steps = total / count
    print(if steps < 40 { f"{name} ok" } else { f"{name} compared {steps} keys for each" })
}

func main() {
    let count = 4096
    var numbers = Set<Number>()
    for n in 0..<count { numbers = numbers.inserting(Number(value: n << 48)) }
    check("numbers", count)

    // Each pair of words has its highest bits changed together, or not at all.
    var digits = Set<Digits>()
    for n in 0..<count {
        var values: [Int] = []
        for bit in 0..<12 {
            let high = if (n >> bit) & 1 == 1 { Int.min } else { 0 }
            values = values.appending(high).appending(high)
        }
        digits = digits.inserting(Digits(values: values))
    }
    check("digits", count)
}
"#;
    let (_dir, program) = build_finch_profile("chosen", source, true);
    for seed in [None, Some("0"), Some("1"), Some("2")] {
        let out = run(&program, seed);
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "numbers ok\ndigits ok\n",
            "{out:?}"
        );
    }
}
